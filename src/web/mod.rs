//! Browser-based personal-monitoring surface (HTTP + WebSocket).
//!
//! Serves a (placeholder, for now) web app and a `/ws` WebSocket endpoint that
//! speaks the JSON protocol in [`protocol`]. Each WebSocket connection is just
//! another monitor client: inbound messages map to the existing
//! [`MonitorCommand`] stream (with a `Ws(id)` endpoint) and outbound state
//! comes from the shared [`MonitorStateEvent`](crate::console::monitor_event)
//! broadcast — so web and native clients echo to each other for free.
//!
//! Everything runs on spawned tasks; the egui thread never touches this.

pub mod assets;
pub mod oscquery;
pub mod protocol;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use axum::{
    Router,
    extract::{
        ConnectInfo, State,
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade, close_code},
    },
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::{Notify, RwLock, broadcast, mpsc};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info};

use crate::console::cue_manager::CueManager;
use crate::console::macro_manager::MacroManager;
use crate::console::monitor_event::MonitorStateEvent;
use crate::console::monitor_manager::MonitorManager;
use crate::model::cidr::{self, Ipv4Cidr};
use crate::model::monitor::ClientEndpoint;
use crate::model::state::ConsoleState;
use crate::osc::monitor_server::MonitorCommand;

/// Shared handles the web server needs to bridge browsers to the monitor
/// engine. Cheap to clone (all `Arc`/channel handles); used as axum router state.
#[derive(Clone)]
pub struct WebContext {
    /// Console mirror — read for the `Welcome` (input count, console status).
    pub state: Arc<RwLock<ConsoleState>>,
    /// Monitor profiles — read at login for auth + permissions.
    pub manager: Arc<RwLock<MonitorManager>>,
    /// Inbound command stream shared with the UDP server (the engine drains it).
    pub commands: mpsc::Sender<MonitorCommand>,
    /// Server→client state events; each connection subscribes.
    pub events: broadcast::Sender<MonitorStateEvent>,
    /// Console connection flag (for `Welcome.console_connected`).
    pub offline_mode: Arc<AtomicBool>,
    /// Monotonic source of per-connection ids (`ClientEndpoint::Ws`).
    pub conn_counter: Arc<AtomicU64>,
    /// Snapshots and cues — read for the OSCQuery description at `/s21`.
    pub cue_manager: Arc<RwLock<CueManager>>,
    /// Macros — read for the OSCQuery description at `/s21`.
    pub macro_manager: Arc<RwLock<MacroManager>>,
}

/// Router state: the shared handles plus the server's shutdown token, which
/// each WebSocket session watches (audit M17).
#[derive(Clone)]
struct ServerState {
    ctx: WebContext,
    shutdown: CancellationToken,
    /// Each open page's current connection, by the `page` id in its Hello.
    pages: Pages,
}

/// Connection id and the token that ends it, per page.
type Pages = Arc<std::sync::Mutex<HashMap<String, (u64, CancellationToken)>>>;

/// Spots frames that a dead network held up. The page stamps what it sends with
/// its own clock; the quickest frame so far tells how far that is from ours.
struct LinkDelay {
    start: Instant,
    least_ms: Option<f64>,
}

impl LinkDelay {
    /// The page itself gives a connection up after 6 s without an answer.
    const LATE_MS: f64 = 3000.0;

    fn new(now: Instant) -> Self {
        Self {
            start: now,
            least_ms: None,
        }
    }

    /// Note a frame sent at `sent_ms`; true if it is an old one. Also true
    /// once the page's clock has been set back, until it reconnects.
    fn frame(&mut self, now: Instant, sent_ms: f64) -> bool {
        let delay = now.duration_since(self.start).as_secs_f64() * 1000.0 - sent_ms;
        let least = self.least_ms.map_or(delay, |least| least.min(delay));
        self.least_ms = Some(least);
        delay - least > Self::LATE_MS
    }
}

/// When the page sent a message, by its own clock. Older pages don't say.
#[derive(serde::Deserialize)]
struct SentAt {
    t: Option<f64>,
}

