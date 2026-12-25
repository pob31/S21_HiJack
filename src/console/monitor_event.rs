//! Transport-neutral monitor output events + the UDP fan-out task.
//!
//! The [`MonitorEngine`](super::monitor_engine::MonitorEngine) no longer sends
//! OSC to clients directly. Instead every server→client output is published as
//! a neutral [`MonitorStateEvent`] on a `tokio::sync::broadcast`. Two kinds of
//! subscriber consume it:
//!
//! 1. [`run_udp_fanout`] — reproduces today's exact OSC packets to the
//!    connected native/UDP clients (so the UDP path is byte-identical to
//!    before the bridge existed).
//! 2. Each WebSocket connection (added in a later phase) — filters by its
//!    client's permissions and serializes to JSON.
//!
//! Permission/visibility filtering lives in the subscribers, not the engine:
//! broadcast events (`SendEcho`/`SendState`/`AuxState`) carry only the change,
//! and each transport decides which of *its* clients should receive it.
//! Directed events (`ClientState`/`Discovered`/`ConsoleStatus`/`ClientCount`)
//! carry the target [`ClientEndpoint`]; a transport ignores them unless the
//! endpoint is one of its own.

use std::sync::Arc;

use rosc::OscType;
use tokio::sync::{RwLock, broadcast};
use tracing::{debug, warn};

use crate::model::channel::ChannelId;
use crate::model::monitor::ClientEndpoint;
use crate::model::parameter::ParameterValue;
use crate::osc::monitor_server::MonitorSender;

use super::monitor_engine::SendParam;
use super::monitor_manager::MonitorManager;

/// Events waiting for the slowest transport. A phone returning on a profile with
/// every input and aux is sent a value for each send, 60 x 24 and more, and
/// what overflows is lost to UDP clients.
pub const EVENT_QUEUE: usize = 8192;

/// Full per-client state snapshot — the reply to a `Connect`/`RequestState`.
/// Field order matches the legacy send order in `send_client_state`: sends,
/// then input names, then aux names, then aux strips.
#[derive(Clone, Debug)]
pub struct ClientStateSnapshot {
    /// `(input, aux, level, pan, on)` for every permitted send.
    pub sends: Vec<(u16, u16, f32, f32, bool)>,
    /// `(input, name)` for each visible input that has a name.
    pub input_names: Vec<(u16, String)>,
    /// `(aux, name)` for each permitted aux that has a name.
    pub aux_names: Vec<(u16, String)>,
    /// `(aux, fader, mute)` for each permitted aux.
    pub aux_strips: Vec<(u16, f32, bool)>,
}

/// A transport-neutral server→client output, published to the broadcast and
/// consumed by the UDP fan-out task and each WebSocket connection.
#[derive(Clone, Debug)]
pub enum MonitorStateEvent {
    /// Full snapshot directed at one client (reply to `Connect`/`RequestState`).
    ClientState {
        endpoint: ClientEndpoint,
        snapshot: ClientStateSnapshot,
    },
    /// A single send field changed, command-driven. Echoed to every connected
    /// client permitted for `aux` with `input` visible, **except** the
    /// originating `source`.
    /// UDP path: `/monitor/state/send/{input}/{aux}/{level|pan|on}` `[value]`.
    SendEcho {
        source: ClientEndpoint,
        input: u16,
        aux: u16,
        param: SendParam,
        value: ParameterValue,
    },
    /// A send's full `(level, pan, on)`, poll-driven. Sent to every connected
    /// client permitted for `aux` with `input` visible, except `skip`: the
    /// client whose own change this is and nothing else (audit A5).
    /// UDP path: `/monitor/state/send/{input}/{aux}` `[level, pan, on]`.
    SendState {
        input: u16,
        aux: u16,
        level: f32,
        pan: f32,
        on: bool,
        skip: Option<ClientEndpoint>,
    },
    /// An aux master's `(fader, mute)`, poll-driven. Sent to every connected
    /// client permitted for `aux`. UDP path: `/monitor/state/aux/{aux}` `[fader, mute]`.
    AuxState { aux: u16, fader: f32, mute: bool },
    /// Discovery reply (UDP-native; WS ignores). The UDP port is filled in by
    /// the fan-out from its own socket. Path: `/monitor/discovered` `[name, port]`.
    Discovered {
        endpoint: ClientEndpoint,
        console_name: String,
    },
    /// Console-status reply to a pull query. Path: `/status/console` `[0|1]`.
    ConsoleStatus {
        endpoint: ClientEndpoint,
        connected: bool,
    },
    /// The desk link came up or went down, or offline mode changed. For every
    /// WebSocket; UDP clients poll `/status/console` instead.
    ConsoleLink { connected: bool },
    /// An input's or aux's name changed. Sent to every connected client that
    /// can see the channel. UDP path: `/monitor/state/name/{input|aux}/{n}`
    /// `[name]`, as in the snapshot.
    NameState { channel: ChannelId, name: String },
    /// Client-count reply to a pull query. Path: `/status/clients` `[count]`.
    ClientCount {
        endpoint: ClientEndpoint,
        count: i32,
    },
    /// Reply to a `Connect`/`RequestState` naming no known profile, so the
    /// client can say so instead of waiting forever (audit A7). UDP path:
    /// `/monitor/error` `["unknown_client", name]`. WS ignores it: a web
    /// client's `Hello` already gets an auth error.
    UnknownClient {
        endpoint: ClientEndpoint,
        name: String,
    },
}

