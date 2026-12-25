use std::net::SocketAddr;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::channel::ChannelId;

/// Connection timeout: a client is considered disconnected after this duration of silence.
const CONNECTION_TIMEOUT_SECS: u64 = 30;

/// Identifies a connected monitoring client across transports. Native clients
/// are addressed by their UDP source address; browser clients (the web
/// monitor) by an opaque per-connection id. Runtime-only — never persisted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ClientEndpoint {
    /// Native client over UDP/OSC, addressed by its source socket address.
    Udp(SocketAddr),
    /// Browser client over WebSocket, keyed by a per-connection id.
    Ws(u64),
}

/// A monitoring client profile: a musician who can control specific sends from a tablet.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MonitorClient {
    pub id: Uuid,
    /// Display name used in OSC paths (e.g., "Drummer", "Keys").
    pub name: String,
    /// Aux numbers this client may control (1-based).
    pub permitted_auxes: Vec<u16>,
    /// Input numbers visible to this client (1-based). Empty = all inputs.
    pub visible_inputs: Vec<u16>,
    /// Optional per-profile PIN. When `Some`, the web (WebSocket) login must
    /// present a matching PIN; `None` means name-only login (today's behaviour,
    /// and always the case for the native UDP path). Persisted in the show file;
    /// `#[serde(default)]` keeps older shows loading as "no PIN".
    #[serde(default)]
    pub pin: Option<String>,

    /// Endpoint of the connected client (runtime only): a UDP socket address
    /// or a web-socket connection id. `None` when not connected.
    #[serde(skip)]
    pub endpoint: Option<ClientEndpoint>,
    /// Timestamp of the last received message (runtime only).
    #[serde(skip)]
    pub last_seen: Option<Instant>,
    /// The UDP clients (phones) on this profile and when each was last heard
    /// (runtime only). Several may share it, also with web pages.
    #[serde(skip)]
    pub phones: Vec<(std::net::SocketAddr, Instant)>,
}

impl MonitorClient {
    /// Create a new client profile with a generated UUID.
    pub fn new(name: String, permitted_auxes: Vec<u16>, visible_inputs: Vec<u16>) -> Self {
        Self {
            id: Uuid::new_v4(),
            name,
            permitted_auxes,
            visible_inputs,
            pin: None,
            endpoint: None,
            last_seen: None,
            phones: Vec::new(),
        }
    }

    /// Check whether this client is allowed to control a given send.
    /// Returns true if the aux is in `permitted_auxes` AND the input is
    /// in `visible_inputs` (or `visible_inputs` is empty, meaning all).
    pub fn is_permitted(&self, input_ch: u16, aux_ch: u16) -> bool {
        let aux_ok = self.permitted_auxes.contains(&aux_ch);
        let input_ok = self.visible_inputs.is_empty() || self.visible_inputs.contains(&input_ch);
        aux_ok && input_ok
    }

    /// Whether this input or aux is part of the client's view.
    pub fn sees_channel(&self, channel: &ChannelId) -> bool {
        match channel {
            ChannelId::Input(n) => {
                self.visible_inputs.is_empty() || self.visible_inputs.contains(n)
            }
            ChannelId::Aux(n) => self.permitted_auxes.contains(n),
            _ => false,
        }
    }

    /// Whether the client is currently connected (has been seen within the timeout window).
    pub fn is_connected(&self) -> bool {
        self.last_seen.is_some_and(is_recent)
    }

    /// A message came from the phone at `addr`.
    pub fn note_phone(&mut self, addr: std::net::SocketAddr) {
        self.phones
            .retain(|(a, seen)| *a != addr && is_recent(*seen));
        self.phones.push((addr, Instant::now()));
    }

    /// The phones using this profile now.
    pub fn live_phones(&self) -> impl Iterator<Item = std::net::SocketAddr> + '_ {
        self.phones
            .iter()
            .filter(|(_, seen)| is_recent(*seen))
            .map(|(addr, _)| *addr)
    }
}

fn is_recent(seen: Instant) -> bool {
    seen.elapsed().as_secs() < CONNECTION_TIMEOUT_SECS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creation() {
        let client = MonitorClient::new("Drummer".into(), vec![1, 2], vec![1, 2, 3]);
        assert_eq!(client.name, "Drummer");
        assert_eq!(client.permitted_auxes, vec![1, 2]);
        assert_eq!(client.visible_inputs, vec![1, 2, 3]);
        assert!(client.endpoint.is_none());
        assert!(client.last_seen.is_none());
        assert!(!client.is_connected());
    }

    #[test]
    fn is_permitted_checks_both_aux_and_input() {
        let client = MonitorClient::new("Keys".into(), vec![1, 3], vec![5, 10]);

        // Permitted: aux 1, input 5
        assert!(client.is_permitted(5, 1));
        // Permitted: aux 3, input 10
        assert!(client.is_permitted(10, 3));
        // Denied: aux 2 not permitted
        assert!(!client.is_permitted(5, 2));
        // Denied: input 6 not visible
        assert!(!client.is_permitted(6, 1));
        // Denied: both wrong
        assert!(!client.is_permitted(6, 2));
    }

    #[test]
    fn empty_visible_inputs_means_all() {
        let client = MonitorClient::new("FOH".into(), vec![1], vec![]);
        // Any input should be permitted when visible_inputs is empty
        assert!(client.is_permitted(1, 1));
        assert!(client.is_permitted(60, 1));
        // But aux still must match
        assert!(!client.is_permitted(1, 2));
    }

    #[test]
    fn serde_round_trip() {
        let original = MonitorClient::new("Bass".into(), vec![2, 4], vec![1, 2]);
        let json = serde_json::to_string(&original).unwrap();
        let loaded: MonitorClient = serde_json::from_str(&json).unwrap();

        assert_eq!(loaded.id, original.id);
        assert_eq!(loaded.name, "Bass");
        assert_eq!(loaded.permitted_auxes, vec![2, 4]);
        assert_eq!(loaded.visible_inputs, vec![1, 2]);
        // Skipped fields should be None after deserialization
        assert!(loaded.endpoint.is_none());
        assert!(loaded.last_seen.is_none());
    }

    #[test]
    fn is_connected_respects_timeout() {
        let mut client = MonitorClient::new("Test".into(), vec![1], vec![]);

        // Not connected initially
        assert!(!client.is_connected());

        // Mark as seen now — should be connected
        client.last_seen = Some(Instant::now());
        assert!(client.is_connected());
    }
}
