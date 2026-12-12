//! The update check, for the UI's notice: the newest version of the Windows
//! app the website offers, asked from the API (`GET /v1/updates/windows`,
//! spora-service's `Api::latest_windows_app`) without the device: no token
//! goes with it, so the server cannot tell who asks (it sees the address and
//! the version, as with every request). It only tells; installing is the
//! user's, from the download page.
//!
//! Per Windows user, like the relay settings: the switch (on by default) is
//! kept in `users\<SID>\service\updates.json`. A check runs when the UI asks
//! for the status and one is due: at most every [`CHECK_EVERY`], or
//! [`RETRY_AFTER`] after one that failed. Nothing checks while nobody is
//! served or the user's switch is off.

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

pub const CHECK_EVERY: Duration = Duration::from_secs(12 * 3600);
pub const RETRY_AFTER: Duration = Duration::from_secs(3600);

#[derive(Serialize, Deserialize)]
struct Stored {
    check: bool,
}

/// What the UI is told.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Status {
    pub check_enabled: bool,
    pub current: String,
    /// The newest version the API named; `None` before any answer, or when
    /// it names none.
    pub latest: Option<String>,
    pub available: bool,
    pub checking: bool,
    /// Unix ms of the last answer; 0 = never.
    pub last_check_ms: u64,
    /// Why the last check failed; empty after one that answered.
    pub last_error: String,
}

pub struct Updates {
    path: PathBuf,
    current: String,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    check: bool,
    latest: Option<String>,
    last_check_ms: u64,
    last_error: String,
    last_attempt: Option<Instant>,
    checking: bool,
}