/// UDP fan-out task: drains the broadcast and reproduces today's OSC packets to
/// the connected native clients. One per monitor-server instance. Stops when
/// every `broadcast::Sender` is dropped (i.e. the engine loop ends).
pub async fn run_udp_fanout(
    mut events: broadcast::Receiver<MonitorStateEvent>,
    sender: MonitorSender,
    manager: Arc<RwLock<MonitorManager>>,
) {
    loop {
        match events.recv().await {
            Ok(event) => dispatch_udp(event, &sender, &manager).await,
            Err(broadcast::error::RecvError::Lagged(n)) => {
                // Under extreme burst a slow drainer can fall behind; for UDP
                // the next console change re-pushes, so just note the gap.
                warn!(
                    skipped = n,
                    "Monitor UDP fan-out lagged; dropped state updates (next change re-syncs)"
                );
            }
            Err(broadcast::error::RecvError::Closed) => {
                debug!("Monitor UDP fan-out: event channel closed, stopping");
                break;
            }
        }
    }
}

/// The phones on `client`'s profile, less the one an event came from.
fn phones_but(
    client: &crate::model::monitor::MonitorClient,
    source: Option<ClientEndpoint>,
) -> impl Iterator<Item = std::net::SocketAddr> + '_ {
    client
        .live_phones()
        .filter(move |addr| source != Some(ClientEndpoint::Udp(*addr)))
}

