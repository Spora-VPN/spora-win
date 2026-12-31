#![cfg_attr(windows, windows_subsystem = "windows")]

//! Spora Windows client — the UI process. A pure gRPC client of the
//! `Spora` service (spora-wincore) over its named pipe; it owns no tunnel
//! state of its own. The window follows the "master-detail instrument"
//! design (canvas 1b): the sidebar is the connection list, the detail pane
//! is the status surface; a tray icon + flyout keep sessions reachable while
//! the window is closed.

mod grpc;
mod i18n;
mod settings;
mod store;
mod toast;
mod tray;

use grpc::GrpcClient;
use grpc::proto::*;
use i18n::{tr, trf, upper};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use store::Store;
use tray::{Tray, TrayEvent, TrayState};

slint::include_modules!();

const SINGLE_INSTANCE_PORT: u16 = 21453;

// ── Domain model ─────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Role {
    Share,
    Use,
}

impl Role {
    fn as_str(self) -> &'static str {
        match self {
            Role::Share => "share",
            Role::Use => "use",
        }
    }
    fn parse(s: &str) -> Option<Role> {
        match s {
            "share" => Some(Role::Share),
            "use" => Some(Role::Use),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
enum Status {
    #[default]
    Inactive,
    Starting,
    Sharing,
    Connecting,
    Connected,
    Error,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Status::Inactive => "inactive",
            Status::Starting => "starting",
            Status::Sharing => "sharing",
            Status::Connecting => "connecting",
            Status::Connected => "connected",
            Status::Error => "error",
        }
    }
    fn is_active(self) -> bool {
        matches!(self, Status::Sharing | Status::Connected)
    }
    fn is_pending(self) -> bool {
        matches!(self, Status::Starting | Status::Connecting)
    }
    fn is_on(self) -> bool {
        self.is_active() || self.is_pending()
    }
}

/// Per-connection session state that is not persisted.
#[derive(Default)]
struct Runtime {
    status: Status,
    /// (friendly sentence, underlying detail) while `status == Error`.
    error: Option<(String, String)>,
    /// What the error offers the user.
    error_action: ErrorAction,
    started_at: Option<Instant>,
    /// Bumped each time a session task starts for this id; a task only
    /// touches state on teardown if it is still the current generation, so a
    /// superseded task (quick off→on) never clobbers the newer session.
    generation: u64,
    /// The session task; aborting it drops the event stream, which makes the
    /// service tear the session (and its routes) down.
    task: Option<tokio::task::AbortHandle>,
    /// The service's handle of the running session (ShareReady,
    /// ConnectConnected), for its activity strip.
    handle: Option<i32>,
}

/// What an error state offers: try the same again, or — the share's link
/// can no longer be served (the device identity was reset) — make a new
/// link for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
enum ErrorAction {
    #[default]
    Retry,
    NewLink,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pane {
    Empty,
    Detail,
    NewShare,
    Creating,
    Settings,
}

/// The unattributed error banner (canvas 2d), optionally with the fix.
#[derive(Clone, Debug)]
struct Banner {
    text: String,
    /// It says the service can't be reached: gone once it is.
    offline: bool,
    /// Offer OPEN SETTINGS (the relays are the fix).
    settings: bool,
}

impl Banner {
    fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            offline: false,
            settings: false,
        }
    }

    /// An action that has to wait for the service.
    fn offline() -> Self {
        Self {
            offline: true,
            ..Self::plain(tr("Can't reach the Spora service yet. Retrying…"))
        }
    }
}

struct AppState {
    store: Store,
    runtime: HashMap<String, Runtime>,
    selected: Option<(Role, String)>,
    pane: Pane,
    /// Id of the share whose link is being created (canvas 3a); None once
    /// the handoff pane (2c) took over or creation was cancelled.
    creating: Option<String>,
    /// The link being created replaces an existing share's (MAKE A NEW
    /// LINK): cancelling stops it but keeps the entry.
    creating_replaces: bool,
    /// Unattributed error banner above the detail content (canvas 2d).
    banner: Option<Banner>,
    /// Settings: what the service last said, and the page's own state.
    settings: settings::SettingsState,
    service_online: bool,
    /// SPORA_UI_DEMO: seeded states, no service — for screenshot matrices.
    demo: bool,
    /// The last activity strip read, and whose (a connection id).
    activity: Option<(String, Vec<u8>)>,
}

impl AppState {
    fn rt(&mut self, id: &str) -> &mut Runtime {
        self.runtime.entry(id.to_string()).or_default()
    }
    fn status(&self, id: &str) -> Status {
        self.runtime.get(id).map(|r| r.status).unwrap_or_default()
    }
    fn label(&self, role: Role, id: &str) -> String {
        match role {
            Role::Share => self
                .store
                .shared
                .iter()
                .find(|c| c.id == id)
                .map(|c| c.label.clone()),
            Role::Use => self
                .store
                .uses
                .iter()
                .find(|c| c.id == id)
                .map(|c| c.label.clone()),
        }
        .unwrap_or_default()
    }
    fn exists(&self, role: Role, id: &str) -> bool {
        match role {
            Role::Share => self.store.shared.iter().any(|c| c.id == id),
            Role::Use => self.store.uses.iter().any(|c| c.id == id),
        }
    }
    /// Select something sensible after a delete/cancel: keep the current
    /// selection if it still exists, else the first share, else the first
    /// link, else the empty state.
    fn select_fallback(&mut self) {
        if let Some((role, id)) = &self.selected
            && self.exists(*role, id)
        {
            self.pane = Pane::Detail;
            return;
        }
        self.selected = self
            .store
            .shared
            .first()
            .map(|c| (Role::Share, c.id.clone()))
            .or_else(|| self.store.uses.first().map(|c| (Role::Use, c.id.clone())));
        self.pane = if self.selected.is_some() {
            Pane::Detail
        } else {
            Pane::Empty
        };
    }
    /// The share being created is no longer in creation (it failed, was
    /// stopped, or the user navigated away): drop the marker and leave the
    /// creation panes if they are showing.
    fn leave_creating(&mut self, id: &str) {
        if self.creating.as_deref() == Some(id) {
            self.creating = None;
            if matches!(self.pane, Pane::Creating | Pane::NewShare) {
                self.pane = if self.selected.is_some() {
                    Pane::Detail
                } else {
                    Pane::Empty
                };
            }
        }
    }
    fn set_error(&mut self, id: &str, friendly: &str, detail: impl Into<String>) {
        let rt = self.rt(id);
        rt.status = Status::Error;
        rt.error = Some((friendly.to_string(), detail.into()));
        rt.error_action = ErrorAction::Retry;
        rt.started_at = None;
        rt.task = None;
    }
    /// The share's link can no longer be served: the error offers a new one.
    fn set_link_lost(&mut self, id: &str, friendly: &str, detail: impl Into<String>) {
        self.set_error(id, friendly, detail);
        self.rt(id).error_action = ErrorAction::NewLink;
    }
}

/// Everything a background task needs to update the UI.
#[derive(Clone)]
struct Ctx {
    state: Arc<Mutex<AppState>>,
    app: slint::Weak<AppWindow>,
    flyout: slint::Weak<TrayFlyout>,
    rt: tokio::runtime::Handle,
    client: Arc<Mutex<Option<GrpcClient>>>,
    /// Wakes the settings poll at once (the page opened, a tab changed).
    poke: Arc<tokio::sync::Notify>,
}

impl Ctx {
    fn lock(&self) -> MutexGuard<'_, AppState> {
        self.state.lock().unwrap()
    }
    fn client(&self) -> Option<GrpcClient> {
        self.client.lock().unwrap().clone()
    }
    /// Re-render from any thread.
    fn refresh(&self) {
        let ctx = self.clone();
        slint::invoke_from_event_loop(move || render(&ctx)).ok();
    }
}

/// Click position and tray icon rect (physical pixels) a flyout opened from.
#[derive(Clone, Copy)]
struct FlyoutAnchor {
    x: f64,
    y: f64,
    icon: (f64, f64, f64, f64),
}

thread_local! {
    static TRAY: RefCell<Option<Tray>> = const { RefCell::new(None) };
    static LAST_TRAY: RefCell<Option<(TrayState, String)>> = const { RefCell::new(None) };
    /// Where the flyout was opened from.
    static FLYOUT_ANCHOR: std::cell::Cell<FlyoutAnchor> = const { std::cell::Cell::new(FlyoutAnchor { x: 0.0, y: 0.0, icon: (0.0, 0.0, 0.0, 0.0) }) };
    /// When the flyout last hid because it lost focus. A tray click first
    /// takes focus away (hiding the flyout) and only then reports itself,
    /// so a click right after such a hide is the one that closed it.
    static FLYOUT_HIDDEN_AT: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
}

// ── URL handling ─────────────────────────────────────────────────────

/// Normalise what a user (or the OS) hands us into an `https://spora.to/…`
/// URL: the `spora:` URI scheme, a bare `spora.to/…`, or the URL itself.
fn convert_spora_url(input: &str) -> Option<String> {
    let s = input.trim();
    let rest = s
        .strip_prefix("https://spora.to/")
        .or_else(|| s.strip_prefix("http://spora.to/"))
        .or_else(|| s.strip_prefix("spora.to/"))
        .or_else(|| s.strip_prefix("spora:").map(|r| r.trim_start_matches('/')))?;
    // Only a share link has the shape s/<key>[?relay]; anything else is
    // "not a Spora link" (the dialog's validation error).
    let key = rest.strip_prefix("s/")?;
    let key = key.split(['?', '/', '#']).next().unwrap_or("");
    if key.is_empty()
        || !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    Some(format!("https://spora.to/{rest}"))
}

