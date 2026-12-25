use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;

use tokio::sync::RwLock;
use tokio::time;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use super::macro_manager::MacroManager;
use crate::console::console_tx::ConsoleTx;
use crate::model::dirty_tracker::DirtyTracker;
use crate::model::macro_def::{MacroDef, MacroStepKind, MacroStepMode};
use crate::model::parameter::{ParameterAddress, ParameterValue};
use crate::model::recall_progress::{RecallKind, RecallProgress};
use crate::model::state::ConsoleState;
use crate::osc::client::OscSender;
use crate::osc::ipad_client::IpadSender;
use crate::ui::UiEvent;

/// Maximum recursion depth for `FireMacro` steps. A macro that calls
/// itself (directly or transitively) is rejected once the chain hits
/// this many nested invocations. Plenty of headroom for legitimate
/// composition (a top-level cue macro firing two nested layers); a
/// hard stop against infinite loops.
const MAX_MACRO_DEPTH: u32 = 5;

/// Result of executing a macro.
#[derive(Debug, Clone)]
pub struct MacroExecutionResult {
    pub macro_name: String,
    pub steps_executed: usize,
    pub steps_skipped: usize,
}

/// Executes macros by resolving step modes against live state
/// and sending the resulting values to the console.
pub struct MacroEngine {
    state: Arc<RwLock<ConsoleState>>,
    /// Console write path: GP OSC with iPad fallback for parameters that
    /// have no GP OSC encoding (analog gain, phantom, GEQ bands, …), so
    /// recorded iPad-only steps actually play back. The iPad half is `None`
    /// until an iPad-protocol session (Mode 2/3) wires it in.
    tx: ConsoleTx,
    dirty_tracker: Option<Arc<RwLock<DirtyTracker>>>,
    /// Used to look up macros by ID for the `FireMacro` step kind.
    macro_manager: Arc<RwLock<MacroManager>>,
    /// Channel to the UI thread for app-internal step kinds (Go,
    /// Prev, Connect, Disconnect, RecallSnapshot, RecallPalette).
    /// The engine doesn't call into UI / cue / palette code directly;
    /// it just sends a `UiEvent` and lets `HiJackApp::drain_events`
    /// dispatch to the appropriate existing handler.
    ui_tx: mpsc::Sender<UiEvent>,
    /// Inter-message pacing (μs) shared with `SnapshotEngine` and the
    /// Advanced Settings UI via `HiJackApp::send_pace_us`. Applied
    /// after each successful Parameter send so a long-step macro
    /// doesn't flood the console any more than a snapshot recall does.
    /// 0 = no pacing.
    pace_us: Arc<AtomicU64>,
    /// See [`Self::set_automation_override`].
    automation: Option<crate::console::automation_registry::AutomationOverride>,
    /// Optional shared progress handle. When set, macro execution drives the
    /// thin progress line under the tab bar. `None` for engines built without
    /// a UI (tests, trigger dispatch).
    recall_progress: Option<Arc<RecallProgress>>,
    /// See [`SnapshotEngine::slots_taken`](crate::console::snapshot_engine::SnapshotEngine::slots_taken).
    slots_taken: Option<crate::console::snapshot_engine::SlotsTaken>,
    /// See [`Self::set_connection_token`].
    connection: CancellationToken,
    /// See [`Self::set_fixed_connection`].
    fixed_connection: bool,
}

/// What a macro and the macros it runs share while they run.
struct Run {
    /// Mark what is changed as modified.
    mark_dirty: bool,
    /// A Disconnect step has run. The connection may take a moment to go, but
    /// from here on only a Connect step is still carried out.
    disconnected: bool,
}

impl MacroEngine {
    pub fn new(
        state: Arc<RwLock<ConsoleState>>,
        sender: OscSender,
        macro_manager: Arc<RwLock<MacroManager>>,
        ui_tx: mpsc::Sender<UiEvent>,
        pace_us: Arc<AtomicU64>,
    ) -> Self {
        Self::from_tx(state, ConsoleTx::new(sender), macro_manager, ui_tx, pace_us)
    }

    /// Build on an existing console write path — see [`ConsoleTx::pad_only`].
    pub fn from_tx(
        state: Arc<RwLock<ConsoleState>>,
        tx: ConsoleTx,
        macro_manager: Arc<RwLock<MacroManager>>,
        ui_tx: mpsc::Sender<UiEvent>,
        pace_us: Arc<AtomicU64>,
    ) -> Self {
        Self {
            state,
            tx,
            dirty_tracker: None,
            macro_manager,
            ui_tx,
            pace_us,
            recall_progress: None,
            automation: None,
            slots_taken: None,
            connection: CancellationToken::new(),
            fixed_connection: false,
        }
    }

    /// Attach the running recall's registry, so that a macro step takes its
    /// control over from a fade instead of being overwritten by it.
    pub fn set_automation_override(
        &mut self,
        automation: crate::console::automation_registry::AutomationOverride,
    ) {
        self.automation = Some(automation);
    }

    /// Tell the snapshot engine which palette slots macros write to.
    pub fn set_slots_taken(&mut self, slots: crate::console::snapshot_engine::SlotsTaken) {
        self.slots_taken = Some(slots);
    }

    /// Tie macros to the connection, so that Disconnect ends a running one.
    pub fn set_connection_token(&mut self, token: CancellationToken) {
        self.connection = token;
    }

    /// Headless: the connection lasts as long as the program, so Connect and
    /// Disconnect steps are skipped.
    pub fn set_fixed_connection(&mut self) {
        self.fixed_connection = true;
    }

