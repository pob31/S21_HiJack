use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Instant;

use tokio::sync::RwLock;
use tokio::time::{Duration, sleep};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::console::automation_registry::AutomationOverride;
use crate::console::console_tx::{ConsoleTx, SendOutcome};
use crate::console::cue_manager::CueManager;
use crate::console::fade_engine::FadeTarget;
use crate::console::recall_cache::RecallCache;
use crate::model::channel::ChannelId;
use crate::model::dirty_tracker::DirtyTracker;
use crate::model::palette::ChannelPalette;
use crate::model::parameter::{
    FADER_INF_DB, PaletteKind, ParameterAddress, ParameterPath, ParameterValue, TimingCategory,
};
use crate::model::parameter_safe::{ParameterSafe, SharedParameterSafe};
use crate::model::recall_progress::{RecallKind, RecallProgress};
use crate::model::snapshot::{Cue, ScopeTemplate, Snapshot};
use crate::model::state::ConsoleState;
use crate::model::sync_direction::SharedSyncDirection;
use crate::osc::client::OscSender;
use crate::osc::encode::SystemCommand;
use crate::osc::ipad_client::IpadSender;

/// Settling delay between firing a console memory and writing the app's
/// parameter overlay on top. Gives the console time to flood its own
/// parameter echoes from the memory load before our writes start to win.
const CONSOLE_MEMORY_SETTLE_MS: u64 = 250;

/// How long a `console_snapshot_fire_suppression` entry is valid. After
/// this window, an inbound `/Snapshots/Current_Snapshot` echo for the
/// same row is no longer assumed to be ours.
pub const CONSOLE_FIRE_SUPPRESSION_MS: u128 = 2_000;

/// Offset between the app's STORED 1-based console-snapshot row
/// (`Cue::console_snapshot`) and the value the desk uses ON THE WIRE for
/// `/digico/snapshots/fire`: `wire = stored + CONSOLE_SNAPSHOT_WIRE_OFFSET`.
///
/// Applied symmetrically — outbound at the fire encode, inbound when a desk
/// report is normalized back to stored space (see `connection.rs`) — so the
/// dispatcher, suppression map, and `current_console_snapshot` mirror all stay
/// in one canonical (stored) base and the two directions can never drift.
///
/// **Defaults to 0 (no offset) — the desk's wire base is UNVERIFIED.** To
/// confirm on a real S21: enable Console→App, recall snapshot **1** from the
/// desk surface, and read the logged `wire=` value at
/// `connection.rs` ("Console current-snapshot (GP OSC)"). If `wire=0` for
/// snapshot 1, the desk is 0-based → set this to `-1`. If `wire=1`, it is
/// 1-based → leave at `0` (and any remaining one-off is an authoring issue or
/// the multiple-cues-per-row first-match rule).
pub const CONSOLE_SNAPSHOT_WIRE_OFFSET: i32 = 0;

/// Lock-free shared "a console snapshot is currently loading" window, stored as
/// a deadline in millis since process start (0 = inactive). While active, the
/// GP OSC dispatcher SKIPS gang + pan-link propagation: a console memory load
/// is the desk applying a coherent snapshot, so re-propagating its echo flood
/// through the app's gangs both fights the desk and can saturate the outbound
/// path into a self-sustaining storm (the App→Console "stall"). An `AtomicU64`
/// (not a lock) so the per-message check on the inbound hot path can never
/// itself become a contended/starved lock.
pub type ConsoleLoadSuppression = Arc<AtomicU64>;

/// How long gang/pan propagation stays suppressed after a console memory load
/// — generous enough to cover the desk's echo flood.
pub const CONSOLE_LOAD_SUPPRESSION_MS: u64 = 2_500;

/// Monotonic base for the lock-free console-load deadline.
static CONSOLE_LOAD_BASE: LazyLock<Instant> = LazyLock::new(Instant::now);

/// Arm the console-load suppression window — call right after firing a memory
/// or when the desk reports a snapshot load.
pub fn arm_console_load(handle: &AtomicU64) {
    let deadline = CONSOLE_LOAD_BASE.elapsed().as_millis() as u64 + CONSOLE_LOAD_SUPPRESSION_MS;
    handle.store(deadline, Ordering::Relaxed);
}

/// Longest a recall waits for the mirror to capture its undo.
const UNDO_CAPTURE_MS: u64 = 100;

/// Whether a console snapshot load is currently within its suppression window.
pub fn console_load_active(handle: &AtomicU64) -> bool {
    let deadline = handle.load(Ordering::Relaxed);
    deadline != 0 && (CONSOLE_LOAD_BASE.elapsed().as_millis() as u64) < deadline
}

/// Record that values on the desk may have changed without the app sending
/// them, without holding propagation back. The recall engine sees the handle
/// differ and stops trusting its record of palettes already on the desk.
pub fn note_desk_changed(handle: &AtomicU64) {
    // A deadline at or before now is an inactive one. An active window only
    // moves by the 1 ms that marks it.
    let now = CONSOLE_LOAD_BASE.elapsed().as_millis() as u64;
    let mut seen = handle.load(Ordering::Relaxed);
    // Another task may be opening a window at this moment: never undo that.
    while let Err(actual) = handle.compare_exchange_weak(
        seen,
        now.max(seen + 1),
        Ordering::Relaxed,
        Ordering::Relaxed,
    ) {
        seen = actual;
    }
}

/// Poll interval for [`cancellable_pre_wait`] — small enough (below the 50 ms
/// fade tick) that an operator grab during a pre-wait is honoured promptly.
const PRE_WAIT_POLL: Duration = Duration::from_millis(25);

/// Sleep up to `pre_wait`, but return EARLY the moment none of `addrs` remain
/// under automation for THIS recall's `gen_id` (the operator grabbed them all,
/// or a newer recall took them over), or the moment `cancel` fires (this
/// recall was superseded — "latest cue wins"). A single-parameter group's
/// pre-wait ends instantly when that parameter is grabbed; a multi-parameter
/// group waits for its still-active members, which then fade normally. With
/// no registry (legacy path) this is a plain cancellable sleep.
async fn cancellable_pre_wait(
    pre_wait: Duration,
    addrs: &[ParameterAddress],
    reg: &Option<AutomationOverride>,
    gen_id: u64,
    cancel: &tokio_util::sync::CancellationToken,
) {
    if pre_wait.is_zero() || cancel.is_cancelled() {
        return;
    }
    let Some(r) = reg else {
        // Legacy path / no registry: can't observe overrides — plain sleep,
        // still cut short if the recall is superseded.
        tokio::select! {
            () = cancel.cancelled() => {}
            () = sleep(pre_wait) => {}
        }
        return;
    };
    let deadline = Instant::now() + pre_wait;
    loop {
        // Early-out: every address has been overridden or re-claimed by a
        // newer recall (removed / re-registered under a newer generation).
        if !addrs.iter().any(|a| r.is_active_for(a, gen_id)) {
            return;
        }
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        // `.min` keeps the final partial slice exact so we never overshoot.
        tokio::select! {
            () = cancel.cancelled() => return,
            () = sleep((deadline - now).min(PRE_WAIT_POLL)) => {}
        }
    }
}

/// Effective fade start value for a param given its (possibly missing) live
/// mirror value. Present mirror values pass through. For FADER-FAMILY params a
/// mirror miss (`None`) defaults to [`FADER_INF_DB`] (off) so the param fades IN
/// from silence (and, via the −80 floor, smoothly) instead of jumping straight
/// to target as a discrete send. Non-fader params with no start stay `None`
/// (the caller keeps their discrete behavior).
fn effective_fade_start(
    start: &Option<ParameterValue>,
    path: &ParameterPath,
) -> Option<ParameterValue> {
    match start {
        Some(sv) => Some(sv.clone()),
        None if path.fade_floor_db().is_some() => Some(ParameterValue::Float(FADER_INF_DB)),
        None => None,
    }
}

/// The `(channel, kind)` palette slots that are safe to skip re-sending on this
/// recall: the incoming snapshot links the SAME palette (UUID) at the SAME
/// `content_rev` we last pushed there. Pure — takes the current `last_sent`
/// record so it's trivially unit-testable. A slot whose palette is missing from
/// the map is never skipped (we can't confirm its content, so re-send it).
fn palette_skip_slots(
    snapshot: &Snapshot,
    palettes: &HashMap<Uuid, ChannelPalette>,
    last_sent: &HashMap<(ChannelId, PaletteKind), (Uuid, u64)>,
) -> std::collections::HashSet<(ChannelId, PaletteKind)> {
    let mut out = std::collections::HashSet::new();
    for ((channel, kind), pid) in &snapshot.palette_refs {
        let Some(palette) = palettes.get(pid) else {
            continue;
        };
        if last_sent.get(&(channel.clone(), *kind)) == Some(&(*pid, palette.content_rev())) {
            out.insert((channel.clone(), *kind));
        }
    }
    out
}

/// The `last_sent_palettes` record to store AFTER a recall: one entry per slot
/// the recalled snapshot references whose palette exists, stamped with its
/// current `content_rev`. Slots the snapshot does NOT reference are intentionally
/// absent, so a later cue that re-links a palette (after an intervening cue
/// overwrote that slot with its own stored values) correctly re-sends. Pure.
fn next_last_sent(
    snapshot: &Snapshot,
    palettes: &HashMap<Uuid, ChannelPalette>,
) -> HashMap<(ChannelId, PaletteKind), (Uuid, u64)> {
    let mut out = HashMap::new();
    for ((channel, kind), pid) in &snapshot.palette_refs {
        if let Some(palette) = palettes.get(pid) {
            out.insert((channel.clone(), *kind), (*pid, palette.content_rev()));
        }
    }
    out
}

/// Drop the values the safe holds back from an owned list of planned sends.
/// `None` (no active safe) leaves the list as it is.
fn drop_safed(safe: Option<&ParameterSafe>, values: &mut Vec<(ParameterAddress, ParameterValue)>) {
    if let Some(safe) = safe {
        values.retain(|(addr, _)| !safe.blocks(addr));
    }
}

/// Map from "console memory row we just fired" → when we fired it. Used
/// by follow mode to ignore echoes from our own writes. Shared between
/// the snapshot engine and the follow-mode dispatcher.
pub type ConsoleFireSuppression = Arc<RwLock<HashMap<i32, Instant>>>;

/// Result of a snapshot recall operation.
#[derive(Debug)]
pub struct RecallResult {
    /// Number of parameters sent to the console.
    pub parameters_sent: usize,
    /// Number of parameters skipped (no change, iPad-only, etc.).
    pub parameters_skipped: usize,
    /// True when this recall was superseded by a newer one ("latest cue
    /// wins") and stopped early — its remaining end-values are snapped by
    /// the superseding recall, so nothing is lost, but counts above only
    /// cover what THIS recall sent before being cut short.
    pub cancelled: bool,
}

/// Pre-recall live values for one-level undo.
pub struct UndoState {
    /// The snapshot that was current before the recall.
    previous_snapshot: Option<Uuid>,
    /// Live values of parameters that were changed, captured before sending.
    pub previous_values: HashMap<ParameterAddress, ParameterValue>,
    /// Human-readable label (e.g. "Undo: 'Snapshot Name'").
    pub label: String,
    /// `Some` when this undoes a pasted aux mix, not a recall: the cells the
    /// paste marked as changed, which its undo unmarks again.
    paste_marks: Option<Vec<ParameterAddress>>,
}

/// What became of a pasted aux mix. See [`SnapshotEngine::apply_mix_paste`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MixPasteResult {
    /// Values the desk got.
    pub sent: usize,
    /// Values the show's safe held back.
    pub safed: usize,
    /// Values that could not be sent.
    pub failed: usize,
    /// Values sent over one the mirror did not know: Undo can't put those back.
    pub not_undoable: usize,
    /// Offline mode: nothing was sent at all.
    pub offline: bool,
}

/// A recall's place in the order of GOs. Taking it cancels the recall before
/// and queues for the gate at once, so recalls go through the gate in the
/// order they were claimed, whichever task runs first.
pub struct RecallClaim {
    epoch: u64,
    cancel: CancellationToken,
    gate: GateTurn,
    /// The desk has loaded a memory of its own for this cue: nothing owed from
    /// before may go over it.
    desk_loaded: bool,
}

/// A palette's place in the order of recalls (see
/// [`SnapshotEngine::claim_palette`]).
pub struct PaletteTurn(GateTurn);

/// See [`SnapshotEngine::slots_taken`].
pub type SlotsTaken = Arc<std::sync::Mutex<std::collections::HashSet<(ChannelId, PaletteKind)>>>;

enum GateTurn {
    Mine(tokio::sync::OwnedMutexGuard<()>),
    Queued(
        std::pin::Pin<
            Box<dyn std::future::Future<Output = tokio::sync::OwnedMutexGuard<()>> + Send>,
        >,
    ),
}

impl GateTurn {
    async fn wait(self) -> tokio::sync::OwnedMutexGuard<()> {
        match self {
            Self::Mine(guard) => guard,
            Self::Queued(turn) => turn.await,
        }
    }
}

/// What a cue recall holds while it starts: the dirty-tracker suppression and
/// the gate. Both end together, once everything is under way.
struct RecallBracket {
    guard: Option<crate::model::dirty_tracker::SuppressionGuard>,
    gate: tokio::sync::OwnedMutexGuard<()>,
}

/// The snapshot recall engine — diffs snapshot data against live state and sends changes.
pub struct SnapshotEngine {
    state: Arc<RwLock<ConsoleState>>,
    tx: ConsoleTx,
    /// Serializes the recall BRACKET phase (console-memory fire + settle +
    /// resolve + snap-through + discrete sends + fade spawn). NOT held for
    /// the fade duration — the timed path drops its owned guard right after
    /// spawning its fade tasks, so a GO during a 10 s fade never waits 10 s.
    /// `Arc` so the guard can be `lock_owned()` and dropped mid-function.
    recall_gate: Arc<tokio::sync::Mutex<()>>,
    /// Monotonic recall epoch. Each recall claims the next value; used to
    /// stamp the in-flight marker and the superseded plan so late writers
    /// can't clobber a newer recall's bookkeeping.
    recall_epoch: AtomicU64,
    /// Root cancellation token of the CURRENT recall. A new recall cancels
    /// and replaces it ("latest cue wins"), which stops the previous
    /// recall's settle wait, send loops, pre-waits and fades within one
    /// tick. `std::sync::Mutex` — locked only to swap/clone, never across
    /// an `.await`.
    recall_cancel: std::sync::Mutex<CancellationToken>,
    /// Epoch of the recall currently inside its bracket/fades (0 = none).
    /// A superseding recall reads this to learn the previous one hasn't
    /// finished cleanly — the desk may hold half-applied palette values, so
    /// `last_sent_palettes` must be forgotten (cleared) rather than trusted.
    recall_in_flight: AtomicU64,
    /// When the console memory fired last will have settled.
    memory_settled_at: std::sync::Mutex<Option<Instant>>,
    /// The connection's token: Disconnect ends a running recall with it.
    connection: CancellationToken,
    /// Phase C: optional dirty tracker. When present, recall() and
    /// recall_cue() hold a `SuppressionGuard` (`DirtyTracker::suppress`)
    /// across their writes so console echoes from the recall don't pollute
    /// the dirty set, and clear() the tracker on a successful recall
    /// (mirroring `ParameterDirtyTracker::endSuppressionAndClear` from
    /// WFS-DIY).
    dirty_tracker: Option<Arc<RwLock<DirtyTracker>>>,
    /// Inter-message pacing delay in microseconds. 0 = no pacing.
    /// Prevents flooding the console's ARM chip during large recalls.
    /// Shared with `MacroEngine` and the Advanced Settings UI via the
    /// `HiJackApp::send_pace_us` handle so all three see one value.
    pace_us: Arc<AtomicU64>,
    /// One-level undo: stores the pre-recall live values so the operator
    /// can revert if a recall was triggered by mistake.
    undo: RwLock<Option<UndoState>>,
    /// Optional cue manager handle. When set, the engine can:
    /// - look up the previous app snapshot for auto-update-on-recall
    /// - mark the recalled snapshot as the current one via `set_last_recalled`
    cue_manager: Option<Arc<RwLock<CueManager>>>,
    /// Optional auto-update flag. When set and `true`, recall() merges
    /// the current dirty set into the previously-recalled snapshot
    /// (filtered by that snapshot's scope template) before firing the new
    /// recall.
    auto_update_on_recall: Option<Arc<AtomicBool>>,
    /// Suppression set for console memory fires. Shared with the
    /// follow-mode dispatcher so it can ignore echoes from our own
    /// `/Snapshots/Current_Snapshot` writes.
    console_fire_suppression: ConsoleFireSuppression,
    /// Optional shared progress handle. When set, recalls drive the thin
    /// progress line under the tab bar (begin / bump / finish). `None` for
    /// engines built in contexts with no UI (tests, trigger dispatch).
    recall_progress: Option<Arc<RecallProgress>>,
    /// Per-show snapshot sync direction. When attached, a cue's console-memory
    /// row is fired over GP OSC only while the direction is App→Console. When
    /// absent (tests, headless, trigger dispatch — no UI master switch) the
    /// engine defaults to firing any cue that carries a row, preserving the
    /// long-standing "a row means drive the desk" behavior.
    sync_direction: Option<SharedSyncDirection>,
    /// Shared console-load suppression window. Armed right after firing a
    /// console memory so the inbound dispatcher skips gang/pan propagation of
    /// the desk's resulting snapshot-load flood. Shared with the connection
    /// loop via `DaemonState.console_load_suppression`.
    console_load_suppression: Option<ConsoleLoadSuppression>,
    /// Shared live-override registry for timed recalls. Lets the operator take
    /// back any parameter mid pre-wait/fade. Shared with the connection loop via
    /// `DaemonState.automation_override`. It also keeps the running recall's
    /// plan: the end values still owed to the desk, which a superseding recall
    /// sends before its own (snap-through), minus what it covers itself.
    automation_override: AutomationOverride,
    /// Optional look-ahead recall cache. When attached, recall paths first
    /// try the pre-resolved `(snapshot, scope)` entry — skipping the double
    /// `resolve_recall_values` pass — and fall back to synchronous
    /// resolution on any staleness mismatch. `None` for engines built in
    /// contexts without the precompute loop (tests, trigger dispatch).
    recall_cache: Option<Arc<RecallCache>>,
    /// Optional external-trigger dispatcher. When set, a cue's `triggers`
    /// (OSC to QLab/LiveProfessor/custom, MIDI) fire when `recall_cue` starts.
    /// `None` in tests/contexts without external trigger support → no-op.
    trigger_dispatcher: Option<Arc<crate::console::trigger_dispatcher::TriggerDispatcher>>,
    /// Per-`(channel, kind)` record of the palette (UUID + content revision) we
    /// last pushed to the desk this session. A normal recall skips re-sending a
    /// linked palette slot when the incoming snapshot references the SAME palette
    /// at the SAME `content_rev` already recorded here — the desk already holds
    /// those values, so re-sending them just slows the recall. Rebuilt from the
    /// recalled snapshot's `palette_refs` on every recall, and CLEARED whenever
    /// the desk may have moved out from under us (console-memory fire, undo).
    /// (Re)connect needs no explicit clear — a fresh engine is built per
    /// connection; a show load swaps in new palette UUIDs that can't match a
    /// stale entry, so it's implicitly safe. `std::sync::Mutex` — only ever
    /// locked for a synchronous read/rebuild, never across an `.await`.
    last_sent_palettes: std::sync::Mutex<HashMap<(ChannelId, PaletteKind), (Uuid, u64)>>,
    /// Slots a macro has written to since the current recall began, which no
    /// longer hold the palette on record.
    slots_taken: SlotsTaken,
    /// `console_load_suppression` as it was when `last_sent_palettes` was last
    /// checked. Any other value means the desk loaded a snapshot of its own or
    /// the mirror was read again since, so the palettes may be gone.
    desk_change_seen: AtomicU64,
    /// The app's own safe: parameters no recall may send, whatever the scope
    /// says. Read once at the start of each recall. `None` (tests, contexts
    /// with no show) means nothing is held back.
    parameter_safe: Option<SharedParameterSafe>,
}

impl SnapshotEngine {
    pub fn new(
        state: Arc<RwLock<ConsoleState>>,
        sender: OscSender,
        pace_us: Arc<AtomicU64>,
    ) -> Self {
        Self::from_tx(state, ConsoleTx::new(sender), pace_us)
    }

    /// Build on an existing console write path — see [`ConsoleTx::pad_only`].
    /// Console-memory recall degrades to a warning on families with no GP OSC
    /// dialect (see `fire_console_memory_if_needed`).
    pub fn from_tx(
        state: Arc<RwLock<ConsoleState>>,
        tx: ConsoleTx,
        pace_us: Arc<AtomicU64>,
    ) -> Self {
        Self {
            state,
            tx,
            recall_gate: Arc::new(tokio::sync::Mutex::new(())),
            recall_epoch: AtomicU64::new(0),
            recall_cancel: std::sync::Mutex::new(CancellationToken::new()),
            recall_in_flight: AtomicU64::new(0),
            memory_settled_at: std::sync::Mutex::new(None),
            connection: CancellationToken::new(),
            dirty_tracker: None,
            pace_us,
            undo: RwLock::new(None),
            cue_manager: None,
            auto_update_on_recall: None,
            console_fire_suppression: Arc::new(RwLock::new(HashMap::new())),
            recall_progress: None,
            sync_direction: None,
            console_load_suppression: None,
            automation_override: AutomationOverride::default(),
            recall_cache: None,
            trigger_dispatcher: None,
            last_sent_palettes: std::sync::Mutex::new(HashMap::new()),
            slots_taken: Default::default(),
            desk_change_seen: AtomicU64::new(0),
            parameter_safe: None,
        }
    }

    /// Attach the show's safe, so recalls leave safed parameters alone.
    pub fn set_parameter_safe(&mut self, safe: SharedParameterSafe) {
        self.parameter_safe = Some(safe);
    }

    /// The safe to apply to a recall starting now, or `None` when there is
    /// nothing to hold back (no safe attached, switched off, or empty).
    fn active_safe(&self) -> Option<Arc<ParameterSafe>> {
        let safe = self.parameter_safe.as_ref()?.get();
        safe.is_active().then_some(safe)
    }

    /// Attach the look-ahead recall cache so recalls can start from
    /// pre-resolved data instead of resolving synchronously.
    pub fn set_recall_cache(&mut self, cache: Arc<RecallCache>) {
        self.recall_cache = Some(cache);
    }

    /// Attach the external-trigger dispatcher so a cue's `triggers` fire after
    /// its console row + overlay are applied.
    pub fn set_trigger_dispatcher(
        &mut self,
        dispatcher: Arc<crate::console::trigger_dispatcher::TriggerDispatcher>,
    ) {
        self.trigger_dispatcher = Some(dispatcher);
    }

    /// Attach the shared snapshot sync-direction handle. When set to
    /// App→Console, recalls fire the cue's console-memory row over GP OSC.
    pub fn set_sync_direction(&mut self, dir: SharedSyncDirection) {
        self.sync_direction = Some(dir);
    }

    /// Attach the shared console-load suppression window so firing a console
    /// memory tells the inbound dispatcher to skip gang/pan propagation of the
    /// desk's load flood.
    pub fn set_console_load_suppression(&mut self, handle: ConsoleLoadSuppression) {
        self.console_load_suppression = Some(handle);
    }

    /// Attach the shared live-override registry so the operator can take back
    /// any parameter during a timed recall's pre-wait or fade.
    pub fn set_automation_override(&mut self, handle: AutomationOverride) {
        self.automation_override = handle;
    }

    /// Whether Offline mode is on.
    pub fn is_offline(&self) -> bool {
        self.tx.is_offline()
    }

    /// Whether the desk has gone silent and not been read since.
    pub fn has_lost_desk(&self) -> bool {
        self.tx
            .mirror_sync()
            .is_some_and(crate::console::mirror_sync::MirrorSync::is_out_of_touch)
    }

    /// Whether the desk's values are being read as a whole, after connecting
    /// or a break. Not during a sweep that asks for them one at a time (SD and
    /// Quantum): that takes minutes, too long to do without capturing.
    pub fn is_reading_desk(&self) -> bool {
        self.tx
            .mirror_sync()
            .is_some_and(crate::console::mirror_sync::MirrorSync::is_unsettled)
    }

    /// Tie recalls to the connection, so that Disconnect ends a running fade.
    /// It used to go on to its end, and a new connection's engine knew nothing
    /// of it (audit 2026-12-25, x-gaps-1).
    pub fn set_connection_token(&mut self, token: CancellationToken) {
        self.connection = token;
    }

    /// Attach the shared recall-progress handle so recalls drive the UI's
    /// progress line. Called once at engine construction in the UI/daemon path.
    pub fn set_recall_progress(&mut self, progress: Arc<RecallProgress>) {
        self.recall_progress = Some(progress);
    }

    /// Attach a cue manager handle so the engine can read/write the
    /// "last recalled snapshot" pointer used by auto-update-on-recall.
    pub fn set_cue_manager(&mut self, cue_manager: Arc<RwLock<CueManager>>) {
        self.cue_manager = Some(cue_manager);
    }

    /// Attach the auto-update-on-recall toggle.
    pub fn set_auto_update_flag(&mut self, flag: Arc<AtomicBool>) {
        self.auto_update_on_recall = Some(flag);
    }

    /// Shared handle on the console-memory-fire suppression map. The
    /// follow-mode dispatcher consults this to ignore echoes that came
    /// from our own writes.
    pub fn console_fire_suppression(&self) -> ConsoleFireSuppression {
        self.console_fire_suppression.clone()
    }

    /// Set (or clear) the iPad sender for iPad-only parameter recall.
    pub fn set_ipad_sender(&mut self, sender: Option<IpadSender>) {
        self.tx.set_pad_sender(sender);
    }

    /// Attach the shared sent-value log (echo screening on the iPad link).
    /// Timed-recall tasks and inline fades clone the engine's `ConsoleTx`,
    /// so they inherit this automatically.
    pub fn set_sent_log(&mut self, log: crate::console::console_tx::SentLog) {
        self.tx.set_sent_log(log);
    }

    /// Point the write path at the connected console's profile (Pad wire
    /// quirks). Inherited by cloned handles in timed recalls and fades.
    pub fn set_profile(&mut self, profile: Arc<crate::model::family::ConsoleProfile>) {
        self.tx.set_profile(profile);
    }

    /// Attach a dirty tracker (Phase C). Called once at engine construction.
    pub fn set_dirty_tracker(&mut self, dirty: Arc<RwLock<DirtyTracker>>) {
        self.dirty_tracker = Some(dirty);
    }

    /// Set the inter-message pacing delay (microseconds). 0 = no pacing.
    pub fn set_pace_us(&self, us: u64) {
        self.pace_us.store(us, Ordering::Relaxed);
    }

    /// Get the current pacing delay in microseconds.
    pub fn pace_us(&self) -> u64 {
        self.pace_us.load(Ordering::Relaxed)
    }