impl Updates {
    /// Read `updates.json` in `dir`. Missing or unreadable = checking on.
    pub fn open(dir: PathBuf, current: &str) -> Updates {
        let path = dir.join("updates.json");
        let check = match std::fs::read(&path) {
            Ok(data) => match serde_json::from_slice::<Stored>(&data) {
                Ok(s) => s.check,
                Err(e) => {
                    log::error!("updates: {} unreadable ({e}); checking", path.display());
                    true
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
            Err(e) => {
                log::error!("updates: reading {}: {e}; checking", path.display());
                true
            }
        };
        Updates {
            path,
            current: current.to_string(),
            state: Mutex::new(State {
                check,
                ..State::default()
            }),
        }
    }

    pub fn status(&self) -> Status {
        let st = self.state.lock().unwrap();
        let available = st
            .latest
            .as_deref()
            .is_some_and(|l| is_newer(l, &self.current) == Some(true));
        Status {
            check_enabled: st.check,
            current: self.current.clone(),
            latest: st.latest.clone(),
            available,
            checking: st.checking,
            last_check_ms: st.last_check_ms,
            last_error: st.last_error.clone(),
        }
    }

    /// Switch checking on or off and write it; the change stands in memory
    /// even if the write fails (logged). Switching off forgets what the
    /// last check said, so no notice stays up; switching on makes a check
    /// due at once.
    pub fn set_check(&self, on: bool) {
        let mut st = self.state.lock().unwrap();
        st.check = on;
        st.latest = None;
        st.last_check_ms = 0;
        st.last_error.clear();
        st.last_attempt = None;
        match serde_json::to_vec_pretty(&Stored { check: on }) {
            Ok(data) => {
                if let Err(e) = crate::paths::write_atomic(&self.path, &data) {
                    log::error!("updates: writing {}: {e}", self.path.display());
                }
            }
            Err(e) => log::error!("updates: cannot serialise the setting: {e}"),
        }
    }

    /// Claim the check that is due, if one is: the caller runs it and hands
    /// the result to [`Updates::finish`].
    pub fn begin(&self) -> bool {
        let mut st = self.state.lock().unwrap();
        let wait = if st.last_error.is_empty() {
            CHECK_EVERY
        } else {
            RETRY_AFTER
        };
        let due = st.check && !st.checking && st.last_attempt.is_none_or(|at| at.elapsed() >= wait);
        if due {
            st.checking = true;
            st.last_attempt = Some(Instant::now());
        }
        due
    }

    pub fn finish(&self, result: Result<Option<String>, String>) {
        let mut st = self.state.lock().unwrap();
        st.checking = false;
        if !st.check {
            // Switched off while it ran: its answer is not wanted.
            return;
        }
        match result {
            Ok(latest) => {
                if latest != st.latest {
                    log::info!(
                        "updates: the newest Windows app is {} (this is {})",
                        latest.as_deref().unwrap_or("none"),
                        self.current
                    );
                }
                st.latest = latest;
                st.last_check_ms = now_ms();
                st.last_error.clear();
            }
            Err(e) => {
                log::warn!("updates: cannot check for a newer version: {e}");
                st.last_error = e;
            }
        }
    }
}

/// Ask the API (network, blocking).
pub fn check(api_bases: &[String], app_version: &str) -> Result<Option<String>, String> {
    let api = spora_service::api::Api::new(api_bases, app_version)?;
    api.latest_windows_app().map_err(|e| e.to_string())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Whether `latest` is a later release than `current`, comparing their
/// numbers (`0.3.10` after `0.3.9`; a leading `v`, missing trailing parts
/// and anything after a `-` or `+` do not count: `0.3.3-debug` is 0.3.3).
/// `None` when either is not a version: the notice says nothing then.
pub fn is_newer(latest: &str, current: &str) -> Option<bool> {
    let (l, c) = (numbers(latest)?, numbers(current)?);
    let len = l.len().max(c.len());
    let at = |v: &[u64], i: usize| v.get(i).copied().unwrap_or(0);
    for i in 0..len {
        if at(&l, i) != at(&c, i) {
            return Some(at(&l, i) > at(&c, i));
        }
    }
    Some(false)
}

fn numbers(v: &str) -> Option<Vec<u64>> {
    let v = v.trim();
    let v = v.strip_prefix(['v', 'V']).unwrap_or(v);
    let core = v.split(['-', '+']).next()?;
    let parts: Option<Vec<u64>> = core
        .split('.')
        .map(|p| {
            if p.is_empty() || p.len() > 9 || !p.bytes().all(|b| b.is_ascii_digit()) {
                None
            } else {
                p.parse().ok()
            }
        })
        .collect();
    parts.filter(|p| !p.is_empty() && p.len() <= 4)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_by_their_numbers() {
        assert_eq!(is_newer("0.3.4", "0.3.3"), Some(true));
        assert_eq!(is_newer("0.3.10", "0.3.9"), Some(true));
        assert_eq!(is_newer("1.0", "0.9.9"), Some(true));
        assert_eq!(is_newer("v0.4.0", "0.3.3-debug"), Some(true));
        assert_eq!(is_newer("0.3.3", "0.3.3"), Some(false));
        assert_eq!(is_newer("0.3", "0.3.0"), Some(false));
        assert_eq!(is_newer("0.3.3", "0.3.3-debug"), Some(false));
        assert_eq!(is_newer("0.3.2", "0.3.3"), Some(false));
        assert_eq!(is_newer("0.4.0-beta1", "0.4.0"), Some(false));
        assert_eq!(is_newer("0.4.0+abc", "0.3.9"), Some(true));
    }

    #[test]
    fn what_is_not_a_version_says_nothing() {
        for bad in ["", "latest", "0..1", "1.2.x", "1.2.3.4.5", "١.٢", " - "] {
            assert_eq!(is_newer(bad, "0.3.3"), None, "{bad:?}");
            assert_eq!(is_newer("0.3.3", bad), None, "{bad:?}");
        }
    }

    /// A directory of its own for one test, removed after it.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let dir = std::env::temp_dir().join(format!(
                "spora-wincore-updates-{}-{name}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn updates(dir: &std::path::Path) -> Updates {
        Updates::open(dir.to_path_buf(), "0.3.3")
    }

    #[test]
    fn on_by_default_and_the_switch_is_kept() {
        let dir = Scratch::new("switch");
        let u = updates(dir.path());
        assert!(u.status().check_enabled);
        u.set_check(false);
        assert!(!updates(dir.path()).status().check_enabled);
        updates(dir.path()).set_check(true);
        assert!(updates(dir.path()).status().check_enabled);
    }

    #[test]
    fn an_unreadable_file_means_checking() {
        let dir = Scratch::new("unreadable");
        std::fs::write(dir.path().join("updates.json"), b"{not json").unwrap();
        assert!(updates(dir.path()).status().check_enabled);
    }

    #[test]
    fn a_check_is_due_once_then_after_its_interval() {
        let dir = Scratch::new("due");
        let u = updates(dir.path());
        assert!(u.begin());
        assert!(u.status().checking);
        assert!(!u.begin(), "one at a time");
        u.finish(Ok(Some("0.3.4".into())));
        let s = u.status();
        assert!(!s.checking);
        assert!(s.available);
        assert_eq!(s.latest.as_deref(), Some("0.3.4"));
        assert!(s.last_check_ms > 0);
        assert!(!u.begin(), "not due again before CHECK_EVERY");

        // The last one was CHECK_EVERY ago (where the clock goes back that
        // far).
        if let Some(past) = Instant::now().checked_sub(CHECK_EVERY) {
            u.state.lock().unwrap().last_attempt = Some(past);
            assert!(u.begin());
        }
    }

    #[test]
    fn a_failure_keeps_what_was_known_and_retries_sooner() {
        let dir = Scratch::new("failure");
        let u = updates(dir.path());
        assert!(u.begin());
        u.finish(Ok(Some("0.3.4".into())));
        u.state.lock().unwrap().last_attempt = None;
        assert!(u.begin());
        u.finish(Err("no answer".into()));
        let s = u.status();
        assert_eq!(s.last_error, "no answer");
        assert_eq!(s.latest.as_deref(), Some("0.3.4"));
        assert!(s.available);
        assert!(!u.begin());
        // Due after RETRY_AFTER, not CHECK_EVERY.
        if let Some(past) = Instant::now().checked_sub(RETRY_AFTER) {
            u.state.lock().unwrap().last_attempt = Some(past);
            assert!(u.begin());
        }
    }

    #[test]
    fn off_means_no_check_and_no_notice() {
        let dir = Scratch::new("off");
        let u = updates(dir.path());
        assert!(u.begin());
        u.finish(Ok(Some("0.3.4".into())));
        u.set_check(false);
        let s = u.status();
        assert!(!s.available && s.latest.is_none() && s.last_check_ms == 0);
        assert!(!u.begin());

        // A check that was under way when the switch went off is dropped.
        u.set_check(true);
        assert!(u.begin());
        u.set_check(false);
        u.finish(Ok(Some("0.3.4".into())));
        assert!(u.status().latest.is_none());
    }

    #[test]
    fn no_notice_for_an_older_or_unreadable_version() {
        let dir = Scratch::new("older");
        let u = updates(dir.path());
        for (latest, available) in [
            ("0.3.2", false),
            ("0.3.3", false),
            ("soon", false),
            ("0.4", true),
        ] {
            u.state.lock().unwrap().last_attempt = None;
            assert!(u.begin());
            u.finish(Ok(Some(latest.into())));
            assert_eq!(u.status().available, available, "{latest}");
        }
        u.state.lock().unwrap().last_attempt = None;
        assert!(u.begin());
        u.finish(Ok(None));
        assert!(!u.status().available);
    }
}