    /// Attach the dirty tracker, for the macros that mark what they change.
    pub fn set_dirty_tracker(&mut self, tracker: Arc<RwLock<DirtyTracker>>) {
        self.dirty_tracker = Some(tracker);
    }

    /// Attach the shared recall-progress handle so macro execution drives the
    /// UI's progress line.
    pub fn set_recall_progress(&mut self, progress: Arc<RecallProgress>) {
        self.recall_progress = Some(progress);
    }

    /// Wire in the iPad-protocol sender so macro steps for iPad-only
    /// parameters fall back to it instead of being skipped.
    pub fn set_ipad_sender(&mut self, sender: Option<IpadSender>) {
        self.tx.set_pad_sender(sender);
    }

    /// Attach the shared sent-value log (echo screening on the iPad link).
    pub fn set_sent_log(&mut self, log: crate::console::console_tx::SentLog) {
        self.tx.set_sent_log(log);
    }

    /// Point the write path at the connected console's profile (Pad wire quirks).
    pub fn set_profile(&mut self, profile: Arc<crate::model::family::ConsoleProfile>) {
        self.tx.set_profile(profile);
    }

    /// Send one resolved parameter to the console: GP OSC first, then the
    /// iPad protocol as a fallback for iPad-only parameters (mirrors
    /// `GangEngine::send_to_console`). Returns true on a successful send.
    /// A change is marked as modified if `mark_dirty` is set.
    async fn send_parameter(
        &self,
        addr: &ParameterAddress,
        value: &ParameterValue,
        mark_dirty: bool,
    ) -> bool {
        if let Some(automation) = &self.automation {
            automation.release(addr);
        }
        let sent = self.tx.send_parameter_logged("Macro", addr, value).await;
        // Optimistically reflect our own send into the mirror — the desk doesn't
        // echo OSC-set values back (mirrors the gang engine's mirror update).
        if sent {
            // Held while marking: whoever reads the state then knows whose the
            // value is.
            let mut state = self.state.write().await;
            let old = state.update(addr.clone(), value.clone());
            if old.as_ref() != Some(value) {
                if let Some(dirty) = &self.dirty_tracker {
                    let mut dirty = dirty.write().await;
                    if mark_dirty {
                        dirty.mark(addr);
                    } else if let Some(old) = old {
                        dirty.keep_value(addr, old);
                    }
                }
                if let (Some(slots), Some(kind)) =
                    (&self.slots_taken, addr.parameter.section().palette_kind())
                {
                    let mut slots = slots.lock().unwrap_or_else(|e| e.into_inner());
                    slots.insert((addr.channel.clone(), kind));
                }
            }
        }
        sent
    }

    /// Hand an app-internal step to the app, and count it: skipped if nothing
    /// there takes it.
    fn emit(&self, event: UiEvent, executed: &mut usize, skipped: &mut usize) {
        if self.ui_tx.send(event).is_ok() {
            *executed += 1;
        } else {
            warn!("Macro step skipped: nothing in the app carries it out");
            *skipped += 1;
        }
    }

    /// Execute all steps of a macro in sequence, respecting per-step delays.
    /// Disconnect ends it (see [`Self::set_connection_token`]).
    pub async fn execute(&self, macro_def: &MacroDef) -> MacroExecutionResult {
        // Drive the shared progress line for the top-level macro: one op over
        // its top-level steps. Nested FireMacro steps count as a single step of
        // the parent (they don't re-begin), so the bar tracks top-level progress.
        if let Some(p) = &self.recall_progress {
            p.begin(RecallKind::Recall, macro_def.steps.len());
        }
        let mut run = Run {
            mark_dirty: true,
            disconnected: false,
        };
        let result = self.execute_with_depth(macro_def, 0, &mut run).await;
        if let Some(p) = &self.recall_progress {
            p.finish();
        }
        result
    }