/// The link as shown in the UI: scheme stripped.
fn display_link(url: &str) -> String {
    url.trim_start_matches("https://")
        .trim_start_matches("http://")
        .to_string()
}

// ── Formatting ───────────────────────────────────────────────────────

/// Unix seconds in `tz`; none for 0 (never) and out-of-range values.
fn zoned(ts: i64, tz: jiff::tz::TimeZone) -> Option<jiff::Zoned> {
    if ts <= 0 {
        return None;
    }
    Some(jiff::Timestamp::from_second(ts).ok()?.to_zoned(tz))
}

fn fmt_date(ts: i64) -> String {
    zoned(ts, jiff::tz::TimeZone::system())
        .map(|d| day_month_year(d.date()))
        .unwrap_or_default()
}

fn day_month(d: jiff::civil::Date) -> String {
    // The day and the month's name.
    trf("{0} {1}", &[&d.day(), &month(d.month())])
}

fn day_month_year(d: jiff::civil::Date) -> String {
    // The day, the month's name and the year.
    trf("{0} {1} {2}", &[&d.day(), &month(d.month()), &d.year()])
}

fn month(m: i8) -> &'static str {
    match m {
        1 => tr("January"),
        2 => tr("February"),
        3 => tr("March"),
        4 => tr("April"),
        5 => tr("May"),
        6 => tr("June"),
        7 => tr("July"),
        8 => tr("August"),
        9 => tr("September"),
        10 => tr("October"),
        11 => tr("November"),
        _ => tr("December"),
    }
}

fn fmt_datetime(ts: i64) -> String {
    let tz = jiff::tz::TimeZone::system();
    let today = jiff::Timestamp::now().to_zoned(tz.clone()).date();
    zoned(ts, tz)
        .map(|d| fmt_datetime_on(&d, today))
        .unwrap_or_default()
}

/// `d` as the UI names it on `today`, the date in `d`'s time zone.
fn fmt_datetime_on(d: &jiff::Zoned, today: jiff::civil::Date) -> String {
    let day = d.date();
    let time = d.strftime("%H:%M");
    if day == today {
        trf("today, {}", &[&time])
    } else if day.tomorrow().ok() == Some(today) {
        trf("yesterday, {}", &[&time])
    } else if day.year() == today.year() {
        // A date and a time.
        trf("{0}, {1}", &[&day_month(day), &time])
    } else {
        trf("{0}, {1}", &[&day_month_year(day), &time])
    }
}

fn fmt_elapsed(since: Instant) -> String {
    let s = since.elapsed().as_secs();
    format!("{:02}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
}

/// Bars the activity strip asks for: enough for the detail pane of a
/// maximised window on a 1920-pixel screen (one bar every 4 px).
const STRIP_BARS: u32 = 480;

/// An activity read is out (one at a time: a slow answer is not piled on).
static ACTIVITY_ASKED: AtomicBool = AtomicBool::new(false);

/// The selected item's activity strip as the window draws it: the last
/// reading if it is this item's, else all idle.
fn activity_levels(s: &AppState) -> Vec<i32> {
    match (&s.selected, &s.activity) {
        (Some((_, id)), Some((of, levels))) if id == of => {
            levels.iter().map(|&l| i32::from(l)).collect()
        }
        _ => vec![0; STRIP_BARS as usize],
    }
}

/// Read the selected item's activity strip, once a second (the ticker)
/// while the window is shown and the item runs: from the service, or made
/// up in the demo.
fn poll_activity(ctx: &Ctx, app: &AppWindow) {
    if !app.window().is_visible() {
        return;
    }
    let s = ctx.lock();
    let Some((_, id)) = s.selected.clone() else {
        return;
    };
    let Some(rt) = s.runtime.get(&id).filter(|r| r.status.is_active()) else {
        return;
    };
    if s.demo {
        let kind = std::env::var("SPORA_UI_DEMO_TRAFFIC").unwrap_or_default();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let levels = demo_levels(&kind, seed_for(&id), now, STRIP_BARS as usize);
        drop(s);
        show_activity(ctx, id, levels);
        return;
    }
    let Some(handle) = rt.handle else { return };
    drop(s);
    let Some(grpc) = ctx.client() else { return };
    if ACTIVITY_ASKED.swap(true, Ordering::SeqCst) {
        return;
    }
    let ctx2 = ctx.clone();
    ctx.rt.spawn(async move {
        let levels = grpc.activity(handle, STRIP_BARS).await;
        ACTIVITY_ASKED.store(false, Ordering::SeqCst);
        // An error is a session that just ended (NOT_FOUND): its strip goes
        // with it.
        if let Ok(levels) = levels {
            slint::invoke_from_event_loop(move || show_activity(&ctx2, id, levels)).ok();
        }
    });
}

/// A reading of `id`'s strip, onto the screen if it is still the one shown.
fn show_activity(ctx: &Ctx, id: String, levels: Vec<u8>) {
    let mut s = ctx.lock();
    if s.selected.as_ref().map(|(_, sel)| sel) != Some(&id) {
        return; // the selection moved while it was read
    }
    s.activity = Some((id, levels));
    let levels = activity_levels(&s);
    drop(s);
    if let Some(app) = ctx.app.upgrade() {
        app.set_selected_levels(slint::VecModel::from_slice(&levels));
    }
}

/// Made-up activity for SPORA_UI_DEMO, which has no service, already in
/// levels (the service's are spora-core's mapping of real bytes): someone
/// browsing (a page every 15 s or so: a burst, its tail, chatter between);
/// `download`: a link kept busy; `idle`: chatter alone. The `bars` seconds
/// before `now`, oldest first, the same for the same `salt` and second.
fn demo_levels(kind: &str, salt: u32, now: u64, bars: usize) -> Vec<u8> {
    let r = |x: u64| {
        let mut z = x
            .wrapping_mul(1_000_003)
            .wrapping_add(u64::from(salt))
            .wrapping_mul(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) >> 11) as f64 / (1u64 << 53) as f64
    };
    let chatter = |t: u64| u8::from(r(t) < 0.05);
    let level = |t: u64| -> u8 {
        match kind {
            "idle" => chatter(t),
            "download" => {
                if r(t) < 0.05 {
                    2
                } else {
                    3
                }
            }
            _ => {
                let block = t / 15;
                let start = block * 15 + (r(block * 31) * 8.0) as u64;
                let len = 1 + (r(block * 37) * 3.0) as u64;
                if r(block * 41) < 0.25 || t < start {
                    return chatter(t);
                }
                let off = t - start;
                let peak: u64 = if r(block * 43) > 0.35 { 3 } else { 2 };
                if off < len {
                    peak.saturating_sub(off).max(1) as u8
                } else if off < len + 3 {
                    1
                } else {
                    chatter(t)
                }
            }
        }
    };
    let first = now.saturating_sub(bars as u64);
    (first..now).map(level).collect()
}

fn seed_for(id: &str) -> u32 {
    id.bytes()
        .fold(7u32, |h, b| h.wrapping_mul(31).wrapping_add(b as u32))
}

// ── Rendering: state → UI ────────────────────────────────────────────

fn item_for(s: &AppState, role: Role, id: &str) -> Option<ConnectionItem> {
    let rt = s.runtime.get(id);
    let status = rt.map(|r| r.status).unwrap_or_default();
    let (error, detail) = rt
        .and_then(|r| r.error.clone())
        .filter(|_| status == Status::Error)
        .unwrap_or_default();
    let error_action = if needs_new_link(s, role, id) {
        "new-link"
    } else {
        "retry"
    };
    let (label, url, created, last) = match role {
        Role::Share => {
            let c = s.store.shared.iter().find(|c| c.id == id)?;
            (
                c.label.clone(),
                c.url.clone(),
                c.created_at,
                c.last_activity,
            )
        }
        Role::Use => {
            let c = s.store.uses.iter().find(|c| c.id == id)?;
            (
                c.label.clone(),
                c.url.clone(),
                c.created_at,
                c.last_activity,
            )
        }
    };
    Some(ConnectionItem {
        id: id.into(),
        role: role.as_str().into(),
        label: label.into(),
        link: display_link(&url).into(),
        url: url.into(),
        status: status.as_str().into(),
        error: error.into(),
        error_action: error_action.into(),
        error_detail: detail.into(),
        created: fmt_date(created).into(),
        last_activity: fmt_datetime(last).into(),
    })
}

fn status_lines(s: &AppState) -> Vec<StatusLine> {
    // `text` is the window form (with names, canvas 1h/3b), `short` the
    // flyout header form (canvas 1d/2e: the names are in the rows below).
    let line = |shape: &str, text: String, short: &str, tone: &str| StatusLine {
        shape: shape.into(),
        text: text.into(),
        short: short.into(),
        tone: tone.into(),
    };
    let mut lines = Vec::new();
    for c in &s.store.uses {
        match s.status(&c.id) {
            Status::Connected => lines.push(line(
                "active",
                trf("↓ CONNECTED — {}", &[&upper(&c.label)]),
                tr("↓ CONNECTED"),
                "success",
            )),
            Status::Connecting => lines.push(line(
                "pending",
                trf("↓ CONNECTING VIA «{}»…", &[&upper(&c.label)]),
                tr("↓ CONNECTING…"),
                "pending",
            )),
            _ => {}
        }
    }
    let sharing: Vec<String> = s
        .store
        .shared
        .iter()
        .filter(|c| s.status(&c.id) == Status::Sharing)
        .map(|c| upper(&c.label))
        .collect();
    if !sharing.is_empty() {
        // Names up to two, a count past that (canvas 3b).
        let tail = if sharing.len() <= 2 {
            sharing.join(tr(", "))
        } else {
            sharing.len().to_string()
        };
        lines.push(line(
            "active",
            trf("↑ SHARING — {}", &[&tail]),
            tr("↑ SHARING"),
            "success",
        ));
    }
    if s.store
        .shared
        .iter()
        .any(|c| s.status(&c.id) == Status::Starting)
    {
        lines.push(line(
            "pending",
            tr("↑ STARTING…").into(),
            tr("↑ STARTING…"),
            "pending",
        ));
    }
    if lines.is_empty() {
        // Nothing live: an error is the headline (canvas 1h), else OFFLINE.
        let error = s
            .runtime
            .values()
            .find(|r| r.status == Status::Error)
            .and_then(|r| r.error.as_ref())
            .map(|(friendly, _)| friendly.clone());
        match error {
            Some(sentence) => lines.push(line("error", sentence.clone(), &sentence, "error")),
            None => lines.push(line("", tr("OFFLINE").into(), tr("OFFLINE"), "muted")),
        }
    }
    lines
}