/// Start the web monitor server: static page + `/ws`, gated by a source-IP CIDR
/// allowlist, graceful shutdown on `cancel`. Binds the TCP listener before
/// returning so bind errors propagate to the caller.
pub async fn start_web_server(
    listen_addr: SocketAddr,
    cancel: CancellationToken,
    allowlist: Vec<Ipv4Cidr>,
    ctx: WebContext,
) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(listen_addr).await?;
    if allowlist.is_empty() {
        info!(%listen_addr, "Web server started (no source allowlist)");
    } else {
        info!(
            %listen_addr,
            allowlist_size = allowlist.len(),
            "Web server started with CIDR allowlist"
        );
    }

    let app = Router::new()
        .route("/ws", get(ws_handler))
        // The app's OSCQuery description, which Go.dot fetches when the app
        // declares itself (see `oscquery`).
        .route("/s21", get(oscquery_handler))
        .route("/s21/{*rest}", get(oscquery_handler))
        // Everything else: the embedded web UI (single-page app, falls back to
        // index.html). CIDR-gated like the WebSocket via the layer below.
        .fallback(assets::static_handler)
        .layer(middleware::from_fn_with_state(
            Arc::new(allowlist),
            cidr_guard,
        ))
        .with_state(ServerState {
            ctx,
            shutdown: cancel.clone(),
            pages: Pages::default(),
        });

    tokio::spawn(async move {
        // ConnectInfo requires the connect-info make-service so the peer
        // SocketAddr is available to the CIDR middleware.
        let svc = app.into_make_service_with_connect_info::<SocketAddr>();
        if let Err(e) = axum::serve(listener, svc)
            .with_graceful_shutdown(async move { cancel.cancelled().await })
            .await
        {
            error!("Web server error: {e}");
        }
        info!("Web server stopped");
    });

    Ok(())
}

/// Reject any peer whose IP is not in the allowlist (empty allowlist = allow
/// all). Same semantics as the UDP servers' `cidr::ip_allowed` drop check,
/// applied to both the static routes and the WebSocket upgrade.
async fn cidr_guard(
    State(allowlist): State<Arc<Vec<Ipv4Cidr>>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    req: axum::extract::Request,
    next: Next,
) -> Response {
    if cidr::ip_allowed(peer.ip(), &allowlist) {
        next.run(req).await
    } else {
        StatusCode::FORBIDDEN.into_response()
    }
}

/// `GET /s21` and below: the app's OSCQuery description, or the subtree at
/// the requested path; 404 for a path it does not describe.
///
/// Answers with `Connection: close` and closes after: Go.dot's client reads
/// until the far end closes and does not look at `Content-Length`.
async fn oscquery_handler(State(server): State<ServerState>, uri: axum::http::Uri) -> Response {
    use axum::http::header;

    // One lock at a time, each released before the next.
    let (snapshot_names, cue_numbers) =
        oscquery::MenuSource::of_cues(&*server.ctx.cue_manager.read().await);
    let macro_names = oscquery::MenuSource::of_macros(&*server.ctx.macro_manager.read().await);
    let menu = oscquery::MenuSource::new(snapshot_names, cue_numbers, macro_names);
    let tree = oscquery::description(&menu);
    match oscquery::subtree(&tree, uri.path()) {
        Some(node) => (
            [
                (header::CONTENT_TYPE, "application/json"),
                (header::CONNECTION, "close"),
            ],
            node.to_string(),
        )
            .into_response(),
        None => (
            StatusCode::NOT_FOUND,
            [(header::CONNECTION, "close")],
            "no such node",
        )
            .into_response(),
    }
}

async fn ws_handler(ws: WebSocketUpgrade, State(server): State<ServerState>) -> Response {
    ws.on_upgrade(move |socket| handle_ws(socket, server))
}

/// Serialize a server message to a WebSocket text frame.
fn text(msg: &protocol::ServerMsg) -> Message {
    Message::Text(serde_json::to_string(msg).unwrap_or_default().into())
}