    /// Recursive executor — `depth` increments for nested `FireMacro`
    /// invocations, capped at `MAX_MACRO_DEPTH`. Async recursion needs
    /// `Box::pin` at the recursive call site.
    async fn execute_with_depth(
        &self,
        macro_def: &MacroDef,
        depth: u32,
        run: &mut Run,
    ) -> MacroExecutionResult {
        if depth >= MAX_MACRO_DEPTH {
            warn!(
                name = %macro_def.name,
                depth,
                "Macro recursion depth exceeded; aborting"
            );
            return MacroExecutionResult {
                macro_name: macro_def.name.clone(),
                steps_executed: 0,
                steps_skipped: macro_def.steps.len(),
            };
        }

        info!(
            name = %macro_def.name,
            id = %macro_def.id,
            steps = macro_def.steps.len(),
            mark_dirty = macro_def.mark_dirty,
            depth,
            "Executing macro"
        );

        let mut executed = 0usize;
        let mut skipped = 0usize;
        let mark_dirty = run.mark_dirty && macro_def.mark_dirty;

        for (i, step) in macro_def.steps.iter().enumerate() {
            // Wait for the step's delay
            if step.delay_ms > 0 {
                let delay = time::sleep(time::Duration::from_millis(step.delay_ms as u64));
                if run.disconnected {
                    delay.await;
                } else {
                    tokio::select! {
                        () = self.connection.cancelled() => {}
                        () = delay => {}
                    }
                }
            }

            if run.disconnected {
                if !matches!(
                    step.kind,
                    MacroStepKind::Connect | MacroStepKind::FireMacro { .. }
                ) {
                    debug!(step_index = i, "Macro step skipped: after a Disconnect");
                    skipped += 1;
                    continue;
                }
            } else if self.connection.is_cancelled() {
                info!(name = %macro_def.name, step_index = i, "Macro stopped: disconnected");
                skipped += macro_def.steps.len() - i;
                break;
            }

            match &step.kind {
                MacroStepKind::Parameter { address, mode } => {
                    let resolved = self.resolve_parameter_value(address, mode).await;
                    match resolved {
                        Some(value) => {
                            // GP OSC first, iPad fallback for iPad-only params.
                            if self.send_parameter(address, &value, mark_dirty).await {
                                debug!(
                                    step_index = i,
                                    addr = %address,
                                    value = %value,
                                    "Macro step sent"
                                );
                                executed += 1;
                                // Inter-message pacing: protects the
                                // console's ARM chip during a long-step
                                // macro the same way snapshot recall does.
                                // Independent of `delay_ms`, which is the
                                // user-controlled pre-step gap.
                                let pace = self.pace_us.load(Ordering::Relaxed);
                                if pace > 0 {
                                    time::sleep(time::Duration::from_micros(pace)).await;
                                }
                            } else {
                                skipped += 1;
                            }
                        }
                        None => {
                            warn!(
                                step_index = i,
                                addr = %address,
                                mode = %mode,
                                "Macro step skipped: could not resolve value"
                            );
                            skipped += 1;
                        }
                    }
                }
                MacroStepKind::GoNextCue => {
                    self.emit(UiEvent::MacroFireGo, &mut executed, &mut skipped);
                }
                MacroStepKind::GoPreviousCue => {
                    self.emit(UiEvent::MacroFirePrev, &mut executed, &mut skipped);
                }
                MacroStepKind::Connect | MacroStepKind::Disconnect if self.fixed_connection => {
                    warn!(
                        step_index = i,
                        "Macro step skipped: headless stays connected"
                    );
                    skipped += 1;
                }
                MacroStepKind::Connect => {
                    self.emit(UiEvent::MacroConnect, &mut executed, &mut skipped);
                }
                MacroStepKind::Disconnect => {
                    // Tears down the connection running this macro,
                    // so only a Connect step is carried out after it.
                    // This is documented in the model's
                    // `MacroStepKind::Disconnect` doc comment.
                    run.disconnected = true;
                    self.emit(UiEvent::MacroDisconnect, &mut executed, &mut skipped);
                }
                MacroStepKind::FireMacro { id } => {
                    let inner = self.macro_manager.read().await.get_macro(id).cloned();
                    match inner {
                        Some(inner_def) => {
                            let outer_mark = std::mem::replace(&mut run.mark_dirty, mark_dirty);
                            let result =
                                Box::pin(self.execute_with_depth(&inner_def, depth + 1, run)).await;
                            run.mark_dirty = outer_mark;
                            executed += result.steps_executed;
                            skipped += result.steps_skipped;
                        }
                        None => {
                            warn!(
                                step_index = i,
                                macro_id = %id,
                                "Macro step skipped: FireMacro target not found"
                            );
                            skipped += 1;
                        }
                    }
                }
                MacroStepKind::RecallSnapshot { id } => {
                    self.emit(
                        UiEvent::MacroRecallSnapshot { snapshot_id: *id },
                        &mut executed,
                        &mut skipped,
                    );
                }
                MacroStepKind::RecallPalette { id, channel } => {
                    self.emit(
                        UiEvent::MacroRecallPalette {
                            palette_id: *id,
                            channel: channel.clone(),
                        },
                        &mut executed,
                        &mut skipped,
                    );
                }
                MacroStepKind::QLabGo => {
                    self.emit(
                        UiEvent::MacroQLabSend {
                            addr: "/go".into(),
                            string_arg: None,
                            label: "QLab Go".into(),
                        },
                        &mut executed,
                        &mut skipped,
                    );
                }
                MacroStepKind::QLabGoCue { cue_number } => {
                    // Argument-form `/go {cue_number}` (per QLab 5 OSC
                    // dictionary) — safer than `/go/{cue_number}` when
                    // cue numbers contain characters that aren't valid
                    // in an OSC address (slashes, spaces, etc.).
                    self.emit(
                        UiEvent::MacroQLabSend {
                            addr: "/go".into(),
                            string_arg: Some(cue_number.clone()),
                            label: format!("QLab Go Cue #{cue_number}"),
                        },
                        &mut executed,
                        &mut skipped,
                    );
                }
                MacroStepKind::QLabPanic => {
                    self.emit(
                        UiEvent::MacroQLabSend {
                            addr: "/panic".into(),
                            string_arg: None,
                            label: "QLab Panic".into(),
                        },
                        &mut executed,
                        &mut skipped,
                    );
                }
                MacroStepKind::QLabStop => {
                    self.emit(
                        UiEvent::MacroQLabSend {
                            addr: "/stop".into(),
                            string_arg: None,
                            label: "QLab Stop".into(),
                        },
                        &mut executed,
                        &mut skipped,
                    );
                }
                MacroStepKind::QLabPause => {
                    self.emit(
                        UiEvent::MacroQLabSend {
                            addr: "/pause".into(),
                            string_arg: None,
                            label: "QLab Pause".into(),
                        },
                        &mut executed,
                        &mut skipped,
                    );
                }
                MacroStepKind::QLabResume => {
                    self.emit(
                        UiEvent::MacroQLabSend {
                            addr: "/resume".into(),
                            string_arg: None,
                            label: "QLab Resume".into(),
                        },
                        &mut executed,
                        &mut skipped,
                    );
                }
            }

            // Advance the progress bar once per top-level step (nested
            // FireMacro recursion runs at depth>0 and is already accounted for
            // by its parent step).
            if depth == 0
                && let Some(p) = &self.recall_progress
            {
                p.bump();
            }
        }

        info!(
            name = %macro_def.name,
            executed,
            skipped,
            depth,
            "Macro execution complete"
        );

        MacroExecutionResult {
            macro_name: macro_def.name.clone(),
            steps_executed: executed,
            steps_skipped: skipped,
        }
    }

