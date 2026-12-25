use rosc::{OscMessage, OscPacket, OscType};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, trace, warn};

use super::client::{
    ReceivedOscMessage, SendSocket, bounded_send, disconnected_error, format_osc_args,
};
use crate::model::osc_log::OscLog;

/// Async iPad protocol UDP client (connects to console's iPad remote port).
pub struct IpadClient {
    socket: UdpSocket,
    console_addr: SocketAddr,
}

impl IpadClient {
    /// Create a new iPad client bound to `local_addr`, sending to `console_addr`.
    /// If `interface_name` is provided, the socket is pinned to that network interface.
    pub async fn new(
        local_addr: SocketAddr,
        console_addr: SocketAddr,
        interface_name: Option<&str>,
    ) -> std::io::Result<Self> {
        let socket =
            crate::ui::net_interfaces::create_bound_udp_socket(local_addr, interface_name).await?;
        let actual_local = socket.local_addr()?;
        tracing::info!(
            %actual_local,
            %console_addr,
            "iPad client: bound local={actual_local}, sending to console={console_addr}"
        );
        Ok(Self {
            socket,
            console_addr,
        })
    }

    /// Split into a sender handle and a receive channel.
    ///
    /// The receive loop runs until the socket errors or the process ends. For
    /// a connection that must release its port on disconnect, use
    /// [`Self::into_parts_with_cancel`].
    pub fn into_parts(self) -> (IpadSender, mpsc::Receiver<ReceivedOscMessage>) {
        self.into_parts_with_cancel(CancellationToken::new())
    }

    /// [`Self::into_parts`] with a cancellation token, so the receive loop
    /// exits and frees the UDP port when the connection is torn down.
    /// Mirrors `OscClient::into_parts_with_log`.
    pub fn into_parts_with_cancel(
        self,
        cancel: CancellationToken,
    ) -> (IpadSender, mpsc::Receiver<ReceivedOscMessage>) {
        let (tx, rx) = mpsc::channel(1024);
        let socket = std::sync::Arc::new(self.socket);

        let sender = IpadSender {
            socket: SendSocket::Connection(Arc::downgrade(&socket)),
            console_addr: self.console_addr,
            offline_mode: None,
            log: None,
            connection: cancel.clone(),
        };

        tokio::spawn(receive_loop(socket, self.console_addr.ip(), tx, cancel));

        (sender, rx)
    }
}

/// Handle for sending iPad protocol OSC messages (can be cloned and shared).
#[derive(Clone)]
pub struct IpadSender {
    socket: SendSocket,
    console_addr: SocketAddr,
    /// When set and `true`, all sends become no-ops (offline mode).
    offline_mode: Option<Arc<AtomicBool>>,
    /// OSC Log handle — outbound iPad sends are logged as iPad → Console.
    log: Option<OscLog>,
    /// Cancelled by Disconnect: whatever still holds a clone then sends
    /// nothing more.
    connection: CancellationToken,
}

impl IpadSender {
    /// Create a sender from an existing socket.
    pub fn from_socket(socket: std::sync::Arc<UdpSocket>, console_addr: SocketAddr) -> Self {
        Self::with_socket(SendSocket::Owned(socket), console_addr)
    }

    /// As [`Self::from_socket`], for a socket that a connection's own loops
    /// keep open (Mode 3): the sender alone doesn't hold the port.
    pub fn for_connection(socket: &std::sync::Arc<UdpSocket>, console_addr: SocketAddr) -> Self {
        Self::with_socket(SendSocket::Connection(Arc::downgrade(socket)), console_addr)
    }

    fn with_socket(socket: SendSocket, console_addr: SocketAddr) -> Self {
        Self {
            socket,
            console_addr,
            offline_mode: None,
            log: None,
            connection: CancellationToken::new(),
        }
    }

    /// Tie the sender to its connection: once the token is cancelled it sends
    /// nothing more. [`IpadClient::into_parts_with_cancel`] does so itself.
    pub fn set_connection_token(&mut self, token: CancellationToken) {
        self.connection = token;
    }

    /// Attach the OSC Log so outbound iPad sends appear in the log table
    /// (iPad → Console direction).
    pub fn set_log(&mut self, log: Option<OscLog>) {
        self.log = log;
    }

    /// Attach the shared offline-mode flag. When `true`, both `send` and
    /// `send_raw` become no-ops without touching the socket.
    pub fn set_offline_flag(&mut self, flag: Arc<AtomicBool>) {
        self.offline_mode = Some(flag);
    }

