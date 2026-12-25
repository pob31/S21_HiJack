use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::model::osc_log::OscLog;
use crate::osc::client::{ReceivedOscMessage, format_osc_args};
use crate::osc::ipad_client::{IpadClient, IpadSender};
use crate::osc::ipad_parse::{self, IpadConfigMessage, ParsedIpadMessage};

use super::connection::{DaemonState, doubt_mirrored};
use super::inbound::{self, InboundSource};
use super::ipad_handshake;
use super::mirror_sync::OfflineWatch;

/// No word from the console for this long, and the Mode 2 link asks for its
/// name, as the real iPad does.
const LINK_IDLE: Duration = Duration::from_secs(5);
/// How often it asks while no answer comes.
const LINK_QUERY_INTERVAL: Duration = Duration::from_secs(2);
/// Unanswered queries before the link counts as silent.
const LINK_MAX_UNANSWERED: u8 = 3;
/// How long an answer to the configuration queries may take. Asked again then,
/// a few times: without the bus types, faders are numbered by guess.
const CONFIG_ANSWER: Duration = Duration::from_secs(3);
const CONFIG_TRIES: u8 = 5;
/// How often the link checks itself.
const LINK_TICK: Duration = Duration::from_secs(1);

/// What the real iPad asks on connecting, less what the app has no use for.
const OPENING_QUERIES: &[&str] = &["/Console/Name/?", "/Snapshots/Current_Snapshot/?"];
/// What only the iPad protocol reports. Asked on connecting, and again of a
/// console that answers again. A cue may be fired right after Connect, so the
/// bus types, which number the desk's faders, go first.
const LINK_BACK_QUERIES: &[&str] = &[
    "/Console/Aux_Outputs/types/?",
    "/Console/Aux_Outputs/modes/?",
    "/Console/Group_Outputs/modes/?",
    "/Console/Input_Channels/modes/?",
    "/Console/Session/Filename/?",
];

/// Whether the console's iPad port answers (Mode 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IpadLinkState {
    Answering,
    /// It has not answered since the connection was made.
    NoReply,
    /// It answered before, and has stopped.
    Lost,
}

/// Told of every change of [`IpadLinkState`].
pub type IpadLinkReport = Box<dyn Fn(IpadLinkState) + Send + Sync>;

/// Mode 2: Direct iPad protocol connection.
///
/// Binds the local port and returns a sender for iPad-only commands at once.
/// A loop in the background asks for the configuration and mirrors iPad
/// protocol state from the first message on: cues can already be fired, so
/// nothing the desk says may be missed. `report` hears whether the console
/// answers at all.
///
/// `cancel` is the connection's token. Cancelling it stops the receive loop
/// (freeing the port) and the mirror loop. Without it, every Disconnect left
/// both running, still writing the mirror and propagating gangs and pan link
/// through the old senders, and every reconnect added another pair
/// (audit H2).
pub async fn connect_mode2(
    console_ipad_addr: SocketAddr,
    local_addr: SocketAddr,
    daemon: DaemonState,
    cancel: CancellationToken,
    interface_name: Option<&str>,
    osc_log: Option<OscLog>,
    report: IpadLinkReport,
) -> std::io::Result<IpadSender> {
    info!(%console_ipad_addr, "Mode 2: connecting to console iPad port...");

    let client = IpadClient::new(local_addr, console_ipad_addr, interface_name).await?;
    let (mut sender, rx) = client.into_parts_with_cancel(cancel.clone());
    // Outbound iPad sends (queries + engine writes) appear in the OSC Log.
    sender.set_log(osc_log.clone());
    sender.set_offline_flag(daemon.offline_mode.clone());

    let mut link = IpadLink::new(sender.clone(), report);
    link.open().await;
    tokio::spawn(ipad_state_mirror_loop(rx, daemon, osc_log, cancel, link));

    Ok(sender)
}

/// Watches whether the console's iPad port answers. UDP says nothing about it:
/// a port nobody listens on used to count as connected, and a link that
/// dropped later went unnoticed (audit 2026-12-25, console-link-4).
struct IpadLink {
    sender: IpadSender,
    report: IpadLinkReport,
    state: Option<IpadLinkState>,
    last_heard: Instant,
    last_query: Option<Instant>,
    unanswered: u8,
    offline: OfflineWatch,
    /// Whether the bus types and aux modes came since they were last asked for.
    has_types: bool,
    has_modes: bool,
    config_asked: Instant,
    config_tries: u8,
    /// When the desk was asked which snapshot it is on, until it answers.
    row_asked: Option<Instant>,
}

impl IpadLink {
    fn new(sender: IpadSender, report: IpadLinkReport) -> Self {
        Self {
            sender,
            report,
            state: None,
            last_heard: Instant::now(),
            last_query: None,
            unanswered: 0,
            offline: OfflineWatch::default(),
            has_types: false,
            has_modes: false,
            config_asked: Instant::now(),
            config_tries: 0,
            row_asked: None,
        }
    }