/// Drive one browser connection: authenticate, then bridge it to the monitor
/// engine over the shared command channel + event broadcast.
///
/// Ends when the server shuts down (`shutdown`), with a Close frame so the
/// browser reconnects to the next server. Upgraded sessions aren't covered by
/// the server's graceful shutdown, and used to stay "online" after a
/// Disconnect, sending into a channel nothing read (audit M17).
async fn handle_ws(socket: WebSocket, server: ServerState) {
    let ServerState {
        ctx,
        shutdown,
        pages,
    } = server;
    let id = ctx.conn_counter.fetch_add(1, Ordering::Relaxed);
    let endpoint = ClientEndpoint::Ws(id);
    let (mut ws_tx, mut ws_rx) = socket.split();

    // 1. First frame must be a Hello.
    let (name, pin, page) = loop {
        let frame = tokio::select! {
            () = shutdown.cancelled() => return,
            frame = ws_rx.next() => frame,
        };
        match frame {
            Some(Ok(Message::Text(t))) => match serde_json::from_str::<protocol::ClientMsg>(&t) {
                Ok(protocol::ClientMsg::Hello { name, pin, page }) => break (name, pin, page),
                _ => {
                    debug!(conn = id, "WS: first message was not a Hello; closing");
                    return;
                }
            },
            Some(Ok(Message::Close(_))) | None => return,
            Some(Ok(_)) => continue, // ignore ping/pong/binary before Hello
            Some(Err(_)) => return,
        }
    };

    // 2. Authenticate against the profile (name + optional PIN).
    let auth = {
        let mgr = ctx.manager.read().await;
        protocol::authenticate(mgr.find_by_name(&name), pin.as_deref())
    };
    let perms = match auth {
        Ok(p) => p,
        Err(reason) => {
            debug!(conn = id, name = %name, ?reason, "WS: auth rejected");
            let _ = ws_tx
                .send(text(&protocol::ServerMsg::AuthError { reason }))
                .await;
            return;
        }
    };
    info!(conn = id, name = %perms.name, "WS: monitor client connected");

    // A page that lost its link opens a new connection while the old one may
    // still hold moves the network has yet to deliver. They must not arrive
    // on top of newer ones, so the old connection ends here.
    let replaced = CancellationToken::new();
    if let Some(page) = &page {
        let old = lock_pages(&pages).insert(page.clone(), (id, replaced.clone()));
        if let Some((_, old)) = old {
            old.cancel();
        }
    }

    // Subscribe before the Welcome reads the desk's status, so a change right
    // after it isn't missed, and before registering below, so the snapshot the
    // engine publishes in response to Connect is captured.
    let mut events_rx = ctx.events.subscribe();

    // 3. Welcome.
    if ws_tx
        .send(text(&welcome(&ctx, &perms).await))
        .await
        .is_err()
    {
        forget_page(&pages, page.as_deref(), id);
        return;
    }

    // 4. Register with the engine.
    let _ = ctx
        .commands
        .send(MonitorCommand::Connect {
            client_name: perms.name.clone(),
            endpoint,
        })
        .await;

    // The profile as of the last heartbeat. Permissions used to be fixed at
    // login, so a narrowed profile kept reaching a connected browser until it
    // reconnected. The read loop re-checks on each heartbeat; the write task
    // filters with the latest, and on a change sends a new Welcome (the page
    // then asks for the state again), or closes if the login no longer holds.
    let (perms_tx, mut perms_rx) = tokio::sync::watch::channel::<
        Result<protocol::ClientPerms, protocol::AuthErrorReason>,
    >(Ok(perms.clone()));

    // Set by the read loop when a heartbeat is to be answered.
    let answer = Arc::new(Notify::new());
    let answer_w = answer.clone();

    // 5. Write task: broadcast events → filtered JSON → socket.
    let mut perms_w = perms.clone();
    let ctx_w = ctx.clone();
    let commands_w = ctx.commands.clone();
    let name_w = perms.name.clone();
    let shutdown_w = shutdown.clone();
    let mut write = tokio::spawn(async move {
        loop {
            let event = tokio::select! {
                // In order: a heartbeat's answer comes after what it changed,
                // and before a backlog of events.
                biased;
                () = shutdown_w.cancelled() => {
                    let _ = ws_tx
                        .send(Message::Close(Some(CloseFrame {
                            code: close_code::AWAY,
                            reason: "monitor server stopped".into(),
                        })))
                        .await;
                    break;
                }
                changed = perms_rx.changed() => {
                    if changed.is_err() {
                        break; // the read loop has ended
                    }
                    let latest = perms_rx.borrow_and_update().clone();
                    match latest {
                        Ok(p) => {
                            perms_w = p;
                            if ws_tx.send(text(&welcome(&ctx_w, &perms_w).await)).await.is_err() {
                                break;
                            }
                        }
                        Err(reason) => {
                            info!(conn = id, name = %name_w, ?reason, "WS: login no longer valid; closing");
                            let _ = ws_tx
                                .send(text(&protocol::ServerMsg::AuthError { reason }))
                                .await;
                            let _ = ws_tx
                                .send(Message::Close(Some(CloseFrame {
                                    code: close_code::POLICY,
                                    reason: "monitor profile changed".into(),
                                })))
                                .await;
                            break;
                        }
                    }
                    continue;
                }
                () = answer_w.notified() => {
                    if ws_tx.send(text(&protocol::ServerMsg::Pong)).await.is_err() {
                        break;
                    }
                    continue;
                }
                event = events_rx.recv() => event,
            };
            match event {
                Ok(ev) => {
                    if let Some(msg) = protocol::event_to_server_msg(&ev, endpoint, &perms_w)
                        && ws_tx.send(text(&msg)).await.is_err()
                    {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    // Fell behind: request a fresh snapshot to resync, never
                    // block peers or the desk.
                    debug!(conn = id, skipped = n, "WS: lagged, requesting resync");
                    let connected = desk_live(&ctx_w, &*ctx_w.state.read().await);
                    let status = protocol::ServerMsg::ConsoleStatus { connected };
                    if ws_tx.send(text(&status)).await.is_err() {
                        break;
                    }
                    let _ = commands_w
                        .send(MonitorCommand::RequestState {
                            client_name: name_w.clone(),
                            endpoint,
                        })
                        .await;
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    // 6. Read loop: socket → commands. Runs until the client goes away.
    let mut link = LinkDelay::new(Instant::now());
    loop {
        tokio::select! {
            // First, or frames already received would be read before it.
            biased;
            () = replaced.cancelled() => {
                debug!(conn = id, "WS: replaced by the page's new connection");
                break;
            }
            // The write task sends the Close frame; wait for it below.
            () = shutdown.cancelled() => break,
            // If the write task ends (socket send failed, or the Close frame
            // went out on shutdown), tear down.
            _ = &mut write => break,
            frame = ws_rx.next() => {
                match frame {
                    Some(Ok(Message::Text(t))) => {
                        let held_up = serde_json::from_str::<SentAt>(&t)
                            .ok()
                            .and_then(|sent| sent.t)
                            .is_some_and(|at| link.frame(Instant::now(), at));
                        match serde_json::from_str::<protocol::ClientMsg>(&t) {
                            Ok(protocol::ClientMsg::Heartbeat)
                            | Ok(protocol::ClientMsg::Hello { .. }) => {
                                // Keep-alive: refresh liveness so the 20 Hz poll
                                // keeps scanning this client's auxes, and pick
                                // up any change to the profile (see `perms_tx`).
                                let fresh = {
                                    let mut mgr = ctx.manager.write().await;
                                    mgr.update_last_seen(&perms.name, endpoint);
                                    protocol::authenticate(mgr.find_by_name(&perms.name), pin.as_deref())
                                };
                                let changed = match (&fresh, &*perms_tx.borrow()) {
                                    (Ok(new), Ok(old)) => new != old,
                                    (Err(_), Err(_)) => false,
                                    _ => true,
                                };
                                if changed {
                                    let _ = perms_tx.send_replace(fresh);
                                }
                                answer.notify_one();
                            }
                            Ok(msg) => {
                                if held_up && !matches!(msg, protocol::ClientMsg::RequestState) {
                                    // The page reconnects and shows the real levels.
                                    info!(conn = id, name = %perms.name, "WS: moves held up by a dead link; closing");
                                    break;
                                }
                                if let Some(cmd) = protocol::to_command(&msg, &perms.name, endpoint) {
                                    let _ = ctx.commands.send(cmd).await;
                                }
                            }
                            Err(_) => debug!(conn = id, "WS: ignoring malformed message"),
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(_)) => {} // ping/pong/binary
                    Some(Err(_)) => break,
                }
            }
        }
    }

    forget_page(&pages, page.as_deref(), id);
    stop_write_task(write, shutdown.is_cancelled()).await;
    info!(conn = id, name = %perms.name, "WS: monitor client disconnected");
}

fn lock_pages(
    pages: &Pages,
) -> std::sync::MutexGuard<'_, HashMap<String, (u64, CancellationToken)>> {
    pages.lock().unwrap_or_else(|e| e.into_inner())
}

/// Drop the page's entry, unless a newer connection has taken it over.
fn forget_page(pages: &Pages, page: Option<&str>, id: u64) {
    let Some(page) = page else { return };
    let mut pages = lock_pages(pages);
    if pages.get(page).is_some_and(|(current, _)| *current == id) {
        pages.remove(page);
    }
}

/// "Connected" = a live link (healthy/idle ping) and not in offline mode, not
/// merely that a session was started.
fn desk_live(ctx: &WebContext, state: &ConsoleState) -> bool {
    state.health.is_live() && !ctx.offline_mode.load(Ordering::Relaxed)
}

/// The `Welcome` for `perms`: its permissions, plus the desk's input count and
/// whether its link is live.
async fn welcome(ctx: &WebContext, perms: &protocol::ClientPerms) -> protocol::ServerMsg {
    let (input_count, console_connected) = {
        let st = ctx.state.read().await;
        (st.config.input_channel_count, desk_live(ctx, &st))
    };
    protocol::ServerMsg::Welcome {
        client_name: perms.name.clone(),
        permitted_auxes: perms.permitted_auxes.clone(),
        visible_inputs: perms.visible_inputs.clone(),
        input_count,
        console_connected,
    }
}

/// End a session's write task. On shutdown it is sending the Close frame, so
/// give it up to a second first, unless it has already finished: the read
/// loop may have polled its handle to completion, and polling a finished
/// `JoinHandle` again panics (audit R1).
async fn stop_write_task(mut write: tokio::task::JoinHandle<()>, shutting_down: bool) {
    if shutting_down && !write.is_finished() {
        let _ = tokio::time::timeout(Duration::from_secs(1), &mut write).await;
    }
    write.abort();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::console::monitor_event::ClientStateSnapshot;
    use crate::model::config::ConsoleConfig;
    use crate::model::monitor::MonitorClient;
    use tokio_tungstenite::connect_async;
    use tokio_tungstenite::tungstenite::Message as TMsg;

    /// Read the next text frame as JSON, failing the test on timeout/non-text.
    /// Heartbeat answers are skipped.
    async fn recv_json<S>(ws: &mut S) -> serde_json::Value
    where
        S: futures_util::Stream<Item = Result<TMsg, tokio_tungstenite::tungstenite::Error>> + Unpin,
    {
        loop {
            let json = recv_any_json(ws).await;
            if json["type"] != "pong" {
                return json;
            }
        }
    }

    /// As [`recv_json`], heartbeat answers included.
    async fn recv_any_json<S>(ws: &mut S) -> serde_json::Value
    where
        S: futures_util::Stream<Item = Result<TMsg, tokio_tungstenite::tungstenite::Error>> + Unpin,
    {
        loop {
            match tokio::time::timeout(Duration::from_secs(2), ws.next()).await {
                Ok(Some(Ok(TMsg::Text(t)))) => return serde_json::from_str(t.as_str()).unwrap(),
                Ok(Some(Ok(_))) => continue, // skip ping/pong
                other => panic!("expected a text frame, got {other:?}"),
            }
        }
    }

    /// Audit M17: a logged-in browser is told when the server shuts down
    /// (Disconnect), so it reconnects instead of talking into a dead server.
    #[tokio::test]
    async fn sessions_close_when_the_server_stops() {
        let mut mgr = MonitorManager::new();
        mgr.add_client(MonitorClient::new("Drummer".into(), vec![1], vec![]));
        let (cmd_tx, _cmd_rx) = mpsc::channel::<MonitorCommand>(64);
        let (events_tx, _) = broadcast::channel::<MonitorStateEvent>(64);
        let ctx = WebContext {
            state: Arc::new(RwLock::new(ConsoleState::new(ConsoleConfig::default()))),
            manager: Arc::new(RwLock::new(mgr)),
            commands: cmd_tx,
            events: events_tx,
            offline_mode: Arc::new(AtomicBool::new(false)),
            conn_counter: Arc::new(AtomicU64::new(0)),
            cue_manager: Arc::new(RwLock::new(CueManager::new(Default::default()))),
            macro_manager: Arc::new(RwLock::new(MacroManager::new())),
        };
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        let shutdown = CancellationToken::new();
        start_web_server(addr, shutdown.clone(), Vec::new(), ctx)
            .await
            .unwrap();

        let (mut ws, _) = connect_async(format!("ws://127.0.0.1:{port}/ws"))
            .await
            .unwrap();
        ws.send(TMsg::Text(r#"{"type":"hello","name":"Drummer"}"#.into()))
            .await
            .unwrap();
        assert_eq!(recv_json(&mut ws).await["type"].as_str(), Some("welcome"));

        shutdown.cancel();
        let closed = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match ws.next().await {
                    Some(Ok(TMsg::Close(frame))) => return frame.map(|f| u16::from(f.code)),
                    Some(Ok(_)) => continue,
                    _ => return None,
                }
            }
        })
        .await
        .expect("the session should end when the server stops");
        assert_eq!(
            closed,
            Some(1001),
            "a Close frame saying the server went away"
        );
    }

    /// Each heartbeat is answered, and a change of the desk link reaches every
    /// browser.
    #[tokio::test]
    async fn heartbeats_are_answered_and_the_desk_link_is_reported() {
        let mut mgr = MonitorManager::new();
        mgr.add_client(MonitorClient::new("Drummer".into(), vec![1], vec![]));
        let (url, events_tx, _cmd_rx) = serve(mgr).await;
        let (mut ws, _) = connect_async(url).await.unwrap();
        ws.send(TMsg::Text(r#"{"type":"hello","name":"Drummer"}"#.into()))
            .await
            .unwrap();
        let welcome = recv_any_json(&mut ws).await;
        assert_eq!(welcome["console_connected"], false);
        for _ in 0..2 {
            ws.send(TMsg::Text(r#"{"type":"heartbeat"}"#.into()))
                .await
                .unwrap();
            assert_eq!(recv_any_json(&mut ws).await["type"], "pong");
        }
        events_tx
            .send(MonitorStateEvent::ConsoleLink { connected: true })
            .unwrap();
        let status = recv_any_json(&mut ws).await;
        assert_eq!(status["type"], "console_status");
        assert_eq!(status["connected"], true);
    }

    /// A page that reconnects ends its old connection, so moves still on the
    /// way there don't land on top of newer ones. Other pages are left alone,
    /// also on the same profile.
    #[tokio::test]
    async fn a_reconnecting_page_ends_its_old_connection() {
        let mut mgr = MonitorManager::new();
        mgr.add_client(MonitorClient::new("Drummer".into(), vec![1], vec![]));
        let (url, _events_tx, mut cmd_rx) = serve(mgr).await;
        let mut sockets = Vec::new();
        for page in ["phone", "tablet", "phone"] {
            let (mut ws, _) = connect_async(&url).await.unwrap();
            let hello = format!(r#"{{"type":"hello","name":"Drummer","page":"{page}"}}"#);
            ws.send(TMsg::Text(hello.into())).await.unwrap();
            assert_eq!(recv_json(&mut ws).await["type"], "welcome");
            sockets.push(ws);
        }
        for (n, ws) in sockets.iter_mut().enumerate() {
            let set = format!(r#"{{"type":"set_send_on","input":{n},"aux":1,"on":true}}"#);
            let _ = ws.send(TMsg::Text(set.into())).await;
        }
        let mut inputs = Vec::new();
        while let Ok(Some(cmd)) =
            tokio::time::timeout(Duration::from_millis(300), cmd_rx.recv()).await
        {
            if let MonitorCommand::SetSendOn { input_ch, .. } = cmd {
                inputs.push(input_ch);
            }
        }
        inputs.sort_unstable();
        assert_eq!(inputs, vec![1, 2], "not the phone's first connection");
    }

    /// Moves that arrive in a burst after a long silence are old; a page that
    /// was only idle (its heartbeats keep coming) or throttled is not cut off
    /// for long.
    #[test]
    fn frames_held_up_by_a_dead_link_are_spotted() {
        let start = Instant::now();
        let mut link = LinkDelay::new(start);
        // The page's clock is not ours.
        let mut frame = |at: u64, sent: u64| {
            link.frame(
                start + Duration::from_millis(at),
                1_700_000_000_000.0 + sent as f64,
            )
        };
        assert!(!frame(20, 0));
        assert!(!frame(2500, 2000), "slow, but not held up");
        // A phone that slept: a long gap, then a fresh move.
        assert!(!frame(60_010, 60_000));
        // Sent into a dead link, delivered when it came back.
        assert!(frame(90_000, 70_000));
        assert!(frame(90_001, 80_000));
        assert!(!frame(90_020, 90_000), "sent after it");
    }

    /// Start a web server on a free port with these profiles. Returns the
    /// WebSocket URL, the event channel and the command stream.
    async fn serve(
        mgr: MonitorManager,
    ) -> (
        String,
        broadcast::Sender<MonitorStateEvent>,
        mpsc::Receiver<MonitorCommand>,
    ) {
        let (cmd_tx, cmd_rx) = mpsc::channel::<MonitorCommand>(64);
        let (events_tx, _) = broadcast::channel::<MonitorStateEvent>(64);
        let ctx = WebContext {
            state: Arc::new(RwLock::new(ConsoleState::new(ConsoleConfig::default()))),
            manager: Arc::new(RwLock::new(mgr)),
            commands: cmd_tx,
            events: events_tx.clone(),
            offline_mode: Arc::new(AtomicBool::new(false)),
            conn_counter: Arc::new(AtomicU64::new(0)),
            cue_manager: Arc::new(RwLock::new(CueManager::new(Default::default()))),
            macro_manager: Arc::new(RwLock::new(MacroManager::new())),
        };
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        start_web_server(addr, CancellationToken::new(), Vec::new(), ctx)
            .await
            .unwrap();
        (format!("ws://127.0.0.1:{port}/ws"), events_tx, cmd_rx)
    }

    /// Audit R1: when the read loop has already seen the write task finish
    /// (it sent the Close frame first), stopping it must not poll it again.
    #[tokio::test]
    async fn stopping_a_finished_write_task_does_not_panic() {
        let mut write = tokio::spawn(async {});
        (&mut write).await.unwrap(); // as the read loop's `select!` arm does
        tokio::spawn(stop_write_task(write, true))
            .await
            .expect("no JoinHandle polled after completion");
    }

    /// A profile edited while its browser is connected reaches it at the next
    /// heartbeat: a new Welcome with the new permissions, or, once the profile
    /// is gone, an auth error and a Close. They were fixed at login.
    #[tokio::test]
    async fn profile_changes_reach_a_connected_browser() {
        let mut mgr = MonitorManager::new();
        mgr.add_client(MonitorClient::new("Drummer".into(), vec![1], vec![]));
        let manager = Arc::new(RwLock::new(mgr));
        let (cmd_tx, _cmd_rx) = mpsc::channel::<MonitorCommand>(64);
        let (events_tx, _) = broadcast::channel::<MonitorStateEvent>(64);
        let ctx = WebContext {
            state: Arc::new(RwLock::new(ConsoleState::new(ConsoleConfig::default()))),
            manager: manager.clone(),
            commands: cmd_tx,
            events: events_tx,
            offline_mode: Arc::new(AtomicBool::new(false)),
            conn_counter: Arc::new(AtomicU64::new(0)),
            cue_manager: Arc::new(RwLock::new(CueManager::new(Default::default()))),
            macro_manager: Arc::new(RwLock::new(MacroManager::new())),
        };
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        start_web_server(addr, CancellationToken::new(), Vec::new(), ctx)
            .await
            .unwrap();
        let (mut ws, _) = connect_async(format!("ws://127.0.0.1:{port}/ws"))
            .await
            .unwrap();
        ws.send(TMsg::Text(r#"{"type":"hello","name":"Drummer"}"#.into()))
            .await
            .unwrap();
        let welcome = recv_json(&mut ws).await;
        assert_eq!(welcome["permitted_auxes"], serde_json::json!([1]));

        // The engineer gives the drummer aux 2 as well.
        manager
            .write()
            .await
            .find_by_name_mut("Drummer")
            .unwrap()
            .permitted_auxes = vec![1, 2];
        ws.send(TMsg::Text(r#"{"type":"heartbeat"}"#.into()))
            .await
            .unwrap();
        let welcome = recv_json(&mut ws).await;
        assert_eq!(welcome["type"].as_str(), Some("welcome"));
        assert_eq!(welcome["permitted_auxes"], serde_json::json!([1, 2]));

        // Then deletes the profile.
        manager
            .write()
            .await
            .clients
            .retain(|_, c| c.name != "Drummer");
        ws.send(TMsg::Text(r#"{"type":"heartbeat"}"#.into()))
            .await
            .unwrap();
        let error = recv_json(&mut ws).await;
        assert_eq!(error["type"].as_str(), Some("auth_error"));
        assert_eq!(error["reason"].as_str(), Some("unknown_client"));
        let closed = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match ws.next().await {
                    Some(Ok(TMsg::Close(_))) | None => return,
                    _ => continue,
                }
            }
        })
        .await;
        assert!(closed.is_ok(), "the session should close");
    }

    /// End-to-end WebSocket gate: Hello → Welcome → State, a fader move flows
    /// through as a command, and the optional PIN is enforced.
    #[tokio::test]
    async fn ws_handshake_state_command_and_pin_auth() {
        // Two profiles: Drummer (no PIN), Keys (PIN "1234"); both permit aux 1.
        let mut mgr = MonitorManager::new();
        mgr.add_client(MonitorClient::new("Drummer".into(), vec![1], vec![]));
        let mut keys = MonitorClient::new("Keys".into(), vec![1], vec![]);
        keys.pin = Some("1234".into());
        mgr.add_client(keys);

        let (cmd_tx, mut cmd_rx) = mpsc::channel::<MonitorCommand>(64);
        let (events_tx, _) = broadcast::channel::<MonitorStateEvent>(64);
        let ctx = WebContext {
            state: Arc::new(RwLock::new(ConsoleState::new(ConsoleConfig::default()))),
            manager: Arc::new(RwLock::new(mgr)),
            commands: cmd_tx,
            events: events_tx.clone(),
            offline_mode: Arc::new(AtomicBool::new(false)),
            conn_counter: Arc::new(AtomicU64::new(0)),
            cue_manager: Arc::new(RwLock::new(CueManager::new(Default::default()))),
            macro_manager: Arc::new(RwLock::new(MacroManager::new())),
        };

        // Grab a free port, then start the server on it.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        start_web_server(addr, CancellationToken::new(), Vec::new(), ctx)
            .await
            .unwrap();
        let url = format!("ws://127.0.0.1:{port}/ws");

        // Happy path: Drummer logs in (no PIN) → Welcome.
        let (mut ws, _) = connect_async(&url).await.unwrap();
        ws.send(TMsg::Text(r#"{"type":"hello","name":"Drummer"}"#.into()))
            .await
            .unwrap();
        let welcome = recv_json(&mut ws).await;
        assert_eq!(welcome["type"].as_str(), Some("welcome"));
        assert_eq!(welcome["client_name"].as_str(), Some("Drummer"));

        // The handler registers via a Connect command; play the engine and
        // publish a snapshot back to that endpoint.
        let endpoint = match cmd_rx.recv().await.unwrap() {
            MonitorCommand::Connect {
                client_name,
                endpoint,
            } => {
                assert_eq!(client_name, "Drummer");
                endpoint
            }
            other => panic!("expected Connect, got {other:?}"),
        };
        events_tx
            .send(MonitorStateEvent::ClientState {
                endpoint,
                snapshot: ClientStateSnapshot {
                    sends: vec![(5, 1, -6.0, 0.0, true)],
                    input_names: vec![],
                    aux_names: vec![],
                    aux_strips: vec![],
                },
            })
            .unwrap();
        let state = recv_json(&mut ws).await;
        assert_eq!(state["type"].as_str(), Some("state"));
        assert_eq!(state["sends"][0]["input"].as_u64(), Some(5));

        // A fader move flows through as a SetSendLevel command.
        ws.send(TMsg::Text(
            r#"{"type":"set_send","input":5,"aux":1,"field":"level","value":-3.0}"#.into(),
        ))
        .await
        .unwrap();
        match cmd_rx.recv().await.unwrap() {
            MonitorCommand::SetSendLevel {
                input_ch, aux_ch, ..
            } => assert_eq!((input_ch, aux_ch), (5, 1)),
            other => panic!("expected SetSendLevel, got {other:?}"),
        }

        // PIN enforced: rejected without it, accepted with the right one.
        let (mut ws_nopin, _) = connect_async(&url).await.unwrap();
        ws_nopin
            .send(TMsg::Text(r#"{"type":"hello","name":"Keys"}"#.into()))
            .await
            .unwrap();
        let err = recv_json(&mut ws_nopin).await;
        assert_eq!(err["type"].as_str(), Some("auth_error"));
        assert_eq!(err["reason"].as_str(), Some("pin_required"));

        let (mut ws_pin, _) = connect_async(&url).await.unwrap();
        ws_pin
            .send(TMsg::Text(
                r#"{"type":"hello","name":"Keys","pin":"1234"}"#.into(),
            ))
            .await
            .unwrap();
        let w = recv_json(&mut ws_pin).await;
        assert_eq!(w["type"].as_str(), Some("welcome"));
    }

    /// Send one raw HTTP request and read the reply until the server closes,
    /// as Go.dot's client does (it ignores `Content-Length`). Fails if the
    /// connection is still open after 2 s.
    async fn get_to_eof(port: u16, path: &str) -> (String, String) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let request =
            format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut reply = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), stream.read_to_end(&mut reply))
            .await
            .expect("the server should close the connection after answering")
            .unwrap();
        let reply = String::from_utf8(reply).unwrap();
        let (head, body) = reply.split_once("\r\n\r\n").expect("a head and a body");
        (head.to_string(), body.to_string())
    }

    /// Go.dot fetches `GET /s21` on the web port when the app declares
    /// itself: the description of the app's commands, with the show's
    /// snapshot names, cue numbers and macro names as their menus.
    #[tokio::test]
    async fn oscquery_description_is_served_and_the_connection_closes() {
        use crate::model::macro_def::MacroDef;
        use crate::model::snapshot::{Cue, ScopeTemplate, Snapshot, SnapshotData, SnapshotKind};

        let mut cues = CueManager::new(Default::default());
        let snapshot = Snapshot::new(
            "Verse 1".into(),
            ScopeTemplate::new("S".into(), vec![]),
            SnapshotData::new(),
            SnapshotKind::ApplyOnSave,
        );
        cues.snapshots.insert(snapshot.id, snapshot);
        cues.cue_list.cues.push(Cue::new(12.0, "Top".into()));
        let mut macros = MacroManager::new();
        let mute = MacroDef::new("Mute all".into(), vec![]);
        macros.macros.insert(mute.id, mute);

        let (cmd_tx, _cmd_rx) = mpsc::channel::<MonitorCommand>(64);
        let (events_tx, _) = broadcast::channel::<MonitorStateEvent>(64);
        let ctx = WebContext {
            state: Arc::new(RwLock::new(ConsoleState::new(ConsoleConfig::default()))),
            manager: Arc::new(RwLock::new(MonitorManager::new())),
            commands: cmd_tx,
            events: events_tx,
            offline_mode: Arc::new(AtomicBool::new(false)),
            conn_counter: Arc::new(AtomicU64::new(0)),
            cue_manager: Arc::new(RwLock::new(cues)),
            macro_manager: Arc::new(RwLock::new(macros)),
        };
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        start_web_server(addr, CancellationToken::new(), Vec::new(), ctx)
            .await
            .unwrap();

        let (head, body) = get_to_eof(port, "/s21").await;
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert!(
            head.to_ascii_lowercase().contains("connection: close"),
            "{head}"
        );
        let tree: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(tree["FULL_PATH"], "/s21");
        assert_eq!(
            tree["CONTENTS"]["snapshot"]["CONTENTS"]["recall"]["RANGE"][0]["VALS"],
            serde_json::json!(["Verse 1"])
        );
        assert_eq!(
            tree["CONTENTS"]["cue"]["CONTENTS"]["fire"]["RANGE"][0]["VALS"],
            serde_json::json!([12.0])
        );
        assert_eq!(
            tree["CONTENTS"]["macro"]["CONTENTS"]["fire"]["RANGE"][0]["VALS"],
            serde_json::json!(["Mute all"])
        );

        // A sub-path answers its subtree.
        let (head, body) = get_to_eof(port, "/s21/cue/go").await;
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        let go: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(go["FULL_PATH"], "/s21/cue/go");
        assert_eq!(go["ACCESS"], 2);

        // A path it does not describe is a 404, and still closes.
        let (head, _) = get_to_eof(port, "/s21/nothing/here").await;
        assert!(head.starts_with("HTTP/1.1 404"), "{head}");
    }
}