    /// Whether offline mode is on, so sends go nowhere.
    pub fn is_offline(&self) -> bool {
        self.offline_mode
            .as_ref()
            .map(|f| f.load(Ordering::Relaxed))
            .unwrap_or(false)
    }

    /// Send raw bytes to the console (for forwarding non-standard packets as-is).
    pub async fn send_raw(&self, data: &[u8]) -> std::io::Result<()> {
        if self.connection.is_cancelled() {
            return Err(disconnected_error());
        }
        if self.is_offline() {
            trace!("iPad raw send dropped (offline mode)");
            return Ok(());
        }
        let socket = self.socket.get()?;
        bounded_send(socket.send_to(data, self.console_addr)).await?;
        debug!("Sent raw iPad packet ({} bytes)", data.len());
        Ok(())
    }

    /// Send an OSC message via the iPad protocol.
    pub async fn send(&self, path: &str, args: Vec<OscType>) -> std::io::Result<()> {
        if self.connection.is_cancelled() {
            return Err(disconnected_error());
        }
        if self.is_offline() {
            trace!(path, "iPad send dropped (offline mode)");
            return Ok(());
        }
        let socket = self.socket.get()?;
        if let Some(ref log) = self.log {
            log.log_ipad_out(path, &format_osc_args(&args));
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
        bounded_send(socket.send_to(&buf, self.console_addr)).await?;
        debug!(path, "Sent iPad OSC message");
        Ok(())
    }
}

/// Background receive loop for iPad protocol messages.
/// Handles both standard OSC and DiGiCo's non-standard bare-path packets.
///
/// Only packets from `console_ip` are taken, and receive errors never end the
/// loop (audit M9; see `client::recv_error_pause`).
async fn receive_loop(
    socket: std::sync::Arc<UdpSocket>,
    console_ip: std::net::IpAddr,
    tx: mpsc::Sender<ReceivedOscMessage>,
    cancel: CancellationToken,
) {
    let mut buf = vec![0u8; 65536];
    let mut first_message = true;
    loop {
        let recv = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                tracing::info!("iPad receive loop cancelled — releasing port");
                break;
            }
            r = socket.recv_from(&mut buf) => r,
        };
        match recv {
            Ok((size, src)) => {
                if src.ip() != console_ip {
                    debug!(%src, "iPad: ignored a packet from a host other than the console");
                    continue;
                }
                if first_message {
                    tracing::info!(%src, size, "iPad: first packet received from {src} ({size} bytes)");
                    first_message = false;
                }
                let delivered = match crate::osc::decode_udp_tolerant(&buf[..size]) {
                    Some(packet) => process_packet(packet, &tx).await,
                    None => {
                        // DiGiCo iPad protocol may use non-standard encoding:
                        // bare path + null (no type tag) for queries.
                        // Try to parse as bare path with optional inline args.
                        if let Some(msg) = parse_digico_packet(&buf[..size]) {
                            debug!(path = msg.path, "iPad recv: DiGiCo non-standard packet");
                            tx.send(msg).await.is_ok()
                        } else {
                            let hex: String = buf[..size.min(32)]
                                .iter()
                                .map(|b| format!("{b:02x}"))
                                .collect::<Vec<_>>()
                                .join(" ");
                            static UNKNOWN: crate::logging::LogThrottle =
                                crate::logging::LogThrottle::new(std::time::Duration::from_secs(
                                    10,
                                ));
                            if let Some(held_back) = UNKNOWN.allow() {
                                warn!(%src, size, %hex, held_back, "iPad: unrecognized packet format");
                            }
                            true
                        }
                    }
                };
                // Nobody is reading any more (the mirror loop ended). Stop
                // rather than keep the port bound for nothing (audit H2).
                if !delivered {
                    tracing::info!("iPad OSC receive channel closed — stopping receive loop");
                    break;
                }
            }
            Err(e) => {
                if let Some(pause) = crate::osc::client::recv_error_pause(&e) {
                    tokio::select! {
                        () = cancel.cancelled() => break,
                        () = tokio::time::sleep(pause) => {}
                    }
                }
            }
        }
    }
}