    /// The questions on connecting.
    async fn open(&mut self) {
        self.ask_config().await;
        if !self.sender.is_offline() {
            self.row_asked = Some(Instant::now());
        }
        self.ask(OPENING_QUERIES).await;
        // As the real iPad does.
        self.ask(&["/Meters/clear"]).await;
    }

    async fn ask_config(&mut self) {
        (self.has_types, self.has_modes) = (false, false);
        self.config_tries = 0;
        self.config_asked = Instant::now();
        self.ask(LINK_BACK_QUERIES).await;
    }

    fn note_config(&mut self, msg: &IpadConfigMessage) {
        match msg {
            IpadConfigMessage::OutputTypes { .. } => self.has_types = true,
            IpadConfigMessage::OutputModes { channel_type, .. }
                if channel_type == "Aux_Outputs" =>
            {
                self.has_modes = true;
            }
            _ => {}
        }
    }

    /// Whether a snapshot report is the answer to [`Self::open`] rather than a
    /// change. Late or without a question, it is a change.
    fn is_row_answer(&mut self) -> bool {
        self.row_asked
            .take()
            .is_some_and(|at| at.elapsed() < CONFIG_ANSWER)
    }

    fn set_state(&mut self, state: IpadLinkState) {
        if self.state.replace(state) == Some(state) {
            return;
        }
        match state {
            IpadLinkState::Answering => info!("Mode 2: the console's iPad port answers"),
            IpadLinkState::NoReply => warn!("Mode 2: no reply from the console's iPad port"),
            IpadLinkState::Lost => warn!("Mode 2: the console's iPad port has stopped answering"),
        }
        (self.report)(state);
    }

    /// The console said something.
    async fn heard(&mut self) {
        self.last_heard = Instant::now();
        self.last_query = None;
        self.unanswered = 0;
        let before = self.state;
        self.set_state(IpadLinkState::Answering);
        // The first answer is to the queries sent on connecting.
        if matches!(before, Some(IpadLinkState::NoReply | IpadLinkState::Lost)) {
            self.ask_config().await;
        }
    }

    async fn tick(&mut self, daemon: &DaemonState) {
        let back_online = self.offline.back_online(&daemon.offline_mode);
        if self.sender.is_offline() || back_online {
            self.last_heard = Instant::now();
            self.last_query = None;
            self.unanswered = 0;
            // The bus modes may have changed, or never been read.
            if back_online {
                self.ask_config().await;
            }
            return;
        }
        if !(self.has_types && self.has_modes)
            && self.config_tries < CONFIG_TRIES
            && self.config_asked.elapsed() >= CONFIG_ANSWER
        {
            self.config_tries += 1;
            self.config_asked = Instant::now();
            self.ask(LINK_BACK_QUERIES).await;
        }
        if self.last_heard.elapsed() < LINK_IDLE
            || self
                .last_query
                .is_some_and(|at| at.elapsed() < LINK_QUERY_INTERVAL)
        {
            return;
        }
        if self.unanswered >= LINK_MAX_UNANSWERED {
            match self.state {
                Some(IpadLinkState::Answering) => {
                    self.set_state(IpadLinkState::Lost);
                    // Only this link carries these, so they may have moved
                    // unseen.
                    doubt_mirrored(daemon, |a| a.parameter.to_gp_osc_suffix().is_none()).await;
                }
                None => self.set_state(IpadLinkState::NoReply),
                Some(IpadLinkState::NoReply | IpadLinkState::Lost) => {}
            }
        }
        self.unanswered = self.unanswered.saturating_add(1);
        self.last_query = Some(Instant::now());
        self.ask(&["/Console/Name/?"]).await;
    }

    async fn ask(&self, queries: &[&str]) {
        for query in queries {
            if let Err(e) = self.sender.send(query, vec![]).await {
                debug!(query, "Mode 2: query not sent: {e}");
            }
        }
    }
}

