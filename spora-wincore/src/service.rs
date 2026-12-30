use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use log::{error, info, warn};
use spora_core::identity::{Credential, IDENTITY_MISMATCH, PEER_OUTDATED, Share, TOO_NEW};
use spora_core::traffic::TrafficHistory;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status};
use url::Url;

use spora_service::Telemetry;

use crate::adapter::{AdapterSlot, Held};
use crate::backend::Backend;
use crate::proto::spora_server::Spora;
use crate::proto::*;
use crate::relays::{self, AddressError};
use crate::session::{ConnectSession, SessionStore, ShareSession};
use crate::users::Users;

/// Hardcoded keepalive interval for Windows client tunnels.
const KEEPALIVE_SECS: u64 = 20;

/// The client's address inside the tunnel (wincore's traditional one; any
/// private address does, the exit learns it from the packets).
const TUN_ADDR: &str = "10.0.85.1/24";

/// Whether a Connect needs its tunnel adapter. On Windows a session without
/// one would tell the UI Connected while the host's traffic goes nowhere
/// near the tunnel, so there an adapter that cannot be made is the
/// Connect's error. A Linux dev build has no adapter as a rule (it would
/// need root), and runs the session without one so that the control API can
/// still be exercised.
const TUNNEL_REQUIRED: bool = cfg!(windows);

/// How long a Connect waits for the last session's adapter to be gone
/// before it makes its own anyway (and its setup says whether it could).
/// Longer than a teardown's own bounds below.
const ADAPTER_WAIT: Duration = Duration::from_secs(10);

/// How long a stopped tunnel's pump has to end once its adapter's session
/// is shut (it ends at once) before it is aborted.
const PUMP_STOP: Duration = Duration::from_secs(3);

/// How long a stopped tunnel waits for spora-vpn's MTU and reconnect hooks
/// to let its session go.
const HOOKS_LET_GO: Duration = Duration::from_secs(2);

/// Bug reports reach the UI in chunks of this size (gRPC's default message
/// limit is 4 MiB; a report can be 24).
const REPORT_CHUNK: usize = 256 * 1024;

/// The host-side tunnel policy: full tunnel (v4 and v6), the sharer's DNS
/// forwarder as the resolver, an MTU that follows the path — `spora use`'s
/// defaults, except for the address.
fn tunnel_options() -> Result<spora_vpn::Options, String> {
    let dns: Vec<String> = spora_vpn::DEFAULT_DNS
        .iter()
        .map(|s| s.to_string())
        .collect();
    spora_vpn::Options::parse(
        TUN_ADDR,
        spora_vpn::DEFAULT_TUN_ADDR6,
        false,
        &[],
        false,
        &dns,
        false,
        None,
    )
}

/// The relay dial of a Connect, given up the moment its client goes away:
/// `None` once `tx`'s stream is dropped (the UI's Stop), else the dial's
/// result. The dial takes seconds when a relay address answers nothing, and
/// one left to finish would still authenticate to the share, which serves
/// one session at a time and takes the newest: it would knock off whatever
/// connection the user had made since, and this session would point the
/// host's routes and resolver at a tunnel nobody wants before noticing the
/// stream was gone. Dropped, the dial ends where it is (its QUIC handshake
/// closed, the share's secret unsent if it was not sent yet) and its record
/// closes `never_connected`.
async fn dial_unless_closed<T>(
    url: Url,
    config: &spora_core::Config,
    tx: &mpsc::Sender<T>,
) -> Option<Result<spora_core::ConnectResult, String>> {
    tokio::select! {
        biased;
        () = tx.closed() => None,
        r = spora_core::connect(url, config) => Some(r),
    }
}

async fn send_connect_error(tx: &mpsc::Sender<Result<ConnectEvent, Status>>, message: String) {
    let code = connect_error_code(&message) as i32;
    let _ = tx
        .send(Ok(ConnectEvent {
            event: Some(connect_event::Event::Error(ConnectError { message, code })),
        }))
        .await;
}

/// What a failed connect is to the user, from the words the core puts in
/// its error for the two failures only a newer Spora settles: on this
/// device (the link asks for more than this build speaks) or on the
/// sharing one (the sharer answered and is outdated).
fn connect_error_code(message: &str) -> ConnectErrorCode {
    if message.contains(TOO_NEW) {
        ConnectErrorCode::AppOutdated
    } else if message.contains(PEER_OUTDATED) {
        ConnectErrorCode::SharerOutdated
    } else {
        ConnectErrorCode::Unspecified
    }
}

/// Tear a tunnel down in order: the host's routes and resolver undone and
/// the adapter's session shut, which ends the pump; the pump ended (it
/// joins its threads, which hold that session); the adapter removed; and
/// only then its slot given to the next Connect (see [`crate::adapter`]).
async fn close_tunnel(vpn: Option<Held<spora_vpn::Session>>, pump: Option<JoinHandle<()>>) {
    let Some(vpn) = vpn else {
        return;
    };
    if let Some(pump) = pump {
        let session = vpn.get().clone();
        let _ = tokio::task::spawn_blocking(move || session.shutdown()).await;
        let stop = pump.abort_handle();
        if tokio::time::timeout(PUMP_STOP, pump).await.is_err() {
            warn!(
                "tunnel pump still running {PUMP_STOP:?} after its adapter was shut: aborting it"
            );
            stop.abort();
        }
    }
    vpn.close(HOOKS_LET_GO).await;
}

