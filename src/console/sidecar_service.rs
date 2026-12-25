//! Fader sidecar service — binding-table runtime on the tokio side.
//!
//! Sits between the sidecar MIDI engine (device thread, dumb bytes)
//! and the console: decodes hardware events through each binding's
//! taper and writes the result to the desk (or a raw OSC target), and
//! mirrors console-state changes back onto motorized faders.
//!
//! ## Feedback-loop protection (the key correctness concern)
//! A motor fader creates a potential loop: console echo → motor move →
//! (surface echoes the move) → MIDI in → console send → …. Three
//! guards, mirroring `gang_engine`'s proven suppression shape:
//! 1. **Touch gate** — while an MCU touch note is held, motor pushes to
//!    that control are suppressed (the motor never fights the hand);
//!    on release the motor snaps to console truth once.
//! 2. **`sent_to_console`** — values we just sent (and optimistically
//!    mirrored) are consumed-on-match by the motor poll so our own
//!    write's generation bump doesn't bounce back to the motor.
//! 3. **`motor_echo`** — the positions we just drove a motor through (a
//!    whole ramp, for a long move) are matched against inbound hardware
//!    events so surfaces that echo motor moves (most non-touch CC boards)
//!    don't loop back to the console.
//!
//! Long motor moves are ramped over several ticks, since one full-travel
//! command slams the fader into its end stop (D700 field note 23), and the
//! motor poll compares against where the fader actually is (audit M19).
//!
//! ## Console-wins sync
//! On console (re)connect, MIDI (re)connect, enable, and show load the
//! service sweeps console state out to every feedback-capable motor —
//! stale hardware positions never blast the console (requirement:
//! "the sidecar can be all messed up when connecting").
//!
//! ## Disable semantics
//! The master rocker only flips `SidecarConfig::enabled`; this service
//! then drops both directions while the MIDI connection and port scans
//! stay warm, so re-enable is instant and starts with a sync sweep.
//!
//! ## Ports
//! A surface wider than eight strips presents one MIDI port pair per bank,
//! so every hardware event carries its port slot and every binding names
//! one. Echo and touch state is keyed by (port, control): fader 1 on port 2
//! is not fader 1 on port 1.
//!
//! ## Displays and colour
//! When the show turns them on ([`SidecarConfig::display`]), each strip's
//! display shows the bound console channel's name and the parameter's
//! value, and its colour LEDs the channel's colour (see
//! `sidecar_display`). Text is diffed against what was last written, so
//! only changed rows go out; colour is re-asserted every second because
//! the D700's firmware takes idle LEDs back (field note 35b).
//!
//! ## Operator changes
//! A hardware move is an operator change, so after sending it the service
//! runs `inbound::apply_operator_change`: the same chain as a move on the
//! desk (mirror, dirty mark, override of a running fade, gangs, pan link,
//! macro learn). It can't rely on the console's echo for that: GP OSC
//! doesn't echo, and the iPad link's echo is screened as our own write.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::{RwLock, mpsc, watch};
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::console::connection::DaemonState;
use crate::console::console_tx::ConsoleTx;
use crate::console::cue_manager::CueManager;
use crate::console::sidecar_decode::{DecodeState, HwEvent, SurfaceEvent, decode, event_matches};
use crate::console::sidecar_display::{self, StripContent};
use crate::console::sidecar_learn::LearnShared;
use crate::model::parameter::{ParameterAddress, ParameterValue};
use crate::model::sidecar::{
    BindingTarget, ControlMode, ControlSelector, SIDECAR_PORTS, STRIPS_PER_PORT, SidecarBinding,
    SidecarConfig, SurfaceDisplay, taper_to_norm, taper_to_value,
};
use crate::model::state::ConsoleState;

/// Echo-suppression window (matches `gang_engine`).
const SUPPRESSION_WINDOW: Duration = Duration::from_millis(300);
/// Value tolerance for console-side echo matching (dB / units).
const FLOAT_TOLERANCE: f32 = 0.01;
/// Per-binding floor between console sends (~66 Hz per control; a
/// deliberate cap so a wide-open pitch-bend stream can't flood the
/// desk's ARM chip — snapshot recalls hit it far harder than this).
const CONSOLE_SEND_FLOOR: Duration = Duration::from_millis(15);
/// Motor poll / coalesce-flush cadence (~40 Hz — motors can't usefully
/// track faster).
const TICK: Duration = Duration::from_millis(25);
/// Display refresh cadence: every fourth tick (~10 Hz) is plenty for text.
const DISPLAY_EVERY_TICKS: u32 = 4;
/// How often strip colour is re-sent even when unchanged: the D700's idle
/// animation takes LEDs back from a host that stops asserting them.
const COLOR_REASSERT: Duration = Duration::from_secs(1);
/// Largest motor move in one command, in 14-bit steps: a full-travel move
/// becomes a ramp of about 20 steps, one per tick (~0.5 s). A single
/// full-travel command slams the fader into its end stop; about 20 steps
/// was smooth on the D700 (field note 23).
const MOTOR_MAX_STEP: u16 = 16383 / 20;
/// Where a motor move starts when the fader's position is unknown (just
/// connected, never reported): mid-travel. No single command then crosses
/// more than about half the travel, and a move to an end stop is always
/// ramped. The first sync used to send one full-travel command (audit M19).
const MOTOR_UNKNOWN_POS: u16 = 8192;
/// How far (normalized travel) the console may sit from a relative
/// encoder's last send before the encoder starts again from the console.
const RESEED_TOLERANCE: f32 = 0.005;
/// How long a raw OSC destination is idle before its host name is looked up
/// again.
const RAW_OSC_REFRESH: Duration = Duration::from_secs(60);
/// At most one raw OSC warning per destination in this time: a moving fader
/// sends many values a second.
const RAW_OSC_WARN_EVERY: Duration = Duration::from_secs(10);
/// Hardware-echo tolerance in 14-bit steps, per mode: a 7-bit surface
/// echoes our 14-bit motor value quantized to the MSB (up to 127 off).
fn motor_echo_tolerance(mode: &ControlMode) -> u16 {
    match mode {
        ControlMode::Absolute7 => 128,
        _ => 16,
    }
}

/// UI → service commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SvcCmd {
    /// Push console state onto all feedback-capable motors ("console
    /// wins"). Sent on enable, show load, binding add, and via the tab's
    /// "Sync surface now" button. Also clears decode state and ramps so
    /// edited bindings restart clean.
    SyncSurface,
    /// A sidecar port (re)connected: forget everything known about that
    /// port's half of the surface (fader positions, ramps, echo windows,
    /// held touches, what its displays show), then sync. Positions kept
    /// from before the reconnect made ramps start from where a fader used
    /// to be (audit M19). The other port's state stays: forgetting it
    /// would ramp its faders from mid-travel.
    SurfaceReconnected { port: u8 },
    /// A port's output came up after its input. As `SurfaceReconnected`, since
    /// the commands sent meanwhile moved nothing, but its input never went
    /// away, so the touches held there still hold.
    OutputConnected { port: u8 },
}

/// The live console connection as the sidecar sees it.
#[derive(Clone)]
pub struct SidecarLink {
    /// Write path to the desk.
    pub tx: ConsoleTx,
    /// The connection's shared state, so a hardware move runs the same
    /// operator-change chain as a move on the desk.
    pub daemon: DaemonState,
}

/// Everything the service task needs. All handles are shared with the
/// app; the receivers are owned.
pub struct SidecarDeps {
    pub config: Arc<RwLock<SidecarConfig>>,
    pub state: Arc<RwLock<ConsoleState>>,
    /// Decoded hardware events from the sidecar MIDI engine, with their
    /// port slot.
    pub hw_rx: mpsc::UnboundedReceiver<SurfaceEvent>,
    /// UI commands (sync requests).
    pub svc_rx: mpsc::UnboundedReceiver<SvcCmd>,
    /// Live console link, rewired after each (re)connect from
    /// `pickup_pending_engines`; `None` while disconnected.
    pub senders: watch::Receiver<Option<SidecarLink>>,
    /// For resolving `RawOsc { target_id }` against the show's targets.
    pub cue_manager: Arc<RwLock<CueManager>>,
    /// Offline mode. The console senders check it themselves; raw OSC
    /// targets need no console link, so it is checked here for them.
    pub offline: Arc<AtomicBool>,
    /// Learn capture shared with the Sidecar tab.
    pub learn: Arc<std::sync::Mutex<LearnShared>>,
    /// Motor output (port, control, mode, 14-bit position) — the app
    /// passes a closure onto `SidecarMidiEngine::motor_move`; tests pass a
    /// channel writer.
    pub motor: Arc<dyn Fn(u8, ControlSelector, ControlMode, u16) + Send + Sync>,
    /// Raw output for display text and colour (port, messages) — the app
    /// passes `SidecarMidiEngine::send`.
    pub surface: Arc<dyn Fn(u8, Vec<Vec<u8>>) + Send + Sync>,
}

/// Spawn the service on the ambient tokio runtime. Runs until the
/// hardware channel closes (i.e. the MIDI engine is dropped at app
/// shutdown). Callers outside a runtime context can `handle.spawn(run(deps))`.
pub fn spawn(deps: SidecarDeps) -> tokio::task::JoinHandle<()> {
    tokio::spawn(run(deps))
}