/// Parse a DiGiCo non-standard packet.
/// Format: path (null-terminated, 4-byte aligned) optionally followed by inline values.
/// Queries: just `/path/?\0` padded to 4 bytes.
/// Responses: `/path\0` padded, then space-separated values encoded after the path.
fn parse_digico_packet(data: &[u8]) -> Option<ReceivedOscMessage> {
    if data.first() != Some(&b'/') {
        return None;
    }
    // Find the null terminator for the path
    let null_pos = data.iter().position(|&b| b == 0)?;
    let path = std::str::from_utf8(&data[..null_pos]).ok()?;

    // After the path (null-terminated, padded to 4 bytes), there might be args
    // For bare queries like /Console/Name/?\0 — no args
    // For responses, args follow after 4-byte alignment of the path
    let padded_end = (null_pos + 4) & !3; // round up to 4-byte boundary
    let args = if padded_end < data.len() {
        // There's data after the path — try to interpret remaining bytes as inline args
        // DiGiCo seems to use space-separated text values inline after the path
        // For now, try to extract as a string
        let rest = &data[padded_end..];
        if let Ok(s) = std::str::from_utf8(rest) {
            let trimmed = s.trim_end_matches('\0').trim();
            if !trimmed.is_empty() {
                // Try to parse as numeric values, fall back to string
                let mut osc_args = Vec::new();
                for part in trimmed.split_whitespace() {
                    // `parse::<f32>` also accepts "nan" and "inf"; those
                    // stay strings so no NaN reaches the mirror (audit H3).
                    if let Ok(i) = part.parse::<i32>() {
                        osc_args.push(OscType::Int(i));
                    } else if let Some(f) = crate::model::parameter::parse_finite_f32(part) {
                        osc_args.push(OscType::Float(f));
                    } else {
                        osc_args.push(OscType::String(part.to_string()));
                    }
                }
                osc_args
            } else {
                vec![]
            }
        } else {
            vec![]
        }
    } else {
        vec![]
    };

    Some(ReceivedOscMessage {
        path: path.to_string(),
        args,
    })
}

/// Forward a packet's messages. Returns false once the channel has closed.
async fn process_packet(packet: OscPacket, tx: &mpsc::Sender<ReceivedOscMessage>) -> bool {
    match packet {
        OscPacket::Message(msg) => {
            trace!(path = msg.addr, "Received iPad OSC message");
            let received = ReceivedOscMessage {
                path: msg.addr,
                args: msg.args,
            };
            tx.send(received).await.is_ok()
        }
        OscPacket::Bundle(bundle) => {
            for p in bundle.content {
                if !Box::pin(process_packet(p, tx)).await {
                    return false;
                }
            }
            true
        }
    }
}

#[cfg(test)]
mod fuzz_tests {
    //! Property-based fuzz coverage for the manual byte-arithmetic parser
    //! (audit M6). `parse_digico_packet` walks raw bytes, finds a null
    //! terminator, slices into a UTF-8 path, and parses inline args after
    //! a 4-byte alignment — exactly the kind of code that tends to panic
    //! on edge cases (empty input, null at last byte, unaligned slice end,
    //! invalid UTF-8). Default 256 cases per `cargo test` run; bump with
    //! `PROPTEST_CASES=100000 cargo test fuzz_tests` for a deeper run.
    use super::*;
    use proptest::prelude::*;

    proptest! {
        /// Random bytes of any length. Most return None at the leading-`/`
        /// check; the rest exercise null-finding, UTF-8 slicing, and the
        /// bit-aligned padded-end arithmetic.
        #[test]
        fn parse_digico_packet_no_panic_on_arbitrary_bytes(
            data in proptest::collection::vec(any::<u8>(), 0..1024)
        ) {
            let _ = parse_digico_packet(&data);
        }

        /// Bytes that START with `/` so the parser commits past the early
        /// return. Exercises null-finding + path UTF-8 + arg parsing more
        /// often than fully-random inputs.
        #[test]
        fn parse_digico_packet_no_panic_on_path_like(
            tail in proptest::collection::vec(any::<u8>(), 0..1024)
        ) {
            let mut data = vec![b'/'];
            data.extend_from_slice(&tail);
            let _ = parse_digico_packet(&data);
        }

        /// Pathological case: very long inputs near the buffer size used
        /// elsewhere in the daemon. Catches overflow / quadratic-time bugs.
        #[test]
        fn parse_digico_packet_no_panic_on_large_inputs(
            tail in proptest::collection::vec(any::<u8>(), 16384..32768)
        ) {
            let mut data = vec![b'/'];
            data.extend_from_slice(&tail);
            let _ = parse_digico_packet(&data);
        }
    }

    /// Inline "nan" and "inf" parse as f32 but must stay strings, so the
    /// value parser drops them instead of the mirror storing NaN (audit H3).
    #[test]
    fn inline_nan_and_inf_are_not_floats() {
        let msg = parse_digico_packet(b"/a\0\0nan inf -Infinity 1.5").unwrap();
        assert_eq!(
            msg.args,
            vec![
                OscType::String("nan".into()),
                OscType::String("inf".into()),
                OscType::String("-Infinity".into()),
                OscType::Float(1.5),
            ]
        );
    }
}