/// A Connect's task, for as long as its session lives: the adapter (phase
/// 1), the relay dial, the routes and resolver (phase 2), the session until
/// it is cancelled or its client goes away, and the teardown. `setup` makes
/// the adapter, once the last session's is gone; with `tunnel_required`, an
/// adapter that cannot be made is the Connect's error.
async fn run_connect(
    sessions: Arc<SessionStore>,
    adapters: Arc<AdapterSlot>,
    record: Option<spora_core::record::RecordConfig>,
    url: Url,
    tx: mpsc::Sender<Result<ConnectEvent, Status>>,
    setup: impl FnOnce() -> Result<spora_vpn::Session, String>,
    tunnel_required: bool,
) {
    let _live = sessions.track();
    if tx.is_closed() {
        // Stopped before this task ran: no adapter to make.
        info!("gRPC Connect: client went away before the dial");
        return;
    }
    // The adapter has one name: while the last session's is still going
    // away (the UI's Stop then Connect), this one's cannot be made.
    let slot = tokio::select! {
        biased;
        () = tx.closed() => {
            info!("gRPC Connect: client went away while the last tunnel was closing");
            return;
        }
        slot = adapters.take(ADAPTER_WAIT) => slot,
    };
    if slot.is_none() {
        warn!(
            "gRPC Connect: the last tunnel's adapter is still there after {ADAPTER_WAIT:?}; making this one anyway"
        );
    }
    // Phase 1: the tunnel interface exists with its address and MTU but no
    // routes, so the relay dial and the STUN queries use the normal network
    // — spora-vpn's two-phase bring-up, the same as `spora use` and the
    // Android client.
    let vpn = match setup() {
        Ok(s) => Some(Held::new(Arc::new(s), slot)),
        Err(e) if tunnel_required => {
            let message = format!("could not set the tunnel up: {e}");
            error!("gRPC Connect: {message}");
            send_connect_error(&tx, message).await;
            return;
        }
        Err(e) => {
            info!("TUN setup skipped/failed: {e}; the session runs without a tunnel");
            drop(slot);
            None
        }
    };
    let session = vpn.as_ref().map(Held::get);
    let traffic = TrafficHistory::new();
    let mut config = spora_core::Config {
        record,
        traffic: Some(traffic.clone()),
        ..spora_core::Config::default()
    };
    if let Some(s) = session {
        // Every outer socket (relay, STUN, punched peer) is bound to the
        // uplink, so nothing loops into the tunnel whatever the routes say.
        config.protector = s.protector();
    }
    config.mtu_callback = spora_vpn::mtu_callback(session, |event| match event {
        spora_vpn::MtuEvent::Reported(mtu) => info!("path MTU budget reported: {}", mtu),
        spora_vpn::MtuEvent::Applied(mtu) => info!("TUN MTU set to {}", mtu),
        spora_vpn::MtuEvent::Failed { reported, error } => {
            error!("could not apply MTU {}: {}", reported, error)
        }
    });
    config.event_hook = spora_vpn::event_hook(session, |event| info!("tunnel event: {:?}", event));

    let result = match dial_unless_closed(url, &config, &tx).await {
        // The UI stopped (it dropped the stream) while the relay dial ran:
        // the dial went with its future, and the adapter goes now, before
        // any route or resolver pointed at it.
        None => {
            info!("gRPC Connect: client went away while dialing — dial stopped");
            close_tunnel(vpn, None).await;
            return;
        }
        Some(Ok(r)) => r,
        Some(Err(e)) => {
            send_connect_error(&tx, e.to_string()).await;
            close_tunnel(vpn, None).await;
            return;
        }
    };

    let cancel = result.cancel;
    let transport = result.transport;

    // Hardcode keepalive to 20s
    result
        .keepalive_knob
        .store(KEEPALIVE_SECS, Ordering::Relaxed);
    if let Some(w) = result.keepalive_waker.lock().unwrap().take() {
        w.wake();
    }

    let Some(vpn) = vpn else {
        // No tunnel on this platform: register the session so the control
        // API round-trips, and hold the transport until the session ends.
        let Some(handle) = sessions.insert_connect(ConnectSession {
            cancel: cancel.clone(),
            traffic,
        }) else {
            info!("gRPC Connect: service shutting down, aborting new session");
            cancel.cancel();
            return;
        };
        let _ = tx
            .send(Ok(ConnectEvent {
                event: Some(connect_event::Event::Connected(ConnectConnected { handle })),
            }))
            .await;
        tokio::select! {
            _ = tx.closed() => info!("connect {} client disconnected — tearing down", handle),
            _ = cancel.cancelled() => {}
        }
        sessions.remove_connect(handle);
        cancel.cancel();
        drop(transport);
        return;
    };

    // Phase 2: the session is up and its sockets are protected — now point
    // the host at the tunnel.
    let tun = vpn.get();
    match tun.activate() {
        Ok(act) => info!(
            "tunnel up on {} ({}/{}{}), MTU {}: routes [{}], resolver [{}]{}",
            tun.tun_name(),
            tun.options().tun_addr,
            tun.options().tun_prefix,
            tun.options()
                .tun_addr6
                .map(|(a, p)| format!(", {a}/{p}"))
                .unwrap_or_default(),
            tun.current_mtu(),
            act.routes
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", "),
            act.dns
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", "),
            act.dns_method
                .map(|m| format!(" via {m}"))
                .unwrap_or_default(),
        ),
        Err(e) => error!(
            "route/resolver setup failed (tunnel will run without routing): {}",
            e
        ),
    }
    let pump_handle = match tun.pump_handle() {
        Ok(h) => h,
        Err(e) => {
            error!("tunnel pump: {}", e);
            send_connect_error(&tx, e).await;
            cancel.cancel();
            close_tunnel(Some(vpn), None).await;
            return;
        }
    };

    // The packet pump. It ends when the transport does or when the
    // adapter's session is shut (`close_tunnel`), and ended so it has joined
    // its threads, which hold that session: it is not cut short on the
    // session's cancel, so that the teardown can wait for it.
    let pump = tokio::spawn(async move {
        info!("Tunnel task starting");
        match spora_vpn::run_pump(transport, pump_handle).await {
            Ok(()) => info!("Tunnel task exited normally"),
            Err(e) => error!("Tunnel task error: {}", e),
        }
    });

    let Some(handle) = sessions.insert_connect(ConnectSession {
        cancel: cancel.clone(),
        traffic,
    }) else {
        info!("gRPC Connect: service shutting down, tearing down new tunnel");
        cancel.cancel();
        close_tunnel(Some(vpn), Some(pump)).await;
        return;
    };

    let _ = tx
        .send(Ok(ConnectEvent {
            event: Some(connect_event::Event::Connected(ConnectConnected { handle })),
        }))
        .await;

    // Tie the tunnel to the event stream (as `share` does): a UI that
    // crashed or was closed must not leave the host's traffic routing into
    // a dead tunnel. Disconnect and the service's stop cancel the session.
    tokio::select! {
        _ = tx.closed() => info!("connect {} client disconnected — tearing down tunnel", handle),
        _ = cancel.cancelled() => info!("connect {} ended — tearing down tunnel", handle),
    }
    sessions.remove_connect(handle);
    cancel.cancel();
    close_tunnel(Some(vpn), Some(pump)).await;
}