/// Mode 3: Two-socket iPad proxy.
///
/// Console-side socket: bound to `local_console_addr`, sends to `console_ipad_addr`
/// iPad-side socket: bound to `ipad_listen_addr`, sends to `ipad_target`
///
/// `ipad_target` is the pinned iPad address — there is no autodiscovery; the
/// caller must supply the IP (the DiGiCo iPad app shows it).
///
/// Starts forwarding immediately without blocking on a handshake.
/// All traffic is logged and captured into the state mirror.
#[allow(clippy::too_many_arguments)]
pub async fn connect_mode3_proxy(
    console_ipad_addr: SocketAddr,
    local_console_addr: SocketAddr,
    ipad_listen_addr: SocketAddr,
    ipad_target: SocketAddr,
    daemon: DaemonState,
    cancel: tokio_util::sync::CancellationToken,
    interface_name: Option<String>,
    osc_log: Option<OscLog>,
) -> std::io::Result<IpadSender> {
    info!(
        %console_ipad_addr,
        %local_console_addr,
        %ipad_listen_addr,
        %ipad_target,
        "Mode 3: setting up two-socket iPad proxy..."
    );

    // Socket 1: Console-side (daemon ↔ console) — raw UDP, interface-bound.
    // Enlarged buffers: this socket receives the console's initial flood, which
    // can overflow the default OS receive buffer and silently drop datagrams.
    let console_socket = crate::ui::net_interfaces::create_bound_udp_socket_buffered(
        local_console_addr,
        interface_name.as_deref(),
        crate::ui::net_interfaces::PROXY_SOCKET_BUFFER_BYTES,
    )
    .await?;
    let actual_console = console_socket.local_addr()?;
    info!(%actual_console, %console_ipad_addr, "Mode 3: console-side socket bound");
    let console_socket = std::sync::Arc::new(console_socket);

    // Also create an IpadSender for snapshot engine use (sends via same socket).
    // Engine-originated sends (snapshot/gang/macro writes to the console) are
    // logged as iPad → Console; the proxy's own forwards are logged in
    // `log_and_capture_packet`.
    let mut ipad_sender = IpadSender::for_connection(&console_socket, console_ipad_addr);
    ipad_sender.set_connection_token(cancel.clone());
    ipad_sender.set_log(osc_log.clone());

    // Socket 2: iPad-side (daemon ↔ iPad) — raw UDP, interface-bound.
    // Enlarged buffers to match the console side (see above).
    let ipad_socket = crate::ui::net_interfaces::create_bound_udp_socket_buffered(
        ipad_listen_addr,
        interface_name.as_deref(),
        crate::ui::net_interfaces::PROXY_SOCKET_BUFFER_BYTES,
    )
    .await?;
    let actual_listen = ipad_socket.local_addr()?;
    info!(%actual_listen, "Mode 3: iPad-side socket listening");
    let ipad_socket = std::sync::Arc::new(ipad_socket);

    // Decouple state-mirror updates from the proxy hot path: the proxy
    // forwards bytes immediately and `try_send`s captures into a channel;
    // a dedicated task drains the channel and updates `state` /
    // `dirty_tracker` independently. Bounded buffer drops captures under
    // backpressure rather than slowing forwarding (mirror staleness >
    // forwarding latency for a high-volume Mode 3 stream).
    // Headroom for the one-time connect flood (faders/levels). Meters are
    // excluded from capture in `proxy_direction`, so this only has to absorb the
    // transient state dump, not the continuous meter stream.
    let (capture_tx, capture_rx) = mpsc::channel::<ProxyCapture>(2048);

    let capture_daemon = daemon.clone();
    let capture_cancel = cancel.clone();
    let capture_log = osc_log.clone();
    tokio::spawn(async move {
        state_capture_loop(capture_rx, capture_daemon, capture_cancel, capture_log).await;
    });

    // Start forwarding immediately (no handshake). Each direction is its own
    // task so neither can starve the other's recv: forwarding the console's
    // initial flood (C→I) no longer delays draining the iPad-side socket (and
    // vice versa), which is what was overflowing the kernel recv buffer and
    // dropping matrix/bus responses on the first connection.
    let offline_c2i = daemon.offline_mode.clone();
    let offline_i2c = daemon.offline_mode.clone();
    let cancel_c2i = cancel.clone();
    let cancel_i2c = cancel;
    let capture_tx_c2i = capture_tx.clone();
    let capture_tx_i2c = capture_tx;
    let log_c2i = osc_log.clone();
    let log_i2c = osc_log;

    let cs_c2i = console_socket.clone(); // C→I recv side
    let is_c2i = ipad_socket.clone(); // C→I send side
    let is_i2c = ipad_socket; // I→C recv side
    let cs_i2c = console_socket; // I→C send side

    // Console → daemon → iPad
    tokio::spawn(async move {
        proxy_direction(
            cs_c2i,
            is_c2i,
            console_ipad_addr.ip(),
            ipad_target,
            capture_tx_c2i,
            offline_c2i,
            cancel_c2i,
            "C→I",
            log_c2i,
        )
        .await;
    });

    // iPad → daemon → console
    tokio::spawn(async move {
        proxy_direction(
            is_i2c,
            cs_i2c,
            ipad_target.ip(),
            console_ipad_addr,
            capture_tx_i2c,
            offline_i2c,
            cancel_i2c,
            "I→C",
            log_i2c,
        )
        .await;
    });

    Ok(ipad_sender)
}

/// One captured packet: raw bytes plus the direction that produced them.
/// Sent from `proxy_direction` to `state_capture_loop` over a bounded channel.
struct ProxyCapture {
    bytes: Vec<u8>,
    direction: &'static str,
}