/// Reproduce one event as UDP/OSC, byte-identical to the pre-bridge engine.
async fn dispatch_udp(
    event: MonitorStateEvent,
    sender: &MonitorSender,
    manager: &Arc<RwLock<MonitorManager>>,
) {
    match event {
        MonitorStateEvent::ClientState { endpoint, snapshot } => {
            let ClientEndpoint::Udp(addr) = endpoint else {
                return;
            };
            // The auxes and inputs of the profile, in the operator's order, so
            // the app can hide what is no longer in it. Older apps ignore them.
            let auxes = snapshot.aux_strips.iter().map(|s| s.0);
            let mut inputs: Vec<u16> = snapshot.sends.iter().map(|s| s.0).collect();
            inputs.dedup(); // one run of sends per input
            let ints = |list: Vec<u16>| list.into_iter().map(|n| OscType::Int(n.into())).collect();
            let _ = sender
                .send_to(addr, "/monitor/state/auxes", ints(auxes.collect()))
                .await;
            let _ = sender
                .send_to(addr, "/monitor/state/inputs", ints(inputs))
                .await;
            // Then the legacy send_client_state order: sends, input names, aux
            // names, then aux strips.
            let _ = sender.send_client_state(addr, &snapshot.sends).await;
            for (input, name) in &snapshot.input_names {
                let _ = sender
                    .send_to(
                        addr,
                        &format!("/monitor/state/name/input/{input}"),
                        vec![OscType::String(name.clone())],
                    )
                    .await;
            }
            for (aux, name) in &snapshot.aux_names {
                let _ = sender
                    .send_to(
                        addr,
                        &format!("/monitor/state/name/aux/{aux}"),
                        vec![OscType::String(name.clone())],
                    )
                    .await;
            }
            for &(aux, fader, mute) in &snapshot.aux_strips {
                let _ = sender
                    .send_to(
                        addr,
                        &format!("/monitor/state/aux/{aux}"),
                        vec![OscType::Float(fader), OscType::Bool(mute)],
                    )
                    .await;
            }
        }
        MonitorStateEvent::SendEcho {
            source,
            input,
            aux,
            param,
            value,
        } => {
            let suffix = match param {
                SendParam::Level => "level",
                SendParam::Pan => "pan",
                SendParam::On => "on",
            };
            let path = format!("/monitor/state/send/{input}/{aux}/{suffix}");
            let args = match value {
                ParameterValue::Float(f) => vec![OscType::Float(f)],
                ParameterValue::Bool(b) => vec![OscType::Bool(b)],
                ParameterValue::Int(i) => vec![OscType::Int(i)],
                ParameterValue::String(s) => vec![OscType::String(s)],
            };
            // Echo recipients: connected clients permitted this send (aux and
            // input), excluding the source. The input check matters: a client
            // that got a send it can't see would grow a strip for it, and the
            // Android app used to shift every later strip onto its
            // neighbour's input (audit A1).
            let mgr = manager.read().await;
            for client in mgr.clients.values() {
                if !client.is_permitted(input, aux) {
                    continue;
                }
                for addr in phones_but(client, Some(source)) {
                    let _ = sender.send_to(addr, &path, args.clone()).await;
                }
            }
        }
        MonitorStateEvent::SendState {
            input,
            aux,
            level,
            pan,
            on,
            skip,
        } => {
            let path = format!("/monitor/state/send/{input}/{aux}");
            let mgr = manager.read().await;
            for client in mgr.clients.values() {
                if !client.permitted_auxes.contains(&aux) {
                    continue;
                }
                let input_visible =
                    client.visible_inputs.is_empty() || client.visible_inputs.contains(&input);
                if !input_visible {
                    continue;
                }
                for addr in phones_but(client, skip) {
                    let _ = sender
                        .send_to(
                            addr,
                            &path,
                            vec![
                                OscType::Float(level),
                                OscType::Float(pan),
                                OscType::Bool(on),
                            ],
                        )
                        .await;
                }
            }
        }
        MonitorStateEvent::AuxState { aux, fader, mute } => {
            let path = format!("/monitor/state/aux/{aux}");
            let mgr = manager.read().await;
            for client in mgr.clients.values() {
                if !client.permitted_auxes.contains(&aux) {
                    continue;
                }
                for addr in phones_but(client, None) {
                    let _ = sender
                        .send_to(
                            addr,
                            &path,
                            vec![OscType::Float(fader), OscType::Bool(mute)],
                        )
                        .await;
                }
            }
        }
        MonitorStateEvent::Discovered {
            endpoint,
            console_name,
        } => {
            let ClientEndpoint::Udp(addr) = endpoint else {
                return;
            };
            let port = sender.local_port();
            let _ = sender
                .send_to(
                    addr,
                    "/monitor/discovered",
                    vec![OscType::String(console_name), OscType::Int(port as i32)],
                )
                .await;
        }
        MonitorStateEvent::ConsoleStatus {
            endpoint,
            connected,
        } => {
            let ClientEndpoint::Udp(addr) = endpoint else {
                return;
            };
            let _ = sender
                .send_to(
                    addr,
                    "/status/console",
                    vec![OscType::Int(if connected { 1 } else { 0 })],
                )
                .await;
        }
        MonitorStateEvent::ConsoleLink { .. } => {}
        MonitorStateEvent::NameState { channel, name } => {
            let path = match channel {
                ChannelId::Input(n) => format!("/monitor/state/name/input/{n}"),
                ChannelId::Aux(n) => format!("/monitor/state/name/aux/{n}"),
                _ => return,
            };
            let mgr = manager.read().await;
            for client in mgr.clients.values() {
                if !client.sees_channel(&channel) {
                    continue;
                }
                for addr in phones_but(client, None) {
                    let _ = sender
                        .send_to(addr, &path, vec![OscType::String(name.clone())])
                        .await;
                }
            }
        }
        MonitorStateEvent::ClientCount { endpoint, count } => {
            let ClientEndpoint::Udp(addr) = endpoint else {
                return;
            };
            let _ = sender
                .send_to(addr, "/status/clients", vec![OscType::Int(count)])
                .await;
        }
        MonitorStateEvent::UnknownClient { endpoint, name } => {
            let ClientEndpoint::Udp(addr) = endpoint else {
                return;
            };
            let _ = sender
                .send_to(
                    addr,
                    "/monitor/error",
                    vec![
                        OscType::String("unknown_client".into()),
                        OscType::String(name),
                    ],
                )
                .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::monitor::MonitorClient;
    use crate::osc::monitor_server::MonitorServer;
    use rosc::OscPacket;
    use std::time::{Duration, Instant};
    use tokio::net::UdpSocket;

    /// Two phones share a profile: a move on one is news to the other.
    #[test]
    fn only_the_phone_that_moved_is_left_out() {
        let mut client = MonitorClient::new("A".into(), vec![1], vec![]);
        let [a, b] = ["127.0.0.1:1", "127.0.0.1:2"].map(|a| a.parse().unwrap());
        client.note_phone(a);
        client.note_phone(b);
        let to = |source| phones_but(&client, source).collect::<Vec<_>>();
        assert_eq!(to(Some(ClientEndpoint::Udp(a))), [b]);
        assert_eq!(to(Some(ClientEndpoint::Ws(1))), [a, b]);
        assert_eq!(to(None), [a, b]);
    }

    /// Receive one OSC message on `sock`, or `None` if nothing arrives within
    /// 200 ms (long enough on loopback to be a reliable "nothing was sent").
    async fn recv_osc(sock: &UdpSocket) -> Option<OscPacket> {
        let mut buf = [0u8; 4096];
        match tokio::time::timeout(Duration::from_millis(200), sock.recv_from(&mut buf)).await {
            Ok(Ok((n, _))) => rosc::decoder::decode_udp(&buf[..n]).ok().map(|(_, p)| p),
            _ => None,
        }
    }

    fn msg(packet: &OscPacket) -> (&str, &[OscType]) {
        match packet {
            OscPacket::Message(m) => (m.addr.as_str(), m.args.as_slice()),
            _ => panic!("expected an OSC message, got a bundle"),
        }
    }

    /// The UDP fan-out reproduces the legacy recipient rules: a command echo
    /// reaches permitted peers but not its source; a poll push reaches every
    /// permitted client and skips clients lacking the aux permission.
    #[tokio::test]
    async fn udp_fanout_reproduces_echo_and_poll_recipients() {
        // Two simulated native clients on loopback.
        let sock_a = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let sock_b = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr_a = sock_a.local_addr().unwrap();
        let addr_b = sock_b.local_addr().unwrap();

        // Manager: A permits aux 1+2, B permits aux 1 only; both connected.
        let mut mgr = MonitorManager::new();
        let mut a = MonitorClient::new("A".into(), vec![1, 2], vec![]);
        a.endpoint = Some(ClientEndpoint::Udp(addr_a));
        a.note_phone(addr_a);
        a.last_seen = Some(Instant::now());
        let mut b = MonitorClient::new("B".into(), vec![1], vec![]);
        b.endpoint = Some(ClientEndpoint::Udp(addr_b));
        b.note_phone(addr_b);
        b.last_seen = Some(Instant::now());
        mgr.add_client(a);
        mgr.add_client(b);
        let manager = Arc::new(RwLock::new(mgr));

        // A reply socket for the fan-out (its own UDP port).
        let (sender, _rx) = MonitorServer::start("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();

        let (tx, rx) = broadcast::channel(64);
        tokio::spawn(run_udp_fanout(rx, sender, manager.clone()));

        // 1. Echo from A on aux 1 → B receives it, A (source) does not.
        tx.send(MonitorStateEvent::SendEcho {
            source: ClientEndpoint::Udp(addr_a),
            input: 5,
            aux: 1,
            param: SendParam::Level,
            value: ParameterValue::Float(-6.0),
        })
        .unwrap();
        let got_b = recv_osc(&sock_b).await.expect("B should receive the echo");
        let (path, args) = msg(&got_b);
        assert_eq!(path, "/monitor/state/send/5/1/level");
        assert!(matches!(args, [OscType::Float(f)] if (*f - -6.0).abs() < 1e-6));
        assert!(
            recv_osc(&sock_a).await.is_none(),
            "source A must not receive its own echo"
        );

        // 2. Poll push on aux 2 → only A is permitted; B must not receive it.
        tx.send(MonitorStateEvent::SendState {
            input: 7,
            aux: 2,
            level: -3.0,
            pan: 0.5,
            on: true,
            skip: None,
        })
        .unwrap();
        let got_a = recv_osc(&sock_a)
            .await
            .expect("A should receive aux-2 push");
        let (path, args) = msg(&got_a);
        assert_eq!(path, "/monitor/state/send/7/2");
        assert!(
            matches!(args, [OscType::Float(l), OscType::Float(p), OscType::Bool(o)]
                if (*l - -3.0).abs() < 1e-6 && (*p - 0.5).abs() < 1e-6 && *o)
        );
        assert!(
            recv_osc(&sock_b).await.is_none(),
            "B is not permitted aux 2"
        );

        // 3. Poll push on aux 1 → both A and B receive it.
        tx.send(MonitorStateEvent::SendState {
            input: 7,
            aux: 1,
            level: -9.0,
            pan: 0.0,
            on: false,
            skip: None,
        })
        .unwrap();
        assert_eq!(
            msg(&recv_osc(&sock_a).await.unwrap()).0,
            "/monitor/state/send/7/1"
        );
        assert_eq!(
            msg(&recv_osc(&sock_b).await.unwrap()).0,
            "/monitor/state/send/7/1"
        );
    }

    /// A snapshot starts with the profile's auxes and inputs in the operator's
    /// order.
    #[tokio::test]
    async fn udp_snapshot_starts_with_the_ordered_channel_lists() {
        let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (sender, _rx) = MonitorServer::start("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let (tx, rx) = broadcast::channel(8);
        tokio::spawn(run_udp_fanout(
            rx,
            sender,
            Arc::new(RwLock::new(MonitorManager::new())),
        ));
        let send = |input, aux| (input, aux, -10.0, 0.0, true);
        tx.send(MonitorStateEvent::ClientState {
            endpoint: ClientEndpoint::Udp(sock.local_addr().unwrap()),
            snapshot: ClientStateSnapshot {
                sends: vec![send(7, 3), send(7, 1), send(2, 3), send(2, 1)],
                input_names: vec![],
                aux_names: vec![],
                aux_strips: vec![(3, 0.0, false), (1, 0.0, false)],
            },
        })
        .unwrap();

        for (path, list) in [
            ("/monitor/state/auxes", [3, 1]),
            ("/monitor/state/inputs", [7, 2]),
        ] {
            let got = recv_osc(&sock).await.expect("a snapshot");
            assert_eq!(msg(&got), (path, &list.map(OscType::Int)[..]));
        }
        assert_eq!(
            msg(&recv_osc(&sock).await.unwrap()).0,
            "/monitor/state/send/7/3"
        );
    }

    /// A name change reaches the clients that see the channel, on the path the
    /// snapshot uses.
    #[tokio::test]
    async fn udp_name_change_reaches_clients_that_see_the_channel() {
        let sock_a = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let sock_b = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut mgr = MonitorManager::new();
        for (name, sock, auxes, inputs) in [
            ("A", &sock_a, vec![1], vec![]),
            ("B", &sock_b, vec![2], vec![1, 2]),
        ] {
            let mut c = MonitorClient::new(name.into(), auxes, inputs);
            c.endpoint = Some(ClientEndpoint::Udp(sock.local_addr().unwrap()));
            c.note_phone(sock.local_addr().unwrap());
            c.last_seen = Some(Instant::now());
            mgr.add_client(c);
        }
        let (sender, _rx) = MonitorServer::start("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let (tx, rx) = broadcast::channel(8);
        tokio::spawn(run_udp_fanout(rx, sender, Arc::new(RwLock::new(mgr))));

        for (channel, name) in [(ChannelId::Input(5), "Kick"), (ChannelId::Aux(1), "Drums")] {
            tx.send(MonitorStateEvent::NameState {
                channel,
                name: name.into(),
            })
            .unwrap();
        }
        for (path, name) in [
            ("/monitor/state/name/input/5", "Kick"),
            ("/monitor/state/name/aux/1", "Drums"),
        ] {
            let got = recv_osc(&sock_a).await.expect("A sees both channels");
            let (got_path, args) = msg(&got);
            assert_eq!(got_path, path);
            assert!(matches!(args, [OscType::String(s)] if s == name));
        }
        assert!(recv_osc(&sock_b).await.is_none(), "B sees neither");
    }

    /// Audit A7. The unknown-name reply reaches the client that asked.
    #[tokio::test]
    async fn unknown_client_reply_is_an_osc_error() {
        let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (sender, _rx) = MonitorServer::start("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let (tx, rx) = broadcast::channel(8);
        tokio::spawn(run_udp_fanout(
            rx,
            sender,
            Arc::new(RwLock::new(MonitorManager::new())),
        ));

        tx.send(MonitorStateEvent::UnknownClient {
            endpoint: ClientEndpoint::Udp(sock.local_addr().unwrap()),
            name: "Drumer".into(),
        })
        .unwrap();

        let got = recv_osc(&sock).await.expect("the asker gets the error");
        let (path, args) = msg(&got);
        assert_eq!(path, "/monitor/error");
        assert!(matches!(args,
            [OscType::String(kind), OscType::String(name)]
                if kind == "unknown_client" && name == "Drumer"));
    }

    /// Audit A1. An echo reaches only clients that can see its input. It
    /// used to reach every client permitted the aux, and the Android app then
    /// grew a strip for the hidden input and shifted the rest of the row.
    #[tokio::test]
    async fn udp_echo_skips_clients_that_cannot_see_the_input() {
        let sock_src = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let sock_sees = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let sock_hidden = UdpSocket::bind("127.0.0.1:0").await.unwrap();

        let mut mgr = MonitorManager::new();
        for (name, sock, inputs) in [
            ("Src", &sock_src, vec![]),
            ("Sees", &sock_sees, vec![4, 5]),
            ("Hidden", &sock_hidden, vec![1, 2, 3]),
        ] {
            let mut c = MonitorClient::new(name.into(), vec![1], inputs);
            c.endpoint = Some(ClientEndpoint::Udp(sock.local_addr().unwrap()));
            c.note_phone(sock.local_addr().unwrap());
            c.last_seen = Some(Instant::now());
            mgr.add_client(c);
        }
        let manager = Arc::new(RwLock::new(mgr));
        let (sender, _rx) = MonitorServer::start("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let (tx, rx) = broadcast::channel(64);
        tokio::spawn(run_udp_fanout(rx, sender, manager));

        tx.send(MonitorStateEvent::SendEcho {
            source: ClientEndpoint::Udp(sock_src.local_addr().unwrap()),
            input: 5,
            aux: 1,
            param: SendParam::Level,
            value: ParameterValue::Float(-6.0),
        })
        .unwrap();

        let got = recv_osc(&sock_sees)
            .await
            .expect("a client that sees input 5 gets the echo");
        assert_eq!(msg(&got).0, "/monitor/state/send/5/1/level");
        assert!(
            recv_osc(&sock_hidden).await.is_none(),
            "a client that can't see input 5 must not get its echo"
        );
    }
}