/// Every call first goes through [`Users::enter`]: it is the caller's state
/// (their [`Backend`]) the call works on, and a caller who is not the user
/// served is refused before anything else happens.
pub struct SporaService {
    sessions: Arc<SessionStore>,
    users: Arc<Users>,
    shutdown: Arc<tokio::sync::Notify>,
    /// The one tunnel adapter's slot, for every Connect.
    adapters: Arc<AdapterSlot>,
}

impl SporaService {
    pub fn new(
        sessions: Arc<SessionStore>,
        users: Arc<Users>,
        shutdown: Arc<tokio::sync::Notify>,
    ) -> Self {
        Self {
            sessions,
            users,
            shutdown,
            adapters: Arc::new(AdapterSlot::new()),
        }
    }

    /// Keep the relay access fresh while new shares go on Spora's relays or
    /// a running share is on them.
    fn update_relay_access(&self, backend: &Backend) {
        if let Some(t) = backend.opened() {
            t.set_relay_access(
                backend.relays.get().use_spora || self.sessions.any_share_uses_spora(),
            );
        }
    }
}

/// The user's service layer, opened if need be (off the async threads:
/// opening reads and may write the state files).
async fn telemetry(backend: &Arc<Backend>) -> Option<Arc<Telemetry>> {
    let backend = backend.clone();
    tokio::task::spawn_blocking(move || backend.telemetry())
        .await
        .ok()
        .flatten()
}

fn relay_settings(backend: &Backend) -> RelaySettings {
    let s = backend.relays.get();
    let access = match backend.opened() {
        Some(t) => {
            let a = t.relay_access_status();
            RelayAccess {
                available: true,
                cert_hash: a.cert_hash,
                token_expires_unix_ms: a.token_expires_unix_ms.unwrap_or(0),
                last_success_unix_ms: a.last_success_unix_ms.unwrap_or(0),
                last_error: a.last_error.unwrap_or_default(),
                advised: a
                    .advised
                    .iter()
                    .filter_map(spora_service::access::advised_endpoint)
                    .map(|e| e.to_url_param())
                    .collect(),
                fetching: backend.fetching(),
                fetch_failed: backend.fetch_failed(),
            }
        }
        None => RelayAccess::default(),
    };
    RelaySettings {
        use_spora: s.use_spora,
        own: s
            .own
            .iter()
            .map(|r| OwnRelay {
                endpoint: r.endpoint.clone(),
                has_token: r.token.is_some(),
            })
            .collect(),
        access: Some(access),
    }
}

fn current_telemetry(backend: &Backend) -> TelemetryStatus {
    match backend.opened() {
        Some(t) => telemetry_status(t.status()),
        None => TelemetryStatus {
            required_notice: spora_service::REQUIRED_NOTICE.to_string(),
            ..TelemetryStatus::default()
        },
    }
}

fn update_status(backend: &Backend) -> UpdateStatus {
    let s = backend.updates.status();
    UpdateStatus {
        check_enabled: s.check_enabled,
        current_version: s.current,
        latest_version: s.latest.unwrap_or_default(),
        update_available: s.available,
        checking: s.checking,
        last_check_unix_ms: s.last_check_ms,
        last_error: s.last_error,
    }
}

/// Ask the API for the newest version if a check is due, on a thread of its
/// own (a blocking request, which must not hold up the runtime's shutdown).
fn start_update_check(backend: &Arc<Backend>) {
    if !backend.updates.begin() {
        return;
    }
    let b = backend.clone();
    let spawned = std::thread::Builder::new()
        .name("spora-update-check".into())
        .spawn(move || {
            let r = crate::updates::check(
                &crate::backend::configured_api_bases(),
                &crate::backend::app_version(),
            );
            b.updates.finish(r);
        });
    if let Err(e) = spawned {
        backend
            .updates
            .finish(Err(format!("cannot start the check: {e}")));
    }
}

fn telemetry_status(s: spora_service::TelemetryStatus) -> TelemetryStatus {
    TelemetryStatus {
        available: true,
        upload_enabled: s.upload_enabled,
        required: s.required,
        required_notice_pending: s.required_notice_pending,
        device_id: s.device_id.unwrap_or_default(),
        last_upload_unix_ms: s.last_upload_unix_ms.unwrap_or(0),
        last_error: s.last_error.unwrap_or_default(),
        required_notice: spora_service::REQUIRED_NOTICE.to_string(),
    }
}