    /// Auto-save the current dirty parameters into the previously-recalled
    /// snapshot, filtered by that snapshot's scope template. Only runs
    /// when the auto_update flag is on, the cue manager is attached, and
    /// there's a previous snapshot distinct from the new one. MUST be
    /// called BEFORE entering the dirty-suppression bracket — otherwise
    /// the dirty set will already have been cleared.
    async fn auto_save_previous_snapshot(&self, new_snapshot_id: Option<Uuid>) -> usize {
        let auto_on = self
            .auto_update_on_recall
            .as_ref()
            .map(|f| f.load(Ordering::Relaxed))
            .unwrap_or(false);
        if !auto_on {
            return 0;
        }
        let Some(cue_arc) = self.cue_manager.as_ref() else {
            return 0;
        };
        let Some(dirty_arc) = self.dirty_tracker.as_ref() else {
            return 0;
        };

        // Bail while something else is writing, a palette step for instance:
        // the values in the mirror are its own, not the operator's.
        if dirty_arc.read().await.is_suppressed() {
            return 0;
        }

        // Snapshot the previous-recalled UUID without holding a write lock.
        let prev_id = {
            let mgr = cue_arc.read().await;
            mgr.last_recalled()
        };
        let Some(prev_id) = prev_id else {
            return 0;
        };
        if Some(prev_id) == new_snapshot_id {
            return 0;
        }

        // Snapshot the dirty set into a Vec we can drop the read lock for.
        let dirty_pairs: Vec<(ChannelId, crate::model::parameter::ParameterPath)> = {
            let dirty = dirty_arc.read().await;
            dirty
                .dirty_set()
                .iter()
                .flat_map(|(ch, paths)| paths.iter().map(move |p| (ch.clone(), p.clone())))
                .collect()
        };
        if dirty_pairs.is_empty() {
            return 0;
        }

        // Canonical lock order when more than one of these is held at once:
        // state → cue_manager → palette_manager → dirty_tracker. We take
        // state(read) before cue(write) here; the palette-absorb loop releases
        // its cue read before taking state/palette, so no cycle can form.
        let state = self.state.read().await;
        let mut mgr = cue_arc.write().await;
        let Some(prev_snap) = mgr.snapshots.get_mut(&prev_id) else {
            return 0;
        };
        let kept = dirty_arc.read().await.kept_values().clone();
        let mut count = 0usize;
        for (channel, parameter) in dirty_pairs {
            let addr = ParameterAddress { channel, parameter };
            if !prev_snap.scope.contains(&addr) {
                continue;
            }
            let Some(live) = kept.get(&addr).or_else(|| state.get(&addr)).cloned() else {
                continue;
            };
            prev_snap.data.values.insert(addr, live);
            count += 1;
        }
        if count > 0 {
            prev_snap.modified_at = chrono::Utc::now();
            info!(
                snapshot = %prev_snap.name,
                count,
                "Auto-saved dirty params into previous snapshot"
            );
        }
        drop(mgr);
        drop(state);

        // Drain the tweaks we just consumed so they can't be merged a second
        // time — neither by this recall's bracket-exit clear nor by a
        // superseding recall's auto-save. Taken after releasing the state/cue
        // guards, per the canonical lock order (state → cue → palette → dirty).
        dirty_arc.write().await.clear();
        count
    }

    /// Fire the given console memory row, if any, over **GP OSC**
    /// (`/digico/snapshots/fire <row>`) so it works in every operating mode —
    /// not just the iPad-protocol modes. Honors the per-show sync direction:
    /// the fire only happens while the direction is App→Console (or when no
    /// direction handle is attached, e.g. headless / trigger dispatch, where a
    /// cue carrying a row is taken to mean "drive the desk").
    ///
    /// Always fires when a row is supplied and pushing is enabled — repeating a
    /// cue must reload the desk snapshot so any drift between recalls is reset.
    /// Waits for a settling period after firing so the console's echo flood
    /// lands before we start writing the parameter overlay. Records the fired
    /// row in the suppression set so Console→App follow ignores the echo.
    /// Whether a cue's console row is to be fired at all.
    fn pushes_console_row(&self, row: Option<i32>) -> bool {
        let Some(row) = row else {
            return false;
        };
        // Only push to the desk when the operator selected App→Console. With no
        // direction handle attached (tests / headless / trigger dispatch) default
        // to firing so a cue's console row still drives the desk.
        let should_push = self
            .sync_direction
            .as_ref()
            .map(|d| d.get().pushes_to_console())
            .unwrap_or(true);
        if !should_push {
            debug!(
                row,
                "Console fire skipped (sync direction is not App→Console)"
            );
            return false;
        }
        // In Offline mode the desk loads nothing, so there is nothing to
        // mirror, screen or wait for.
        if self.tx.is_offline() {
            debug!(row, "Console fire skipped (offline mode)");
            return false;
        }
        // Firing a console memory is a GP OSC system command with no Pad-tree
        // equivalent yet, so on a Pad-only desk (SD/Quantum) there is nothing
        // to send. Say so plainly rather than silently doing nothing — the
        // operator asked for a console recall and is not getting one.
        if self.tx.gp_sender().is_none() {
            warn!(
                row,
                "Console-memory recall needs the GP OSC dialect, which this console \
                 family does not have — skipping the console row (the app's own \
                 parameter overlay still recalls)"
            );
            return false;
        }
        true
    }

    /// Fire the console memory `row` if there is one to fire, after what an
    /// unfinished predecessor still owes, and wait for the desk to settle. A
    /// predecessor's own memory that never went out is fired in its place.
    async fn fire_console_memory_if_needed(&self, row: Option<i32>, cancel: &CancellationToken) {
        let own = row.filter(|_| self.pushes_console_row(row));
        let generation = self.automation_override.begin_recall();
        let planned = self.automation_override.plan_memory(generation, own);
        let Some(((row, mut before), gp)) = planned.zip(self.tx.gp_sender()) else {
            // The memory a superseded cue fired may still be loading.
            self.wait_for_memory(cancel).await;
            return;
        };

        // In playing order: the desk's memory goes over the end of the cue
        // before, not the other way round.
        drop_safed(self.active_safe().as_deref(), &mut before);
        let (mut sent, mut skipped) = (0, 0);
        self.send_leftovers(&before, generation, cancel, &mut sent, &mut skipped)
            .await;
        if cancel.is_cancelled() {
            // Both are still in the plan, for the successor.
            return;
        }
        // From here until this recall offers its own undo there is none: the
        // one before would not undo this cue.
        self.forget_recalled().await;
        self.automation_override.memory_fired();

        // Mark suppression BEFORE sending so the follow dispatcher ignores the
        // resulting echo as our own write. Keyed in STORED space (the desk's
        // echo is normalized back to stored space before the dispatcher sees
        // it), so the key matches regardless of the wire offset.
        {
            let mut sup = self.console_fire_suppression.write().await;
            sup.insert(row, Instant::now());
        }
        // Convert the stored 1-based row to the desk's wire base only at the
        // wire boundary (see CONSOLE_SNAPSHOT_WIRE_OFFSET).
        let wire = row + CONSOLE_SNAPSHOT_WIRE_OFFSET;
        info!(stored = row, wire, "Firing console memory over GP OSC");
        let cmd = SystemCommand::SnapshotFire(wire);
        if let Err(e) = gp.send(cmd.path(), cmd.args()).await {
            warn!(row, "Failed to fire console memory: {e}");
            return;
        }

        // The desk just loaded a coherent memory that can move EQ/Dyn (i.e.
        // palette-controlled) params out from under us — forget what we believe
        // is on each slot so the recall that follows force-reasserts palettes.
        self.clear_last_sent_palettes();

        // Arm the console-load suppression window: the desk is about to flood
        // its snapshot-load echoes, and the app must NOT gang/pan-propagate
        // them back (that fights the desk and can stall outbound OSC).
        if let Some(handle) = &self.console_load_suppression {
            arm_console_load(handle);
        }

        // Optimistically reflect into our own state mirror so a quick
        // re-recall hits the dedup path immediately even before the
        // console echoes back.
        self.state.write().await.current_console_snapshot = Some(row);

        // Wait for the console to settle after the memory load — cut short
        // if this recall is superseded. The successor waits out the rest, or
        // fires its own memory and does its own settling.
        *self.memory_settled_at.lock().unwrap() =
            Some(Instant::now() + Duration::from_millis(CONSOLE_MEMORY_SETTLE_MS));
        self.wait_for_memory(cancel).await;
    }

    /// Wait until the console memory fired last has settled, or this recall is
    /// superseded.
    async fn wait_for_memory(&self, cancel: &CancellationToken) {
        let settled_at = *self.memory_settled_at.lock().unwrap();
        if let Some(at) = settled_at {
            tokio::select! {
                () = cancel.cancelled() => {
                    debug!("Console-memory settle cut short — recall superseded");
                }
                () = tokio::time::sleep_until(at.into()) => {}
            }
        }
    }

    /// Update the cue manager's "last recalled" pointer after a successful
    /// recall. No-op if the cue manager isn't attached.
    async fn mark_last_recalled(&self, snapshot_id: Uuid) {
        // Not in Offline mode: the desk is still on the one before.
        if self.tx.is_offline() {
            return;
        }
        if let Some(cue_arc) = self.cue_manager.as_ref() {
            cue_arc.write().await.set_last_recalled(snapshot_id);
        }
        // Re-target the look-ahead precompute: the playhead likely moved,
        // so the "next cues" set changed. Existing entries stay valid.
        if let Some(cache) = &self.recall_cache {
            cache.poke();
        }
    }

    /// Helper: hold dirty-tracker suppression around an async operation, if
    /// a tracker is attached. Used internally by recall paths. Clears the
    /// dirty set on the way out so the operator's "what's changed since the
    /// last recall" view is correctly anchored to this recall. If `body`
    /// panics or this future is dropped, the guard still ends suppression.
    async fn with_dirty_suppression<F, R>(&self, body: F) -> R
    where
        F: std::future::Future<Output = R>,
    {
        let guard = match &self.dirty_tracker {
            Some(dirty) => Some(dirty.write().await.suppress()),
            None => None,
        };
        let result = body.await;
        if let Some(dirty) = &self.dirty_tracker {
            let mut t = dirty.write().await;
            drop(guard);
            t.clear();
        }
        result
    }

    /// End a cue recall's bracket: everything it sends from here on is
    /// automation the registry knows about, so what else arrives is the
    /// operator's and counts as such. It used to stay open until the last fade
    /// ended, and moves made meanwhile were neither saved nor pan-linked
    /// (audit 2026-12-25, recall-8).
    ///
    /// `recalled`: the snapshot now current, moved inside the bracket so the
    /// absorb loop never pairs it with changes made before it.
    async fn close_bracket(&self, bracket: RecallBracket, recalled: Option<Uuid>) {
        if let Some(id) = recalled {
            self.mark_last_recalled(id).await;
        }
        if let Some(dirty) = &self.dirty_tracker {
            let mut t = dirty.write().await;
            drop(bracket.guard);
            t.clear();
        }
        drop(bracket.gate);
    }

    /// Recall a snapshot using the given scope.
    ///
    /// For each parameter in the snapshot data that's within the effective scope:
    /// 1. If the parameter's section has a `PaletteKind` AND the snapshot
    ///    has a palette ref for `(channel, kind)`, use the palette's value
    /// 2. Compare against the live state mirror
    /// 3. If different (or not present in live state), send via GP OSC
    /// 4. If GP OSC encoding returns None, fall back to iPad protocol (if sender available)
    ///
    /// After processing snapshot data, also sends palette-only values (params in
    /// palettes but not in snapshot data) for every linked palette within scope.
    /// Generalized in Phase 5/6: works for EQ, Compressor (Dyn1), and Gate (Dyn2)
    /// palettes uniformly via the `(ChannelId, PaletteKind)` ref map.
    ///
    /// When `ignore_scope == true`, the scope filter is bypassed entirely and
    /// every parameter in the snapshot data (and every linked palette value)
    /// is recalled. Only meaningful for `SnapshotKind::ApplyOnRecall` snapshots
    /// — `ApplyOnSave` snapshots already filtered at capture time, so the
    /// stored data IS the scope.
    ///
    /// Phase C: holds a `SuppressionGuard` on the attached dirty tracker (if
    /// any) for the entire body, released on every exit path, and clears the
    /// dirty set on the way out so the operator's "what's changed since" view
    /// is anchored to this recall.
    pub async fn recall(
        &self,
        snapshot: &Snapshot,
        scope: &ScopeTemplate,
        palettes: &HashMap<Uuid, ChannelPalette>,
        ignore_scope: bool,
    ) -> RecallResult {
        // Latest-wins: cancel any in-flight recall, then serialize the send
        // phase behind the gate. Cancelling first means the previous
        // holder's settle/sends/fades cut short, so the wait here is brief.
        let claim = self.claim_recall();
        self.recall_claimed(claim, snapshot, scope, palettes, ignore_scope)
            .await
    }

    /// [`recall`](Self::recall) with its place in the order taken beforehand.
    pub async fn recall_claimed(
        &self,
        claim: RecallClaim,
        snapshot: &Snapshot,
        scope: &ScopeTemplate,
        palettes: &HashMap<Uuid, ChannelPalette>,
        ignore_scope: bool,
    ) -> RecallResult {
        let RecallClaim {
            epoch,
            cancel,
            gate,
            ..
        } = claim;
        let gate = gate.wait().await;
        if cancel.is_cancelled() {
            // Superseded while queued (rapid GO-GO-GO): send nothing, but
            // contribute our end-values to the successor's snap-through plan
            // so params only THIS recall touches still land.
            let mut own: Vec<(ParameterAddress, ParameterValue)> =
                crate::model::snapshot::resolve_recall_values(
                    snapshot,
                    scope,
                    palettes,
                    ignore_scope,
                )
                .into_iter()
                .map(|(a, v)| (a, v.clone()))
                .collect();
            drop_safed(self.active_safe().as_deref(), &mut own);
            self.automation_override
                .plan_unsent(None, Some(snapshot.id), &own);
            // It may bring a palette over one an earlier cue left on the desk.
            self.clear_last_sent_palettes();
            debug!(epoch, snapshot = %snapshot.name, "Recall superseded while queued — merged into snap plan");
            return RecallResult {
                parameters_sent: 0,
                parameters_skipped: 0,
                cancelled: true,
            };
        }
        self.recall_in_flight.store(epoch, Ordering::Relaxed);

        // Auto-update: must run BEFORE dirty suppression bracket clears
        // the tracker. Filtered by the previous snapshot's scope template.
        self.auto_save_previous_snapshot(Some(snapshot.id)).await;

        let result = self
            .with_dirty_suppression(async {
                // Fire console memory inside the suppression bracket so
                // its echo flood doesn't pollute the dirty tracker.
                self.fire_console_memory_if_needed(None, &cancel).await;
                let result = self
                    .recall_inner(snapshot, scope, palettes, ignore_scope, epoch, &cancel)
                    .await;
                // Inside the bracket, and only for a completed recall: the
                // absorb loop must never see the new pointer while foreign
                // echoes can still mark dirty (that mis-attribution is the
                // palette bleed). A superseded recall leaves the pointer to
                // its successor.
                if !result.cancelled {
                    self.mark_last_recalled(snapshot.id).await;
                }
                result
            })
            .await;

        let _ =
            self.recall_in_flight
                .compare_exchange(epoch, 0, Ordering::Relaxed, Ordering::Relaxed);
        drop(gate);
        result
    }

    /// Clear the "last-sent palette" record. Call whenever the desk state may
    /// have moved out from under us so the next recall re-asserts palettes from
    /// scratch (console-memory fire, undo, superseded recall, (re)connect /
    /// show load).
    pub fn clear_last_sent_palettes(&self) {
        self.last_sent_palettes.lock().unwrap().clear();
    }

    /// Cancel any in-flight recall and claim a fresh epoch + root token.
    /// "Latest cue wins": called FIRST by every recall/undo entry point,
    /// before awaiting the gate, so a long fade dies immediately even while
    /// the new recall is still queued.
    pub fn claim_recall(&self) -> RecallClaim {
        // Everything under one lock so epoch order == token-swap order: the
        // last caller always ends holding the highest epoch and the only
        // uncancelled token.
        let mut guard = self.recall_cancel.lock().unwrap();
        guard.cancel();
        // Superseding an unfinished recall: the desk may hold its
        // half-applied palette sends — forget the record so the next recall
        // force-resends rather than wrongly skipping a slot that never
        // actually landed.
        if self.recall_in_flight.load(Ordering::Relaxed) != 0 {
            self.clear_last_sent_palettes();
        }
        let epoch = self.recall_epoch.fetch_add(1, Ordering::Relaxed) + 1;
        let fresh = self.connection.child_token();
        *guard = fresh.clone();
        RecallClaim {
            epoch,
            cancel: fresh,
            gate: self.join_gate(),
            desk_loaded: false,
        }
    }

    /// Join the queue at the gate now; one poll is enough, and the gate is fair.
    fn join_gate(&self) -> GateTurn {
        let mut turn: std::pin::Pin<Box<_>> = Box::pin(tokio::task::unconstrained(
            self.recall_gate.clone().lock_owned(),
        ));
        match futures_util::FutureExt::now_or_never(&mut turn) {
            Some(guard) => GateTurn::Mine(guard),
            None => GateTurn::Queued(turn),
        }
    }

    /// Take a place among the recalls for [`Self::apply_palette_claimed`],
    /// without cancelling a running one. Use it soon: later ones wait for it.
    pub fn claim_palette(&self) -> PaletteTurn {
        PaletteTurn(self.join_gate())
    }

    /// Slots that something other than a cue has written, for the macro engine
    /// to add to. A cue linking the same palette as before then sends it again.
    pub fn slots_taken(&self) -> SlotsTaken {
        self.slots_taken.clone()
    }

    /// Send what an unfinished predecessor still owed: at once, without fades,
    /// and paced like every other recall send.
    async fn send_leftovers(
        &self,
        leftovers: &[(ParameterAddress, ParameterValue)],
        generation: u64,
        cancel: &CancellationToken,
        sent: &mut usize,
        skipped: &mut usize,
    ) {
        let pace = self.pace_us.load(Ordering::Relaxed);
        for (addr, value) in leftovers {
            if cancel.is_cancelled() {
                break;
            }
            if self.send_now(addr, value, sent, skipped).await {
                self.automation_override.landed(addr, generation);
                if pace > 0 {
                    tokio::time::sleep(Duration::from_micros(pace)).await;
                }
            }
        }
    }

    /// Offer the undo of a recall that is about to send its first value.
    ///
    /// It used to be stored when the recall was over. So Undo during a fade
    /// put back what the cue before had changed, and left the running one
    /// half done (audit 2026-12-25, recall-6).
    ///
    /// `on_the_way`: where the controls this recall takes over from an
    /// unfinished one were going. That, not the point they had reached, is
    /// what undoing this recall returns to. `unfinished` is its snapshot.
    async fn offer_undo(
        &self,
        snapshot: &Snapshot,
        mut live: HashMap<ParameterAddress, ParameterValue>,
        on_the_way: HashMap<ParameterAddress, ParameterValue>,
        unfinished: Option<Uuid>,
    ) {
        // The desk gets nothing in Offline mode, so the last undo stands.
        if self.tx.is_offline() {
            return;
        }
        live.extend(on_the_way);
        let previous_snapshot = match &self.cue_manager {
            _ if unfinished.is_some() => unfinished,
            Some(cues) => cues.read().await.last_recalled(),
            None => None,
        };
        // Without anything to put back, the undo of the recall before is no
        // good either: it would not undo this one.
        *self.undo.write().await = (!live.is_empty()).then(|| UndoState {
            previous_snapshot,
            previous_values: live,
            label: format!("Undo '{}'", snapshot.name),
            paste_marks: None,
        });
    }