#[derive(Default)]
struct Runtime {
    decode: HashMap<Uuid, DecodeState>,
    /// Console-echo suppression: what we sent and which binding it came from,
    /// consumed on match.
    sent_to_console: HashMap<ParameterAddress, (f32, Instant, Uuid)>,
    /// Hardware-echo suppression: the positions we just drove each motor
    /// (port, control) through.
    motor_echo: HashMap<(u8, ControlSelector), MotorEcho>,
    /// Notes currently held down, with their port: the touched faders are
    /// those whose touch selector is among them.
    touched: HashSet<(u8, ControlSelector)>,
    /// Where each binding's fader is, as far as we know: the last position
    /// its hardware reported, or the last we commanded. The motor poll
    /// dedups against it.
    fader_pos: HashMap<Uuid, u16>,
    /// The last position a hand put each binding's fader in. While the surface
    /// has no output, that is where it still is, whatever was commanded.
    hand_pos: HashMap<Uuid, u16>,
    /// Long motor moves in progress, advanced one step per tick.
    ramps: HashMap<Uuid, MotorRamp>,
    /// The normalized value each binding last sent to the console, so a
    /// relative encoder notices the console moving away from it.
    last_sent_norm: HashMap<Uuid, f32>,
    /// Per-binding console-send rate limiting + pending coalesced value.
    last_console_send: HashMap<Uuid, Instant>,
    pending_console: HashMap<Uuid, f32>,
    /// Console-state generation at the last motor poll.
    last_generation: u64,
    /// What the displays and colour LEDs were last sent.
    display: DisplayCache,
    /// Ticks since the last display refresh.
    display_ticks: u32,
    /// Raw OSC destinations in use, each with a task of its own.
    raw_osc: HashMap<(String, u16), mpsc::UnboundedSender<Vec<u8>>>,
}

/// What the surface's displays were last told, so a refresh sends only
/// what changed.
#[derive(Default)]
struct DisplayCache {
    /// The protocol the cache was written in.
    mode: SurfaceDisplay,
    /// (port, strip, row) → text sent.
    text: HashMap<(u8, u8, u8), String>,
    /// Per port: the eight strip colours sent.
    colors: HashMap<u8, Vec<[u8; 3]>>,
    /// When colour was last sent, per port.
    colors_at: HashMap<u8, Instant>,
}

impl DisplayCache {
    fn forget_all(&mut self) {
        self.text.clear();
        self.colors.clear();
        self.colors_at.clear();
    }
}

/// The positions a motor was just driven through, until `until`. Reports
/// inside that range are the motor's own movement echoing back.
#[derive(Clone, Copy, Debug)]
struct MotorEcho {
    lo: u16,
    hi: u16,
    until: Instant,
}

impl MotorEcho {
    fn covers(&self, v14: u16, tolerance: u16) -> bool {
        v14.saturating_add(tolerance) >= self.lo && v14 <= self.hi.saturating_add(tolerance)
    }
}

/// A long motor move, spread over ticks (audit M19).
#[derive(Clone, Copy, Debug)]
struct MotorRamp {
    port: u8,
    control: ControlSelector,
    mode: ControlMode,
    touch: Option<ControlSelector>,
    /// Last position commanded.
    at: u16,
    to: u16,
}

pub async fn run(mut deps: SidecarDeps) {
    let mut rt = Runtime::default();
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    info!("Sidecar service started");
    loop {
        tokio::select! {
            ev = deps.hw_rx.recv() => {
                let Some(ev) = ev else {
                    info!("Sidecar service stopping — hardware channel closed");
                    return;
                };
                handle_hw_event(&deps, &mut rt, &ev).await;
            }
            cmd = deps.svc_rx.recv() => {
                match cmd {
                    Some(SvcCmd::SyncSurface) => sync_surface(&deps, &mut rt).await,
                    Some(
                        cmd @ (SvcCmd::SurfaceReconnected { port }
                        | SvcCmd::OutputConnected { port }),
                    ) => {
                        let on_port: HashSet<Uuid> = deps
                            .config
                            .read()
                            .await
                            .bindings
                            .iter()
                            .filter(|b| b.port == port)
                            .map(|b| b.id)
                            .collect();
                        rt.fader_pos.retain(|id, _| !on_port.contains(id));
                        if matches!(cmd, SvcCmd::SurfaceReconnected { .. }) {
                            rt.hand_pos.retain(|id, _| !on_port.contains(id));
                        }
                        let known = rt.hand_pos.iter().filter(|(id, _)| on_port.contains(id));
                        rt.fader_pos.extend(known.map(|(id, v14)| (*id, *v14)));
                        rt.ramps.retain(|_, r| r.port != port);
                        rt.motor_echo.retain(|(p, _), _| *p != port);
                        if matches!(cmd, SvcCmd::SurfaceReconnected { .. }) {
                            rt.touched.retain(|(p, _)| *p != port);
                        }
                        sync_surface(&deps, &mut rt).await;
                    }
                    None => {
                        // The UI half owns this sender for the app's
                        // lifetime — closure means shutdown.
                        info!("Sidecar service stopping — command channel closed");
                        return;
                    }
                }
            }
            changed = deps.senders.changed() => {
                if changed.is_err() {
                    // Watch sender dropped — app teardown. Exiting here
                    // also avoids a busy loop (a closed watch reports
                    // "changed" immediately, forever).
                    info!("Sidecar service stopping — sender watch closed");
                    return;
                }
                if deps.senders.borrow().is_some() {
                    // Console (re)connected — console wins.
                    sync_surface(&deps, &mut rt).await;
                }
            }
            _ = tick.tick() => {
                flush_pending_console(&deps, &mut rt).await;
                motor_poll(&deps, &mut rt).await;
                advance_ramps(&deps, &mut rt).await;
                rt.display_ticks += 1;
                if rt.display_ticks >= DISPLAY_EVERY_TICKS {
                    rt.display_ticks = 0;
                    refresh_display(&deps, &mut rt, Instant::now()).await;
                }
            }
        }
    }
}

/// One hardware event: learn capture, touch gating, decode, send.
async fn handle_hw_event(deps: &SidecarDeps, rt: &mut Runtime, sev: &SurfaceEvent) {
    let port = sev.port;
    let ev = &sev.ev;
    // Touches are followed even while learning or switched off. A release
    // dropped there left the fader "touched" and its motor never followed the
    // console again; a touch dropped there let the sync that comes with a new
    // binding, or with switching on, drive the motor under the hand.
    if let HwEvent::Note { channel, note, on } = *ev {
        let held = (port, ControlSelector::Note { channel, note });
        if on {
            rt.touched.insert(held);
        } else {
            rt.touched.remove(&held);
        }
    }

    // Learn swallows everything while armed (it lets go on detection or
    // after its timeout; audit M20).
    if LearnShared::wants(&deps.learn, Instant::now()) {
        LearnShared::feed(&deps.learn, port, ev, Instant::now());
        return;
    }

    let config = deps.config.read().await.clone();
    if !config.enabled {
        return;
    }

    // Touch-sense gate: note events matching a binding's touch selector
    // toggle the gate; on release, snap that motor to console truth so
    // the hand-off never leaves the fader parked on a stale position.
    if let HwEvent::Note { on, .. } = ev {
        let mut matched = false;
        for b in &config.bindings {
            if b.port == port
                && let Some(touch) = &b.touch
                && event_matches(touch, ev)
            {
                matched = true;
                if *on {
                    // The hand has it: stop moving the motor under it.
                    rt.ramps.remove(&b.id);
                    rt.motor_echo.remove(&(port, b.control));
                } else {
                    // The end of a fast move may still wait for its turn: sent
                    // first, or the motor would go back to the value before.
                    if let Some(norm) = rt.pending_console.remove(&b.id) {
                        rt.last_console_send.insert(b.id, Instant::now());
                        send_console_value(deps, rt, b, norm).await;
                    }
                    push_binding_to_motor(deps, rt, b).await;
                }
            }
        }
        if matched {
            return;
        }
    }

    let now = Instant::now();
    for b in &config.bindings {
        if !b.enabled || b.port != port {
            continue;
        }
        if b.mode.is_absolute()
            && event_matches(&b.control, ev)
            && let Some(v14) = absolute_v14(&b.mode, ev)
        {
            // Our own motor movement reported back: drop it.
            if is_motor_echo(rt, b, v14, now) {
                continue;
            }
            // Otherwise it's where the operator put the fader.
            hand_moved(rt, b, v14);
        }

        let st = rt.decode.entry(b.id).or_default();
        // A relative encoder starts from the console's value, and starts
        // again from it whenever the console has moved away from what this
        // binding last sent (a recall, a move on the desk). Seeded only once,
        // the next click after a recall jumped back to the old value
        // (audit M19).
        if matches!(b.mode, ControlMode::Relative(_))
            && let BindingTarget::ConsoleParameter { address } = &b.target
            && let Some(ParameterValue::Float(v)) = deps.state.read().await.get(address).cloned()
        {
            let console = taper_to_norm(&b.taper, v);
            let stale = match (st.last_norm, rt.last_sent_norm.get(&b.id)) {
                (None, _) => true,
                (Some(_), Some(sent)) => (sent - console).abs() > RESEED_TOLERANCE,
                (Some(_), None) => false,
            };
            if stale {
                st.last_norm = Some(console.clamp(0.0, 1.0));
                rt.pending_console.remove(&b.id);
            }
        }

        let Some(norm) = decode(b, st, ev, now) else {
            continue;
        };
        // A 14-bit CC position only exists once its MSB and LSB are paired,
        // so its echo check comes after decoding. It had none, and since H7
        // each echo ran the operator-change chain: it could cancel a fade,
        // mark the cell dirty, drive gangs and be learned (audit R2).
        if matches!(b.mode, ControlMode::Absolute14 { .. }) {
            let v14 = (norm * 16383.0).round() as u16;
            if is_motor_echo(rt, b, v14, now) {
                continue;
            }
            hand_moved(rt, b, v14);
        }
        dispatch_value(deps, rt, b, norm, now).await;
    }
}

/// The operator moved `b`'s fader to `v14`. A motor ramp still heading
/// somewhere else would fight the hand, so it stops (audit M19).
fn hand_moved(rt: &mut Runtime, b: &SidecarBinding, v14: u16) {
    rt.fader_pos.insert(b.id, v14);
    rt.hand_pos.insert(b.id, v14);
    rt.ramps.remove(&b.id);
}

/// Is a hand on `b`'s fader?
fn is_touched(rt: &Runtime, b: &SidecarBinding) -> bool {
    b.touch
        .is_some_and(|touch| rt.touched.contains(&(b.port, touch)))
}

/// Is `v14`, reported by `b`'s control, our own motor movement coming back?
fn is_motor_echo(rt: &Runtime, b: &SidecarBinding, v14: u16, now: Instant) -> bool {
    rt.motor_echo
        .get(&(b.port, b.control))
        .is_some_and(|echo| now <= echo.until && echo.covers(v14, motor_echo_tolerance(&b.mode)))
}