async fn send_share_error(
    tx: &mpsc::Sender<Result<ShareEvent, Status>>,
    code: ShareErrorCode,
    message: impl Into<String>,
) {
    let message = message.into();
    error!("gRPC Share: {message}");
    let _ = tx
        .send(Ok(ShareEvent {
            event: Some(share_event::Event::Error(ShareError {
                message,
                code: code as i32,
            })),
        }))
        .await;
}

fn address_error(e: AddressError) -> RelayAddressError {
    match e {
        AddressError::Format => RelayAddressError::Format,
        AddressError::Protocol => RelayAddressError::Protocol,
        AddressError::Ipv6Brackets => RelayAddressError::Ipv6Brackets,
        AddressError::Port => RelayAddressError::Port,
    }
}

#[tonic::async_trait]
impl Spora for SporaService {
    type ShareStream = ReceiverStream<Result<ShareEvent, Status>>;
    type ConnectStream = ReceiverStream<Result<ConnectEvent, Status>>;
    type ExportBugReportStream = ReceiverStream<Result<BugReportChunk, Status>>;

    async fn share(
        &self,
        request: Request<ShareRequest>,
    ) -> Result<Response<Self::ShareStream>, Status> {
        let backend = self.users.enter(&request).await?;
        let req = request.into_inner();
        let (tx, rx) = mpsc::channel(16);
        let sessions = self.sessions.clone();
        let telemetry = telemetry(&backend).await;

        tokio::spawn(async move {
            // Until the session is fully gone: a hand-over to another user
            // waits for it.
            let _live = sessions.track();
            let share = match Share::from_blob(&req.share) {
                Ok(s) => s,
                Err(e) => {
                    return send_share_error(
                        &tx,
                        ShareErrorCode::InvalidShare,
                        format!("not a share: {e}"),
                    )
                    .await;
                }
            };
            // The device identity every share is served under lives in the
            // service state.
            let Some(svc) = telemetry else {
                return send_share_error(
                    &tx,
                    ShareErrorCode::ServiceUnavailable,
                    "the service state is unavailable (see the service log)",
                )
                .await;
            };
            let device = svc.device_identity();
            if share.cert_hash != device.cert_hash() {
                return send_share_error(
                    &tx,
                    ShareErrorCode::IdentityMismatch,
                    "the share was made under another device identity",
                )
                .await;
            }
            let share_id = share.share_id;
            let uses_spora = share
                .relays
                .iter()
                .any(|r| r.credential == Credential::Spora);

            // Connection logging is on by default (the sharer's IP fronts the
            // client's traffic), in the user's own directory; the UI can opt
            // out or set the retention.
            let (conn_log, conn_log_dir) = if req.disable_conn_log {
                (None, None)
            } else {
                let dir = backend.dirs.connlog(&share.routing_hash());
                let mut cl = spora_core::connlog::ConnLogConfig::in_dir(&dir);
                if req.conn_log_retention_days > 0 {
                    cl.retention = std::time::Duration::from_secs(
                        u64::from(req.conn_log_retention_days) * 86_400,
                    );
                }
                cl.log_destinations = !req.conn_log_sessions_only;
                // The user's connlog\ holds one log per share and nothing
                // else: a share replaced or deleted in the UI leaves its log
                // there, and this keeps it to its retention.
                cl.sweep_siblings = true;
                (Some(cl), Some(dir))
            };
            info!(
                "gRPC Share({}): {} relay(s){}, connection log {}",
                spora_core::identity::hex(&share_id),
                share.relays.len(),
                if uses_spora {
                    ", Spora's among them"
                } else {
                    ""
                },
                conn_log_dir
                    .map(|dir| dir.display().to_string())
                    .unwrap_or_else(|| "disabled".into()),
            );

            // Forward the share-side lifecycle events the UI cares about. The
            // hook must be non-blocking, so a full stream buffer drops the
            // event.
            let event_tx = tx.clone();
            let event_hook: spora_core::EventHook = Some(Arc::new(move |ev| {
                let mapped = match ev {
                    spora_core::TunnelEvent::SessionEnded { reason } => {
                        share_event::Event::SessionEnded(ShareSessionEnded { reason })
                    }
                    spora_core::TunnelEvent::ConnLogDegraded { detail } => {
                        share_event::Event::ConnLogDegraded(ShareConnLogDegraded { detail })
                    }
                    _ => return,
                };
                if event_tx
                    .try_send(Ok(ShareEvent {
                        event: Some(mapped),
                    }))
                    .is_err()
                {
                    // ConnLogDegraded in particular must not vanish silently.
                    warn!("gRPC Share: event stream full or gone, dropping lifecycle event");
                }
            }));

            let traffic = TrafficHistory::new();
            let mut config = spora_core::Config {
                conn_log,
                event_hook,
                record: Some(backend.record_config()),
                traffic: Some(traffic.clone()),
                ..spora_core::Config::default()
            };
            if uses_spora {
                // Renewal runs from now on; the share starts with the cached
                // token (none: degraded until the service gets one, and the
                // share gets it the moment it does).
                svc.set_relay_access(true);
                config.relay_token = svc.relay_token();
                if config.relay_token.is_none() {
                    warn!(
                        "gRPC Share: no valid relay token yet; Spora's relays refuse the share until one comes"
                    );
                }
            }

            match spora_core::share(device, share, config).await {
                Ok(session) => {
                    let url = session.url.to_string();
                    let cancel = session.cancel.clone();

                    let handle = match sessions.insert_share(ShareSession {
                        cancel: cancel.clone(),
                        task: session.task,
                        share_id,
                        credentials: session.credentials,
                        uses_spora,
                        telemetry: Some(svc.clone()),
                        traffic,
                    }) {
                        Some(h) => h,
                        None => {
                            // Service is shutting down — stop the share we just
                            // brought up and let the stream close.
                            info!("gRPC Share: service shutting down, aborting new share");
                            cancel.cancel();
                            return;
                        }
                    };

                    let _ = tx
                        .send(Ok(ShareEvent {
                            event: Some(share_event::Event::Ready(ShareReady { handle, url })),
                        }))
                        .await;

                    // The event stream is the session's lease: the service is
                    // long-lived, so when the UI goes away (clean exit or
                    // crash) the share must stop rather than leak. When
                    // StopShare or service shutdown cancels the session, the
                    // stream closes so the client sees it end.
                    tokio::select! {
                        _ = tx.closed() => {
                            if let Some(s) = sessions.remove_share(handle) {
                                info!("share {} client disconnected — stopping share", handle);
                                s.cancel.cancel();
                                s.task.abort();
                            }
                        }
                        _ = cancel.cancelled() => {}
                    }
                }
                Err(e) => {
                    let code = if e.starts_with(IDENTITY_MISMATCH) {
                        ShareErrorCode::IdentityMismatch
                    } else {
                        ShareErrorCode::Unspecified
                    };
                    send_share_error(&tx, code, e).await;
                }
            }
        });

        Ok(Response::new(ReceiverStream::new(rx)))
    }