fn tray_state(s: &AppState) -> TrayState {
    let statuses = s.runtime.values().map(|r| r.status);
    let mut state = TrayState::Offline;
    for st in statuses {
        state = match (state, st) {
            (_, Status::Error) => TrayState::Error,
            (TrayState::Error, _) => TrayState::Error,
            (_, Status::Starting | Status::Connecting) => TrayState::Pending,
            (TrayState::Pending, _) => TrayState::Pending,
            (_, Status::Sharing | Status::Connected) => TrayState::Active,
            (prev, _) => prev,
        };
    }
    state
}

/// Push the whole state into both windows and the tray. Cheap: lists are
/// small, and it is the only way anything reaches the screen.
fn render(ctx: &Ctx) {
    let Some(app) = ctx.app.upgrade() else { return };
    let mut s = ctx.lock();

    let shares: Vec<ConnectionItem> = s
        .store
        .shared
        .iter()
        .filter_map(|c| item_for(&s, Role::Share, &c.id))
        .collect();
    let uses: Vec<ConnectionItem> = s
        .store
        .uses
        .iter()
        .filter_map(|c| item_for(&s, Role::Use, &c.id))
        .collect();
    let lines = status_lines(&s);

    app.set_shares(slint::VecModel::from_slice(&shares));
    app.set_uses(slint::VecModel::from_slice(&uses));
    app.set_status_lines(slint::VecModel::from_slice(&lines));

    match &s.selected {
        Some((role, id)) => {
            app.set_selected_role(role.as_str().into());
            app.set_selected_id(id.as_str().into());
            if let Some(item) = item_for(&s, *role, id) {
                app.set_selected(item);
            }
            app.set_selected_levels(slint::VecModel::from_slice(&activity_levels(&s)));
            let elapsed = s
                .runtime
                .get(id)
                .and_then(|r| r.started_at)
                .map(fmt_elapsed)
                .unwrap_or_default();
            app.set_selected_elapsed(elapsed.into());
        }
        None => {
            app.set_selected_role("".into());
            app.set_selected_id("".into());
            app.set_selected_elapsed("".into());
        }
    }
    app.set_pane(
        match s.pane {
            Pane::Empty => "empty",
            Pane::Detail => "detail",
            Pane::NewShare => "new-share",
            Pane::Creating => "creating",
            Pane::Settings => "settings",
        }
        .into(),
    );
    app.set_banner(
        s.banner
            .as_ref()
            .map(|b| b.text.clone())
            .unwrap_or_default()
            .into(),
    );
    app.set_banner_action(
        if s.banner.as_ref().is_some_and(|b| b.settings) {
            tr("OPEN SETTINGS")
        } else {
            ""
        }
        .into(),
    );
    settings::push(&app, &mut s);

    if let Some(flyout) = ctx.flyout.upgrade() {
        flyout.set_shares(slint::VecModel::from_slice(&shares));
        flyout.set_uses(slint::VecModel::from_slice(&uses));
        flyout.set_status_lines(slint::VecModel::from_slice(&lines));
    }

    let tray = tray_state(&s);
    let tooltip = {
        let text: Vec<String> = lines.iter().map(|l| l.text.to_string()).collect();
        format!("Spora — {}", text.join(" · "))
    };
    drop(s);
    LAST_TRAY.with(|last| {
        let mut last = last.borrow_mut();
        if last
            .as_ref()
            .is_none_or(|(st, tip)| *st != tray || *tip != tooltip)
        {
            TRAY.with(|t| {
                if let Some(t) = t.borrow().as_ref() {
                    t.set_state(tray, &tooltip);
                }
            });
            *last = Some((tray, tooltip));
        }
    });
}

// ── Window helpers ───────────────────────────────────────────────────

fn show_main(app: &AppWindow) {
    use slint::winit_030::WinitWindowAccessor;
    app.window().show().ok();
    app.window().with_winit_window(|w| {
        w.set_minimized(false);
        w.focus_window();
    });
    // hide() drops the winit window and show() makes a new one, so the
    // platform finish has to be applied again.
    apply_window_chrome(app.as_weak(), 0);
}

/// Closing the window keeps the client (and its sessions) alive in the
/// tray; without a tray there is nothing to come back from, so quit.
fn hide_or_quit(app: &AppWindow, tray_ok: bool) {
    if tray_ok && cfg!(windows) {
        app.window().hide().ok();
    } else {
        slint::quit_event_loop().ok();
    }
}

/// The frameless window's platform finish: the DWM drop shadow (and the 1px
/// frame line it comes with) and Windows 11's rounded corners. The winit
/// window only exists once the event loop runs, hence the retry.
fn apply_window_chrome(weak: slint::Weak<AppWindow>, attempt: u32) {
    let Some(app) = weak.upgrade() else { return };
    #[allow(unused_variables)]
    let applied = {
        use slint::winit_030::WinitWindowAccessor;
        app.window()
            .with_winit_window(|w| {
                #[cfg(windows)]
                {
                    use slint::winit_030::winit::platform::windows::{
                        CornerPreference, WindowExtWindows,
                    };
                    w.set_undecorated_shadow(true);
                    w.set_corner_preference(CornerPreference::Round);
                }
                let _ = w;
            })
            .is_some()
    };
    if !applied && attempt < 40 {
        slint::Timer::single_shot(Duration::from_millis(50), move || {
            apply_window_chrome(weak, attempt + 1)
        });
    }
}

/// Mirror the OS maximised state into the UI (restore glyph, no resize
/// borders). Read on the next loop turn: winit updates its flags from the
/// same WM_SIZE that produced this event.
fn track_maximized(app: &AppWindow) {
    use slint::winit_030::{WinitWindowAccessor, winit};
    let weak = app.as_weak();
    app.window().on_winit_window_event(move |_, ev| {
        if let winit::event::WindowEvent::Resized(_) = ev {
            let weak = weak.clone();
            slint::Timer::single_shot(Duration::ZERO, move || {
                if let Some(app) = weak.upgrade() {
                    let maximized = app
                        .window()
                        .with_winit_window(|w| w.is_maximized())
                        .unwrap_or(false);
                    if app.get_maximized() != maximized {
                        app.set_maximized(maximized);
                    }
                }
            });
        }
        slint::winit_030::EventResult::Propagate
    });
}

/// Place the flyout next to its anchor: right-aligned to the tray icon
/// (or the click, if the icon rect is unknown), opening upwards from a
/// bottom taskbar and downwards from a top one. Called on show and again
/// whenever the window is resized, because right after `show()` the size
/// can still be the one from the previous open.
fn place_flyout(flyout: &TrayFlyout) {
    let FlyoutAnchor { x, y, icon } = FLYOUT_ANCHOR.with(|a| a.get());
    let size = flyout.window().size();
    let (w, h) = (size.width as f64, size.height as f64);
    let (ix, iy, iw, ih) = if icon.2 > 0.0 { icon } else { (x, y, 0.0, 0.0) };
    let px = (ix + iw - w).max(0.0);
    let py = if iy > h + 8.0 {
        iy - h - 8.0
    } else {
        iy + ih + 8.0
    };
    log::debug!("flyout placed: size {w}x{h} at {px},{py} (icon {icon:?})");
    flyout
        .window()
        .set_position(slint::PhysicalPosition::new(px as i32, py as i32));
}

fn show_flyout(flyout: &TrayFlyout, x: f64, y: f64, icon: (f64, f64, f64, f64)) {
    use slint::winit_030::WinitWindowAccessor;
    FLYOUT_ANCHOR.with(|a| a.set(FlyoutAnchor { x, y, icon }));
    if let Err(e) = flyout.window().show() {
        log::warn!("flyout show failed: {e}");
    }
    place_flyout(flyout);
    flyout.window().with_winit_window(|w| {
        #[cfg(windows)]
        {
            use slint::winit_030::winit::platform::windows::WindowExtWindows;
            w.set_skip_taskbar(true);
        }
        w.focus_window();
    });
}

// ── Session tasks ────────────────────────────────────────────────────

