//! Shared inbound parameter pipeline.
//!
//! Every path that receives a parameter value FROM the console — the GP OSC
//! state-mirror loop, the Mode 2 iPad mirror loop, and the Mode 3 proxy
//! capture loop — funnels through [`apply_inbound_parameter`], so the full
//! side-effect chain (mirror update, dirty screening, operator-override
//! detection, gang propagation, pan link, macro-learn capture) behaves
//! identically regardless of which dialect carried the message.
//!
//! Historically only the GP loop ran the full chain; the iPad loops updated
//! the mirror and dirty tracker and stopped there, so a desk move seen only
//! via the iPad protocol never gang-propagated. Consolidating here fixes
//! that — and is what lets a future Pad-only console family (SD/Quantum)
//! reuse the whole engine stack unchanged.

use tracing::debug;

use crate::console::automation_registry::Override;
use crate::console::connection::DaemonState;
use crate::console::mirror_sync::{Arrival, Held};
use crate::model::parameter::{ParameterAddress, ParameterPath, ParameterValue};

/// What the desk said last, for the tabs that follow it.
#[derive(Debug, Default)]
pub struct LastReceived {
    /// The last parameter received, whoever changed it.
    pub address: Option<ParameterAddress>,
    /// The last one the operator moved, and how many moves there have been.
    pub moved: Option<ParameterAddress>,
    pub moves: u64,
}

/// Which link produced an inbound parameter. Mostly informational (log
/// wording); only the console-load gate tells them apart, see
/// [`apply_operator_change`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InboundSource {
    /// The GP OSC connection.
    GpOsc,
    /// The iPad/Pad protocol — Mode 2 direct link or Mode 3 proxy capture.
    Pad,
    /// Hardware the daemon drives itself (the fader sidecar). See
    /// [`apply_operator_change`].
    Sidecar,
}

// Post-recall / layer-change fader reports jitter by a few tenths of a dB; the
// auto-preselect "dirty" screening ignores that mechanical jitter. Bands widen
// as the level drops — the physical track compresses a large dB range into a
// sliver down low, mirroring the `FADER_GANG_FLOOR_DB` reasoning in `parameter`.
const FADER_DEADBAND_HI_DB: f32 = 0.2; //  value >= -10 dB
const FADER_DEADBAND_MID_DB: f32 = 0.3; // -40 <= value < -10 dB
const FADER_DEADBAND_LO_DB: f32 = 0.4; //  value <  -40 dB

/// Whether an inbound change is a *meaningful* move away from the previous
/// value — i.e. it should mark the cell dirty for the self-actualising scope.
///
/// Fader-controllable level params (see [`ParameterPath::is_fader_level`]) get a
/// dB deadband, banded by the new (settled) value, so post-recall / layer-change
/// fader jitter doesn't auto-preselect. Every other parameter keeps exact
/// equality, matching the original `prev != value` behaviour.
///
/// Note: the comparison is against the immediately-preceding stored value
/// (`ConsoleState::update` overwrites on every message). A very slow continuous
/// fader ride in sub-deadband steps could therefore ride a long way without ever
/// marking dirty — accepted, because this screens recall/layer-change jitter,
/// not live rides (a real ride moves faster than the band per message). True
/// hysteresis would need a separate "last-marked value" map, not a change to the
/// live mirror.
pub(crate) fn is_meaningful_change(
    path: &ParameterPath,
    prev: &ParameterValue,
    new: &ParameterValue,
) -> bool {
    use ParameterValue::Float;
    if path.is_fader_level()
        && let (Float(a), Float(b)) = (prev, new)
    {
        let band = if *b >= -10.0 {
            FADER_DEADBAND_HI_DB
        } else if *b >= -40.0 {
            FADER_DEADBAND_MID_DB
        } else {
            FADER_DEADBAND_LO_DB
        };
        return (a - b).abs() > band;
    }
    prev != new
}