    /// Resolve the concrete `ParameterValue` for a `Parameter`-kind
    /// step based on its mode.
    async fn resolve_parameter_value(
        &self,
        address: &crate::model::parameter::ParameterAddress,
        mode: &MacroStepMode,
    ) -> Option<ParameterValue> {
        match mode {
            MacroStepMode::Fixed(value) => {
                crate::model::value_text::coerce_kind(&address.parameter, value)
            }

            MacroStepMode::Toggle => {
                let state = self.state.read().await;
                let current = state.get(address)?;
                Some(toggle_value(current))
            }

            MacroStepMode::Relative(offset) => {
                let state = self.state.read().await;
                let current = state.get(address)?;
                apply_relative_offset(current, *offset)
                    .map(|v| clamp_relative(&address.parameter, v))
            }
        }
    }
}

/// Toggle a parameter value.
/// - Bool: negate
/// - Int: 0 becomes 1, anything else becomes 0
/// - Float: 0.0 becomes 1.0, anything else becomes 0.0
/// - String: returned unchanged (cannot toggle)
fn toggle_value(current: &ParameterValue) -> ParameterValue {
    match current {
        ParameterValue::Bool(b) => ParameterValue::Bool(!b),
        ParameterValue::Int(i) => ParameterValue::Int(if *i == 0 { 1 } else { 0 }),
        ParameterValue::Float(f) => ParameterValue::Float(if *f == 0.0 { 1.0 } else { 0.0 }),
        ParameterValue::String(_) => current.clone(),
    }
}

/// Keep a relative step's result within the parameter's range. Repeated steps
/// used to take pan past ±1, levels past the top of the fader, and EQ gain,
/// trim and the like past their ends, and send that to the desk (audit M18).
/// Pan-family limits come from `ParameterPath::clamp_value`; fader-driven
/// levels stay between off and +10 dB, the top of the fader; the rest use
/// `ParameterPath::documented_range`.
fn clamp_relative(
    path: &crate::model::parameter::ParameterPath,
    value: ParameterValue,
) -> ParameterValue {
    match path.clamp_value(value) {
        ParameterValue::Float(f) if path.is_fader_level() => {
            ParameterValue::Float(f.clamp(crate::model::parameter::FADER_INF_DB, 10.0))
        }
        ParameterValue::Float(f) => match path.documented_range() {
            Some((lo, hi)) => ParameterValue::Float(f.clamp(lo, hi)),
            None => ParameterValue::Float(f),
        },
        ParameterValue::Int(i) => match path.documented_range() {
            Some((lo, hi)) => ParameterValue::Int(i.clamp(lo as i32, hi as i32)),
            None => ParameterValue::Int(i),
        },
        v => v,
    }
}