    async fn connect(
        &self,
        request: Request<ConnectRequest>,
    ) -> Result<Response<Self::ConnectStream>, Status> {
        let backend = self.users.enter(&request).await?;
        let url_str = request.into_inner().url;
        // Not the URL itself: it carries the share's secret. Both logs
        // redact it, but no log line should need that.
        info!("gRPC Connect()");

        let url = Url::parse(&url_str).map_err(|_| Status::invalid_argument("invalid URL"))?;
        if url.scheme() != "https" {
            return Err(Status::invalid_argument("URL scheme must be https"));
        }

        let (tx, rx) = mpsc::channel(16);
        tokio::spawn(run_connect(
            self.sessions.clone(),
            self.adapters.clone(),
            Some(backend.record_config()),
            url,
            tx,
            || tunnel_options().and_then(spora_vpn::Session::setup),
            TUNNEL_REQUIRED,
        ));

        Ok(Response::new(ReceiverStream::new(rx)))
    }

    async fn stop_share(
        &self,
        request: Request<StopShareRequest>,
    ) -> Result<Response<StopShareResponse>, Status> {
        self.users.enter(&request).await?;
        let handle = request.into_inner().handle;
        info!("gRPC StopShare(handle={})", handle);

        let session = self
            .sessions
            .remove_share(handle)
            .ok_or_else(|| Status::not_found("invalid share handle"))?;
        session.cancel.cancel();
        session.task.abort();

        Ok(Response::new(StopShareResponse {}))
    }

    async fn disconnect(
        &self,
        request: Request<DisconnectRequest>,
    ) -> Result<Response<DisconnectResponse>, Status> {
        self.users.enter(&request).await?;
        let handle = request.into_inner().handle;
        info!("gRPC Disconnect(handle={})", handle);

        let session = self
            .sessions
            .remove_connect(handle)
            .ok_or_else(|| Status::not_found("invalid connect handle"))?;
        // Its Connect task tears the tunnel down: routes and resolver
        // undone, adapter removed.
        session.cancel.cancel();

        Ok(Response::new(DisconnectResponse {}))
    }

    async fn activity(
        &self,
        request: Request<ActivityRequest>,
    ) -> Result<Response<ActivityResponse>, Status> {
        self.users.enter(&request).await?;
        let req = request.into_inner();
        // Asked every second while the strip is on screen: no log line.
        let traffic = self
            .sessions
            .traffic(req.handle)
            .ok_or_else(|| Status::not_found("no such share or connection"))?;
        let bars = (req.bars as usize).min(spora_core::traffic::HISTORY_SECONDS);
        Ok(Response::new(ActivityResponse {
            levels: traffic.activity(bars),
        }))
    }