/// Drain captures from the proxy and update the state mirror / dirty tracker /
/// snapshot-follow channel. Runs as a separate task so that state contention
/// (snapshot engine writes, UI reads, gang propagation) cannot delay the
/// raw byte forwarding in the `proxy_direction` tasks.
async fn state_capture_loop(
    mut rx: mpsc::Receiver<ProxyCapture>,
    daemon: DaemonState,
    cancel: tokio_util::sync::CancellationToken,
    osc_log: Option<OscLog>,
) {
    info!("Mode 3 state-capture loop started");
    loop {
        tokio::select! {
            () = cancel.cancelled() => break,
            msg = rx.recv() => match msg {
                Some(capture) => {
                    log_and_capture_packet(
                        &capture.bytes,
                        capture.direction,
                        &daemon,
                        &osc_log,
                    )
                    .await;
                }
                None => break,
            },
        }
    }
    info!("Mode 3 state-capture loop ended");
}

/// Background loop for Mode 2: mirrors iPad protocol messages into ConsoleState.
async fn ipad_state_mirror_loop(
    mut rx: tokio::sync::mpsc::Receiver<ReceivedOscMessage>,
    daemon: DaemonState,
    osc_log: Option<OscLog>,
    cancel: CancellationToken,
    mut link: IpadLink,
) {
    info!("iPad state mirror loop started");
    let row_before = daemon.state.read().await.current_console_snapshot;
    let mut tick = tokio::time::interval(LINK_TICK);
    loop {
        // `biased`: once cancelled, stop even if messages are still queued.
        let msg = tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            _ = tick.tick() => {
                link.tick(&daemon).await;
                continue;
            }
            msg = rx.recv() => match msg {
                Some(msg) => msg,
                None => break,
            },
        };
        if daemon.offline_mode.load(Ordering::Relaxed) {
            debug!(path = %msg.path, "iPad mirror: dropped (offline mode)");
            continue;
        }
        link.heard().await;
        // Validate channel numbers against the live config so a buggy /
        // mis-configured peer can't pollute the mirror with bogus channels.
        let config_snapshot = daemon.state.read().await.config.clone();
        let parsed = ipad_parse::parse_ipad_message_with_config(
            &msg.path,
            &msg.args,
            Some(&config_snapshot),
        );
        // Log inbound iPad traffic (Console → iPad). Skip high-frequency
        // meters so the log isn't flooded.
        if let Some(ref log) = osc_log {
            if !matches!(parsed, ParsedIpadMessage::MeterValues(_)) {
                log.log_ipad_in(&msg.path, &format_osc_args(&msg.args));
            }
        }
        match parsed {
            ParsedIpadMessage::ParameterUpdate(addr, value) => {
                // Full shared side-effect chain (mirror, dirty screening,
                // operator override, gang + pan-link propagation, macro
                // learn) — same as the GP loop. Historically this loop
                // only mirrored + dirty-marked, so a desk move seen via
                // the iPad protocol never gang-propagated.
                inbound::apply_inbound_parameter(&daemon, &addr, &value, InboundSource::Pad).await;
            }
            ParsedIpadMessage::SnapshotInfo { current } => {
                debug!(current, "iPad mirror: console snapshot is now {current}");
                let prev = {
                    let mut s = daemon.state.write().await;
                    let p = s.current_console_snapshot;
                    if link.is_row_answer() {
                        // Where the desk is, not a change to follow. What
                        // GP OSC has reported since is newer.
                        if p == row_before {
                            s.current_console_snapshot = Some(current);
                        }
                        continue;
                    }
                    s.current_console_snapshot = Some(current);
                    p
                };
                // Notify the follow-mode dispatcher only on actual changes.
                if prev != Some(current) {
                    if let Some(tx) = &daemon.console_snapshot_tx {
                        let _ = tx.try_send(current);
                    }
                }
            }
            ParsedIpadMessage::MeterValues(_) => {
                // Meters are high-frequency — skip state updates
            }
            ParsedIpadMessage::ConfigResponse(cfg_msg) => {
                // Mirror runtime config pushes — e.g. when an aux is
                // reconfigured stereo↔mono the console resends
                // `/Console/Aux_Outputs/modes` and the Pan Link tab's
                // aux-mode read needs to follow.
                debug!(?cfg_msg, "iPad mirror: config update");
                link.note_config(&cfg_msg);
                let mut s = daemon.state.write().await;
                ipad_handshake::apply_mode2_config(&mut s.config, &cfg_msg);
            }
            _ => {
                debug!(path = msg.path, "iPad mirror: non-parameter message");
            }
        }
    }
    info!("iPad state mirror loop ended");
}