/// Apply a relative offset to a numeric parameter value.
/// - Float: add offset directly
/// - Int: add offset rounded to nearest integer
/// - Bool/String: returns None (not applicable)
fn apply_relative_offset(current: &ParameterValue, offset: f32) -> Option<ParameterValue> {
    match current {
        ParameterValue::Float(f) => Some(ParameterValue::Float(f + offset)),
        // Saturating: a large offset used to overflow (audit M18).
        ParameterValue::Int(i) => {
            Some(ParameterValue::Int(i.saturating_add(offset.round() as i32)))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::channel::ChannelId;
    use crate::model::config::ConsoleConfig;
    use crate::model::macro_def::MacroStep;
    use crate::model::parameter::{ParameterAddress, ParameterPath};
    use crate::osc::client::OscClient;
    use std::net::SocketAddr;

    // ─── Pure function tests ───────────────────────────────────────

    #[test]
    fn toggle_bool_true() {
        assert_eq!(
            toggle_value(&ParameterValue::Bool(true)),
            ParameterValue::Bool(false)
        );
    }

    #[test]
    fn toggle_bool_false() {
        assert_eq!(
            toggle_value(&ParameterValue::Bool(false)),
            ParameterValue::Bool(true)
        );
    }

    #[test]
    fn toggle_int_zero() {
        assert_eq!(
            toggle_value(&ParameterValue::Int(0)),
            ParameterValue::Int(1)
        );
    }

    #[test]
    fn toggle_int_nonzero() {
        assert_eq!(
            toggle_value(&ParameterValue::Int(1)),
            ParameterValue::Int(0)
        );
        assert_eq!(
            toggle_value(&ParameterValue::Int(42)),
            ParameterValue::Int(0)
        );
    }

    #[test]
    fn toggle_float_zero() {
        assert_eq!(
            toggle_value(&ParameterValue::Float(0.0)),
            ParameterValue::Float(1.0)
        );
    }

    #[test]
    fn toggle_float_nonzero() {
        assert_eq!(
            toggle_value(&ParameterValue::Float(0.75)),
            ParameterValue::Float(0.0)
        );
    }

    #[test]
    fn toggle_string_unchanged() {
        let val = ParameterValue::String("Kick".into());
        assert_eq!(toggle_value(&val), val);
    }

    #[test]
    fn relative_float() {
        let result = apply_relative_offset(&ParameterValue::Float(0.5), 0.3);
        match result {
            Some(ParameterValue::Float(f)) => {
                assert!((f - 0.8).abs() < 0.001);
            }
            _ => panic!("Expected Some(Float)"),
        }
    }

    #[test]
    fn relative_float_negative() {
        let result = apply_relative_offset(&ParameterValue::Float(1.0), -0.4);
        match result {
            Some(ParameterValue::Float(f)) => {
                assert!((f - 0.6).abs() < 0.001);
            }
            _ => panic!("Expected Some(Float)"),
        }
    }

    #[test]
    fn relative_int() {
        assert_eq!(
            apply_relative_offset(&ParameterValue::Int(5), 2.7),
            Some(ParameterValue::Int(8)) // 5 + round(2.7) = 5 + 3
        );
    }

    #[test]
    fn relative_int_negative() {
        assert_eq!(
            apply_relative_offset(&ParameterValue::Int(10), -3.0),
            Some(ParameterValue::Int(7))
        );
    }

    /// Audit M18: relative steps stay within the parameter's range.
    #[test]
    fn relative_steps_are_clamped() {
        use crate::model::parameter::{FADER_INF_DB, ParameterPath};
        let step = |path: &ParameterPath, from: f32, by: f32| {
            clamp_relative(
                path,
                apply_relative_offset(&ParameterValue::Float(from), by).unwrap(),
            )
        };
        assert_eq!(
            step(&ParameterPath::Pan, 0.8, 0.5),
            ParameterValue::Float(1.0)
        );
        assert_eq!(
            step(&ParameterPath::SendPan(1), -0.8, -0.5),
            ParameterValue::Float(-1.0)
        );
        assert_eq!(
            step(&ParameterPath::Fader, 8.0, 6.0),
            ParameterValue::Float(10.0)
        );
        assert_eq!(
            step(&ParameterPath::SendLevel(2), -148.0, -6.0),
            ParameterValue::Float(FADER_INF_DB)
        );
        // Within range, or a parameter without a modelled range: unchanged.
        assert_eq!(
            step(&ParameterPath::Fader, -10.0, 3.0),
            ParameterValue::Float(-7.0)
        );
        assert_eq!(
            step(&ParameterPath::AnalogGain, 12.0, 10.0),
            ParameterValue::Float(22.0)
        );
    }

    /// Audit M18: EQ gain, trim and the like stop at their documented ends
    /// too, and an integer step can't overflow.
    #[test]
    fn relative_steps_stop_at_documented_ends() {
        let step = |path: ParameterPath, current: ParameterValue, offset: f32| {
            apply_relative_offset(&current, offset).map(|v| clamp_relative(&path, v))
        };
        assert_eq!(
            step(
                ParameterPath::EqBandGain(2),
                ParameterValue::Float(15.0),
                6.0
            ),
            Some(ParameterValue::Float(18.0))
        );
        assert_eq!(
            step(ParameterPath::Trim, ParameterValue::Float(-35.0), -10.0),
            Some(ParameterValue::Float(-40.0))
        );
        assert_eq!(
            step(
                ParameterPath::EqBandFrequency(1),
                ParameterValue::Float(19_000.0),
                5_000.0
            ),
            Some(ParameterValue::Float(20_000.0))
        );
        assert_eq!(
            step(ParameterPath::Polarity, ParameterValue::Int(3), 1.0),
            Some(ParameterValue::Int(3))
        );
        // Within range: untouched.
        assert_eq!(
            step(
                ParameterPath::EqBandGain(2),
                ParameterValue::Float(3.0),
                2.0
            ),
            Some(ParameterValue::Float(5.0))
        );
        // No documented range: saturates instead of overflowing.
        assert_eq!(
            apply_relative_offset(&ParameterValue::Int(i32::MAX - 1), 10.0),
            Some(ParameterValue::Int(i32::MAX))
        );
    }

    #[test]
    fn relative_bool_returns_none() {
        assert_eq!(
            apply_relative_offset(&ParameterValue::Bool(true), 1.0),
            None
        );
    }

    #[test]
    fn relative_string_returns_none() {
        assert_eq!(
            apply_relative_offset(&ParameterValue::String("x".into()), 1.0),
            None
        );
    }

    // ─── Integration test with real OscSender ──────────────────────

    async fn setup_test() -> (
        MacroEngine,
        Arc<RwLock<ConsoleState>>,
        Arc<RwLock<MacroManager>>,
        std::sync::mpsc::Receiver<UiEvent>,
    ) {
        let local: SocketAddr = "127.0.0.1:0".parse().unwrap();
        // Port 1 (any non-zero) — Linux's sendto rejects port 0 with
        // EINVAL while Windows accepts it.
        let remote: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let client = OscClient::new(local, remote, None).await.unwrap();
        let (sender, _rx) = client.into_parts();

        let state = Arc::new(RwLock::new(ConsoleState::new(ConsoleConfig::default())));
        let macro_manager = Arc::new(RwLock::new(MacroManager::new()));
        let (ui_tx, ui_rx) = std::sync::mpsc::channel();
        let pace = Arc::new(AtomicU64::new(0));
        let engine = MacroEngine::new(state.clone(), sender, macro_manager.clone(), ui_tx, pace);
        (engine, state, macro_manager, ui_rx)
    }

    #[tokio::test]
    async fn pacing_delays_consecutive_parameter_sends() {
        // Two Parameter steps with `delay_ms = 0` and pacing = 50 ms
        // should still take at least ~50 ms total — the pacing fires
        // *after* the first send, before the second. We measure
        // generously (>= 40 ms) to absorb scheduler jitter.
        let (engine, _state, _mgr, _rx) = setup_test().await;
        engine.pace_us.store(50_000, Ordering::Relaxed);

        let addr = ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::Fader,
        };
        let macro_def = MacroDef::new(
            "Two-step paced".into(),
            vec![
                MacroStep::parameter(
                    addr.clone(),
                    MacroStepMode::Fixed(ParameterValue::Float(-10.0)),
                    0,
                ),
                MacroStep::parameter(addr, MacroStepMode::Fixed(ParameterValue::Float(-12.0)), 0),
            ],
        );

        let start = std::time::Instant::now();
        let result = engine.execute(&macro_def).await;
        let elapsed = start.elapsed();
        assert_eq!(result.steps_executed, 2);
        assert!(
            elapsed >= std::time::Duration::from_millis(40),
            "expected pacing to delay second send by ~50 ms, got {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn execute_fixed_step() {
        let (engine, _state, _mgr, _rx) = setup_test().await;

        let macro_def = MacroDef::new(
            "Test Fixed".into(),
            vec![MacroStep::parameter(
                ParameterAddress {
                    channel: ChannelId::Input(1),
                    parameter: ParameterPath::Fader,
                },
                MacroStepMode::Fixed(ParameterValue::Float(-10.0)),
                0,
            )],
        );

        let result = engine.execute(&macro_def).await;
        assert_eq!(result.steps_executed, 1);
        assert_eq!(result.steps_skipped, 0);
    }

    #[tokio::test]
    async fn execute_toggle_with_live_state() {
        let (engine, state, _mgr, _rx) = setup_test().await;

        // Set up live state: mute is currently off
        let addr = ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::Mute,
        };
        state
            .write()
            .await
            .update(addr.clone(), ParameterValue::Bool(false));

        let macro_def = MacroDef::new(
            "Toggle Mute".into(),
            vec![MacroStep::parameter(addr, MacroStepMode::Toggle, 0)],
        );

        let result = engine.execute(&macro_def).await;
        assert_eq!(result.steps_executed, 1);
        assert_eq!(result.steps_skipped, 0);
    }

    #[tokio::test]
    async fn execute_toggle_without_live_state_skips() {
        let (engine, _state, _mgr, _rx) = setup_test().await;

        // No live state for this parameter — toggle cannot resolve
        let macro_def = MacroDef::new(
            "Toggle Unknown".into(),
            vec![MacroStep::parameter(
                ParameterAddress {
                    channel: ChannelId::Input(99),
                    parameter: ParameterPath::Mute,
                },
                MacroStepMode::Toggle,
                0,
            )],
        );

        let result = engine.execute(&macro_def).await;
        assert_eq!(result.steps_executed, 0);
        assert_eq!(result.steps_skipped, 1);
    }

    #[tokio::test]
    async fn execute_ipad_only_skips() {
        let (engine, _state, _mgr, _rx) = setup_test().await;

        let macro_def = MacroDef::new(
            "iPad Only".into(),
            vec![MacroStep::parameter(
                ParameterAddress {
                    channel: ChannelId::GraphicEq(1),
                    parameter: ParameterPath::GeqBandGain(1),
                },
                MacroStepMode::Fixed(ParameterValue::Float(3.0)),
                0,
            )],
        );

        let result = engine.execute(&macro_def).await;
        assert_eq!(result.steps_executed, 0);
        assert_eq!(result.steps_skipped, 1);
    }

    #[tokio::test]
    async fn execute_ipad_only_sends_when_ipad_sender_present() {
        // With an iPad sender wired in, an iPad-only parameter (no GP OSC
        // encoding) falls back to the iPad protocol and is executed, not
        // skipped. A UDP send to a dead local port still returns Ok, so the
        // step counts as sent.
        let (mut engine, _state, _mgr, _rx) = setup_test().await;

        let std_socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        std_socket.set_nonblocking(true).unwrap();
        let socket = std::sync::Arc::new(tokio::net::UdpSocket::from_std(std_socket).unwrap());
        let ipad = IpadSender::from_socket(socket, "127.0.0.1:1".parse().unwrap());
        engine.set_ipad_sender(Some(ipad));

        let macro_def = MacroDef::new(
            "iPad Only".into(),
            vec![MacroStep::parameter(
                ParameterAddress {
                    channel: ChannelId::GraphicEq(1),
                    parameter: ParameterPath::GeqBandGain(1),
                },
                MacroStepMode::Fixed(ParameterValue::Float(3.0)),
                0,
            )],
        );

        let result = engine.execute(&macro_def).await;
        assert_eq!(result.steps_executed, 1);
        assert_eq!(result.steps_skipped, 0);
    }

    #[tokio::test]
    async fn fire_macro_emits_inner_steps() {
        // A macro that calls another macro should run the inner
        // macro's steps inline. Verify by counting executed+skipped
        // — inner has 1 step, outer wraps it via FireMacro.
        let (engine, _state, mgr, _rx) = setup_test().await;
        let inner = MacroDef::new(
            "Inner".into(),
            vec![MacroStep::parameter(
                ParameterAddress {
                    channel: ChannelId::Input(1),
                    parameter: ParameterPath::Fader,
                },
                MacroStepMode::Fixed(ParameterValue::Float(0.0)),
                0,
            )],
        );
        let inner_id = inner.id;
        mgr.write().await.add_macro(inner);

        let outer = MacroDef::new(
            "Outer".into(),
            vec![MacroStep {
                kind: MacroStepKind::FireMacro { id: inner_id },
                delay_ms: 0,
            }],
        );

        let result = engine.execute(&outer).await;
        // Inner had 1 parameter step; total executed reflects it.
        assert_eq!(result.steps_executed, 1);
        assert_eq!(result.steps_skipped, 0);
    }

    #[tokio::test]
    async fn fire_macro_recursion_depth_guarded() {
        // A macro that calls itself should hit the depth limit and
        // bail out — no infinite recursion. The outer Fire step is
        // counted as "executed" each iteration (it dispatches), but
        // at MAX_MACRO_DEPTH the inner call returns all-skipped, so
        // the chain terminates cleanly.
        let (engine, _state, mgr, _rx) = setup_test().await;
        let id = uuid::Uuid::new_v4();
        let mut self_ref = MacroDef::new("Loop".into(), vec![]);
        self_ref.id = id;
        self_ref.steps.push(MacroStep {
            kind: MacroStepKind::FireMacro { id },
            delay_ms: 0,
        });
        mgr.write().await.add_macro(self_ref.clone());

        // Should return without panicking or hanging.
        let result = engine.execute(&self_ref).await;
        // Depth limit hits at MAX_MACRO_DEPTH=5; before then each
        // call counts its single step as executed (via inner). Each
        // depth's inner call adds 1. Final depth returns 1 skipped.
        assert!(
            result.steps_skipped >= 1,
            "depth-limit hit produced at least 1 skipped step"
        );
    }

    #[tokio::test]
    async fn fire_macro_unknown_id_is_skipped() {
        let (engine, _state, _mgr, _rx) = setup_test().await;
        let outer = MacroDef::new(
            "Bad Ref".into(),
            vec![MacroStep {
                kind: MacroStepKind::FireMacro {
                    id: uuid::Uuid::new_v4(),
                },
                delay_ms: 0,
            }],
        );
        let result = engine.execute(&outer).await;
        assert_eq!(result.steps_executed, 0);
        assert_eq!(result.steps_skipped, 1);
    }

    fn fader(n: u16) -> ParameterAddress {
        ParameterAddress {
            channel: ChannelId::Input(n),
            parameter: ParameterPath::Fader,
        }
    }

    fn set_fader(n: u16, delay_ms: u32) -> MacroStep {
        let mode = MacroStepMode::Fixed(ParameterValue::Float(-10.0));
        MacroStep::parameter(fader(n), mode, delay_ms)
    }

    fn app_step(kind: MacroStepKind) -> MacroStep {
        MacroStep { kind, delay_ms: 0 }
    }

    /// A tracked macro marks what it changes; an untracked one doesn't. Neither
    /// touches the operator's own marks, or holds back new ones while it runs.
    #[tokio::test]
    async fn only_a_tracked_macro_marks_its_changes() {
        for tracked in [true, false] {
            let (mut engine, state, mgr, rx) = setup_test().await;
            let dirty = Arc::new(RwLock::new(DirtyTracker::new()));
            engine.set_dirty_tracker(dirty.clone());
            // Input 2 is already where the macro puts it.
            state
                .write()
                .await
                .update(fader(2), ParameterValue::Float(-10.0));
            dirty.write().await.mark(&fader(9));

            // What a macro run by an untracked one changes isn't marked either.
            let inner = MacroDef::new("Inner".into(), vec![set_fader(3, 0)]);
            let run_inner = app_step(MacroStepKind::FireMacro { id: inner.id });
            mgr.write().await.add_macro(inner);
            let mut def = MacroDef::new(
                "M".into(),
                vec![
                    set_fader(1, 0),
                    set_fader(2, 0),
                    run_inner,
                    app_step(MacroStepKind::GoNextCue),
                    set_fader(4, 10_000),
                ],
            );
            def.mark_dirty = tracked;

            let running = tokio::spawn(async move { engine.execute(&def).await });
            while rx.try_recv().is_err() {
                time::sleep(time::Duration::from_millis(5)).await;
            }
            let mut dirty = dirty.write().await;
            for (n, marked) in [(1, tracked), (2, false), (3, tracked), (9, true)] {
                assert_eq!(
                    dirty.is_dirty(&ChannelId::Input(n), &ParameterPath::Fader),
                    marked,
                    "input {n}, tracked: {tracked}"
                );
            }
            dirty.mark(&fader(8));
            assert!(dirty.is_dirty(&ChannelId::Input(8), &ParameterPath::Fader));
            running.abort();
        }
    }

    /// An untracked macro writes to what the operator has changed: theirs is
    /// the value to save. A cue must send its palette again over the macro's.
    #[tokio::test]
    async fn an_untracked_macro_leaves_the_operators_value_to_save() {
        let (mut engine, state, _mgr, _rx) = setup_test().await;
        let dirty = Arc::new(RwLock::new(DirtyTracker::new()));
        engine.set_dirty_tracker(dirty.clone());
        let slots = crate::console::snapshot_engine::SlotsTaken::default();
        engine.set_slots_taken(slots.clone());
        let gain = ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::EqBandGain(1),
        };
        for (addr, value) in [(&fader(1), -5.0), (&gain, 3.0)] {
            let value = ParameterValue::Float(value);
            state.write().await.update(addr.clone(), value);
            dirty.write().await.mark(addr);
        }
        let flat = MacroStep {
            kind: MacroStepKind::Parameter {
                address: gain.clone(),
                mode: MacroStepMode::Fixed(ParameterValue::Float(0.0)),
            },
            delay_ms: 0,
        };
        let mut def = MacroDef::new("M".into(), vec![set_fader(1, 0), flat]);
        def.mark_dirty = false;
        engine.execute(&def).await;
        engine.execute(&def).await;
        let mut dirty = dirty.write().await;
        assert_eq!(
            dirty.kept_values().get(&fader(1)),
            Some(&ParameterValue::Float(-5.0))
        );
        assert_eq!(
            dirty.kept_values().get(&gain),
            Some(&ParameterValue::Float(3.0))
        );
        let slot = (
            ChannelId::Input(1),
            crate::model::parameter::PaletteKind::Eq,
        );
        assert!(slots.lock().unwrap().contains(&slot));

        // The operator moves it again: now the live value counts.
        dirty.mark(&fader(1));
        assert_eq!(dirty.kept_values().get(&fader(1)), None);
    }

    /// Disconnect ends a running macro, also in the middle of a delay and with
    /// a Connect step still to come.
    #[tokio::test]
    async fn disconnecting_stops_a_running_macro() {
        let (mut engine, state, mgr, rx) = setup_test().await;
        let connection = CancellationToken::new();
        engine.set_connection_token(connection.clone());
        let inner = MacroDef::new(
            "Inner".into(),
            vec![app_step(MacroStepKind::GoNextCue), set_fader(1, 60_000)],
        );
        let run_inner = app_step(MacroStepKind::FireMacro { id: inner.id });
        mgr.write().await.add_macro(inner);
        let def = MacroDef::new(
            "M".into(),
            vec![run_inner, set_fader(2, 0), app_step(MacroStepKind::Connect)],
        );

        let running = tokio::spawn(async move { engine.execute(&def).await });
        while rx.try_recv().is_err() {
            time::sleep(time::Duration::from_millis(5)).await;
        }
        connection.cancel();
        let result = time::timeout(time::Duration::from_secs(5), running)
            .await
            .expect("the macro is still waiting")
            .unwrap();
        assert_eq!((result.steps_executed, result.steps_skipped), (1, 3));
        assert!(rx.try_recv().is_err(), "it must not reconnect");
        assert_eq!(state.read().await.get(&fader(2)), None);
    }

    /// Nothing but a Connect is carried out after a Disconnect step, whether or
    /// not the app has got round to disconnecting.
    #[tokio::test]
    async fn after_a_disconnect_step_only_connect_runs() {
        let (mut engine, state, _mgr, rx) = setup_test().await;
        let connection = CancellationToken::new();
        engine.set_connection_token(connection.clone());
        let def = MacroDef::new(
            "Reconnect".into(),
            vec![
                app_step(MacroStepKind::Disconnect),
                set_fader(1, 0),
                app_step(MacroStepKind::GoNextCue),
                MacroStep {
                    kind: MacroStepKind::Connect,
                    delay_ms: 50,
                },
                set_fader(1, 0),
            ],
        );
        let run = async {
            let result = engine.execute(&def).await;
            (result.steps_executed, result.steps_skipped)
        };
        let disconnect = async {
            time::sleep(time::Duration::from_millis(10)).await;
            connection.cancel();
        };
        let (counts, ()) = tokio::join!(run, disconnect);
        assert_eq!(counts, (2, 3));
        assert!(matches!(rx.try_recv(), Ok(UiEvent::MacroDisconnect)));
        assert!(matches!(rx.try_recv(), Ok(UiEvent::MacroConnect)));
        assert!(rx.try_recv().is_err());
        assert_eq!(state.read().await.get(&fader(1)), None);
    }

    /// Headless can't connect or disconnect: those steps are skipped, and the
    /// rest of the macro runs.
    #[tokio::test]
    async fn a_fixed_connection_skips_connect_and_disconnect() {
        let (mut engine, state, _mgr, rx) = setup_test().await;
        engine.set_fixed_connection();
        let def = MacroDef::new(
            "M".into(),
            vec![
                app_step(MacroStepKind::Disconnect),
                app_step(MacroStepKind::Connect),
                set_fader(1, 0),
            ],
        );
        let result = engine.execute(&def).await;
        assert_eq!((result.steps_executed, result.steps_skipped), (1, 2));
        assert!(rx.try_recv().is_err());
        assert!(state.read().await.get(&fader(1)).is_some());
    }

    /// A step nothing can carry out isn't counted as executed.
    #[tokio::test]
    async fn an_app_step_nobody_takes_is_skipped() {
        let (engine, _state, _mgr, rx) = setup_test().await;
        drop(rx);
        let def = MacroDef::new("M".into(), vec![app_step(MacroStepKind::GoNextCue)]);
        let result = engine.execute(&def).await;
        assert_eq!((result.steps_executed, result.steps_skipped), (0, 1));
    }

    #[tokio::test]
    async fn app_action_steps_emit_ui_events() {
        let (engine, _state, _mgr, rx) = setup_test().await;
        let m = MacroDef::new(
            "Transport".into(),
            vec![
                MacroStep {
                    kind: MacroStepKind::GoNextCue,
                    delay_ms: 0,
                },
                MacroStep {
                    kind: MacroStepKind::GoPreviousCue,
                    delay_ms: 0,
                },
                MacroStep {
                    kind: MacroStepKind::Disconnect,
                    delay_ms: 0,
                },
            ],
        );
        let result = engine.execute(&m).await;
        assert_eq!(result.steps_executed, 3);
        // Drain the events: order matches steps.
        let mut events: Vec<&'static str> = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            match ev {
                UiEvent::MacroFireGo => events.push("Go"),
                UiEvent::MacroFirePrev => events.push("Prev"),
                UiEvent::MacroDisconnect => events.push("Disconnect"),
                _ => {}
            }
        }
        assert_eq!(events, vec!["Go", "Prev", "Disconnect"]);
    }
}