/// Apply one inbound parameter to the daemon: update the state mirror and run
/// the full post-update side-effect chain.
///
/// The chain, in order (matching the original GP `process_message` body):
/// 1. Drop console-derived read-only values (`TotalGain`).
/// 2. Update the `ConsoleState` mirror (capturing the previous value).
/// 3. Mirror the address for the Macros tab's "track latest OSC" affordance.
/// 4. Dirty-mark on a meaningful change — gated on the console-load window so
///    a memory-load flood can't pollute the dirty set ("palette bleed").
/// 5. Operator live-override: a hands-on move cancels a running timed recall
///    for exactly that parameter.
/// 6. Gang propagation, then pan-link propagation (gangs first so a
///    gang-driven pan change also pushes to linked aux sends). Both are
///    skipped during a console-load window (re-propagating the desk's own
///    coherent snapshot flood fights the desk and can stall outbound OSC),
///    and for a value that didn't change. A relative gang also needs to know
///    where the member and its sibling were (see `GangEngine`).
/// 7. Macro learn-mode capture.
///
/// A value the app asked the desk for (see
/// [`MirrorSync`](crate::console::mirror_sync::MirrorSync)) only reaches the
/// mirror: it says where the control is, not that the operator moved it.
///
/// Echo handling: the iPad/Pad link echoes our own engine writes back at us
/// (GP OSC does not). Steps 5 and 6 are skipped when the value matches the
/// shared [`SentLog`](crate::console::console_tx::SentLog) — otherwise a
/// snapshot recall touching one gang member would be mistaken for an operator
/// move and dragged across the whole gang.
pub async fn apply_inbound_parameter(
    daemon: &DaemonState,
    addr: &ParameterAddress,
    value: &ParameterValue,
    source: InboundSource,
) {
    // Echo of our own engine write? (iPad/Pad link only — GP doesn't echo.)
    // Such a value is the desk confirming OUR send, not an operator move, so
    // it must not cancel automation or propagate through gangs / pan link.
    let is_own_echo = source == InboundSource::Pad && daemon.sent_log.is_echo(addr, value);
    apply_parameter_change(daemon, addr, value, source, is_own_echo).await;
}

/// An operator move made on hardware the daemon drives itself (the fader
/// sidecar), already sent to the desk. Runs the same chain as a move on the
/// desk, so it cancels a running fade on that parameter, propagates through
/// gangs and pan link, marks the cell dirty and is recorded by macro learn.
///
/// Sidecar moves used to update only the mirror: GP OSC doesn't echo, and the
/// iPad link's echo is screened as our own write, so the chain never ran for
/// them (audit H7). The echo check is skipped here for the same reason: the
/// send has just put this value in the sent-value log. So is the console-load
/// gate: a desk memory load floods values from the desk, never from here.
pub async fn apply_operator_change(
    daemon: &DaemonState,
    addr: &ParameterAddress,
    value: &ParameterValue,
) {
    apply_parameter_change(daemon, addr, value, InboundSource::Sidecar, false).await;
}

/// Send one value the operator typed in the app (the scope editor's live
/// entry) to the desk, then run the chain a move on the desk runs: the mirror
/// follows, the cell is marked changed, a fade on that parameter stops, and
/// gangs and pan link propagate. The same two steps as a fader-sidecar move.
///
/// It does not go through the recall engine, so the show's safe, which holds
/// parameters back from recalls, does not apply: this is a deliberate change
/// of one value, not a recall. Returns how the send went; the chain runs
/// only if it was sent.
pub async fn send_operator_value(
    tx: &crate::console::console_tx::ConsoleTx,
    daemon: &DaemonState,
    addr: &ParameterAddress,
    value: ParameterValue,
) -> crate::console::console_tx::SendOutcome {
    let value = addr.parameter.clamp_value_with_profile(value, tx.profile());
    let outcome = tx.send_parameter(addr, &value).await;
    if outcome.is_sent() {
        apply_operator_change(daemon, addr, &value).await;
    }
    outcome
}