/// Start (or restart) a share session for `id`; runs until its stream ends.
async fn run_share(ctx: Ctx, grpc: GrpcClient, id: String, share: Vec<u8>) {
    let my_gen = {
        let mut s = ctx.lock();
        let rt = s.rt(&id);
        rt.generation += 1;
        rt.status = Status::Starting;
        rt.error = None;
        rt.started_at = None;
        rt.generation
    };
    ctx.refresh();

    let mut stream = match grpc.share(share).await {
        Ok(s) => s,
        Err(e) => {
            log::error!("Share RPC failed: {e}");
            let mut s = ctx.lock();
            if s.rt(&id).generation == my_gen {
                s.set_error(&id, tr("Couldn't start sharing."), grpc::shown(&e));
                s.leave_creating(&id);
            }
            drop(s);
            ctx.refresh();
            return;
        }
    };

    let mut ended_in_error = false;
    loop {
        let event = match stream.message().await {
            Ok(Some(event)) => event,
            Ok(None) => break,
            Err(status) => {
                // The stream broke under us (service restart, pipe reset):
                // a stop we did not ask for, so it is shown as an error.
                log::error!("Share stream failed: {status}");
                let mut s = ctx.lock();
                if s.rt(&id).generation == my_gen {
                    let was_live = s.status(&id).is_active();
                    let label = s.label(Role::Share, &id);
                    s.set_error(&id, tr("Sharing was interrupted."), status.to_string());
                    s.leave_creating(&id);
                    ended_in_error = true;
                    drop(s);
                    if was_live {
                        toast::show(
                            tr("Sharing interrupted"),
                            &trf("«{}» is no longer shared.", &[&label]),
                        );
                    }
                }
                break;
            }
        };
        let Some(event) = event.event else { continue };
        // One lock per event: the generation check and the mutation it
        // guards happen under the same guard.
        let mut s = ctx.lock();
        if s.rt(&id).generation != my_gen {
            break; // superseded: the newer task owns the state now
        }
        match event {
            share_event::Event::Ready(ready) => {
                let rt = s.rt(&id);
                rt.status = Status::Sharing;
                rt.started_at = Some(Instant::now());
                rt.handle = Some(ready.handle);
                s.store.set_share_url(&id, &ready.url);
                s.store.touch_shared(&id);
                if s.creating.as_deref() == Some(&id) {
                    // The handoff pane (canvas 2c) shows THIS share.
                    s.creating = None;
                    s.selected = Some((Role::Share, id.clone()));
                    s.pane = Pane::NewShare;
                }
                drop(s);
                ctx.refresh();
            }
            share_event::Event::Connected(_) => {
                s.store.touch_shared(&id);
                let label = s.label(Role::Share, &id);
                drop(s);
                toast::show(
                    tr("Sharing"),
                    &trf("«{}» is now using your internet.", &[&label]),
                );
                ctx.refresh();
            }
            share_event::Event::Error(err) => {
                log::error!("Share error: {}", err.message);
                let label = s.label(Role::Share, &id);
                let lost = err.code == ShareErrorCode::IdentityMismatch as i32;
                if lost {
                    s.set_link_lost(&id, settings::link_reset(), err.message.clone());
                } else {
                    s.set_error(&id, tr("Couldn't start sharing."), err.message.clone());
                }
                s.leave_creating(&id);
                drop(s);
                if lost {
                    toast::show(
                        tr("Couldn't start sharing"),
                        &trf(
                            "«{}»: this link no longer works. Make a new link and send it again.",
                            &[&label],
                        ),
                    );
                } else {
                    toast::show(
                        tr("Couldn't start sharing"),
                        // A name and the underlying (English) message.
                        &trf("«{0}»: {1}", &[&label, &err.message]),
                    );
                }
                ended_in_error = true;
                break;
            }
            share_event::Event::SessionEnded(ended) => {
                log::info!("Share session ended: {}", ended.reason);
                s.store.touch_shared(&id);
                drop(s);
                ctx.refresh();
            }
            share_event::Event::ConnLogDegraded(d) => {
                log::error!("Connection log degraded: {}", d.detail);
                s.banner = Some(Banner::plain(trf(
                    "The connection log couldn't be written: {}",
                    &[&d.detail],
                )));
                drop(s);
                ctx.refresh();
            }
        }
    }

    // Stream ended — mark inactive, unless a newer task for this id has
    // superseded us (then its state is not ours to touch).
    let mut s = ctx.lock();
    if s.rt(&id).generation == my_gen {
        let rt = s.rt(&id);
        if !ended_in_error {
            rt.status = Status::Inactive;
            rt.error = None;
        }
        rt.started_at = None;
        rt.task = None;
        s.store.touch_shared(&id);
        s.leave_creating(&id);
    }
    drop(s);
    ctx.refresh();
}

/// Start a connect ("use") session for `id`; runs until its stream ends.
async fn run_use(ctx: Ctx, grpc: GrpcClient, id: String, url: String) {
    let my_gen = {
        let mut s = ctx.lock();
        let rt = s.rt(&id);
        rt.generation += 1;
        rt.status = Status::Connecting;
        rt.error = None;
        rt.started_at = None;
        rt.generation
    };
    ctx.refresh();

    let mut stream = match grpc.connect_vpn(url).await {
        Ok(s) => s,
        Err(e) => {
            log::error!("Connect RPC failed: {e}");
            let mut s = ctx.lock();
            if s.rt(&id).generation == my_gen {
                s.set_error(&id, tr("Couldn't connect."), grpc::shown(&e));
            }
            drop(s);
            ctx.refresh();
            return;
        }
    };

    let mut ended_in_error = false;
    loop {
        let event = match stream.message().await {
            Ok(Some(event)) => event,
            Ok(None) => break,
            Err(status) => {
                log::error!("Connect stream failed: {status}");
                let mut s = ctx.lock();
                if s.rt(&id).generation == my_gen {
                    let was_live = s.status(&id).is_active();
                    let label = s.label(Role::Use, &id);
                    s.set_error(&id, tr("Connection lost."), status.to_string());
                    ended_in_error = true;
                    drop(s);
                    if was_live {
                        toast::show(
                            tr("Connection lost"),
                            &trf("Couldn't stay connected via «{}».", &[&label]),
                        );
                    }
                }
                break;
            }
        };
        let Some(event) = event.event else { continue };
        let mut s = ctx.lock();
        if s.rt(&id).generation != my_gen {
            break;
        }
        match event {
            connect_event::Event::Connected(connected) => {
                let rt = s.rt(&id);
                rt.status = Status::Connected;
                rt.started_at = Some(Instant::now());
                rt.handle = Some(connected.handle);
                s.store.touch_use(&id);
                let label = s.label(Role::Use, &id);
                drop(s);
                toast::show(
                    tr("Connected"),
                    &trf("Your traffic goes through «{}».", &[&label]),
                );
                ctx.refresh();
            }
            connect_event::Event::Disconnected(d) => {
                log::info!("Disconnected: {}", d.reason);
                let was_connected = s.status(&id) == Status::Connected;
                let label = s.label(Role::Use, &id);
                // A drop we did not ask for is an error the user must see.
                s.set_error(&id, tr("Connection lost."), d.reason.clone());
                drop(s);
                if was_connected {
                    toast::show(
                        tr("Connection lost"),
                        &trf("Couldn't stay connected via «{}».", &[&label]),
                    );
                }
                ended_in_error = true;
                break;
            }
            connect_event::Event::Error(err) => {
                log::error!("Connect error: {}", err.message);
                let label = s.label(Role::Use, &id);
                let (friendly, toast_text) = connect_error_text(err.code, &label);
                s.set_error(&id, friendly, err.message.clone());
                drop(s);
                toast::show(tr("Couldn't connect"), &toast_text);
                ended_in_error = true;
                break;
            }
        }
    }

    let mut s = ctx.lock();
    if s.rt(&id).generation == my_gen {
        let rt = s.rt(&id);
        if !ended_in_error {
            rt.status = Status::Inactive;
            rt.error = None;
        }
        rt.started_at = None;
        rt.task = None;
        s.store.touch_use(&id);
    }
    drop(s);
    ctx.refresh();
}

// ── Actions (UI thread) ──────────────────────────────────────────────

/// Turn a connection on: start its session (or, in demo mode, pretend).
fn start(ctx: &Ctx, role: Role, id: &str) {
    let mut s = ctx.lock();
    if s.demo {
        let rt = s.rt(id);
        rt.status = match role {
            Role::Share => Status::Sharing,
            Role::Use => Status::Connected,
        };
        rt.error = None;
        rt.started_at = Some(Instant::now());
        drop(s);
        render(ctx);
        return;
    }
    let Some(grpc) = ctx.client() else {
        s.banner = Some(Banner::offline());
        drop(s);
        render(ctx);
        return;
    };
    let task = match role {
        Role::Share => {
            let Some(share) = s
                .store
                .shared
                .iter()
                .find(|c| c.id == id)
                .map(|c| c.share.clone())
            else {
                return;
            };
            ctx.rt
                .spawn(run_share(ctx.clone(), grpc, id.to_string(), share))
        }
        Role::Use => {
            let Some(url) = s
                .store
                .uses
                .iter()
                .find(|c| c.id == id)
                .map(|c| c.url.clone())
            else {
                return;
            };
            ctx.rt
                .spawn(run_use(ctx.clone(), grpc, id.to_string(), url))
        }
    };
    s.rt(id).task = Some(task.abort_handle());
    drop(s);
    render(ctx);
}

/// Turn a connection off: stop the session. Works for pending sessions too
/// (the toggle stays live = cancel). Aborting the task drops the event
/// stream, and the service tears a session down with its stream, so no
/// Stop/Disconnect RPC is needed (it would only race the teardown).
fn stop(ctx: &Ctx, role: Role, id: &str) {
    let mut s = ctx.lock();
    let rt = s.rt(id);
    rt.generation += 1; // orphan the running task's teardown
    if let Some(task) = rt.task.take() {
        task.abort();
    }
    rt.status = Status::Inactive;
    rt.error = None;
    rt.started_at = None;
    match role {
        Role::Share => s.store.touch_shared(id),
        Role::Use => s.store.touch_use(id),
    }
    // A share stopped mid-creation is no longer being created, and the
    // handoff pane makes no sense for a share that is off.
    s.leave_creating(id);
    if s.pane == Pane::NewShare && s.selected.as_ref().is_some_and(|(_, sel)| sel == id) {
        s.pane = Pane::Detail;
    }
    drop(s);
    render(ctx);
}