    async fn make_share(
        &self,
        request: Request<MakeShareRequest>,
    ) -> Result<Response<MakeShareResponse>, Status> {
        let backend = self.users.enter(&request).await?;
        let settings = backend.relays.get();
        let failed = |error: MakeShareError, detail: String| {
            warn!("gRPC MakeShare: {error:?}: {detail}");
            Response::new(MakeShareResponse {
                error: error as i32,
                detail,
                ..MakeShareResponse::default()
            })
        };
        if !settings.has_relays() {
            return Ok(failed(
                MakeShareError::NoRelays,
                "no relays configured".into(),
            ));
        }
        let Some(svc) = telemetry(&backend).await else {
            return Ok(failed(
                MakeShareError::ServiceUnavailable,
                "the service state is unavailable (see the service log)".into(),
            ));
        };
        // Network only when Spora's relays are wanted and none were fetched
        // yet (a fresh install, or the API was never reachable); otherwise
        // offline, on the relays last fetched.
        if settings.use_spora && svc.relay_access_status().advised.is_empty() {
            let (backend, svc) = (backend.clone(), svc.clone());
            let fetched = tokio::task::spawn_blocking(move || backend.fetch(&svc))
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r);
            if let Err(e) = fetched {
                return Ok(failed(MakeShareError::RelaysUnreachable, e));
            }
        }
        let own: Vec<_> = settings
            .own
            .iter()
            .filter_map(relays::OwnRelay::entry)
            .collect();
        match svc.make_share(own, settings.use_spora) {
            Ok(share) => {
                info!(
                    "gRPC MakeShare: new share {} on {}{} own relay(s)",
                    spora_core::identity::hex(&share.share_id),
                    if settings.use_spora {
                        "Spora's relays + "
                    } else {
                        ""
                    },
                    settings.own.len()
                );
                Ok(Response::new(MakeShareResponse {
                    url: share.url().to_string(),
                    share: share.to_blob(),
                    ..MakeShareResponse::default()
                }))
            }
            Err(spora_service::Error::NoRelayAdvice) => Ok(failed(
                MakeShareError::NoSporaRelays,
                "the API advised no relays".into(),
            )),
            Err(e) => Ok(failed(MakeShareError::Failed, e.to_string())),
        }
    }

    async fn get_relay_settings(
        &self,
        request: Request<GetRelaySettingsRequest>,
    ) -> Result<Response<RelaySettings>, Status> {
        let backend = self.users.enter(&request).await?;
        // Opening (if it failed before) is what a settings page needs to
        // show anything at all.
        let _ = telemetry(&backend).await;
        Ok(Response::new(relay_settings(&backend)))
    }

    async fn set_spora_relays(
        &self,
        request: Request<SetSporaRelaysRequest>,
    ) -> Result<Response<RelaySettings>, Status> {
        let backend = self.users.enter(&request).await?;
        let use_spora = request.into_inner().use_spora;
        backend.relays.update(|s| s.use_spora = use_spora);
        info!(
            "Spora's relays {} for new shares",
            if use_spora { "on" } else { "off" }
        );
        self.update_relay_access(&backend);
        Ok(Response::new(relay_settings(&backend)))
    }

    async fn put_own_relay(
        &self,
        request: Request<PutOwnRelayRequest>,
    ) -> Result<Response<PutOwnRelayResponse>, Status> {
        let backend = self.users.enter(&request).await?;
        let req = request.into_inner();
        let refuse = |error: RelayAddressError| {
            Response::new(PutOwnRelayResponse {
                settings: Some(relay_settings(&backend)),
                error: error as i32,
            })
        };
        let endpoint = match relays::parse(&relays::normalize(&req.endpoint)) {
            Ok(e) => e,
            Err(e) => return Ok(refuse(address_error(e))),
        };
        let token_action = TokenAction::try_from(req.token_action).unwrap_or(TokenAction::Keep);
        let token = req.token.trim().to_string();
        let outcome = backend.relays.update(|s| {
            let index = if req.original.is_empty() {
                None
            } else {
                match s.own.iter().position(|r| r.endpoint == req.original) {
                    Some(i) => Some(i),
                    None => return Err(RelayAddressError::Gone),
                }
            };
            if s.own
                .iter()
                .enumerate()
                .any(|(i, r)| Some(i) != index && r.endpoint.eq_ignore_ascii_case(&endpoint))
            {
                return Err(RelayAddressError::Duplicate);
            }
            let kept = index.and_then(|i| s.own[i].token.clone());
            let relay = relays::OwnRelay {
                endpoint: endpoint.clone(),
                token: match token_action {
                    TokenAction::Set if !token.is_empty() => Some(token.clone()),
                    TokenAction::Set | TokenAction::Clear => None,
                    TokenAction::Keep => kept,
                },
            };
            match index {
                Some(i) => s.own[i] = relay,
                None => s.own.push(relay),
            }
            Ok(())
        });
        if let Err(e) = outcome {
            return Ok(refuse(e));
        }
        info!(
            "own relay {} {}",
            endpoint,
            if req.original.is_empty() {
                "added"
            } else {
                "changed"
            }
        );
        Ok(Response::new(PutOwnRelayResponse {
            settings: Some(relay_settings(&backend)),
            error: RelayAddressError::Ok as i32,
        }))
    }

    async fn remove_own_relay(
        &self,
        request: Request<RemoveOwnRelayRequest>,
    ) -> Result<Response<RelaySettings>, Status> {
        let backend = self.users.enter(&request).await?;
        let endpoint = request.into_inner().endpoint;
        backend
            .relays
            .update(|s| s.own.retain(|r| r.endpoint != endpoint));
        info!("own relay {endpoint} removed");
        Ok(Response::new(relay_settings(&backend)))
    }

    async fn refresh_relays(
        &self,
        request: Request<RefreshRelaysRequest>,
    ) -> Result<Response<RelaySettings>, Status> {
        let backend = self.users.enter(&request).await?;
        if let Some(svc) = telemetry(&backend).await {
            let b = backend.clone();
            let _ = tokio::task::spawn_blocking(move || b.fetch(&svc)).await;
        }
        Ok(Response::new(relay_settings(&backend)))
    }

    async fn get_telemetry(
        &self,
        request: Request<GetTelemetryRequest>,
    ) -> Result<Response<TelemetryStatus>, Status> {
        let backend = self.users.enter(&request).await?;
        let _ = telemetry(&backend).await;
        Ok(Response::new(current_telemetry(&backend)))
    }

    async fn set_telemetry(
        &self,
        request: Request<SetTelemetryRequest>,
    ) -> Result<Response<SetTelemetryResponse>, Status> {
        let backend = self.users.enter(&request).await?;
        let enabled = request.into_inner().enabled;
        let Some(svc) = telemetry(&backend).await else {
            return Ok(Response::new(SetTelemetryResponse {
                status: Some(current_telemetry(&backend)),
                refused_required: false,
                error: "the service state is unavailable".into(),
            }));
        };
        let result = tokio::task::spawn_blocking(move || svc.set_upload_enabled(enabled))
            .await
            .map_err(|e| spora_service::Error::Config(e.to_string()))
            .and_then(|r| r);
        let (refused_required, error) = match result {
            Ok(()) => (false, String::new()),
            Err(spora_service::Error::Required) => {
                info!("telemetry: switching off refused, the account requires it");
                (true, String::new())
            }
            Err(e) => {
                warn!(
                    "telemetry: cannot switch uploads {}: {e}",
                    if enabled { "on" } else { "off" }
                );
                (false, e.to_string())
            }
        };
        Ok(Response::new(SetTelemetryResponse {
            status: Some(current_telemetry(&backend)),
            refused_required,
            error,
        }))
    }

    async fn acknowledge_telemetry_notice(
        &self,
        request: Request<AcknowledgeTelemetryNoticeRequest>,
    ) -> Result<Response<TelemetryStatus>, Status> {
        let backend = self.users.enter(&request).await?;
        if let Some(svc) = backend.opened() {
            let r = tokio::task::spawn_blocking(move || svc.acknowledge_notice()).await;
            if let Ok(Err(e)) = r {
                warn!("telemetry: acknowledging the notice: {e}");
            }
        }
        Ok(Response::new(current_telemetry(&backend)))
    }

    async fn get_update(
        &self,
        request: Request<GetUpdateRequest>,
    ) -> Result<Response<UpdateStatus>, Status> {
        let backend = self.users.enter(&request).await?;
        start_update_check(&backend);
        Ok(Response::new(update_status(&backend)))
    }

    async fn set_update_check(
        &self,
        request: Request<SetUpdateCheckRequest>,
    ) -> Result<Response<UpdateStatus>, Status> {
        let backend = self.users.enter(&request).await?;
        let on = request.into_inner().enabled;
        let b = backend.clone();
        let _ = tokio::task::spawn_blocking(move || b.updates.set_check(on)).await;
        info!(
            "updates: checking for a newer version switched {}",
            if on { "on" } else { "off" }
        );
        start_update_check(&backend);
        Ok(Response::new(update_status(&backend)))
    }

    async fn export_bug_report(
        &self,
        request: Request<ExportBugReportRequest>,
    ) -> Result<Response<Self::ExportBugReportStream>, Status> {
        let backend = self.users.enter(&request).await?;
        let note = Some(request.into_inner().note).filter(|n| !n.trim().is_empty());
        let svc = telemetry(&backend).await;
        let summary = tokio::task::spawn_blocking(move || export_report(&backend, svc, note))
            .await
            .map_err(|e| Status::internal(e.to_string()))?
            .map_err(|e| {
                error!("bug report: {e}");
                Status::internal(e)
            })?;
        let (tx, rx) = mpsc::channel(4);
        tokio::spawn(async move {
            for chunk in summary.chunks(REPORT_CHUNK) {
                let msg = BugReportChunk {
                    data: chunk.to_vec(),
                };
                if tx.send(Ok(msg)).await.is_err() {
                    break;
                }
            }
        });
        Ok(Response::new(ReceiverStream::new(rx)))
    }

    async fn shutdown(
        &self,
        request: Request<ShutdownRequest>,
    ) -> Result<Response<ShutdownResponse>, Status> {
        self.users.enter(&request).await?;
        // On Windows the process is a Windows service whose lifecycle belongs
        // to the SCM: a clean self-exit would report SERVICE_STOPPED (so the
        // failure/restart actions never fire) and leave every user's tunnels
        // down until reboot. The pipe admits unelevated interactive users, so
        // honoring this RPC would let any local process stop the machine-wide
        // VPN. Ignore it — the UI on Windows never calls it. Stop the service
        // via the SCM (`sc stop Spora` / Services) instead.
        #[cfg(windows)]
        {
            warn!("gRPC Shutdown ignored on Windows — service is stopped via the SCM");
            let _ = &self.shutdown;
        }
        #[cfg(not(windows))]
        {
            info!("gRPC Shutdown — exiting");
            self.shutdown.notify_one();
        }
        Ok(Response::new(ShutdownResponse {}))
    }
}

