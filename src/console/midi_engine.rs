//! MIDI output engine (v0.1.2).
//!
//! Owns a dedicated background thread that sends raw MIDI out a system port (or
//! a virtual port we create) via the `midir` crate. `midir`'s API is blocking
//! and its connection handle is not `Send`, so — exactly like the Stream Deck
//! device thread ([`crate::console::streamdeck_engine`]) — the connection lives
//! on its own `std::thread` and the rest of the app talks to it over an `mpsc`
//! channel.
//!
//! There is a single active MIDI output. MIDI cue triggers carry no target
//! reference: they are simply encoded to bytes and pushed onto the command
//! channel, so firing them from the async recall path never blocks tokio.
//!
//! The thread re-enumerates available output ports every ~2 s so the Setup UI's
//! port combo stays fresh; the UI reads the cached state via `try_read` each
//! frame. The same scan notices that the connected port was unplugged, and opens
//! it again when it is back.
//!
//! ## Platform notes
//! - **macOS / Linux**: can create a *virtual* output port named `S21_HiJack`
//!   that other apps (Ableton, etc.) see as a MIDI source with zero setup.
//! - **Windows**: WinMM cannot create virtual ports — route through an existing
//!   port (e.g. loopMIDI). `create_virtual` returns an error there.

use std::sync::mpsc;
use std::sync::{Arc, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use midir::{MidiOutput, MidiOutputConnection};
use tracing::{debug, info, warn};

/// `midir` client name shown to the host MIDI system.
const CLIENT_NAME: &str = "S21_HiJack";

/// Suffix appended to the connected-port label when we created a virtual port,
/// so the UI can show "S21_HiJack (virtual)".
const VIRTUAL_SUFFIX: &str = " (virtual)";

/// Cached state the UI reads each frame via `try_read()`.
#[derive(Default, Clone)]
pub struct MidiEngineState {
    /// Names of available output ports (re-enumerated every ~2 s).
    pub available: Vec<String>,
    /// Label of the currently-connected port, if any (a port name, or
    /// `"<name> (virtual)"` for a virtual port we created).
    pub connected: Option<String>,
    /// Last connect / send error, surfaced in the UI.
    pub last_error: Option<String>,
}

/// Commands sent from the app to the MIDI thread.
enum MidiCmd {
    /// Connect to an existing output port by name.
    Connect(String),
    /// Create and connect to a virtual output port with the given name
    /// (macOS / Linux only).
    CreateVirtual(String),
    /// Disconnect the current port (if any).
    Disconnect,
    /// Send raw MIDI bytes out the connected port. Silently dropped (with a
    /// logged error) when not connected.
    Send(Vec<u8>),
    /// Tell the worker thread to exit cleanly.
    Shutdown,
}

/// Public handle. Cheap to clone via `Arc`. Spawns the MIDI thread on
/// construction and never blocks the caller.
pub struct MidiEngine {
    cmd_tx: mpsc::Sender<MidiCmd>,
    state: Arc<RwLock<MidiEngineState>>,
    /// Held so we can `take().join()` on Drop. Mutex keeps the engine
    /// `Send + Sync` for `Arc<MidiEngine>`.
    join: std::sync::Mutex<Option<JoinHandle<()>>>,
}

impl MidiEngine {
    /// Construct the engine, spawning the MIDI thread immediately. Starts
    /// disconnected and enumerates available ports every ~2 s.
    pub fn new() -> Arc<Self> {
        let (cmd_tx, cmd_rx) = mpsc::channel::<MidiCmd>();
        let state = Arc::new(RwLock::new(MidiEngineState::default()));
        let state_thread = state.clone();
        let join = std::thread::Builder::new()
            .name("midi".into())
            .spawn(move || run_midi_thread(cmd_rx, state_thread))
            .expect("spawn midi worker thread");
        Arc::new(Self {
            cmd_tx,
            state,
            join: std::sync::Mutex::new(Some(join)),
        })
    }

    /// True iff the platform can create virtual MIDI output ports.
    pub fn supports_virtual_ports() -> bool {
        cfg!(unix)
    }

    /// Snapshot of available output port names (re-enumerated every ~2 s).
    pub fn available_ports(&self) -> Vec<String> {
        self.state
            .read()
            .map(|s| s.available.clone())
            .unwrap_or_default()
    }

    /// Label of the connected port, if any.
    pub fn connected_port(&self) -> Option<String> {
        self.state.read().ok().and_then(|s| s.connected.clone())
    }

    /// Whether a port is currently connected.
    pub fn is_connected(&self) -> bool {
        self.connected_port().is_some()
    }

    /// Last error message, if any.
    pub fn last_error(&self) -> Option<String> {
        self.state.read().ok().and_then(|s| s.last_error.clone())
    }

    /// Request a connect to an existing output port by name.
    pub fn connect(&self, port_name: String) {
        let _ = self.cmd_tx.send(MidiCmd::Connect(port_name));
    }

    /// Request creation of a virtual output port (macOS / Linux only).
    pub fn create_virtual(&self, port_name: String) {
        let _ = self.cmd_tx.send(MidiCmd::CreateVirtual(port_name));
    }

    /// Disconnect the current port.
    pub fn disconnect(&self) {
        let _ = self.cmd_tx.send(MidiCmd::Disconnect);
    }

    /// Send raw MIDI bytes (non-blocking enqueue). Dropped if not connected.
    pub fn send(&self, bytes: Vec<u8>) {
        let _ = self.cmd_tx.send(MidiCmd::Send(bytes));
    }
}

impl Drop for MidiEngine {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(MidiCmd::Shutdown);
        if let Ok(mut guard) = self.join.lock() {
            if let Some(handle) = guard.take() {
                let _ = handle.join();
            }
        }
    }
}

