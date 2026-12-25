use rosc::{OscMessage, OscPacket, OscType};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, trace, warn};

use crate::model::osc_log::OscLog;

/// A received OSC message with its path and arguments.
#[derive(Debug, Clone)]
pub struct ReceivedOscMessage {
    pub path: String,
    pub args: Vec<OscType>,
}

/// Async GP OSC UDP client.
pub struct OscClient {
    socket: UdpSocket,
    console_addr: SocketAddr,
}

impl OscClient {
    /// Create a new OSC client bound to `local_addr`, sending to `console_addr`.
    /// If `interface_name` is provided, the socket is pinned to that network interface.
    pub async fn new(
        local_addr: SocketAddr,
        console_addr: SocketAddr,
        interface_name: Option<&str>,
    ) -> std::io::Result<Self> {
        let socket =
            crate::ui::net_interfaces::create_bound_udp_socket(local_addr, interface_name).await?;
        Ok(Self {
            socket,
            console_addr,
        })
    }

    /// Send an OSC message to the console.
    pub async fn send(&self, path: &str, args: Vec<OscType>) -> std::io::Result<()> {
        let msg = OscMessage {
            addr: path.to_string(),
            args,
        };
        let packet = OscPacket::Message(msg);
        let buf = rosc::encoder::encode(&packet).map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("OSC encode error: {e}"),
            )
        })?;
        // Bounded send. A non-blocking UDP `send_to` PENDS indefinitely when the
        // OS send buffer is full (tokio parks the future). If that happens while
        // a caller holds a lock — e.g. `process_message` holds `gang_engine.write()`
        // across a gang send — the whole serial inbound loop wedges and outbound
        // never recovers. Cap the wait and DROP on timeout: UDP is already lossy
        // and the desk re-syncs on the next recall/echo, so no single send can
        // permanently stall the app.
        const SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(100);
        match tokio::time::timeout(SEND_TIMEOUT, self.socket.send_to(&buf, self.console_addr)).await
        {
            Ok(Ok(_)) => {
                debug!(path, "Sent OSC message");
                Ok(())
            }
            Ok(Err(e)) => Err(e),
            Err(_) => {
                warn!(path, "OSC send timed out (send buffer full?) — dropped");
                Ok(())
            }
        }
    }

    /// Split this client into a sender handle and a receive loop (no logging, no cancellation).
    pub fn into_parts(self) -> (OscSender, mpsc::Receiver<ReceivedOscMessage>) {
        self.into_parts_with_log(None, CancellationToken::new())
    }

    /// Split with an optional OscLog and a CancellationToken for clean shutdown.
    pub fn into_parts_with_log(
        self,
        log: Option<OscLog>,
        cancel: CancellationToken,
    ) -> (OscSender, mpsc::Receiver<ReceivedOscMessage>) {
        let (tx, rx) = mpsc::channel(1024);
        let socket = std::sync::Arc::new(self.socket);

        let sender = OscSender {
            socket: SendSocket::Connection(Arc::downgrade(&socket)),
            console_addr: self.console_addr,
            log: log.clone(),
            offline_mode: None,
            bus_layout: GpBusLayout::default(),
            connection: cancel.clone(),
        };

        // Spawn the receive loop with cancellation support
        tokio::spawn(receive_loop(
            socket,
            self.console_addr.ip(),
            tx,
            log,
            cancel,
        ));

        (sender, rx)
    }
}

/// The desk's aux/group bus split (`ConsoleConfig::mix_output_types`) as the
/// GP send path sees it. Shared by every clone of one [`OscSender`], so each
/// engine's writes number buses with the same layout the inbound parser uses
/// (audit H1). The connection's state-mirror loop publishes it from the
/// config; it stays empty until discovery.
#[derive(Clone, Default)]
pub struct GpBusLayout(Arc<std::sync::RwLock<Arc<[bool]>>>);