fn share_new(ctx: &Ctx, app: &AppWindow) {
    make_link(ctx, app, None);
}

/// Make a new share on the relays the settings name and start it: the busy
/// pane (canvas 3a), then the handoff (2c). `replace`: the share whose link
/// no longer works gets the new one, keeping its name and place.
fn make_link(ctx: &Ctx, app: &AppWindow, replace: Option<String>) {
    let mut s = ctx.lock();
    if s.creating.is_some() {
        return;
    }
    let prefill = replace
        .as_ref()
        .map(|id| s.label(Role::Share, id))
        .unwrap_or_default();
    if s.demo {
        // Simulate the busy moment, then the handoff.
        let id = match &replace {
            Some(id) => id.clone(),
            None => {
                let label = s.store.next_label(true);
                s.store.add_shared(label, b"demo".to_vec(), String::new())
            }
        };
        s.selected = Some((Role::Share, id.clone()));
        s.pane = Pane::Creating;
        s.creating = Some(id.clone());
        s.creating_replaces = replace.is_some();
        drop(s);
        app.set_new_share_name(prefill.into());
        render(ctx);
        let ctx2 = ctx.clone();
        slint::Timer::single_shot(Duration::from_millis(1500), move || {
            let mut s = ctx2.lock();
            if s.creating.as_deref() != Some(&id) {
                return;
            }
            s.creating = None;
            s.pane = Pane::NewShare;
            s.store.set_share_url(
                &id,
                "https://spora.to/s/AbuF2kq0pD3x9mHq7LwZcE5nT8vRyJ4aGs6oXbKe1fUiPhNtMlWdQz",
            );
            let rt = s.rt(&id);
            rt.status = Status::Sharing;
            rt.error = None;
            rt.started_at = Some(Instant::now());
            drop(s);
            render(&ctx2);
        });
        return;
    }
    let Some(grpc) = ctx.client() else {
        s.banner = Some(Banner::offline());
        drop(s);
        render(ctx);
        return;
    };
    // Reserve the busy pane right away; the id arrives with the share.
    s.creating = Some(String::new());
    s.creating_replaces = replace.is_some();
    s.pane = Pane::Creating;
    if let Some(id) = &replace {
        s.selected = Some((Role::Share, id.clone()));
    }
    drop(s);
    app.set_new_share_name(prefill.into());
    render(ctx);

    let ctx2 = ctx.clone();
    ctx.rt.spawn(async move {
        let made = grpc.make_share().await;
        let mut s = ctx2.lock();
        if s.creating.as_deref() != Some("") {
            return; // cancelled while the share was being made
        }
        match made {
            Ok(m) if m.error == MakeShareError::Ok as i32 => {
                let id = match &replace {
                    Some(id) if s.exists(Role::Share, id) => {
                        s.store.replace_share(id, m.share.clone(), m.url.clone());
                        id.clone()
                    }
                    _ => {
                        let label = s.store.next_label(true);
                        s.store.add_shared(label, m.share.clone(), m.url.clone())
                    }
                };
                s.selected = Some((Role::Share, id.clone()));
                s.creating = Some(id.clone());
                let task = ctx2
                    .rt
                    .spawn(run_share(ctx2.clone(), grpc, id.clone(), m.share));
                s.rt(&id).task = Some(task.abort_handle());
            }
            Ok(m) => {
                let (text, fix) = settings::make_share_error(m.error, &m.detail);
                log::error!("MakeShare failed ({}): {}", m.error, m.detail);
                s.creating = None;
                s.creating_replaces = false;
                s.banner = Some(Banner {
                    settings: fix,
                    ..Banner::plain(text)
                });
                s.select_fallback();
            }
            Err(e) => {
                log::error!("MakeShare failed: {e}");
                s.creating = None;
                s.creating_replaces = false;
                s.banner = Some(Banner::plain(trf(
                    "Couldn't create a link. {}",
                    &[&grpc::shown(&e)],
                )));
                s.select_fallback();
            }
        }
        drop(s);
        ctx2.refresh();
    });
}

/// What a failed connect says in the window and in its toast, by the
/// service's code for it: the two failures only an update settles say whose
/// update, everything else is "couldn't connect".
fn connect_error_text(code: i32, label: &str) -> (&'static str, String) {
    if code == ConnectErrorCode::AppOutdated as i32 {
        (
            // The link asks for a newer Spora than this one.
            tr("This link needs a newer version of Spora. Update the app and try again."),
            trf(
                "«{}» needs a newer version of Spora. Update Spora and try again.",
                &[&label],
            ),
        )
    } else if code == ConnectErrorCode::SharerOutdated as i32 {
        (
            // The sharer answered and runs an older Spora than the link lets it.
            tr(
                "The device that shares this connection has an older version of Spora. \
                 Ask whoever sent you the link to update Spora there.",
            ),
            trf(
                "«{}» is shared from an older version of Spora, which has to be updated there.",
                &[&label],
            ),
        )
    } else {
        (
            tr("Couldn't connect."),
            trf("Couldn't connect via «{}».", &[&label]),
        )
    }
}

/// The share's error says its link no longer works (the device identity was
/// reset).
fn needs_new_link(s: &AppState, role: Role, id: &str) -> bool {
    role == Role::Share
        && s.runtime
            .get(id)
            .is_some_and(|r| r.status == Status::Error && r.error_action == ErrorAction::NewLink)
}

/// RETRY on an error, or — when the link no longer works — MAKE A NEW LINK.
fn retry(ctx: &Ctx, role: Role, id: &str) {
    let new_link = needs_new_link(&ctx.lock(), role, id);
    if !new_link {
        start(ctx, role, id);
        return;
    }
    if let Some(f) = ctx.flyout.upgrade() {
        f.window().hide().ok();
    }
    if let Some(app) = ctx.app.upgrade() {
        show_main(&app);
        make_link(ctx, &app, Some(id.to_string()));
    }
}

fn cancel_new_share(ctx: &Ctx) {
    let mut s = ctx.lock();
    let Some(id) = s.creating.take() else { return };
    let replaces = std::mem::take(&mut s.creating_replaces);
    if !id.is_empty() {
        drop(s);
        stop(ctx, Role::Share, &id);
        s = ctx.lock();
        // A new link for an existing share keeps the entry (with the new
        // link, now off); a new share goes away again.
        if !replaces {
            s.store.remove_shared(&id);
            s.runtime.remove(&id);
            if s.selected.as_ref().is_some_and(|(_, sel)| *sel == id) {
                s.selected = None;
            }
        }
    }
    s.select_fallback();
    drop(s);
    render(ctx);
}

fn open_connect_dialog(app: &AppWindow, url: &str) {
    app.set_dialog_url(url.into());
    app.set_dialog_name("".into());
    app.set_dialog_url_error("".into());
    // The dialog focuses the link field on open, or the name field when
    // the link came prefilled.
    app.set_dialog_focus_name(!url.is_empty());
    app.set_show_connect_dialog(true);
}

/// Save the dialog: validate the link, reuse a saved entry with the same
/// link, otherwise add one; then connect.
fn dialog_save(ctx: &Ctx, app: &AppWindow, url: &str, name: &str) {
    let Some(url) = convert_spora_url(url) else {
        app.set_dialog_url_error(tr("That doesn't look like a Spora link.").into());
        return;
    };
    app.set_show_connect_dialog(false);
    app.set_dialog_url_error("".into());
    let mut s = ctx.lock();
    let existing = s
        .store
        .uses
        .iter()
        .find(|c| c.url == url)
        .map(|c| c.id.clone());
    let id = match existing {
        Some(id) => {
            let name = name.trim();
            if !name.is_empty() {
                s.store.rename_use(&id, name.to_string());
            }
            id
        }
        None => {
            let label = if name.trim().is_empty() {
                s.store.next_label(false)
            } else {
                name.trim().to_string()
            };
            s.store.add_use(label, url)
        }
    };
    s.selected = Some((Role::Use, id.clone()));
    s.pane = Pane::Detail;
    s.creating = None;
    let on = s.status(&id).is_on();
    drop(s);
    if !on {
        start(ctx, Role::Use, &id);
    } else {
        render(ctx);
    }
}

/// A `spora:` link arrived (command line or a second instance): a known
/// link is selected and connected; an unknown one opens the dialog prefilled.
fn handle_incoming_url(ctx: &Ctx, app: &AppWindow, url: &str) {
    // Not the URL: it carries the share's secret.
    log::info!("Handling an incoming link");
    show_main(app);
    let mut s = ctx.lock();
    s.creating = None;
    let known = s
        .store
        .uses
        .iter()
        .find(|c| c.url == url)
        .map(|c| c.id.clone());
    match known {
        Some(id) => {
            s.selected = Some((Role::Use, id.clone()));
            s.pane = Pane::Detail;
            let on = s.status(&id).is_on();
            drop(s);
            if !on {
                start(ctx, Role::Use, &id);
            } else {
                render(ctx);
            }
        }
        None => {
            drop(s);
            render(ctx);
            open_connect_dialog(app, url);
        }
    }
}

fn delete(ctx: &Ctx, role: Role, id: &str) {
    if ctx.lock().status(id).is_on() {
        stop(ctx, role, id);
    }
    let mut s = ctx.lock();
    match role {
        Role::Share => s.store.remove_shared(id),
        Role::Use => s.store.remove_use(id),
    }
    s.runtime.remove(id);
    if s.selected.as_ref().is_some_and(|(_, sel)| sel == id) {
        s.selected = None;
    }
    s.select_fallback();
    drop(s);
    render(ctx);
}