/// Route a decoded normalized position to the binding's target,
/// applying the taper and the per-binding console-send floor.
async fn dispatch_value(
    deps: &SidecarDeps,
    rt: &mut Runtime,
    b: &SidecarBinding,
    norm: f32,
    now: Instant,
) {
    match &b.target {
        BindingTarget::ConsoleParameter { .. } => {
            // Coalesce: latest-wins under the per-binding send floor;
            // the tick loop flushes what's pending.
            let due = rt
                .last_console_send
                .get(&b.id)
                .is_none_or(|t| now.duration_since(*t) >= CONSOLE_SEND_FLOOR);
            if due {
                rt.pending_console.remove(&b.id);
                rt.last_console_send.insert(b.id, now);
                send_console_value(deps, rt, b, norm).await;
            } else {
                rt.pending_console.insert(b.id, norm);
            }
        }
        BindingTarget::RawOsc { .. } => {
            send_raw_osc(deps, rt, b, norm).await;
        }
    }
}

/// Send one value to the console (with optimistic mirror update).
async fn send_console_value(deps: &SidecarDeps, rt: &mut Runtime, b: &SidecarBinding, norm: f32) {
    let BindingTarget::ConsoleParameter { address } = &b.target else {
        return;
    };
    let Some(link) = deps.senders.borrow().clone() else {
        // No console link — nothing sensible to do with the move.
        return;
    };
    let raw = taper_to_value(&b.taper, norm);
    let value = address.parameter.clamp_value(ParameterValue::Float(raw));
    let ParameterValue::Float(v) = value else {
        return;
    };

    rt.sent_to_console
        .insert(address.clone(), (v, Instant::now(), b.id));
    rt.last_sent_norm.insert(b.id, taper_to_norm(&b.taper, v));
    if link.tx.send_parameter(address, &value).await.is_sent() {
        // An operator change: updates the mirror (so the UI reflects the
        // move at once) and runs the rest of the chain. The console's echo
        // then matches both this value and the suppression entry above.
        crate::console::inbound::apply_operator_change(&link.daemon, address, &value).await;
    } else {
        debug!(%address, "Sidecar console send failed to encode");
    }
}

/// Send a raw OSC value to an external target (fire-and-forget UDP, by the
/// destination's own task). The tapered value is appended as a trailing Float
/// after the fixed args.
async fn send_raw_osc(deps: &SidecarDeps, rt: &mut Runtime, b: &SidecarBinding, norm: f32) {
    if deps.offline.load(Ordering::Relaxed) {
        return;
    }
    let BindingTarget::RawOsc {
        target_id,
        host,
        port,
        path,
        args,
    } = &b.target
    else {
        return;
    };

    // Resolve destination: named target first, inline host/port second.
    let dest = if let Some(id) = target_id {
        let mgr = deps.cue_manager.read().await;
        mgr.osc_targets.get(id).map(|t| (t.host.clone(), t.port))
    } else {
        None
    };
    let (host, port) = match dest {
        Some(hp) => hp,
        None => match (host, port) {
            (Some(h), Some(p)) => (h.clone(), *p),
            _ => {
                debug!(binding = %b.label, "Raw OSC binding has no destination");
                return;
            }
        },
    };

    let mut osc_args: Vec<rosc::OscType> = args.iter().map(|a| a.to_osc()).collect();
    osc_args.push(rosc::OscType::Float(taper_to_value(&b.taper, norm)));
    let packet = rosc::OscPacket::Message(rosc::OscMessage {
        addr: path.clone(),
        args: osc_args,
    });
    let Ok(buf) = rosc::encoder::encode(&packet) else {
        warn!(path = %path, "Raw OSC encode failed");
        return;
    };

    let out = rt.raw_osc.entry((host.clone(), port)).or_insert_with(|| {
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(run_raw_osc_out(host, port, rx));
        tx
    });
    let _ = out.send(buf);
}

/// Sends one raw OSC destination's datagrams in order, on a task of its own so
/// that looking up its host name holds up no fader, motor or display. Ends
/// when the service does.
async fn run_raw_osc_out(host: String, port: u16, mut rx: mpsc::UnboundedReceiver<Vec<u8>>) {
    let mut out: Option<(std::net::SocketAddr, tokio::net::UdpSocket)> = None;
    let mut warned_at: Option<Instant> = None;
    loop {
        let buf = match tokio::time::timeout(RAW_OSC_REFRESH, rx.recv()).await {
            Ok(Some(buf)) => buf,
            Ok(None) => return,
            // Nobody waits now: see whether the name has moved to another
            // address. If it can't be looked up, the old one stays.
            Err(_) => {
                if out.is_some()
                    && let Ok(fresh) = open_raw_osc(&host, port).await
                {
                    out = Some(fresh);
                }
                continue;
            }
        };
        let sent = match &out {
            Some((dest, socket)) => socket.send_to(&buf, dest).await.map(drop),
            None => match open_raw_osc(&host, port).await {
                Ok((dest, socket)) => {
                    let sent = socket.send_to(&buf, dest).await.map(drop);
                    out = Some((dest, socket));
                    sent
                }
                Err(e) => {
                    // What queued up meanwhile would wait for a lookup each.
                    while rx.try_recv().is_ok() {}
                    Err(e)
                }
            },
        };
        if let Err(e) = sent
            && warned_at.is_none_or(|t| t.elapsed() >= RAW_OSC_WARN_EVERY)
        {
            warned_at = Some(Instant::now());
            warn!(%host, port, "Sidecar raw OSC not sent: {e}");
        }
    }
}

async fn open_raw_osc(
    host: &str,
    port: u16,
) -> std::io::Result<(std::net::SocketAddr, tokio::net::UdpSocket)> {
    let dest = crate::osc::resolve_udp_target(host, port).await?;
    let socket = tokio::net::UdpSocket::bind(crate::osc::unspecified_bind_for(&dest)).await?;
    Ok((dest, socket))
}

/// Flush coalesced console values whose send floor has elapsed.
async fn flush_pending_console(deps: &SidecarDeps, rt: &mut Runtime) {
    if rt.pending_console.is_empty() {
        return;
    }
    let config = deps.config.read().await.clone();
    if !config.enabled {
        rt.pending_console.clear();
        return;
    }
    let now = Instant::now();
    let due: Vec<(Uuid, f32)> = rt
        .pending_console
        .iter()
        .filter(|(id, _)| {
            rt.last_console_send
                .get(id)
                .is_none_or(|t| now.duration_since(*t) >= CONSOLE_SEND_FLOOR)
        })
        .map(|(id, norm)| (*id, *norm))
        .collect();
    for (id, norm) in due {
        rt.pending_console.remove(&id);
        if let Some(b) = config.bindings.iter().find(|b| b.id == id) {
            rt.last_console_send.insert(id, now);
            send_console_value(deps, rt, b, norm).await;
        }
    }
}

/// Diff console state onto the motors (generation-keyed, like
/// `monitor_engine::poll_and_push_state_changes`).
async fn motor_poll(deps: &SidecarDeps, rt: &mut Runtime) {
    let config = deps.config.read().await.clone();
    if !config.enabled {
        return;
    }
    {
        let state = deps.state.read().await;
        if state.generation() == rt.last_generation {
            return;
        }
        rt.last_generation = state.generation();
    }

    for b in &config.bindings {
        if !b.enabled || !b.wants_motor_feedback() {
            continue;
        }
        let BindingTarget::ConsoleParameter { address } = &b.target else {
            continue;
        };
        let Some(ParameterValue::Float(v)) = deps.state.read().await.get(address).cloned() else {
            continue;
        };
        // This fader's own send (or its echo): consume the suppression entry
        // instead of bouncing it back to the motor. Another fader on the same
        // parameter has to follow.
        if let Some((sent, at, from)) = rt.sent_to_console.get(address).copied() {
            if from == b.id
                && at.elapsed() <= SUPPRESSION_WINDOW
                && (v - sent).abs() <= FLOAT_TOLERANCE
            {
                rt.sent_to_console.remove(address);
                continue;
            }
            if at.elapsed() > SUPPRESSION_WINDOW {
                rt.sent_to_console.remove(address);
            }
        }
        // Never fight the operator's hand.
        if is_touched(rt, b) {
            continue;
        }
        let v14 = (taper_to_norm(&b.taper, v) * 16383.0).round() as u16;
        // Compared with where the fader is (or is ramping to), not with the
        // last value sent to it: a fader moved by hand on a board without
        // touch sensing used to stay where the hand left it (audit M19).
        let there = rt
            .ramps
            .get(&b.id)
            .map_or(rt.fader_pos.get(&b.id) == Some(&v14), |r| r.to == v14);
        if there {
            continue;
        }
        drive_motor(deps, rt, b, v14);
    }
}

/// An absolute control's position from a single hardware event, in 14-bit
/// units. A 14-bit CC pair needs its decoder, so it's handled after decoding.
fn absolute_v14(mode: &ControlMode, ev: &HwEvent) -> Option<u16> {
    match ev {
        HwEvent::PitchBend { value, .. } => Some(*value),
        HwEvent::Cc { value, .. } if matches!(mode, ControlMode::Absolute7) => {
            Some(u16::from(*value) << 7)
        }
        _ => None,
    }
}

/// Move a binding's motor to `v14`: in one command when it's close,
/// otherwise as a ramp the tick advances. An unknown position counts as
/// mid-travel ([`MOTOR_UNKNOWN_POS`]).
fn drive_motor(deps: &SidecarDeps, rt: &mut Runtime, b: &SidecarBinding, v14: u16) {
    let at = rt
        .fader_pos
        .get(&b.id)
        .copied()
        .unwrap_or(MOTOR_UNKNOWN_POS);
    if at.abs_diff(v14) > MOTOR_MAX_STEP {
        rt.ramps.insert(
            b.id,
            MotorRamp {
                port: b.port,
                control: b.control,
                mode: b.mode,
                touch: b.touch,
                at,
                to: v14,
            },
        );
        step_ramp(deps, rt, b.id);
    } else {
        rt.ramps.remove(&b.id);
        command_motor(deps, rt, b.id, b.port, b.control, b.mode, v14);
    }
}