// ─── Worker thread ───────────────────────────────────────────────────

/// How often the output ports are listed again.
const SCAN_INTERVAL: Duration = Duration::from_secs(2);

/// The output the operator asked for. Kept while it's unplugged, so it can be
/// opened again when it is back.
#[derive(Clone, Debug, PartialEq)]
enum Desired {
    Port(String),
    Virtual(String),
}

/// The MIDI system as the worker uses it; the tests bring their own.
trait MidiPorts {
    type Conn;
    /// Output port names, or `None` if they can't be listed now.
    fn list(&mut self) -> Option<Vec<String>>;
    fn open(&mut self, desired: &Desired) -> Result<Self::Conn, String>;
    fn send(&mut self, conn: &mut Self::Conn, bytes: &[u8]) -> Result<(), String>;
}

struct SystemPorts;

impl MidiPorts for SystemPorts {
    type Conn = MidiOutputConnection;

    fn list(&mut self) -> Option<Vec<String>> {
        let out = MidiOutput::new(&format!("{CLIENT_NAME} scan"))
            .inspect_err(|e| debug!("MIDI enumerate: init failed: {e}"))
            .ok()?;
        Some(
            out.ports()
                .iter()
                .filter_map(|p| out.port_name(p).ok())
                .collect(),
        )
    }

    fn open(&mut self, desired: &Desired) -> Result<MidiOutputConnection, String> {
        match desired {
            Desired::Port(name) => connect_named(name),
            Desired::Virtual(name) => create_virtual_conn(name),
        }
    }

    fn send(&mut self, conn: &mut MidiOutputConnection, bytes: &[u8]) -> Result<(), String> {
        conn.send(bytes).map_err(|e| e.to_string())
    }
}

struct Worker<P: MidiPorts> {
    ports: P,
    conn: Option<P::Conn>,
    desired: Option<Desired>,
    state: Arc<RwLock<MidiEngineState>>,
}