    /// Compute the palette skip set for this recall and drop the skippable
    /// palette-derived params from `resolved`, WITHOUT touching the
    /// `last_sent_palettes` record. Returns the next-map the caller must
    /// commit via [`finish_last_sent_palettes`] only after its sends actually
    /// complete — stamping optimistically here is what let cancelled recalls
    /// claim palettes had landed when they hadn't (palette bleed by omission).
    /// Non-palette params are never dropped. No-op filtering when
    /// `ignore_scope` (Recall full always force-sends everything).
    fn palette_skip_and_next<'a>(
        &self,
        snapshot: &Snapshot,
        palettes: &HashMap<Uuid, ChannelPalette>,
        ignore_scope: bool,
        resolved: &mut Vec<(&'a ParameterAddress, &'a ParameterValue)>,
    ) -> HashMap<(ChannelId, PaletteKind), (Uuid, u64)> {
        if let Some(handle) = &self.console_load_suppression {
            let mark = handle.load(Ordering::Relaxed);
            if self.desk_change_seen.swap(mark, Ordering::Relaxed) != mark {
                self.clear_last_sent_palettes();
            }
        }
        let taken = std::mem::take(&mut *self.slots_taken.lock().unwrap());
        let skip_slots = {
            let mut last = self.last_sent_palettes.lock().unwrap();
            last.retain(|slot, _| !taken.contains(slot));
            if ignore_scope {
                std::collections::HashSet::new()
            } else {
                palette_skip_slots(snapshot, palettes, &last)
            }
        };
        if !skip_slots.is_empty() {
            resolved.retain(|(addr, _)| match addr.parameter.section().palette_kind() {
                Some(kind) => !skip_slots.contains(&(addr.channel.clone(), kind)),
                None => true,
            });
        }
        next_last_sent(snapshot, palettes)
    }

    /// Last screening of a recall's resolved values, before anything is
    /// planned, captured for undo or sent: the palette skip above, then the
    /// safe. Returns the palette record to commit and how many values the
    /// safe held back.
    ///
    /// A palette slot that loses a parameter to the safe is left out of the
    /// record: the desk does not hold the whole palette, so a later recall
    /// (the safe lifted since) must send the slot again instead of skipping
    /// it as already there.
    fn screen_resolved<'a>(
        &self,
        snapshot: &Snapshot,
        palettes: &HashMap<Uuid, ChannelPalette>,
        ignore_scope: bool,
        safe: Option<&ParameterSafe>,
        resolved: &mut Vec<(&'a ParameterAddress, &'a ParameterValue)>,
    ) -> (HashMap<(ChannelId, PaletteKind), (Uuid, u64)>, usize) {
        let mut next = self.palette_skip_and_next(snapshot, palettes, ignore_scope, resolved);
        let Some(safe) = safe else {
            return (next, 0);
        };
        let before = resolved.len();
        resolved.retain(|(addr, _)| {
            if !safe.blocks(addr) {
                return true;
            }
            if let Some(kind) = addr.parameter.section().palette_kind() {
                next.remove(&(addr.channel.clone(), kind));
            }
            false
        });
        (next, before - resolved.len())
    }

    /// Commit or invalidate the palette record depending on how the recall
    /// ended. A cancelled recall's palette sends may be half-applied on the
    /// desk — never claim them; clearing errs toward one redundant re-send,
    /// which is always safe. Epoch-guarded: a recall whose epoch is no longer
    /// the newest must not touch the record at all — a slow finisher's stamp
    /// (or clear) landing after its successor committed would replace the
    /// successor's truthful record with stale data, re-creating the very
    /// stale-skip bleed this exists to prevent.
    fn finish_last_sent_palettes(
        &self,
        epoch: u64,
        cancel: &CancellationToken,
        mut next: HashMap<(ChannelId, PaletteKind), (Uuid, u64)>,
    ) {
        if self.recall_epoch.load(Ordering::Relaxed) != epoch {
            return;
        }
        if cancel.is_cancelled() || self.tx.is_offline() {
            self.clear_last_sent_palettes();
        } else {
            let taken = self.slots_taken.lock().unwrap();
            next.retain(|slot, _| !taken.contains(slot));
            *self.last_sent_palettes.lock().unwrap() = next;
        }
    }

    /// Recall body without dirty-tracker suppression. Used by `recall` (which
    /// wraps it) and by `recall_cue`'s no-fade path (which is itself wrapped
    /// at the cue level so we don't double-suppress). The caller owns the
    /// recall epoch/token (see `begin_recall_epoch`) and MUST hold the recall
    /// gate for the duration of this call.
    async fn recall_inner(
        &self,
        snapshot: &Snapshot,
        scope: &ScopeTemplate,
        palettes: &HashMap<Uuid, ChannelPalette>,
        ignore_scope: bool,
        epoch: u64,
        cancel: &CancellationToken,
    ) -> RecallResult {
        let mut sent = 0usize;
        let mut skipped = 0usize;

        // Look-ahead fast path: when the precompute task already resolved
        // this exact (snapshot, scope) at the current model generation, skip
        // both resolve passes. Falls back to synchronous resolution on any
        // staleness mismatch — identical output either way.
        let cached = self
            .recall_cache
            .as_ref()
            .and_then(|c| c.get_valid(snapshot, scope));
        debug!(cache_hit = cached.is_some(), snapshot = %snapshot.name, "Recall: resolution source");

        // Resolve all candidates (ignore_scope=true) so we can count
        // scope-filtered params as skipped, matching the old behaviour.
        // `fallback` keeps the synchronous resolution alive for the borrows
        // in `resolved` when there's no cache hit.
        let fallback: Vec<(ParameterAddress, &ParameterValue)>;
        let (all_len, mut resolved): (usize, Vec<(&ParameterAddress, &ParameterValue)>) =
            match &cached {
                Some(c) => {
                    let src = if ignore_scope { &c.all } else { &c.scoped };
                    (c.all.len(), src.iter().map(|(a, v)| (a, v)).collect())
                }
                None => {
                    let all_len = crate::model::snapshot::resolve_recall_values(
                        snapshot, scope, palettes, true,
                    )
                    .len();
                    fallback = crate::model::snapshot::resolve_recall_values(
                        snapshot,
                        scope,
                        palettes,
                        ignore_scope,
                    );
                    (all_len, fallback.iter().map(|(a, v)| (a, *v)).collect())
                }
            };
        // Skip re-sending linked palettes that are already on the desk
        // unchanged (BEFORE the `skipped` accounting so they're counted as
        // skipped too). The refreshed record is committed only after the send
        // loop actually completes — see `finish_last_sent_palettes`.
        // Then drop what the show's safe holds back, so a safed parameter is
        // neither planned, captured for undo nor sent.
        let safe = self.active_safe();
        let (next_palettes, safed) = self.screen_resolved(
            snapshot,
            palettes,
            ignore_scope,
            safe.as_deref(),
            &mut resolved,
        );
        skipped += all_len - resolved.len();

        // Snap-through handoff: register this recall's end-state as the
        // current plan and collect the predecessor's leftover end-values
        // (minus everything we re-assert ourselves — redundancy elision).
        let own_plan: Vec<(ParameterAddress, ParameterValue)> = resolved
            .iter()
            .map(|&(a, v)| (a.clone(), v.clone()))
            .collect();
        let generation = self.automation_override.begin_recall();
        let inherited =
            self.automation_override
                .plan_recall(generation, Some(snapshot.id), &own_plan);
        let mut snap_set = inherited.rest;
        // The predecessor planned these before this recall read the safe.
        drop_safed(safe.as_deref(), &mut snap_set);

        // Capture pre-recall live values for undo, with a bounded wait. This
        // recall may run right after firing a console memory, while the desk
        // floods echoes; an unbounded `state.read().await` would, on tokio's
        // write-preferring RwLock, starve behind that flood and hang the whole
        // recall here (the App→Console stall). Undo is a convenience, and the
        // recall force-sends every param regardless, so it needs no live read
        // to be correct.
        let mut undo_map: HashMap<ParameterAddress, ParameterValue> = HashMap::new();
        if let Ok(state) =
            tokio::time::timeout(Duration::from_millis(UNDO_CAPTURE_MS), self.state.read()).await
        {
            for &(addr, _) in &resolved {
                if let Some(live) = state.get(addr) {
                    undo_map.insert(addr.clone(), live.clone());
                }
            }
        }
        if !resolved.is_empty() && !cancel.is_cancelled() {
            self.offer_undo(snapshot, undo_map, inherited.replaced, inherited.snapshot)
                .await;
        }

        // Drive the shared progress line: one op spanning every snap +
        // resolved parameter, bumped per iteration so the bar reaches 100%
        // (sent + skipped) and finishes when the loop ends.
        if let Some(p) = &self.recall_progress {
            p.begin(RecallKind::Recall, snap_set.len() + resolved.len());
        }

        let pace = self.pace_us.load(Ordering::Relaxed);

        // Snap-through: land the superseded recall's remaining end-values
        // first (instant, no fades) so the desk ends up as if the cues had
        // played in order. Runs under the gate + suppression bracket like
        // every other recall send.
        for (addr, value) in &snap_set {
            if cancel.is_cancelled() {
                break;
            }
            let did_send = self.send_now(addr, value, &mut sent, &mut skipped).await;
            if did_send {
                self.automation_override.landed(addr, generation);
            }
            if let Some(p) = &self.recall_progress {
                p.bump();
            }
            if did_send && pace > 0 {
                tokio::time::sleep(Duration::from_micros(pace)).await;
            }
        }

        for &(addr, effective_value) in &resolved {
            // Superseded mid-loop: stop — the successor snaps our remainder.
            if cancel.is_cancelled() {
                break;
            }
            let did_send = self
                .send_now(addr, effective_value, &mut sent, &mut skipped)
                .await;
            if did_send {
                self.automation_override.landed(addr, generation);
            }
            if let Some(p) = &self.recall_progress {
                p.bump();
            }
            if did_send && pace > 0 {
                tokio::time::sleep(Duration::from_micros(pace)).await;
            }
        }

        if let Some(p) = &self.recall_progress {
            p.finish();
        }

        let cancelled = cancel.is_cancelled();
        // Commit the palette record only for a completed recall; a cancelled
        // one clears it (its sends may be half-applied on the desk).
        self.finish_last_sent_palettes(epoch, cancel, next_palettes);
        if !cancelled {
            // Everything landed — nothing left for a successor to snap.
            self.automation_override.finish_plan(generation);
        }

        info!(sent, skipped, safed, cancelled, "Snapshot recall complete");
        RecallResult {
            parameters_sent: sent,
            parameters_skipped: skipped,
            cancelled,
        }
    }

    /// Send a parameter to the console.
    /// Returns `true` if the parameter was actually sent.
    /// When `undo_map` is provided, captures the live value before sending
    /// so the recall can be reverted.
    ///
    /// When `force` is false this skips parameters whose value already equals
    /// the live state mirror (a traffic optimisation). When `force` is true it
    /// always sends, regardless of the mirror — the mirror is only kept in
    /// sync by lossy UDP echoes, so trusting it for recall correctness can
    /// silently drop channels that genuinely need to move. Both recall and
    /// undo pass `force = true` for this reason.
    async fn send_if_changed(
        &self,
        state: &ConsoleState,
        addr: &ParameterAddress,
        value: &ParameterValue,
        sent: &mut usize,
        skipped: &mut usize,
        undo_map: Option<&mut HashMap<ParameterAddress, ParameterValue>>,
        force: bool,
    ) -> bool {
        // Check if the value differs from live state. Without `force`, an
        // unchanged value is skipped; with `force` we send anyway.
        let live_value = state.get(addr);
        if !force && live_value == Some(value) {
            *skipped += 1;
            debug!(%addr, "Recall skip: value unchanged");
            return false;
        }

        // Capture live value for undo before we change it
        if let (Some(undo), Some(live)) = (undo_map, live_value) {
            undo.insert(addr.clone(), live.clone());
        }

        // GP OSC first, iPad protocol as fallback
        match self.tx.send_parameter(addr, value).await {
            SendOutcome::SentGp => {
                debug!(%addr, %value, "Recall: sent parameter");
                *sent += 1;
                true
            }
            SendOutcome::SentPad => {
                debug!(%addr, %value, "Recall: sent via iPad protocol");
                *sent += 1;
                true
            }
            SendOutcome::GpSendFailed => {
                warn!(%addr, "Failed to send recall");
                *skipped += 1;
                false
            }
            SendOutcome::PadSendFailed => {
                warn!(%addr, "Failed to send iPad recall");
                *skipped += 1;
                false
            }
            SendOutcome::NoEncoding => {
                *skipped += 1;
                debug!(%addr, "Recall skip: no encoding available");
                false
            }
            SendOutcome::NoPadSender => {
                *skipped += 1;
                debug!(%addr, "Recall skip: iPad-only parameter (no iPad sender)");
                false
            }
            SendOutcome::NonFinite => {
                *skipped += 1;
                warn!(%addr, "Recall skip: non-finite value");
                false
            }
            SendOutcome::Offline => {
                *skipped += 1;
                debug!(%addr, "Recall skip: offline mode");
                false
            }
        }
    }

    /// Reload a palette's last-captured (stored) values onto its channel — the
    /// "Revert changes" action. Force-sends every stored parameter (ignoring the
    /// in-session working overlay, which the caller clears separately) so the
    /// desk returns to the captured state. Returns the number of params sent.
    pub async fn reload_palette(&self, palette: &ChannelPalette) -> usize {
        // Serialize behind the recall gate so a revert can't interleave with
        // a recall's send phase. No epoch claim — a revert is subordinate and
        // must not cancel a running recall; it just waits its turn.
        let _gate = self.recall_gate.clone().lock_owned().await;
        let mut sent = 0usize;
        let mut skipped = 0usize;
        for (path, value) in &palette.values {
            let addr = ParameterAddress {
                channel: palette.channel.clone(),
                parameter: path.clone(),
            };
            // Force-send with NO state lock held across the await — a revert
            // never trusts the lossy live mirror, and holding state.read()
            // across the send loop would reproduce the same reader-starvation
            // that froze the recall path during the desk's echo flood.
            self.send_now(&addr, value, &mut sent, &mut skipped).await;
        }
        info!(palette = %palette.name, sent, "Palette revert: reloaded stored values");
        sent
    }

    /// Put a palette on `channel`, which need not be the one it was captured
    /// from: the macro step "Recall Palette". Sends the values a cue linking
    /// it would, live tweaks included, except what the show's safe holds back
    /// and what this kind of channel doesn't have. Returns how many were sent
    /// and how many were left out.
    ///
    /// Like any macro step it takes the controls over from a running fade, but
    /// doesn't end the cue.
    pub async fn apply_palette_claimed(
        &self,
        turn: PaletteTurn,
        palette: &ChannelPalette,
        channel: &ChannelId,
    ) -> (usize, usize) {
        let _gate = turn.0.wait().await;
        let kinds = palette.kinds();
        // Earlier tweaks on these slots are gone from the desk. Left marked as
        // changed, they would have this palette's values absorbed into the one
        // the current snapshot links.
        let _suppressed = match &self.dirty_tracker {
            Some(dirty) => {
                let mut dirty = dirty.write().await;
                for kind in &kinds {
                    dirty.clear_channel_section(channel, kind.section());
                }
                Some(dirty.suppress())
            }
            None => None,
        };
        let safe = self.active_safe();
        let pace = self.pace_us.load(Ordering::Relaxed);
        let mut sent = 0usize;
        let mut skipped = 0usize;
        for (path, value) in palette.iter_effective() {
            let addr = ParameterAddress {
                channel: channel.clone(),
                parameter: path.clone(),
            };
            if !path.available_for_channel(channel)
                || safe.as_ref().is_some_and(|s| s.blocks(&addr))
            {
                skipped += 1;
                continue;
            }
            self.automation_override.release(&addr);
            if self.send_now(&addr, value, &mut sent, &mut skipped).await && pace > 0 {
                tokio::time::sleep(Duration::from_micros(pace)).await;
            }
        }
        // Whatever a cue put on these slots is no longer what the desk holds.
        self.slots_taken
            .lock()
            .unwrap()
            .extend(kinds.into_iter().map(|kind| (channel.clone(), kind)));
        info!(palette = %palette.name, %channel, sent, skipped, "Palette applied");
        (sent, skipped)
    }

    /// Put a copied aux mix on the desk: `writes` in order, as
    /// [`plan_paste`](crate::model::mix_clipboard::plan_paste) laid them out.
    /// Take the turn with [`Self::claim_palette`]: like a palette it waits
    /// for a running recall's sends and doesn't end the cue.
    ///
    /// What the show's safe holds is left alone. The values are the
    /// operator's, as if set by hand: they take a control over from a running
    /// fade, count as changed, and are not passed on to gangs. What the
    /// targets held becomes the Undo, labelled `label`, in place of the last
    /// recall's.
    pub async fn apply_mix_paste(
        &self,
        turn: PaletteTurn,
        writes: Vec<(ParameterAddress, ParameterValue)>,
        label: String,
    ) -> MixPasteResult {
        let mut result = MixPasteResult::default();
        // The mirror would show values the desk never got.
        if self.tx.is_offline() {
            result.offline = true;
            return result;
        }
        let _gate = turn.0.wait().await;
        let safe = self.active_safe();
        let pace = self.pace_us.load(Ordering::Relaxed);
        let mut previous_values = HashMap::new();
        let mut marks = Vec::new();
        for (addr, value) in &writes {
            if safe.as_ref().is_some_and(|s| s.blocks(addr)) {
                result.safed += 1;
                continue;
            }
            self.automation_override.release(addr);
            if !self.tx.send_parameter(addr, value).await.is_sent() {
                warn!(%addr, "Failed to send a pasted send");
                result.failed += 1;
                continue;
            }
            result.sent += 1;
            {
                // The desk doesn't echo what it is sent. Held while marking:
                // whoever reads the state then knows whose the value is.
                let mut state = self.state.write().await;
                let old = state.update(addr.clone(), value.clone());
                if old.as_ref() != Some(value)
                    && let Some(dirty) = &self.dirty_tracker
                {
                    let mut dirty = dirty.write().await;
                    if !dirty.is_dirty(&addr.channel, &addr.parameter) {
                        dirty.mark(addr);
                        if dirty.is_dirty(&addr.channel, &addr.parameter) {
                            marks.push(addr.clone());
                        }
                    }
                }
                match old {
                    // The first value is the one to go back to.
                    Some(old) => {
                        previous_values.entry(addr.clone()).or_insert(old);
                    }
                    None => result.not_undoable += 1,
                }
            }
            if pace > 0 {
                tokio::time::sleep(Duration::from_micros(pace)).await;
            }
        }
        // With nothing to put back, the undo of the recall before stands.
        if !previous_values.is_empty() {
            let previous_snapshot = match &self.cue_manager {
                Some(cues) => cues.read().await.last_recalled(),
                None => None,
            };
            *self.undo.write().await = Some(UndoState {
                previous_snapshot,
                previous_values,
                label,
                paste_marks: Some(marks),
            });
        }
        info!(?result, "Aux mix pasted");
        result
    }

    /// Whether Undo would take back a pasted aux mix, not a recall.
    pub fn undo_is_mix_paste(&self) -> bool {
        self.undo
            .try_read()
            .is_ok_and(|undo| undo.as_ref().is_some_and(|u| u.paste_marks.is_some()))
    }

    /// Take back the last pasted aux mix: send the targets' values from before
    /// it, and unmark what it marked as changed. `None` when the undo on offer
    /// is not a paste's, or nothing can reach the desk.
    ///
    /// Unlike the undo of a recall it leaves a running cue alone: a paste did
    /// not end one either, and a cue fired since has replaced this undo.
    pub async fn undo_mix_paste(&self) -> Option<RecallResult> {
        if self.tx.is_offline() || !self.undo_is_mix_paste() {
            return None;
        }
        let _gate = self.join_gate().wait().await;
        let undo = {
            let mut slot = self.undo.write().await;
            // A recall that went through the gate first has replaced it.
            if slot.as_ref().is_none_or(|u| u.paste_marks.is_none()) {
                return None;
            }
            slot.take()?
        };
        let suppressed = match &self.dirty_tracker {
            Some(dirty) => Some(dirty.write().await.suppress()),
            None => None,
        };
        let safe = self.active_safe();
        let pace = self.pace_us.load(Ordering::Relaxed);
        let mut sent = 0usize;
        let mut skipped = 0usize;
        // A send goes off before its level moves, and on after: the order of
        // the paste, which a map doesn't keep.
        let mut values: Vec<_> = undo.previous_values.iter().collect();
        values.sort_by_cached_key(|(addr, value)| {
            let rank = match (&addr.parameter, value) {
                (ParameterPath::SendEnabled(_), ParameterValue::Bool(false)) => 0,
                (ParameterPath::SendEnabled(_), _) => 2,
                _ => 1,
            };
            (rank, addr.to_string())
        });
        let mut restored = std::collections::HashSet::new();
        for (addr, value) in values {
            // Safed since the paste: it stays as it is now.
            if safe.as_ref().is_some_and(|s| s.blocks(addr)) {
                skipped += 1;
                continue;
            }
            self.automation_override.release(addr);
            if self.send_now(addr, value, &mut sent, &mut skipped).await {
                restored.insert(addr);
                if pace > 0 {
                    tokio::time::sleep(Duration::from_micros(pace)).await;
                }
            }
        }
        if let Some(dirty) = &self.dirty_tracker {
            let mut dirty = dirty.write().await;
            drop(suppressed);
            // What could not be put back is still a change.
            for addr in undo.paste_marks.iter().flatten() {
                if restored.contains(addr) {
                    dirty.unmark(addr);
                }
            }
        }
        info!(sent, skipped, "Undo of a pasted aux mix complete");
        Some(RecallResult {
            parameters_sent: sent,
            parameters_skipped: skipped,
            cancelled: false,
        })
    }

    /// Recall a cue — resolves effective scope and delegates to recall().
    ///
    /// When the effective scope carries per-category timing, continuous
    /// parameters are faded per category (see `recall_cue_timed`); otherwise
    /// the recall is instant.
    ///
    /// When `ignore_scope == true`, the scope filter is bypassed entirely
    /// (see `recall` for details). Only meaningful for `ApplyOnRecall`
    /// snapshots.
    pub async fn recall_cue(
        &self,
        cue: &Cue,
        snapshot: Option<&Snapshot>,
        palettes: &HashMap<Uuid, ChannelPalette>,
        ignore_scope: bool,
    ) -> RecallResult {
        let claim = self.claim_cue(cue, snapshot);
        self.recall_cue_claimed(claim, cue, snapshot, palettes, ignore_scope)
            .await
    }

    /// Take a cue's place in the order of GOs, ending the running recall
    /// ("latest cue wins"). Call it where the playhead moves, under the same
    /// lock, when the recall itself runs on a task of its own: two GOs close
    /// together could otherwise start in the wrong order, and leave the desk
    /// on the older cue.
    ///
    /// `None` for a cue that puts nothing on the desk, only external triggers.
    /// It leaves a running recall alone. It used to stop it half way.
    pub fn claim_cue(&self, cue: &Cue, snapshot: Option<&Snapshot>) -> Option<RecallClaim> {
        if snapshot.is_none() && !self.pushes_console_row(cue.console_snapshot) {
            return None;
        }
        Some(self.claim_recall())
    }

    /// [`Self::claim_cue`] for a cue the operator fired on the desk, which has
    /// loaded its memory already.
    pub fn claim_followed_cue(&self) -> RecallClaim {
        RecallClaim {
            desk_loaded: true,
            ..self.claim_recall()
        }
    }

    /// [`recall_cue`](Self::recall_cue) with the place taken beforehand.
    pub async fn recall_cue_claimed(
        &self,
        claim: Option<RecallClaim>,
        cue: &Cue,
        snapshot: Option<&Snapshot>,
        palettes: &HashMap<Uuid, ChannelPalette>,
        ignore_scope: bool,
    ) -> RecallResult {
        let Some(RecallClaim {
            epoch,
            cancel,
            gate,
            desk_loaded,
        }) = claim
        else {
            self.spawn_triggers(cue, snapshot);
            return RecallResult {
                parameters_sent: 0,
                parameters_skipped: 0,
                cancelled: false,
            };
        };
        // Serialize the bracket phase behind the gate. The recall before ends
        // within a tick, as the claim has cancelled it.
        let gate = gate.wait().await;
        if desk_loaded {
            self.automation_override.begin_recall();
            self.automation_override.discard_plan();
        }
        if cancel.is_cancelled() {
            // Superseded while queued (rapid GO-GO-GO): send nothing, but
            // contribute this cue's end-values to the successor's snap plan
            // so params only THIS cue touches still land ("as if played in
            // order"). Its console memory is left to the successor too, which
            // fires it unless it has one of its own.
            let memory = cue
                .console_snapshot
                .filter(|_| self.pushes_console_row(cue.console_snapshot));
            let mut own = Vec::new();
            if let Some(snap) = snapshot {
                let effective_scope = cue.scope_override.as_ref().unwrap_or(&snap.scope);
                own = crate::model::snapshot::resolve_recall_values(
                    snap,
                    effective_scope,
                    palettes,
                    ignore_scope,
                )
                .into_iter()
                .map(|(a, v)| (a, v.clone()))
                .collect();
                drop_safed(self.active_safe().as_deref(), &mut own);
            }
            self.automation_override
                .plan_unsent(memory, snapshot.map(|s| s.id), &own);
            // It may bring a palette over one an earlier cue left on the desk.
            self.clear_last_sent_palettes();
            debug!(
                epoch,
                cue_number = cue.cue_number,
                "Cue recall superseded while queued — merged into snap plan"
            );
            let result = RecallResult {
                parameters_sent: 0,
                parameters_skipped: 0,
                cancelled: true,
            };
            // External triggers still fire — the operator DID fire this cue,
            // and QLab/MIDI chases must not silently drop it.
            self.spawn_triggers(cue, snapshot);
            return result;
        }
        self.recall_in_flight.store(epoch, Ordering::Relaxed);
        self.spawn_triggers(cue, snapshot);

        // Save the operator's tweaks into the snapshot they were made on,
        // whatever this cue brings.
        self.auto_save_previous_snapshot(snapshot.map(|s| s.id))
            .await;

        // Phase C: bracket the start of the cue recall in dirty suppression,
        // so the console memory's echo flood and the recall's own writes
        // don't pollute the dirty tracker, which is cleared at its end.
        let guard = match &self.dirty_tracker {
            Some(dirty) => Some(dirty.write().await.suppress()),
            None => None,
        };
        let bracket = RecallBracket { guard, gate };
        if snapshot.is_none() || desk_loaded {
            self.forget_recalled().await;
        }
        self.fire_console_memory_if_needed(cue.console_snapshot, &cancel)
            .await;
        let result = match snapshot {
            Some(snap) => {
                self.recall_cue_inner(cue, snap, palettes, ignore_scope, epoch, &cancel, bracket)
                    .await
            }
            None => {
                let cancelled = cancel.is_cancelled();
                self.close_bracket(bracket, None).await;
                RecallResult {
                    parameters_sent: 0,
                    parameters_skipped: 0,
                    cancelled,
                }
            }
        };

        let _ =
            self.recall_in_flight
                .compare_exchange(epoch, 0, Ordering::Relaxed, Ordering::Relaxed);

        result
    }

    /// The desk is on a memory of its own now, with no app snapshot on top yet.
    /// No snapshot is current, so tweaks belong to none, also after an undo
    /// that takes a snapshot off that memory again. And there is nothing the
    /// app could undo.
    async fn forget_recalled(&self) {
        *self.undo.write().await = None;
        if let Some(cues) = &self.cue_manager {
            cues.write().await.restore_last_recalled(None);
        }
    }

    /// The operator loaded a memory on the desk that the app has a cue for,
    /// but no snapshot. End a running recall: its fades would go on over the
    /// new memory.
    ///
    /// `claim` comes from [`Self::claim_followed_cue`].
    pub async fn desk_took_over(&self, claim: RecallClaim) {
        let _gate = claim.gate.wait().await;
        self.automation_override.begin_recall();
        self.automation_override.discard_plan();
        if claim.cancel.is_cancelled() {
            return;
        }
        self.auto_save_previous_snapshot(None).await;
        self.forget_recalled().await;
        if let Some(dirty) = &self.dirty_tracker {
            dirty.write().await.clear();
        }
    }

    /// Fire the cue's external triggers (QLab / LiveProfessor / MIDI / Go.dot)
    /// on their own task, so they go out at GO time. They used to go after the
    /// recall returned, which for a timed cue is after its last fade: a 10 s
    /// fade sent QLab its GO 10 s late. Best-effort: a failed send is logged.
    fn spawn_triggers(&self, cue: &Cue, snapshot: Option<&Snapshot>) {
        if cue.triggers.is_empty() {
            return;
        }
        let Some(dispatcher) = self.trigger_dispatcher.clone() else {
            return;
        };
        let triggers = cue.triggers.clone();
        // "This snapshot's cue" for the Go.dot triggers: the snapshot as it
        // was read for this recall.
        let godot_cue_id = snapshot.and_then(|s| s.godot_cue_id.clone());
        tokio::spawn(async move {
            dispatcher
                .fire_for(&triggers, godot_cue_id.as_deref())
                .await;
        });
    }

    #[allow(clippy::too_many_arguments)]
    async fn recall_cue_inner(
        &self,
        cue: &Cue,
        snapshot: &Snapshot,
        palettes: &HashMap<Uuid, ChannelPalette>,
        ignore_scope: bool,
        epoch: u64,
        cancel: &CancellationToken,
        bracket: RecallBracket,
    ) -> RecallResult {
        let effective_scope = cue.scope_override.as_ref().unwrap_or(&snapshot.scope);
        info!(
            cue_number = cue.cue_number,
            cue_name = %cue.name,
            snapshot_name = %snapshot.name,
            ignore_scope,
            "Recalling cue"
        );

        // Per-category timed recall: if the scope has any category timings,
        // use the orchestrated path with mute ordering and per-group fades.
        // It drops the gate itself once its fade tasks are spawned.
        if effective_scope.has_any_category_timing() {
            return self
                .recall_cue_timed(
                    snapshot,
                    effective_scope,
                    palettes,
                    ignore_scope,
                    epoch,
                    cancel,
                    bracket,
                )
                .await;
        }

        // Otherwise an instant recall. Fades live in the scope's per-category
        // timing (see `recall_cue_timed`), not on the cue itself, so there is
        // no single-fade path. A prior cue's fades were already cancelled by
        // `begin_recall_epoch` ("latest cue wins"). The gate stays held for
        // the whole instant send loop (it IS the bracket phase), then drops.
        let result = self
            .recall_inner(
                snapshot,
                effective_scope,
                palettes,
                ignore_scope,
                epoch,
                cancel,
            )
            .await;
        let recalled = (!result.cancelled).then_some(snapshot.id);
        self.close_bracket(bracket, recalled).await;
        result
    }

    /// Per-category timed recall with mute ordering and send enable ordering.
    ///
    /// Groups resolved parameters by `(ChannelId, TimingCategory)`, applies
    /// per-group pre-wait and fade, and enforces:
    /// - Mute ON before non-mute params, mute OFF after all others complete
    /// - Send disable before level change, send enable after level change (per-send)
    /// - Discrete params in fade categories sent after pre-wait, before fade starts
    #[allow(clippy::too_many_arguments)]
    async fn recall_cue_timed(
        &self,
        snapshot: &Snapshot,
        effective_scope: &ScopeTemplate,
        palettes: &HashMap<Uuid, ChannelPalette>,
        ignore_scope: bool,
        epoch: u64,
        cancel: &CancellationToken,
        bracket: RecallBracket,
    ) -> RecallResult {
        use tokio::time::{Duration, sleep};

        // A prior recall's fades/pre-waits were already cancelled by
        // `begin_recall_epoch` — every spawned task below takes a child of
        // OUR root token, so the NEXT recall kills them the same way.

        // Begin a fresh live-override generation: clears any prior cue's
        // automation entries so overrides can't leak across cues. `gen_id` stamps
        // every register/note_sent below.
        let registry = Some(self.automation_override.clone());
        let gen_id = self.automation_override.begin_recall();

        // Fade START VALUES must be reliable, so read the live mirror with a
        // real (blocking) read — a `try_read` miss would yield `None` start
        // values, which silently demotes a fade to a discrete jump (the
        // "jumps after the pre-wait" / inconsistent-fade bug). This read is held
        // only across the in-memory diff/group build below and is DROPPED before
        // any send/fade is spawned (line `drop(state)`), so it can't starve the
        // inbound flood the way holding it across the send loop would.
        // Look-ahead fast path (see `recall_inner`): a pre-resolved
        // (snapshot, scope) entry skips both resolve passes. The live
        // diff/grouping below — start values, undo — stays at recall time.
        let cached = self
            .recall_cache
            .as_ref()
            .and_then(|c| c.get_valid(snapshot, effective_scope));
        debug!(cache_hit = cached.is_some(), snapshot = %snapshot.name, "Timed recall: resolution source");

        let state = Some(self.state.read().await);

        // Step 1: Resolve all values with palette overrides
        let fallback: Vec<(ParameterAddress, &ParameterValue)>;
        let (all_len, mut resolved): (usize, Vec<(&ParameterAddress, &ParameterValue)>) =
            match &cached {
                Some(c) => {
                    let src = if ignore_scope { &c.all } else { &c.scoped };
                    (c.all.len(), src.iter().map(|(a, v)| (a, v)).collect())
                }
                None => {
                    let all_len = crate::model::snapshot::resolve_recall_values(
                        snapshot,
                        effective_scope,
                        palettes,
                        true,
                    )
                    .len();
                    fallback = crate::model::snapshot::resolve_recall_values(
                        snapshot,
                        effective_scope,
                        palettes,
                        ignore_scope,
                    );
                    (all_len, fallback.iter().map(|(a, v)| (a, *v)).collect())
                }
            };
        // Skip re-sending linked palettes already on the desk unchanged. Filtered
        // here (before grouping) so the `total_skipped = all_len - resolved.len()`
        // accounting below counts them as skipped. The refreshed record is
        // committed only after the fades complete — see the tail of this fn.
        // Then drop what the show's safe holds back, so a safed parameter is
        // neither grouped, captured for undo nor sent.
        let safe = self.active_safe();
        let (next_palettes, safed) = self.screen_resolved(
            snapshot,
            palettes,
            ignore_scope,
            safe.as_deref(),
            &mut resolved,
        );

        // Snap-through handoff: register this recall's end-state as the
        // current plan; collect the superseded predecessor's leftover
        // end-values (minus everything we re-assert — redundancy elision) to
        // send as instant snaps before our own groups start.
        let own_plan: Vec<(ParameterAddress, ParameterValue)> = resolved
            .iter()
            .map(|&(a, v)| (a.clone(), v.clone()))
            .collect();
        let inherited = self
            .automation_override
            .plan_recall(gen_id, Some(snapshot.id), &own_plan);
        let mut snap_set = inherited.rest;
        // The predecessor planned these before this recall read the safe.
        drop_safed(safe.as_deref(), &mut snap_set);

        // Step 2: Diff against live state and group by (channel, category)
        //
        // For each changed param, classify into:
        // - (channel, Some(category)): has timing
        // - (channel, None): uncategorized, instant
        struct ParamChange {
            addr: ParameterAddress,
            value: ParameterValue,
            start_value: Option<ParameterValue>,
        }

        // Keyed by (ChannelId, Option<TimingCategory>)
        let mut groups: HashMap<(ChannelId, Option<TimingCategory>), Vec<ParamChange>> =
            HashMap::new();
        let mut total_skipped = 0usize;
        let mut undo_map: HashMap<ParameterAddress, ParameterValue> = HashMap::new();

        for &(addr, effective_value) in &resolved {
            let live_value = state.as_ref().and_then(|s| s.get(addr));
            // Force: do not skip params that merely match the (lossy) live
            // mirror. A param already at target simply fades target→target.
            // Capture live value for undo
            if let Some(live) = live_value {
                undo_map.insert(addr.clone(), live.clone());
            }
            let cat = TimingCategory::from_parameter_path(&addr.parameter);
            groups
                .entry((addr.channel.clone(), cat))
                .or_default()
                .push(ParamChange {
                    addr: addr.clone(),
                    value: (*effective_value).clone(),
                    start_value: live_value.cloned(),
                });
        }

        // Count scope-filtered params as skipped (for RecallResult compatibility)
        total_skipped += all_len - resolved.len();

        drop(state);

        // Snap-through: land the superseded recall's remaining end-values
        // first (instant, no fades, paced) so the desk ends up as if the
        // cues had played in order. Runs under the gate + suppression
        // bracket, before any of our own groups start.
        let mut total_sent = 0usize;
        if !resolved.is_empty() && !cancel.is_cancelled() {
            self.offer_undo(snapshot, undo_map, inherited.replaced, inherited.snapshot)
                .await;
        }
        self.send_leftovers(
            &snap_set,
            gen_id,
            cancel,
            &mut total_sent,
            &mut total_skipped,
        )
        .await;

        // Step 3: For each channel, determine mute direction
        let mut mute_directions: HashMap<ChannelId, bool> = HashMap::new(); // true=ON, false=OFF
        for ((channel, cat), changes) in &groups {
            if *cat == Some(TimingCategory::Mute) {
                if let Some(change) = changes.first() {
                    let going_on = match change.value {
                        ParameterValue::Bool(b) => b,
                        ParameterValue::Int(i) => i != 0,
                        ParameterValue::Float(f) => f != 0.0,
                        _ => false,
                    };
                    mute_directions.insert(channel.clone(), going_on);
                }
            }
        }

        // Step 4: Build execution plan — spawn concurrent tasks per channel
        //
        // For each channel:
        //   - If mute going ON:  send mute → then start all non-mute groups
        //   - If mute going OFF: start all non-mute groups → wait → send mute
        //   - Otherwise:         start all groups concurrently

        let tx = self.tx.clone();
        let pace = self.pace_us.load(Ordering::Relaxed);

        // Collect all spawned handles for tracking
        let mut all_handles: Vec<tokio::task::JoinHandle<usize>> = Vec::new();

        // Largest pre_wait+fade across every channel/group — the span the timed
        // progress bar fills over. Accumulated as each channel is registered.
        let mut max_span = Duration::ZERO;

        // Group the groups by channel for mute ordering
        let mut by_channel: HashMap<ChannelId, Vec<(Option<TimingCategory>, Vec<ParamChange>)>> =
            HashMap::new();
        for ((channel, cat), changes) in groups {
            by_channel.entry(channel).or_default().push((cat, changes));
        }

        for (channel, channel_groups) in by_channel {
            let mute_dir: Option<bool> = mute_directions.get(&channel).copied();
            let scope_ref = effective_scope;

            // Separate mute group from non-mute groups
            let mut mute_change: Option<ParamChange> = None;
            let mut non_mute_groups: Vec<(Option<TimingCategory>, Vec<ParamChange>)> = Vec::new();

            for (cat, mut changes) in channel_groups {
                if cat == Some(TimingCategory::Mute) {
                    mute_change = changes.pop();
                } else {
                    non_mute_groups.push((cat, changes));
                }
            }

            let mute_timing = scope_ref.timing_for(&channel, TimingCategory::Mute);

            // Build the per-group execution closures
            let mut group_tasks: Vec<(
                Option<TimingCategory>,
                Duration, // pre_wait
                Duration, // fade_time
                Vec<ParamChange>,
            )> = Vec::new();

            for (cat, changes) in non_mute_groups {
                let timing = cat
                    .map(|c| scope_ref.timing_for(&channel, c))
                    .unwrap_or_default();
                let pre_wait = timing.pre_wait();
                let fade_time = if cat.map(|c| c.supports_fade()).unwrap_or(false) {
                    timing.fade_time()
                } else {
                    Duration::ZERO
                };
                group_tasks.push((cat, pre_wait, fade_time, changes));
            }

            // Register every address this channel will automate BEFORE spawning,
            // so an operator move arriving during a pre-wait or fade cancels
            // exactly that `(channel, parameter)` and nothing else. The span
            // (pre_wait + fade) is what the progress countdown reads back as the
            // live max(pre_wait + fade). `max_span` is tracked even without a
            // registry so the timed progress bar still spans the right window.
            let mute_span = mute_timing.pre_wait();
            if mute_change.is_some() {
                max_span = max_span.max(mute_span);
            }
            for (_cat, pre_wait, fade_time, _changes) in &group_tasks {
                max_span = max_span.max(*pre_wait + *fade_time);
            }
            if let Some(r) = &registry {
                if let Some(mc) = &mute_change {
                    r.register(&mc.addr, gen_id, mute_span);
                }
                for (_cat, pre_wait, fade_time, changes) in &group_tasks {
                    let span = *pre_wait + *fade_time;
                    for ch in changes {
                        r.register(&ch.addr, gen_id, span);
                    }
                }
            }

            // Clone the console write path for spawned tasks
            let tx_for_channel = tx.clone();
            let reg = registry.clone();
            // Shared live mirror, so each group can re-read the fader's CURRENT
            // position at fade-start (after its pre-wait) instead of using the
            // value captured at recall time — see exec_group's re-read below.
            let state_for_channel = self.state.clone();
            // This recall's root token — a newer recall cancels it and every
            // pre-wait/send/fade below stops within one tick.
            let cancel_for_channel = cancel.clone();

            // Spawn the channel's execution
            let handle = tokio::spawn(async move {
                let cancel = cancel_for_channel;
                let mut sent = 0usize;

                // Helper to send one param
                #[allow(clippy::too_many_arguments)]
                async fn send_one(
                    tx: &ConsoleTx,
                    state: &Arc<RwLock<ConsoleState>>,
                    addr: &ParameterAddress,
                    value: &ParameterValue,
                    reg: &Option<AutomationOverride>,
                    gen_id: u64,
                    cancel: &tokio_util::sync::CancellationToken,
                ) -> bool {
                    // Superseded recall ("latest cue wins"): stop sending —
                    // the successor snaps our remaining end-values itself.
                    if cancel.is_cancelled() {
                        return false;
                    }
                    // Operator override: if the operator grabbed this param
                    // (e.g. during its pre-wait), it's no longer registered —
                    // don't clobber the hands-on value. Generation-aware so a
                    // newer recall re-registering it doesn't revive our send.
                    if let Some(r) = reg {
                        if !r.is_active_for(addr, gen_id) {
                            return false;
                        }
                    }
                    let ok = tx.send_parameter(addr, value).await.is_sent();
                    if ok {
                        if let Some(r) = reg {
                            r.note_sent(addr, value, gen_id);
                            r.landed(addr, gen_id);
                        }
                        // Optimistically reflect our own send into the mirror so
                        // the next recall/fade reads the value we set (the desk
                        // doesn't echo OSC-set values back).
                        state.write().await.update(addr.clone(), value.clone());
                    }
                    ok
                }

                // Execute a single timing group
                #[allow(clippy::too_many_arguments)]
                async fn exec_group(
                    tx: &ConsoleTx,
                    state: &Arc<RwLock<ConsoleState>>,
                    pre_wait: Duration,
                    fade_time: Duration,
                    changes: Vec<ParamChange>,
                    pace_us: u64,
                    reg: &Option<AutomationOverride>,
                    gen_id: u64,
                    cancel: &tokio_util::sync::CancellationToken,
                ) -> usize {
                    let mut sent = 0usize;

                    // Cancellable pre-wait: abort our upcoming send/fade for any
                    // param the operator grabs during the wait; the rest still
                    // run. Also cut short when this recall is superseded.
                    let addrs: Vec<ParameterAddress> =
                        changes.iter().map(|c| c.addr.clone()).collect();
                    cancellable_pre_wait(pre_wait, &addrs, reg, gen_id, cancel).await;
                    if cancel.is_cancelled() {
                        return sent;
                    }

                    // Separate discrete from continuous
                    let mut discrete = Vec::new();
                    let mut continuous_targets = Vec::new();

                    for change in changes {
                        // Re-read the live mirror NOW (after the pre-wait) so the
                        // fade starts from the fader's CURRENT position, not the
                        // value captured at recall time (pre_wait seconds ago) — a
                        // stale or moved-during-wait start makes the desk snap there
                        // before fading ("jump then fade"). Brief read lock, dropped
                        // immediately, never held across a send/await.
                        let fresh = {
                            let s = state.read().await;
                            s.get(&change.addr).cloned()
                        };
                        // `effective_fade_start` prefers the fresh live value, falls
                        // back to the recall-time capture, then (fader-family only)
                        // to −inf so the param fades IN from silence instead of
                        // jumping (a discrete send). Non-fader misses stay None and
                        // fall through to `discrete`.
                        let start = effective_fade_start(
                            &fresh.or_else(|| change.start_value.clone()),
                            &change.addr.parameter,
                        );
                        if let Some(start_value) = start
                            && change.addr.parameter.is_continuous()
                            && !fade_time.is_zero()
                        {
                            continuous_targets.push(FadeTarget {
                                address: change.addr,
                                start_value,
                                end_value: change.value,
                            });
                        } else {
                            discrete.push(change);
                        }
                    }

                    // Send discrete params first (with pacing)
                    for d in &discrete {
                        if cancel.is_cancelled() {
                            return sent;
                        }
                        if send_one(tx, state, &d.addr, &d.value, reg, gen_id, cancel).await {
                            sent += 1;
                            if pace_us > 0 {
                                sleep(Duration::from_micros(pace_us)).await;
                            }
                        }
                    }

                    // Fade continuous params. The fade takes a CHILD of this
                    // recall's root token — when a newer recall cancels the
                    // root ("latest cue wins"), the fade dies within one tick
                    // instead of ramping stale values for its full duration.
                    // (This used to be a fresh local token nobody could ever
                    // cancel — the primary palette-bleed mechanism.)
                    if !continuous_targets.is_empty() {
                        let result = crate::console::fade_engine::run_fade_inline(
                            fade_time.as_secs_f32(),
                            continuous_targets,
                            tx.clone(),
                            cancel.child_token(),
                            reg.clone(),
                            gen_id,
                            Some(state.clone()),
                        )
                        .await;
                        sent += result.total_steps_sent;
                    }

                    sent
                }

                // Execute a Sends group with per-send enable/disable ordering.
                #[allow(clippy::too_many_arguments)]
                async fn exec_sends_group(
                    tx: &ConsoleTx,
                    state: &Arc<RwLock<ConsoleState>>,
                    pre_wait: Duration,
                    fade_time: Duration,
                    changes: Vec<ParamChange>,
                    pace_us: u64,
                    reg: &Option<AutomationOverride>,
                    gen_id: u64,
                    cancel: &tokio_util::sync::CancellationToken,
                ) -> usize {
                    let mut sent = 0usize;

                    // Cancellable pre-wait (see exec_group): a grabbed send drops
                    // out; the inner exec_group calls below pass Duration::ZERO so
                    // there is no second pre-wait.
                    let addrs: Vec<ParameterAddress> =
                        changes.iter().map(|c| c.addr.clone()).collect();
                    cancellable_pre_wait(pre_wait, &addrs, reg, gen_id, cancel).await;
                    if cancel.is_cancelled() {
                        return sent;
                    }

                    // Sub-group by send index
                    let mut by_send: HashMap<u16, Vec<ParamChange>> = HashMap::new();
                    let mut non_send_changes: Vec<ParamChange> = Vec::new();

                    for change in changes {
                        match &change.addr.parameter {
                            ParameterPath::SendEnabled(n)
                            | ParameterPath::SendLevel(n)
                            | ParameterPath::SendPan(n) => {
                                by_send.entry(*n).or_default().push(change);
                            }
                            _ => non_send_changes.push(change),
                        }
                    }

                    // Handle non-send params (shouldn't happen but be safe)
                    for c in &non_send_changes {
                        if send_one(tx, state, &c.addr, &c.value, reg, gen_id, cancel).await {
                            sent += 1;
                            if pace_us > 0 {
                                sleep(Duration::from_micros(pace_us)).await;
                            }
                        }
                    }

                    // Handle each send with ordering
                    let mut per_send_handles = Vec::new();
                    for (_send_idx, send_changes) in by_send {
                        let tx = tx.clone();
                        let st = state.clone();
                        let ft = fade_time;
                        let pu = pace_us;
                        let r = reg.clone();
                        let g = gen_id;
                        let cancel = cancel.clone();
                        per_send_handles.push(tokio::spawn(async move {
                            let mut sent = 0usize;

                            // Separate enable from level/pan
                            let mut enable_change: Option<ParamChange> = None;
                            let mut level_pan: Vec<ParamChange> = Vec::new();

                            for c in send_changes {
                                if matches!(c.addr.parameter, ParameterPath::SendEnabled(_)) {
                                    enable_change = Some(c);
                                } else {
                                    level_pan.push(c);
                                }
                            }

                            // Determine enable direction
                            let enabling = enable_change.as_ref().map(|c| match c.value {
                                ParameterValue::Bool(b) => b,
                                ParameterValue::Int(i) => i != 0,
                                ParameterValue::Float(f) => f != 0.0,
                                _ => false,
                            });

                            match enabling {
                                Some(true) => {
                                    // Enable ON: fade level/pan first, then enable
                                    sent += exec_group(
                                        &tx,
                                        &st,
                                        Duration::ZERO,
                                        ft,
                                        level_pan,
                                        pu,
                                        &r,
                                        g,
                                        &cancel,
                                    )
                                    .await;
                                    if let Some(ec) = &enable_change {
                                        if send_one(&tx, &st, &ec.addr, &ec.value, &r, g, &cancel)
                                            .await
                                        {
                                            sent += 1;
                                        }
                                    }
                                }
                                Some(false) => {
                                    // Enable OFF: disable first, then fade level/pan
                                    if let Some(ec) = &enable_change {
                                        if send_one(&tx, &st, &ec.addr, &ec.value, &r, g, &cancel)
                                            .await
                                        {
                                            sent += 1;
                                        }
                                    }
                                    sent += exec_group(
                                        &tx,
                                        &st,
                                        Duration::ZERO,
                                        ft,
                                        level_pan,
                                        pu,
                                        &r,
                                        g,
                                        &cancel,
                                    )
                                    .await;
                                }
                                None => {
                                    // No enable change — just fade level/pan
                                    sent += exec_group(
                                        &tx,
                                        &st,
                                        Duration::ZERO,
                                        ft,
                                        level_pan,
                                        pu,
                                        &r,
                                        g,
                                        &cancel,
                                    )
                                    .await;
                                }
                            }

                            sent
                        }));
                    }

                    for h in per_send_handles {
                        if let Ok(n) = h.await {
                            sent += n;
                        }
                    }

                    sent
                }

                // ── Mute ordering ──
                match mute_dir {
                    Some(true) => {
                        // Mute ON: send mute first, then start everything else
                        let mute_addrs: Vec<ParameterAddress> =
                            mute_change.iter().map(|mc| mc.addr.clone()).collect();
                        cancellable_pre_wait(
                            mute_timing.pre_wait(),
                            &mute_addrs,
                            &reg,
                            gen_id,
                            &cancel,
                        )
                        .await;
                        if let Some(mc) = &mute_change {
                            if send_one(
                                &tx_for_channel,
                                &state_for_channel,
                                &mc.addr,
                                &mc.value,
                                &reg,
                                gen_id,
                                &cancel,
                            )
                            .await
                            {
                                sent += 1;
                            }
                        }
                        // Now run all non-mute groups concurrently
                        let mut handles = Vec::new();
                        for (cat, pre_wait, fade_time, changes) in group_tasks {
                            let tx = tx_for_channel.clone();
                            let st = state_for_channel.clone();
                            let pu = pace;
                            let r = reg.clone();
                            let g = gen_id;
                            let c = cancel.clone();
                            if cat == Some(TimingCategory::Sends) {
                                handles.push(tokio::spawn(async move {
                                    exec_sends_group(
                                        &tx, &st, pre_wait, fade_time, changes, pu, &r, g, &c,
                                    )
                                    .await
                                }));
                            } else {
                                handles.push(tokio::spawn(async move {
                                    exec_group(
                                        &tx, &st, pre_wait, fade_time, changes, pu, &r, g, &c,
                                    )
                                    .await
                                }));
                            }
                        }
                        for h in handles {
                            if let Ok(n) = h.await {
                                sent += n;
                            }
                        }
                    }
                    Some(false) => {
                        // Mute OFF: run all non-mute groups, wait, then unmute
                        let mut handles = Vec::new();
                        for (cat, pre_wait, fade_time, changes) in group_tasks {
                            let tx = tx_for_channel.clone();
                            let st = state_for_channel.clone();
                            let pu = pace;
                            let r = reg.clone();
                            let g = gen_id;
                            let c = cancel.clone();
                            if cat == Some(TimingCategory::Sends) {
                                handles.push(tokio::spawn(async move {
                                    exec_sends_group(
                                        &tx, &st, pre_wait, fade_time, changes, pu, &r, g, &c,
                                    )
                                    .await
                                }));
                            } else {
                                handles.push(tokio::spawn(async move {
                                    exec_group(
                                        &tx, &st, pre_wait, fade_time, changes, pu, &r, g, &c,
                                    )
                                    .await
                                }));
                            }
                        }
                        for h in handles {
                            if let Ok(n) = h.await {
                                sent += n;
                            }
                        }
                        // All non-mute complete, now unmute. Skipped when the
                        // recall was superseded mid-flight: un-muting now would
                        // fight the successor (its plan carries our mute's
                        // end-value, so nothing is lost).
                        if !cancel.is_cancelled() {
                            let mute_addrs: Vec<ParameterAddress> =
                                mute_change.iter().map(|mc| mc.addr.clone()).collect();
                            cancellable_pre_wait(
                                mute_timing.pre_wait(),
                                &mute_addrs,
                                &reg,
                                gen_id,
                                &cancel,
                            )
                            .await;
                            if let Some(mc) = &mute_change {
                                if send_one(
                                    &tx_for_channel,
                                    &state_for_channel,
                                    &mc.addr,
                                    &mc.value,
                                    &reg,
                                    gen_id,
                                    &cancel,
                                )
                                .await
                                {
                                    sent += 1;
                                }
                            }
                        }
                    }
                    None => {
                        // No mute change — all groups run concurrently
                        let mut handles = Vec::new();
                        for (cat, pre_wait, fade_time, changes) in group_tasks {
                            let tx = tx_for_channel.clone();
                            let st = state_for_channel.clone();
                            let pu = pace;
                            let r = reg.clone();
                            let g = gen_id;
                            let c = cancel.clone();
                            if cat == Some(TimingCategory::Sends) {
                                handles.push(tokio::spawn(async move {
                                    exec_sends_group(
                                        &tx, &st, pre_wait, fade_time, changes, pu, &r, g, &c,
                                    )
                                    .await
                                }));
                            } else {
                                handles.push(tokio::spawn(async move {
                                    exec_group(
                                        &tx, &st, pre_wait, fade_time, changes, pu, &r, g, &c,
                                    )
                                    .await
                                }));
                            }
                        }
                        for h in handles {
                            if let Ok(n) = h.await {
                                sent += n;
                            }
                        }
                    }
                }

                sent
            });

            all_handles.push(handle);
        }

        // Drive the outbound (blue) progress bar as a time countdown over the
        // recall's max(pre_wait + fade). A lightweight driver task tracks the
        // live max remaining from the override registry, so an operator move
        // that drops a long fade pulls the bar in toward the new, nearer finish.
        // Stops as soon as a newer recall supersedes this generation or the
        // registry drains (or, with no registry, after the fixed span elapses).
        if !max_span.is_zero()
            && let Some(progress) = self.recall_progress.clone()
        {
            let progress_gen = progress.begin_timed(max_span);
            let registry_for_driver = registry.clone();
            tokio::spawn(async move {
                loop {
                    sleep(Duration::from_millis(80)).await;
                    // A newer recall bumped the generation — abandon this bar.
                    if progress.generation() != progress_gen {
                        return;
                    }
                    match &registry_for_driver {
                        Some(r) => match r.max_remaining() {
                            Some(rem) if !rem.is_zero() => progress.set_span_end(rem),
                            // Registry drained: everything finished or was taken.
                            _ => break,
                        },
                        // No registry to follow: hold the fixed span and let the
                        // bar reach its end on its own.
                        None => {
                            if progress.snapshot().time_fraction() >= 1.0 {
                                break;
                            }
                        }
                    }
                }
                if progress.generation() == progress_gen {
                    progress.finish();
                }
            });
        }

        // Spawn phase done: everything below is just waiting on fades.
        // Release the gate so the NEXT GO can start its bracket immediately
        // (it cancels our root token first, so our tasks exit within a
        // tick). Holding the gate here would make a GO during a 10 s fade
        // wait the full 10 s. A recall superseded by now leaves the snapshot
        // pointer to its successor.
        let recalled = (!cancel.is_cancelled()).then_some(snapshot.id);
        self.close_bracket(bracket, recalled).await;

        // Wait for all channels to complete
        for h in all_handles {
            if let Ok(n) = h.await {
                total_sent += n;
            }
        }

        let cancelled = cancel.is_cancelled();
        // Commit the palette record only for a completed recall; a cancelled
        // one clears it (its palette sends may be half-applied on the desk).
        self.finish_last_sent_palettes(epoch, cancel, next_palettes);
        if !cancelled {
            // Everything landed — nothing left for a successor to snap.
            self.automation_override.finish_plan(gen_id);
        }

        info!(
            total_sent,
            total_skipped, safed, cancelled, "Timed recall complete"
        );
        RecallResult {
            parameters_sent: total_sent,
            parameters_skipped: total_skipped,
            cancelled,
        }
    }

    /// Forget the last recall's undo. After Open or New it would put the desk
    /// back as it was before a cue of the previous show (audit M4). A cue that
    /// is still fading goes on to its end, but a cue of the new show doesn't
    /// complete it.
    pub async fn clear_undo(&self) {
        *self.undo.write().await = None;
        self.automation_override.discard_plan();
    }

    /// Undo the last recall: cancel any active fades and send the pre-recall
    /// values back to the console. Consumes the undo state (can't undo an undo).
    pub async fn undo_recall(&self) -> Option<RecallResult> {
        // Nothing would reach the desk, and the undo would be used up.
        if self.tx.is_offline() {
            return None;
        }
        // Nor may it end a running cue when there is nothing to undo.
        if self.undo.read().await.is_none() {
            return None;
        }
        // A pasted aux mix is taken back without ending the cue.
        if self.undo_is_mix_paste() {
            return self.undo_mix_paste().await;
        }
        // Latest-wins, undo included: cancel any in-flight recall (its fades
        // die within a tick) and serialize behind the gate like a recall.
        let RecallClaim { cancel, gate, .. } = self.claim_recall();
        let gate = gate.wait().await;
        if cancel.is_cancelled() {
            // A recall raced in after this undo — the operator's newest
            // intent wins; leave the undo state for a later attempt.
            return None;
        }

        // Undo REVERTS — it must not complete the recall it undoes. But what
        // that one was still sending for the cue before stays owed. Beginning
        // a new generation ends the last steps of its fades.
        let generation = self.automation_override.begin_recall();
        let inherited = self.automation_override.undo_plan();

        // Consume undo state
        let mut undo = self.undo.write().await.take()?;
        for (addr, value) in inherited {
            undo.previous_values.entry(addr).or_insert(value);
        }
        // A plan like a recall's, so that a GO cutting this short completes it.
        let plan: Vec<_> = undo.previous_values.clone().into_iter().collect();
        self.automation_override
            .plan_recall(generation, undo.previous_snapshot, &plan);
        self.wait_for_memory(&cancel).await;

        // Undo restores arbitrary pre-recall values, so the desk no longer
        // matches any palette we tracked — force palettes to re-send next recall.
        self.clear_last_sent_palettes();

        let result = self
            .with_dirty_suppression(async {
                let mut sent = 0usize;
                let mut skipped = 0usize;
                let pace = self.pace_us.load(Ordering::Relaxed);
                // A parameter safed since the recall stays as it is now.
                let safe = self.active_safe();

                for (addr, value) in &undo.previous_values {
                    if cancel.is_cancelled() {
                        break;
                    }
                    if safe.as_ref().is_some_and(|s| s.blocks(addr)) {
                        skipped += 1;
                        continue;
                    }
                    // Force-send (no live read): like recall, undo must not trust
                    // the lossy live mirror. `send_now` sends unconditionally, so
                    // we hold no state lock across the loop — avoiding the same
                    // reader-starvation that froze the App→Console path.
                    let did_send = self.send_now(addr, value, &mut sent, &mut skipped).await;
                    if did_send {
                        self.automation_override.landed(addr, generation);
                    }
                    if did_send && pace > 0 {
                        tokio::time::sleep(Duration::from_micros(pace)).await;
                    }
                }
                if !cancel.is_cancelled() {
                    self.automation_override.finish_plan(generation);
                }

                // Tweaks made from here on belong to that snapshot again.
                if let Some(cues) = &self.cue_manager {
                    cues.write()
                        .await
                        .restore_last_recalled(undo.previous_snapshot);
                }
                RecallResult {
                    parameters_sent: sent,
                    parameters_skipped: skipped,
                    cancelled: cancel.is_cancelled(),
                }
            })
            .await;

        drop(gate);
        info!(sent = result.parameters_sent, "Undo recall complete");
        Some(result)
    }

    /// Whether an undo state is available (for UI button enablement).
    pub fn has_undo(&self) -> bool {
        self.undo.try_read().map(|g| g.is_some()).unwrap_or(false)
    }

    /// Label for the undo button (e.g. "Undo 'MySnapshot'").
    pub fn undo_label(&self) -> Option<String> {
        self.undo.try_read().ok()?.as_ref().map(|u| u.label.clone())
    }

    /// Send a parameter immediately (no state comparison — already checked).
    /// Returns `true` if the parameter was actually sent.
    async fn send_now(
        &self,
        addr: &ParameterAddress,
        value: &ParameterValue,
        sent: &mut usize,
        skipped: &mut usize,
    ) -> bool {
        // Optimistically reflect our own send into the mirror on success — the
        // desk doesn't echo OSC-set values back, so without this the mirror goes
        // stale and a later fade would start from a stale value.
        match self.tx.send_parameter(addr, value).await {
            SendOutcome::SentGp => {
                debug!(%addr, %value, "Recall: sent discrete param");
                *sent += 1;
                self.state.write().await.update(addr.clone(), value.clone());
                true
            }
            SendOutcome::SentPad => {
                debug!(%addr, %value, "Recall: sent discrete via iPad");
                *sent += 1;
                self.state.write().await.update(addr.clone(), value.clone());
                true
            }
            SendOutcome::GpSendFailed => {
                warn!(%addr, "Failed to send recall");
                *skipped += 1;
                false
            }
            SendOutcome::PadSendFailed => {
                warn!(%addr, "Failed to send iPad recall");
                *skipped += 1;
                false
            }
            SendOutcome::NoEncoding
            | SendOutcome::NoPadSender
            | SendOutcome::NonFinite
            | SendOutcome::Offline => {
                *skipped += 1;
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::channel::ChannelId;
    use crate::model::config::ConsoleConfig;
    use crate::model::parameter::{PaletteKind, ParameterPath, ParameterSection};
    use crate::model::snapshot::{
        ChannelScope, CueList, ScopeTemplate, Snapshot, SnapshotData, SnapshotKind,
    };
    use crate::osc::client::OscClient;
    use std::collections::HashSet;
    use std::net::SocketAddr;

    async fn setup_test() -> (SnapshotEngine, Arc<RwLock<ConsoleState>>) {
        let local: SocketAddr = "127.0.0.1:0".parse().unwrap();
        // Port 1 (any non-zero) — Linux's sendto rejects port 0 with
        // EINVAL while Windows accepts it.
        let remote: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let client = OscClient::new(local, remote, None).await.unwrap();
        let (sender, _rx) = client.into_parts();

        let state = Arc::new(RwLock::new(ConsoleState::new(ConsoleConfig::default())));
        let pace = Arc::new(AtomicU64::new(0));
        let engine = SnapshotEngine::new(state.clone(), sender, pace);
        (engine, state)
    }

    fn eq_palette(channel: ChannelId) -> ChannelPalette {
        let mut vals = HashMap::new();
        vals.insert(ParameterPath::EqEnabled, ParameterValue::Bool(true));
        vals.insert(ParameterPath::EqBandGain(1), ParameterValue::Float(3.0));
        ChannelPalette::new("Vox EQ".into(), channel, &[PaletteKind::Eq], vals)
    }

    fn snap_linking(channel: &ChannelId, pid: Uuid) -> Snapshot {
        let scope = ScopeTemplate::new("s".into(), vec![]);
        let mut snap = Snapshot::new(
            "Snap".into(),
            scope,
            SnapshotData::new(),
            SnapshotKind::ApplyOnRecall,
        );
        snap.palette_refs
            .insert((channel.clone(), PaletteKind::Eq), pid);
        snap
    }

    #[test]
    fn palette_skip_slots_matches_only_same_uuid_and_rev() {
        let channel = ChannelId::Input(5);
        let palette = eq_palette(channel.clone());
        let pid = palette.id;
        let rev = palette.content_rev();
        let mut palettes = HashMap::new();
        palettes.insert(pid, palette);
        let snap = snap_linking(&channel, pid);

        // Empty tracker → nothing to skip (first recall sends everything).
        assert!(palette_skip_slots(&snap, &palettes, &HashMap::new()).is_empty());

        // Same uuid + rev → skippable.
        let mut last = HashMap::new();
        last.insert((channel.clone(), PaletteKind::Eq), (pid, rev));
        assert!(
            palette_skip_slots(&snap, &palettes, &last)
                .contains(&(channel.clone(), PaletteKind::Eq))
        );

        // Edited palette (rev moved) → not skippable.
        let mut stale = HashMap::new();
        stale.insert((channel.clone(), PaletteKind::Eq), (pid, rev + 1));
        assert!(palette_skip_slots(&snap, &palettes, &stale).is_empty());

        // Different palette on the slot → not skippable.
        let mut other = HashMap::new();
        other.insert((channel.clone(), PaletteKind::Eq), (Uuid::new_v4(), rev));
        assert!(palette_skip_slots(&snap, &palettes, &other).is_empty());
    }

    #[test]
    fn next_last_sent_records_only_existing_referenced_slots() {
        let channel = ChannelId::Input(5);
        let palette = eq_palette(channel.clone());
        let pid = palette.id;
        let rev = palette.content_rev();
        let mut palettes = HashMap::new();
        palettes.insert(pid, palette);

        let mut snap = snap_linking(&channel, pid);
        // A ref to a missing palette must be omitted from the record.
        snap.palette_refs
            .insert((ChannelId::Input(6), PaletteKind::Dyn1), Uuid::new_v4());

        let next = next_last_sent(&snap, &palettes);
        assert_eq!(next.len(), 1);
        assert_eq!(next.get(&(channel, PaletteKind::Eq)), Some(&(pid, rev)));
    }

    #[tokio::test]
    async fn palette_skip_drops_unchanged_palette_params_only_after_commit() {
        let (engine, _state) = setup_test().await;
        let channel = ChannelId::Input(5);
        let palette = eq_palette(channel.clone());
        let pid = palette.id;
        let mut palettes = HashMap::new();
        palettes.insert(pid, palette);
        let snap = snap_linking(&channel, pid);

        let owned =
            crate::model::snapshot::resolve_recall_values(&snap, &snap.scope, &palettes, true);
        let make = || -> Vec<(&ParameterAddress, &ParameterValue)> {
            owned.iter().map(|(a, v)| (a, *v)).collect()
        };
        assert!(!make().is_empty(), "palette contributes params");
        let done = CancellationToken::new(); // never cancelled — a clean finish

        // First recall: tracker empty → everything sent.
        let mut r1 = make();
        let next1 = engine.palette_skip_and_next(&snap, &palettes, false, &mut r1);
        assert_eq!(
            r1.len(),
            owned.len(),
            "first recall sends every palette param"
        );

        // NOT yet committed (recall still in flight): a second computation
        // must still send everything — the optimistic pre-send stamp was the
        // palette-bleed-by-omission bug.
        let mut r1b = make();
        let _ = engine.palette_skip_and_next(&snap, &palettes, false, &mut r1b);
        assert_eq!(
            r1b.len(),
            owned.len(),
            "uncommitted recall must not mark the slot as on-desk"
        );

        // Commit as a completed recall, then the skip kicks in.
        engine.finish_last_sent_palettes(0, &done, next1);
        let mut r2 = make();
        let next2 = engine.palette_skip_and_next(&snap, &palettes, false, &mut r2);
        assert!(
            r2.iter()
                .all(|(a, _)| a.parameter.section().palette_kind() != Some(PaletteKind::Eq)),
            "unchanged linked palette params are skipped after a committed recall"
        );

        // A CANCELLED recall clears the record → next recall re-sends.
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        engine.finish_last_sent_palettes(0, &cancelled, next2);
        let mut r3 = make();
        let next3 = engine.palette_skip_and_next(&snap, &palettes, false, &mut r3);
        assert_eq!(
            r3.len(),
            owned.len(),
            "a cancelled recall must clear the record so the palette re-sends"
        );
        engine.finish_last_sent_palettes(0, &done, next3);

        // ignore_scope (Recall full) always force-sends, even when unchanged.
        let mut r4 = make();
        let _ = engine.palette_skip_and_next(&snap, &palettes, true, &mut r4);
        assert_eq!(r4.len(), owned.len(), "Recall full force-sends palettes");
    }

    /// The desk loading a memory of its own, or the app reading the desk
    /// again after a break, may have replaced a palette sent earlier.
    #[tokio::test]
    async fn a_change_on_the_desk_forgets_the_palettes_sent() {
        let (mut engine, _state) = setup_test().await;
        // A mark is 1 ms ahead in the first millisecond of the process clock.
        note_desk_changed(&AtomicU64::new(0));
        tokio::time::sleep(Duration::from_millis(5)).await;
        let handle: ConsoleLoadSuppression = Arc::new(AtomicU64::new(0));
        engine.set_console_load_suppression(handle.clone());
        let channel = ChannelId::Input(5);
        let palette = eq_palette(channel.clone());
        let snap = snap_linking(&channel, palette.id);
        let palettes = HashMap::from([(palette.id, palette)]);
        let owned =
            crate::model::snapshot::resolve_recall_values(&snap, &snap.scope, &palettes, true);
        let done = CancellationToken::new();
        let recall = || {
            let mut resolved = owned.iter().map(|(a, v)| (a, *v)).collect();
            let next = engine.palette_skip_and_next(&snap, &palettes, false, &mut resolved);
            engine.finish_last_sent_palettes(0, &done, next);
            resolved.len()
        };

        assert_eq!(recall(), owned.len());
        assert!(recall() < owned.len(), "control: skipped as already there");
        note_desk_changed(&handle);
        assert!(!console_load_active(&handle), "holds nothing back");
        assert_eq!(recall(), owned.len());
        assert!(recall() < owned.len());
        arm_console_load(&handle);
        assert_eq!(recall(), owned.len());
        note_desk_changed(&handle);
        assert!(console_load_active(&handle), "keeps an open window open");
        assert_eq!(recall(), owned.len());
    }

    #[tokio::test]
    async fn second_recall_of_same_palette_reports_it_skipped() {
        // End-to-end through the real recall() path: two back-to-back recalls of
        // the same snapshot linking the same (unchanged) palette. The first
        // sends the palette; the second skips it entirely (the reported bug).
        let (engine, _state) = setup_test().await;
        let channel = ChannelId::Input(5);
        let palette = eq_palette(channel.clone());
        let pid = palette.id;
        let mut palettes = HashMap::new();
        palettes.insert(pid, palette);
        let snap = snap_linking(&channel, pid);

        // Scoped recall (ignore_scope = false) so the skip optimisation engages;
        // the palette-only params are emitted regardless of the (empty) scope.
        let r1 = engine.recall(&snap, &snap.scope, &palettes, false).await;
        assert!(r1.parameters_sent > 0, "first recall sends the palette");
        let sent1 = r1.parameters_sent;

        let r2 = engine.recall(&snap, &snap.scope, &palettes, false).await;
        assert_eq!(
            r2.parameters_sent, 0,
            "second recall of the same unchanged palette sends nothing"
        );
        assert!(
            r2.parameters_skipped >= sent1,
            "the palette params are counted as skipped on the second recall"
        );

        // Editing the palette (bumps content_rev) makes the next recall re-send.
        palettes.get_mut(&pid).unwrap().touch();
        let r3 = engine.recall(&snap, &snap.scope, &palettes, false).await;
        assert!(
            r3.parameters_sent > 0,
            "an edited palette re-sends on next recall (ripple preserved)"
        );
    }

    /// Snapshot holding a single fader value on `ch`, scoped to that channel.
    fn fader_snap(ch: u16, db: f32) -> Snapshot {
        let scope = ScopeTemplate::new(
            "s".into(),
            vec![ChannelScope::from_sections(
                ChannelId::Input(ch),
                HashSet::from([ParameterSection::FaderMutePan]),
            )],
        );
        let mut values = HashMap::new();
        values.insert(
            ParameterAddress {
                channel: ChannelId::Input(ch),
                parameter: ParameterPath::Fader,
            },
            ParameterValue::Float(db),
        );
        Snapshot::new(
            format!("Snap ch{ch}"),
            scope,
            SnapshotData { values },
            SnapshotKind::ApplyOnSave,
        )
    }

    #[tokio::test]
    async fn superseded_recall_is_cancelled_and_successor_snaps_its_values() {
        // Deterministic supersede: hold the recall gate so recall A queues,
        // then fire recall B (which cancels A's epoch while A still waits),
        // then release the gate. Latest-wins + snap-through says: A sends
        // NOTHING itself, B sends its own params AND A's unique end-values.
        let (engine, state) = setup_test().await;
        let engine = Arc::new(engine);

        let snap_a = fader_snap(1, -5.0); // param only A touches
        let snap_b = fader_snap(2, -7.0); // param only B touches

        // Block the gate so both recalls queue behind it.
        let gate_guard = engine.recall_gate.clone().lock_owned().await;

        let e1 = engine.clone();
        let sa = snap_a.clone();
        let h1 =
            tokio::spawn(async move { e1.recall(&sa, &sa.scope, &no_palettes(), false).await });
        // Let A claim its epoch and start waiting on the gate…
        tokio::time::sleep(Duration::from_millis(80)).await;

        let e2 = engine.clone();
        let sb = snap_b.clone();
        let h2 =
            tokio::spawn(async move { e2.recall(&sb, &sb.scope, &no_palettes(), false).await });
        // …then let B cancel A's token and queue too.
        tokio::time::sleep(Duration::from_millis(80)).await;

        drop(gate_guard);
        let r1 = h1.await.unwrap();
        let r2 = h2.await.unwrap();

        assert!(r1.cancelled, "the superseded recall reports cancelled");
        assert_eq!(r1.parameters_sent, 0, "a superseded recall sends nothing");
        assert!(!r2.cancelled, "the latest recall completes");
        assert_eq!(
            r2.parameters_sent, 2,
            "the successor sends its own param plus the superseded one's snap"
        );

        // The desk ends up as if A then B had played in order.
        let st = state.read().await;
        let a_addr = ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::Fader,
        };
        let b_addr = ParameterAddress {
            channel: ChannelId::Input(2),
            parameter: ParameterPath::Fader,
        };
        assert_eq!(st.get(&a_addr), Some(&ParameterValue::Float(-5.0)));
        assert_eq!(st.get(&b_addr), Some(&ParameterValue::Float(-7.0)));
    }

    #[tokio::test]
    async fn snap_through_elides_params_the_successor_reasserts() {
        // A and B both set the SAME param (different values): the successor
        // must NOT snap A's value (elision) — only B's lands, sent once.
        let (engine, state) = setup_test().await;
        let engine = Arc::new(engine);

        let snap_a = fader_snap(1, -5.0);
        let snap_b = fader_snap(1, -9.0); // same address, B's value

        let gate_guard = engine.recall_gate.clone().lock_owned().await;
        let e1 = engine.clone();
        let sa = snap_a.clone();
        let h1 =
            tokio::spawn(async move { e1.recall(&sa, &sa.scope, &no_palettes(), false).await });
        tokio::time::sleep(Duration::from_millis(80)).await;
        let e2 = engine.clone();
        let sb = snap_b.clone();
        let h2 =
            tokio::spawn(async move { e2.recall(&sb, &sb.scope, &no_palettes(), false).await });
        tokio::time::sleep(Duration::from_millis(80)).await;
        drop(gate_guard);

        let r1 = h1.await.unwrap();
        let r2 = h2.await.unwrap();
        assert!(r1.cancelled);
        assert_eq!(
            r2.parameters_sent, 1,
            "the shared param is sent exactly once (A's value elided)"
        );
        let st = state.read().await;
        let addr = ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::Fader,
        };
        assert_eq!(
            st.get(&addr),
            Some(&ParameterValue::Float(-9.0)),
            "the LATEST cue's value wins on the shared param"
        );
    }

    /// Phase C test helper: same as `setup_test` but with a dirty tracker
    /// attached to the engine.
    async fn setup_test_with_dirty() -> (
        SnapshotEngine,
        Arc<RwLock<ConsoleState>>,
        Arc<RwLock<DirtyTracker>>,
    ) {
        let local: SocketAddr = "127.0.0.1:0".parse().unwrap();
        // Port 1 (any non-zero) — Linux's sendto rejects port 0 with
        // EINVAL while Windows accepts it.
        let remote: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let client = OscClient::new(local, remote, None).await.unwrap();
        let (sender, _rx) = client.into_parts();

        let state = Arc::new(RwLock::new(ConsoleState::new(ConsoleConfig::default())));
        let dirty = Arc::new(RwLock::new(DirtyTracker::new()));
        let pace = Arc::new(AtomicU64::new(0));
        let mut engine = SnapshotEngine::new(state.clone(), sender, pace);
        engine.set_dirty_tracker(dirty.clone());
        (engine, state, dirty)
    }

    fn no_palettes() -> HashMap<Uuid, ChannelPalette> {
        HashMap::new()
    }

    // ── "Auto-save previous on recall" guards (fast cue switching) ──────────

    /// Engine wired with a dirty tracker + cue manager + an ON auto-update
    /// flag, plus the pieces the auto-save tests poke directly.
    async fn setup_auto_save() -> (
        SnapshotEngine,
        Arc<RwLock<ConsoleState>>,
        Arc<RwLock<DirtyTracker>>,
        Arc<RwLock<CueManager>>,
        Arc<AtomicBool>,
    ) {
        let local: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let remote: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let client = OscClient::new(local, remote, None).await.unwrap();
        let (sender, _rx) = client.into_parts();

        let state = Arc::new(RwLock::new(ConsoleState::new(ConsoleConfig::default())));
        let dirty = Arc::new(RwLock::new(DirtyTracker::new()));
        let cue_mgr = Arc::new(RwLock::new(CueManager::new(CueList::default())));
        let auto = Arc::new(AtomicBool::new(true));
        let pace = Arc::new(AtomicU64::new(0));
        let mut engine = SnapshotEngine::new(state.clone(), sender, pace);
        engine.set_dirty_tracker(dirty.clone());
        engine.set_cue_manager(cue_mgr.clone());
        engine.set_auto_update_flag(auto.clone());
        (engine, state, dirty, cue_mgr, auto)
    }

    /// A snapshot whose scope covers Input(1) FaderMutePan, with empty data,
    /// plus the in-scope fader address the tests mark dirty.
    fn scoped_snap(name: &str) -> (Snapshot, ParameterAddress) {
        let scope = ScopeTemplate::new(
            name.into(),
            vec![ChannelScope::from_sections(
                ChannelId::Input(1),
                HashSet::from([ParameterSection::FaderMutePan]),
            )],
        );
        let addr = ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::Fader,
        };
        let snap = Snapshot::new(
            name.into(),
            scope,
            SnapshotData::new(),
            SnapshotKind::ApplyOnSave,
        );
        (snap, addr)
    }

    /// While a predecessor recall's suppression bracket is still open (its
    /// fades running), auto-save must NOT merge — the live mirror holds
    /// mid-fade / flood transients and the tweaks were already saved at the
    /// predecessor's GO. The dirty set is left intact for the real save.
    #[tokio::test]
    async fn auto_save_skips_while_suppressed() {
        let (engine, state, dirty, cue_mgr, _auto) = setup_auto_save().await;
        let (prev, addr) = scoped_snap("Z");
        let (next, _) = scoped_snap("A");
        let (prev_id, next_id) = (prev.id, next.id);
        {
            let mut mgr = cue_mgr.write().await;
            mgr.add_snapshot(prev);
            mgr.add_snapshot(next);
            mgr.set_last_recalled(prev_id);
        }
        state
            .write()
            .await
            .update(addr.clone(), ParameterValue::Float(-5.0));
        let _predecessor_bracket = {
            let mut d = dirty.write().await;
            d.mark(&addr);
            d.suppress() // a predecessor recall's bracket is open
        };

        let count = engine.auto_save_previous_snapshot(Some(next_id)).await;

        assert_eq!(count, 0, "must not merge while a recall bracket is open");
        assert!(
            !cue_mgr.read().await.snapshots[&prev_id]
                .data
                .values
                .contains_key(&addr),
            "the outgoing snapshot must be untouched"
        );
        assert!(
            dirty
                .read()
                .await
                .is_dirty(&ChannelId::Input(1), &ParameterPath::Fader),
            "the dirty set must survive so the real save still sees it"
        );
    }

    /// A normal (unsuppressed) auto-save merges the operator's live value into
    /// the outgoing snapshot AND drains the consumed dirty set, so a
    /// superseding recall can't merge the same tweaks a second time.
    #[tokio::test]
    async fn auto_save_merges_then_drains_dirty_set() {
        let (engine, state, dirty, cue_mgr, _auto) = setup_auto_save().await;
        let (prev, addr) = scoped_snap("Z");
        let (next, _) = scoped_snap("A");
        let (prev_id, next_id) = (prev.id, next.id);
        {
            let mut mgr = cue_mgr.write().await;
            mgr.add_snapshot(prev);
            mgr.add_snapshot(next);
            mgr.set_last_recalled(prev_id);
        }
        state
            .write()
            .await
            .update(addr.clone(), ParameterValue::Float(-5.0));
        dirty.write().await.mark(&addr);

        let count = engine.auto_save_previous_snapshot(Some(next_id)).await;

        assert_eq!(count, 1);
        assert_eq!(
            cue_mgr.read().await.snapshots[&prev_id]
                .data
                .values
                .get(&addr),
            Some(&ParameterValue::Float(-5.0)),
            "operator's tweak is merged into the outgoing snapshot"
        );
        assert!(
            !dirty.read().await.has_any(),
            "consumed tweaks are drained so a successor can't re-merge them"
        );

        // Second immediate call has nothing left to merge (no double-merge).
        let count2 = engine.auto_save_previous_snapshot(Some(next_id)).await;
        assert_eq!(count2, 0);
    }

    /// With the feature OFF, auto-save is a pure no-op — it neither merges nor
    /// drains; the recall bracket clears the dirty set as before.
    #[tokio::test]
    async fn auto_save_off_does_not_drain() {
        let (engine, state, dirty, cue_mgr, auto) = setup_auto_save().await;
        auto.store(false, Ordering::Relaxed);
        let (prev, addr) = scoped_snap("Z");
        let (next, _) = scoped_snap("A");
        let (prev_id, next_id) = (prev.id, next.id);
        {
            let mut mgr = cue_mgr.write().await;
            mgr.add_snapshot(prev);
            mgr.add_snapshot(next);
            mgr.set_last_recalled(prev_id);
        }
        state
            .write()
            .await
            .update(addr.clone(), ParameterValue::Float(-5.0));
        dirty.write().await.mark(&addr);

        let count = engine.auto_save_previous_snapshot(Some(next_id)).await;

        assert_eq!(count, 0);
        assert!(
            dirty.read().await.has_any(),
            "feature off: the dirty set is left for the bracket to clear"
        );
    }

    #[tokio::test]
    async fn recall_force_sends_all_in_scope_params() {
        // Recall must not trust the live mirror for correctness: even a param
        // whose stored value already matches the (lossy) mirror is re-sent, so
        // a dropped/late echo can never silently leave a channel behind.
        let (engine, state) = setup_test().await;

        {
            let mut st = state.write().await;
            // Fader differs from the snapshot (live -10, stored 0).
            st.update(
                ParameterAddress {
                    channel: ChannelId::Input(1),
                    parameter: ParameterPath::Fader,
                },
                ParameterValue::Float(-10.0),
            );
            // Mute already matches the snapshot (both false) — pre-force this
            // was skipped; with force it is still sent.
            st.update(
                ParameterAddress {
                    channel: ChannelId::Input(1),
                    parameter: ParameterPath::Mute,
                },
                ParameterValue::Bool(false),
            );
        }

        let scope = ScopeTemplate::new(
            "Test".into(),
            vec![ChannelScope::from_sections(
                ChannelId::Input(1),
                HashSet::from([ParameterSection::FaderMutePan]),
            )],
        );

        let mut values = HashMap::new();
        values.insert(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::Fader,
            },
            ParameterValue::Float(0.0),
        );
        values.insert(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::Mute,
            },
            ParameterValue::Bool(false),
        );

        let snapshot = Snapshot::new(
            "Test Snap".into(),
            scope.clone(),
            SnapshotData { values },
            SnapshotKind::ApplyOnSave,
        );

        let result = engine
            .recall(&snapshot, &scope, &no_palettes(), false)
            .await;
        // Both the changed fader and the unchanged mute are sent.
        assert_eq!(result.parameters_sent, 2);
        assert_eq!(result.parameters_skipped, 0);

        // Optimistic mirror update: the desk doesn't echo OSC-set values back,
        // so the recall must reflect what it sent into the live mirror itself —
        // otherwise the mirror stays at the stale -10 and a later fade would
        // start from there (the "jump after a cue change").
        let st = state.read().await;
        assert_eq!(
            st.get(&ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::Fader,
            }),
            Some(&ParameterValue::Float(0.0)),
            "recall should optimistically update the mirror to the sent value"
        );
    }

    /// Helper for the look-ahead cache tests: one Input-1 fader at 0.0.
    fn fader_snapshot() -> (ScopeTemplate, ParameterAddress, Snapshot) {
        let scope = ScopeTemplate::new(
            "Test".into(),
            vec![ChannelScope::from_sections(
                ChannelId::Input(1),
                HashSet::from([ParameterSection::FaderMutePan]),
            )],
        );
        let addr = ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::Fader,
        };
        let mut values = HashMap::new();
        values.insert(addr.clone(), ParameterValue::Float(0.0));
        let snapshot = Snapshot::new(
            "Snap".into(),
            scope.clone(),
            SnapshotData { values },
            SnapshotKind::ApplyOnSave,
        );
        (scope, addr, snapshot)
    }

    /// Cache entry whose value deliberately DIFFERS from the snapshot's
    /// stored 0.0, so the mirror reveals which resolution path was sent.
    fn marker_entry(
        snapshot: &Snapshot,
        scope: &ScopeTemplate,
        generation: u64,
        addr: &ParameterAddress,
    ) -> crate::console::recall_cache::CachedResolution {
        crate::console::recall_cache::CachedResolution {
            snapshot_id: snapshot.id,
            scope_id: scope.id,
            scope: scope.clone(),
            snapshot_modified_at: snapshot.modified_at,
            generation,
            all: vec![(addr.clone(), ParameterValue::Float(-7.0))],
            scoped: vec![(addr.clone(), ParameterValue::Float(-7.0))],
        }
    }

    #[tokio::test]
    async fn recall_uses_valid_lookahead_cache_entry() {
        let (mut engine, state) = setup_test().await;
        let cache = Arc::new(crate::console::recall_cache::RecallCache::new());
        engine.set_recall_cache(cache.clone());

        let (scope, addr, snapshot) = fader_snapshot();
        let entry = marker_entry(&snapshot, &scope, cache.generation(), &addr);
        assert!(cache.replace_all(cache.generation(), vec![entry]));

        let result = engine
            .recall(&snapshot, &scope, &no_palettes(), false)
            .await;
        assert_eq!(result.parameters_sent, 1);
        assert_eq!(result.parameters_skipped, 0);
        assert_eq!(
            state.read().await.get(&addr),
            Some(&ParameterValue::Float(-7.0)),
            "a valid cache entry is what the recall must send"
        );
    }

    #[tokio::test]
    async fn recall_falls_back_when_cache_generation_stale() {
        let (mut engine, state) = setup_test().await;
        let cache = Arc::new(crate::console::recall_cache::RecallCache::new());
        engine.set_recall_cache(cache.clone());

        let (scope, addr, snapshot) = fader_snapshot();
        let entry = marker_entry(&snapshot, &scope, cache.generation(), &addr);
        assert!(cache.replace_all(cache.generation(), vec![entry]));
        // Model edited after the precompute (palette tweak, cue edit, ...).
        cache.bump();

        let result = engine
            .recall(&snapshot, &scope, &no_palettes(), false)
            .await;
        assert_eq!(result.parameters_sent, 1);
        assert_eq!(
            state.read().await.get(&addr),
            Some(&ParameterValue::Float(0.0)),
            "a stale-generation entry must be ignored in favour of synchronous resolution"
        );
    }

    #[tokio::test]
    async fn recall_falls_back_when_snapshot_edited() {
        let (mut engine, state) = setup_test().await;
        let cache = Arc::new(crate::console::recall_cache::RecallCache::new());
        engine.set_recall_cache(cache.clone());

        let (scope, addr, mut snapshot) = fader_snapshot();
        let entry = marker_entry(&snapshot, &scope, cache.generation(), &addr);
        assert!(cache.replace_all(cache.generation(), vec![entry]));
        // Snapshot revised after the precompute (re-capture / auto-update
        // bump `modified_at`) — same generation, different snapshot.
        snapshot.modified_at = chrono::Utc::now() + chrono::Duration::seconds(1);

        let result = engine
            .recall(&snapshot, &scope, &no_palettes(), false)
            .await;
        assert_eq!(result.parameters_sent, 1);
        assert_eq!(
            state.read().await.get(&addr),
            Some(&ParameterValue::Float(0.0)),
            "an entry for an older snapshot revision must be ignored"
        );
    }

    #[tokio::test]
    async fn recall_skips_ipad_only() {
        let (engine, _state) = setup_test().await;

        let scope = ScopeTemplate::new(
            "Test".into(),
            vec![ChannelScope::from_sections(
                ChannelId::Input(1),
                HashSet::from([ParameterSection::Inserts]),
            )],
        );

        let mut values = HashMap::new();
        values.insert(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::InsertAEnabled,
            },
            ParameterValue::Bool(true),
        );

        let snapshot = Snapshot::new(
            "Test".into(),
            scope.clone(),
            SnapshotData { values },
            SnapshotKind::ApplyOnSave,
        );

        let result = engine
            .recall(&snapshot, &scope, &no_palettes(), false)
            .await;
        assert_eq!(result.parameters_sent, 0);
        assert_eq!(result.parameters_skipped, 1);
    }

    #[tokio::test]
    async fn recall_with_palette_uses_palette_eq_values() {
        let (engine, state) = setup_test().await;

        // Live state has old EQ values
        {
            let mut st = state.write().await;
            st.update(
                ParameterAddress {
                    channel: ChannelId::Input(1),
                    parameter: ParameterPath::EqBandGain(1),
                },
                ParameterValue::Float(0.0),
            );
        }

        let scope = ScopeTemplate::new(
            "Test".into(),
            vec![ChannelScope::from_sections(
                ChannelId::Input(1),
                HashSet::from([ParameterSection::Eq]),
            )],
        );

        // Snapshot has EQ gain = 2.0
        let mut values = HashMap::new();
        values.insert(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::EqBandGain(1),
            },
            ParameterValue::Float(2.0),
        );
        let mut snapshot = Snapshot::new(
            "Snap".into(),
            scope.clone(),
            SnapshotData { values },
            SnapshotKind::ApplyOnSave,
        );

        // Palette has EQ gain = 5.0 (should override snapshot's 2.0)
        let mut eq_vals = HashMap::new();
        eq_vals.insert(ParameterPath::EqBandGain(1), ParameterValue::Float(5.0));
        let palette = ChannelPalette::new(
            "Vocal EQ".into(),
            ChannelId::Input(1),
            &[PaletteKind::Eq],
            eq_vals,
        );
        let palette_id = palette.id;

        // Link palette to snapshot
        snapshot
            .palette_refs
            .insert((ChannelId::Input(1), PaletteKind::Eq), palette_id);

        let mut palettes = HashMap::new();
        palettes.insert(palette_id, palette);

        let result = engine.recall(&snapshot, &scope, &palettes, false).await;
        // Palette value (5.0) differs from live (0.0) → sent
        assert_eq!(result.parameters_sent, 1);
    }

    #[tokio::test]
    async fn recall_with_missing_palette_falls_back() {
        let (engine, _state) = setup_test().await;

        let scope = ScopeTemplate::new(
            "Test".into(),
            vec![ChannelScope::from_sections(
                ChannelId::Input(1),
                HashSet::from([ParameterSection::Eq]),
            )],
        );

        let mut values = HashMap::new();
        values.insert(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::EqBandGain(1),
            },
            ParameterValue::Float(3.0),
        );
        let mut snapshot = Snapshot::new(
            "Snap".into(),
            scope.clone(),
            SnapshotData { values },
            SnapshotKind::ApplyOnSave,
        );

        // Reference a palette that doesn't exist
        snapshot
            .palette_refs
            .insert((ChannelId::Input(1), PaletteKind::Eq), Uuid::new_v4());

        let result = engine
            .recall(&snapshot, &scope, &no_palettes(), false)
            .await;
        // Falls back to snapshot value (3.0), live is None → sent
        assert_eq!(result.parameters_sent, 1);
    }

    #[tokio::test]
    async fn recall_applies_linked_palette_outside_scope() {
        // A Fader-scoped snapshot with an EQ palette linked on its channel must
        // still apply the palette's EQ on recall — the link bypasses scope.
        // A Dyn1 value in the same palette must NOT be sent, since only the Eq
        // kind is linked.
        let (engine, _state) = setup_test().await;

        // Scope covers only Fader/Mute/Pan — no EQ, no dynamics.
        let scope = ScopeTemplate::new(
            "FaderOnly".into(),
            vec![ChannelScope::from_sections(
                ChannelId::Input(1),
                HashSet::from([ParameterSection::FaderMutePan]),
            )],
        );

        // Empty snapshot data — the palette is the only source of values.
        let mut snapshot = Snapshot::new(
            "Snap".into(),
            scope.clone(),
            SnapshotData {
                values: HashMap::new(),
            },
            SnapshotKind::ApplyOnSave,
        );

        // Palette holds both an EQ and a Dyn1 value, linked on Eq only.
        let mut vals = HashMap::new();
        vals.insert(ParameterPath::EqBandGain(1), ParameterValue::Float(5.0));
        vals.insert(
            ParameterPath::Dyn1Threshold(1),
            ParameterValue::Float(-12.0),
        );
        let palette = ChannelPalette::new(
            "Vocal".into(),
            ChannelId::Input(1),
            &[PaletteKind::Eq, PaletteKind::Dyn1],
            vals,
        );
        let palette_id = palette.id;
        snapshot
            .palette_refs
            .insert((ChannelId::Input(1), PaletteKind::Eq), palette_id);

        let mut palettes = HashMap::new();
        palettes.insert(palette_id, palette);

        let result = engine.recall(&snapshot, &scope, &palettes, false).await;
        // Only the EQ palette param is sent; the unlinked Dyn1 value is not.
        assert_eq!(result.parameters_sent, 1);
    }

    #[tokio::test]
    async fn non_eq_params_unaffected_by_palette() {
        let (engine, _state) = setup_test().await;

        let scope = ScopeTemplate::new(
            "Test".into(),
            vec![ChannelScope::from_sections(
                ChannelId::Input(1),
                HashSet::from([ParameterSection::FaderMutePan, ParameterSection::Eq]),
            )],
        );

        let mut values = HashMap::new();
        values.insert(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::Fader,
            },
            ParameterValue::Float(-5.0),
        );
        let mut snapshot = Snapshot::new(
            "Snap".into(),
            scope.clone(),
            SnapshotData { values },
            SnapshotKind::ApplyOnSave,
        );

        // Link a palette — should not affect the fader
        let eq_vals = HashMap::new();
        let palette = ChannelPalette::new(
            "Empty".into(),
            ChannelId::Input(1),
            &[PaletteKind::Eq],
            eq_vals,
        );
        snapshot
            .palette_refs
            .insert((ChannelId::Input(1), PaletteKind::Eq), palette.id);

        let mut palettes = HashMap::new();
        palettes.insert(palette.id, palette);

        let result = engine.recall(&snapshot, &scope, &palettes, false).await;
        // Fader is non-EQ → uses snapshot value (-5.0), live None → sent
        assert_eq!(result.parameters_sent, 1);
    }

    #[tokio::test]
    async fn recall_ipad_only_with_ipad_sender() {
        // When an iPad sender is available, iPad-only params should be sent
        let (mut engine, _state) = setup_test().await;

        // Create an iPad sender (pointing at a dummy socket).
        // Local port 0 = bind auto-pick; remote port 1 because Linux's
        // sendto rejects port 0 with EINVAL.
        let ipad_client = crate::osc::ipad_client::IpadClient::new(
            "127.0.0.1:0".parse().unwrap(),
            "127.0.0.1:1".parse().unwrap(),
            None,
        )
        .await
        .unwrap();
        let (ipad_sender, _ipad_rx) = ipad_client.into_parts();
        engine.set_ipad_sender(Some(ipad_sender));

        let scope = ScopeTemplate::new(
            "Test".into(),
            vec![ChannelScope::from_sections(
                ChannelId::Input(1),
                HashSet::from([ParameterSection::Inserts]),
            )],
        );

        let mut values = HashMap::new();
        values.insert(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::InsertAEnabled,
            },
            ParameterValue::Bool(true),
        );

        let snapshot = Snapshot::new(
            "Test".into(),
            scope.clone(),
            SnapshotData { values },
            SnapshotKind::ApplyOnSave,
        );

        let result = engine
            .recall(&snapshot, &scope, &no_palettes(), false)
            .await;
        // With iPad sender: InsertAEnabled is iPad-only but should now be sent
        assert_eq!(result.parameters_sent, 1);
        assert_eq!(result.parameters_skipped, 0);
    }

    #[tokio::test]
    async fn palette_only_params_are_sent() {
        let (engine, _state) = setup_test().await;

        let scope = ScopeTemplate::new(
            "Test".into(),
            vec![ChannelScope::from_sections(
                ChannelId::Input(1),
                HashSet::from([ParameterSection::Eq]),
            )],
        );

        // Snapshot has no EQ data at all
        let snapshot_values = HashMap::new();
        let mut snapshot = Snapshot::new(
            "Snap".into(),
            scope.clone(),
            SnapshotData {
                values: snapshot_values,
            },
            SnapshotKind::ApplyOnSave,
        );

        // Palette has EQ values that should be sent even though they're not in snapshot
        let mut eq_vals = HashMap::new();
        eq_vals.insert(
            ParameterPath::EqBandFrequency(1),
            ParameterValue::Float(800.0),
        );
        eq_vals.insert(ParameterPath::EqBandGain(1), ParameterValue::Float(4.0));
        let palette = ChannelPalette::new(
            "Test".into(),
            ChannelId::Input(1),
            &[PaletteKind::Eq],
            eq_vals,
        );
        let pid = palette.id;

        snapshot
            .palette_refs
            .insert((ChannelId::Input(1), PaletteKind::Eq), pid);

        let mut palettes = HashMap::new();
        palettes.insert(pid, palette);

        let result = engine.recall(&snapshot, &scope, &palettes, false).await;
        // Both palette-only params sent (live is None for both)
        assert_eq!(result.parameters_sent, 2);
    }

    #[tokio::test]
    async fn recall_cue_zero_fade_same_as_instant() {
        let (engine, _state) = setup_test().await;

        let scope = ScopeTemplate::new(
            "Test".into(),
            vec![ChannelScope::from_sections(
                ChannelId::Input(1),
                HashSet::from([ParameterSection::FaderMutePan]),
            )],
        );

        let mut values = HashMap::new();
        values.insert(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::Fader,
            },
            ParameterValue::Float(0.0),
        );
        values.insert(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::Mute,
            },
            ParameterValue::Bool(true),
        );

        let snapshot = Snapshot::new(
            "Snap".into(),
            scope.clone(),
            SnapshotData { values },
            SnapshotKind::ApplyOnSave,
        );
        let cue =
            crate::model::snapshot::Cue::new(1.0, "Test Cue".into()).with_snapshot_id(snapshot.id);

        let result = engine
            .recall_cue(&cue, Some(&snapshot), &no_palettes(), false)
            .await;
        // Both are new (no live state) → both sent
        assert_eq!(result.parameters_sent, 2);
    }

    #[tokio::test]
    async fn recall_cue_without_category_timing_is_instant() {
        let (engine, state) = setup_test().await;

        // Set live state so continuous params have a known start value
        {
            let mut st = state.write().await;
            st.update(
                ParameterAddress {
                    channel: ChannelId::Input(1),
                    parameter: ParameterPath::Fader,
                },
                ParameterValue::Float(0.0),
            );
        }

        let scope = ScopeTemplate::new(
            "Test".into(),
            vec![ChannelScope::from_sections(
                ChannelId::Input(1),
                HashSet::from([ParameterSection::FaderMutePan]),
            )],
        );

        let mut values = HashMap::new();
        // Fader = continuous, live value 0.0 → changes to 5.0.
        values.insert(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::Fader,
            },
            ParameterValue::Float(5.0),
        );
        // Mute = discrete.
        values.insert(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::Mute,
            },
            ParameterValue::Bool(true),
        );

        let snapshot = Snapshot::new(
            "Snap".into(),
            scope.clone(),
            SnapshotData { values },
            SnapshotKind::ApplyOnSave,
        );
        let cue = crate::model::snapshot::Cue::new(1.0, "Instant Cue".into())
            .with_snapshot_id(snapshot.id);

        let result = engine
            .recall_cue(&cue, Some(&snapshot), &no_palettes(), false)
            .await;
        // No per-category timing → instant recall: Fader (0.0→5.0) and Mute
        // are both changes, so both are sent immediately.
        assert_eq!(result.parameters_sent, 2);
        assert_eq!(result.parameters_skipped, 0);
    }

    #[tokio::test]
    async fn recall_cue_scope_override() {
        let (engine, _state) = setup_test().await;

        // Snapshot scope includes FaderMutePan + Eq
        let full_scope = ScopeTemplate::new(
            "Full".into(),
            vec![ChannelScope::from_sections(
                ChannelId::Input(1),
                HashSet::from([ParameterSection::FaderMutePan, ParameterSection::Eq]),
            )],
        );

        // Cue scope override: only Eq
        let eq_only_scope = ScopeTemplate::new(
            "EQ Only".into(),
            vec![ChannelScope::from_sections(
                ChannelId::Input(1),
                HashSet::from([ParameterSection::Eq]),
            )],
        );

        let mut values = HashMap::new();
        values.insert(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::Fader,
            },
            ParameterValue::Float(0.0),
        );
        values.insert(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::EqEnabled,
            },
            ParameterValue::Bool(true),
        );

        let snapshot = Snapshot::new(
            "Snap".into(),
            full_scope,
            SnapshotData { values },
            SnapshotKind::ApplyOnSave,
        );
        let mut cue =
            crate::model::snapshot::Cue::new(1.0, "Scoped".into()).with_snapshot_id(snapshot.id);
        cue.scope_override = Some(eq_only_scope);

        let result = engine
            .recall_cue(&cue, Some(&snapshot), &no_palettes(), false)
            .await;
        // Only EqEnabled sent (within override scope); Fader skipped
        assert_eq!(result.parameters_sent, 1);
        assert_eq!(result.parameters_skipped, 1);
    }

    #[tokio::test]
    async fn recall_ignore_scope_sends_every_stored_param() {
        // Phase B: when ignore_scope=true, the scope filter is bypassed
        // entirely. Even params outside the snapshot's stored scope are sent.
        let (engine, _state) = setup_test().await;

        // Stored data covers Fader (in scope) + EqEnabled (out of scope).
        let mut values = HashMap::new();
        values.insert(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::Fader,
            },
            ParameterValue::Float(-10.0),
        );
        values.insert(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::EqEnabled,
            },
            ParameterValue::Bool(true),
        );

        // Narrow scope: only FaderMutePan.
        let scope = ScopeTemplate::new(
            "Narrow".into(),
            vec![ChannelScope::from_sections(
                ChannelId::Input(1),
                HashSet::from([ParameterSection::FaderMutePan]),
            )],
        );

        let snapshot = Snapshot::new(
            "Test".into(),
            scope.clone(),
            SnapshotData { values },
            SnapshotKind::ApplyOnRecall,
        );

        // Standard recall: only Fader is sent (EqEnabled is filtered out).
        let result = engine
            .recall(&snapshot, &scope, &no_palettes(), false)
            .await;
        assert_eq!(result.parameters_sent, 1);
        assert_eq!(result.parameters_skipped, 1);

        // Recall with ignore_scope=true: BOTH params are sent.
        let result = engine.recall(&snapshot, &scope, &no_palettes(), true).await;
        assert_eq!(result.parameters_sent, 2);
        assert_eq!(result.parameters_skipped, 0);
    }

    #[tokio::test]
    async fn recall_cue_ignore_scope_bypasses_override() {
        // Phase B: ignore_scope on recall_cue also bypasses cue.scope_override.
        let (engine, _state) = setup_test().await;

        let mut values = HashMap::new();
        values.insert(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::Fader,
            },
            ParameterValue::Float(-10.0),
        );
        values.insert(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::EqEnabled,
            },
            ParameterValue::Bool(true),
        );

        let full_scope = ScopeTemplate::new(
            "Full".into(),
            vec![ChannelScope::from_sections(
                ChannelId::Input(1),
                HashSet::from([ParameterSection::FaderMutePan, ParameterSection::Eq]),
            )],
        );
        let fader_only_scope = ScopeTemplate::new(
            "FaderOnly".into(),
            vec![ChannelScope::from_sections(
                ChannelId::Input(1),
                HashSet::from([ParameterSection::FaderMutePan]),
            )],
        );

        let snapshot = Snapshot::new(
            "Test".into(),
            full_scope,
            SnapshotData { values },
            SnapshotKind::ApplyOnRecall,
        );
        let mut cue =
            crate::model::snapshot::Cue::new(1.0, "Cue".into()).with_snapshot_id(snapshot.id);
        cue.scope_override = Some(fader_only_scope);

        // ignore_scope=false honours the override → only Fader sent.
        let result = engine
            .recall_cue(&cue, Some(&snapshot), &no_palettes(), false)
            .await;
        assert_eq!(result.parameters_sent, 1);
        assert_eq!(result.parameters_skipped, 1);

        // ignore_scope=true bypasses the override → both sent.
        let result = engine
            .recall_cue(&cue, Some(&snapshot), &no_palettes(), true)
            .await;
        assert_eq!(result.parameters_sent, 2);
    }

    // ─── Phase C: dirty tracker integration ─────────────────────────

    #[tokio::test]
    async fn recall_clears_dirty_tracker_on_success() {
        // Mark a few cells dirty as if the operator had wiggled some
        // parameters since the last recall. Then run a recall and verify
        // the dirty set is cleared on the way out.
        let (engine, _state, dirty) = setup_test_with_dirty().await;
        {
            let mut t = dirty.write().await;
            t.mark(&ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::Fader,
            });
            t.mark(&ParameterAddress {
                channel: ChannelId::Input(2),
                parameter: ParameterPath::Mute,
            });
            assert!(t.has_any());
        }

        // A trivial recall — empty snapshot, empty scope. The point is
        // exercising the with_dirty_suppression wrapper.
        let scope = ScopeTemplate::new("S".into(), vec![]);
        let snapshot = Snapshot::new(
            "Snap".into(),
            scope.clone(),
            SnapshotData::new(),
            SnapshotKind::ApplyOnSave,
        );
        let _ = engine
            .recall(&snapshot, &scope, &no_palettes(), false)
            .await;

        // After the recall, the tracker should be empty.
        assert!(!dirty.read().await.has_any());
    }

    #[tokio::test]
    async fn recall_cue_clears_dirty_tracker_on_success() {
        let (engine, _state, dirty) = setup_test_with_dirty().await;
        dirty.write().await.mark(&ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::Fader,
        });

        let scope = ScopeTemplate::new("S".into(), vec![]);
        let snapshot = Snapshot::new(
            "Snap".into(),
            scope,
            SnapshotData::new(),
            SnapshotKind::ApplyOnSave,
        );
        let cue = crate::model::snapshot::Cue::new(1.0, "Cue".into()).with_snapshot_id(snapshot.id);
        let _ = engine
            .recall_cue(&cue, Some(&snapshot), &no_palettes(), false)
            .await;

        assert!(!dirty.read().await.has_any());
    }

    /// A NaN or negative timing (typed into the scope editor, or set by any
    /// other path) used to panic in `Duration::from_secs_f32` mid-recall,
    /// leaving dirty suppression on for good (audit H3). It now reads as
    /// zero: the recall completes and suppression ends.
    #[tokio::test]
    async fn timed_recall_with_unusable_timings_completes_and_ends_suppression() {
        use crate::model::snapshot::CategoryTiming;

        let (engine, state, dirty) = setup_test_with_dirty().await;
        let fader = ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::Fader,
        };
        let mute = ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::Mute,
        };
        state
            .write()
            .await
            .update(fader.clone(), ParameterValue::Float(0.0));

        let mut channel_scope = ChannelScope::from_sections(
            ChannelId::Input(1),
            HashSet::from([ParameterSection::FaderMutePan]),
        );
        channel_scope.category_timings.insert(
            TimingCategory::Fader,
            CategoryTiming {
                pre_wait_secs: f32::NAN,
                fade_time_secs: f32::INFINITY,
            },
        );
        channel_scope.category_timings.insert(
            TimingCategory::Mute,
            CategoryTiming {
                pre_wait_secs: -1.0,
                fade_time_secs: f32::NAN,
            },
        );
        let scope = ScopeTemplate::new("Timed".into(), vec![channel_scope]);
        let values = HashMap::from([
            (fader, ParameterValue::Float(-5.0)),
            (mute, ParameterValue::Bool(true)),
        ]);
        let snapshot = Snapshot::new(
            "Snap".into(),
            scope,
            SnapshotData { values },
            SnapshotKind::ApplyOnSave,
        );
        let cue = crate::model::snapshot::Cue::new(1.0, "Cue".into()).with_snapshot_id(snapshot.id);

        let result = engine
            .recall_cue(&cue, Some(&snapshot), &no_palettes(), false)
            .await;

        assert!(!result.cancelled);
        assert!(result.parameters_sent >= 2, "{result:?}");
        assert!(!dirty.read().await.is_suppressed());
    }

    // ── The show's safe ─────────────────────────────────────────────────

    fn input_addr(ch: u16, parameter: ParameterPath) -> ParameterAddress {
        ParameterAddress {
            channel: ChannelId::Input(ch),
            parameter,
        }
    }

    /// A safe (switched on) holding back exactly these parameters.
    fn safe_of(cells: &[ParameterAddress]) -> ParameterSafe {
        let mut safe = ParameterSafe::default();
        for addr in cells {
            safe.channel_paths
                .entry(addr.channel.clone())
                .or_default()
                .insert(addr.parameter.clone());
        }
        safe
    }

    /// Snapshot storing a fader and a mute on Input 1, both in its scope.
    fn fader_and_mute_snapshot() -> (Snapshot, ParameterAddress, ParameterAddress) {
        let fader = input_addr(1, ParameterPath::Fader);
        let mute = input_addr(1, ParameterPath::Mute);
        let scope = ScopeTemplate::new(
            "s".into(),
            vec![ChannelScope::from_sections(
                ChannelId::Input(1),
                HashSet::from([ParameterSection::FaderMutePan]),
            )],
        );
        let values = HashMap::from([
            (fader.clone(), ParameterValue::Float(-5.0)),
            (mute.clone(), ParameterValue::Bool(true)),
        ]);
        let snapshot = Snapshot::new(
            "Snap".into(),
            scope,
            SnapshotData { values },
            SnapshotKind::ApplyOnSave,
        );
        (snapshot, fader, mute)
    }

    /// The safe overrides the scope: an in-scope parameter that is safed is
    /// not sent, and is sent again once the safe is switched off. The engine
    /// reads the shared handle at each recall, so the switch acts at once.
    #[tokio::test]
    async fn recall_leaves_a_safed_parameter_alone() {
        let (mut engine, state) = setup_test().await;
        let (snapshot, fader, mute) = fader_and_mute_snapshot();
        let shared = SharedParameterSafe::new(safe_of(std::slice::from_ref(&mute)));
        engine.set_parameter_safe(shared.clone());

        let result = engine
            .recall(&snapshot, &snapshot.scope, &no_palettes(), false)
            .await;
        assert_eq!(result.parameters_sent, 1);
        assert_eq!(
            result.parameters_skipped, 1,
            "the safed one counts as skipped"
        );
        {
            let st = state.read().await;
            assert_eq!(st.get(&fader), Some(&ParameterValue::Float(-5.0)));
            assert_eq!(st.get(&mute), None, "the safed parameter was not sent");
        }

        // Switched off: the matrix is kept but nothing is held back.
        let mut off = safe_of(std::slice::from_ref(&mute));
        off.enabled = false;
        shared.set(off);
        let result = engine
            .recall(&snapshot, &snapshot.scope, &no_palettes(), false)
            .await;
        assert_eq!(result.parameters_sent, 2);
        assert_eq!(
            state.read().await.get(&mute),
            Some(&ParameterValue::Bool(true))
        );
    }

    /// "Recall full" ignores the scope, not the safe.
    #[tokio::test]
    async fn recall_full_honours_the_safe() {
        let (mut engine, state) = setup_test().await;
        let (snapshot, fader, mute) = fader_and_mute_snapshot();
        engine.set_parameter_safe(SharedParameterSafe::new(safe_of(std::slice::from_ref(
            &fader,
        ))));

        let result = engine
            .recall(&snapshot, &snapshot.scope, &no_palettes(), true)
            .await;
        assert_eq!(result.parameters_sent, 1);
        let st = state.read().await;
        assert_eq!(st.get(&fader), None);
        assert_eq!(st.get(&mute), Some(&ParameterValue::Bool(true)));
    }

    /// A cue recall (instant path) honours the safe too.
    #[tokio::test]
    async fn cue_recall_honours_the_safe() {
        let (mut engine, state) = setup_test().await;
        let (snapshot, fader, mute) = fader_and_mute_snapshot();
        engine.set_parameter_safe(SharedParameterSafe::new(safe_of(std::slice::from_ref(
            &mute,
        ))));
        let cue = crate::model::snapshot::Cue::new(1.0, "Cue".into()).with_snapshot_id(snapshot.id);

        let result = engine
            .recall_cue(&cue, Some(&snapshot), &no_palettes(), false)
            .await;
        assert_eq!(result.parameters_sent, 1);
        let st = state.read().await;
        assert_eq!(st.get(&fader), Some(&ParameterValue::Float(-5.0)));
        assert_eq!(st.get(&mute), None);
    }

    /// The timed path (a scope with a fade) drops safed parameters before it
    /// groups them, so neither the fade nor the discrete sends touch them.
    #[tokio::test]
    async fn timed_cue_recall_honours_the_safe() {
        use crate::model::snapshot::CategoryTiming;

        let (mut engine, state) = setup_test().await;
        let fader = input_addr(1, ParameterPath::Fader);
        let mute = input_addr(1, ParameterPath::Mute);
        let pan = input_addr(1, ParameterPath::Pan);
        state
            .write()
            .await
            .update(fader.clone(), ParameterValue::Float(0.0));

        let mut channel_scope = ChannelScope::from_sections(
            ChannelId::Input(1),
            HashSet::from([ParameterSection::FaderMutePan]),
        );
        channel_scope.category_timings.insert(
            TimingCategory::Fader,
            CategoryTiming {
                pre_wait_secs: 0.0,
                fade_time_secs: 0.05,
            },
        );
        let scope = ScopeTemplate::new("Timed".into(), vec![channel_scope]);
        assert!(scope.has_any_category_timing());
        let values = HashMap::from([
            (fader.clone(), ParameterValue::Float(-5.0)),
            (mute.clone(), ParameterValue::Bool(true)),
            (pan.clone(), ParameterValue::Float(0.25)),
        ]);
        let snapshot = Snapshot::new(
            "Snap".into(),
            scope,
            SnapshotData { values },
            SnapshotKind::ApplyOnSave,
        );
        let cue = crate::model::snapshot::Cue::new(1.0, "Cue".into()).with_snapshot_id(snapshot.id);
        // Safe the faded parameter and one discrete one; the mute goes out.
        engine.set_parameter_safe(SharedParameterSafe::new(safe_of(&[
            fader.clone(),
            pan.clone(),
        ])));

        let result = engine
            .recall_cue(&cue, Some(&snapshot), &no_palettes(), false)
            .await;

        assert!(!result.cancelled);
        assert_eq!(result.parameters_sent, 1, "{result:?}");
        let st = state.read().await;
        assert_eq!(st.get(&mute), Some(&ParameterValue::Bool(true)));
        assert_eq!(
            st.get(&fader),
            Some(&ParameterValue::Float(0.0)),
            "the safed fader did not fade"
        );
        assert_eq!(st.get(&pan), None);
    }

    /// The look-ahead cache holds values resolved before the safe was read;
    /// the safe still applies to them.
    #[tokio::test]
    async fn cached_recall_honours_the_safe() {
        let (mut engine, state) = setup_test().await;
        let cache = Arc::new(crate::console::recall_cache::RecallCache::new());
        engine.set_recall_cache(cache.clone());
        let (scope, addr, snapshot) = fader_snapshot();
        let entry = marker_entry(&snapshot, &scope, cache.generation(), &addr);
        assert!(cache.replace_all(cache.generation(), vec![entry]));
        engine.set_parameter_safe(SharedParameterSafe::new(safe_of(std::slice::from_ref(
            &addr,
        ))));

        let result = engine
            .recall(&snapshot, &scope, &no_palettes(), false)
            .await;
        assert_eq!(result.parameters_sent, 0);
        assert_eq!(result.parameters_skipped, 1);
        assert_eq!(state.read().await.get(&addr), None);
    }

    /// A value from a linked palette is sent whatever the scope, but not when
    /// it is safed. And a palette with a safed value is not recorded as being
    /// on the desk: once the safe is off, the next recall sends it instead of
    /// skipping the palette as unchanged.
    #[tokio::test]
    async fn safed_palette_value_is_held_back_then_sent_once_the_safe_is_off() {
        let (mut engine, state) = setup_test().await;
        let channel = ChannelId::Input(5);
        let palette = eq_palette(channel.clone());
        let pid = palette.id;
        let palettes = HashMap::from([(pid, palette)]);
        let snap = snap_linking(&channel, pid);
        let gain = input_addr(5, ParameterPath::EqBandGain(1));
        let enabled = input_addr(5, ParameterPath::EqEnabled);
        let shared = SharedParameterSafe::new(safe_of(std::slice::from_ref(&gain)));
        engine.set_parameter_safe(shared.clone());

        let r1 = engine.recall(&snap, &snap.scope, &palettes, false).await;
        assert_eq!(r1.parameters_sent, 1, "only the palette value not safed");
        {
            let st = state.read().await;
            assert_eq!(st.get(&enabled), Some(&ParameterValue::Bool(true)));
            assert_eq!(st.get(&gain), None);
        }

        shared.set(ParameterSafe::default());
        let r2 = engine.recall(&snap, &snap.scope, &palettes, false).await;
        assert!(
            r2.parameters_sent >= 1,
            "the palette must not be skipped as already on the desk: {r2:?}"
        );
        assert_eq!(
            state.read().await.get(&gain),
            Some(&ParameterValue::Float(3.0))
        );

        // With nothing safed the palette is now fully on the desk, and the
        // usual skip applies again.
        let r3 = engine.recall(&snap, &snap.scope, &palettes, false).await;
        assert_eq!(r3.parameters_sent, 0);
    }

    /// A superseded recall's end-values are handed to its successor. One
    /// that is safed is left out, whether it was safed before the superseded
    /// recall planned it or after.
    #[tokio::test]
    async fn snap_through_does_not_send_a_safed_parameter() {
        let (mut engine, state) = setup_test().await;
        let a_addr = input_addr(1, ParameterPath::Fader);
        let c_addr = input_addr(3, ParameterPath::Fader);
        let shared = SharedParameterSafe::new(safe_of(std::slice::from_ref(&a_addr)));
        engine.set_parameter_safe(shared.clone());
        let engine = Arc::new(engine);

        // Safed BEFORE planning: recall A queues behind the gate, B supersedes
        // it, and A's hand-off must not carry its safed fader.
        let snap_a = fader_snap(1, -5.0);
        let snap_b = fader_snap(2, -7.0);
        let gate_guard = engine.recall_gate.clone().lock_owned().await;
        let e1 = engine.clone();
        let sa = snap_a.clone();
        let h1 =
            tokio::spawn(async move { e1.recall(&sa, &sa.scope, &no_palettes(), false).await });
        tokio::time::sleep(Duration::from_millis(80)).await;
        let e2 = engine.clone();
        let sb = snap_b.clone();
        let h2 =
            tokio::spawn(async move { e2.recall(&sb, &sb.scope, &no_palettes(), false).await });
        tokio::time::sleep(Duration::from_millis(80)).await;
        drop(gate_guard);
        assert!(h1.await.unwrap().cancelled);
        let r2 = h2.await.unwrap();
        assert_eq!(r2.parameters_sent, 1, "only the successor's own fader");
        assert_eq!(state.read().await.get(&a_addr), None);

        // Safed AFTER planning: a plan left behind holds Input 3's fader, then
        // it is safed, then the next recall picks the plan up.
        engine.automation_override.plan_unsent(
            None,
            None,
            &[(c_addr.clone(), ParameterValue::Float(-3.0))],
        );
        shared.set(safe_of(std::slice::from_ref(&c_addr)));
        let r3 = engine
            .recall(&snap_b, &snap_b.scope, &no_palettes(), false)
            .await;
        assert_eq!(r3.parameters_sent, 1);
        assert_eq!(state.read().await.get(&c_addr), None);
    }

    /// Undo puts back what the last recall changed, except a parameter safed
    /// since: that one stays as it is now.
    #[tokio::test]
    async fn undo_leaves_a_parameter_safed_since_the_recall() {
        let (mut engine, state) = setup_test().await;
        let (snapshot, fader, mute) = fader_and_mute_snapshot();
        let shared = SharedParameterSafe::default();
        engine.set_parameter_safe(shared.clone());
        {
            let mut st = state.write().await;
            st.update(fader.clone(), ParameterValue::Float(0.0));
            st.update(mute.clone(), ParameterValue::Bool(false));
        }

        let result = engine
            .recall(&snapshot, &snapshot.scope, &no_palettes(), false)
            .await;
        assert_eq!(result.parameters_sent, 2);

        shared.set(safe_of(std::slice::from_ref(&fader)));
        let undone = engine.undo_recall().await.expect("an undo was stored");
        assert_eq!(undone.parameters_sent, 1);
        assert_eq!(undone.parameters_skipped, 1);
        let st = state.read().await;
        assert_eq!(st.get(&mute), Some(&ParameterValue::Bool(false)));
        assert_eq!(
            st.get(&fader),
            Some(&ParameterValue::Float(-5.0)),
            "the safed fader keeps the recalled value"
        );
    }

    /// The palette Revert button is not a recall: it sends the palette's
    /// stored values, safed or not.
    #[tokio::test]
    async fn palette_revert_ignores_the_safe() {
        let (mut engine, _state) = setup_test().await;
        let palette = eq_palette(ChannelId::Input(5));
        engine.set_parameter_safe(SharedParameterSafe::new(safe_of(&[input_addr(
            5,
            ParameterPath::EqBandGain(1),
        )])));
        assert_eq!(engine.reload_palette(&palette).await, 2);
    }

    /// A cue's external triggers go out at GO, not once its fades end: a
    /// 2 s fade used to hold QLab's GO back for the whole 2 s.
    #[tokio::test]
    async fn timed_cue_fires_its_triggers_at_go() {
        use crate::model::cue_trigger::{CueTrigger, TriggerAction};
        use crate::model::snapshot::CategoryTiming;

        let (mut engine, state) = setup_test().await;
        let sink = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = sink.local_addr().unwrap().port();
        let cue_mgr = Arc::new(RwLock::new(crate::console::cue_manager::CueManager::new(
            Default::default(),
        )));
        engine.set_trigger_dispatcher(crate::console::trigger_dispatcher::TriggerDispatcher::new(
            crate::console::midi_engine::MidiEngine::new(),
            cue_mgr,
            None,
        ));
        let engine = Arc::new(engine);

        let fader = ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::Fader,
        };
        state
            .write()
            .await
            .update(fader.clone(), ParameterValue::Float(0.0));
        let mut channel_scope = ChannelScope::from_sections(
            ChannelId::Input(1),
            HashSet::from([ParameterSection::FaderMutePan]),
        );
        channel_scope.category_timings.insert(
            TimingCategory::Fader,
            CategoryTiming {
                pre_wait_secs: 0.0,
                fade_time_secs: 2.0,
            },
        );
        let scope = ScopeTemplate::new("Timed".into(), vec![channel_scope]);
        let snapshot = Snapshot::new(
            "Snap".into(),
            scope,
            SnapshotData {
                values: HashMap::from([(fader, ParameterValue::Float(-10.0))]),
            },
            SnapshotKind::ApplyOnSave,
        );
        let mut cue =
            crate::model::snapshot::Cue::new(1.0, "Cue".into()).with_snapshot_id(snapshot.id);
        cue.triggers.push(CueTrigger::new(TriggerAction::Osc {
            target_id: None,
            host: Some("127.0.0.1".into()),
            port: Some(port),
            path: "/go".into(),
            args: vec![],
        }));

        let started = std::time::Instant::now();
        let recall = {
            let engine = engine.clone();
            tokio::spawn(async move {
                engine
                    .recall_cue(&cue, Some(&snapshot), &no_palettes(), false)
                    .await
            })
        };
        let mut buf = [0u8; 64];
        tokio::time::timeout(std::time::Duration::from_secs(1), sink.recv(&mut buf))
            .await
            .expect("the trigger arrives before the 2 s fade ends")
            .unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        assert!(!recall.await.unwrap().cancelled);
    }

    // ── Integration tests: trigger → resolve → recall ──────────────

    use crate::console::cue_manager::CueManager;
    use crate::osc::trigger_listener::{TriggerEvent, parse_trigger_message};
    use rosc::OscType;

    #[tokio::test]
    async fn trigger_recall_by_name_end_to_end() {
        let (engine, state) = setup_test().await;

        // Live state: Fader at 0 dB
        let addr = ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::Fader,
        };
        state
            .write()
            .await
            .update(addr.clone(), ParameterValue::Float(0.0));

        // Snapshot with Fader at -10 dB
        let mut data = SnapshotData::new();
        data.values.insert(addr, ParameterValue::Float(-10.0));
        let scope = ScopeTemplate::new(
            "S".into(),
            vec![ChannelScope::from_sections(
                ChannelId::Input(1),
                HashSet::from([ParameterSection::FaderMutePan]),
            )],
        );
        let snapshot = Snapshot::new("Verse 1".into(), scope, data, SnapshotKind::ApplyOnSave);

        let mut cue_mgr = CueManager::new(CueList::default());
        cue_mgr.add_snapshot(snapshot);

        // Parse trigger
        let src: SocketAddr = "127.0.0.1:9000".parse().unwrap();
        let event = parse_trigger_message(
            crate::osc::SNAPSHOT_RECALL_ADDR,
            &[OscType::String("Verse 1".into())],
            src,
        )
        .unwrap();
        let TriggerEvent::SnapshotRecall {
            identifier,
            ignore_scope,
        } = event
        else {
            panic!("expected SnapshotRecall");
        };
        assert!(!ignore_scope);

        // Resolve and recall
        let resolved = cue_mgr.resolve_snapshot(&identifier).unwrap();
        let result = engine
            .recall(resolved, &resolved.scope, &no_palettes(), ignore_scope)
            .await;
        assert_eq!(result.parameters_sent, 1);
    }

    #[tokio::test]
    async fn trigger_recall_by_uuid_end_to_end() {
        let (engine, state) = setup_test().await;

        let addr = ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::Fader,
        };
        state
            .write()
            .await
            .update(addr.clone(), ParameterValue::Float(0.0));

        let mut data = SnapshotData::new();
        data.values.insert(addr, ParameterValue::Float(-10.0));
        let scope = ScopeTemplate::new(
            "S".into(),
            vec![ChannelScope::from_sections(
                ChannelId::Input(1),
                HashSet::from([ParameterSection::FaderMutePan]),
            )],
        );
        let snapshot = Snapshot::new("Verse 1".into(), scope, data, SnapshotKind::ApplyOnSave);
        let uuid_str = snapshot.id.to_string();

        let mut cue_mgr = CueManager::new(CueList::default());
        cue_mgr.add_snapshot(snapshot);

        // Parse with UUID identifier
        let src: SocketAddr = "127.0.0.1:9000".parse().unwrap();
        let event = parse_trigger_message(
            crate::osc::SNAPSHOT_RECALL_ADDR,
            &[OscType::String(uuid_str)],
            src,
        )
        .unwrap();
        let TriggerEvent::SnapshotRecall { identifier, .. } = event else {
            panic!("expected SnapshotRecall");
        };

        let resolved = cue_mgr.resolve_snapshot(&identifier).unwrap();
        let result = engine
            .recall(resolved, &resolved.scope, &no_palettes(), false)
            .await;
        assert_eq!(result.parameters_sent, 1);
    }

    #[tokio::test]
    async fn trigger_recall_unknown_resolves_to_none() {
        let src: SocketAddr = "127.0.0.1:9000".parse().unwrap();
        let event = parse_trigger_message(
            crate::osc::SNAPSHOT_RECALL_ADDR,
            &[OscType::String("NonExistent".into())],
            src,
        )
        .unwrap();
        let TriggerEvent::SnapshotRecall { identifier, .. } = event else {
            panic!("expected SnapshotRecall");
        };

        let cue_mgr = CueManager::new(CueList::default());
        assert!(cue_mgr.resolve_snapshot(&identifier).is_none());
    }

    #[tokio::test]
    async fn trigger_recall_full_sends_out_of_scope_params() {
        let (engine, state) = setup_test().await;

        let fader_addr = ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::Fader,
        };
        let eq_addr = ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::EqEnabled,
        };
        {
            let mut st = state.write().await;
            st.update(fader_addr.clone(), ParameterValue::Float(0.0));
            st.update(eq_addr.clone(), ParameterValue::Bool(false));
        }

        // Snapshot stores both Fader and EqEnabled, but scope only covers Fader.
        let mut data = SnapshotData::new();
        data.values.insert(fader_addr, ParameterValue::Float(-10.0));
        data.values.insert(eq_addr, ParameterValue::Bool(true));
        let scope = ScopeTemplate::new(
            "S".into(),
            vec![ChannelScope::from_sections(
                ChannelId::Input(1),
                HashSet::from([ParameterSection::FaderMutePan]),
            )],
        );
        let snapshot = Snapshot::new("Verse 1".into(), scope, data, SnapshotKind::ApplyOnSave);

        let mut cue_mgr = CueManager::new(CueList::default());
        cue_mgr.add_snapshot(snapshot);

        // Parse /snapshot/recall_full → ignore_scope = true
        let src: SocketAddr = "127.0.0.1:9000".parse().unwrap();
        let event = parse_trigger_message(
            crate::osc::SNAPSHOT_RECALL_FULL_ADDR,
            &[OscType::String("Verse 1".into())],
            src,
        )
        .unwrap();
        let TriggerEvent::SnapshotRecall {
            identifier,
            ignore_scope,
        } = event
        else {
            panic!("expected SnapshotRecall");
        };
        assert!(ignore_scope);

        let resolved = cue_mgr.resolve_snapshot(&identifier).unwrap();
        let result = engine
            .recall(resolved, &resolved.scope, &no_palettes(), ignore_scope)
            .await;
        // Both params sent (ignore_scope bypasses the Fader-only scope).
        assert_eq!(result.parameters_sent, 2);
    }

    #[tokio::test]
    async fn trigger_cue_fire_recalls_linked_snapshot() {
        let (engine, state) = setup_test().await;

        let addr = ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::Fader,
        };
        state
            .write()
            .await
            .update(addr.clone(), ParameterValue::Float(0.0));

        let mut data = SnapshotData::new();
        data.values.insert(addr, ParameterValue::Float(-10.0));
        let scope = ScopeTemplate::new(
            "S".into(),
            vec![ChannelScope::from_sections(
                ChannelId::Input(1),
                HashSet::from([ParameterSection::FaderMutePan]),
            )],
        );
        let snapshot = Snapshot::new("Verse 1".into(), scope, data, SnapshotKind::ApplyOnSave);
        let snap_id = snapshot.id;

        let mut cue_mgr = CueManager::new(CueList::default());
        cue_mgr.add_snapshot(snapshot);

        let cue = crate::model::snapshot::Cue::new(1.0, "Cue 1".into()).with_snapshot_id(snap_id);
        cue_mgr.add_cue(cue.clone());

        // Parse /cue/fire 1.0
        let src: SocketAddr = "127.0.0.1:9000".parse().unwrap();
        let event = parse_trigger_message("/cue/fire", &[OscType::Float(1.0)], src).unwrap();
        let TriggerEvent::FireCue(number) = event else {
            panic!("expected FireCue");
        };

        // Resolve cue → snapshot (mirrors main.rs dispatch)
        let fired_cue = cue_mgr.fire_cue_number(number).unwrap().clone();
        let snapshot = cue_mgr
            .snapshots
            .get(&fired_cue.snapshot_id.unwrap())
            .unwrap();
        let result = engine
            .recall_cue(&fired_cue, Some(snapshot), &no_palettes(), false)
            .await;
        assert_eq!(result.parameters_sent, 1);
    }

    // ─── cancellable_pre_wait + effective_fade_start ────────────────────

    use crate::console::automation_registry::AutomationRegistry;

    fn fader_addr(ch: u16) -> ParameterAddress {
        ParameterAddress {
            channel: ChannelId::Input(ch),
            parameter: ParameterPath::Fader,
        }
    }

    #[tokio::test]
    async fn cancellable_pre_wait_single_addr_returns_early() {
        let reg: AutomationOverride = Arc::new(AutomationRegistry::new());
        let g = reg.begin_recall();
        let a = fader_addr(1);
        reg.register(&a, g, Duration::from_secs(5));

        // Override the only address shortly after the pre-wait starts; the wait
        // must then return well before its nominal 5 s.
        let reg2 = reg.clone();
        let a2 = a.clone();
        tokio::spawn(async move {
            sleep(Duration::from_millis(30)).await;
            reg2.maybe_override(&a2, &ParameterValue::Float(0.0));
        });

        let never = CancellationToken::new();
        let r = tokio::time::timeout(
            Duration::from_millis(500),
            cancellable_pre_wait(Duration::from_secs(5), &[a], &Some(reg), g, &never),
        )
        .await;
        assert!(r.is_ok(), "pre-wait should return early after override");
    }

    #[tokio::test]
    async fn cancellable_pre_wait_multi_addr_waits_for_all() {
        let reg: AutomationOverride = Arc::new(AutomationRegistry::new());
        let g = reg.begin_recall();
        let a1 = fader_addr(1);
        let a2 = fader_addr(2);
        reg.register(&a1, g, Duration::from_secs(5));
        reg.register(&a2, g, Duration::from_secs(5));

        // Override only one address: the group still has an active member, so
        // the pre-wait must NOT return early.
        let never = CancellationToken::new();
        reg.maybe_override(&a1, &ParameterValue::Float(0.0));
        let early = tokio::time::timeout(
            Duration::from_millis(120),
            cancellable_pre_wait(
                Duration::from_secs(5),
                &[a1.clone(), a2.clone()],
                &Some(reg.clone()),
                g,
                &never,
            ),
        )
        .await;
        assert!(
            early.is_err(),
            "should still be waiting while one addr is active"
        );

        // Override the second too → now it returns promptly.
        reg.maybe_override(&a2, &ParameterValue::Float(0.0));
        let done = tokio::time::timeout(
            Duration::from_millis(200),
            cancellable_pre_wait(Duration::from_secs(5), &[a1, a2], &Some(reg), g, &never),
        )
        .await;
        assert!(done.is_ok(), "should return once all addrs are overridden");
    }

    #[tokio::test]
    async fn cancellable_pre_wait_no_registry_is_plain_sleep() {
        let start = Instant::now();
        let never = CancellationToken::new();
        cancellable_pre_wait(
            Duration::from_millis(60),
            &[fader_addr(1)],
            &None,
            0,
            &never,
        )
        .await;
        assert!(
            start.elapsed() >= Duration::from_millis(55),
            "should sleep ~full pre-wait"
        );
    }

    #[tokio::test]
    async fn cancellable_pre_wait_zero_is_noop() {
        let start = Instant::now();
        let never = CancellationToken::new();
        cancellable_pre_wait(Duration::ZERO, &[fader_addr(1)], &None, 0, &never).await;
        assert!(
            start.elapsed() < Duration::from_millis(20),
            "zero pre-wait returns immediately"
        );
    }

    #[tokio::test]
    async fn cancellable_pre_wait_superseded_recall_returns_early() {
        // A newer recall cancelling the root token must cut the pre-wait
        // short even while every address is still registered ("latest wins").
        let reg: AutomationOverride = Arc::new(AutomationRegistry::new());
        let g = reg.begin_recall();
        let a = fader_addr(1);
        reg.register(&a, g, Duration::from_secs(5));

        let token = CancellationToken::new();
        let t2 = token.clone();
        tokio::spawn(async move {
            sleep(Duration::from_millis(30)).await;
            t2.cancel();
        });

        let r = tokio::time::timeout(
            Duration::from_millis(500),
            cancellable_pre_wait(Duration::from_secs(5), &[a], &Some(reg), g, &token),
        )
        .await;
        assert!(r.is_ok(), "pre-wait should return early once superseded");
    }

    #[tokio::test]
    async fn cancellable_pre_wait_newer_generation_returns_early() {
        // A successor re-registering the same address under a NEWER generation
        // must release the old recall's pre-wait (it no longer owns the addr).
        let reg: AutomationOverride = Arc::new(AutomationRegistry::new());
        let g1 = reg.begin_recall();
        let a = fader_addr(1);
        reg.register(&a, g1, Duration::from_secs(5));

        let reg2 = reg.clone();
        let a2 = a.clone();
        tokio::spawn(async move {
            sleep(Duration::from_millis(30)).await;
            let g2 = reg2.begin_recall();
            reg2.register(&a2, g2, Duration::from_secs(5));
        });

        let never = CancellationToken::new();
        let r = tokio::time::timeout(
            Duration::from_millis(500),
            cancellable_pre_wait(Duration::from_secs(5), &[a], &Some(reg), g1, &never),
        )
        .await;
        assert!(
            r.is_ok(),
            "pre-wait must end when the address belongs to a newer generation"
        );
    }

    #[test]
    fn effective_fade_start_fader_none_defaults_to_inf() {
        assert_eq!(
            effective_fade_start(&None, &ParameterPath::Fader),
            Some(ParameterValue::Float(FADER_INF_DB))
        );
        assert_eq!(
            effective_fade_start(&None, &ParameterPath::SendLevel(1)),
            Some(ParameterValue::Float(FADER_INF_DB))
        );
    }

    #[test]
    fn effective_fade_start_non_fader_none_stays_none() {
        assert_eq!(
            effective_fade_start(&None, &ParameterPath::EqBandGain(1)),
            None
        );
    }

    #[test]
    fn effective_fade_start_some_passes_through() {
        assert_eq!(
            effective_fade_start(&Some(ParameterValue::Float(-20.0)), &ParameterPath::Fader),
            Some(ParameterValue::Float(-20.0))
        );
    }

    // ─── Fade-start selection (re-read live value after the pre-wait) ────
    //
    // exec_group needs a live OscSender to drive directly, but the load-bearing
    // new logic is the pure selection rule it applies:
    //   effective_fade_start(&fresh.or_else(|| captured.clone()), &param)
    // These pin that composition: fresh live value wins, then the recall-time
    // capture, then the fader −inf floor.

    #[test]
    fn fresh_live_value_preferred_over_recall_capture() {
        let captured = Some(ParameterValue::Float(-30.0)); // stale, recall-time
        let fresh = Some(ParameterValue::Float(-6.0)); // live, post-pre-wait
        let start =
            effective_fade_start(&fresh.or_else(|| captured.clone()), &ParameterPath::Fader);
        assert_eq!(start, Some(ParameterValue::Float(-6.0)));
    }

    #[test]
    fn falls_back_to_recall_capture_on_mirror_miss() {
        let captured = Some(ParameterValue::Float(-30.0));
        let fresh: Option<ParameterValue> = None; // mirror miss after pre-wait
        let start =
            effective_fade_start(&fresh.or_else(|| captured.clone()), &ParameterPath::Fader);
        assert_eq!(start, Some(ParameterValue::Float(-30.0)));
    }

    #[test]
    fn double_miss_fader_floors_to_inf() {
        let captured: Option<ParameterValue> = None;
        let fresh: Option<ParameterValue> = None;
        let start =
            effective_fade_start(&fresh.or_else(|| captured.clone()), &ParameterPath::Fader);
        assert_eq!(start, Some(ParameterValue::Float(FADER_INF_DB)));
    }

    // ── Overlapping recalls ─────────────────────────────────────────

    /// Snapshot of fader values; `fade` puts a fader fade on some channels.
    fn audit_snap(name: &str, vals: &[(u16, f32)], fade: &[(u16, f32)]) -> Snapshot {
        let scopes = vals
            .iter()
            .map(|(ch, _)| {
                let mut s = ChannelScope::from_sections(
                    ChannelId::Input(*ch),
                    HashSet::from([ParameterSection::FaderMutePan]),
                );
                if let Some((_, secs)) = fade.iter().find(|(c, _)| c == ch) {
                    s.category_timings.insert(
                        TimingCategory::Fader,
                        crate::model::snapshot::CategoryTiming {
                            pre_wait_secs: 0.0,
                            fade_time_secs: *secs,
                        },
                    );
                }
                s
            })
            .collect();
        let values = vals
            .iter()
            .map(|(ch, db)| (fader_addr(*ch), ParameterValue::Float(*db)))
            .collect();
        Snapshot::new(
            name.into(),
            ScopeTemplate::new(name.into(), scopes),
            SnapshotData { values },
            SnapshotKind::ApplyOnSave,
        )
    }

    fn audit_go(
        engine: &Arc<SnapshotEngine>,
        snap: &Snapshot,
    ) -> tokio::task::JoinHandle<RecallResult> {
        let (engine, snap) = (engine.clone(), snap.clone());
        let cue =
            crate::model::snapshot::Cue::new(1.0, snap.name.clone()).with_snapshot_id(snap.id);
        tokio::spawn(async move {
            engine
                .recall_cue(&cue, Some(&snap), &no_palettes(), false)
                .await
        })
    }

    async fn audit_level(state: &Arc<RwLock<ConsoleState>>, ch: u16) -> f32 {
        match state.read().await.get(&fader_addr(ch)) {
            Some(ParameterValue::Float(v)) => *v,
            other => panic!("ch {ch}: {other:?}"),
        }
    }

    async fn audit_seed(state: &Arc<RwLock<ConsoleState>>, vals: &[(u16, f32)]) {
        for (ch, db) in vals {
            state
                .write()
                .await
                .update(fader_addr(*ch), ParameterValue::Float(*db));
        }
    }

    #[tokio::test]
    async fn snap_through_keeps_hands_on_moves() {
        use crate::console::inbound::{InboundSource, apply_inbound_parameter};
        let (mut engine, state) = setup_test().await;
        let registry: AutomationOverride =
            Arc::new(crate::console::automation_registry::AutomationRegistry::new());
        engine.set_automation_override(registry.clone());
        let engine = Arc::new(engine);
        let mut daemon =
            crate::console::connection::test_support::daemon_with_state(state.clone()).await;
        daemon.automation_override = Some(registry);

        audit_seed(&state, &[(1, -20.0), (23, 0.0), (24, 0.0), (30, 0.0)]).await;
        // Ch 1 lands at once; 23 and 24 fade for 3 s.
        let cue1 = audit_snap(
            "One",
            &[(1, -5.0), (23, -30.0), (24, -30.0)],
            &[(23, 3.0), (24, 3.0)],
        );
        let cue2 = audit_snap("Two", &[(30, -7.0)], &[]);
        let h1 = audit_go(&engine, &cue1);
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!(audit_level(&state, 1).await, -5.0, "control: ch 1 landed");

        // The desk reports two operator moves: a landed fader, and one mid-fade.
        for (ch, db) in [(1, -40.0), (23, -55.0)] {
            apply_inbound_parameter(
                &daemon,
                &fader_addr(ch),
                &ParameterValue::Float(db),
                InboundSource::GpOsc,
            )
            .await;
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(!h1.is_finished(), "control: cue 1 is still fading ch 24");
        let before = (audit_level(&state, 1).await, audit_level(&state, 23).await);
        assert_eq!(
            before,
            (-40.0, -55.0),
            "control: the running recall respects both hands-on moves"
        );

        let r2 = audit_go(&engine, &cue2).await.unwrap();
        assert!(h1.await.unwrap().cancelled);
        assert_eq!(audit_level(&state, 30).await, -7.0, "control: cue 2 ran");
        let after = (audit_level(&state, 1).await, audit_level(&state, 23).await);
        assert_eq!(
            after, before,
            "cue 2 (ch 30 only) moved ch 1 / ch 23 off the operator's levels; {r2:?}"
        );
    }

    /// `row` None: a trigger-only cue. Some: a console-row-only cue.
    /// Returns (cue 1 result, ch 1 once cue 1 is over, ch 1 after cue 3).
    async fn audit_recall_3_run(row: Option<i32>, with_cue2: bool) -> (RecallResult, f32, f32) {
        use crate::model::cue_trigger::{CueTrigger, TriggerAction};
        let (engine, state) = setup_test().await;
        let engine = Arc::new(engine);
        audit_seed(&state, &[(1, 0.0), (3, 0.0)]).await;
        let h1 = audit_go(&engine, &audit_snap("One", &[(1, -30.0)], &[(1, 1.5)]));
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!h1.is_finished());

        if with_cue2 {
            let mut cue2 = crate::model::snapshot::Cue::new(2.0, "Two".into());
            cue2.console_snapshot = row;
            if row.is_none() {
                cue2.triggers.push(CueTrigger::new(TriggerAction::Osc {
                    target_id: None,
                    host: Some("127.0.0.1".into()),
                    port: Some(1),
                    path: "/go".into(),
                    args: vec![],
                }));
            }
            engine.recall_cue(&cue2, None, &no_palettes(), false).await;
        }
        let r1 = h1.await.unwrap();
        let settled = audit_level(&state, 1).await;

        // The operator mixes on by hand; the show is even switched.
        audit_seed(&state, &[(1, -12.0)]).await;
        engine.clear_undo().await;
        audit_go(&engine, &audit_snap("Three", &[(3, -7.0)], &[]))
            .await
            .unwrap();
        assert_eq!(audit_level(&state, 3).await, -7.0, "control: cue 3 ran");
        (r1, settled, audit_level(&state, 1).await)
    }

    #[tokio::test]
    async fn cue_without_snapshot_leaves_the_fade_and_no_stale_plan() {
        let (r, settled, later) = audit_recall_3_run(None, false).await;
        assert_eq!(
            (r.cancelled, settled, later),
            (false, -30.0, -12.0),
            "control: without the snapshot-less cue nothing goes wrong"
        );
        let trigger_only = audit_recall_3_run(None, true).await;
        let row_only = audit_recall_3_run(Some(4), true).await;
        println!("trigger-only: {trigger_only:?}\nrow-only: {row_only:?}");
        assert_eq!(
            (trigger_only.2, row_only.2),
            (-12.0, -12.0),
            "cue 3 (ch 3 only) sent cue 1's old value to ch 1 (trigger-only, row-only)"
        );
        assert_eq!(
            (trigger_only.0.cancelled, trigger_only.1),
            (false, -30.0),
            "a trigger-only cue must not stop the running fade"
        );
    }

    /// Cue A (ch 1 instant) completes, then cue B (ch 2 fade, ch 3 instant) is
    /// undone, either while it fades or once done. Returns ch 1, 2, 3.
    async fn audit_recall_6_run(let_b_finish: bool) -> (f32, f32, f32) {
        let (engine, state) = setup_test().await;
        let engine = Arc::new(engine);
        audit_seed(&state, &[(1, 0.0), (2, 0.0), (3, 0.0)]).await;
        audit_go(&engine, &audit_snap("A", &[(1, -5.0)], &[]))
            .await
            .unwrap();
        let mut b = audit_go(
            &engine,
            &audit_snap("B", &[(2, -30.0), (3, -9.0)], &[(2, 1.5)]),
        );
        if let_b_finish {
            (&mut b).await.unwrap();
        } else {
            tokio::time::sleep(Duration::from_millis(500)).await;
            assert!(!b.is_finished());
            assert_eq!(audit_level(&state, 3).await, -9.0, "control: ch 3 landed");
        }
        println!("undo label: {:?}", engine.undo_label());
        engine.undo_recall().await.expect("an undo is offered");
        if !let_b_finish {
            b.await.unwrap();
        }
        (
            audit_level(&state, 1).await,
            audit_level(&state, 2).await,
            audit_level(&state, 3).await,
        )
    }

    #[tokio::test]
    async fn undo_during_a_fade_undoes_the_running_cue() {
        assert_eq!(
            audit_recall_6_run(true).await,
            (-5.0, 0.0, 0.0),
            "control: undo after the fade reverts cue B only"
        );

        // First recall of a session: is undo on offer while it fades?
        let (engine, state) = setup_test().await;
        let engine = Arc::new(engine);
        audit_seed(&state, &[(2, 0.0)]).await;
        let h = audit_go(&engine, &audit_snap("First", &[(2, -30.0)], &[(2, 1.0)]));
        tokio::time::sleep(Duration::from_millis(400)).await;
        let offered_mid_fade = engine.has_undo();
        h.await.unwrap();
        println!(
            "first recall: has_undo mid-fade {offered_mid_fade}, after {}",
            engine.has_undo()
        );

        assert_eq!(
            audit_recall_6_run(false).await,
            (-5.0, 0.0, 0.0),
            "undo during cue B's fade must put B's channels back and leave cue A's \
             (ch 1, ch 2, ch 3)"
        );
        assert!(offered_mid_fade, "undo is offered during the first fade");
    }

    /// Undoing a cue that cut another short leaves that other one played: it
    /// goes where those faders were heading, not where they had got to.
    #[tokio::test]
    async fn undo_after_cutting_a_fade_short_returns_to_the_end_of_that_cue() {
        let (engine, state) = setup_test().await;
        let engine = Arc::new(engine);
        audit_seed(&state, &[(1, 0.0), (2, 0.0), (3, 0.0)]).await;
        let first = audit_go(
            &engine,
            &audit_snap("B", &[(1, -30.0), (2, -20.0)], &[(1, 5.0), (2, 5.0)]),
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        audit_go(&engine, &audit_snap("C", &[(1, -9.0), (3, -7.0)], &[]))
            .await
            .unwrap();
        assert!(first.await.unwrap().cancelled);
        assert_eq!(audit_level(&state, 2).await, -20.0, "B is completed");
        assert_eq!(engine.undo_label().as_deref(), Some("Undo 'C'"));

        engine.undo_recall().await.unwrap();
        let after = [
            audit_level(&state, 1).await,
            audit_level(&state, 2).await,
            audit_level(&state, 3).await,
        ];
        assert_eq!(after, [-30.0, -20.0, 0.0]);
    }

    /// Disconnect ends a running fade.
    #[tokio::test]
    async fn a_fade_ends_with_the_connection() {
        let (mut engine, state) = setup_test().await;
        let connection = CancellationToken::new();
        engine.set_connection_token(connection.clone());
        let engine = Arc::new(engine);
        audit_seed(&state, &[(1, 0.0)]).await;
        let cue = audit_go(&engine, &audit_snap("One", &[(1, -60.0)], &[(1, 20.0)]));
        tokio::time::sleep(Duration::from_millis(300)).await;
        connection.cancel();
        let result = tokio::time::timeout(Duration::from_secs(1), cue)
            .await
            .expect("ends at once")
            .unwrap();
        assert!(result.cancelled);
        assert!(audit_level(&state, 1).await > -10.0);
    }

    /// While a cue fades, a move the operator makes is saved with it, and a
    /// ganged fader leaves its own fade together with the one that was moved.
    #[tokio::test]
    async fn moves_made_during_a_fade_count() {
        use crate::console::inbound::{InboundSource, apply_inbound_parameter};
        let (mut engine, state, dirty, cues, _auto) = setup_auto_save().await;
        let registry = AutomationOverride::default();
        engine.set_automation_override(registry.clone());
        let engine = Arc::new(engine);
        let mut daemon =
            crate::console::connection::test_support::daemon_with_state(state.clone()).await;
        daemon.automation_override = Some(registry);
        daemon.dirty_tracker = dirty.clone();
        daemon
            .gang_manager
            .write()
            .await
            .add_group(crate::model::gang::GangGroup::new(
                "pair".into(),
                vec![ChannelId::Input(1), ChannelId::Input(2)],
                HashSet::from([ParameterSection::FaderMutePan]),
            ));

        audit_seed(&state, &[(1, 0.0), (2, 0.0), (3, 0.0), (4, 0.0)]).await;
        let one = audit_snap(
            "One",
            &[(1, -30.0), (2, -30.0), (3, -30.0), (4, -5.0)],
            &[(1, 2.0), (2, 2.0), (3, 2.0)],
        );
        cues.write().await.add_snapshot(one.clone());
        let first = audit_go(&engine, &one);
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(cues.read().await.last_recalled(), Some(one.id));

        for (ch, db) in [(4, -12.0), (1, -3.0)] {
            apply_inbound_parameter(
                &daemon,
                &fader_addr(ch),
                &ParameterValue::Float(db),
                InboundSource::GpOsc,
            )
            .await;
        }
        let follower = audit_level(&state, 2).await;
        assert!(!first.await.unwrap().cancelled);
        assert_eq!(audit_level(&state, 3).await, -30.0, "control: the fade ran");
        assert_eq!(audit_level(&state, 1).await, -3.0);
        assert_eq!(audit_level(&state, 2).await, follower, "left its fade");

        audit_go(&engine, &audit_snap("Two", &[(9, -7.0)], &[]))
            .await
            .unwrap();
        let mgr = cues.read().await;
        let saved = &mgr.snapshots[&one.id].data.values;
        assert_eq!(saved[&fader_addr(4)], ParameterValue::Float(-12.0));
        assert_eq!(saved[&fader_addr(1)], ParameterValue::Float(-3.0));
    }

    /// The path and value of everything the desk gets, in order.
    async fn recorded_engine() -> (
        Arc<SnapshotEngine>,
        Arc<RwLock<ConsoleState>>,
        Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let desk = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let local: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let client = OscClient::new(local, desk.local_addr().unwrap(), None)
            .await
            .unwrap();
        let (sender, _rx) = client.into_parts();
        let state = Arc::new(RwLock::new(ConsoleState::new(ConsoleConfig::default())));
        let engine = SnapshotEngine::new(state.clone(), sender, Arc::new(AtomicU64::new(0)));
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let l = log.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            while let Ok((n, _)) = desk.recv_from(&mut buf).await {
                if let Ok((_, rosc::OscPacket::Message(m))) = rosc::decoder::decode_udp(&buf[..n]) {
                    let args = crate::osc::client::format_osc_args(&m.args);
                    l.lock().unwrap().push(format!("{} {args}", m.addr));
                }
            }
        });
        (Arc::new(engine), state, log)
    }

    /// GO, GO: the first cue is superseded before it starts. What it would
    /// have done still happens, in playing order: its console memory, then its
    /// own values over it, then the second cue.
    #[tokio::test]
    async fn a_cue_superseded_while_queued_is_completed_in_playing_order() {
        for second_row in [None, Some(9)] {
            let (engine, state, log) = recorded_engine().await;
            audit_seed(&state, &[(1, 0.0), (2, 0.0), (3, 0.0)]).await;
            // Before both, a cue still fading.
            let fading = audit_go(&engine, &audit_snap("0", &[(3, -30.0)], &[(3, 5.0)]));
            tokio::time::sleep(Duration::from_millis(200)).await;
            let mut tasks = Vec::new();
            // Both claimed before either starts, and started in reverse.
            for (row, ch) in [(Some(4), 1), (second_row, 2)] {
                let snap = audit_snap("S", &[(ch, -5.0)], &[]);
                let mut cue =
                    crate::model::snapshot::Cue::new(1.0, "Q".into()).with_snapshot_id(snap.id);
                cue.console_snapshot = row;
                let claim = engine.claim_cue(&cue, Some(&snap));
                tasks.push((claim, cue, snap));
            }
            log.lock().unwrap().clear();
            let mut running = Vec::new();
            for (claim, cue, snap) in tasks.into_iter().rev() {
                let engine = engine.clone();
                running.push(tokio::spawn(async move {
                    engine
                        .recall_cue_claimed(claim, &cue, Some(&snap), &no_palettes(), false)
                        .await
                }));
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            for t in running {
                t.await.unwrap();
            }
            assert!(fading.await.unwrap().cancelled);
            tokio::time::sleep(Duration::from_millis(50)).await;
            let fired = |row| {
                let cmd = SystemCommand::SnapshotFire(row + CONSOLE_SNAPSHOT_WIRE_OFFSET);
                let args = crate::osc::client::format_osc_args(&cmd.args());
                format!("{} {args}", cmd.path())
            };
            let level = |ch, db: f32| format!("/channel/{ch}/fader {db:.3}");
            let expected = match second_row {
                None => [level(3, -30.0), fired(4), level(1, -5.0), level(2, -5.0)],
                Some(row) => [level(3, -30.0), level(1, -5.0), fired(row), level(2, -5.0)],
            };
            assert_eq!(*log.lock().unwrap(), expected, "second row {second_row:?}");
            assert_eq!(engine.undo_label().as_deref(), Some("Undo 'S'"));
        }
    }

    /// Following the desk, it has loaded its memory by the time the cue is
    /// recalled. What the cue before still owed must not go over that.
    #[tokio::test]
    async fn a_followed_cue_does_not_complete_the_one_before() {
        let (engine, state) = setup_test().await;
        let engine = Arc::new(engine);
        audit_seed(&state, &[(1, 0.0), (2, 0.0)]).await;
        let first = audit_go(&engine, &audit_snap("One", &[(1, -30.0)], &[(1, 5.0)]));
        tokio::time::sleep(Duration::from_millis(200)).await;
        audit_seed(&state, &[(1, 3.0)]).await;
        let claim = engine.claim_followed_cue();
        audit_seed(&state, &[(1, 3.0)]).await;
        let two = audit_snap("Two", &[(2, -7.0)], &[]);
        let cue = crate::model::snapshot::Cue::new(2.0, "Two".into()).with_snapshot_id(two.id);
        engine
            .recall_cue_claimed(Some(claim), &cue, Some(&two), &no_palettes(), false)
            .await;
        assert!(first.await.unwrap().cancelled);
        assert_eq!(audit_level(&state, 2).await, -7.0);
        assert_eq!(audit_level(&state, 1).await, 3.0);
    }

    /// A cue superseded before it starts may bring another palette to a slot.
    /// The next cue must then send its own, though it was the last one sent.
    #[tokio::test]
    async fn a_superseded_cue_makes_the_next_send_its_palette_again() {
        let (engine, _state, log) = recorded_engine().await;
        let ch = ChannelId::Input(5);
        let gain = |db| {
            ChannelPalette::new(
                format!("{db}"),
                ChannelId::Input(5),
                &[PaletteKind::Eq],
                HashMap::from([(ParameterPath::EqBandGain(1), ParameterValue::Float(db))]),
            )
        };
        let (p, q) = (gain(3.0), gain(-6.0));
        let snaps = [&p, &q, &p].map(|palette| snap_linking(&ch, palette.id));
        let palettes = HashMap::from([(p.id, p.clone()), (q.id, q)]);
        let cue = crate::model::snapshot::Cue::new(1.0, "C".into());
        engine
            .recall_cue(&cue, Some(&snaps[0]), &palettes, false)
            .await;
        let claims = [1, 2].map(|i| (engine.claim_cue(&cue, Some(&snaps[i])), &snaps[i]));
        for (claim, snap) in claims {
            engine
                .recall_cue_claimed(claim, &cue, Some(snap), &palettes, false)
                .await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        let last = log.lock().unwrap().last().cloned().unwrap();
        assert!(last.ends_with(" 3.000"), "{:?}", log.lock().unwrap());
    }

    /// A GO that cuts an undo short completes it.
    #[tokio::test]
    async fn an_undo_cut_short_is_completed() {
        let (engine, state) = setup_test().await;
        let engine = Arc::new(engine);
        audit_seed(&state, &[(1, 0.0), (2, 0.0), (3, 0.0), (4, 0.0)]).await;
        let first = audit_snap("A", &[(1, -5.0), (2, -5.0), (3, -5.0)], &[]);
        audit_go(&engine, &first).await.unwrap();
        engine.pace_us.store(100_000, Ordering::Relaxed);
        let undoing = tokio::spawn({
            let engine = engine.clone();
            async move { engine.undo_recall().await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        audit_go(&engine, &audit_snap("B", &[(4, -7.0)], &[]))
            .await
            .unwrap();
        assert!(undoing.await.unwrap().unwrap().cancelled);
        for ch in 1..=3 {
            assert_eq!(audit_level(&state, ch).await, 0.0, "ch {ch}");
        }
        assert_eq!(audit_level(&state, 4).await, -7.0);
    }

    /// Audit ganging-macros-7: an operator move on a ganged fader (and a
    /// linked pan) through the real inbound chain, then a GO with auto-update
    /// on. The outgoing snapshot must get what the desk was at, the followers
    /// included.
    #[tokio::test]
    async fn auto_update_saves_the_channels_a_gang_moved() {
        use crate::console::inbound::{InboundSource, apply_inbound_parameter};
        use crate::console::pan_link_engine::PanLinkEngine;
        use crate::model::gang::GangGroup;

        let (engine, state, dirty, cue_mgr, _auto) = setup_auto_save().await;
        let mut daemon =
            crate::console::connection::test_support::daemon_with_state(state.clone()).await;
        daemon.dirty_tracker = dirty.clone();
        daemon.gang_manager.write().await.add_group(GangGroup::new(
            "pair".into(),
            vec![ChannelId::Input(1), ChannelId::Input(2)],
            HashSet::from([ParameterSection::FaderMutePan]),
        ));
        let mut bindings = crate::model::pan_link::PanLinkBindings::default();
        bindings.set_active(3, 1, true);
        let sender = OscClient::new(
            "127.0.0.1:0".parse().unwrap(),
            "127.0.0.1:1".parse().unwrap(),
            None,
        )
        .await
        .unwrap()
        .into_parts()
        .0;
        daemon.pan_link_engine = Arc::new(RwLock::new(PanLinkEngine::new(
            state.clone(),
            sender,
            Arc::new(RwLock::new(bindings)),
            dirty.clone(),
            daemon.gang_manager.clone(),
        )));

        let (f1, f2) = (fader_addr(1), fader_addr(2));
        let pan = input_addr(3, ParameterPath::Pan);
        let send_pan = input_addr(3, ParameterPath::SendPan(1));
        let mut data = SnapshotData::new();
        for (addr, v) in [(&f1, -10.0), (&f2, -10.0), (&pan, 0.0), (&send_pan, 0.0)] {
            data.values.insert(addr.clone(), ParameterValue::Float(v));
            state
                .write()
                .await
                .update(addr.clone(), ParameterValue::Float(v));
        }
        let scope = ScopeTemplate::new(
            "all".into(),
            [1, 2, 3]
                .map(|n| {
                    ChannelScope::from_sections(
                        ChannelId::Input(n),
                        HashSet::from([ParameterSection::FaderMutePan, ParameterSection::Sends]),
                    )
                })
                .to_vec(),
        );
        let scene1 = Snapshot::new("1".into(), scope, data, SnapshotKind::ApplyOnSave);
        let (scene2, _) = scoped_snap("2");
        let scene1_id = scene1.id;
        {
            let mut mgr = cue_mgr.write().await;
            mgr.add_snapshot(scene1);
            mgr.add_snapshot(scene2.clone());
            mgr.set_last_recalled(scene1_id);
        }

        for (addr, v) in [(&f1, -4.0), (&pan, 0.5)] {
            apply_inbound_parameter(
                &daemon,
                addr,
                &ParameterValue::Float(v),
                InboundSource::GpOsc,
            )
            .await;
        }
        // Control: the followers did move, on the desk and in the mirror.
        let live = |a: ParameterAddress| {
            let state = state.clone();
            async move { state.read().await.get(&a).cloned() }
        };
        assert_eq!(live(f2.clone()).await, Some(ParameterValue::Float(-4.0)));
        assert_eq!(
            live(send_pan.clone()).await,
            Some(ParameterValue::Float(0.5))
        );

        engine
            .recall(&scene2, &scene2.scope, &no_palettes(), false)
            .await;

        let mgr = cue_mgr.read().await;
        let saved = |a: &ParameterAddress| mgr.snapshots[&scene1_id].data.values[a].clone();
        // Control: auto-update ran and saved what the operator touched.
        assert_eq!(saved(&f1), ParameterValue::Float(-4.0), "control");
        assert_eq!(saved(&pan), ParameterValue::Float(0.5), "control");
        assert_eq!(
            (saved(&f2), saved(&send_pan)),
            (ParameterValue::Float(-4.0), ParameterValue::Float(0.5)),
            "scene 1 as saved: (In2 fader, ganged to In1; In3 aux 1 send pan, linked to its pan)"
        );
    }

    /// A palette put on a channel by a macro leaves out what is safed, and the
    /// next cue doesn't take its own palette for still being there.
    #[tokio::test]
    async fn an_applied_palette_heeds_the_safe_and_is_replaced_by_the_next_cue() {
        let (engine, _state, log) = recorded_engine().await;
        let ch = ChannelId::Input(5);
        let eq = |name: &str, db| {
            let values = [1, 2].map(|b| (ParameterPath::EqBandGain(b), ParameterValue::Float(db)));
            ChannelPalette::new(name.into(), ch.clone(), &[PaletteKind::Eq], values.into())
        };
        let (cue_eq, macro_eq) = (eq("Cue", 3.0), eq("Macro", -6.0));
        let snap = snap_linking(&ch, cue_eq.id);
        let palettes = HashMap::from([(cue_eq.id, cue_eq)]);
        let mut engine = Arc::into_inner(engine).unwrap();
        let shared = SharedParameterSafe::default();
        engine.set_parameter_safe(shared.clone());
        engine.recall(&snap, &snap.scope, &palettes, false).await;

        let mut safe = ParameterSafe {
            enabled: true,
            ..Default::default()
        };
        safe.channel_paths
            .insert(ch.clone(), HashSet::from([ParameterPath::EqBandGain(2)]));
        shared.set(safe);
        assert_eq!(
            engine
                .apply_palette_claimed(engine.claim_palette(), &macro_eq, &ch)
                .await,
            (1, 1)
        );
        shared.set(ParameterSafe::default());

        // Let the packets sent so far be logged.
        tokio::time::sleep(Duration::from_millis(50)).await;
        log.lock().unwrap().clear();
        engine.recall(&snap, &snap.scope, &palettes, false).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(log.lock().unwrap().len(), 2, "the cue's palette is back");
    }

    /// A macro puts a palette on a channel whose own is linked by the cue still
    /// fading: the next cue linking that one sends it again, and the tweaks
    /// waiting to be absorbed into it don't pick up the macro's values.
    #[tokio::test]
    async fn a_palette_applied_during_a_fade_stays_apart_from_the_cues() {
        let (engine, state, log) = recorded_engine().await;
        let mut engine = Arc::into_inner(engine).unwrap();
        let dirty = Arc::new(RwLock::new(DirtyTracker::new()));
        engine.set_dirty_tracker(dirty.clone());
        let engine = Arc::new(engine);
        let ch = ChannelId::Input(5);
        let gain = ParameterPath::EqBandGain(1);
        let eq = |name: &str, db| {
            let values = HashMap::from([(gain.clone(), ParameterValue::Float(db))]);
            ChannelPalette::new(name.into(), ch.clone(), &[PaletteKind::Eq], values)
        };
        let (cue_eq, macro_eq) = (eq("Cue", 3.0), eq("Macro", -6.0));
        let palettes = HashMap::from([(cue_eq.id, cue_eq.clone())]);
        audit_seed(&state, &[(1, 0.0), (2, 0.0)]).await;
        let link = |mut snap: Snapshot| {
            snap.palette_refs
                .insert((ch.clone(), PaletteKind::Eq), cue_eq.id);
            snap
        };
        let one = link(audit_snap("One", &[(1, -30.0)], &[(1, 0.8)]));
        let two = link(audit_snap("Two", &[(2, -7.0)], &[]));
        let go = |snap: Snapshot| {
            let (engine, palettes) = (engine.clone(), palettes.clone());
            tokio::spawn(async move {
                let cue =
                    crate::model::snapshot::Cue::new(1.0, "C".into()).with_snapshot_id(snap.id);
                engine.recall_cue(&cue, Some(&snap), &palettes, false).await
            })
        };
        let fading = go(one);
        tokio::time::sleep(Duration::from_millis(300)).await;
        dirty.write().await.mark(&ParameterAddress {
            channel: ch.clone(),
            parameter: gain.clone(),
        });
        assert_eq!(
            engine
                .apply_palette_claimed(engine.claim_palette(), &macro_eq, &ch)
                .await,
            (1, 0)
        );
        assert!(!dirty.read().await.is_dirty(&ch, &gain));
        assert!(!dirty.read().await.is_suppressed());
        assert!(!fading.await.unwrap().cancelled, "the cue went on");

        go(two).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let sent: Vec<String> = log
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m.contains("/channel/5/eq/"))
            .map(|m| m.rsplit(' ').next().unwrap().to_string())
            .collect();
        assert_eq!(sent, ["3.000", "-6.000", "3.000"]);
    }

    // ── Pasting an aux mix (issue #2) ───────────────────────────────────────

    /// Aux 1 as the source, with input 1 on and input 2 off; aux 2 as the
    /// target, the other way round and without a pan on input 2. Returns what
    /// pasting aux 1 on aux 2 sends.
    async fn mix_paste_setup(
        state: &Arc<RwLock<ConsoleState>>,
    ) -> Vec<(ParameterAddress, ParameterValue)> {
        use crate::model::mix_clipboard::{MixClipboard, PasteOptions, plan_paste};
        let mut st = state.write().await;
        let mut set = |input, aux, level: f32, pan: Option<f32>, on: bool| {
            st.update(
                input_addr(input, ParameterPath::SendLevel(aux)),
                ParameterValue::Float(level),
            );
            if let Some(pan) = pan {
                st.update(
                    input_addr(input, ParameterPath::SendPan(aux)),
                    ParameterValue::Float(pan),
                );
            }
            st.update(
                input_addr(input, ParameterPath::SendEnabled(aux)),
                ParameterValue::Bool(on),
            );
        };
        set(1, 1, -6.0, Some(-0.5), true);
        set(2, 1, -20.0, Some(0.25), false);
        set(1, 2, -40.0, Some(0.0), false);
        set(2, 2, -10.0, None, true);
        let clip = MixClipboard::capture(&st, 1, &[1, 2], true);
        plan_paste(&clip, &st.config, &[(2, true)], PasteOptions::default()).writes
    }

    /// The addresses the desk got, without the values.
    fn logged_paths(log: &std::sync::Mutex<Vec<String>>) -> Vec<String> {
        let log = log.lock().unwrap();
        log.iter()
            .map(|m| m.split(' ').next().unwrap().to_string())
            .collect()
    }

    #[tokio::test]
    async fn a_pasted_mix_reaches_the_desk_in_order_and_undo_puts_the_target_back() {
        let (engine, state, log) = recorded_engine().await;
        let mut engine = Arc::into_inner(engine).unwrap();
        let dirty = Arc::new(RwLock::new(DirtyTracker::new()));
        engine.set_dirty_tracker(dirty.clone());
        let writes = mix_paste_setup(&state).await;
        // A change of the operator's own, made before the paste.
        dirty.write().await.mark(&fader_addr(9));

        let result = engine
            .apply_mix_paste(engine.claim_palette(), writes, "Undo paste".into())
            .await;
        assert_eq!(
            result,
            MixPasteResult {
                sent: 6,
                // Input 2 had no pan on aux 2 to go back to.
                not_undoable: 1,
                ..Default::default()
            }
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        let send = |input, what| format!("/channel/{input}/send/2/{what}");
        assert_eq!(
            logged_paths(&log),
            [
                // Input 1 goes on: its level and pan first.
                send(1, "level"),
                send(1, "pan"),
                send(1, "enabled"),
                // Input 2 goes off: switched first.
                send(2, "enabled"),
                send(2, "level"),
                send(2, "pan"),
            ]
        );
        let live = |input, path| {
            let state = state.clone();
            async move { state.read().await.get(&input_addr(input, path)).cloned() }
        };
        assert_eq!(
            live(1, ParameterPath::SendLevel(2)).await,
            Some(ParameterValue::Float(-6.0))
        );
        assert_eq!(
            live(2, ParameterPath::SendEnabled(2)).await,
            Some(ParameterValue::Bool(false))
        );
        // The paste counts as a change made by hand.
        let is_dirty = |input, path| {
            let dirty = dirty.clone();
            async move { dirty.read().await.is_dirty(&ChannelId::Input(input), &path) }
        };
        assert!(is_dirty(1, ParameterPath::SendLevel(2)).await);
        assert!(is_dirty(2, ParameterPath::SendPan(2)).await);
        assert!(engine.undo_is_mix_paste());
        assert_eq!(engine.undo_label().as_deref(), Some("Undo paste"));

        // The Undo button of the cue bar takes it back too.
        log.lock().unwrap().clear();
        let undone = engine.undo_recall().await.expect("an undo is offered");
        assert_eq!((undone.parameters_sent, undone.cancelled), (5, false));
        tokio::time::sleep(Duration::from_millis(50)).await;
        let paths = logged_paths(&log);
        // Input 1 goes off again before anything else moves, and input 2
        // comes back on last.
        assert_eq!(paths.first(), Some(&send(1, "enabled")));
        assert_eq!(paths.last(), Some(&send(2, "enabled")));
        assert_eq!(paths.len(), 5);
        assert_eq!(
            live(1, ParameterPath::SendLevel(2)).await,
            Some(ParameterValue::Float(-40.0))
        );
        assert_eq!(
            live(1, ParameterPath::SendEnabled(2)).await,
            Some(ParameterValue::Bool(false))
        );
        assert_eq!(
            live(2, ParameterPath::SendLevel(2)).await,
            Some(ParameterValue::Float(-10.0))
        );
        assert_eq!(
            live(2, ParameterPath::SendEnabled(2)).await,
            Some(ParameterValue::Bool(true))
        );
        // Not put back, so still there, and still a change.
        assert_eq!(
            live(2, ParameterPath::SendPan(2)).await,
            Some(ParameterValue::Float(0.25))
        );
        assert!(is_dirty(2, ParameterPath::SendPan(2)).await);
        assert!(!is_dirty(1, ParameterPath::SendLevel(2)).await);
        assert!(!is_dirty(2, ParameterPath::SendEnabled(2)).await);
        assert!(
            dirty
                .read()
                .await
                .is_dirty(&ChannelId::Input(9), &ParameterPath::Fader),
            "the operator's own change is still marked"
        );
        assert!(!dirty.read().await.is_suppressed());
        assert!(!engine.has_undo(), "used up");
        assert!(engine.undo_mix_paste().await.is_none());
    }

    /// A paste and its undo wait for a running cue's sends and let it fade on;
    /// what the safe holds stays as it is.
    #[tokio::test]
    async fn a_pasted_mix_heeds_the_safe_and_leaves_a_running_cue_alone() {
        let (engine, state, _log) = recorded_engine().await;
        let mut engine = Arc::into_inner(engine).unwrap();
        let mut safe = ParameterSafe {
            enabled: true,
            ..Default::default()
        };
        safe.channel_paths.insert(
            ChannelId::Input(1),
            HashSet::from([ParameterPath::SendLevel(2)]),
        );
        engine.set_parameter_safe(SharedParameterSafe::new(safe));
        let engine = Arc::new(engine);
        let writes = mix_paste_setup(&state).await;
        audit_seed(&state, &[(1, 0.0)]).await;

        let fading = audit_go(&engine, &audit_snap("One", &[(1, -30.0)], &[(1, 0.8)]));
        tokio::time::sleep(Duration::from_millis(300)).await;
        let result = engine
            .apply_mix_paste(engine.claim_palette(), writes, "Undo paste".into())
            .await;
        assert_eq!((result.sent, result.safed), (5, 1));
        let level = input_addr(1, ParameterPath::SendLevel(2));
        assert_eq!(
            state.read().await.get(&level),
            Some(&ParameterValue::Float(-40.0)),
            "safed: as it was"
        );
        // It is the paste that Undo takes back now, not the cue.
        let undone = engine.undo_mix_paste().await.expect("the paste's undo");
        assert_eq!(undone.parameters_sent, 4);
        assert!(!fading.await.unwrap().cancelled, "the cue went on");
        assert_eq!(audit_level(&state, 1).await, -30.0);
    }

    #[tokio::test]
    async fn a_recall_after_a_paste_takes_the_undo_over() {
        let (engine, state, _log) = recorded_engine().await;
        let writes = mix_paste_setup(&state).await;
        audit_seed(&state, &[(1, 0.0)]).await;
        engine
            .apply_mix_paste(engine.claim_palette(), writes, "Undo paste".into())
            .await;
        assert!(engine.undo_is_mix_paste());
        audit_go(&engine, &audit_snap("One", &[(1, -5.0)], &[]))
            .await
            .unwrap();
        assert!(!engine.undo_is_mix_paste());
        assert!(engine.undo_mix_paste().await.is_none());
        assert_eq!(engine.undo_label().as_deref(), Some("Undo 'One'"));
        // The pasted values stay.
        assert_eq!(
            state
                .read()
                .await
                .get(&input_addr(1, ParameterPath::SendLevel(2))),
            Some(&ParameterValue::Float(-6.0))
        );
    }

    #[tokio::test]
    async fn nothing_is_pasted_in_offline_mode() {
        let client = OscClient::new(
            "127.0.0.1:0".parse().unwrap(),
            "127.0.0.1:1".parse().unwrap(),
            None,
        )
        .await
        .unwrap();
        let (mut sender, _rx) = client.into_parts();
        sender.set_offline_flag(Arc::new(AtomicBool::new(true)));
        let state = Arc::new(RwLock::new(ConsoleState::new(ConsoleConfig::default())));
        let engine = SnapshotEngine::new(state.clone(), sender, Arc::new(AtomicU64::new(0)));
        let writes = mix_paste_setup(&state).await;
        let result = engine
            .apply_mix_paste(engine.claim_palette(), writes, "Undo paste".into())
            .await;
        assert_eq!(
            result,
            MixPasteResult {
                offline: true,
                ..Default::default()
            }
        );
        // The mirror doesn't claim what the desk never got.
        assert_eq!(
            state
                .read()
                .await
                .get(&input_addr(1, ParameterPath::SendLevel(2))),
            Some(&ParameterValue::Float(-40.0))
        );
        assert!(!engine.has_undo());
    }
}