impl GpBusLayout {
    /// The current layout, or `None` before one is known (the 8-aux default
    /// split then applies, as it does when parsing).
    pub fn get(&self) -> Option<Arc<[bool]>> {
        let types = self
            .0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        (!types.is_empty()).then_some(types)
    }

    /// Publish a layout. Returns true if it differs from the previous one.
    pub fn set(&self, types: &[bool]) -> bool {
        let mut current = self
            .0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if **current == *types {
            return false;
        }
        *current = types.into();
        true
    }
}

/// The socket a sender writes to.
#[derive(Clone)]
pub(crate) enum SendSocket {
    Owned(Arc<UdpSocket>),
    /// Owned by the connection's receive loop. Engines, macros and fades keep
    /// their senders for a while after Disconnect, and must not hold the port:
    /// the next Connect needs it.
    Connection(Weak<UdpSocket>),
}

impl SendSocket {
    pub(crate) fn get(&self) -> std::io::Result<Arc<UdpSocket>> {
        match self {
            Self::Owned(socket) => Some(socket.clone()),
            Self::Connection(socket) => socket.upgrade(),
        }
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "the connection has been closed",
            )
        })
    }
}

/// Handle for sending OSC messages (can be cloned and shared).
#[derive(Clone)]
pub struct OscSender {
    socket: SendSocket,
    console_addr: SocketAddr,
    log: Option<OscLog>,
    /// When set and `true`, all sends become no-ops (offline mode).
    /// Shared with the inbound dispatcher and the iPad sender so the
    /// app can freeze all OSC traffic in both directions.
    offline_mode: Option<Arc<AtomicBool>>,
    /// The bus split outbound parameter writes are numbered with.
    bus_layout: GpBusLayout,
    /// Cancelled by Disconnect: whatever still holds a clone then sends
    /// nothing more.
    connection: CancellationToken,
}

/// The error a send gives once its connection has been closed.
pub(crate) fn disconnected_error() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::NotConnected, "disconnected")
}

impl OscSender {
    /// Create a sender from an existing socket and target address.
    pub fn new(socket: std::sync::Arc<UdpSocket>, console_addr: SocketAddr) -> Self {
        Self {
            socket: SendSocket::Owned(socket),
            console_addr,
            log: None,
            offline_mode: None,
            bus_layout: GpBusLayout::default(),
            connection: CancellationToken::new(),
        }
    }

    /// Create a sender with logging.
    pub fn new_with_log(
        socket: std::sync::Arc<UdpSocket>,
        console_addr: SocketAddr,
        log: OscLog,
    ) -> Self {
        Self {
            socket: SendSocket::Owned(socket),
            console_addr,
            log: Some(log),
            offline_mode: None,
            bus_layout: GpBusLayout::default(),
            connection: CancellationToken::new(),
        }
    }

    /// Attach the shared offline-mode flag. When the flag is `true`,
    /// `send` becomes a no-op without touching the socket or logging.
    pub fn set_offline_flag(&mut self, flag: Arc<AtomicBool>) {
        self.offline_mode = Some(flag);
    }

    /// Whether offline mode is on, so sends go nowhere.
    pub fn is_offline(&self) -> bool {
        self.offline_mode
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
    }

    /// The bus layout shared by this sender and all its clones.
    pub fn bus_layout(&self) -> &GpBusLayout {
        &self.bus_layout
    }