/// Send one motor command, and note it for echo matching and dedup.
fn command_motor(
    deps: &SidecarDeps,
    rt: &mut Runtime,
    id: Uuid,
    port: u8,
    control: ControlSelector,
    mode: ControlMode,
    v14: u16,
) {
    let now = Instant::now();
    rt.fader_pos.insert(id, v14);
    let echo = rt.motor_echo.entry((port, control)).or_insert(MotorEcho {
        lo: v14,
        hi: v14,
        until: now,
    });
    if now > echo.until {
        echo.lo = v14;
        echo.hi = v14;
    }
    echo.lo = echo.lo.min(v14);
    echo.hi = echo.hi.max(v14);
    echo.until = now + SUPPRESSION_WINDOW;
    (deps.motor)(port, control, mode, v14);
}

/// One step of a ramp: at most [`MOTOR_MAX_STEP`] toward its target. A ramp
/// on a fader the operator is touching is dropped.
fn step_ramp(deps: &SidecarDeps, rt: &mut Runtime, id: Uuid) {
    let Some(r) = rt.ramps.get(&id).copied() else {
        return;
    };
    if r.touch.is_some_and(|t| rt.touched.contains(&(r.port, t))) {
        rt.ramps.remove(&id);
        return;
    }
    let next = if r.at < r.to {
        r.at.saturating_add(MOTOR_MAX_STEP).min(r.to)
    } else {
        r.at.saturating_sub(MOTOR_MAX_STEP).max(r.to)
    };
    command_motor(deps, rt, id, r.port, r.control, r.mode, next);
    if next == r.to {
        rt.ramps.remove(&id);
    } else if let Some(ramp) = rt.ramps.get_mut(&id) {
        ramp.at = next;
    }
}

/// Advance every running ramp by one step. A ramp only runs while its
/// binding still wants it: none while the sidecar is off, and none for a
/// binding deleted, disabled or re-pointed since. They used to run on
/// (audit M19).
async fn advance_ramps(deps: &SidecarDeps, rt: &mut Runtime) {
    if rt.ramps.is_empty() {
        return;
    }
    {
        let config = deps.config.read().await;
        rt.ramps.retain(|id, r| {
            config.enabled
                && config.bindings.iter().any(|b| {
                    b.id == *id
                        && b.enabled
                        && b.wants_motor_feedback()
                        && b.port == r.port
                        && b.control == r.control
                        && b.mode == r.mode
                })
        });
    }
    let ids: Vec<Uuid> = rt.ramps.keys().copied().collect();
    for id in ids {
        step_ramp(deps, rt, id);
    }
}

/// Push one binding's console value to its motor unconditionally
/// (touch release hand-off).
async fn push_binding_to_motor(deps: &SidecarDeps, rt: &mut Runtime, b: &SidecarBinding) {
    if !b.wants_motor_feedback() {
        return;
    }
    let BindingTarget::ConsoleParameter { address } = &b.target else {
        return;
    };
    let Some(ParameterValue::Float(v)) = deps.state.read().await.get(address).cloned() else {
        return;
    };
    let v14 = (taper_to_norm(&b.taper, v) * 16383.0).round() as u16;
    drive_motor(deps, rt, b, v14);
}

/// Console-wins sweep: push mirror values to every feedback-capable
/// motor, bypassing dedup, and reset decode state so edited bindings
/// restart clean. Parameters the mirror has never seen are skipped —
/// we don't guess — and so are faders under a hand, whose release pushes
/// the console's value.
async fn sync_surface(deps: &SidecarDeps, rt: &mut Runtime) {
    let config = deps.config.read().await.clone();
    rt.decode.clear();
    rt.pending_console.clear();
    // Repaint every display and colour on the next refresh.
    rt.display.forget_all();
    // Every motor is driven afresh below; a ramp from before may be for a
    // binding that has since changed.
    rt.ramps.clear();
    if !config.enabled {
        return;
    }
    let mut pushed = 0usize;
    for b in &config.bindings {
        if !b.enabled || !b.wants_motor_feedback() || is_touched(rt, b) {
            continue;
        }
        let BindingTarget::ConsoleParameter { address } = &b.target else {
            continue;
        };
        let Some(ParameterValue::Float(v)) = deps.state.read().await.get(address).cloned() else {
            continue;
        };
        let v14 = (taper_to_norm(&b.taper, v) * 16383.0).round() as u16;
        drive_motor(deps, rt, b, v14);
        pushed += 1;
    }
    // Track the generation we synced at so the next poll only diffs
    // newer changes.
    rt.last_generation = deps.state.read().await.generation();
    info!(pushed, "Sidecar surface synced from console state");
}

/// Bring the displays and colour LEDs in line with the bindings and the
/// console: write the rows that changed, and colour when it changed or is
/// due for re-assertion. Switching the protocol (or the sidecar) off blanks
/// what was written, in the protocol it was written in.
async fn refresh_display(deps: &SidecarDeps, rt: &mut Runtime, now: Instant) {
    let config = deps.config.read().await.clone();
    let mode = config.display;
    if rt.display.mode != mode {
        let old = rt.display.mode;
        if old != SurfaceDisplay::Off {
            write_display(deps, &mut rt.display, old, &HashMap::new(), now);
        }
        rt.display = DisplayCache {
            mode,
            ..DisplayCache::default()
        };
    }
    if mode == SurfaceDisplay::Off {
        return;
    }
    let contents = if config.enabled {
        sidecar_display::strip_contents(&config, &*deps.state.read().await)
    } else {
        HashMap::new()
    };
    write_display(deps, &mut rt.display, mode, &contents, now);
}