/// The chain behind [`apply_inbound_parameter`] and [`apply_operator_change`].
async fn apply_parameter_change(
    daemon: &DaemonState,
    addr: &ParameterAddress,
    value: &ParameterValue,
    source: InboundSource,
    is_own_echo: bool,
) {
    // TotalGain (GP OSC `total/gain`) is a console-derived, read-only
    // monitor value (post-fader + CG sum). It can't be written back or
    // meaningfully recalled, so drop it on receipt before it pollutes
    // the state mirror, dirty tracker, override registry, gangs,
    // pan-link, or macro recording. Mirrors macro_manager::record_change.
    if matches!(addr.parameter, ParameterPath::TotalGain) {
        return;
    }
    debug!(%addr, %value, ?source, "Parameter update");
    // An answer to the app's own request says where the control is. A sidecar
    // move is always the operator, whatever the desk is being asked for.
    let arrival = match source {
        InboundSource::Sidecar => Arrival::Move,
        _ => daemon.mirror_sync().arrived(addr),
    };
    let is_baseline = arrival == Arrival::Answer;
    let old_value = daemon
        .state
        .write()
        .await
        .update(addr.clone(), value.clone());

    // Mirror the most recent parameter address for the Macros
    // tab's "track latest OSC" affordance.
    daemon.last_received.write().await.address = Some(addr.clone());

    // While a console snapshot is loading, treat the desk's echo flood
    // as the desk applying a coherent snapshot — not operator input.
    // Computed BEFORE the dirty mark below so the flood can't pollute
    // the dirty set either. A sidecar move can't be part of that flood:
    // it is always the operator. Gated too, a grab on the D700 in the first
    // seconds of a recall didn't cancel the fade, reach gangs or get learned.
    let in_console_load = source != InboundSource::Sidecar
        && crate::console::snapshot_engine::console_load_active(&daemon.console_load_suppression);

    // Only a move stops a fade, gangs or pan-links: not an answer, and not the
    // same value reported again (Mode 2 hears each move on both links). A
    // sidecar sends only when a hand moves it.
    let moved =
        !is_baseline && (source == InboundSource::Sidecar || old_value.as_ref() != Some(value));

    // Operator live-override: if this inbound change is the operator
    // (hands on the desk) grabbing a parameter that a timed recall is
    // currently pre-waiting or fading, the registry drops that one so the
    // running fade/pre-wait stops sending it and the hands-on value wins.
    // Gated on `!in_console_load`: the desk's own snapshot-load flood
    // overlaps the first seconds of a memory-backed recall and would
    // otherwise look like a storm of operator moves, spuriously
    // cancelling the very recall it belongs to. Gated on `!is_own_echo`:
    // the desk echoing our own automation write back (iPad link) is not
    // the operator grabbing the fader.
    //
    // The registry also knows a fade's last steps, whose echo may lag behind
    // the newest one, so its verdict counts for everything below as well.
    let mut is_own_echo = is_own_echo;
    if !in_console_load
        && !is_own_echo
        && moved
        && let Some(reg) = &daemon.automation_override
    {
        if source == InboundSource::Sidecar {
            // Typed or moved on our own hardware: never an echo.
            reg.release(addr);
        }
        match reg.maybe_override(addr, value) {
            Override::Operator => {
                debug!(%addr, "Operator override — automation cancelled for this parameter");
            }
            Override::Echo => is_own_echo = true,
            Override::NotUnderAutomation => {}
        }
    }

    if moved && !in_console_load && !is_own_echo {
        let mut last = daemon.last_received.write().await;
        last.moved = Some(addr.clone());
        last.moves += 1;
    }

    // Mark this cell dirty IF the value actually changed. The dirty
    // tracker is suppression-aware, so echoes from snapshot recall
    // (which holds a suppression guard while sending) are ignored. The
    // first sample after a connection comes through old_value=None,
    // which we treat as "this is the baseline" — not a change.
    // Also gated on the console-load window: a memory load floods
    // genuinely-different values for up to CONSOLE_LOAD_SUPPRESSION_MS
    // — well past the recall's settle — and those are the DESK's
    // changes, not the operator's. Without this gate the flood tail
    // lands in the dirty set and the palette absorb loop folds it
    // into whichever palette is live (the "palette bleed").
    if !in_console_load
        && !is_baseline
        && !is_own_echo
        && let Some(prev) = &old_value
        && is_meaningful_change(&addr.parameter, prev, value)
    {
        daemon.dirty_tracker.write().await.mark(addr);
    }

    // Gang propagation — before macro recording so the engineer's
    // original change is what gets recorded, not ganged echoes. Works from a
    // copy of the relevant gangs, with the manager's lock already released:
    // holding it across the propagation's state locks and sends deadlocked
    // against autosave plus a queued gang edit (audit H4).
    let changed = std::sync::Mutex::new(Vec::new());
    let held = Held {
        changed: Some(&changed),
        sync: daemon.mirror_sync(),
        automation: daemon.automation_override.as_deref(),
    };
    if moved && !in_console_load && !is_own_echo {
        let gangs = daemon
            .gang_manager
            .read()
            .await
            .snapshot_for_channel(&addr.channel);
        if !gangs.groups.is_empty() {
            let from = old_value.as_ref().filter(|_| arrival == Arrival::Move);
            daemon
                .gang_engine
                .write()
                .await
                .process_gang_update_with(addr, value, from, &gangs, held)
                .await;
        }
    }

    // Pan link propagation — runs after gangs so a gang-driven
    // pan change on an input also pushes to its linked aux sends.
    if moved && !in_console_load && !is_own_echo {
        let engine = daemon.pan_link_engine.read().await;
        engine.process_pan_update(addr, value, held).await;
    }

    let changed = std::mem::take(&mut *changed.lock().unwrap());
    if !changed.is_empty() {
        let mut dirty = daemon.dirty_tracker.write().await;
        for followed in &changed {
            dirty.mark(followed);
        }
    }

    // Feed into macro learn mode if recording. Checked under a read lock so
    // the common case doesn't queue a write on every inbound message. Not the
    // desk echoing our own writes, nor its snapshot-load flood: neither is
    // the operator, and both used to be recorded (audit M18).
    if !in_console_load
        && !is_own_echo
        && !is_baseline
        && daemon.macro_manager.read().await.is_recording()
    {
        let mut mgr = daemon.macro_manager.write().await;
        if mgr.is_recording() {
            mgr.record_change(addr.clone(), value.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(v: f32) -> ParameterValue {
        ParameterValue::Float(v)
    }

    #[test]
    fn fader_hi_band_ignores_small_jitter_marks_real_change() {
        // value >= -10 dB → 0.2 dB deadband.
        assert!(!is_meaningful_change(
            &ParameterPath::Fader,
            &f(-5.0),
            &f(-4.85)
        )); // 0.15 ≤ 0.2
        assert!(is_meaningful_change(
            &ParameterPath::Fader,
            &f(-5.0),
            &f(-4.75)
        )); // 0.25 > 0.2
    }

    #[test]
    fn fader_mid_band() {
        // -40 <= value < -10 dB → 0.3 dB deadband.
        assert!(!is_meaningful_change(
            &ParameterPath::Fader,
            &f(-25.0),
            &f(-25.25)
        )); // 0.25 ≤ 0.3
        assert!(is_meaningful_change(
            &ParameterPath::Fader,
            &f(-25.0),
            &f(-25.35)
        )); // 0.35 > 0.3
    }

    #[test]
    fn fader_lo_band() {
        // value < -40 dB → 0.4 dB deadband.
        assert!(!is_meaningful_change(
            &ParameterPath::Fader,
            &f(-60.0),
            &f(-60.35)
        )); // 0.35 ≤ 0.4
        assert!(is_meaningful_change(
            &ParameterPath::Fader,
            &f(-60.0),
            &f(-60.45)
        )); // 0.45 > 0.4
    }

    #[test]
    fn band_boundaries_use_new_value() {
        // Exactly -10.0 → HI band (>= -10). 0.25 dB is a change at HI(0.2)…
        assert!(is_meaningful_change(
            &ParameterPath::Fader,
            &f(-10.25),
            &f(-10.0)
        ));
        // …but the same 0.25 dB landing at -40.0 → MID band (>= -40) is ignored.
        assert!(!is_meaningful_change(
            &ParameterPath::Fader,
            &f(-40.25),
            &f(-40.0)
        ));
    }

    #[test]
    fn send_levels_share_the_fader_deadband() {
        assert!(!is_meaningful_change(
            &ParameterPath::SendLevel(3),
            &f(-5.0),
            &f(-4.85)
        ));
        assert!(is_meaningful_change(
            &ParameterPath::SendLevel(3),
            &f(-5.0),
            &f(-4.5)
        ));
        assert!(!is_meaningful_change(
            &ParameterPath::CgLevel,
            &f(-5.0),
            &f(-4.85)
        ));
        assert!(!is_meaningful_change(
            &ParameterPath::MatrixSendLevel(1),
            &f(-5.0),
            &f(-4.85)
        ));
    }

    #[test]
    fn encoder_params_keep_exact_equality() {
        // A 0.5 dB EQ-gain move is a real change — no deadband for encoder params.
        assert!(is_meaningful_change(
            &ParameterPath::EqBandGain(1),
            &f(0.0),
            &f(0.5)
        ));
        assert!(is_meaningful_change(
            &ParameterPath::TotalGain,
            &f(0.0),
            &f(0.1)
        ));
        // Identical values are never a change, for any param.
        assert!(!is_meaningful_change(
            &ParameterPath::EqBandGain(1),
            &f(0.0),
            &f(0.0)
        ));
        assert!(!is_meaningful_change(
            &ParameterPath::Fader,
            &f(-5.0),
            &f(-5.0)
        ));
    }

    #[test]
    fn non_float_params_use_exact_equality() {
        assert!(is_meaningful_change(
            &ParameterPath::Mute,
            &ParameterValue::Bool(true),
            &ParameterValue::Bool(false),
        ));
        assert!(!is_meaningful_change(
            &ParameterPath::Mute,
            &ParameterValue::Bool(true),
            &ParameterValue::Bool(true),
        ));
    }

    #[test]
    fn is_fader_level_classification() {
        assert!(ParameterPath::Fader.is_fader_level());
        assert!(ParameterPath::SendLevel(0).is_fader_level());
        assert!(ParameterPath::MatrixSendLevel(0).is_fader_level());
        assert!(ParameterPath::CgLevel.is_fader_level());
        assert!(!ParameterPath::EqBandGain(1).is_fader_level());
        assert!(!ParameterPath::TotalGain.is_fader_level());
        assert!(!ParameterPath::Pan.is_fader_level());
    }

    // ── Echo screening through the full chain ────────────────────────────

    use std::collections::HashSet;
    use std::sync::Arc;
    use tokio::sync::RwLock;

    use crate::console::console_tx::SentLog;
    use crate::console::gang_engine::GangEngine;
    use crate::console::gang_manager::GangManager;
    use crate::console::macro_manager::MacroManager;
    use crate::console::pan_link_engine::PanLinkEngine;
    use crate::model::channel::ChannelId;
    use crate::model::config::ConsoleConfig;
    use crate::model::dirty_tracker::DirtyTracker;
    use crate::model::gang::GangGroup;
    use crate::model::parameter::ParameterSection;
    use crate::model::state::ConsoleState;

    /// Daemon with a two-member absolute-copy gang over Fader/Mute/Pan:
    /// Input 1 + Input 2. The OSC sender points at a loopback port nobody
    /// listens on — UDP sends still "succeed", which is all dispatch needs.
    async fn gang_test_daemon() -> (DaemonState, SentLog) {
        let state = Arc::new(RwLock::new(ConsoleState::new(ConsoleConfig::default())));
        let client = crate::osc::client::OscClient::new(
            "127.0.0.1:0".parse().unwrap(),
            "127.0.0.1:1".parse().unwrap(),
            None,
        )
        .await
        .unwrap();
        let (sender, _rx) = client.into_parts();

        let sent_log = SentLog::new();
        let mut gang_engine = GangEngine::new(state.clone(), sender.clone());
        gang_engine.set_sent_log(sent_log.clone());
        let gang_engine = Arc::new(RwLock::new(gang_engine));

        let mut manager = GangManager::new();
        let mut sections = HashSet::new();
        sections.insert(ParameterSection::FaderMutePan);
        let gang = GangGroup::new(
            "test".into(),
            vec![ChannelId::Input(1), ChannelId::Input(2)],
            sections,
        );
        manager.add_group(gang);
        let gang_manager = Arc::new(RwLock::new(manager));

        let dirty_tracker = Arc::new(RwLock::new(DirtyTracker::new()));
        let pan_link_engine = Arc::new(RwLock::new(PanLinkEngine::new(
            state.clone(),
            sender,
            Arc::new(RwLock::new(
                crate::model::pan_link::PanLinkBindings::default(),
            )),
            dirty_tracker.clone(),
            gang_manager.clone(),
        )));

        let daemon = DaemonState {
            state,
            macro_manager: Arc::new(RwLock::new(MacroManager::new())),
            gang_engine,
            gang_manager,
            pan_link_engine,
            dirty_tracker,
            offline_mode: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            recall_progress: Arc::new(crate::model::recall_progress::RecallProgress::new()),
            last_received: Default::default(),
            console_snapshot_tx: None,
            console_load_suppression: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            automation_override: None,
            sent_log: sent_log.clone(),
        };
        (daemon, sent_log)
    }

    /// Audit M18: macro learn records the operator, not the desk echoing
    /// our own writes or flooding a snapshot load.
    #[tokio::test]
    async fn learn_ignores_our_echoes_and_the_console_load_flood() {
        let (daemon, sent_log) = gang_test_daemon().await;
        daemon.macro_manager.write().await.start_recording();
        let steps = || async { daemon.macro_manager.read().await.recording_step_count() };

        // The desk echoing a value we just wrote.
        sent_log.note_sent(&mute(5), &ParameterValue::Bool(true));
        apply_inbound_parameter(
            &daemon,
            &mute(5),
            &ParameterValue::Bool(true),
            InboundSource::Pad,
        )
        .await;
        assert_eq!(steps().await, 0);

        // The desk loading a snapshot.
        crate::console::snapshot_engine::arm_console_load(&daemon.console_load_suppression);
        apply_inbound_parameter(
            &daemon,
            &mute(6),
            &ParameterValue::Bool(true),
            InboundSource::GpOsc,
        )
        .await;
        assert_eq!(steps().await, 0);
        daemon
            .console_load_suppression
            .store(0, std::sync::atomic::Ordering::Relaxed);

        // The operator.
        apply_inbound_parameter(
            &daemon,
            &mute(7),
            &ParameterValue::Bool(true),
            InboundSource::GpOsc,
        )
        .await;
        assert_eq!(steps().await, 1);
    }

    /// Audit follow-up to H7: a sidecar move during a desk memory load is
    /// still the operator. It was screened out with the desk's own flood.
    #[tokio::test]
    async fn a_sidecar_move_during_a_console_load_is_the_operator() {
        let (daemon, _sent_log) = gang_test_daemon().await;
        daemon.macro_manager.write().await.start_recording();
        daemon
            .state
            .write()
            .await
            .update(mute(1), ParameterValue::Bool(false));
        crate::console::snapshot_engine::arm_console_load(&daemon.console_load_suppression);

        apply_operator_change(&daemon, &mute(1), &ParameterValue::Bool(true)).await;

        assert_eq!(daemon.macro_manager.read().await.recording_step_count(), 1);
        assert!(
            daemon
                .dirty_tracker
                .read()
                .await
                .is_dirty(&ChannelId::Input(1), &ParameterPath::Mute)
        );
        assert_eq!(
            daemon.state.read().await.get(&mute(2)),
            Some(&ParameterValue::Bool(true)),
            "the gang follows"
        );
    }

    fn mute(n: u16) -> ParameterAddress {
        ParameterAddress {
            channel: ChannelId::Input(n),
            parameter: ParameterPath::Mute,
        }
    }

    #[tokio::test]
    async fn operator_move_gang_propagates_to_siblings() {
        let (daemon, _sent_log) = gang_test_daemon().await;
        // A desk/iPad-originated mute on gang member 1…
        apply_inbound_parameter(
            &daemon,
            &mute(1),
            &ParameterValue::Bool(true),
            InboundSource::Pad,
        )
        .await;
        // …is copied to member 2 (dispatch updates the mirror on success).
        let state = daemon.state.read().await;
        assert_eq!(state.get(&mute(2)), Some(&ParameterValue::Bool(true)));
    }

    /// The same value reported again is no move, nor is an answer.
    #[tokio::test]
    async fn an_answer_or_a_repeated_value_does_not_gang_propagate() {
        let (daemon, _sent_log) = gang_test_daemon().await;
        daemon.mirror_sync().await_values([mute(1)]);
        for _ in 0..2 {
            apply_inbound_parameter(
                &daemon,
                &mute(1),
                &ParameterValue::Bool(true),
                InboundSource::GpOsc,
            )
            .await;
        }
        assert_eq!(daemon.state.read().await.get(&mute(2)), None);
    }

    /// A relative move can't be applied to a sibling whose level is not known
    /// for sure. A switch can: it is copied.
    #[tokio::test]
    async fn a_relative_gang_waits_for_a_sibling_the_desk_is_being_asked_for() {
        let fader = |n| ParameterAddress {
            channel: ChannelId::Input(n),
            parameter: ParameterPath::Fader,
        };
        let (daemon, _sent_log) = gang_test_daemon().await;
        for n in [1, 2] {
            daemon.state.write().await.update(fader(n), f(-20.0));
        }
        daemon.mirror_sync().await_values([fader(2), mute(2)]);
        let level = async |n| daemon.state.read().await.get(&fader(n)).cloned();

        apply_inbound_parameter(&daemon, &fader(1), &f(-15.0), InboundSource::Pad).await;
        assert_eq!(level(2).await, Some(f(-20.0)), "held");
        apply_operator_change(&daemon, &fader(1), &f(-14.0)).await;
        assert_eq!(level(2).await, Some(f(-20.0)), "held for a sidecar too");
        let on = ParameterValue::Bool(true);
        apply_inbound_parameter(&daemon, &mute(1), &on, InboundSource::Pad).await;
        assert_eq!(daemon.state.read().await.get(&mute(2)), Some(&on));

        apply_inbound_parameter(&daemon, &fader(2), &f(-3.0), InboundSource::Pad).await;
        assert_eq!(level(1).await, Some(f(-14.0)), "the answer is no move");
        assert!(
            !daemon
                .dirty_tracker
                .read()
                .await
                .is_dirty(&ChannelId::Input(2), &ParameterPath::Fader)
        );

        apply_inbound_parameter(&daemon, &fader(1), &f(-13.0), InboundSource::Pad).await;
        assert_eq!(level(2).await, Some(f(-2.0)), "from its real level");
    }

    /// A move of a control whose old value was in doubt is still the
    /// operator's: recorded and marked, only not added to the siblings.
    #[tokio::test]
    async fn a_move_from_a_doubtful_value_is_still_a_move() {
        let fader = |n| ParameterAddress {
            channel: ChannelId::Input(n),
            parameter: ParameterPath::Fader,
        };
        let (daemon, _sent_log) = gang_test_daemon().await;
        daemon.macro_manager.write().await.start_recording();
        for n in [1, 2] {
            daemon.state.write().await.update(fader(n), f(-20.0));
        }
        daemon.mirror_sync().doubt([fader(1)]);
        apply_inbound_parameter(&daemon, &fader(1), &f(0.5), InboundSource::Pad).await;
        assert_eq!(daemon.state.read().await.get(&fader(2)), Some(&f(-20.0)));
        assert_eq!(daemon.macro_manager.read().await.recording_step_count(), 1);
        assert!(
            daemon
                .dirty_tracker
                .read()
                .await
                .is_dirty(&ChannelId::Input(1), &ParameterPath::Fader)
        );
    }

    #[tokio::test]
    async fn engine_write_echo_does_not_gang_propagate() {
        let (daemon, sent_log) = gang_test_daemon().await;
        // An engine (snapshot recall, macro, sidecar…) writes member 1's
        // mute; the ConsoleTx records it in the sent log…
        sent_log.note_sent(&mute(1), &ParameterValue::Bool(true));
        // …then the iPad link echoes it back at us.
        apply_inbound_parameter(
            &daemon,
            &mute(1),
            &ParameterValue::Bool(true),
            InboundSource::Pad,
        )
        .await;
        // The echo must not be mistaken for an operator move: member 2 is
        // untouched (the mirror itself still records member 1's value).
        let state = daemon.state.read().await;
        assert_eq!(state.get(&mute(1)), Some(&ParameterValue::Bool(true)));
        assert_eq!(state.get(&mute(2)), None);
    }

    /// Audit H4(a). Gang propagation used to hold the gang manager's read
    /// lock while it waited on the state lock. With autosave holding `state`
    /// and a gang edit queued for the manager's write lock, nothing could
    /// move. Park a propagation on the state lock and check that a gang edit
    /// still gets the write lock.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gang_propagation_does_not_hold_the_gang_manager_lock() {
        use std::time::Duration;

        fn fader(n: u16) -> ParameterAddress {
            ParameterAddress {
                channel: ChannelId::Input(n),
                parameter: ParameterPath::Fader,
            }
        }

        let (daemon, _sent_log) = gang_test_daemon().await;
        for gang in daemon.gang_manager.write().await.groups.values_mut() {
            gang.mode = crate::model::gang::GangMode::Relative;
        }
        {
            let mut s = daemon.state.write().await;
            s.update(fader(1), f(-20.0));
            s.update(fader(2), f(-20.0));
        }

        // Hold the move at the dirty tracker, which it takes after writing
        // the mirror and before gang propagation.
        let dirty_gate = daemon.dirty_tracker.write().await;
        let d = daemon.clone();
        let inbound = tokio::spawn(async move {
            apply_inbound_parameter(&d, &fader(1), &f(-10.0), InboundSource::GpOsc).await;
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while daemon.state.read().await.get(&fader(1)) != Some(&f(-10.0)) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the move should reach the mirror");

        // "Autosave" holds the state lock; the move then propagates and
        // parks on it when it writes the sibling back to the mirror.
        let autosave = daemon.state.read().await;
        drop(dirty_gate);
        tokio::time::sleep(Duration::from_millis(200)).await;

        let gang_edit =
            tokio::time::timeout(Duration::from_secs(1), daemon.gang_manager.write()).await;
        assert!(
            gang_edit.is_ok(),
            "a gang edit must not wait on a propagation that is waiting on state"
        );
        drop(gang_edit);
        drop(autosave);

        tokio::time::timeout(Duration::from_secs(2), inbound)
            .await
            .expect("the move should finish once state is free")
            .unwrap();
        assert_eq!(daemon.state.read().await.get(&fader(2)), Some(&f(-10.0)));
    }

    /// A value typed in the scope editor's live entry: it goes to the desk
    /// (clamped to what the parameter can take) and the mirror follows, as
    /// for a move on the desk.
    #[tokio::test]
    async fn a_typed_live_value_is_sent_and_mirrored() {
        use crate::console::console_tx::ConsoleTx;
        use crate::osc::client::OscClient;
        use std::net::SocketAddr;
        use tokio::net::UdpSocket;

        let desk = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let local: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let client = OscClient::new(local, desk.local_addr().unwrap(), None)
            .await
            .unwrap();
        let (sender, _rx) = client.into_parts();
        let tx = ConsoleTx::new(sender);
        let state = Arc::new(RwLock::new(ConsoleState::new(ConsoleConfig::default())));
        let daemon =
            crate::console::connection::test_support::daemon_with_state(state.clone()).await;

        let fader = ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::Fader,
        };
        let pan = ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::Pan,
        };
        assert!(
            send_operator_value(&tx, &daemon, &fader, ParameterValue::Float(-6.0))
                .await
                .is_sent()
        );
        // Out of range for a pan: held at the end of its travel.
        assert!(
            send_operator_value(&tx, &daemon, &pan, ParameterValue::Float(2.0))
                .await
                .is_sent()
        );

        let mirror = state.read().await;
        assert_eq!(mirror.get(&fader), Some(&ParameterValue::Float(-6.0)));
        assert_eq!(mirror.get(&pan), Some(&ParameterValue::Float(1.0)));
        drop(mirror);

        let mut buf = vec![0u8; 2048];
        let mut packets = 0;
        while let Ok(Ok(_)) = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            desk.recv_from(&mut buf),
        )
        .await
        {
            packets += 1;
        }
        assert_eq!(packets, 2, "one packet per value");
    }
}