    /// Send an OSC message to the console.
    pub async fn send(&self, path: &str, args: Vec<OscType>) -> std::io::Result<()> {
        if self.connection.is_cancelled() {
            return Err(disconnected_error());
        }
        // Offline gate: drop without touching the socket or the OSC log.
        if self.is_offline() {
            trace!(path, "OSC send dropped (offline mode)");
            return Ok(());
        }
        let socket = self.socket.get()?;

        // Log outgoing message
        if let Some(ref log) = self.log {
            log.log_out(path, &format_osc_args(&args));
        }

        let msg = OscMessage {
            addr: path.to_string(),
            args,
        };
        let packet = OscPacket::Message(msg);
        let buf = rosc::encoder::encode(&packet).map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("OSC encode error: {e}"),
            )
        })?;
        // Bounded send. A non-blocking UDP `send_to` PENDS indefinitely when the
        // OS send buffer is full (tokio parks the future). If that happens while
        // a caller holds a lock — e.g. `process_message` holds `gang_engine.write()`
        // across a gang send — the whole serial inbound loop wedges and outbound
        // never recovers. Cap the wait and DROP on timeout: UDP is already lossy
        // and the desk re-syncs on the next recall/echo, so no single send can
        // permanently stall the app.
        const SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(100);
        match tokio::time::timeout(SEND_TIMEOUT, socket.send_to(&buf, self.console_addr)).await {
            Ok(Ok(_)) => {
                debug!(path, "Sent OSC message");
                Ok(())
            }
            Ok(Err(e)) => Err(e),
            Err(_) => {
                warn!(path, "OSC send timed out (send buffer full?) — dropped");
                Ok(())
            }
        }
    }
}