/// Send whatever differs between `contents` (absent strips are blank) and
/// what the cache says the surface shows.
fn write_display(
    deps: &SidecarDeps,
    cache: &mut DisplayCache,
    mode: SurfaceDisplay,
    contents: &HashMap<(u8, u8), StripContent>,
    now: Instant,
) {
    let blank = StripContent::default();
    for port in 0..SIDECAR_PORTS {
        let mut out = Vec::new();
        let mut colors = Vec::with_capacity(usize::from(STRIPS_PER_PORT));
        for strip in 0..STRIPS_PER_PORT {
            let content = contents.get(&(port, strip)).unwrap_or(&blank);
            for &(row, _) in sidecar_display::rows(mode) {
                let text = sidecar_display::row_text(content, row);
                if cache.text.get(&(port, strip, row)).map(String::as_str) != Some(text)
                    && let Some(msg) = sidecar_display::encode_text(mode, port, strip, row, text)
                {
                    out.push(msg);
                    cache.text.insert((port, strip, row), text.to_string());
                }
            }
            colors.push(content.color);
        }
        let lit = colors.iter().any(|c| *c != [0, 0, 0]);
        let changed = cache.colors.get(&port) != Some(&colors);
        let due = lit
            && cache
                .colors_at
                .get(&port)
                .is_none_or(|t| now.duration_since(*t) >= COLOR_REASSERT);
        if changed || due {
            out.extend(sidecar_display::encode_colors(mode, port, &colors));
            cache.colors.insert(port, colors);
            cache.colors_at.insert(port, now);
        }
        if !out.is_empty() {
            (deps.surface)(port, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::channel::ChannelId;
    use crate::model::parameter::{FADER_INF_DB, ParameterPath};
    use crate::model::sidecar::Taper;
    use crate::osc::client::OscClient;
    use std::net::SocketAddr;
    use std::sync::Mutex as StdMutex;
    use tokio::net::UdpSocket;

    fn fader_addr(n: u16) -> ParameterAddress {
        ParameterAddress {
            channel: ChannelId::Input(n),
            parameter: ParameterPath::Fader,
        }
    }

    fn pb_binding(midi_channel: u8, input: u16) -> SidecarBinding {
        SidecarBinding {
            id: Uuid::from_bytes([midi_channel; 16]),
            label: String::new(),
            control: ControlSelector::PitchBend {
                channel: midi_channel,
            },
            mode: ControlMode::PitchBend14,
            target: BindingTarget::ConsoleParameter {
                address: fader_addr(input),
            },
            taper: Taper::FaderDb { max_db: 10.0 },
            motor_feedback: true,
            touch: crate::model::sidecar::mcu_default_touch_note(midi_channel),
            relative_step: 1.0 / 300.0,
            enabled: true,
            port: 0,
            color: None,
        }
    }

    struct Harness {
        config: Arc<RwLock<SidecarConfig>>,
        hw_tx: HwTx,
        svc_tx: mpsc::UnboundedSender<SvcCmd>,
        senders_tx: watch::Sender<Option<SidecarLink>>,
        state: Arc<RwLock<ConsoleState>>,
        daemon: DaemonState,
        offline: Arc<AtomicBool>,
        motor_log: Arc<StdMutex<Vec<(ControlSelector, u16)>>>,
        /// Every motor command with its port.
        port_log: Arc<StdMutex<Vec<(u8, ControlSelector, u16)>>>,
        /// Every display / colour message with its port.
        surface_log: Arc<StdMutex<Vec<(u8, Vec<u8>)>>>,
        /// Socket standing in for the console.
        console_sock: UdpSocket,
        _task: tokio::task::JoinHandle<()>,
    }

    /// Sends hardware events into the service; `send` as port 1's.
    struct HwTx(mpsc::UnboundedSender<SurfaceEvent>);

    impl HwTx {
        fn send(&self, ev: HwEvent) -> Result<(), mpsc::error::SendError<SurfaceEvent>> {
            self.on(0, ev)
        }

        fn on(&self, port: u8, ev: HwEvent) -> Result<(), mpsc::error::SendError<SurfaceEvent>> {
            self.0.send(SurfaceEvent { port, ev })
        }
    }

    async fn harness(config: SidecarConfig) -> Harness {
        let console_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let console_addr = console_sock.local_addr().unwrap();

        let local: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let client = OscClient::new(local, console_addr, None).await.unwrap();
        let (sender, _rx) = client.into_parts();

        let (hw_tx, hw_rx) = mpsc::unbounded_channel();
        let (svc_tx, svc_rx) = mpsc::unbounded_channel();

        let config = Arc::new(RwLock::new(config));
        let state = Arc::new(RwLock::new(ConsoleState::new(
            crate::model::config::ConsoleConfig::default(),
        )));
        let daemon =
            crate::console::connection::test_support::daemon_with_state(state.clone()).await;
        let (senders_tx, senders_rx) = watch::channel(Some(SidecarLink {
            tx: ConsoleTx::new(sender),
            daemon: daemon.clone(),
        }));
        let motor_log: Arc<StdMutex<Vec<(ControlSelector, u16)>>> =
            Arc::new(StdMutex::new(Vec::new()));
        let motor_log_clone = motor_log.clone();
        let port_log: Arc<StdMutex<Vec<(u8, ControlSelector, u16)>>> =
            Arc::new(StdMutex::new(Vec::new()));
        let port_log_clone = port_log.clone();
        let surface_log: Arc<StdMutex<Vec<(u8, Vec<u8>)>>> = Arc::new(StdMutex::new(Vec::new()));
        let surface_log_clone = surface_log.clone();

        let offline = Arc::new(AtomicBool::new(false));
        let deps = SidecarDeps {
            config: config.clone(),
            state: state.clone(),
            hw_rx,
            svc_rx,
            senders: senders_rx,
            cue_manager: Arc::new(RwLock::new(CueManager::new(
                crate::model::snapshot::CueList::default(),
            ))),
            offline: offline.clone(),
            learn: Arc::new(StdMutex::new(LearnShared::default())),
            surface: Arc::new(move |p, msgs| {
                let mut log = surface_log_clone.lock().unwrap();
                log.extend(msgs.into_iter().map(|m| (p, m)));
            }),
            motor: Arc::new(move |p, c, _m, v| {
                motor_log_clone.lock().unwrap().push((c, v));
                port_log_clone.lock().unwrap().push((p, c, v));
            }),
        };
        let task = spawn(deps);
        Harness {
            config,
            hw_tx: HwTx(hw_tx),
            svc_tx,
            senders_tx,
            state,
            daemon,
            offline,
            motor_log,
            port_log,
            surface_log,
            console_sock,
            _task: task,
        }
    }

    async fn recv_osc(sock: &UdpSocket) -> Option<(String, Vec<rosc::OscType>)> {
        let mut buf = [0u8; 1024];
        let got = tokio::time::timeout(Duration::from_millis(500), sock.recv_from(&mut buf))
            .await
            .ok()?;
        let (n, _) = got.ok()?;
        let (_, packet) = rosc::decoder::decode_udp(&buf[..n]).ok()?;
        match packet {
            rosc::OscPacket::Message(m) => Some((m.addr, m.args)),
            _ => None,
        }
    }

    /// Audit H7. A sidecar move is an operator change: it propagates
    /// through gangs and marks the cell dirty, like a move on the desk. It
    /// used to update only the mirror.
    #[tokio::test]
    async fn fader_move_runs_the_operator_change_chain() {
        use crate::model::channel::ChannelId;
        use crate::model::gang::{GangGroup, GangMode};
        use crate::model::parameter::ParameterSection;

        let cfg = SidecarConfig {
            enabled: true,
            bindings: vec![pb_binding(1, 12)],
            ..Default::default()
        };
        let h = harness(cfg).await;
        let mut gang = GangGroup::new(
            "12+13".into(),
            vec![ChannelId::Input(12), ChannelId::Input(13)],
            HashSet::from([ParameterSection::FaderMutePan]),
        );
        gang.mode = GangMode::Relative;
        h.daemon.gang_manager.write().await.add_group(gang);
        {
            let mut s = h.state.write().await;
            s.update(fader_addr(12), ParameterValue::Float(-20.0));
            s.update(fader_addr(13), ParameterValue::Float(-20.0));
        }

        // 75% travel = unity: Input 12 goes up 20 dB.
        h.hw_tx
            .send(HwEvent::PitchBend {
                channel: 1,
                value: 12287,
            })
            .unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(ParameterValue::Float(v)) =
                    h.state.read().await.get(&fader_addr(13)).cloned()
                    && v.abs() < 0.1
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the gang sibling should follow the sidecar move");
        assert!(
            h.daemon.dirty_tracker.read().await.is_dirty(
                &ChannelId::Input(12),
                &crate::model::parameter::ParameterPath::Fader
            ),
            "the moved fader should be marked dirty"
        );
    }

    #[tokio::test]
    async fn fader_move_reaches_console_and_mirror() {
        let cfg = SidecarConfig {
            enabled: true,
            bindings: vec![pb_binding(1, 12)],
            ..Default::default()
        };
        let h = harness(cfg).await;

        // A deliberate fader move on PB channel 1 → console CH12 fader.
        h.hw_tx
            .send(HwEvent::PitchBend {
                channel: 1,
                value: 12287, // 75% travel = unity (0 dB)
            })
            .unwrap();

        let (path, args) = recv_osc(&h.console_sock).await.expect("console datagram");
        assert_eq!(path, "/channel/12/fader");
        let rosc::OscType::Float(db) = args[0] else {
            panic!("expected float arg");
        };
        assert!(db.abs() < 0.1, "75% travel should be ~unity, got {db}");

        // Optimistic mirror update landed.
        tokio::time::timeout(Duration::from_millis(500), async {
            loop {
                if let Some(ParameterValue::Float(v)) =
                    h.state.read().await.get(&fader_addr(12)).cloned()
                    && v.abs() < 0.1
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("mirror updated");
    }

    #[tokio::test]
    async fn disabled_sidecar_drops_hardware_moves() {
        let cfg = SidecarConfig {
            enabled: false,
            bindings: vec![pb_binding(1, 12)],
            ..Default::default()
        };
        let h = harness(cfg).await;
        h.hw_tx
            .send(HwEvent::PitchBend {
                channel: 1,
                value: 16383,
            })
            .unwrap();
        assert!(
            recv_osc(&h.console_sock).await.is_none(),
            "disabled sidecar must not reach the console"
        );
    }

    #[tokio::test]
    async fn console_change_pushes_motor_but_own_echo_does_not() {
        let cfg = SidecarConfig {
            enabled: true,
            bindings: vec![pb_binding(1, 12)],
            ..Default::default()
        };
        let h = harness(cfg).await;

        // External console change (operator on the desk): motor follows.
        h.state
            .write()
            .await
            .update(fader_addr(12), ParameterValue::Float(0.0));
        // Unity ≈ 75% travel.
        await_motor_at(&h, "the motor at unity", 0.75).await;
        let log = h.motor_log.lock().unwrap().clone();
        assert_eq!(log[0].0, ControlSelector::PitchBend { channel: 1 });
        // Audit M19: its position unknown, the fader is ramped there from
        // mid-travel; it used to get one full-travel command.
        assert_eq!(log[0].1, MOTOR_UNKNOWN_POS + MOTOR_MAX_STEP);
        assert!(log.len() > 1, "{log:?}");

        // Now a hardware move: its own optimistic mirror write must NOT
        // bounce back to the motor.
        h.motor_log.lock().unwrap().clear();
        h.hw_tx
            .send(HwEvent::PitchBend {
                channel: 1,
                value: 8000,
            })
            .unwrap();
        let _ = recv_osc(&h.console_sock).await; // console got the move
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(
            h.motor_log.lock().unwrap().is_empty(),
            "own echo must not move the motor"
        );
    }

    /// Audit R2: a 14-bit CC fader's report of our own motor move is
    /// dropped, as for pitch bend. It went to the console as a hand move.
    #[tokio::test]
    async fn a_14_bit_motor_echo_is_not_a_hand_move() {
        let mut b = pb_binding(1, 12);
        b.control = ControlSelector::Cc { channel: 1, cc: 7 };
        b.mode = ControlMode::Absolute14 { lsb_cc: 39 };
        b.touch = None;
        let h = harness(SidecarConfig {
            enabled: true,
            bindings: vec![b],
            ..Default::default()
        })
        .await;

        h.state
            .write()
            .await
            .update(fader_addr(12), ParameterValue::Float(0.0));
        let v14 = await_motor_at(&h, "the motor push", 0.75).await;

        // The fader reports where the motor put it: MSB, then LSB.
        let pair = |v14: u16| {
            [
                HwEvent::Cc {
                    channel: 1,
                    cc: 7,
                    value: (v14 >> 7) as u8,
                },
                HwEvent::Cc {
                    channel: 1,
                    cc: 39,
                    value: (v14 & 0x7f) as u8,
                },
            ]
        };
        for ev in pair(v14) {
            h.hw_tx.send(ev).unwrap();
        }
        assert!(
            recv_osc(&h.console_sock).await.is_none(),
            "the motor's echo must not reach the console"
        );

        // A real move, at once, still does.
        for ev in pair(v14 / 2) {
            h.hw_tx.send(ev).unwrap();
        }
        let (path, _) = recv_osc(&h.console_sock).await.expect("the hand move");
        assert_eq!(path, "/channel/12/fader");
    }

    /// Wait until the motor log holds a value satisfying `done`; returns the log.
    async fn await_motor(
        h: &Harness,
        what: &str,
        done: impl Fn(&[(ControlSelector, u16)]) -> bool,
    ) -> Vec<(ControlSelector, u16)> {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let log = h.motor_log.lock().unwrap().clone();
                if done(&log) {
                    return log;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
    }

    /// Wait until the motor has arrived at `norm` of its travel (a long move
    /// is ramped, so that's the log's last entry); returns that position.
    async fn await_motor_at(h: &Harness, what: &str, norm: f32) -> u16 {
        let log = await_motor(h, what, |log| {
            log.last()
                .is_some_and(|&(_, v)| (f32::from(v) / 16383.0 - norm).abs() < 0.01)
        })
        .await;
        log.last().unwrap().1
    }

    /// Motor commands logged over the next `ms` milliseconds.
    async fn motor_moves_within(h: &Harness, ms: u64) -> Vec<(ControlSelector, u16)> {
        h.motor_log.lock().unwrap().clear();
        tokio::time::sleep(Duration::from_millis(ms)).await;
        h.motor_log.lock().unwrap().clone()
    }

    /// Put the fader at the top, then start a long ramp down to −inf.
    async fn start_a_long_ramp(h: &Harness) {
        h.state
            .write()
            .await
            .update(fader_addr(12), ParameterValue::Float(10.0));
        await_motor_at(h, "the fader at the top", 1.0).await;
        h.motor_log.lock().unwrap().clear();
        h.state
            .write()
            .await
            .update(fader_addr(12), ParameterValue::Float(FADER_INF_DB));
        await_motor(h, "the ramp under way", |log| log.len() >= 2).await;
    }

    /// Audit M19: a ramp stops when the sidecar is switched off.
    #[tokio::test]
    async fn switching_off_stops_a_ramp() {
        let h = harness(SidecarConfig {
            enabled: true,
            bindings: vec![pb_binding(1, 12)],
            ..Default::default()
        })
        .await;
        start_a_long_ramp(&h).await;

        h.config.write().await.enabled = false;
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(motor_moves_within(&h, 200).await.is_empty());
    }

    /// Audit M19: a ramp stops when its binding goes.
    #[tokio::test]
    async fn deleting_the_binding_stops_its_ramp() {
        let h = harness(SidecarConfig {
            enabled: true,
            bindings: vec![pb_binding(1, 12)],
            ..Default::default()
        })
        .await;
        start_a_long_ramp(&h).await;

        h.config.write().await.bindings.clear();
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(motor_moves_within(&h, 200).await.is_empty());
    }

    /// Audit M19: a hand move outside the motor's path stops the ramp, which
    /// would otherwise fight the hand.
    #[tokio::test]
    async fn a_hand_move_stops_a_ramp() {
        let mut b = pb_binding(1, 12);
        b.touch = None; // a board without touch sensing
        let h = harness(SidecarConfig {
            enabled: true,
            bindings: vec![b],
            ..Default::default()
        })
        .await;
        start_a_long_ramp(&h).await;

        h.hw_tx
            .send(HwEvent::PitchBend {
                channel: 1,
                value: 0,
            })
            .unwrap();
        let _ = recv_osc(&h.console_sock).await; // the move reached the desk
        tokio::time::sleep(Duration::from_millis(60)).await;
        let moves = motor_moves_within(&h, 200).await;
        assert!(moves.is_empty(), "the ramp carried on: {moves:?}");
    }

    /// Audit M19: after a MIDI reconnect nothing is assumed about where the
    /// faders are, so the first move ramps from mid-travel again.
    #[tokio::test]
    async fn a_reconnect_forgets_fader_positions() {
        let h = harness(SidecarConfig {
            enabled: true,
            bindings: vec![pb_binding(1, 12)],
            ..Default::default()
        })
        .await;
        h.state
            .write()
            .await
            .update(fader_addr(12), ParameterValue::Float(FADER_INF_DB));
        await_motor_at(&h, "the fader at the bottom", 0.0).await;

        // Plain sync: the position is known and matches, no ramp.
        h.motor_log.lock().unwrap().clear();
        h.svc_tx.send(SvcCmd::SyncSurface).unwrap();
        let log = await_motor(&h, "the sync", |log| !log.is_empty()).await;
        assert_eq!(log[0].1, 0);

        h.motor_log.lock().unwrap().clear();
        h.svc_tx
            .send(SvcCmd::SurfaceReconnected { port: 0 })
            .unwrap();
        let log = await_motor(&h, "the reconnect sync", |log| !log.is_empty()).await;
        assert_eq!(log[0].1, MOTOR_UNKNOWN_POS - MOTOR_MAX_STEP);
    }

    /// A surface whose output opens late: a fader moved by hand is still where
    /// the hand left it, whatever was commanded into nowhere since.
    #[tokio::test]
    async fn a_late_output_starts_from_where_the_hand_left_the_fader() {
        let h = harness(SidecarConfig {
            enabled: true,
            bindings: vec![pb_binding(1, 12)],
            ..Default::default()
        })
        .await;
        let hand = 16383;
        h.hw_tx
            .send(HwEvent::PitchBend {
                channel: 1,
                value: hand,
            })
            .unwrap();
        let _ = recv_osc(&h.console_sock).await;
        // The console goes to the bottom, and so did the motor, had it been
        // reached.
        h.state
            .write()
            .await
            .update(fader_addr(12), ParameterValue::Float(FADER_INF_DB));
        await_motor_at(&h, "commanded to the bottom", 0.0).await;

        h.motor_log.lock().unwrap().clear();
        h.svc_tx.send(SvcCmd::OutputConnected { port: 0 }).unwrap();
        let log = await_motor(&h, "the sync", |log| !log.is_empty()).await;
        assert_eq!(log[0].1, hand - MOTOR_MAX_STEP);
    }

    /// A touch release that arrives while the sidecar is off still lets go;
    /// dropped, the motor never followed that fader again.
    #[tokio::test]
    async fn a_touch_release_while_off_is_not_lost() {
        let h = harness(SidecarConfig {
            enabled: true,
            bindings: vec![pb_binding(1, 12)],
            ..Default::default()
        })
        .await;
        let Some(ControlSelector::Note { channel, note }) =
            crate::model::sidecar::mcu_default_touch_note(1)
        else {
            panic!()
        };
        let touch = |on| HwEvent::Note { channel, note, on };

        h.hw_tx.send(touch(true)).unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        h.config.write().await.enabled = false;
        h.hw_tx.send(touch(false)).unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        h.config.write().await.enabled = true;

        h.state
            .write()
            .await
            .update(fader_addr(12), ParameterValue::Float(0.0));
        await_motor_at(&h, "the motor following the console", 0.75).await;
    }

    /// Audit M19: a fader moved by hand (no touch sensing) is brought back
    /// when a recall returns the console to where the motor last put it, and
    /// the long move back is ramped rather than one full-travel slam. The
    /// motor poll used to compare with the last value it sent, see no
    /// change, and leave the fader where the hand left it.
    #[tokio::test]
    async fn a_hand_moved_fader_follows_a_recall_back_in_steps() {
        let cfg = SidecarConfig {
            enabled: true,
            bindings: vec![pb_binding(1, 12)],
            ..Default::default()
        };
        let h = harness(cfg).await;
        h.state
            .write()
            .await
            .update(fader_addr(12), ParameterValue::Float(0.0));
        let unity = await_motor_at(&h, "the first push", 0.75).await;

        // The hand moves the fader down; the console follows.
        h.motor_log.lock().unwrap().clear();
        h.hw_tx
            .send(HwEvent::PitchBend {
                channel: 1,
                value: 2000,
            })
            .unwrap();
        let _ = recv_osc(&h.console_sock).await;
        tokio::time::sleep(Duration::from_millis(100)).await;

        // A recall puts the console back at unity.
        h.state
            .write()
            .await
            .update(fader_addr(12), ParameterValue::Float(0.0));
        let log = await_motor(&h, "the motor back at unity", |log| {
            log.last().is_some_and(|&(_, v)| v == unity)
        })
        .await;
        let mut at = 2000u16;
        for &(_, v) in &log {
            assert!(
                v.abs_diff(at) <= MOTOR_MAX_STEP,
                "a {} step from {at} to {v}: long moves must be ramped",
                v.abs_diff(at)
            );
            at = v;
        }
        assert!(log.len() > 5, "unity is ~10k steps from 2000: {log:?}");
    }

    /// Audit M19: after a recall, an encoder click nudges the recalled
    /// value. The accumulator was seeded once, so the click jumped the
    /// parameter back to where the encoder had left it.
    #[tokio::test]
    async fn an_encoder_click_after_a_recall_nudges_the_recalled_value() {
        let encoder = SidecarBinding {
            id: Uuid::from_bytes([0x10; 16]),
            label: String::new(),
            control: ControlSelector::Cc {
                channel: 1,
                cc: 0x10,
            },
            mode: ControlMode::Relative(crate::model::sidecar::RelativeMode::SignMagnitude),
            target: BindingTarget::ConsoleParameter {
                address: fader_addr(12),
            },
            taper: Taper::FaderDb { max_db: 10.0 },
            motor_feedback: false,
            touch: None,
            relative_step: 1.0 / 100.0,
            enabled: true,
            port: 0,
            color: None,
        };
        let h = harness(SidecarConfig {
            enabled: true,
            bindings: vec![encoder],
            ..Default::default()
        })
        .await;
        let fader = |h: &Harness| {
            let state = h.state.clone();
            async move {
                match state.read().await.get(&fader_addr(12)) {
                    Some(ParameterValue::Float(v)) => *v,
                    other => panic!("no fader value: {other:?}"),
                }
            }
        };
        let click = || HwEvent::Cc {
            channel: 1,
            cc: 0x10,
            value: 1,
        };

        h.state
            .write()
            .await
            .update(fader_addr(12), ParameterValue::Float(-40.0));
        h.hw_tx.send(click()).unwrap();
        let _ = recv_osc(&h.console_sock).await;
        assert!(fader(&h).await > -40.0 && fader(&h).await < -35.0);

        // A recall takes the fader to unity; one click up is just above it.
        tokio::time::sleep(Duration::from_millis(50)).await;
        h.state
            .write()
            .await
            .update(fader_addr(12), ParameterValue::Float(0.0));
        h.hw_tx.send(click()).unwrap();
        let _ = recv_osc(&h.console_sock).await;
        let after = fader(&h).await;
        assert!(
            after > 0.0 && after < 1.0,
            "one click above unity, not back near -40 dB: {after}"
        );
    }

    #[tokio::test]
    async fn touch_gate_holds_motor_and_release_snaps_to_truth() {
        let cfg = SidecarConfig {
            enabled: true,
            bindings: vec![pb_binding(1, 12)],
            ..Default::default()
        };
        let h = harness(cfg).await;
        let touch = crate::model::sidecar::mcu_default_touch_note(1).unwrap();
        let ControlSelector::Note { channel, note } = touch else {
            panic!()
        };

        // Touch down.
        h.hw_tx
            .send(HwEvent::Note {
                channel,
                note,
                on: true,
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;

        // Console change while touched: motor must NOT move.
        h.state
            .write()
            .await
            .update(fader_addr(12), ParameterValue::Float(-20.0));
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(
            h.motor_log.lock().unwrap().is_empty(),
            "motor must hold while touched"
        );

        // Release: motor snaps to console truth.
        h.hw_tx
            .send(HwEvent::Note {
                channel,
                note,
                on: false,
            })
            .unwrap();
        tokio::time::timeout(Duration::from_millis(500), async {
            loop {
                if !h.motor_log.lock().unwrap().is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("motor snapped on release");
    }

    /// Audit surfaces-sessions-8: a sync moved a touched fader when the way
    /// was short.
    #[tokio::test]
    async fn a_sync_leaves_a_touched_fader_alone() {
        let h = harness(SidecarConfig {
            enabled: true,
            bindings: vec![pb_binding(1, 12)],
            ..Default::default()
        })
        .await;
        let set = async |db| {
            h.state
                .write()
                .await
                .update(fader_addr(12), ParameterValue::Float(db));
        };
        set(0.0).await;
        await_motor_at(&h, "the motor at unity", 0.75).await;

        // Touched while the sidecar is off, and still held when it goes on.
        h.config.write().await.enabled = false;
        h.hw_tx.send(touch_1(true)).unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        h.motor_log.lock().unwrap().clear();
        set(-0.5).await;
        h.config.write().await.enabled = true;
        for cmd in [SvcCmd::SyncSurface, SvcCmd::OutputConnected { port: 0 }] {
            h.svc_tx.send(cmd).unwrap();
            let moves = motor_moves_within(&h, 100).await;
            assert!(moves.is_empty(), "{cmd:?} moved it: {moves:?}");
        }

        h.hw_tx.send(touch_1(false)).unwrap();
        await_motor(&h, "the release", |log| !log.is_empty()).await;
    }

    /// Audit surfaces-sessions-9: letting go right after a fast move sent the
    /// motor back to the value before the last.
    #[tokio::test]
    async fn a_release_right_after_a_fast_move_keeps_the_last_position() {
        let h = harness(SidecarConfig {
            enabled: true,
            bindings: vec![pb_binding(1, 12)],
            ..Default::default()
        })
        .await;
        h.hw_tx.send(touch_1(true)).unwrap();
        // The second one comes too soon after the first and has to wait.
        for value in [12000, 12600] {
            h.hw_tx
                .send(HwEvent::PitchBend { channel: 1, value })
                .unwrap();
        }
        h.hw_tx.send(touch_1(false)).unwrap();

        let moves = motor_moves_within(&h, 150).await;
        assert!(!moves.is_empty());
        assert!(
            moves.iter().all(|(_, v)| v.abs_diff(12600) < 20),
            "{moves:?}"
        );
        let _ = recv_osc(&h.console_sock).await.expect("the first value");
        let (_, args) = recv_osc(&h.console_sock).await.expect("the last value");
        let rosc::OscType::Float(db) = args[0] else {
            panic!("{args:?}")
        };
        let last = taper_to_value(&Taper::FaderDb { max_db: 10.0 }, 12600.0 / 16383.0);
        assert!((db - last).abs() < 0.1, "{db} is not {last}");
    }

    /// Audit surfaces-sessions-10: of two faders on one parameter, the one
    /// listed first stayed behind when the other was moved.
    #[tokio::test]
    async fn two_faders_on_one_parameter_follow_each_other() {
        for (moved, other) in [(1, 2), (2, 1)] {
            let h = harness(SidecarConfig {
                enabled: true,
                bindings: vec![pb_binding(1, 12), pb_binding(2, 12)],
                ..Default::default()
            })
            .await;
            h.hw_tx
                .send(HwEvent::PitchBend {
                    channel: moved,
                    value: 12287,
                })
                .unwrap();
            let moves = motor_moves_within(&h, 400).await;
            let of = |channel| {
                moves
                    .iter()
                    .filter(move |(c, _)| *c == ControlSelector::PitchBend { channel })
            };
            assert_eq!(of(moved).count(), 0, "the moved one: {moves:?}");
            let end = of(other).next_back().expect("the other one follows").1;
            assert!(end.abs_diff(12287) < 20, "{moves:?}");
        }
    }

    /// Touch or let go of the fader of `pb_binding(1, _)`.
    fn touch_1(on: bool) -> HwEvent {
        let Some(ControlSelector::Note { channel, note }) =
            crate::model::sidecar::mcu_default_touch_note(1)
        else {
            panic!()
        };
        HwEvent::Note { channel, note, on }
    }

    #[tokio::test]
    async fn sync_surface_pushes_all_feedback_motors() {
        let cfg = SidecarConfig {
            enabled: true,
            bindings: vec![pb_binding(1, 12), pb_binding(2, 13)],
            ..Default::default()
        };
        let h = harness(cfg).await;
        h.state
            .write()
            .await
            .update(fader_addr(12), ParameterValue::Float(0.0));
        h.state
            .write()
            .await
            .update(fader_addr(13), ParameterValue::Float(-60.0));

        h.svc_tx.send(SvcCmd::SyncSurface).unwrap();
        tokio::time::timeout(Duration::from_millis(500), async {
            loop {
                if h.motor_log.lock().unwrap().len() >= 2 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("both motors synced");
    }

    #[tokio::test]
    async fn console_reconnect_triggers_sync() {
        let cfg = SidecarConfig {
            enabled: true,
            bindings: vec![pb_binding(1, 12)],
            ..Default::default()
        };
        let h = harness(cfg).await;
        h.state
            .write()
            .await
            .update(fader_addr(12), ParameterValue::Float(-10.0));
        // Wait out the motor poll that follows the state change, then
        // clear — we only want the reconnect-driven sync.
        tokio::time::sleep(Duration::from_millis(80)).await;
        h.motor_log.lock().unwrap().clear();

        // Simulate a reconnect: senders drop to None, then back.
        h.senders_tx.send(None).unwrap();
        let console_addr = h.console_sock.local_addr().unwrap();
        let local: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let client = OscClient::new(local, console_addr, None).await.unwrap();
        let (sender, _rx) = client.into_parts();
        h.senders_tx
            .send(Some(SidecarLink {
                tx: ConsoleTx::new(sender),
                daemon: h.daemon.clone(),
            }))
            .unwrap();

        tokio::time::timeout(Duration::from_millis(500), async {
            loop {
                if !h.motor_log.lock().unwrap().is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("reconnect pushed console state to motors");
    }

    #[tokio::test]
    async fn learn_swallows_hardware_events() {
        let cfg = SidecarConfig {
            enabled: true,
            bindings: vec![pb_binding(1, 12)],
            ..Default::default()
        };
        let h = harness(cfg).await;
        // Arm learn via the shared slot — grab it from the harness by
        // rebuilding: instead, drive a fresh harness with learn armed.
        // (Simplest: send enough travel to also cross the learn bar.)
        // Here we reach through the service's shared learn handle.
        // Rebuild harness with an armed learn:
        drop(h);

        let console_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let console_addr = console_sock.local_addr().unwrap();
        let local: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let client = OscClient::new(local, console_addr, None).await.unwrap();
        let (sender, _rx) = client.into_parts();
        let (hw_tx, hw_rx) = mpsc::unbounded_channel();
        let (_svc_tx, svc_rx) = mpsc::unbounded_channel();
        let state = Arc::new(RwLock::new(ConsoleState::new(
            crate::model::config::ConsoleConfig::default(),
        )));
        let (_senders_tx, senders_rx) = watch::channel(Some(SidecarLink {
            tx: ConsoleTx::new(sender),
            daemon: crate::console::connection::test_support::daemon_with_state(state.clone())
                .await,
        }));
        let learn = Arc::new(StdMutex::new(LearnShared::default()));
        LearnShared::arm(&learn);
        let deps = SidecarDeps {
            config: Arc::new(RwLock::new(SidecarConfig {
                enabled: true,
                bindings: vec![pb_binding(1, 12)],
                ..Default::default()
            })),
            state,
            hw_rx,
            svc_rx,
            senders: senders_rx,
            cue_manager: Arc::new(RwLock::new(CueManager::new(
                crate::model::snapshot::CueList::default(),
            ))),
            offline: Arc::default(),
            learn: learn.clone(),
            motor: Arc::new(|_, _, _, _| {}),
            surface: Arc::new(|_, _| {}),
        };
        let _task = spawn(deps);

        for v in [2000u16, 5000, 9000] {
            hw_tx
                .send(SurfaceEvent {
                    port: 0,
                    ev: HwEvent::PitchBend {
                        channel: 1,
                        value: v,
                    },
                })
                .unwrap();
        }
        // The console must stay silent (learn diverted the events)…
        let mut buf = [0u8; 64];
        let got =
            tokio::time::timeout(Duration::from_millis(300), console_sock.recv_from(&mut buf))
                .await;
        assert!(
            got.is_err(),
            "learn must divert events away from the console"
        );
        // …and the capture landed.
        let result = LearnShared::take_result(&learn);
        assert_eq!(
            result,
            Some((
                0,
                ControlSelector::PitchBend { channel: 1 },
                ControlMode::PitchBend14
            ))
        );
    }

    /// A 7-bit CC on channel 1 bound to `/x/dim` at `host`:`port`.
    fn raw_osc_binding(cc: u8, host: &str, port: u16) -> SidecarBinding {
        SidecarBinding {
            id: Uuid::from_bytes([cc; 16]),
            label: "ext".into(),
            control: ControlSelector::Cc { channel: 1, cc },
            mode: ControlMode::Absolute7,
            target: BindingTarget::RawOsc {
                target_id: None,
                host: Some(host.into()),
                port: Some(port),
                path: "/x/dim".into(),
                args: vec![crate::model::cue_trigger::OscArg::Int(4)],
            },
            taper: Taper::Linear { min: 0.0, max: 1.0 },
            motor_feedback: false,
            touch: None,
            relative_step: 1.0 / 300.0,
            enabled: true,
            port: 0,
            color: None,
        }
    }

    fn cc(cc: u8, value: u8) -> HwEvent {
        HwEvent::Cc {
            channel: 1,
            cc,
            value,
        }
    }

    #[tokio::test]
    async fn raw_osc_binding_sends_scaled_float() {
        let listener = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let cfg = SidecarConfig {
            enabled: true,
            bindings: vec![raw_osc_binding(20, "127.0.0.1", port)],
            ..Default::default()
        };
        let h = harness(cfg).await;
        h.hw_tx.send(cc(20, 127)).unwrap();
        let (path, args) = recv_osc(&listener).await.expect("raw OSC datagram");
        assert_eq!(path, "/x/dim");
        assert_eq!(args[0], rosc::OscType::Int(4));
        assert_eq!(args[1], rosc::OscType::Float(1.0));

        // Offline mode sends nothing out.
        h.offline.store(true, Ordering::Relaxed);
        h.hw_tx.send(cc(20, 64)).unwrap();
        assert!(recv_osc(&listener).await.is_none());
    }

    /// While one destination's name is being looked up, the others and the
    /// service itself go on, and each destination's values stay in order.
    #[tokio::test]
    async fn a_slow_host_lookup_holds_up_no_other_binding() {
        let listener = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let h = harness(SidecarConfig {
            enabled: true,
            bindings: vec![
                raw_osc_binding(20, crate::osc::NO_ANSWER_HOST, 9000),
                raw_osc_binding(21, "localhost", port),
            ],
            ..Default::default()
        })
        .await;
        for value in [0, 127] {
            h.hw_tx.send(cc(20, value)).unwrap();
            h.hw_tx.send(cc(21, value)).unwrap();
        }
        // `recv_osc` waits half a second, the lookup takes one.
        for want in [0.0, 1.0] {
            let (_, args) = recv_osc(&listener)
                .await
                .expect("the other binding's value");
            assert_eq!(args[1], rosc::OscType::Float(want));
        }
    }

    /// Fader 1 on port 2 is not fader 1 on port 1: each port's binding
    /// answers its own port, and motor feedback goes out where it belongs.
    #[tokio::test]
    async fn ports_keep_their_controls_apart() {
        let mut second = pb_binding(1, 13);
        second.id = Uuid::from_bytes([42; 16]);
        second.port = 1;
        let h = harness(SidecarConfig {
            enabled: true,
            bindings: vec![pb_binding(1, 12), second],
            ..Default::default()
        })
        .await;

        h.hw_tx
            .on(
                1,
                HwEvent::PitchBend {
                    channel: 1,
                    value: 12287,
                },
            )
            .unwrap();
        let (path, _) = recv_osc(&h.console_sock).await.expect("console datagram");
        assert_eq!(path, "/channel/13/fader");

        // A move on the desk drives port 1's motor only.
        tokio::time::sleep(Duration::from_millis(60)).await;
        h.port_log.lock().unwrap().clear();
        h.state
            .write()
            .await
            .update(fader_addr(12), ParameterValue::Float(0.0));
        await_motor_at(&h, "port 1's motor", 0.75).await;
        let log = h.port_log.lock().unwrap().clone();
        assert!(!log.is_empty());
        assert!(log.iter().all(|(p, _, _)| *p == 0), "{log:?}");
    }

    /// Replugging port 2 forgets only port 2's faders: port 1's faders keep
    /// their known positions instead of ramping from mid-travel.
    #[tokio::test]
    async fn a_reconnect_on_one_port_keeps_the_other_ports_faders() {
        let mut second = pb_binding(2, 13);
        second.port = 1;
        let h = harness(SidecarConfig {
            enabled: true,
            bindings: vec![pb_binding(1, 12), second],
            ..Default::default()
        })
        .await;
        h.state
            .write()
            .await
            .update(fader_addr(12), ParameterValue::Float(FADER_INF_DB));
        await_motor_at(&h, "port 1's fader at the bottom", 0.0).await;

        h.port_log.lock().unwrap().clear();
        h.motor_log.lock().unwrap().clear();
        h.svc_tx
            .send(SvcCmd::SurfaceReconnected { port: 1 })
            .unwrap();
        await_motor(&h, "the reconnect sync", |log| !log.is_empty()).await;
        let first_on_port_1 = h
            .port_log
            .lock()
            .unwrap()
            .iter()
            .find(|(p, _, _)| *p == 0)
            .map(|(_, _, v)| *v);
        assert_eq!(first_on_port_1, Some(0), "port 1's fader was ramped");
    }

    /// Wait until the surface log satisfies `done`; returns the log.
    async fn await_surface(
        h: &Harness,
        what: &str,
        done: impl Fn(&[(u8, Vec<u8>)]) -> bool,
    ) -> Vec<(u8, Vec<u8>)> {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let log = h.surface_log.lock().unwrap().clone();
                if done(&log) {
                    return log;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
    }

    /// Each strip shows its channel's name and value and takes its colour;
    /// a value change rewrites only the value row; switching the displays
    /// off blanks them.
    #[tokio::test]
    async fn displays_show_name_value_and_colour() {
        let mut second = pb_binding(4, 13);
        second.port = 1;
        let h = harness(SidecarConfig {
            enabled: true,
            bindings: vec![pb_binding(1, 12), second],
            display: SurfaceDisplay::Mackie,
        })
        .await;
        {
            let mut st = h.state.write().await;
            st.update(
                ParameterAddress {
                    channel: ChannelId::Input(12),
                    parameter: ParameterPath::Name,
                },
                ParameterValue::String("Kick In".into()),
            );
            st.update(fader_addr(12), ParameterValue::Float(-6.2));
        }
        let text = |port, strip, row, t: &str| {
            sidecar_display::encode_text(SurfaceDisplay::Mackie, port, strip, row, t).unwrap()
        };
        let has = |log: &[(u8, Vec<u8>)], port: u8, msg: &[u8]| {
            log.iter().any(|(p, m)| *p == port && m == msg)
        };
        let name = text(0, 0, 0, "Kick In");
        let value = text(0, 0, 1, "-6.2 dB");
        let other = text(1, 3, 0, "In 13");
        let log = await_surface(&h, "the strips", |log| {
            has(log, 0, &name) && has(log, 0, &value) && has(log, 1, &other)
        })
        .await;
        // Port 1: strip 1 in the desk's input blue, the rest unlit.
        let colors = sidecar_display::encode_colors(
            SurfaceDisplay::Mackie,
            0,
            &[ChannelId::Input(12).led_color()],
        );
        assert!(has(&log, 0, &colors[0]), "{log:?}");

        h.surface_log.lock().unwrap().clear();
        h.state
            .write()
            .await
            .update(fader_addr(12), ParameterValue::Float(0.0));
        let unity = text(0, 0, 1, "0.0 dB");
        let log = await_surface(&h, "the new value", |log| has(log, 0, &unity)).await;
        assert!(!has(&log, 0, &name), "the name row was rewritten");

        h.config.write().await.display = SurfaceDisplay::Off;
        let blank = text(0, 0, 0, "");
        await_surface(&h, "the blanked strip", |log| has(log, 0, &blank)).await;
    }

    /// Audit ui-editors-3: the first encoder click on a freshly learned
    /// binding nudges the value; it doesn't throw it across its range.
    #[tokio::test]
    async fn first_click_after_learn_is_a_nudge() {
        use crate::model::sidecar::{RelativeMode, is_valid_console_target};
        use ParameterPath as P;
        // Parameter, desk value, and how far one click may move it.
        let cases = [
            (P::EqBandGain(1), -5.0_f32, 1.0_f32), // control
            (P::AnalogGain, 45.0, 3.0),
            (P::Trim, -10.0, 3.0),
            (P::HighpassFrequency, 200.0, 150.0),
            (P::Dyn1Threshold(1), -30.0, 3.0),
        ];
        let mut out = Vec::new();
        for (parameter, before, tolerance) in cases {
            let address = ParameterAddress {
                channel: ChannelId::Input(1),
                parameter,
            };
            assert!(is_valid_console_target(&address), "Learn accepts it");
            // What the Learn card's Confirm adds.
            let binding = crate::ui::sidecar_tab::build_binding(
                &BindingTarget::ConsoleParameter {
                    address: address.clone(),
                },
                0,
                ControlSelector::Cc { channel: 1, cc: 16 },
                ControlMode::Relative(RelativeMode::TwosComplement),
                None,
                &SidecarConfig::default(),
            );
            let taper = binding.taper;
            let h = harness(SidecarConfig {
                enabled: true,
                bindings: vec![binding],
                ..Default::default()
            })
            .await;
            // Analog gain only exists on the Pad link: add one, same desk.
            {
                let mut link = h.senders_tx.borrow().clone().unwrap();
                let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
                link.tx
                    .set_pad_sender(Some(crate::osc::ipad_client::IpadSender::from_socket(
                        sock,
                        h.console_sock.local_addr().unwrap(),
                    )));
                h.senders_tx.send(Some(link)).unwrap();
            }
            h.state
                .write()
                .await
                .update(address.clone(), ParameterValue::Float(before));
            tokio::time::sleep(Duration::from_millis(50)).await;
            // One click up.
            h.hw_tx
                .send(HwEvent::Cc {
                    channel: 1,
                    cc: 16,
                    value: 1,
                })
                .unwrap();
            // Nothing sent (a parked binding) would be fine too.
            let sent = recv_osc(&h.console_sock).await;
            let after = match &sent {
                Some((_, args)) => match args.last() {
                    Some(rosc::OscType::Float(v)) => *v,
                    other => panic!("{other:?}"),
                },
                None => before,
            };
            out.push((
                (after - before).abs() <= tolerance,
                format!(
                    "{:?} {before} -> {sent:?} with {taper:?}",
                    address.parameter
                ),
            ));
        }
        assert!(
            out[0].0 && !out[0].1.contains("None"),
            "control: {}",
            out[0].1
        );
        let jumps: Vec<_> = out.iter().filter(|o| !o.0).map(|o| &o.1).collect();
        assert!(jumps.is_empty(), "one click up jumped: {jumps:#?}");
    }
}