/// Bundle the user's recent records, diagnostic log and crash files into a
/// zip in their private reports directory, read it back and delete it. The
/// UI saves the bytes where the user can reach them: the service never
/// writes into a user's folders (it runs as SYSTEM, and the path would be
/// the caller's to choose).
fn export_report(
    backend: &Backend,
    svc: Option<Arc<Telemetry>>,
    note: Option<String>,
) -> Result<Vec<u8>, String> {
    use std::collections::BTreeMap;
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let dir = backend.dirs.reports();
    crate::paths::ensure_private_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let out = dir.join(format!(
        "report-{}-{}.zip",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let platform = BTreeMap::from([("client".to_string(), "spora-winui".to_string())]);
    let summary = match svc {
        Some(t) => t.export_bug_report(&out, note, platform),
        // Without the service state: the same directories, no device id.
        None => {
            let mut opts = spora_service::BundleOptions::new(&out);
            opts.record_dirs = vec![backend.dirs.records()];
            opts.log_dir = Some(backend.dirs.diag());
            opts.note = note;
            opts.platform = platform;
            opts.platform
                .insert("platform".into(), crate::backend::platform().into());
            opts.platform
                .insert("app_version".into(), crate::backend::app_version());
            spora_service::diag::bundle::export(&opts)
        }
    }
    .map_err(|e| e.to_string());
    let data = summary.and_then(|s| {
        info!(
            "bug report: {} files ({} left out), {} bytes",
            s.included_files, s.omitted_files, s.bytes
        );
        std::fs::read(&out).map_err(|e| e.to_string())
    });
    let _ = std::fs::remove_file(&out);
    data
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// A link to the share behind `relay` (any 44 bytes after the version
    /// byte make a token).
    fn link(relay: &str) -> Url {
        Url::parse(&format!(
            "https://example.invalid/s/AQ{}?r={relay}",
            "A".repeat(58)
        ))
        .unwrap()
    }

    /// The two failures a newer Spora settles reach the UI by code, read
    /// from the words the core puts in its error; a link this build is too
    /// old for is refused before any dial.
    #[tokio::test]
    async fn connect_errors_a_new_version_settles_have_codes() {
        assert_eq!(
            connect_error_code(&format!("initial dial: {PEER_OUTDATED}: before generation 1")),
            ConnectErrorCode::SharerOutdated
        );
        assert_eq!(
            connect_error_code("initial dial: handshake timed out"),
            ConnectErrorCode::Unspecified
        );
        // Version 3 of the link, which this build does not read.
        let newer = Url::parse(&format!(
            "https://example.invalid/s/Aw{}?r=127.0.0.1:9",
            "A".repeat(58)
        ))
        .unwrap();
        let err = spora_core::connect(newer, &spora_core::Config::default())
            .await
            .err()
            .expect("refused");
        assert_eq!(connect_error_code(&err), ConnectErrorCode::AppOutdated, "{err}");
    }

    /// The UI's Stop while the relay dial runs: the dial ends then and
    /// there, not when its relay's timeout would have ended it.
    #[tokio::test]
    async fn a_dial_ends_when_its_client_goes_away() {
        // A relay on loopback that never answers (never read, so not even
        // a refusal): left alone, its dial runs for the whole timeout.
        let relay = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = relay.local_addr().unwrap().port();
        let config = spora_core::Config::default();
        let (tx, rx) = mpsc::channel::<()>(1);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            drop(rx);
        });
        let started = Instant::now();
        let dialed = dial_unless_closed(link(&format!("127.0.0.1:{port}")), &config, &tx).await;
        let took = started.elapsed();
        assert!(dialed.is_none(), "the dial was not given up");
        assert!(took < Duration::from_secs(1), "given up after {took:?}");
    }

    /// With its client still there, a dial ends as the dial does.
    #[tokio::test]
    async fn a_dial_with_its_client_there_has_its_own_ending() {
        // A TCP relay port nobody listens on: refused at once.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let config = spora_core::Config::default();
        let (tx, _rx) = mpsc::channel::<()>(1);
        let dialed =
            dial_unless_closed(link(&format!("tcptls/127.0.0.1:{port}")), &config, &tx).await;
        assert!(matches!(dialed, Some(Err(_))));
    }

    /// A relay on loopback that never answers: a dial to it would run for
    /// the whole timeout.
    fn silent_relay() -> (std::net::UdpSocket, Url) {
        let relay = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let url = link(&format!("127.0.0.1:{}", relay.local_addr().unwrap().port()));
        (relay, url)
    }

    /// On Windows an adapter that cannot be made (the last session's still
    /// there, no wintun.dll, ...) is the Connect's error: the UI is never
    /// told Connected with the host's traffic outside the tunnel. No dial
    /// follows, and the adapter's slot is free again.
    #[tokio::test]
    async fn a_tunnel_that_cannot_be_set_up_fails_the_connect() {
        let (_relay, url) = silent_relay();
        let sessions = Arc::new(SessionStore::new());
        let adapters = Arc::new(AdapterSlot::new());
        let (tx, mut rx) = mpsc::channel(16);
        let started = Instant::now();
        run_connect(
            sessions.clone(),
            adapters.clone(),
            None,
            url,
            tx,
            || Err("cannot create the wintun adapter (the name is taken)".into()),
            true,
        )
        .await;
        assert!(started.elapsed() < Duration::from_secs(1), "it dialed");
        let mut events = Vec::new();
        while let Some(event) = rx.recv().await {
            events.push(event.unwrap().event);
        }
        match events.as_slice() {
            [Some(connect_event::Event::Error(e))] => {
                assert!(e.message.contains("the name is taken"), "{}", e.message)
            }
            other => panic!("expected one error, got {other:?}"),
        }
        assert!(sessions.idle(Duration::from_millis(10)).await);
        assert!(
            adapters.take(Duration::from_millis(10)).await.is_some(),
            "the failed Connect kept the adapter's slot"
        );
    }

    /// Stop then Connect: the new Connect makes its adapter only once the
    /// last session's is gone.
    #[tokio::test]
    async fn a_connect_makes_its_adapter_once_the_last_is_gone() {
        use std::sync::atomic::AtomicBool;
        let (_relay, url) = silent_relay();
        let adapters = Arc::new(AdapterSlot::new());
        let last = adapters.take(Duration::from_secs(1)).await;
        let last_gone = Arc::new(AtomicBool::new(false));
        let gone = last_gone.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            gone.store(true, Ordering::SeqCst);
            drop(last);
        });
        let made_after = Arc::new(AtomicBool::new(false));
        let made = made_after.clone();
        let (tx, _rx) = mpsc::channel(16);
        run_connect(
            Arc::new(SessionStore::new()),
            adapters,
            None,
            url,
            tx,
            move || {
                made.store(last_gone.load(Ordering::SeqCst), Ordering::SeqCst);
                Err("stop here".into())
            },
            true,
        )
        .await;
        assert!(
            made_after.load(Ordering::SeqCst),
            "the adapter was made while the last one was still there"
        );
    }
}