/// Format OSC arguments as a compact string for logging.
pub(crate) fn format_osc_args(args: &[OscType]) -> String {
    if args.is_empty() {
        return String::new();
    }
    args.iter()
        .map(|a| match a {
            OscType::Int(v) => format!("{v}"),
            OscType::Float(v) => format!("{v:.3}"),
            OscType::String(v) => format!("\"{v}\""),
            OscType::Bool(v) => format!("{v}"),
            OscType::Long(v) => format!("{v}L"),
            OscType::Double(v) => format!("{v:.3}d"),
            OscType::Blob(v) => format!("blob[{}]", v.len()),
            OscType::Nil => "nil".into(),
            OscType::Inf => "inf".into(),
            _ => "?".into(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Background receive loop: reads UDP packets, decodes OSC, and forwards to channel.
/// Exits cleanly when the CancellationToken is cancelled, dropping the socket.
///
/// Only packets from `console_ip` are taken, and receive errors never end the
/// loop; see [`recv_error_pause`] (audit M9).
async fn receive_loop(
    socket: std::sync::Arc<UdpSocket>,
    console_ip: std::net::IpAddr,
    tx: mpsc::Sender<ReceivedOscMessage>,
    log: Option<OscLog>,
    cancel: CancellationToken,
) {
    let mut buf = vec![0u8; 65536];
    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                info!("OSC receive loop cancelled — releasing port");
                break;
            }
            result = socket.recv_from(&mut buf) => {
                match result {
                    Ok((size, src)) => {
                        // Anyone on the LAN could otherwise inject values,
                        // including a `/digico/snapshots/fire` that drives
                        // follow mode (audit M9).
                        if src.ip() != console_ip {
                            debug!(%src, "GP OSC: ignored a packet from a host other than the console");
                            continue;
                        }
                        match crate::osc::decode_udp_tolerant(&buf[..size]) {
                            Some(packet) => {
                                // Forward under cancellation: if the consumer
                                // (run_loop) stalls and the channel fills,
                                // `tx.send().await` would block here inside the
                                // branch body where the outer select's cancel
                                // can't reach — pinning the socket and breaking
                                // reconnect. Racing cancel lets us drop the
                                // socket promptly on Disconnect.
                                tokio::select! {
                                    biased;
                                    _ = cancel.cancelled() => {
                                        info!("OSC receive loop cancelled mid-forward — releasing port");
                                        break;
                                    }
                                    _ = process_packet(packet, &tx, &log) => {}
                                }
                            }
                            None => {
                                static DECODE: crate::logging::LogThrottle =
                                    crate::logging::LogThrottle::new(std::time::Duration::from_secs(10));
                                if let Some(held_back) = DECODE.allow() {
                                    warn!(held_back, "Failed to decode OSC packet");
                                }
                            }
                        }
                    }
                    Err(e) => {
                        if let Some(pause) = recv_error_pause(&e) {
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
    // Drop socket Arc ref so the port can be freed
    drop(socket);
}

/// How a UDP receive loop handles a receive error: it logs it and keeps
/// listening, after the returned pause, if any. Ending the loop stopped all
/// inbound for the rest of the session (audit M9).
///
/// On Windows an ICMP "port unreachable" for an earlier send (the desk
/// rebooting, say) is reported as a reset on the next receive, although the
/// socket is fine: that needs no pause. Anything else gets a short one, so a
/// persistent error can't spin.
pub(crate) fn recv_error_pause(e: &std::io::Error) -> Option<std::time::Duration> {
    if e.kind() == std::io::ErrorKind::ConnectionReset {
        debug!("UDP receive: connection reset reported (peer unreachable?)");
        None
    } else {
        static RECV: crate::logging::LogThrottle =
            crate::logging::LogThrottle::new(std::time::Duration::from_secs(10));
        if let Some(held_back) = RECV.allow() {
            error!(held_back, "UDP receive error: {e}");
        }
        Some(std::time::Duration::from_millis(100))
    }
}

/// Recursively process an OSC packet (message or bundle).
async fn process_packet(
    packet: OscPacket,
    tx: &mpsc::Sender<ReceivedOscMessage>,
    log: &Option<OscLog>,
) {
    match packet {
        OscPacket::Message(msg) => {
            trace!(path = msg.addr, "Received OSC message");

            // Log incoming message
            if let Some(log) = log {
                log.log_in(&msg.addr, &format_osc_args(&msg.args));
            }

            let received = ReceivedOscMessage {
                path: msg.addr,
                args: msg.args,
            };
            if tx.send(received).await.is_err() {
                error!("OSC receive channel closed");
            }
        }
        OscPacket::Bundle(bundle) => {
            for p in bundle.content {
                Box::pin(process_packet(p, tx, log)).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Audit M9: the GP link takes packets only from the console. Another
    /// host on the LAN could otherwise inject values, snapshot fires included.
    #[tokio::test]
    async fn packets_from_other_hosts_are_ignored() {
        // The console is "at" 127.0.0.2; the stranger sends from 127.0.0.1.
        // (Only the stranger needs a socket, which every OS allows.)
        let console: SocketAddr = "127.0.0.2:9".parse().unwrap();
        let client = OscClient::new("127.0.0.1:0".parse().unwrap(), console, None)
            .await
            .unwrap();
        let local = client.socket.local_addr().unwrap();
        let (_sender, mut rx) = client.into_parts();

        let stranger = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let packet = rosc::encoder::encode(&OscPacket::Message(OscMessage {
            addr: "/digico/snapshots/fire".into(),
            args: vec![OscType::Int(3)],
        }))
        .unwrap();
        stranger.send_to(&packet, local).await.unwrap();

        let got = tokio::time::timeout(std::time::Duration::from_millis(300), rx.recv()).await;
        assert!(got.is_err(), "a stranger's packet got through: {got:?}");
    }

    /// The control for the test above: the console's own packets arrive.
    #[tokio::test]
    async fn packets_from_the_console_are_taken() {
        let console = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client = OscClient::new(
            "127.0.0.1:0".parse().unwrap(),
            console.local_addr().unwrap(),
            None,
        )
        .await
        .unwrap();
        let local = client.socket.local_addr().unwrap();
        let (_sender, mut rx) = client.into_parts();

        let packet = rosc::encoder::encode(&OscPacket::Message(OscMessage {
            addr: "/console/pong".into(),
            args: vec![],
        }))
        .unwrap();
        console.send_to(&packet, local).await.unwrap();

        let got = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("the console's packet should arrive")
            .unwrap();
        assert_eq!(got.path, "/console/pong");
    }

    /// Audit M9: a receive error never ends the loop; only a reset, which
    /// Windows reports for an unreachable peer, skips the pause.
    #[test]
    fn receive_errors_keep_the_loop_going() {
        use std::io::{Error, ErrorKind};
        assert_eq!(
            recv_error_pause(&Error::from(ErrorKind::ConnectionReset)),
            None
        );
        assert!(recv_error_pause(&Error::from(ErrorKind::Other)).is_some());
    }
}