fn run_midi_thread(cmd_rx: mpsc::Receiver<MidiCmd>, state: Arc<RwLock<MidiEngineState>>) {
    let mut worker = Worker {
        ports: SystemPorts,
        conn: None,
        desired: None,
        state,
    };
    let mut next_scan = Instant::now();
    loop {
        match cmd_rx.recv_timeout(next_scan.saturating_duration_since(Instant::now())) {
            Ok(MidiCmd::Shutdown) => return,
            Ok(cmd) => worker.handle(cmd),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                worker.scan();
                next_scan = Instant::now() + SCAN_INTERVAL;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}

impl<P: MidiPorts> Worker<P> {
    fn handle(&mut self, cmd: MidiCmd) {
        match cmd {
            MidiCmd::Connect(name) => self.connect(Desired::Port(name)),
            MidiCmd::CreateVirtual(name) => self.connect(Desired::Virtual(name)),
            MidiCmd::Disconnect => {
                self.desired = None;
                if self.conn.take().is_some() {
                    info!("MIDI output disconnected");
                }
                self.set_state(None, None);
            }
            MidiCmd::Send(bytes) => {
                if self.conn.is_none() {
                    // `last_error` says why there is none; keep it.
                    warn!("MIDI message not sent: no port connected");
                    return;
                }
                let mut sent = self.send(&bytes);
                // One failure may be a hiccup: the rest of the cue's messages
                // are right behind.
                if sent.is_err() && matches!(self.desired, Some(Desired::Port(_))) {
                    self.conn = None;
                    if self.open_desired().is_ok() {
                        sent = self.send(&bytes);
                    }
                }
                if let Err(e) = sent {
                    warn!("MIDI send failed: {e}");
                    // Opened again by the next scan that lists the port. A
                    // virtual port is the app's own and can't be unplugged.
                    if matches!(self.desired, Some(Desired::Port(_))) {
                        self.conn = None;
                        self.set_state(None, Some(format!("send failed: {e}")));
                    } else if let Ok(mut s) = self.state.write() {
                        s.last_error = Some(format!("send failed: {e}"));
                    }
                }
            }
            // The thread's own loop ends on this.
            MidiCmd::Shutdown => {}
        }
    }

    fn send(&mut self, bytes: &[u8]) -> Result<(), String> {
        match self.conn.as_mut() {
            Some(conn) => self.ports.send(conn, bytes),
            None => Err("no port connected".into()),
        }
    }

    fn connect(&mut self, desired: Desired) {
        self.conn = None; // drop any existing connection first
        self.desired = Some(desired);
        if let Err(e) = self.open_desired() {
            warn!(desired = ?self.desired, "MIDI connect failed: {e}");
        }
    }

    fn open_desired(&mut self) -> Result<(), String> {
        let Some(desired) = self.desired.clone() else {
            return Ok(());
        };
        match self.ports.open(&desired) {
            Ok(c) => {
                self.conn = Some(c);
                let label = match desired {
                    Desired::Port(name) => name,
                    Desired::Virtual(name) => format!("{name}{VIRTUAL_SUFFIX}"),
                };
                info!(port = %label, "MIDI output connected");
                self.set_state(Some(label), None);
                Ok(())
            }
            Err(e) => {
                self.set_state(None, Some(e.clone()));
                Err(e)
            }
        }
    }

    /// List the ports, let go of a port that is gone, and open the one the
    /// operator asked for once it is there.
    fn scan(&mut self) {
        // Failing to list them says nothing about the connected one.
        let Some(listed) = self.ports.list() else {
            return;
        };
        if let Some(Desired::Port(name)) = self.desired.clone() {
            let there = listed.contains(&name);
            if self.conn.is_some() && !there {
                // Sending to it may go on without an error.
                warn!(port = %name, "MIDI output vanished, disconnecting");
                self.conn = None;
                self.set_state(
                    None,
                    Some(format!("'{name}' is gone; reconnects when it is back")),
                );
            } else if self.conn.is_none()
                && there
                && let Err(e) = self.open_desired()
            {
                debug!(port = %name, "MIDI reconnect failed: {e}");
            }
        }
        if let Ok(mut s) = self.state.write() {
            s.available = listed;
        }
    }

    fn set_state(&self, connected: Option<String>, last_error: Option<String>) {
        if let Ok(mut s) = self.state.write() {
            s.connected = connected;
            s.last_error = last_error;
        }
    }
}

/// Connect to an existing output port by name.
fn connect_named(name: &str) -> Result<MidiOutputConnection, String> {
    let out = MidiOutput::new(CLIENT_NAME).map_err(|e| format!("MIDI init failed: {e}"))?;
    let ports = out.ports();
    let port = ports
        .iter()
        .find(|p| out.port_name(p).map(|n| n == name).unwrap_or(false))
        .cloned()
        .ok_or_else(|| format!("MIDI port '{name}' not found"))?;
    out.connect(&port, name)
        .map_err(|e| format!("connect failed: {e}"))
}

/// Create + connect a virtual output port (macOS / Linux only).
#[cfg(unix)]
fn create_virtual_conn(name: &str) -> Result<MidiOutputConnection, String> {
    use midir::os::unix::VirtualOutput;
    let out = MidiOutput::new(CLIENT_NAME).map_err(|e| format!("MIDI init failed: {e}"))?;
    out.create_virtual(name)
        .map_err(|e| format!("virtual port create failed: {e}"))
}

#[cfg(not(unix))]
fn create_virtual_conn(_name: &str) -> Result<MidiOutputConnection, String> {
    Err("Virtual MIDI ports are not supported on this platform; route through an existing port (e.g. loopMIDI)".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A MIDI system whose ports the test plugs and unplugs.
    #[derive(Default)]
    struct FakePorts {
        /// `None`: listing fails.
        listed: Option<Vec<String>>,
        send_fails: bool,
        /// The next send fails, and none after it.
        hiccup: bool,
        sent: Vec<Vec<u8>>,
    }

    impl MidiPorts for FakePorts {
        type Conn = ();
        fn list(&mut self) -> Option<Vec<String>> {
            self.listed.clone()
        }
        fn open(&mut self, desired: &Desired) -> Result<(), String> {
            match desired {
                Desired::Port(name) if !self.listed.iter().flatten().any(|p| p == name) => {
                    Err(format!("MIDI port '{name}' not found"))
                }
                _ => Ok(()),
            }
        }
        fn send(&mut self, _: &mut (), bytes: &[u8]) -> Result<(), String> {
            if self.send_fails || std::mem::take(&mut self.hiccup) {
                return Err("gone".into());
            }
            self.sent.push(bytes.to_vec());
            Ok(())
        }
    }

    fn worker(listed: &[&str]) -> Worker<FakePorts> {
        let mut w = Worker {
            ports: FakePorts::default(),
            conn: None,
            desired: None,
            state: Arc::default(),
        };
        plug(&mut w, listed);
        w
    }

    fn plug(w: &mut Worker<FakePorts>, listed: &[&str]) {
        w.ports.listed = Some(listed.iter().map(|p| p.to_string()).collect());
    }

    fn connected(w: &Worker<FakePorts>) -> Option<String> {
        w.state.read().unwrap().connected.clone()
    }

    #[test]
    fn an_unplugged_port_is_noticed_and_reconnected() {
        let mut w = worker(&["Synth"]);
        w.handle(MidiCmd::Connect("Synth".into()));
        w.scan();
        assert_eq!(connected(&w).as_deref(), Some("Synth"));

        plug(&mut w, &["Other"]);
        w.scan();
        assert_eq!(connected(&w), None);
        let why = w.state.read().unwrap().last_error.clone().unwrap();
        assert!(why.contains("Synth"), "{why}");

        plug(&mut w, &["Other", "Synth"]);
        w.scan();
        assert_eq!(connected(&w).as_deref(), Some("Synth"));
        assert_eq!(w.state.read().unwrap().last_error, None);
        w.handle(MidiCmd::Send(vec![0xC0, 5]));
        assert_eq!(w.ports.sent, [vec![0xC0, 5]]);
    }

    #[test]
    fn a_port_missing_at_launch_is_opened_when_it_appears() {
        let mut w = worker(&[]);
        w.handle(MidiCmd::Connect("Synth".into()));
        assert_eq!(connected(&w), None);
        plug(&mut w, &["Synth"]);
        w.scan();
        assert_eq!(connected(&w).as_deref(), Some("Synth"));
    }

    #[test]
    fn a_failed_send_drops_the_connection_until_the_next_scan() {
        let mut w = worker(&["Synth"]);
        w.handle(MidiCmd::Connect("Synth".into()));
        w.ports.send_fails = true;
        w.handle(MidiCmd::Send(vec![0xC0, 5]));
        assert_eq!(connected(&w), None);
        w.ports.send_fails = false;
        w.scan();
        assert_eq!(connected(&w).as_deref(), Some("Synth"));
    }

    #[test]
    fn one_failed_send_loses_no_message() {
        let mut w = worker(&["Synth"]);
        w.handle(MidiCmd::Connect("Synth".into()));
        w.ports.hiccup = true;
        w.handle(MidiCmd::Send(vec![0xB0, 0, 1]));
        w.handle(MidiCmd::Send(vec![0xC0, 5]));
        assert_eq!(w.ports.sent, [vec![0xB0, 0, 1], vec![0xC0, 5]]);
        assert_eq!(connected(&w).as_deref(), Some("Synth"));
    }

    #[test]
    fn a_disconnected_port_stays_disconnected() {
        let mut w = worker(&["Synth"]);
        w.handle(MidiCmd::Connect("Synth".into()));
        w.handle(MidiCmd::Disconnect);
        w.scan();
        assert_eq!(connected(&w), None);
    }

    /// The app's own port may not be in the list, and one failed listing
    /// doesn't mean the port is gone.
    #[test]
    fn a_virtual_port_and_a_failed_listing_change_nothing() {
        let mut w = worker(&["Synth"]);
        w.handle(MidiCmd::CreateVirtual("S21_HiJack".into()));
        w.scan();
        assert_eq!(connected(&w).as_deref(), Some("S21_HiJack (virtual)"));

        w.handle(MidiCmd::Connect("Synth".into()));
        w.ports.listed = None;
        w.scan();
        assert_eq!(connected(&w).as_deref(), Some("Synth"));
    }
}