/// One direction of the Mode 3 raw proxy: recv on `recv_socket` from `peer`,
/// forward to `dest` on `send_socket`, then best-effort enqueue a capture.
/// Packets from any other host are dropped, and receive errors never end the
/// direction (audit M9).
///
/// Runs as its own task (one per direction) so the two directions never compete
/// for drain time — forwarding the console's initial flood no longer starves
/// the iPad-side recv (and vice versa), which is what was overflowing the kernel
/// recv buffer and dropping matrix/bus responses. Parsing is offloaded to
/// `state_capture_loop` via `capture_tx` so state-mirror contention (snapshot
/// engine writes, UI reads, gang propagation) cannot delay byte forwarding here.
async fn proxy_direction(
    recv_socket: std::sync::Arc<tokio::net::UdpSocket>,
    send_socket: std::sync::Arc<tokio::net::UdpSocket>,
    peer: std::net::IpAddr,
    dest: SocketAddr,
    capture_tx: mpsc::Sender<ProxyCapture>,
    offline_mode: Arc<AtomicBool>,
    cancel: tokio_util::sync::CancellationToken,
    direction: &'static str,
    osc_log: Option<OscLog>,
) {
    info!(%dest, direction, "Mode 3 proxy direction started");

    let mut buf = vec![0u8; 65536];
    let mut forwarded: u64 = 0;
    let mut capture_drops: u64 = 0;

    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                info!(direction, forwarded, capture_drops, "Mode 3 proxy direction cancelled");
                break;
            }

            result = recv_socket.recv_from(&mut buf) => {
                match result {
                    Ok((size, src)) => {
                        if src.ip() != peer {
                            debug!(direction, %src, "Proxy: ignored a packet from an unexpected host");
                            continue;
                        }
                        if offline_mode.load(Ordering::Relaxed) {
                            debug!(direction, "Mode 3 forward dropped (offline mode)");
                            continue;
                        }

                        // Forward FIRST so state-mirror contention can't delay
                        // the byte path — capture happens off the hot path.
                        let sent = send_socket.send_to(&buf[..size], dest);
                        match crate::osc::client::bounded_send(sent).await {
                            Ok(()) => {
                                forwarded += 1;
                                if forwarded <= 5 {
                                    debug!(direction, forwarded, size, %dest, "Proxy forwarded {size} bytes to {dest}");
                                }
                            }
                            Err(e) => {
                                static SEND: crate::logging::LogThrottle =
                                    crate::logging::LogThrottle::new(Duration::from_secs(10));
                                if let Some(held_back) = SEND.allow() {
                                    warn!(direction, %dest, held_back, "Proxy send failed: {e}");
                                }
                            }
                        }

                        // The console's continuous `/Meters/values` stream is the
                        // dominant load and is never mirrored (state ignores it),
                        // so don't even allocate + enqueue it for capture — that
                        // keeps the capture channel free for keepalive / control
                        // traffic and keeps this recv loop lean during the flood.
                        // Meters are still forwarded above; only parse/log/state
                        // is skipped. (Faders/levels are NOT skipped.)
                        if buf[..size].starts_with(b"/Meters/values") {
                            continue;
                        }

                        // Best-effort enqueue for state capture. Channel-full
                        // means the capture task is lagging — drop the capture
                        // (mirror briefly stale) rather than block the proxy.
                        if capture_tx
                            .try_send(ProxyCapture {
                                bytes: buf[..size].to_vec(),
                                direction,
                            })
                            .is_err()
                        {
                            capture_drops = capture_drops.saturating_add(1);
                            if capture_drops.is_power_of_two() {
                                warn!(direction, capture_drops, "Mode 3 capture channel full — state mirror is lagging");
                                // Surface the drop in the OSC log so the operator
                                // can see exactly when the proxy fell behind.
                                if let Some(ref log) = osc_log {
                                    let note = format!("{capture_drops} packets dropped from log/mirror");
                                    if direction == "I→C" {
                                        log.log_ipad_out("⚠ proxy log overflow", &note);
                                    } else {
                                        log.log_ipad_in("⚠ proxy log overflow", &note);
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => {
                        // Keep proxying. This used to cancel the connection's
                        // shared token, taking the GP link down with it.
                        if let Some(pause) = crate::osc::client::recv_error_pause(&e) {
                            tokio::select! {
                                _ = cancel.cancelled() => break,
                                _ = tokio::time::sleep(pause) => {}
                            }
                        }
                    }
                }
            }
        }
    }
    info!(direction, "Mode 3 proxy direction ended");
}

/// Note that the iPad asked the desk for a control's value. The queries about
/// the console itself are its keep-alive and say nothing about controls.
fn note_ipad_query(daemon: &DaemonState, direction: &str, path: &str) {
    if direction == "I→C" && path.ends_with("/?") && !path.starts_with("/Console/") {
        daemon.mirror_sync().ipad_asked();
    }
}

/// Best-effort parse and log a raw packet. Captures parameter updates into state.
async fn log_and_capture_packet(
    data: &[u8],
    direction: &str,
    daemon: &DaemonState,
    osc_log: &Option<OscLog>,
) {
    // Try standard OSC first (alignment-tolerant — SD/Quantum and the iPad
    // link emit packets whose length is not a multiple of 4).
    if let Some(packet) = crate::osc::decode_udp_tolerant(data) {
        let messages = flatten_packet(packet);
        // Snapshot the config once for this packet's worth of messages.
        let config_snapshot = daemon.state.read().await.config.clone();
        for msg in messages {
            let parsed = ipad_parse::parse_ipad_message_with_config(
                &msg.path,
                &msg.args,
                Some(&config_snapshot),
            );
            // Log proxied iPad traffic, mapping the wire direction:
            // I→C = iPad → Console, C→I = Console → iPad. Skip meters.
            if let Some(log) = osc_log {
                if !matches!(parsed, ParsedIpadMessage::MeterValues(_)) {
                    let args = format_osc_args(&msg.args);
                    if direction == "I→C" {
                        log.log_ipad_out(&msg.path, &args);
                    } else {
                        log.log_ipad_in(&msg.path, &args);
                    }
                }
            }
            note_ipad_query(daemon, direction, &msg.path);
            match &parsed {
                ParsedIpadMessage::ParameterUpdate(addr, value) => {
                    debug!(%addr, %value, "Proxy {direction}: param");
                    // Full shared side-effect chain — same as the GP and
                    // Mode-2 loops. I→C carries the real iPad operator's
                    // moves, C→I carries the desk surface's; both are
                    // operator input (engine-write echoes are screened by
                    // the SentLog inside the chain).
                    //
                    // Except that the desk also answers the iPad's queries,
                    // one for every control when the iPad app connects.
                    if direction == "C→I" {
                        let mirrored = daemon.state.read().await.get(addr).is_some();
                        daemon.mirror_sync().overheard(addr, mirrored);
                    }
                    inbound::apply_inbound_parameter(daemon, addr, value, InboundSource::Pad).await;
                }
                ParsedIpadMessage::SnapshotInfo { current } => {
                    debug!(
                        current,
                        "Proxy {direction}: console snapshot is now {current}"
                    );
                    let prev = {
                        let mut s = daemon.state.write().await;
                        let p = s.current_console_snapshot;
                        s.current_console_snapshot = Some(*current);
                        p
                    };
                    if prev != Some(*current) {
                        if let Some(tx) = &daemon.console_snapshot_tx {
                            let _ = tx.try_send(*current);
                        }
                    }
                }
                ParsedIpadMessage::ConfigResponse(cfg) => {
                    info!(?cfg, "Proxy {direction}: config");
                    // Same as the Mode-2 mirror loop: track live config
                    // pushes (aux-mode reconfig, name/serial/session
                    // changes, channel-count changes) so config-driven
                    // UI (Pan Link, Setup, …) follows the desk in real
                    // time instead of needing a reconnect.
                    let mut s = daemon.state.write().await;
                    ipad_handshake::apply_config_message(&mut s.config, cfg);
                }
                _ => {
                    debug!(path = msg.path, "Proxy {direction}: {}", msg.path);
                }
            }
        }
    } else if let Some(msg) = parse_bare_path(data) {
        // DiGiCo bare-path query (path + null, no type tag). Log it too so the
        // OSC log isn't blind to the non-standard packets the proxy moves.
        debug!(path = msg.path, "Proxy {direction}: bare query");
        note_ipad_query(daemon, direction, &msg.path);
        if let Some(log) = osc_log {
            if direction == "I→C" {
                log.log_ipad_out(&msg.path, "");
            } else {
                log.log_ipad_in(&msg.path, "");
            }
        }
    } else {
        let hex: String = data[..data.len().min(32)]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<Vec<_>>()
            .join(" ");
        debug!(size = data.len(), %hex, "Proxy {direction}: raw ({} bytes)", data.len());
        // Surface undecodable packets in the OSC log as well, with a byte count
        // and a short hex preview, so nothing the proxy forwards is invisible.
        if let Some(log) = osc_log {
            let note = format!("{hex} ({} bytes)", data.len());
            if direction == "I→C" {
                log.log_ipad_out("‹raw›", &note);
            } else {
                log.log_ipad_in("‹raw›", &note);
            }
        }
    }
}

/// Try to parse a bare path packet (DiGiCo non-standard: just path + null, no type tag).
fn parse_bare_path(data: &[u8]) -> Option<ReceivedOscMessage> {
    // Must start with '/'
    if data.first() != Some(&b'/') {
        return None;
    }
    // Find null terminator
    let null_pos = data.iter().position(|&b| b == 0)?;
    let path = std::str::from_utf8(&data[..null_pos]).ok()?;
    Some(ReceivedOscMessage {
        path: path.to_string(),
        args: vec![],
    })
}

/// Flatten an OSC packet (message or bundle) into a Vec of messages.
fn flatten_packet(packet: rosc::OscPacket) -> Vec<ReceivedOscMessage> {
    let mut out = Vec::new();
    match packet {
        rosc::OscPacket::Message(msg) => {
            out.push(ReceivedOscMessage {
                path: msg.addr,
                args: msg.args,
            });
        }
        rosc::OscPacket::Bundle(bundle) => {
            for p in bundle.content {
                out.extend(flatten_packet(p));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// After Disconnect the Mode 2 mirror loop must stop, even while messages
    /// keep arriving. It used to run forever, writing the mirror and
    /// propagating through the old senders (audit H2).
    #[tokio::test]
    async fn mirror_loop_stops_when_the_connection_is_cancelled() {
        use crate::model::channel::ChannelId;
        use crate::model::config::ConsoleConfig;
        use crate::model::parameter::{ParameterAddress, ParameterPath, ParameterValue};
        use crate::model::state::ConsoleState;
        use rosc::OscType;
        use tokio::sync::RwLock;

        let state = Arc::new(RwLock::new(ConsoleState::new(ConsoleConfig::default())));
        let daemon =
            crate::console::connection::test_support::daemon_with_state(state.clone()).await;
        let (tx, rx) = mpsc::channel(8);
        let cancel = CancellationToken::new();
        let link = IpadLink::new(
            IpadSender::from_socket(
                Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap()),
                "127.0.0.1:9".parse().unwrap(),
            ),
            Box::new(|_| {}),
        );
        let task = tokio::spawn(ipad_state_mirror_loop(
            rx,
            daemon,
            None,
            cancel.clone(),
            link,
        ));

        let fader = |db: f32| ReceivedOscMessage {
            path: "/Input_Channels/1/fader".into(),
            args: vec![OscType::Float(db)],
        };
        let addr = ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::Fader,
        };

        // Live: a message reaches the mirror.
        tx.send(fader(-10.0)).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while state.read().await.get(&addr) != Some(&ParameterValue::Float(-10.0)) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the live loop should mirror the fader");

        // Disconnect: the loop ends and drops its receiver.
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("the mirror loop should end once cancelled")
            .unwrap();
        assert!(tx.send(fader(-20.0)).await.is_err());
        assert_eq!(
            state.read().await.get(&addr),
            Some(&ParameterValue::Float(-10.0))
        );
    }

    /// A desk's iPad port on loopback that answers name and mode queries while
    /// `on`, and the Mode 2 link to it.
    struct Desk {
        on: Arc<AtomicBool>,
        asked: Arc<std::sync::Mutex<Vec<String>>>,
        daemon: DaemonState,
        reports: mpsc::UnboundedReceiver<IpadLinkState>,
        cancel: CancellationToken,
    }

    impl Drop for Desk {
        fn drop(&mut self) {
            self.cancel.cancel();
        }
    }

    impl Desk {
        async fn connect(on: bool, offline: bool) -> Self {
            use rosc::{OscMessage, OscPacket, OscType};
            let on = Arc::new(AtomicBool::new(on));
            let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
            let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let addr = socket.local_addr().unwrap();
            let cancel = CancellationToken::new();
            let (on2, asked2, stop) = (on.clone(), asked.clone(), cancel.clone());
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                loop {
                    let (n, from) = tokio::select! {
                        () = stop.cancelled() => return,
                        r = socket.recv_from(&mut buf) => match r {
                            Ok(r) => r,
                            Err(_) => continue,
                        },
                    };
                    let Ok((_, OscPacket::Message(m))) = rosc::decoder::decode_udp(&buf[..n])
                    else {
                        continue;
                    };
                    asked2.lock().unwrap().push(m.addr.clone());
                    let args = match m.addr.as_str() {
                        "/Console/Name/?" => vec![OscType::String("S21 S21-1".into())],
                        "/Console/Aux_Outputs/modes/?" => vec![OscType::Int(1), OscType::Int(2)],
                        // Not an answer: someone moves a fader just then.
                        "/Console/Session/Filename/?" => vec![OscType::Float(-12.0)],
                        _ => continue,
                    };
                    if !on2.load(Ordering::Relaxed) {
                        continue;
                    }
                    let answer = OscPacket::Message(OscMessage {
                        addr: match m.addr.as_str() {
                            "/Console/Session/Filename/?" => "/Input_Channels/1/fader".into(),
                            other => other.trim_end_matches("/?").to_string(),
                        },
                        args,
                    });
                    let _ = socket
                        .send_to(&rosc::encoder::encode(&answer).unwrap(), from)
                        .await;
                }
            });
            let state = Arc::new(tokio::sync::RwLock::new(
                crate::model::state::ConsoleState::new(Default::default()),
            ));
            let daemon = crate::console::connection::test_support::daemon_with_state(state).await;
            daemon.offline_mode.store(offline, Ordering::Relaxed);
            let (tx, reports) = mpsc::unbounded_channel();
            connect_mode2(
                addr,
                "127.0.0.1:0".parse().unwrap(),
                daemon.clone(),
                cancel.clone(),
                None,
                None,
                Box::new(move |s| {
                    let _ = tx.send(s);
                }),
            )
            .await
            .unwrap();
            Self {
                on,
                asked,
                daemon,
                reports,
                cancel,
            }
        }

        async fn report(&mut self) -> IpadLinkState {
            tokio::time::timeout(Duration::from_secs(20), self.reports.recv())
                .await
                .expect("the link reported a change")
                .unwrap()
        }

        /// The desk has told the app its two aux modes.
        async fn modes_known(&self) {
            for _ in 0..100 {
                if self.daemon.state.read().await.config.mix_output_modes.len() == 2 {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("the aux modes were not read");
        }
    }

    /// Cues can be fired right after Connect, so what the desk says from then
    /// on counts: it used to be dropped until a ten-second handshake was over.
    #[tokio::test]
    async fn the_desk_is_heard_from_the_first_message_on() {
        use crate::model::parameter::{ParameterAddress, ParameterPath, ParameterValue};
        let mut desk = Desk::connect(true, false).await;
        assert_eq!(desk.report().await, IpadLinkState::Answering);
        desk.modes_known().await;
        let fader = ParameterAddress {
            channel: crate::model::channel::ChannelId::Input(1),
            parameter: ParameterPath::Fader,
        };
        for _ in 0..100 {
            if desk.daemon.state.read().await.get(&fader) == Some(&ParameterValue::Float(-12.0)) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the move was missed");
    }

    /// A desk that comes up seconds after Connect answers a name query first.
    /// The bus modes are asked for again, and the first snapshot it reports is
    /// a change to follow.
    #[tokio::test]
    async fn a_desk_that_comes_up_after_connect_is_read() {
        let mut desk = Desk::connect(false, false).await;
        tokio::time::sleep(Duration::from_millis(5500)).await;
        desk.on.store(true, Ordering::Relaxed);
        assert_eq!(desk.report().await, IpadLinkState::Answering);
        for _ in 0..80 {
            if desk.daemon.state.read().await.config.mix_output_modes.len() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        desk.modes_known().await;
    }

    #[tokio::test]
    async fn only_a_prompt_answer_is_the_opening_snapshot() {
        let socket = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let mut sender = IpadSender::from_socket(socket, "127.0.0.1:9".parse().unwrap());
        let offline = Arc::new(AtomicBool::new(true));
        sender.set_offline_flag(offline.clone());
        let mut link = IpadLink::new(sender, Box::new(|_| {}));
        link.open().await;
        assert!(!link.is_row_answer(), "never asked");
        offline.store(false, Ordering::Relaxed);
        link.open().await;
        assert!(link.is_row_answer());
        assert!(!link.is_row_answer(), "one answer");
        link.row_asked = Some(Instant::now() - CONFIG_ANSWER);
        assert!(!link.is_row_answer(), "too late");
    }

    /// Audit console-link-4: a silent iPad port was reported as connected.
    #[tokio::test]
    async fn a_silent_ipad_port_is_reported_and_read_once_it_answers() {
        let mut desk = Desk::connect(false, false).await;
        assert_eq!(desk.report().await, IpadLinkState::NoReply);
        desk.on.store(true, Ordering::Relaxed);
        assert_eq!(desk.report().await, IpadLinkState::Answering);
        desk.modes_known().await;
    }

    /// Audit console-link-4: nothing watched the link after the handshake.
    #[tokio::test]
    async fn an_ipad_link_that_drops_is_noticed() {
        use crate::model::channel::ChannelId;
        use crate::model::parameter::{ParameterAddress, ParameterPath, ParameterValue};
        let mut desk = Desk::connect(true, false).await;
        assert_eq!(desk.report().await, IpadLinkState::Answering);
        desk.modes_known().await;

        let addr = |parameter| ParameterAddress {
            channel: ChannelId::Input(1),
            parameter,
        };
        let (gain, fader) = (addr(ParameterPath::AnalogGain), addr(ParameterPath::Fader));
        for a in [&gain, &fader] {
            let mut s = desk.daemon.state.write().await;
            s.update(a.clone(), ParameterValue::Float(3.0));
        }

        // An idle desk that answers is not reported: more than the time it
        // takes to call the link lost.
        tokio::time::sleep(Duration::from_secs(12)).await;
        assert!(desk.reports.try_recv().is_err());

        desk.on.store(false, Ordering::Relaxed);
        assert_eq!(desk.report().await, IpadLinkState::Lost);
        tokio::time::sleep(Duration::from_millis(100)).await;
        // The preamp gain may have moved unseen; GP OSC still has the fader.
        assert!(!desk.daemon.mirror_sync().is_trusted(&gain));
        assert!(desk.daemon.mirror_sync().is_trusted(&fader));

        desk.on.store(true, Ordering::Relaxed);
        assert_eq!(desk.report().await, IpadLinkState::Answering);
    }

    /// Offline, nothing is sent, so silence says nothing about the desk.
    #[tokio::test]
    async fn an_offline_ipad_link_is_not_called_silent() {
        let mut desk = Desk::connect(true, true).await;
        tokio::time::sleep(Duration::from_secs(12)).await;
        assert!(desk.reports.try_recv().is_err());
        assert!(desk.asked.lock().unwrap().is_empty());
        desk.daemon.offline_mode.store(false, Ordering::Relaxed);
        assert_eq!(desk.report().await, IpadLinkState::Answering);
        desk.modes_known().await;
    }
}