fn rename(ctx: &Ctx, role: Role, id: &str, label: &str) {
    let label = label.trim();
    if label.is_empty() {
        return;
    }
    let mut s = ctx.lock();
    match role {
        Role::Share => s.store.rename_shared(id, label.to_string()),
        Role::Use => s.store.rename_use(id, label.to_string()),
    }
    drop(s);
    render(ctx);
}

// ── Demo seeding (SPORA_UI_DEMO) ─────────────────────────────────────

fn seed_demo(s: &mut AppState, app: &AppWindow, mode: &str) {
    s.demo = true;
    s.service_online = true;
    if mode == "empty" {
        settings::seed_demo(s, app, mode);
        return;
    }
    let day = 86_400;
    let t = store::now();
    let mut share = |label: &str,
                     status: Status,
                     url: &str,
                     created: i64,
                     last: i64,
                     err: Option<(&str, &str)>| {
        // Any non-empty blob: a demo share never reaches the service.
        let id = s
            .store
            .add_shared(label.into(), b"demo".to_vec(), String::new());
        s.store.set_share_url(&id, url);
        if let Some(c) = s.store.shared.iter_mut().find(|c| c.id == id) {
            c.created_at = created;
            c.last_activity = last;
        }
        let rt = s.rt(&id);
        rt.status = status;
        if status.is_active() {
            rt.started_at = Some(Instant::now() - Duration::from_secs(3792));
        }
        if let Some((f, d)) = err {
            rt.error = Some((f.into(), d.into()));
        }
        id
    };
    let mom = share(
        tr("Mom's phone"),
        Status::Sharing,
        "https://spora.to/s/4kd02mze7q",
        t - 141 * day,
        t - 600,
        None,
    );
    let alesya = share(
        tr("Alesya's phone"),
        Status::Starting,
        "https://spora.to/s/8h2ks0qz1a",
        t - 30 * day,
        t - 3 * day,
        None,
    );
    let work = share(
        tr("Work laptop"),
        Status::Error,
        "https://spora.to/s/0pl3mx7bq2",
        t - 12 * day,
        t - day,
        Some((
            tr("Couldn't start sharing."),
            "relay handshake timed out (relay.spora.to:443)",
        )),
    );
    share(
        tr("Old tablet"),
        Status::Inactive,
        "https://spora.to/s/x91ke2n0ma",
        t - 200 * day,
        t - 40 * day,
        None,
    );
    let mut link = |label: &str, status: Status, url: &str, created: i64, last: i64| {
        let id = s.store.add_use(label.into(), url.into());
        if let Some(c) = s.store.uses.iter_mut().find(|c| c.id == id) {
            c.created_at = created;
            c.last_activity = last;
        }
        let rt = s.rt(&id);
        rt.status = status;
        if status.is_active() {
            rt.started_at = Some(Instant::now() - Duration::from_secs(8077));
        }
        id
    };
    let dana = link(
        tr("Dana's home"),
        Status::Connected,
        "https://spora.to/s/7f3kq2w8r1?r=relay.spora.to:443",
        t - 101 * day,
        t - 120,
    );
    link(
        tr("Flat in Berlin"),
        Status::Inactive,
        "https://spora.to/s/2nn7x0ab3c",
        t - 60 * day,
        t - 9 * day,
    );
    match mode {
        "share" => {
            s.selected = Some((Role::Share, mom));
            s.pane = Pane::Detail;
        }
        "new" => {
            s.selected = Some((Role::Share, mom));
            s.pane = Pane::NewShare;
        }
        "connect" => open_connect_dialog(app, ""),
        "delete" => {
            app.set_delete_role("share".into());
            app.set_delete_label(tr("Mom's phone").into());
            app.set_show_delete_dialog(true);
        }
        "rename" => {
            s.selected = Some((Role::Use, dana));
            s.pane = Pane::Detail;
            app.set_rename_text(tr("Dana's home").into());
            app.set_renaming(true);
        }
        "creating" => {
            s.selected = Some((Role::Share, mom));
            s.pane = Pane::Creating;
            s.creating = Some(String::new());
        }
        "banner" => {
            s.selected = Some((Role::Use, dana));
            s.pane = Pane::Detail;
            s.banner = Some(Banner::plain(tr(
                "Couldn't connect. Ask your friend for a new link.",
            )));
        }
        "error" => {
            // Nothing live, one failed share: the error is the headline
            // (canvas 1h) in the sidebar, the flyout and the tray.
            for id in [&mom, &alesya, &dana] {
                let rt = s.rt(id);
                rt.status = Status::Inactive;
                rt.started_at = None;
            }
            s.selected = Some((Role::Share, work));
            s.pane = Pane::Detail;
        }
        "linklost" => {
            // A share whose link no longer works: MAKE A NEW LINK.
            for id in [&mom, &alesya, &dana] {
                let rt = s.rt(id);
                rt.status = Status::Inactive;
                rt.started_at = None;
            }
            s.set_link_lost(&work, settings::link_reset(), "");
            s.selected = Some((Role::Share, work));
            s.pane = Pane::Detail;
        }
        _ => {
            s.selected = Some((Role::Use, dana));
            s.pane = Pane::Detail;
        }
    }
    settings::seed_demo(s, app, mode);
}

// ── main ─────────────────────────────────────────────────────────────

fn main() {
    // A `spora:` URL on the command line (URI-scheme launch).
    let initial_url = std::env::args()
        .skip(1)
        .find_map(|arg| convert_spora_url(&arg));

    // Single-instance enforcement: try to bind a known port. If we can't,
    // another instance is running — hand it the URL and exit.
    let instance_listener = match std::net::TcpListener::bind(("127.0.0.1", SINGLE_INSTANCE_PORT)) {
        Ok(listener) => {
            listener.set_nonblocking(true).ok();
            Some(listener)
        }
        Err(bind_err) => {
            use std::io::Write;
            match std::net::TcpStream::connect(("127.0.0.1", SINGLE_INSTANCE_PORT)) {
                Ok(mut stream) => {
                    // An empty line just raises the other instance's window.
                    let _ = writeln!(stream, "{}", initial_url.clone().unwrap_or_default());
                    std::process::exit(0);
                }
                Err(_) => {
                    // The port is taken by something that is not Spora:
                    // run anyway, just without single-instance enforcement.
                    eprintln!(
                        "single-instance port {SINGLE_INSTANCE_PORT} unavailable ({bind_err}); continuing"
                    );
                    None
                }
            }
        }
    };

    // Share-link secrets redacted, rotated at 1 MiB with three old files
    // kept (spora-winlog). Still, never log a share URL on purpose.
    let log_dir = log_dir();
    std::fs::create_dir_all(&log_dir).expect("failed to create log directory");
    let log_file =
        spora_winlog::open(&log_dir.join("spora-winui.log")).expect("failed to open log file");
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .target(env_logger::Target::Pipe(Box::new(log_file)))
        .init();

    let demo_mode = std::env::var("SPORA_UI_DEMO").ok();

    // On Windows, spora-wincore runs as the "Spora" Windows service; on Linux
    // dev builds, spawn it as a plain child process.
    #[cfg(not(windows))]
    if demo_mode.is_none() {
        launch_wincore();
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("failed to build tokio runtime");

    // The language before any text is made; Slint takes it once its first
    // component exists, and the direction is each window's own global.
    i18n::init();
    let app = AppWindow::new().unwrap();
    let flyout = TrayFlyout::new().unwrap();
    if let Err(e) = slint::select_bundled_translation(i18n::language()) {
        log::error!("language: {e}");
    }
    app.global::<Script>().set_rtl(i18n::rtl());
    app.global::<Script>().set_accents(i18n::language() != "en");
    flyout.global::<Script>().set_rtl(i18n::rtl());
    flyout
        .global::<Script>()
        .set_accents(i18n::language() != "en");

    let mut state = AppState {
        store: if demo_mode.is_some() {
            Store::ephemeral()
        } else {
            Store::load()
        },
        runtime: HashMap::new(),
        selected: None,
        pane: Pane::Empty,
        creating: None,
        creating_replaces: false,
        banner: None,
        settings: settings::SettingsState::default(),
        service_online: false,
        demo: false,
        activity: None,
    };
    match &demo_mode {
        Some(mode) => seed_demo(&mut state, &app, mode),
        None => state.select_fallback(),
    }

    let ctx = Ctx {
        state: Arc::new(Mutex::new(state)),
        app: app.as_weak(),
        flyout: flyout.as_weak(),
        rt: rt.handle().clone(),
        client: Arc::new(Mutex::new(None)),
        poke: Arc::new(tokio::sync::Notify::new()),
    };

    // ── Tray + toasts ────────────────────────────────────────────────
    toast::init();
    let tray_ok = {
        let ctx2 = ctx.clone();
        match Tray::new(move |ev| {
            log::debug!("tray event: {ev:?}");
            let ctx = ctx2.clone();
            if let Err(e) = slint::invoke_from_event_loop(move || on_tray_event(&ctx, ev)) {
                log::warn!("tray event could not reach the UI thread: {e}");
            }
        }) {
            Ok(tray) => {
                TRAY.with(|t| *t.borrow_mut() = Some(tray));
                true
            }
            Err(e) => {
                log::warn!("tray icon unavailable: {e}");
                false
            }
        }
    };

    // The flyout hides when it loses focus (a click anywhere else).
    {
        use slint::winit_030::{WinitWindowAccessor, winit};
        let weak = flyout.as_weak();
        flyout.window().on_winit_window_event(move |_, ev| {
            match ev {
                winit::event::WindowEvent::Focused(false)
                    if std::env::var_os("SPORA_UI_DEMO_FLYOUT").is_none() =>
                {
                    let weak = weak.clone();
                    slint::Timer::single_shot(Duration::ZERO, move || {
                        if let Some(f) = weak.upgrade()
                            && f.window().is_visible()
                        {
                            f.window().hide().ok();
                            FLYOUT_HIDDEN_AT.with(|t| t.set(Some(Instant::now())));
                        }
                    });
                }
                // The size settles after show(); place it again then.
                winit::event::WindowEvent::Resized(_) => {
                    let weak = weak.clone();
                    slint::Timer::single_shot(Duration::ZERO, move || {
                        if let Some(f) = weak.upgrade()
                            && f.window().is_visible()
                        {
                            place_flyout(&f);
                        }
                    });
                }
                _ => {}
            }
            slint::winit_030::EventResult::Propagate
        });
    }

    // Alt+F4 / the taskbar's close: same as our close button.
    {
        let weak = app.as_weak();
        app.window().on_close_requested(move || {
            if let Some(app) = weak.upgrade() {
                hide_or_quit(&app, tray_ok);
            }
            slint::CloseRequestResponse::HideWindow
        });
    }
    track_maximized(&app);

    // ── Service connection ───────────────────────────────────────────
    if demo_mode.is_none() {
        let ctx2 = ctx.clone();
        rt.spawn(async move {
            let mut attempts = 0u32;
            loop {
                match GrpcClient::connect().await {
                    Ok(c) => {
                        *ctx2.client.lock().unwrap() = Some(c);
                        tokio::spawn(settings::poll(ctx2.clone()));
                        let mut s = ctx2.lock();
                        s.service_online = true;
                        if s.banner.as_ref().is_some_and(|b| b.offline) {
                            s.banner = None;
                        }
                        drop(s);
                        ctx2.refresh();
                        break;
                    }
                    Err(e) => {
                        attempts += 1;
                        log::warn!("gRPC connect failed, retrying in 2s: {e}");
                        if attempts == 3 {
                            ctx2.lock().banner = Some(Banner {
                                offline: true,
                                ..Banner::plain(tr("Can't reach the Spora service. Retrying…"))
                            });
                            ctx2.refresh();
                        }
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                }
            }
        });
    }

    // ── Incoming URLs (command line + later instances) ───────────────
    {
        let (url_tx, mut url_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        if let Some(url) = initial_url {
            let _ = url_tx.send(url);
        }
        if let Some(std_listener) = instance_listener {
            let url_tx = url_tx.clone();
            rt.spawn(async move {
                let listener = tokio::net::TcpListener::from_std(std_listener)
                    .expect("failed to convert TcpListener");
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        continue;
                    };
                    let url_tx = url_tx.clone();
                    tokio::spawn(async move {
                        use tokio::io::AsyncBufReadExt;
                        let mut buf = Vec::new();
                        let mut reader = tokio::io::BufReader::new(stream);
                        if reader.read_until(b'\n', &mut buf).await.is_ok() {
                            let line = String::from_utf8_lossy(&buf).trim().to_string();
                            let _ = url_tx.send(line);
                        }
                    });
                }
            });
        }
        let ctx2 = ctx.clone();
        rt.spawn(async move {
            while let Some(line) = url_rx.recv().await {
                let url = convert_spora_url(&line);
                // Wait for the service before acting on a link (a bare line
                // from a second instance just raises the window).
                while url.is_some() && ctx2.client().is_none() && !ctx2.lock().demo {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                let ctx = ctx2.clone();
                slint::invoke_from_event_loop(move || {
                    let Some(app) = ctx.app.upgrade() else { return };
                    match url {
                        Some(url) => handle_incoming_url(&ctx, &app, &url),
                        None => show_main(&app),
                    }
                })
                .ok();
            }
        });
    }

    // ── Window callbacks ─────────────────────────────────────────────
    {
        let ctx = ctx.clone();
        app.on_select(move |role, id| {
            let Some(role) = Role::parse(&role) else {
                return;
            };
            let mut s = ctx.lock();
            s.creating = None; // navigating away ends the handoff, not the share
            s.selected = Some((role, id.to_string()));
            s.pane = Pane::Detail;
            drop(s);
            render(&ctx);
        });
    }
    {
        let ctx = ctx.clone();
        let weak = app.as_weak();
        app.on_share_new(move || {
            if let Some(app) = weak.upgrade() {
                share_new(&ctx, &app);
            }
        });
    }
    {
        let weak = app.as_weak();
        app.on_connect_new(move || {
            if let Some(app) = weak.upgrade() {
                open_connect_dialog(&app, "");
            }
        });
    }
    {
        let ctx = ctx.clone();
        app.on_toggle(move |id, role, on| {
            let Some(role) = Role::parse(&role) else {
                return;
            };
            if on {
                start(&ctx, role, &id)
            } else {
                stop(&ctx, role, &id)
            }
        });
    }
    {
        let ctx = ctx.clone();
        app.on_retry(move |role, id| {
            if let Some(role) = Role::parse(&role) {
                retry(&ctx, role, &id);
            }
        });
    }
    {
        let ctx = ctx.clone();
        app.on_delete(move |role, id| {
            if let Some(role) = Role::parse(&role) {
                delete(&ctx, role, &id);
            }
        });
    }
    {
        let ctx = ctx.clone();
        app.on_rename(move |role, id, label| {
            if let Some(role) = Role::parse(&role) {
                rename(&ctx, role, &id, &label);
            }
        });
    }
    {
        let ctx = ctx.clone();
        app.on_cancel_new_share(move || cancel_new_share(&ctx));
    }
    {
        let ctx = ctx.clone();
        app.on_finish_new_share(move |id, label| {
            rename(&ctx, Role::Share, &id, &label);
            let mut s = ctx.lock();
            s.pane = Pane::Detail;
            drop(s);
            render(&ctx);
        });
    }
    {
        let ctx = ctx.clone();
        let weak = app.as_weak();
        app.on_dialog_save(move |url, name| {
            if let Some(app) = weak.upgrade() {
                dialog_save(&ctx, &app, &url, &name);
            }
        });
    }
    {
        let ctx = ctx.clone();
        app.on_dismiss_banner(move || {
            ctx.lock().banner = None;
            render(&ctx);
        });
    }
    app.on_copy(move |text| copy_to_clipboard(&text));
    settings::wire(&ctx, &app);

    // ── Window chrome (frameless: the caption and controls are ours) ──
    {
        use slint::winit_030::{WinitWindowAccessor, winit};
        let weak = app.as_weak();
        app.on_start_drag(move || {
            if let Some(app) = weak.upgrade() {
                app.window().with_winit_window(|w| {
                    if let Err(e) = w.drag_window() {
                        log::warn!("drag_window: {e}");
                    }
                });
            }
        });
        let weak = app.as_weak();
        app.on_show_window_menu(move |x, y| {
            if let Some(app) = weak.upgrade() {
                app.window().with_winit_window(|w| {
                    w.show_window_menu(winit::dpi::LogicalPosition::new(x as f64, y as f64));
                });
            }
        });
        let weak = app.as_weak();
        app.on_minimize(move || {
            if let Some(app) = weak.upgrade() {
                app.window().with_winit_window(|w| w.set_minimized(true));
            }
        });
        let weak = app.as_weak();
        app.on_toggle_maximize(move || {
            if let Some(app) = weak.upgrade() {
                app.window()
                    .with_winit_window(|w| w.set_maximized(!w.is_maximized()));
            }
        });
        let weak = app.as_weak();
        app.on_close_window(move || {
            if let Some(app) = weak.upgrade() {
                hide_or_quit(&app, tray_ok);
            }
        });
    }

    // ── Flyout callbacks ─────────────────────────────────────────────
    {
        let ctx = ctx.clone();
        flyout.on_toggle(move |id, role, on| {
            let Some(role) = Role::parse(&role) else {
                return;
            };
            if on {
                start(&ctx, role, &id)
            } else {
                stop(&ctx, role, &id)
            }
        });
    }
    {
        let ctx = ctx.clone();
        flyout.on_retry(move |role, id| {
            if let Some(role) = Role::parse(&role) {
                retry(&ctx, role, &id);
            }
        });
    }
    {
        let ctx = ctx.clone();
        flyout.on_open_main(move || on_tray_event(&ctx, TrayEvent::OpenWindow));
    }
    {
        let ctx = ctx.clone();
        flyout.on_share_new(move || on_tray_event(&ctx, TrayEvent::NewShare));
    }
    {
        let ctx = ctx.clone();
        flyout.on_connect_new(move || on_tray_event(&ctx, TrayEvent::NewConnect));
    }

    // ── Elapsed-time tick ────────────────────────────────────────────
    let ticker = slint::Timer::default();
    {
        let ctx = ctx.clone();
        ticker.start(
            slint::TimerMode::Repeated,
            Duration::from_secs(1),
            move || {
                let Some(app) = ctx.app.upgrade() else { return };
                let s = ctx.lock();
                let elapsed = s
                    .selected
                    .as_ref()
                    .and_then(|(_, id)| s.runtime.get(id))
                    .and_then(|r| r.started_at)
                    .map(fmt_elapsed)
                    .unwrap_or_default();
                drop(s);
                app.set_selected_elapsed(elapsed.into());
                poll_activity(&ctx, &app);
            },
        );
    }

    render(&ctx);
    app.show().unwrap();
    {
        let weak = app.as_weak();
        slint::Timer::single_shot(Duration::ZERO, move || apply_window_chrome(weak, 0));
    }

    // SPORA_UI_DEMO_FLYOUT=1 shows the tray flyout at the top-left for
    // screenshots ("only" hides the main window so window captures find it).
    if let Ok(v) = std::env::var("SPORA_UI_DEMO_FLYOUT") {
        // Deferred until the event loop runs: the winit window only exists
        // then (skip-taskbar and focus need it), and hiding the sole window
        // before the loop starts ends the process. The long delay lets the
        // test harness finish raising the main window first.
        let only = v == "only";
        let flyout_weak = flyout.as_weak();
        let app_weak = app.as_weak();
        slint::Timer::single_shot(Duration::from_millis(2500), move || {
            if let (Some(flyout), Some(app)) = (flyout_weak.upgrade(), app_weak.upgrade()) {
                if only {
                    app.window().hide().ok();
                    show_flyout(&flyout, 20.0, 20.0, (20.0, 20.0, 0.0, 0.0));
                } else {
                    show_flyout(&flyout, 900.0, 20.0, (900.0, 20.0, 0.0, 0.0));
                }
            }
        });
    }

    slint::run_event_loop_until_quit().unwrap();

    // UI closed. On Windows the service keeps running; exiting drops our
    // gRPC streams, which makes wincore stop the sessions this UI started.
    // On Linux dev builds we spawned wincore ourselves, so stop it too.
    #[cfg(not(windows))]
    rt.block_on(async {
        let grpc = ctx.client();
        if let Some(grpc) = grpc
            && let Err(e) = grpc.shutdown().await
        {
            log::warn!("Shutdown RPC failed: {e}");
        }
    });
    drop(ticker);
}

fn on_tray_event(ctx: &Ctx, ev: TrayEvent) {
    log::debug!("tray: handling {ev:?}");
    let Some(app) = ctx.app.upgrade() else { return };
    let flyout = ctx.flyout.upgrade();
    match ev {
        TrayEvent::LeftClick { x, y, icon } => {
            let just_hidden = FLYOUT_HIDDEN_AT
                .with(|t| t.get())
                .is_some_and(|t| t.elapsed() < Duration::from_millis(400));
            if let Some(flyout) = flyout {
                if flyout.window().is_visible() {
                    flyout.window().hide().ok();
                } else if !just_hidden {
                    render(ctx);
                    show_flyout(&flyout, x, y, icon);
                }
            }
        }
        TrayEvent::OpenWindow => {
            if let Some(f) = flyout {
                f.window().hide().ok();
            }
            show_main(&app);
        }
        TrayEvent::NewShare => {
            if let Some(f) = flyout {
                f.window().hide().ok();
            }
            show_main(&app);
            share_new(ctx, &app);
        }
        TrayEvent::NewConnect => {
            if let Some(f) = flyout {
                f.window().hide().ok();
            }
            show_main(&app);
            open_connect_dialog(&app, "");
        }
        TrayEvent::Quit => {
            slint::quit_event_loop().ok();
        }
    }
}

fn copy_to_clipboard(text: &str) {
    match arboard::Clipboard::new() {
        Ok(mut clipboard) => {
            if let Err(e) = clipboard.set_text(text) {
                log::error!("Clipboard set_text failed: {e}");
            }
        }
        Err(e) => log::error!("Failed to access clipboard: {e}"),
    }
}

// ── Platform bits ────────────────────────────────────────────────────
//
// On Windows wincore runs as the "Spora" Windows service; its logs go to
// %ProgramData%\Spora\spora-wincore.log.

fn log_dir() -> std::path::PathBuf {
    #[cfg(windows)]
    {
        // %LOCALAPPDATA%\Spora
        std::path::PathBuf::from(std::env::var("LOCALAPPDATA").unwrap_or_else(|_| ".".into()))
            .join("Spora")
    }
    #[cfg(not(windows))]
    {
        std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf()
    }
}

#[cfg(not(windows))]
fn launch_wincore() {
    let exe_dir = std::env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let log_path = log_dir().join("spora-wincore.log");
    let exe = exe_dir.join("spora-wincore");
    if exe.exists() {
        let _ = std::process::Command::new(&exe)
            .args(["--log-file", &log_path.to_string_lossy()])
            .spawn();
    } else {
        log::warn!(
            "spora-wincore not found at {}, skipping launch",
            exe.display()
        );
    }
    log::info!("Wincore log file: {}", log_path.display());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_connect_error_only_an_update_settles_says_whose() {
        let (app, toast) = connect_error_text(ConnectErrorCode::AppOutdated as i32, "Dana");
        assert!(app.starts_with("This link needs a newer version"), "{app}");
        assert!(
            toast.contains("«Dana»") && toast.contains("Update Spora"),
            "{toast}"
        );
        let (sharer, toast) = connect_error_text(ConnectErrorCode::SharerOutdated as i32, "Dana");
        assert!(
            sharer.contains("has an older version of Spora. Ask"),
            "{sharer}"
        );
        assert!(
            toast.contains("«Dana»") && toast.contains("older version"),
            "{toast}"
        );
        // Any other code, one a later service adds included.
        for code in [ConnectErrorCode::Unspecified as i32, 99] {
            let (other, toast) = connect_error_text(code, "Dana");
            assert_eq!(other, "Couldn't connect.");
            assert_eq!(toast, "Couldn't connect via «Dana».");
        }
    }

    #[test]
    fn url_forms_normalise() {
        assert_eq!(
            convert_spora_url("spora:s/abc?r=h:443").as_deref(),
            Some("https://spora.to/s/abc?r=h:443")
        );
        assert_eq!(
            convert_spora_url(" spora.to/s/abc ").as_deref(),
            Some("https://spora.to/s/abc")
        );
        assert_eq!(
            convert_spora_url("https://spora.to/s/abc").as_deref(),
            Some("https://spora.to/s/abc")
        );
        assert_eq!(convert_spora_url("https://example.com/s/abc"), None);
        // The design's own malformed example must be rejected (canvas 1g).
        assert_eq!(convert_spora_url("spora.to/абы-што"), None);
        assert_eq!(convert_spora_url("spora.to/"), None);
        assert_eq!(convert_spora_url("spora.to/s/"), None);
        assert_eq!(convert_spora_url("not a spora link"), None);
    }

    #[test]
    fn dates_read_as_today_yesterday_or_the_day() {
        use jiff::tz::TimeZone;
        // 2026-11-21 14:05:09 UTC.
        let ts = 1_795_269_909;
        let d = zoned(ts, TimeZone::UTC).unwrap();
        assert_eq!(day_month_year(d.date()), "21 November 2026");
        let on = |y, m, day| fmt_datetime_on(&d, jiff::civil::date(y, m, day));
        assert_eq!(on(2026, 11, 21), "today, 14:05");
        assert_eq!(on(2026, 11, 22), "yesterday, 14:05");
        assert_eq!(on(2026, 12, 25), "21 November, 14:05");
        assert_eq!(on(2027, 1, 2), "21 November 2026, 14:05");
        // Across a month's end, by the time zone's own date: at +02:00,
        // 2026-10-31 23:59:59 is yesterday on 1 November, and 2026-11-01
        // 00:30 is today there, though it is still 31 October in UTC.
        let plus2 = TimeZone::fixed(jiff::tz::offset(2));
        let nov1 = jiff::civil::date(2026, 11, 1);
        let eve = zoned(1_793_483_999, plus2.clone()).unwrap();
        assert_eq!(fmt_datetime_on(&eve, nov1), "yesterday, 23:59");
        let past_midnight = zoned(1_793_485_800, plus2).unwrap();
        assert_eq!(fmt_datetime_on(&past_midnight, nov1), "today, 00:30");
        assert_eq!(zoned(0, TimeZone::UTC), None);
        assert_eq!(fmt_date(0), "");
        assert_eq!(fmt_datetime(-1), "");
    }

    #[test]
    fn demo_activity_is_steady_and_in_levels() {
        let now = 1_797_000_000;
        for kind in ["", "download", "idle"] {
            let a = demo_levels(kind, 47, now, 300);
            assert_eq!(a, demo_levels(kind, 47, now, 300));
            assert_eq!(a.len(), 300);
            assert!(a.iter().all(|&l| l <= 3));
            // A second later the strip has moved by one bar.
            assert_eq!(demo_levels(kind, 47, now + 1, 300)[..299], a[1..]);
        }
        let browse = demo_levels("", 47, now, 300);
        assert!(browse.contains(&0) && browse.contains(&3));
        assert!(
            demo_levels("download", 47, now, 300)
                .iter()
                .all(|&l| l >= 2)
        );
        assert!(demo_levels("idle", 47, now, 300).iter().all(|&l| l <= 1));
        assert_ne!(demo_levels("", 23, now, 300), browse);
    }

    #[test]
    fn the_strip_is_the_selected_items_or_idle() {
        let mut s = AppState {
            store: Store::ephemeral(),
            runtime: HashMap::new(),
            selected: Some((Role::Share, "a".into())),
            pane: Pane::Detail,
            creating: None,
            creating_replaces: false,
            banner: None,
            settings: settings::SettingsState::default(),
            service_online: false,
            demo: true,
            activity: None,
        };
        assert_eq!(activity_levels(&s), vec![0; STRIP_BARS as usize]);
        s.activity = Some(("a".into(), vec![0, 3, 1]));
        assert_eq!(activity_levels(&s), vec![0, 3, 1]);
        s.selected = Some((Role::Share, "b".into()));
        assert_eq!(activity_levels(&s), vec![0; STRIP_BARS as usize]);
    }

    #[test]
    fn elapsed_formats_hhmmss() {
        let since = Instant::now() - Duration::from_secs(3792);
        assert_eq!(fmt_elapsed(since), "01:03:12");
    }
}
