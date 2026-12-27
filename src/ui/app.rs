use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use eframe::egui;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

use crate::console::cue_manager::CueManager;
use crate::console::gang_manager::GangManager;
use crate::console::macro_actions;
use crate::console::macro_engine::MacroEngine;
use crate::console::macro_manager::MacroManager;
use crate::console::monitor_manager::MonitorManager;
use crate::console::palette_manager::PaletteManager;
use crate::console::snapshot_engine::SnapshotEngine;
use crate::model::config::ConsoleConfig;
use crate::model::dirty_tracker::DirtyTracker;
use crate::model::operating_mode::OperatingMode;
use crate::model::osc_log::OscLog;
use crate::model::pan_link::PanLinkBindings;
use crate::model::parameter_safe::SharedParameterSafe;
use crate::model::recall_progress::ProgressBars;
use crate::model::snapshot::CueList;
use crate::model::state::ConsoleState;
use crate::model::sync_direction::SharedSyncDirection;
use crate::osc::client::OscSender;
use crate::osc::ipad_client::IpadSender;
use crate::persistence::preferences::AppPreferences;
use crate::persistence::show_file::CueingSystem;

use super::gangs_tab::GangsTabState;
use super::help::{HelpHover, HelpKey, help};
use super::inspector_tab::InspectorTabState;
use super::macros_tab::MacrosTabState;
use super::monitor_tab::MonitorTabState;
use super::osc_log_tab::OscLogTabState;
use super::palettes_ui::PalettesUiState;
use super::pan_link_tab::PanLinkTabState;
use super::probe_tab::ProbeTabState;
use super::setup_tab::SetupTabState;
use super::snapshots_tab::SnapshotsTabState;
use super::status::StatusMessage;
use super::{PendingEngines, Tab, UiEvent};

// ─── Global physical-size (PPI) UI scaling ──────────────────────────────────
// The UI is scaled to a consistent *physical* size derived from the display's
// real PPI (see `crate::platform`); it deliberately does NOT fit-to-window
// scale. Fit-to-window pins the logical layout width to a constant and makes the
// whole UI scale uniformly on resize, which stops tabs from reflowing (gaps can
// never collapse) and shrinks controls to unusable on small windows. Holding a
// stable physical size instead lets each tab reflow against the actual window —
// collapse slack, shrink panels, then scroll.

/// Physical-size reference density. The auto scaler targets `PPI / REF_PPI`
/// effective pixels-per-point, so a 16 pt font is ~16/96″ ≈ 0.17″ tall on any
/// display whose real PPI we can detect. Lower it to make everything physically
/// larger by default.
const REF_PPI: f32 = 96.0;

/// A modest global enlargement applied on top of the computed base size, so the
/// control-dense UI gets a little more breathing room than the OS/PPI baseline
/// alone — viewed at arm's length on a console, the bare OS scale reads slightly
/// small. This is what the manual Display-Scale slider's 100% maps to (i.e. the
/// "reference" size), and the slider multiplies further on top. Tuned on a
/// 15.6" 4K @ 200% panel where the bare OS scale (2.0) was a touch cramped and
/// ~1.15× (≈2.3) made the best use of the screen.
///
/// Folds in a 0.95 factor (1.15 × 0.95 ≈ 1.0925): the Noto Sans Regular body
/// font has slightly larger metrics than the old Ubuntu-Light, so the UI read
/// ~5% bigger — operators were dialing the slider down to 95% to compensate.
/// Baking it in means 100% now maps to that comfortable density out of the box.
const COMFORT_FACTOR: f32 = 1.0925;

/// Below this native scale factor the OS is considered to be doing little or no
/// scaling (Linux / Raspberry Pi report exactly 1.0; small fractional values are
/// noise). At or above it, the OS scale factor is a deliberate user choice and is
/// treated as authoritative — real-PPI physical sizing must NOT override it
/// (Windows 125% / 150% / 200%, macOS Retina). PPI sizing only steps in *below*
/// this threshold, to rescue a high-PPI panel the OS left unscaled. The cutoff
/// sits between 1.0 (unscaled) and Windows' first real step of 1.25; the
/// discontinuity there is intentional and benign given those discrete steps.
const NATIVE_SCALING_THRESHOLD: f32 = 1.10;

// Clamp on the *effective pixels-per-point* (what egui renders at), not on a
// zoom factor. This is the absolute target we hand to `set_pixels_per_point`,
// so the bounds are independent of the display's native scale factor.
const MIN_PPP: f32 = 0.80; // readability floor (body 16pt → ~13px)
const MAX_PPP: f32 = 5.00; // sanity ceiling (15" 4K ≈2.9, Pi @250% slider ≈4.4)

const SCALE_STEP: f32 = 0.02; // snap ppp to 2% steps (kills drag-resize jitter)
const SCALE_EPS: f32 = 0.005; // dead-band; must be < SCALE_STEP
const MIN_PHYS_PX: f32 = 200.0; // reject 0-area minimize frames
const MAX_PHYS_PX: f32 = 20_000.0; // reject egui's 10000×10000 first-frame placeholder

/// Consecutive converged frames `size_window_to_monitor` waits for before the
/// one-shot resize. egui's `monitor_size` lags our zoom change by one pass, so
/// the first settled frame still reports the pre-zoom (stale) monitor size; a
/// small hold lets it catch up so the 95% sizing is computed against a
/// `monitor_size` consistent with the settled ppp.
const SETTLE_HOLD_FRAMES: u8 = 3;

/// Seconds the window geometry must hold steady after a resize/move before it
/// is persisted to preferences (see `HiJackApp::track_window_geometry`). Keeps
/// the prefs file from being rewritten on every drag frame.
const GEOMETRY_SAVE_DEBOUNCE: f64 = 1.0;

/// Pure core of the UI auto-scaler (unit-tested). Produces the *absolute
/// effective pixels-per-point* egui should render at.
///
/// Policy: the OS scale factor (`native_ppp`) is AUTHORITATIVE whenever the OS
/// is actually scaling (`native_ppp > NATIVE_SCALING_THRESHOLD`) — it already
/// encodes the physical size the user chose in their Windows/macOS display
/// settings, so we respect it and never let raw-EDID PPI scale the UI up past
/// it. Only when the OS is doing little/no scaling (`native_ppp ≈ 1.0`, e.g. a
/// Raspberry Pi touchscreen or a high-PPI 4K panel misconfigured at 100%) do we
/// fall back to real-PPI physical sizing (`PPI / REF_PPI`) so the UI isn't
/// microscopic — floored at `native_ppp` so a low-PPI panel is never shrunk
/// below 1×.
///
/// The base is then enlarged by [`COMFORT_FACTOR`] (the "reference" size the
/// slider's 100% maps to) and the user's manual `ui_scale` multiplies on top;
/// clamped for sanity. We target an absolute ppp (applied via
/// `Context::set_pixels_per_point`) rather than an egui *zoom factor*, so egui
/// performs the native division with its own current `native_pixels_per_point`
/// — removing the cross-frame inconsistency that previously doubled the scale
/// during the hidden-window startup transient.
///
/// Deliberately independent of the window size: the UI keeps a stable physical
/// size and the tabs *reflow* against the actual window (collapse slack, then
/// scroll) rather than uniformly shrinking to fit.
fn compute_target_ppp(native_ppp: f32, ppi: Option<f32>, ui_scale: f32) -> f32 {
    let native_ppp = if native_ppp > 0.0 { native_ppp } else { 1.0 };
    let base = if native_ppp > NATIVE_SCALING_THRESHOLD {
        // OS is deliberately scaling — that is the authority. Respect it.
        native_ppp
    } else {
        // OS is not scaling. Use real PPI to reach a sane physical size on a
        // high-PPI panel, but never shrink below what the OS reported.
        match ppi {
            Some(p) if p > 0.0 => (p / REF_PPI).max(native_ppp),
            _ => native_ppp, // PPI unknown → respect the OS scale factor
        }
    };
    (base * COMFORT_FACTOR * ui_scale).clamp(MIN_PPP, MAX_PPP)
}

/// State for the post-capture confirmation popup — a centered, temporary
/// window listing the parameters a capture just recorded. It auto-fades after
/// ~10 s unless the operator clicks or scrolls it (which pins it open), and
/// offers a button to immediately re-recall the snapshot to verify nothing has
/// drifted on the console.
pub struct CaptureConfirm {
    pub snapshot_id: uuid::Uuid,
    pub name: String,
    /// Pre-formatted (label, value) pairs to display.
    pub params: Vec<(String, String)>,
    /// When the popup appeared — drives the 10 s auto-fade.
    pub started_at: std::time::Instant,
    /// Set once the user clicks/scrolls the window; disables the auto-fade.
    pub pinned: bool,
    /// Baseline `ConsoleState::generation()` captured on the first frame. Once
    /// the console sends ≥3 further parameter updates (operator back at the
    /// desk), the popup auto-dismisses. Skipped while `pinned`.
    pub seen_gen_base: Option<u64>,
}

/// In-flight "Save scope to '<snapshot>'" from the scope editor.
///
/// The write is deferred through this small state machine so the widen check —
/// which needs uncontended reads of the snapshot and console config — can retry
/// across frames, and so widening an apply-on-save snapshot past its captured
/// data can raise a confirm modal before the async write is spawned. Runtime-only.
enum PendingScopeApply {
    /// Just requested — run the widen check (retries next frame on read
    /// contention). Dispatches directly for apply-on-recall snapshots (which
    /// captured everything) or when nothing is missing.
    Evaluate {
        snapshot_id: uuid::Uuid,
        scope: crate::model::snapshot::ScopeTemplate,
    },
    /// An apply-on-save target whose new scope names `missing` un-captured
    /// parameters — the confirm modal is showing.
    Confirm {
        snapshot_id: uuid::Uuid,
        scope: crate::model::snapshot::ScopeTemplate,
        name: String,
        missing: usize,
    },
}

/// Modal shown when a show file fails to load because it is truncated / has a
/// bad header. Lists the recovery candidates (backups + autosaves) for that
/// show so the operator can restore one and optionally repair the original.
pub struct RecoveryDialog {
    /// The corrupt file the operator tried to open.
    pub original_path: String,
    /// Candidates found in `.s21backups/`, newest-first.
    pub candidates: Vec<crate::persistence::backup::RecoveryCandidate>,
    /// Set after a candidate has been loaded — enables the "Save to original
    /// path" repair affordance.
    pub recovered: bool,
}

/// UI-side easing state for one recall progress line. The shared
/// `RecallProgress` handle holds the raw `done`/`total`; this smooths the drawn
/// fraction toward the target and fades the bar out when an op completes.
#[derive(Default)]
struct RecallProgressUi {
    /// Smoothed 0.0..=1.0 fraction actually drawn.
    smoothed: f32,
    /// Fade-out alpha (1.0 while filling; decays to 0.0 after completion).
    fade: f32,
    /// `generation` of the op we're currently showing — when it changes, a new
    /// op has started and we reset `smoothed`/`fade`.
    last_generation: u64,
    /// Sweep phase for the indeterminate (unknown-total) case.
    sweep: f32,
}

/// Main application struct implementing eframe::App.
pub struct HiJackApp {
    // Shared state
    pub state: Arc<RwLock<ConsoleState>>,
    pub cue_manager: Arc<RwLock<CueManager>>,
    pub macro_manager: Arc<RwLock<MacroManager>>,
    pub monitor_manager: Arc<RwLock<MonitorManager>>,
    pub palette_manager: Arc<RwLock<PaletteManager>>,
    pub gang_manager: Arc<RwLock<GangManager>>,
    pub pan_link_bindings: Arc<RwLock<PanLinkBindings>>,
    /// Offline mode — when true, all OSC sends become no-ops AND inbound
    /// messages are dropped. Frozen state mirror, no side effects. Lets
    /// the operator edit show data safely without touching the desk.
    /// Defaults to OFF on every startup; not persisted.
    pub offline_mode: Arc<AtomicBool>,
    /// When, and what, Offline mode last held back, for its banner.
    offline_held_back: Option<(String, String)>,
    /// Auto-save dirty parameters into the previously-recalled snapshot
    /// when firing a new one. Mirrored from `ConnectionSettings`.
    pub auto_update_on_recall: Arc<AtomicBool>,
    /// Direction snapshot recalls flow between app and console (Off /
    /// App→Console / Console→App). Mirrored from `ConnectionSettings`.
    pub snapshot_sync_direction: SharedSyncDirection,
    /// The show's safe as the recall engine reads it: parameters no recall
    /// may send. The scope editor holds the copy being edited and every
    /// change is published here (`publish_parameter_safe`). Lives as long as
    /// the app, so each engine built on connect shares the same one.
    pub parameter_safe: SharedParameterSafe,
    /// `ScopeEditorState::safe_rev` of the safe last published.
    published_safe_rev: u64,
    /// Inter-message pacing (μs) shared between snapshot recall and
    /// macro OSC sends. 0 = no pacing. Owned at the app level so the
    /// Advanced Settings panel and both engines see one consistent
    /// value; persisted in `AppPreferences`.
    pub send_pace_us: Arc<std::sync::atomic::AtomicU64>,
    /// Two shared progress handles for long parameter transfers: inbound
    /// (console dump flood, green) and outbound (snapshot/cue/macro recall
    /// sends, blue). Cloned into the daemon (inbound) and recall engines
    /// (outbound) on connect; the UI polls both each frame to render the two
    /// stacked progress lines under the tabs.
    pub progress: ProgressBars,
    /// UI-only easing/fade state for the inbound (green) progress line.
    progress_ui_in: RecallProgressUi,
    /// UI-only easing/fade state for the outbound (blue) progress line.
    progress_ui_out: RecallProgressUi,
    /// Last-rendered transport cue label `(text, has_cues)`. The top-bar strip
    /// reads `cue_manager` with a non-blocking `try_read` every frame; when a
    /// background writer briefly holds the lock, the cached value is shown for
    /// that frame instead of blocking the UI thread. `RefCell` because the
    /// strip renders behind shared `&self` borrows.
    transport_cue_cache: std::cell::RefCell<(Option<String>, bool)>,
    pub snapshot_engine: Option<Arc<SnapshotEngine>>,
    pub macro_engine: Option<Arc<MacroEngine>>,
    /// Hand-off slot the connect-console async task uses to deliver the OSC
    /// sender and freshly-constructed engines back to the UI thread. Polled
    /// each frame; when populated, the contents are moved into the
    /// `sender` / `snapshot_engine` / `macro_engine` / `ipad_sender` fields.
    pub pending_engines: Arc<std::sync::Mutex<Option<PendingEngines>>>,
    /// Dirty tracker — populated by the OSC dispatcher whenever an inbound
    /// parameter update changes the live state. The scope editor reads it to
    /// power "select modified" / "auto-preselect modified" / "clear changes".
    pub dirty_tracker: Arc<RwLock<DirtyTracker>>,
    /// Most recent inbound parameter address from the connection
    /// daemon. Drives the Macros tab "track latest OSC" affordance — UI
    /// reads this each frame and mirrors it into the Add Step form.
    pub last_received: Arc<RwLock<crate::console::inbound::LastReceived>>,
    /// Stream Deck integration: device selection + per-button macro
    /// sequences. Loaded from / saved to the show file. Mutated by the
    /// Macros tab UI (operator edits) and by `drain_events` when a
    /// physical button press advances the playback cursor.
    pub stream_deck_config: Arc<RwLock<crate::model::streamdeck::StreamDeckConfig>>,
    /// Fader sidecar: hardware control → parameter binding table +
    /// master enable. Loaded from / saved to the show file; mutated by
    /// the Sidecar tab UI and read by the sidecar service.
    pub sidecar_config: Arc<RwLock<crate::model::sidecar::SidecarConfig>>,
    /// Sidecar MIDI device engine (input+output pair on its own thread).
    /// App-lifetime; auto-connects to the preferred port on startup.
    pub sidecar_midi: Arc<crate::console::sidecar_engine::SidecarMidiEngine>,
    /// Commands into the sidecar service (sync sweeps).
    pub sidecar_svc_tx: tokio::sync::mpsc::UnboundedSender<crate::console::sidecar_service::SvcCmd>,
    /// Live console write path for the sidecar service — `Some` after each
    /// (re)connect, `None` on disconnect. Fed from `pickup_pending_engines`.
    pub sidecar_senders_tx:
        tokio::sync::watch::Sender<Option<crate::console::sidecar_service::SidecarLink>>,
    /// Learn capture shared between the Sidecar tab and the service.
    pub sidecar_learn: Arc<std::sync::Mutex<crate::console::sidecar_learn::LearnShared>>,
    /// Sidecar tab UI state.
    pub sidecar_tab: super::sidecar_tab::SidecarTabState,
    /// Stream Deck driver engine — owns the device-thread + LCD
    /// rendering. Eagerly constructed at app startup so the UI can
    /// see freshly-plugged devices without an explicit "scan" step;
    /// idle when no device is connected.
    pub stream_deck_engine: Arc<crate::console::streamdeck_engine::StreamDeckEngine>,
    /// The Stream Deck device last asked of the engine (`Some(None)` = none);
    /// `None` until the first frame. See `sync_streamdeck_target`.
    streamdeck_target: Option<Option<String>>,

    /// MIDI output engine (external cue triggers). App-lifetime; auto-connects
    /// to the configured port on startup and stays up across console reconnects.
    pub midi_engine: Arc<crate::console::midi_engine::MidiEngine>,
    /// External-trigger dispatcher; attached to each freshly-built snapshot
    /// engine so cue `triggers` fire on recall.
    pub trigger_dispatcher: Arc<crate::console::trigger_dispatcher::TriggerDispatcher>,

    // OSC log (shared with network tasks)
    pub osc_log: OscLog,

    // Async bridge
    pub runtime: tokio::runtime::Handle,
    pub egui_ctx: Arc<std::sync::OnceLock<egui::Context>>,
    pub ui_rx: std::sync::mpsc::Receiver<UiEvent>,
    pub ui_tx: std::sync::mpsc::Sender<UiEvent>,

    // Connection state
    pub connected: Arc<AtomicBool>,
    pub sender: Option<OscSender>,
    pub ipad_sender: Option<IpadSender>,
    /// Cancellation token for all connection-related tasks.
    pub cancel_token: Option<CancellationToken>,
    /// The connection the installed engines (`sender`, `snapshot_engine`, …)
    /// came from, so a late `Disconnected` can tell them apart from a newer
    /// connection's (audit M1).
    engines_token: Option<CancellationToken>,

    // Tab state
    pub active_tab: Tab,
    pub setup: SetupTabState,
    pub snapshots: SnapshotsTabState,
    pub macros: MacrosTabState,
    pub palettes_ui: PalettesUiState,
    pub gangs: GangsTabState,
    pub pan_link: PanLinkTabState,
    pub monitor: MonitorTabState,
    /// The Copy aux mix window, opened from the Monitor tab, and its clipboard.
    pub mix_copy: super::mix_copy_window::MixCopyState,
    pub osc_log_tab: OscLogTabState,
    pub inspector: InspectorTabState,
    pub probe: ProbeTabState,

    /// Post-capture confirmation popup, when one is showing.
    pub capture_confirm: Option<CaptureConfirm>,

    /// Whether the top-bar cue-list popup window is open.
    pub show_cue_list_popup: bool,

    /// True while the "Quit while connected?" confirmation modal is showing.
    /// Raised when a window-close is requested while the console link is up so
    /// an accidental close doesn't silently drop a live show. Cleared on either
    /// choice. Runtime-only.
    pub confirm_close: bool,
    /// Set once the operator confirms the quit, so the close request we re-issue
    /// (and any later OS close) passes straight through instead of re-opening
    /// the confirmation modal. Runtime-only.
    pub close_confirmed: bool,

    /// Edit fingerprint of the show as last saved, loaded or created (see
    /// `ShowFile::edit_fingerprint`); the show has unsaved changes when the
    /// current one differs. `None` until the first frame takes it.
    /// Runtime-only.
    saved_fingerprint: Option<u64>,
    /// The "unsaved changes" modal, while it is up. Runtime-only.
    unsaved_prompt: Option<UnsavedPrompt>,

    /// In-flight "Save scope to '<snapshot>'" request from the scope editor, if
    /// any. Driven each frame by `process_scope_apply`. Runtime-only.
    scope_apply_pending: Option<PendingScopeApply>,

    // ─── Autosave scheduler (see persistence::backup) ────────────────
    /// When the last autosave was taken — throttles to `AUTOSAVE_INTERVAL`.
    pub last_autosave_at: std::time::Instant,
    /// Content fingerprint of the last autosave, so we skip writing when
    /// nothing changed.
    pub last_autosaved_fingerprint: u64,
    /// Last observed `ConsoleState::generation()` and the instant it changed —
    /// drives the "quiet settle" gate.
    pub last_seen_generation: u64,
    pub generation_changed_at: std::time::Instant,
    /// True while an autosave write task is in flight (prevents overlap).
    pub autosave_in_flight: Arc<AtomicBool>,
    /// The latest autosave task, so quitting can wait for it.
    autosave_task: Option<tokio::task::JoinHandle<()>>,
    /// Active corruption-recovery modal, if any.
    pub recovery_dialog: Option<RecoveryDialog>,

    // ─── DPI-aware UI scaling ────────────────────────────────────────
    /// Cached physical metrics of all monitors. Refreshed by `current_ppi`
    /// only when the window's monitor changes (EDID / Core Graphics reads
    /// are not per-frame).
    monitors: Vec<crate::platform::MonitorMetrics>,
    /// Physical resolution of the monitor the window was last seen on; when it
    /// changes, `monitors` is re-enumerated.
    last_monitor_px: Option<(u32, u32)>,
    /// One-shot: the startup window has been sized to 95% of the monitor and
    /// revealed. Until then the window is hidden (see `main.rs`).
    window_sized: bool,
    /// Frames waited for the monitor size before giving up and revealing at the
    /// fallback size — guards the rare case where `monitor_size` is `None` on
    /// the first frames.
    startup_frames: u8,
    /// True on a frame where `apply_auto_scale` saw the effective ppp within the
    /// dead-band of the target — i.e. the scale has converged this frame.
    scale_settled: bool,
    /// Count of *consecutive* converged frames. egui's reported `monitor_size`
    /// lags our zoom changes by a frame (it is computed from the previous pass's
    /// effective ppp), so `scale_settled` alone is not enough — on the first
    /// settled frame `monitor_size` is still stale. `size_window_to_monitor`
    /// waits for this to reach [`SETTLE_HOLD_FRAMES`] so `monitor_size` has
    /// caught up to the settled ppp before the one-shot resize.
    settled_frames: u8,
    /// Window-geometry persistence (issue: "remember last size/position").
    /// `last_seen_geometry` is the (inner_size, outer_pos) reported last frame;
    /// `last_saved_geometry` is what's currently on disk; `geometry_dirty_at`
    /// is the `ctx.input().time` of the most recent change. We persist once the
    /// geometry has been stable for `GEOMETRY_SAVE_DEBOUNCE` — see
    /// `track_window_geometry`.
    last_seen_geometry: Option<([f32; 2], [f32; 2])>,
    last_saved_geometry: Option<([f32; 2], [f32; 2])>,
    geometry_dirty_at: Option<f64>,
}

impl HiJackApp {
    pub fn new(
        console_ip: &str,
        console_port: u16,
        local_port: u16,
        trigger_port: u16,
        operating_mode: OperatingMode,
        ipad_ip: Option<&str>,
        ipad_send_port: u16,
        ipad_receive_port: u16,
        monitor_port: u16,
        prefs: AppPreferences,
        runtime: tokio::runtime::Handle,
        show_file: Option<std::path::PathBuf>,
        cli_overrides: super::setup_tab::CliOverrides,
        cli_allowlists: super::setup_tab::CliAllowlists,
    ) -> Self {
        let (ui_tx, ui_rx) = std::sync::mpsc::channel();

        let mut setup = SetupTabState::new(
            console_ip,
            console_port,
            local_port,
            trigger_port,
            operating_mode,
            ipad_ip,
            ipad_send_port,
            ipad_receive_port,
            monitor_port,
            &prefs,
        );
        super::setup_tab::apply_cli_overrides(&mut setup, cli_overrides.clone());
        setup.cli_allowlists = cli_allowlists;
        if let Some(path) = show_file {
            // Queue an auto-load on the first frame the Setup tab draws. The
            // path field is filled once the load succeeds (audit M6).
            setup.cli_overrides = Some((path.display().to_string(), cli_overrides));
            setup.pending_initial_load = Some(path);
        }

        // Auto-check for a newer release on launch — background + fail-silent,
        // so it never blocks startup or surfaces errors when offline. The
        // result lands in `setup.update_status` via `UiEvent::UpdateCheckResult`.
        super::setup_tab::spawn_update_check(&mut setup, &runtime, &ui_tx);

        // External cue triggers: the cue manager, OSC log, MIDI engine, and the
        // dispatcher are app-lifetime. Build them here (not inline in the struct
        // literal) so the dispatcher can hold clones of the first three.
        let cue_manager = Arc::new(RwLock::new(CueManager::new(CueList::default())));
        let osc_log = OscLog::new();
        let midi_engine = crate::console::midi_engine::MidiEngine::new();
        // Auto-connect MIDI per saved preferences (machine-bound).
        if prefs.midi.enabled {
            if prefs.midi.use_virtual_port {
                midi_engine.create_virtual("S21_HiJack".into());
            } else if let Some(name) = prefs.midi.output_port_name.clone() {
                midi_engine.connect(name);
            }
        }
        let trigger_dispatcher = crate::console::trigger_dispatcher::TriggerDispatcher::new(
            midi_engine.clone(),
            cue_manager.clone(),
            Some(osc_log.clone()),
        );
        let offline_mode = Arc::new(AtomicBool::new(false));
        {
            let ui_tx = ui_tx.clone();
            trigger_dispatcher.set_offline_gate(offline_mode.clone(), move |what| {
                let _ = ui_tx.send(UiEvent::OfflineHeldBack(what));
            });
        }

        // ── Fader sidecar: device engine + service, both app-lifetime ──
        // The service idles until a console connect delivers senders via
        // the watch channel (see pickup_pending_engines).
        // Seed the starting config's console family from preferences — a show
        // file loaded later carries its own and overwrites this wholesale.
        let state = Arc::new(RwLock::new(ConsoleState::new(ConsoleConfig {
            family: prefs.console_family.unwrap_or_default(),
            pad_quirk_overrides: prefs.pad_quirk_overrides,
            ..ConsoleConfig::default()
        })));
        let sidecar_config = Arc::new(RwLock::new(crate::model::sidecar::SidecarConfig::default()));
        let (sidecar_hw_tx, sidecar_hw_rx) = tokio::sync::mpsc::unbounded_channel();
        let sidecar_midi =
            crate::console::sidecar_engine::SidecarMidiEngine::new(sidecar_hw_tx, ui_tx.clone());
        for port in 0..crate::model::sidecar::SIDECAR_PORTS {
            if let Some(input) = prefs.sidecar_midi.input(port).cloned() {
                sidecar_midi.connect(port, input, prefs.sidecar_midi.output(port).cloned());
            }
        }
        let (sidecar_svc_tx, sidecar_svc_rx) = tokio::sync::mpsc::unbounded_channel();
        let (sidecar_senders_tx, sidecar_senders_rx) = tokio::sync::watch::channel(None);
        let sidecar_learn = Arc::new(std::sync::Mutex::new(
            crate::console::sidecar_learn::LearnShared::default(),
        ));
        {
            let midi_for_motor = sidecar_midi.clone();
            let midi_for_surface = sidecar_midi.clone();
            runtime.spawn(crate::console::sidecar_service::run(
                crate::console::sidecar_service::SidecarDeps {
                    config: sidecar_config.clone(),
                    state: state.clone(),
                    hw_rx: sidecar_hw_rx,
                    svc_rx: sidecar_svc_rx,
                    senders: sidecar_senders_rx,
                    cue_manager: cue_manager.clone(),
                    offline: offline_mode.clone(),
                    learn: sidecar_learn.clone(),
                    motor: Arc::new(move |p, c, m, v| midi_for_motor.motor_move(p, c, m, v)),
                    surface: Arc::new(move |p, msgs| midi_for_surface.send(p, msgs)),
                },
            ));
        }

        // The Snapshots tab keeps its own copy of "Select recalled" (it doesn't
        // see the Setup state); seed it from the saved preference.
        let mut snapshots = SnapshotsTabState::default();
        snapshots.select_recalled = setup.select_recalled_snapshot;
        snapshots.snapshot_sort = setup.snapshot_sort;

        Self {
            state,
            cue_manager,
            macro_manager: Arc::new(RwLock::new(MacroManager::new())),
            monitor_manager: Arc::new(RwLock::new(MonitorManager::new())),
            palette_manager: Arc::new(RwLock::new(PaletteManager::new())),
            gang_manager: Arc::new(RwLock::new(GangManager::new())),
            pan_link_bindings: Arc::new(RwLock::new(PanLinkBindings::default())),
            offline_mode,
            offline_held_back: None,
            auto_update_on_recall: Arc::new(AtomicBool::new(false)),
            snapshot_sync_direction: SharedSyncDirection::default(),
            parameter_safe: SharedParameterSafe::default(),
            published_safe_rev: 0,
            send_pace_us: Arc::new(std::sync::atomic::AtomicU64::new(prefs.send_pace_us)),
            progress: ProgressBars::new(),
            progress_ui_in: RecallProgressUi::default(),
            progress_ui_out: RecallProgressUi::default(),
            transport_cue_cache: std::cell::RefCell::new((None, false)),
            snapshot_engine: None,
            macro_engine: None,
            pending_engines: Arc::new(std::sync::Mutex::new(None)),
            dirty_tracker: Arc::new(RwLock::new(DirtyTracker::new())),
            last_received: Default::default(),
            stream_deck_config: Arc::new(RwLock::new(
                crate::model::streamdeck::StreamDeckConfig::default(),
            )),
            sidecar_config,
            sidecar_midi,
            sidecar_svc_tx,
            sidecar_senders_tx,
            sidecar_learn,
            sidecar_tab: super::sidecar_tab::SidecarTabState::default(),
            stream_deck_engine: crate::console::streamdeck_engine::StreamDeckEngine::new(
                ui_tx.clone(),
            ),
            streamdeck_target: None,
            midi_engine,
            trigger_dispatcher,

            osc_log,

            runtime,
            egui_ctx: Arc::new(std::sync::OnceLock::new()),
            ui_rx,
            ui_tx,

            connected: Arc::new(AtomicBool::new(false)),
            sender: None,
            ipad_sender: None,
            cancel_token: None,
            engines_token: None,

            active_tab: Tab::Setup,
            setup,
            snapshots,
            macros: MacrosTabState::default(),
            palettes_ui: PalettesUiState::default(),
            gangs: GangsTabState::default(),
            pan_link: PanLinkTabState::default(),
            monitor: MonitorTabState::default(),
            mix_copy: Default::default(),
            osc_log_tab: OscLogTabState::default(),
            inspector: InspectorTabState::default(),
            probe: ProbeTabState::default(),
            capture_confirm: None,
            show_cue_list_popup: false,
            confirm_close: false,
            close_confirmed: false,
            saved_fingerprint: None,
            unsaved_prompt: None,
            scope_apply_pending: None,

            last_autosave_at: std::time::Instant::now(),
            last_autosaved_fingerprint: 0,
            last_seen_generation: 0,
            generation_changed_at: std::time::Instant::now(),
            autosave_in_flight: Arc::new(AtomicBool::new(false)),
            autosave_task: None,
            recovery_dialog: None,
            monitors: crate::platform::enumerate(),
            last_monitor_px: None,
            window_sized: false,
            startup_frames: 0,
            scale_settled: false,
            settled_frames: 0,
            last_seen_geometry: None,
            last_saved_geometry: None,
            geometry_dirty_at: None,
        }
    }

    /// Apply global physical-size UI scaling. Called at the top of `update`,
    /// before any panel is built. The new ppp takes effect on the next pass;
    /// egui keeps physical px constant across the change, so this is a stable
    /// fixed point (no oscillation).
    fn apply_auto_scale(&mut self, ctx: &egui::Context) {
        let logical = ctx.content_rect();
        // Effective ppp egui currently renders at = zoom_factor × native_ppp.
        let ppp = ctx.pixels_per_point();
        // OS scale factor. egui-winit always reports this as the window's
        // scale_factor (2.0 on a 4K@200% panel), seeded before the first frame,
        // so it is reliable here. Used only as the fallback when the real PPI is
        // unknown — we target an absolute ppp and let `set_pixels_per_point` do
        // the native division itself, so there is no cross-frame native mismatch.
        let native_ppp = ctx.native_pixels_per_point().unwrap_or(1.0);
        // Real window size in physical px — invariant under our own scale changes.
        let phys_w = logical.width() * ppp;
        let phys_h = logical.height() * ppp;
        if !(phys_w.is_finite() && phys_h.is_finite())
            || phys_w < MIN_PHYS_PX
            || phys_h < MIN_PHYS_PX
            || phys_w > MAX_PHYS_PX
            || phys_h > MAX_PHYS_PX
        {
            return;
        }

        // Physical resolution of the monitor the window is on. egui-winit divides
        // monitor_size by the *effective* ppp, so multiplying back by `ppp`
        // recovers physical px. This cancels exactly in steady state; during the
        // startup zoom transient `monitor_size` lags our zoom by one pass, so the
        // product is briefly off (self-corrects within a couple frames, which is
        // why window sizing waits for `SETTLE_HOLD_FRAMES`).
        let monitor_px = ctx
            .input(|i| i.viewport().monitor_size)
            .map(|m| ((m.x * ppp).round() as u32, (m.y * ppp).round() as u32));
        let ppi = self.current_ppi(monitor_px);

        let mut target = compute_target_ppp(native_ppp, ppi, self.setup.ui_scale);
        target = (target / SCALE_STEP).round() * SCALE_STEP; // snap to step

        // Converged once the rendered ppp matches the target within the dead-band.
        // Track *consecutive* converged frames so `size_window_to_monitor` can
        // wait for egui's `monitor_size` (which lags our zoom by a pass) to catch
        // up to the settled ppp before the one-shot resize.
        self.scale_settled = (target - ppp).abs() <= SCALE_EPS;
        self.settled_frames = if self.scale_settled {
            self.settled_frames.saturating_add(1)
        } else {
            0
        };
        if !self.scale_settled {
            // Target an absolute ppp; egui converts to a zoom factor using its own
            // native value (no cross-frame native mismatch / doubling). Not
            // persisted — eframe's `persistence` feature is off in this build, so
            // each launch starts at zoom 1.0 and re-derives from ui_scale + PPI.
            ctx.set_pixels_per_point(target);
        }
    }

    /// One-shot startup sizing: restore the operator's last saved window
    /// geometry (clamped to the current monitor), or — on first run — fit to
    /// ~90% of the monitor centred with headroom for the title bar and desktop
    /// panels, then reveal the (initially hidden) window. Windowed, not
    /// maximized — the user avoids macOS full-screen-space behavior and desktop
    /// battles with QLab video out. Falls back to revealing at the builder's
    /// fallback size if the monitor size never arrives.
    fn size_window_to_monitor(&mut self, ctx: &egui::Context) {
        if self.window_sized {
            return;
        }
        self.startup_frames = self.startup_frames.saturating_add(1);

        // Don't size the window until the scale has converged AND held for a few
        // frames: monitor_size is reported in logical points (physical ÷ effective
        // ppp), and InnerSize is re-multiplied by the effective ppp when applied.
        // egui's monitor_size lags our zoom by one pass, so on the *first* settled
        // frame it is still the pre-zoom value while ppp has already moved — sizing
        // then yields a window at the wrong fraction of the screen (e.g. ~71%
        // instead of 95%, off-center). Waiting `SETTLE_HOLD_FRAMES` lets
        // monitor_size catch up to the settled ppp so the round-trip cancels. The
        // 10-frame escape hatch still guarantees we never stay hidden forever.
        if self.settled_frames < SETTLE_HOLD_FRAMES && self.startup_frames < 10 {
            return;
        }

        match ctx.input(|i| i.viewport().monitor_size) {
            Some(mon) => {
                let min = egui::vec2(900.0, 520.0);
                match (self.setup.window_size, self.setup.window_pos) {
                    // Restore the operator's last geometry, clamped to the
                    // current monitor so a changed display can't reopen the
                    // window off-screen.
                    (Some(size), Some(pos)) => {
                        let size = egui::vec2(size[0], size[1]).max(min).min(mon);
                        let pos = egui::pos2(
                            pos[0].clamp(0.0, (mon.x - size.x).max(0.0)),
                            pos[1].clamp(0.0, (mon.y - size.y).max(0.0)),
                        );
                        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(size));
                        ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(pos));
                    }
                    // First run: fit on-screen with headroom for the title bar
                    // and desktop panels. Centring by content size alone
                    // overflows the bottom-right; 0.90 leaves an even margin.
                    // Later runs restore the saved geometry above.
                    _ => {
                        let inner = (mon * 0.90).max(min);
                        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(inner));
                        ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(
                            ((mon - inner) * 0.5).to_pos2(),
                        ));
                    }
                }
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                self.window_sized = true;
            }
            // Monitor size not reported yet — wait a few frames, then reveal at
            // the fallback size rather than staying hidden forever.
            None if self.startup_frames >= 10 => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                self.window_sized = true;
            }
            None => {}
        }
    }

    /// Capture the live window geometry each frame and persist it (debounced)
    /// so the window reopens where the operator left it. Writes ~1 s after the
    /// last resize/move, only when the geometry actually differs from what's on
    /// disk — minimal file churn, no dependence on an eframe save/exit hook.
    fn track_window_geometry(&mut self, ctx: &egui::Context) {
        // Don't capture until the one-shot startup sizing has applied — the
        // first frames report the hidden fallback geometry.
        if !self.window_sized {
            return;
        }
        // Full screen covers the display: not a geometry to reopen with.
        if super::fake_fullscreen::is_active() {
            return;
        }
        let (inner, outer) = ctx.input(|i| (i.viewport().inner_rect, i.viewport().outer_rect));
        let (Some(inner), Some(outer)) = (inner, outer) else {
            return;
        };
        let size = inner.size();
        let pos = outer.min;
        // Skip degenerate / minimised frames.
        if !(size.x.is_finite() && size.y.is_finite() && pos.x.is_finite() && pos.y.is_finite())
            || size.x < 200.0
            || size.y < 200.0
        {
            return;
        }
        let geom = ([size.x, size.y], [pos.x, pos.y]);

        // Mirror into setup so `save_app_preferences` serializes it.
        self.setup.window_size = Some(geom.0);
        self.setup.window_pos = Some(geom.1);

        let now = ctx.input(|i| i.time);
        let geom_eq = |a: &([f32; 2], [f32; 2]), b: &([f32; 2], [f32; 2])| {
            let near = |x: f32, y: f32| (x - y).abs() < 0.5;
            near(a.0[0], b.0[0])
                && near(a.0[1], b.0[1])
                && near(a.1[0], b.1[0])
                && near(a.1[1], b.1[1])
        };

        // Still moving/resizing this frame → reset the debounce timer.
        if self.last_seen_geometry.is_none_or(|g| !geom_eq(&g, &geom)) {
            self.last_seen_geometry = Some(geom);
            self.geometry_dirty_at = Some(now);
            return;
        }
        // Stable this frame: persist once it has held for the debounce window
        // and differs from what's on disk.
        if let Some(t) = self.geometry_dirty_at {
            if now - t >= GEOMETRY_SAVE_DEBOUNCE {
                if self.last_saved_geometry.is_none_or(|g| !geom_eq(&g, &geom)) {
                    super::setup_tab::save_app_preferences(&self.setup);
                    self.last_saved_geometry = Some(geom);
                }
                self.geometry_dirty_at = None;
            }
        }
    }

    /// Real horizontal PPI of the monitor whose physical resolution is
    /// `monitor_px`, from a cache of [`crate::platform::enumerate`] refreshed
    /// only when the monitor changes. Returns `None` when physical metrics are
    /// unavailable, so the scaler falls back to respecting the OS scale factor.
    fn current_ppi(&mut self, monitor_px: Option<(u32, u32)>) -> Option<f32> {
        let monitor_px = monitor_px?;
        if self.last_monitor_px != Some(monitor_px) {
            self.monitors = crate::platform::enumerate();
            self.last_monitor_px = Some(monitor_px);
        }
        match self.monitors.as_slice() {
            [] => None,
            // Single display: use it regardless of an exact resolution match —
            // robust for laptops / Pi touchscreens and backends that report the
            // panel's native rather than its current mode.
            [only] => Some(only.ppi).filter(|p| *p > 0.0),
            // Multiple displays: match by physical resolution (±2 px rounding).
            many => {
                let close = |a: u32, b: u32| a.abs_diff(b) <= 2;
                many.iter()
                    .find(|m| close(m.px_w, monitor_px.0) && close(m.px_h, monitor_px.1))
                    .map(|m| m.ppi)
                    .filter(|p| *p > 0.0)
            }
        }
    }

    /// Draw the post-capture confirmation popup, if one is active. Centered,
    /// auto-fades after ~10 s, or dismisses early once the console sends ≥3
    /// parameter updates (operator back at the desk) — both skipped once the
    /// operator clicks or scrolls it (which pins it open). The × dismisses it;
    /// "Reload snapshot to verify" re-recalls the snapshot (force-send) so the
    /// operator can watch the surface confirm.
    fn draw_capture_confirm(&mut self, ctx: &egui::Context) {
        use std::time::Duration;
        const VISIBLE: Duration = Duration::from_secs(8);
        const FADE: Duration = Duration::from_secs(2);
        /// Inbound console parameter updates after which the popup self-dismisses.
        const DISMISS_AFTER_UPDATES: u64 = 3;

        // Take ownership for the frame so we can render without borrowing self;
        // we put it back at the end unless it should close.
        let Some(mut cc) = self.capture_confirm.take() else {
            return;
        };

        // Auto-dismiss once the console reports activity (≥3 parameter updates
        // since the popup appeared), unless the operator has pinned it. Uses
        // the live mirror's monotonic generation counter as the update count.
        if !cc.pinned {
            if let Ok(state) = self.state.try_read() {
                let gen_now = state.generation();
                match cc.seen_gen_base {
                    None => cc.seen_gen_base = Some(gen_now),
                    Some(base) => {
                        if gen_now.saturating_sub(base) >= DISMISS_AFTER_UPDATES {
                            return; // drop `cc` → closed
                        }
                    }
                }
            }
        }

        let alpha = if cc.pinned {
            1.0
        } else {
            let e = cc.started_at.elapsed();
            if e < VISIBLE {
                1.0
            } else if e < VISIBLE + FADE {
                1.0 - (e - VISIBLE).as_secs_f32() / FADE.as_secs_f32()
            } else {
                // Fully faded — drop `cc` (leaves capture_confirm None) and close.
                return;
            }
        };

        let mut dismiss = false;
        let mut reload = false;

        let area = egui::Area::new(egui::Id::new("capture_confirm_popup"))
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .show(ctx, |ui| {
                ui.set_opacity(alpha);
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.set_max_width(440.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(format!(
                                "Captured ‘{}’ ({} params)",
                                cc.name,
                                cc.params.len()
                            ))
                            .strong(),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .button("×")
                                .on_hover_text(help(HelpKey::Dismiss))
                                .clicked()
                            {
                                dismiss = true;
                            }
                        });
                    });
                    ui.separator();
                    egui::ScrollArea::vertical()
                        .max_height(360.0)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            egui::Grid::new("capture_confirm_params")
                                .num_columns(2)
                                .striped(true)
                                .show(ui, |ui| {
                                    for (label, value) in &cc.params {
                                        ui.label(label);
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| ui.monospace(value),
                                        );
                                        ui.end_row();
                                    }
                                });
                        });
                    ui.separator();
                    if ui
                        .add_sized(
                            [ui.available_width(), 28.0],
                            egui::Button::new("Reload snapshot to verify"),
                        )
                        .on_hover_text(help(HelpKey::SnapshotReRecall))
                        .clicked()
                    {
                        reload = true;
                    }
                });
            });

        // A click or scroll inside the popup pins it open (cancels the fade).
        // Mere hover does not.
        let hovered = area.response.contains_pointer();
        let activity = ctx.input(|i| i.pointer.any_pressed() || i.smooth_scroll_delta.y != 0.0);
        if hovered && activity {
            cc.pinned = true;
        }

        if dismiss {
            return; // drop `cc` → closed
        }
        if reload {
            cc.pinned = true;
            super::snapshots_tab::recall_snapshot_by_id(
                cc.snapshot_id,
                &self.cue_manager,
                &self.palette_manager,
                &self.snapshot_engine,
                &self.runtime,
                &self.ui_tx,
                false,
            );
        }
        // Keep showing.
        self.capture_confirm = Some(cc);
    }

    /// Take a loaded show's network settings into Setup. A live connection
    /// stays as it is, except that the cues' Go.dot triggers go to this show's
    /// Go.dot from now on.
    fn take_show_connection(&mut self, conn: &crate::persistence::show_file::ConnectionSettings) {
        super::setup_tab::apply_connection_settings(&mut self.setup, conn);
        self.trigger_dispatcher
            .set_godot_target(super::setup_tab::godot_trigger_target(&self.setup));
    }

    /// What the operator has to know about the connection after opening a show
    /// saved for `family`.
    fn show_connection_notes(&self, family: crate::model::family::ConsoleFamily) -> Vec<String> {
        let mut notes = Vec::new();
        if family != self.setup.console_family {
            notes.push(format!(
                "This show was saved for {}; Connect uses {}, as set here",
                family.label(),
                self.setup.console_family.label()
            ));
        }
        if self.connected.load(Ordering::Relaxed) && super::setup_tab::needs_reconnect(&self.setup)
        {
            notes.push("Reconnect to apply this show's connection settings".into());
        }
        notes
    }

    /// Report progress on the Setup status line, unless it holds a warning:
    /// "Trigger listener failed" was gone a moment later, under "Connected".
    fn report_progress(&mut self, text: &str) {
        if self
            .setup
            .status_message
            .as_ref()
            .is_none_or(|m| m.help.is_none())
        {
            self.setup.status_message = Some(text.into());
        }
    }

    /// Move any engine handles produced by the connect-console task into the
    /// per-tab fields. Called each frame before draining UI events so that a
    /// `ConnectionEstablished` event arriving in the same frame finds the
    /// engines already in place.
    fn pickup_pending_engines(&mut self) {
        let pending = self
            .pending_engines
            .lock()
            .ok()
            .and_then(|mut slot| slot.take());
        if let Some(p) = pending {
            // Disconnect came after these were published (audit M2).
            if p.token.is_cancelled() {
                return;
            }
            self.engines_token = Some(p.token);
            // `None` on a Pad-only session: SD/Quantum bind no GP socket.
            self.sender = p.sender;
            self.snapshot_engine = Some(p.snapshot_engine);
            self.macro_engine = Some(p.macro_engine);
            if p.ipad_sender.is_some() {
                self.ipad_sender = p.ipad_sender;
            }
            // Hand the fresh write path to the sidecar service — its watch
            // sees the change and runs a console-wins sync sweep. The connect
            // task built it, so it already shares this connection's sent-value
            // log (sidecar writes are screened from gang/pan propagation when
            // the console echoes them) and its console profile.
            let _ =
                self.sidecar_senders_tx
                    .send(Some(crate::console::sidecar_service::SidecarLink {
                        tx: p.console_tx,
                        daemon: p.daemon,
                    }));
        }
    }

    /// Draw the two thin progress lines under the tab bar — inbound (the
    /// console dump flood) in green on top, outbound (snapshot/cue/macro recall
    /// sends) in blue below — matching the OSC log's In/Out color convention.
    /// Each bar eases its drawn fraction and fades out on completion so it reads
    /// smoothly rather than snapping; either can animate independently.
    fn draw_recall_progress(&mut self, ctx: &egui::Context, area: egui::Rect) {
        let dt = ctx.input(|i| i.stable_dt).clamp(0.0, 0.1);
        let in_view = self.progress.inbound.snapshot();
        let out_view = self.progress.outbound.snapshot();

        // Paint on the BACKGROUND layer (where panels render), not a foreground
        // layer: that keeps the bars on top of the tab content but BELOW
        // floating windows (`Order::Middle`) — otherwise they cover popups like
        // the scope editor. This is called AFTER the CentralPanel renders, so
        // the bar shapes are appended on top of its content within the same
        // background layer. `area` is the content rect captured before the
        // CentralPanel consumed it. Reserves no layout space → no reflow.
        let painter = ctx.layer_painter(egui::LayerId::background());

        // Inbound (green) sits at the very top edge, outbound (blue) 3px below.
        let in_anim = Self::draw_one_progress_bar(
            &painter,
            area,
            in_view,
            &mut self.progress_ui_in,
            dt,
            super::theme::ACCENT_GREEN,
            0.0,
        );
        let out_anim = Self::draw_one_progress_bar(
            &painter,
            area,
            out_view,
            &mut self.progress_ui_out,
            dt,
            super::theme::ACCENT_BLUE,
            3.0,
        );

        // Keep repainting while either bar is animating so the ease/fade runs
        // even when nothing else requests frames.
        if in_anim || out_anim {
            ctx.request_repaint();
        }
    }

    /// Advance one progress bar's easing/fade and draw it (in `color`) if it is
    /// active or still fading. Returns whether the bar needs further animation
    /// frames. Associated fn (no `&self`) so the two bars can borrow their own
    /// easing state mutably without aliasing.
    ///
    /// Painted via the supplied background-layer `painter` (no `TopBottomPanel`),
    /// so it consumes no layout space: whether 0, 1, or 2 bars are visible, the
    /// CentralPanel never reflows. `y_offset` stacks the bars (0 for the top
    /// one, 3 for the one below) relative to `area.top()`.
    fn draw_one_progress_bar(
        painter: &egui::Painter,
        area: egui::Rect,
        view: crate::model::recall_progress::RecallProgressView,
        st: &mut RecallProgressUi,
        dt: f32,
        color: egui::Color32,
        y_offset: f32,
    ) -> bool {
        // A new op (generation bumped) resets the easing/fade.
        if view.generation != st.last_generation {
            st.last_generation = view.generation;
            st.smoothed = 0.0;
            st.fade = 1.0;
            st.sweep = 0.0;
        }

        // Target fraction. Time mode (a timed cue recall) fills over its
        // max(pre_wait+fade) window — recomputed live so an operator override
        // that shrinks the window advances the bar toward the nearer finish.
        // Otherwise: determinate when a total is known, else a looping sweep.
        use crate::model::recall_progress::ProgressMode;
        let target = if view.mode == ProgressMode::Time {
            let raw = view.time_fraction();
            if view.active { raw.min(0.99) } else { 1.0 }
        } else if view.total > 0 {
            let raw = view.done as f32 / view.total as f32;
            // Hold just shy of full while active so the plateau-snap to 100%
            // reads as completion; allow full once the op has finished.
            if view.active { raw.min(0.99) } else { 1.0 }
        } else if view.active {
            st.sweep = (st.sweep + dt * 0.6) % 1.0;
            st.sweep
        } else {
            1.0
        };

        if !view.active && target >= 1.0 {
            st.smoothed = 1.0; // snap to full on completion
        } else {
            st.smoothed += (target - st.smoothed) * 0.25; // ease
        }

        // Fade out once the op is done.
        if !view.active {
            st.fade -= dt / 0.4;
        }

        // Don't draw during a determinate op's pre-stream handshake (active,
        // known total, nothing received yet) — that's the multi-second gap
        // before the console starts flooding on connect — nor when fully idle.
        let pre_stream = view.active && view.total > 0 && view.done == 0;
        if pre_stream || (!view.active && st.fade <= 0.0) {
            return false;
        }

        let frac = st.smoothed.clamp(0.0, 1.0);
        let alpha = st.fade.clamp(0.0, 1.0);

        // Paint at the top of the content area. No layout allocation → no
        // reflow. The bar spans the full content width at `area.top() + offset`.
        let top = area.top() + y_offset;
        let track = egui::Rect::from_min_max(
            egui::pos2(area.left(), top),
            egui::pos2(area.right(), top + 3.0),
        );
        // Subtle track, then the accent fill — both alpha-modulated so the whole
        // bar fades out together on completion.
        painter.rect_filled(
            track,
            0.0,
            super::theme::bg_panel().gamma_multiply(alpha * 0.5),
        );
        let mut fill = track;
        fill.set_width(track.width() * frac);
        painter.rect_filled(fill, 0.0, color.gamma_multiply(alpha));

        true
    }

    /// Process UI events from async tasks.
    fn drain_events(&mut self) {
        self.pickup_pending_engines();
        while let Ok(event) = self.ui_rx.try_recv() {
            let event = match event {
                UiEvent::OfConnection { token, .. } if token.is_cancelled() => continue,
                UiEvent::OfConnection { event, .. } => *event,
                event => event,
            };
            match event {
                UiEvent::OfConnection { .. } => {}
                // Both are ignored once their connection has been cancelled:
                // Disconnect was pressed meanwhile (audit M1/M2).
                UiEvent::ConnectionEstablished { token } => {
                    if token.is_cancelled() {
                        continue;
                    }
                    self.connected.store(true, Ordering::Relaxed);
                    self.report_progress("Connected to console");
                }
                UiEvent::ConnectionFailed { token, message } => {
                    if token.is_cancelled() {
                        continue;
                    }
                    self.connected.store(false, Ordering::Relaxed);
                    // Nothing is connecting any more (see `CueNotFired`).
                    token.cancel();
                    self.cancel_token = None;
                    self.setup.status_message = Some(StatusMessage::with_help(
                        format!("Connection failed: {message}"),
                        HelpKey::SetupWarnConnectionFailed,
                    ));
                }
                UiEvent::Disconnected => {
                    // `do_disconnect` has already cancelled and dropped the
                    // connection's token; this event only tidies up after it.
                    // Engines belonging to a cancelled connection go. A fast
                    // reconnect's engines may already be installed: keep them.
                    if self.engines_token.as_ref().is_none_or(|t| t.is_cancelled()) {
                        self.engines_token = None;
                        self.sender = None;
                        self.ipad_sender = None;
                        self.snapshot_engine = None;
                        self.macro_engine = None;
                        // Sidecar service: no console link → no sends.
                        let _ = self.sidecar_senders_tx.send(None);
                    }
                    // A newer connection has started since this Disconnect (a
                    // macro running [Disconnect, Connect] in one go): its
                    // token, flag and status are not this event's to clear.
                    // Clearing its token used to orphan it (audit M1).
                    if self
                        .cancel_token
                        .as_ref()
                        .is_some_and(|t| !t.is_cancelled())
                    {
                        continue;
                    }
                    self.connected.store(false, Ordering::Relaxed);
                    self.cancel_token = None;
                    if let Ok(mut slot) = self.pending_engines.lock() {
                        slot.take();
                    }
                    self.setup.ipad_connected = false;
                    self.setup.ipad_silent = false;
                    self.setup.status_message = Some("Disconnected".into());
                    self.monitor.monitor_server_running = false;
                    self.monitor.web_server_running = false;
                }
                UiEvent::SnapshotCaptured { name, param_count } => {
                    self.snapshots.status_message =
                        Some(format!("Captured '{name}' ({param_count} params)").into());
                }
                UiEvent::SnapshotCaptureConfirm {
                    snapshot_id,
                    name,
                    params,
                } => {
                    self.snapshots.status_message =
                        Some(format!("Captured '{name}' ({} params)", params.len()).into());
                    self.capture_confirm = Some(CaptureConfirm {
                        snapshot_id,
                        name,
                        params,
                        started_at: std::time::Instant::now(),
                        pinned: false,
                        seen_gen_base: None,
                    });
                }
                UiEvent::SnapshotRecalled { name, params_sent } => {
                    self.snapshots.status_message =
                        Some(format!("Recalled '{name}' ({params_sent} params sent)").into());
                }
                UiEvent::SnapshotScopeApplied { name, ok } => {
                    // Saved: the scope window no longer counts it as unsaved.
                    self.snapshots.scope_editor.finish_scope_save(ok);
                    self.snapshots.status_message = Some(if ok {
                        format!("Saved scope to '{name}'").into()
                    } else {
                        format!("Scope not saved — snapshot '{name}' no longer exists").into()
                    });
                }
                UiEvent::SnapshotEditsApplied(result) => {
                    self.snapshots.status_message = Some(match result {
                        Some((name, applied)) if applied.any() => {
                            let mut parts: Vec<String> = Vec::new();
                            if applied.values > 0 {
                                parts.push(format!(
                                    "{} value{}",
                                    applied.values,
                                    if applied.values == 1 { "" } else { "s" }
                                ));
                            }
                            if applied.scope > 0 {
                                parts.push(format!(
                                    "{} scope change{}",
                                    applied.scope,
                                    if applied.scope == 1 { "" } else { "s" }
                                ));
                            }
                            format!("Saved {} to '{name}'", parts.join(" and ")).into()
                        }
                        Some((name, _)) => {
                            format!("'{name}' already held those values: nothing to save").into()
                        }
                        None => "Cell edits not saved: the snapshot no longer exists".into(),
                    });
                }
                UiEvent::LiveValueSent { addr, sent } => {
                    self.snapshots.status_message = Some(if sent {
                        format!("Sent {addr} to the console").into()
                    } else {
                        format!("{addr} could not be sent on this connection").into()
                    });
                }
                UiEvent::MixPasted(result) => self.mix_copy.pasted(result),
                UiEvent::MixPasteUndone(restored) => self.mix_copy.undone(restored),
                UiEvent::CueRecalled { .. } => {
                    // The Live tab used to surface a "Cue X.Y recalled
                    // (N params)" line here; now that the transport
                    // lives in the top bar there's no place to print
                    // that, so the event is just consumed for any
                    // downstream listeners (logs, etc.).
                }
                UiEvent::MacroExecuted {
                    name,
                    steps_executed,
                    steps_skipped,
                } => {
                    let suffix = if steps_skipped > 0 {
                        format!(", {steps_skipped} skipped")
                    } else {
                        String::new()
                    };
                    self.macros.last_execution_info =
                        Some(format!("Executed '{name}' ({steps_executed} sent{suffix})"));
                }
                UiEvent::MacroExecutionFailed(msg) => {
                    self.macros.status_message = Some(format!("Run failed: {msg}").into());
                }
                UiEvent::MacroRecordingStopped { step_count } => {
                    self.macros.status_message =
                        Some(format!("Recording stopped: {step_count} steps captured").into());
                }
                UiEvent::PaletteCaptured { name, param_count } => {
                    self.palettes_ui.status_message =
                        Some(format!("Captured palette '{name}' ({param_count} EQ params)").into());
                }
                UiEvent::PaletteLinked {
                    palette_name,
                    snapshot_name,
                } => {
                    self.palettes_ui.status_message =
                        Some(format!("Linked '{palette_name}' to '{snapshot_name}'").into());
                }
                UiEvent::PaletteBulkAssigned {
                    palette_name,
                    linked,
                    count,
                } => {
                    let verb = if linked { "Assigned" } else { "Cleared" };
                    self.palettes_ui.status_message =
                        Some(format!("{verb} '{palette_name}' on {count} slot(s)").into());
                }
                UiEvent::PaletteUpdated {
                    name,
                    affected_count,
                } => {
                    self.palettes_ui.status_message = Some(
                        format!("Updated '{name}' — {affected_count} snapshots affected").into(),
                    );
                }
                UiEvent::PaletteRevert { palette_id } => {
                    // Drop the palette's in-session overlay, stop the absorb loop
                    // re-capturing those params, and reload the last-captured
                    // values onto the desk.
                    let pmgr = self.palette_manager.clone();
                    let dirty = self.dirty_tracker.clone();
                    let engine = self.snapshot_engine.clone();
                    self.runtime.spawn(async move {
                        let palette = {
                            let mut mgr = pmgr.write().await;
                            let Some(p) = mgr.get_palette_mut(&palette_id) else {
                                return;
                            };
                            p.discard_working();
                            p.clone()
                        };
                        {
                            let mut t = dirty.write().await;
                            for kind in palette.kinds() {
                                t.clear_channel_section(&palette.channel, kind.section());
                            }
                        }
                        if let Some(engine) = engine {
                            engine.reload_palette(&palette).await;
                        }
                    });
                }
                UiEvent::ShowFileLoaded {
                    from,
                    save_path,
                    mut conn,
                    family,
                    recall,
                    parameter_safe,
                    cue_list_window,
                } => {
                    let recovered = from != save_path;
                    self.setup.show_file_toast = Some(super::setup_tab::ShowFileToast::done(
                        format!("Opened {from}"),
                    ));
                    let mut status = if from == save_path {
                        format!("Loaded: {from}")
                    } else {
                        format!("Recovered from {from}. Save writes to {save_path}")
                    };
                    // Flags given with the show on the command line win over
                    // what it holds, but not over the next show opened.
                    let flags = self.setup.cli_overrides.take();
                    if let Some(conn) = &mut conn {
                        let mut names = match flags {
                            Some((path, flags)) if path == save_path => flags.apply(conn),
                            _ => Vec::new(),
                        };
                        // The allowlists hold for every show; the show keeps
                        // its own (see `CliAllowlists`).
                        names.extend(self.setup.cli_allowlists.apply(&mut (**conn).clone()));
                        if !names.is_empty() {
                            status += &format!(". From the command line: {}", names.join(", "));
                        }
                    }
                    // Only now does the path change (audit M6).
                    self.setup.show_file_path = save_path;
                    self.setup.cue_list_window.set_from_show(cue_list_window);
                    // If this load resolved a recovery, flag it so the dialog
                    // can offer to repair the original path.
                    // Another show opened meanwhile ends it: it would offer to
                    // write that one over the damaged file.
                    match &mut self.recovery_dialog {
                        Some(rd)
                            if from != self.setup.show_file_path
                                && rd.original_path == self.setup.show_file_path =>
                        {
                            rd.recovered = true;
                        }
                        dialog => *dialog = None,
                    }
                    super::show_switch::applied();
                    super::snapshots_tab::forget_show(&mut self.snapshots);
                    self.macros.forget_show();
                    // The show brought a (possibly different) sidecar
                    // binding table — console wins over the motors.
                    let _ = self
                        .sidecar_svc_tx
                        .send(crate::console::sidecar_service::SvcCmd::SyncSurface);
                    self.snapshots.scope_editor.console_recall = recall;
                    self.snapshots
                        .scope_editor
                        .set_safe_from_show(parameter_safe);
                    self.publish_parameter_safe();
                    // Cell edits waiting for OK belonged to the old show's
                    // snapshots.
                    self.snapshots.scope_editor.drop_staged_edits();
                    self.after_show_switch();
                    if let Some(c) = &conn {
                        self.auto_update_on_recall
                            .store(c.auto_update_on_recall, Ordering::Relaxed);
                        self.snapshot_sync_direction
                            .set(c.effective_sync_direction());
                    }
                    if let Some(conn) = conn {
                        self.take_show_connection(&conn);
                        // One-time migration: pacing used to live on
                        // the show file. If the user opens an old show
                        // and prefs has no pacing yet, adopt the show's
                        // value as the new app-wide default. After this
                        // first migration, prefs is authoritative and
                        // `conn.send_pace_us` is ignored on load.
                        let current_pace =
                            self.send_pace_us.load(std::sync::atomic::Ordering::Relaxed);
                        if current_pace == 0 && conn.send_pace_us != 0 {
                            self.send_pace_us
                                .store(conn.send_pace_us, std::sync::atomic::Ordering::Relaxed);
                        }
                        let pace_to_save =
                            self.send_pace_us.load(std::sync::atomic::Ordering::Relaxed);
                        self.setup.send_pace_us = pace_to_save;
                        self.setup.ui_mode = conn.ui_mode;
                        // Mirror the loaded mode to app preferences so a later
                        // launch (without a show file) starts in this mode.
                        let prefs = AppPreferences {
                            ui_mode: Some(self.setup.ui_mode),
                            show_diagnostics: self.setup.show_diagnostics,
                            exclude_console_scope_from_auto_select: self
                                .setup
                                .exclude_console_scope_from_auto_select,
                            select_recalled_snapshot: self.setup.select_recalled_snapshot,
                            snapshot_sort: self.setup.snapshot_sort,
                            send_pace_us: pace_to_save,
                            ui_scale: self.setup.ui_scale,
                            color_theme: self.setup.color_theme,
                            help_language: self.setup.help_language.clone(),
                            window_size: self.setup.window_size,
                            window_pos: self.setup.window_pos,
                            last_open_dir: self.setup.last_open_dir.clone(),
                            midi: self.setup.midi.clone(),
                            sidecar_midi: self.setup.sidecar_midi.clone(),
                            // Console family / quirk overrides have no UI yet
                            // (Phase 1) — carry the on-disk values through so a
                            // hand-edited override survives this save.
                            ..AppPreferences::load()
                        };
                        if let Err(e) = prefs.save() {
                            tracing::warn!(error = %e, "Failed to save app preferences after show load");
                        }
                    }
                    let notes = self.show_connection_notes(family);
                    self.setup.status_message = Some(if notes.is_empty() {
                        status.into()
                    } else {
                        StatusMessage::with_help(
                            format!("{status}. {}", notes.join(". ")),
                            HelpKey::SetupWarnShowConnection,
                        )
                    });
                    if recovered {
                        // Saves still go to the corrupt original, so this
                        // content isn't saved anywhere yet: leaving must ask
                        // (audit R9).
                        self.mark_unsaved();
                    } else {
                        // The loaded show is the new "no unsaved changes"
                        // baseline. Taken once its connection settings are in
                        // the Setup fields, as they're in the fingerprint (R4).
                        self.take_saved_baseline();
                    }
                }
                UiEvent::TriggerTested { row_id, result } => {
                    if self.snapshots.trigger_test_pending == Some(row_id) {
                        self.snapshots.trigger_test_pending = None;
                    }
                    self.snapshots.trigger_test_result = Some((row_id, result));
                }
                UiEvent::ShowFileSaved {
                    path,
                    fingerprint,
                    show,
                } => {
                    self.setup.status_message = Some(format!("Saved: {path}").into());
                    self.setup.show_file_toast = Some(super::setup_tab::ShowFileToast::done(
                        format!("Saved {path}"),
                    ));
                    // Only now does a Save As move the show to its new path. Not
                    // if another show has been opened while this was written:
                    // that one's next Save would go over this file.
                    if show == super::show_switch::current_show() {
                        self.setup.show_file_path = path;
                        self.saved_fingerprint = Some(fingerprint);
                    }
                }
                // Dropping the guard ends the switch: autosave may run again.
                UiEvent::ShowSwitchDone(_switch) => {}
                UiEvent::NewShowCreated => {
                    // A new show's own settings start from the defaults too
                    // (audit M4); the network settings stay.
                    let defaults = crate::persistence::show_file::ConnectionSettings::default();
                    self.auto_update_on_recall
                        .store(defaults.auto_update_on_recall, Ordering::Relaxed);
                    self.snapshot_sync_direction
                        .set(defaults.effective_sync_direction());
                    self.setup.cue_list_window.set_from_show(None);
                    self.recovery_dialog = None;
                    // A save of the old show may have come in since New.
                    self.setup.show_file_path.clear();
                    super::show_switch::applied();
                    super::snapshots_tab::forget_show(&mut self.snapshots);
                    self.macros.forget_show();
                    self.snapshots.scope_editor.console_recall = Default::default();
                    self.snapshots
                        .scope_editor
                        .set_safe_from_show(Default::default());
                    self.publish_parameter_safe();
                    self.snapshots.scope_editor.drop_staged_edits();
                    // The sidecar's binding table is now empty.
                    let _ = self
                        .sidecar_svc_tx
                        .send(crate::console::sidecar_service::SvcCmd::SyncSurface);
                    self.after_show_switch();
                    self.take_saved_baseline();
                }
                UiEvent::ShowFileError(msg) => {
                    self.setup.show_file_toast =
                        Some(super::setup_tab::ShowFileToast::failed(msg.clone()));
                    self.setup.status_message = Some(StatusMessage::with_help(
                        msg,
                        HelpKey::SetupWarnShowFileError,
                    ));
                }
                UiEvent::FileDialogDone { purpose, path } => {
                    self.file_dialog_done(purpose, path);
                }
                UiEvent::OfflineHeldBack(what) => {
                    // One that was on its way when Offline mode ended is not
                    // for the next time it is switched on.
                    if self.offline_mode.load(Ordering::Relaxed) {
                        let at = chrono::Local::now().format("%H:%M:%S").to_string();
                        self.offline_held_back = Some((at, what));
                    }
                }
                UiEvent::SessionReportDone(result) => {
                    self.setup.status_message = Some(match result {
                        Ok(path) => format!("Session report written: {path}").into(),
                        Err(msg) => StatusMessage::with_help(
                            format!("Session report failed — {msg}"),
                            HelpKey::SetupSessionReport,
                        ),
                    });
                }
                UiEvent::AutosaveCompleted {
                    fingerprint,
                    wrote,
                    error,
                } => {
                    self.last_autosaved_fingerprint = fingerprint;
                    self.autosave_in_flight.store(false, Ordering::Relaxed);
                    if let Some(e) = error {
                        // A full disk used to fail silently (audit R9).
                        self.setup.status_message = Some(StatusMessage::with_help(
                            format!("Autosave failed: {e}"),
                            HelpKey::SetupWarnShowFileError,
                        ));
                    } else if wrote {
                        self.setup.status_message = Some("Autosaved".into());
                    }
                }
                UiEvent::ShowFileCorrupt { path, candidates } => {
                    self.setup.show_file_toast = Some(super::setup_tab::ShowFileToast::failed(
                        format!("{path} appears corrupt: choose a recovery candidate"),
                    ));
                    self.setup.status_message = Some(StatusMessage::with_help(
                        "Show file appears corrupt — choose a recovery candidate",
                        HelpKey::SetupWarnShowCorrupt,
                    ));
                    self.recovery_dialog = Some(RecoveryDialog {
                        original_path: path,
                        candidates,
                        recovered: false,
                    });
                }
                UiEvent::IpadConnected => {
                    self.setup.ipad_connected = true;
                    self.setup.ipad_silent = false;
                    let silent = Some(HelpKey::SetupWarnIpadSilent);
                    self.setup.status_message.take_if(|m| m.help == silent);
                    self.report_progress("iPad protocol connected");
                }
                UiEvent::IpadSilent { lost } => {
                    self.setup.ipad_connected = false;
                    self.setup.ipad_silent = true;
                    self.setup.status_message = Some(StatusMessage::with_help(
                        if lost {
                            "The console's iPad port has stopped answering"
                        } else {
                            "No reply from the console's iPad port"
                        },
                        HelpKey::SetupWarnIpadSilent,
                    ));
                }
                UiEvent::CueNotFired => {
                    let why = if self.cancel_token.is_some() {
                        "still connecting to the console"
                    } else {
                        "not connected to a console"
                    };
                    // Not over a failed save, which has to stay until read.
                    if self
                        .setup
                        .show_file_toast
                        .as_ref()
                        .is_none_or(|t| t.kind != super::setup_tab::ShowFileToastKind::Failed)
                    {
                        self.setup.show_file_toast = Some(super::setup_tab::ShowFileToast::notice(
                            format!("Cue not fired: {why}"),
                        ));
                    }
                }
                UiEvent::IpadConnectionFailed(msg) => {
                    self.setup.ipad_connected = false;
                    self.setup.status_message = Some(StatusMessage::with_help(
                        format!("iPad connection failed: {msg}"),
                        HelpKey::SetupWarnIpadConnFailed,
                    ));
                }
                UiEvent::FadeProgress { .. } => {
                    // Fade-progress display lived on the old Live tab.
                    // Drop it for now — could be re-surfaced as a thin
                    // overlay under the top-bar transport later if
                    // operators want it back.
                }
                UiEvent::MonitorClientConnected { name } => {
                    self.monitor.status_message = Some(format!("Client '{name}' connected").into());
                }
                UiEvent::MonitorClientDisconnected { name } => {
                    self.monitor.status_message =
                        Some(format!("Client '{name}' disconnected").into());
                }
                UiEvent::MonitorServerStarted => {
                    self.monitor.monitor_server_running = true;
                    self.report_progress("Monitor server started");
                }
                UiEvent::MonitorServerFailed(msg) => {
                    self.monitor.monitor_server_running = false;
                    self.setup.status_message = Some(StatusMessage::with_help(
                        format!("Monitor server failed: {msg}"),
                        HelpKey::SetupWarnMonitorServerFailed,
                    ));
                }
                UiEvent::WebServerStarted => {
                    self.monitor.web_server_running = true;
                    self.report_progress("Web monitor server started");
                }
                UiEvent::WebServerFailed(msg) => {
                    self.monitor.web_server_running = false;
                    self.setup.status_message = Some(StatusMessage::with_help(
                        format!("Web server failed: {msg}"),
                        HelpKey::SetupWarnWebServerFailed,
                    ));
                }
                UiEvent::TriggerListenerFailed(msg) => {
                    self.setup.status_message = Some(StatusMessage::with_help(
                        format!("Trigger listener failed: {msg}"),
                        HelpKey::SetupWarnTriggerListenerFailed,
                    ));
                }
                UiEvent::GoDotNotice(notice) => {
                    if notice.is_problem() {
                        tracing::warn!("{}", notice.sentence());
                    } else {
                        tracing::info!("{}", notice.sentence());
                    }
                    self.setup.status_message = Some(notice.sentence().into());
                }
                UiEvent::GoDotCaptured {
                    outcome,
                    number,
                    name,
                    messages,
                    what,
                } => {
                    let number = if number.is_empty() {
                        String::new()
                    } else {
                        format!(", cue {number}")
                    };
                    let noun = if messages == 1 { "message" } else { "messages" };
                    self.snapshots.status_message = Some(
                        format!("Go.dot {what} {outcome}: {name}{number} ({messages} {noun})")
                            .into(),
                    );
                }
                UiEvent::GoDotCaptureFailed(message) => {
                    tracing::warn!("{message}");
                    self.snapshots.status_message = Some(message.into());
                }
                // ── Macro-emitted app-internal commands ─────────────
                UiEvent::MacroFireGo => {
                    super::cue_transport::fire_go(
                        &self.cue_manager,
                        &self.palette_manager,
                        &self.snapshot_engine,
                        &self.runtime,
                        &self.ui_tx,
                    );
                }
                UiEvent::MacroFirePrev => {
                    super::cue_transport::fire_prev(
                        &self.cue_manager,
                        &self.palette_manager,
                        &self.snapshot_engine,
                        &self.runtime,
                        &self.ui_tx,
                    );
                }
                UiEvent::MacroConnect if self.connected.load(Ordering::Relaxed) => {
                    // Already connected — ignore the macro-driven Connect so
                    // automation can't churn a live session (the on-screen
                    // button is likewise hidden while connected).
                    tracing::warn!("MacroConnect ignored — already connected");
                }
                UiEvent::MacroConnect => {
                    // Macro-driven Connect routes to the same
                    // start_connection helper the operator's Connect
                    // button uses, with the current Setup-tab state.
                    super::setup_tab::start_connection(
                        &mut self.setup,
                        &self.state,
                        &self.cue_manager,
                        &self.macro_manager,
                        &self.monitor_manager,
                        &self.palette_manager,
                        &self.gang_manager,
                        &self.pan_link_bindings,
                        &self.offline_mode,
                        &self.auto_update_on_recall,
                        &self.snapshot_sync_direction,
                        &self.parameter_safe,
                        &self.dirty_tracker,
                        &self.last_received,
                        &self.pending_engines,
                        &self.trigger_dispatcher,
                        &self.connected,
                        &mut self.cancel_token,
                        &self.osc_log,
                        &self.send_pace_us,
                        &self.progress,
                        &self.runtime,
                        &self.ui_tx,
                        &self.egui_ctx,
                    );
                }
                UiEvent::MacroDisconnect => {
                    super::setup_tab::do_disconnect(
                        &self.connected,
                        &mut self.cancel_token,
                        &self.ui_tx,
                    );
                }
                UiEvent::MacroRecallSnapshot { snapshot_id } => {
                    let cue_mgr = self.cue_manager.clone();
                    let pmgr = self.palette_manager.clone();
                    let engine = self.snapshot_engine.clone();
                    let tx = self.ui_tx.clone();
                    self.runtime.spawn(async move {
                        if let Err(e) =
                            macro_actions::recall_snapshot(engine, &cue_mgr, &pmgr, snapshot_id)
                                .await
                        {
                            let _ = tx.send(UiEvent::MacroExecutionFailed(e));
                        }
                    });
                }
                UiEvent::MacroRecallPalette {
                    palette_id,
                    channel,
                } => {
                    let pmgr = self.palette_manager.clone();
                    let engine = self.snapshot_engine.clone();
                    let tx = self.ui_tx.clone();
                    // Its place in the order of GOs is taken here: a GO step
                    // right after it must play after it.
                    let ready = pmgr.try_read().ok().map(|mgr| {
                        macro_actions::PaletteRecall::claim(engine.clone(), &mgr, palette_id)
                    });
                    self.runtime.spawn(async move {
                        let recall = match ready {
                            Some(recall) => recall,
                            None => macro_actions::PaletteRecall::claim(
                                engine,
                                &*pmgr.read().await,
                                palette_id,
                            ),
                        };
                        let done = match recall {
                            Ok(recall) => recall.run(&channel).await,
                            Err(e) => Err(e),
                        };
                        if let Err(e) = done {
                            let _ = tx.send(UiEvent::MacroExecutionFailed(e));
                        }
                    });
                }
                UiEvent::MacroQLabSend {
                    addr,
                    string_arg,
                    label,
                } => {
                    let to_godot = self.setup.cueing_system == CueingSystem::GoDot;
                    let label = if to_godot {
                        label.replacen("QLab", "Go.dot", 1)
                    } else {
                        label
                    };
                    if self.offline_mode.load(Ordering::Relaxed) {
                        tracing::info!("Offline mode: macro step '{label}' not sent");
                        let what = format!("macro step '{label}' not sent");
                        let _ = self.ui_tx.send(UiEvent::OfflineHeldBack(what));
                    } else if to_godot {
                        // The same step, said to Go.dot (contract §7.3).
                        match crate::osc::godot_cue_builder::macro_step_messages(
                            &addr,
                            string_arg.as_deref(),
                        ) {
                            Ok(msgs) => self.spawn_godot_send(msgs, &label),
                            Err(sentence) => {
                                let _ = self.ui_tx.send(UiEvent::MacroExecutionFailed(format!(
                                    "{label}: {sentence}"
                                )));
                            }
                        }
                    } else {
                        let args = match string_arg {
                            Some(s) => vec![rosc::OscType::String(s)],
                            None => vec![],
                        };
                        self.spawn_qlab_send(addr, args, &label);
                    }
                }
                UiEvent::StreamDeckButtonPressed { button_idx } => {
                    self.handle_streamdeck_button(button_idx);
                }
                UiEvent::StreamDeckConnected {
                    device_name,
                    button_count,
                } => {
                    tracing::info!(
                        device = %device_name,
                        button_count,
                        "Stream Deck connected"
                    );
                    // No status_message — the green dot in the SD card
                    // is enough; a yellow banner duplicates the signal
                    // and clutters the column.
                    let labels = self.streamdeck_resize_and_collect_labels(button_count as usize);
                    self.stream_deck_engine.refresh_all(labels);
                }
                UiEvent::StreamDeckDisconnected => {
                    tracing::info!("Stream Deck disconnected");
                }
                UiEvent::StreamDeckError { message } => {
                    tracing::warn!("Stream Deck error: {message}");
                    self.macros.status_message = Some(format!("Stream Deck: {message}").into());
                }
                UiEvent::SidecarMidiConnected {
                    port,
                    input,
                    output,
                } => {
                    tracing::info!(port = port + 1, input = %input, output = ?output, "Sidecar MIDI connected");
                    // Console wins on connect: the surface may sit at
                    // stale positions — push mirror values to the
                    // motors rather than trusting the hardware, and forget
                    // what was known about it before (audit M19).
                    let _ = self
                        .sidecar_svc_tx
                        .send(crate::console::sidecar_service::SvcCmd::SurfaceReconnected { port });
                    self.sidecar_tab.status_message =
                        Some(format!("Port {}: connected to {input}", port + 1));
                }
                UiEvent::SidecarOutputConnected { port } => {
                    let _ = self
                        .sidecar_svc_tx
                        .send(crate::console::sidecar_service::SvcCmd::OutputConnected { port });
                    self.sidecar_tab.status_message =
                        Some(format!("Port {}: feedback output connected", port + 1));
                }
                UiEvent::SidecarMidiDisconnected { port } => {
                    tracing::info!(port = port + 1, "Sidecar MIDI disconnected");
                    self.sidecar_tab.status_message =
                        Some(format!("Port {}: MIDI disconnected", port + 1));
                }
                UiEvent::SidecarError { message } => {
                    tracing::warn!("Sidecar MIDI error: {message}");
                    self.sidecar_tab.status_message = Some(format!("Sidecar: {message}"));
                }
                UiEvent::UpdateCheckResult(status) => {
                    self.setup.update_status = status;
                }
            }
        }
    }

    /// Fire-and-forget Go.dot command(s) — one message, or a bundle for
    /// "GO cue N" — to the current Setup-tab Go.dot IP / port (falls back to
    /// 127.0.0.1:8010 if empty/unset). `label` names the step in failure
    /// messages.
    fn spawn_godot_send(&self, msgs: Vec<rosc::OscMessage>, label: &str) {
        let godot_port: u16 = self.setup.godot_port.trim().parse().unwrap_or(8010);
        let godot_ip = self.setup.godot_ip.clone();
        let tx = self.ui_tx.clone();
        let label = label.to_string();
        self.runtime.spawn(async move {
            if let Err(e) = macro_actions::send_to_godot(&godot_ip, godot_port, &msgs, &label).await
            {
                let _ = tx.send(UiEvent::MacroExecutionFailed(e));
            }
        });
    }

    /// Fire-and-forget OSC message to QLab using the current Setup-tab
    /// IP / port (falls back to 127.0.0.1:53000 if empty/unset). `label`
    /// is the human-readable action name used in failure messages.
    fn spawn_qlab_send(&self, addr: String, args: Vec<rosc::OscType>, label: &str) {
        let qlab_port: u16 = self.setup.qlab_port.parse().unwrap_or(53000);
        let qlab_ip = if self.setup.qlab_ip.is_empty() {
            "127.0.0.1".to_string()
        } else {
            self.setup.qlab_ip.clone()
        };
        let tx = self.ui_tx.clone();
        let label = label.to_string();
        self.runtime.spawn(async move {
            let msg = rosc::OscMessage { addr, args };
            if let Err(e) = macro_actions::send_to_qlab(&qlab_ip, qlab_port, msg, &label).await {
                let _ = tx.send(UiEvent::MacroExecutionFailed(e));
            }
        });
    }

    /// Handle a Stream Deck button press: fire the next-to-fire macro
    /// for that button, advance the cursor (with wrap-around), then
    /// refresh the LCD to show the now-next-to-fire macro's name.
    /// Point the Stream Deck engine at the device the show wants whenever
    /// that changes: at launch, after a show load, when it's switched on or
    /// off. Only the Macros tab's controls used to connect it, so a show
    /// that had one came up without it (audit M22). The engine reconnects by
    /// itself after a replug.
    fn sync_streamdeck_target(&mut self) {
        let Ok(cfg) = self.stream_deck_config.try_read() else {
            return;
        };
        let want = cfg.enabled.then(|| cfg.device_serial.clone()).flatten();
        drop(cfg);
        if self.streamdeck_target.as_ref() == Some(&want) {
            return;
        }
        match &want {
            Some(serial) => self.stream_deck_engine.connect(serial.clone()),
            None => self.stream_deck_engine.disconnect(),
        }
        self.streamdeck_target = Some(want);
    }

    /// True if the scope window is open with changes that would be lost,
    /// in which case its "discard / save and close / stay" question is
    /// raised. Quit, Open and New wait for the answer: cell edits staged in
    /// the window are in no show file yet, and the working scope, timings
    /// and safe would otherwise be kept or dropped without the operator
    /// being asked.
    fn scope_window_asks_first(&mut self) -> bool {
        let editor = &mut self.snapshots.scope_editor;
        if editor.window_open && editor.has_unsaved_changes() {
            editor.close_prompt = true;
            true
        } else {
            false
        }
    }

    /// Write the scope editor's cell edits into one snapshot (stored values
    /// and, per cell, its place in the snapshot's own scope). A merge under
    /// the cue manager's lock; the result comes back as a status message.
    fn spawn_snapshot_edits(
        &self,
        snapshot_id: uuid::Uuid,
        edits: Vec<crate::model::snapshot::SnapshotCellEdit>,
        (aux, group, matrix): (u16, u16, u16),
    ) {
        let cue_mgr = self.cue_manager.clone();
        let tx = self.ui_tx.clone();
        self.runtime.spawn(async move {
            let result =
                cue_mgr
                    .write()
                    .await
                    .apply_snapshot_edits(snapshot_id, &edits, aux, group, matrix);
            let _ = tx.send(UiEvent::SnapshotEditsApplied(result));
        });
    }

    /// Send one value typed in the scope editor's live entry to the console.
    /// Returns why not, when it is refused. Refused offline: an offline send
    /// reports success without sending, and the mirror would then show a
    /// value the desk never got. The result of a send that does go out comes
    /// back as `UiEvent::LiveValueSent`.
    fn send_live_value(
        &self,
        addr: crate::model::parameter::ParameterAddress,
        value: crate::model::parameter::ParameterValue,
    ) -> Option<&'static str> {
        if self.offline_mode.load(Ordering::Relaxed) {
            return Some("Offline mode: nothing was sent");
        }
        let Some(link) = self.sidecar_senders_tx.borrow().clone() else {
            return Some("Not connected: nothing was sent");
        };
        let tx = self.ui_tx.clone();
        self.runtime.spawn(async move {
            let sent =
                crate::console::inbound::send_operator_value(&link.tx, &link.daemon, &addr, value)
                    .await
                    .is_sent();
            let _ = tx.send(UiEvent::LiveValueSent { addr, sent });
        });
        None
    }

    /// The Copy aux mix window, and what it asks for: a paste goes through
    /// the recall engine, which queues it among the recalls and offers its
    /// undo. Results come back as `UiEvent::MixPasted` / `MixPasteUndone`.
    fn draw_mix_copy(&mut self, ctx: &egui::Context) {
        use super::mix_copy_window::{MixCopyEnv, draw_mix_copy_window};
        if !self.mix_copy.open {
            return;
        }
        let engine = self.snapshot_engine.clone();
        let blocked = match &engine {
            None => Some("Not connected to the console"),
            Some(_) => super::snapshots_tab::capture_blocked(&self.state, &engine),
        };
        let env = MixCopyEnv {
            mono_overrides: self
                .pan_link_bindings
                .try_read()
                .ok()
                .map(|b| b.mono_overrides.clone()),
            // As the Pan Link engine has it: bus modes come with the iPad
            // connection only.
            assume_all_stereo: self.ipad_sender.is_none(),
            blocked,
            undo_label: engine
                .as_ref()
                .filter(|e| e.undo_is_mix_paste())
                .and_then(|e| e.undo_label()),
        };
        let action = {
            let console = self.state.try_read().ok();
            draw_mix_copy_window(ctx, &mut self.mix_copy, console.as_deref(), env)
        };
        if let Some(action) = action {
            self.run_mix_copy_action(action);
        }
    }

    /// Carry out what the Copy aux mix window asked for.
    fn run_mix_copy_action(&mut self, action: super::mix_copy_window::MixCopyAction) {
        use super::mix_copy_window::MixCopyAction;
        let Some(engine) = self.snapshot_engine.clone() else {
            self.mix_copy.refused("Not connected: nothing was sent");
            return;
        };
        let tx = self.ui_tx.clone();
        match action {
            MixCopyAction::Paste { writes, label } => {
                // Its place among the recalls is taken now, on the UI thread.
                let turn = engine.claim_palette();
                self.runtime.spawn(async move {
                    let result = engine.apply_mix_paste(turn, writes, label).await;
                    let _ = tx.send(UiEvent::MixPasted(result));
                });
            }
            MixCopyAction::Undo => {
                self.runtime.spawn(async move {
                    let restored = engine.undo_mix_paste().await.map(|r| r.parameters_sent);
                    let _ = tx.send(UiEvent::MixPasteUndone(restored));
                });
            }
        }
    }

    /// Hand the editor's safe to the recall engine if it changed since the
    /// last call. Cheap when nothing changed: one integer compare.
    fn publish_parameter_safe(&mut self) {
        let editor = &self.snapshots.scope_editor;
        if editor.safe_rev() != self.published_safe_rev {
            self.parameter_safe.set(editor.safe().clone());
            self.published_safe_rev = editor.safe_rev();
        }
    }

    /// Tidy up after Open or New has replaced the show (audit M4). The deck
    /// is repainted from the new show's buttons: `sync_streamdeck_target`
    /// only reconnects when the device changes, so the same deck kept the old
    /// show's labels. The desk changes marked dirty and the last recall's
    /// undo belonged to the old show too, and so did the record of palettes
    /// the desk already has: another version of the same show has the same
    /// palette ids, and revisions start at 0 with every load.
    fn after_show_switch(&self) {
        if let Some(device) = self.stream_deck_engine.connected_device() {
            let labels = self.streamdeck_resize_and_collect_labels(device.key_count as usize);
            self.stream_deck_engine.refresh_all(labels);
        }
        let dirty = self.dirty_tracker.clone();
        let engine = self.snapshot_engine.clone();
        if let Some(engine) = &engine {
            engine.clear_last_sent_palettes();
        }
        self.runtime.spawn(async move {
            dirty.write().await.clear();
            if let Some(engine) = engine {
                engine.clear_undo().await;
            }
        });
    }

    fn handle_streamdeck_button(&self, button_idx: usize) {
        let cfg = self.stream_deck_config.clone();
        let macro_mgr = self.macro_manager.clone();
        let macro_engine = self.macro_engine.clone();
        let sd_engine = self.stream_deck_engine.clone();
        let tx = self.ui_tx.clone();
        self.runtime.spawn(async move {
            // Take a snapshot of the macro_id to fire and advance the
            // cursor under a single write-lock.
            let macro_id_to_fire: Option<uuid::Uuid> = {
                let mut cfg_w = cfg.write().await;
                // Switched off: presses do nothing (audit M22).
                if !cfg_w.enabled {
                    return;
                }
                let Some(button) = cfg_w.buttons.get_mut(button_idx) else {
                    return;
                };
                if button.steps.is_empty() {
                    return;
                }
                let idx = (button.current_step as usize).min(button.steps.len() - 1);
                let macro_id = button.steps[idx].macro_id;
                button.advance();
                Some(macro_id)
            };
            let Some(macro_id) = macro_id_to_fire else {
                return;
            };
            // Fire the macro.
            if let Some(engine) = macro_engine {
                let mgr = macro_mgr.read().await;
                let macro_def = mgr.get_macro(&macro_id).cloned();
                drop(mgr);
                match macro_def {
                    Some(def) => {
                        engine.execute(&def).await;
                    }
                    None => {
                        let _ = tx.send(UiEvent::MacroExecutionFailed(format!(
                            "Stream Deck: macro {macro_id} no longer exists"
                        )));
                    }
                }
            } else {
                let _ = tx.send(UiEvent::MacroExecutionFailed(
                    "Stream Deck: macro engine not initialised — connect to console first".into(),
                ));
            }
            // Refresh the LCD with the new next-to-fire label + color. The
            // config lock is released before the macro manager is taken
            // (never hold both; audit H4).
            let next = cfg
                .read()
                .await
                .buttons
                .get(button_idx)
                .and_then(|b| b.next_step())
                .map(|s| (s.macro_id, s.color));
            let label = match next {
                Some((macro_id, _)) => macro_mgr
                    .read()
                    .await
                    .get_macro(&macro_id)
                    .map(|m| m.name.clone())
                    .unwrap_or_else(|| "(deleted)".into()),
                None => String::new(),
            };
            let bg = next
                .map(|(_, color)| color)
                .unwrap_or(crate::model::streamdeck::StepColor::BLACK);
            sd_engine.refresh_button(button_idx as u8, label, bg);
        });
    }

    /// Grow the StreamDeck per-button vector up to `count` (never
    /// truncating — assignments past the connected device's button
    /// count persist in the show file so switching to a smaller device
    /// doesn't destroy them), then build the per-slot label + bg color
    /// list for the device's visible buttons.
    fn streamdeck_resize_and_collect_labels(
        &self,
        count: usize,
    ) -> Vec<(String, crate::model::streamdeck::StepColor)> {
        // Synchronously block on the runtime to read+write — this
        // runs on the UI thread but operations are quick (memory only).
        let cfg = self.stream_deck_config.clone();
        let macro_mgr = self.macro_manager.clone();
        self.runtime.block_on(async move {
            // Copy what's needed from the config and release it before
            // taking the macro manager. Holding the config's write lock while
            // waiting on the macro manager formed a cycle with
            // `build_show_file` and the inbound path (audit H4).
            let steps: Vec<_> = {
                let mut cfg_w = cfg.write().await;
                if cfg_w.buttons.len() < count {
                    cfg_w.buttons.resize_with(count, Default::default);
                }
                (0..count)
                    .map(|i| {
                        let next = cfg_w.buttons.get(i).and_then(|b| b.next_step());
                        next.map(|s| (s.macro_id, s.color))
                    })
                    .collect()
            };
            let mgr = macro_mgr.read().await;
            steps
                .into_iter()
                .map(|next| {
                    let label = next
                        .map(|(macro_id, _)| {
                            mgr.get_macro(&macro_id)
                                .map(|m| m.name.clone())
                                .unwrap_or_else(|| "(deleted)".into())
                        })
                        .unwrap_or_default();
                    let bg = next
                        .map(|(_, color)| color)
                        .unwrap_or(crate::model::streamdeck::StepColor::BLACK);
                    (label, bg)
                })
                .collect()
        })
    }

    /// Take a periodic autosave when the session is quiet. Called once per
    /// frame. No-ops unless the show has a path, no recovery is pending, the
    /// console state has settled, no recall/cue burst is suppressing, and the
    /// autosave interval has elapsed. The actual build + write runs off-thread.
    fn maybe_autosave(&mut self) {
        use crate::persistence::backup;

        // Skip while a recovery dialog is open (don't autosave over an
        // unrecovered corrupt session).
        if self.recovery_dialog.is_some() {
            return;
        }
        // An untitled show autosaves into a scratch folder, so hours of
        // offline cue building survive a crash (audit H8). It used to be
        // skipped entirely.
        let untitled = self.setup.show_file_path.is_empty();
        let path = if untitled {
            match backup::untitled_autosave_path() {
                Some(p) => p,
                None => return,
            }
        } else {
            std::path::PathBuf::from(&self.setup.show_file_path)
        };
        let now = std::time::Instant::now();

        // Sample generation; a held lock means a write is in flight → not quiet.
        let generation = match self.state.try_read() {
            Ok(s) => s.generation(),
            Err(_) => return,
        };
        if generation != self.last_seen_generation {
            self.last_seen_generation = generation;
            self.generation_changed_at = now;
            return;
        }

        // Quiet gate: settled long enough AND nothing suppressing marks.
        if now.duration_since(self.generation_changed_at) < backup::QUIET_SETTLE {
            return;
        }
        let suppressed = self
            .dirty_tracker
            .try_read()
            .map(|d| d.is_suppressed())
            .unwrap_or(true);
        if suppressed {
            return;
        }

        // Interval + overlap gates.
        if now.duration_since(self.last_autosave_at) < backup::AUTOSAVE_INTERVAL {
            return;
        }
        if self.autosave_in_flight.load(Ordering::Relaxed) {
            return;
        }
        // Not while an Open or New is replacing the show.
        if super::show_switch::in_progress() {
            return;
        }
        let switch_epoch = super::show_switch::epoch();

        // All gates passed. Build connection settings on the UI thread, then
        // spawn the gather + write.
        let conn = super::setup_tab::connection_settings_from_setup(
            &self.setup,
            self.auto_update_on_recall.load(Ordering::Relaxed),
            self.snapshot_sync_direction.get(),
        );
        let console_recall = self.snapshots.scope_editor.console_recall.clone();
        let parameter_safe = (*self.parameter_safe.get()).clone();
        let cue_list_window = self.setup.cue_list_window.placement();
        let baseline = self.saved_fingerprint;

        let st = self.state.clone();
        let cue_mgr = self.cue_manager.clone();
        let macro_mgr = self.macro_manager.clone();
        let mon_mgr = self.monitor_manager.clone();
        let pmgr = self.palette_manager.clone();
        let gang_mgr = self.gang_manager.clone();
        let pl = self.pan_link_bindings.clone();
        let sd = self.stream_deck_config.clone();
        let sc = self.sidecar_config.clone();
        let dirty = self.dirty_tracker.clone();
        let prev_fp = self.last_autosaved_fingerprint;
        let tx = self.ui_tx.clone();
        let in_flight = self.autosave_in_flight.clone();

        self.autosave_in_flight.store(true, Ordering::Relaxed);
        self.last_autosave_at = now;

        self.autosave_task = Some(self.runtime.spawn(async move {
            // Re-check suppression now that we're scheduled — a recall may
            // have started in the gap. If so, abort without writing.
            if dirty.read().await.is_suppressed() {
                let _ = tx.send(UiEvent::AutosaveCompleted {
                    fingerprint: prev_fp,
                    wrote: false,
                    error: None,
                });
                in_flight.store(false, Ordering::Relaxed);
                return;
            }

            let show = super::setup_tab::build_show_file(
                &st,
                &cue_mgr,
                &macro_mgr,
                &mon_mgr,
                &pmgr,
                &gang_mgr,
                &pl,
                &sd,
                &sc,
                conn,
                console_recall,
                parameter_safe,
                cue_list_window,
            )
            .await;

            // An Open or New began while the show was being read: this may
            // be half of each, so it isn't written anywhere.
            if super::show_switch::epoch() != switch_epoch {
                let _ = tx.send(UiEvent::AutosaveCompleted {
                    fingerprint: prev_fp,
                    wrote: false,
                    error: None,
                });
                in_flight.store(false, Ordering::Relaxed);
                return;
            }

            // An untitled show nobody has touched has nothing to protect.
            if untitled && baseline == Some(show.edit_fingerprint()) {
                let _ = tx.send(UiEvent::AutosaveCompleted {
                    fingerprint: prev_fp,
                    wrote: false,
                    error: None,
                });
                in_flight.store(false, Ordering::Relaxed);
                return;
            }

            let json = match serde_json::to_vec_pretty(&show) {
                Ok(j) => j,
                Err(e) => {
                    tracing::warn!(error = %e, "Autosave serialize failed");
                    let _ = tx.send(UiEvent::AutosaveCompleted {
                        fingerprint: prev_fp,
                        wrote: false,
                        error: Some(format!("could not serialize the show: {e}")),
                    });
                    in_flight.store(false, Ordering::Relaxed);
                    return;
                }
            };

            let fingerprint = {
                use std::hash::Hasher;
                let mut h = std::collections::hash_map::DefaultHasher::new();
                h.write(&json);
                h.finish()
            };

            let mut wrote = false;
            let mut error = None;
            if fingerprint != prev_fp {
                match backup::write_and_rotate(&path, backup::BackupKind::Autosave, &json).await {
                    Ok(p) => {
                        tracing::info!(path = %p.display(), "Autosaved");
                        wrote = true;
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "Autosave write failed");
                        error = Some(e.to_string());
                    }
                }
            }

            let _ = tx.send(UiEvent::AutosaveCompleted {
                // Not written: keep the last good one, so the next interval
                // tries again instead of waiting for another edit (R9).
                fingerprint: if error.is_some() {
                    prev_fp
                } else {
                    fingerprint
                },
                wrote,
                error,
            });
            in_flight.store(false, Ordering::Relaxed);
        }));
    }

    /// Render the corruption-recovery modal, if open, and act on the
    /// operator's choice.
    /// The show-file toast: bottom centre, over every tab. "Saved" fades after
    /// a few seconds, a failure stays until dismissed, and a save still
    /// running after 10 s says so.
    fn draw_show_file_toast(&mut self, ctx: &egui::Context) {
        use super::setup_tab::ShowFileToastKind;
        const DONE_FOR: std::time::Duration = std::time::Duration::from_secs(4);
        const SLOW_AFTER: std::time::Duration = std::time::Duration::from_secs(10);

        let Some(toast) = &self.setup.show_file_toast else {
            return;
        };
        let age = toast.since.elapsed();
        if matches!(
            toast.kind,
            ShowFileToastKind::Done | ShowFileToastKind::Notice
        ) && age >= DONE_FOR
        {
            self.setup.show_file_toast = None;
            return;
        }
        let (text, colour) = match toast.kind {
            ShowFileToastKind::Busy if age >= SLOW_AFTER => (
                format!(
                    "{} still saving after {} s: the disk or folder may be waiting \
                     for a permission prompt",
                    toast.text,
                    age.as_secs()
                ),
                super::theme::TEXT_WARNING,
            ),
            ShowFileToastKind::Busy => (toast.text.clone(), super::theme::label_color()),
            ShowFileToastKind::Done => (format!("✔ {}", toast.text), super::theme::ACCENT_GREEN),
            ShowFileToastKind::Notice => (toast.text.clone(), super::theme::TEXT_WARNING),
            ShowFileToastKind::Failed => (format!("✖ {}", toast.text), super::theme::TEXT_WARNING),
        };
        let failed = toast.kind == ShowFileToastKind::Failed;
        let mut dismiss = false;
        egui::Area::new(egui::Id::new("show_file_toast"))
            .anchor(egui::Align2::CENTER_BOTTOM, [0.0, -48.0])
            .order(egui::Order::Foreground)
            .interactable(failed)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new(text).color(colour));
                        if failed && ui.small_button("×").on_hover_text("Dismiss").clicked() {
                            dismiss = true;
                        }
                    });
                });
            });
        if dismiss {
            self.setup.show_file_toast = None;
        } else if !failed {
            // Keep frames coming to fade "Saved" and update the slow notice.
            ctx.request_repaint_after(std::time::Duration::from_millis(500));
        }
    }

    fn draw_recovery_dialog(&mut self, ctx: &egui::Context) {
        if self.recovery_dialog.is_none() {
            return;
        }

        enum Action {
            None,
            Cancel,
            Load(std::path::PathBuf),
            SaveToOriginal,
        }
        let mut action = Action::None;

        {
            let rd = self.recovery_dialog.as_ref().unwrap();
            egui::Window::new("Recover show file")
                .collapsible(false)
                .resizable(true)
                .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
                .show(ctx, |ui| {
                    ui.label(
                        egui::RichText::new(format!(
                            "“{}” could not be loaded (truncated or bad header).",
                            rd.original_path
                        ))
                        .strong(),
                    )
                    .on_hover_help_inline(HelpKey::RecoveryInfoCorrupt);
                    if rd.recovered {
                        ui.colored_label(
                            super::theme::ACCENT_GREEN,
                            "Recovered. You can re-save it to the original path below.",
                        );
                    }
                    ui.separator();

                    if rd.candidates.is_empty() {
                        ui.label("No backups or autosaves were found for this show.")
                            .on_hover_help_inline(HelpKey::RecoveryInfoNoBackups);
                    } else {
                        ui.label("Choose a copy to restore (newest first):")
                            .on_hover_help_inline(HelpKey::RecoveryInfoChoose);
                        egui::ScrollArea::vertical()
                            .max_height(260.0)
                            .show(ui, |ui| {
                                for cand in &rd.candidates {
                                    ui.horizontal(|ui| {
                                        if ui
                                            .add_enabled(cand.valid, egui::Button::new("Load this"))
                                            .on_hover_text(help(HelpKey::RecoveryLoad))
                                            .on_disabled_hover_text(help(
                                                HelpKey::RecoveryLoadInvalid,
                                            ))
                                            .clicked()
                                        {
                                            action = Action::Load(cand.path.clone());
                                        }
                                        ui.label(cand.describe());
                                    });
                                }
                            });
                    }

                    ui.separator();
                    ui.horizontal(|ui| {
                        if rd.recovered
                            && ui
                                .button("Save recovered to original path")
                                .on_hover_text(help(HelpKey::RecoverySaveOriginal))
                                .clicked()
                        {
                            action = Action::SaveToOriginal;
                        }
                        if ui
                            .button("Cancel")
                            .on_hover_text(help(HelpKey::RecoveryCancel))
                            .clicked()
                        {
                            action = Action::Cancel;
                        }
                    });
                });
        }

        match action {
            Action::None => {}
            Action::Cancel => {
                self.recovery_dialog = None;
            }
            Action::Load(path) => {
                // By the way of any Open, so that unsaved changes are asked
                // about first.
                self.setup.pending_show_action =
                    self.recovery_dialog
                        .as_ref()
                        .map(|rd| super::setup_tab::ShowAction::Recover {
                            path,
                            save_path: rd.original_path.clone(),
                        });
            }
            Action::SaveToOriginal => {
                let orig = self
                    .recovery_dialog
                    .as_ref()
                    .map(|rd| rd.original_path.clone())
                    .unwrap_or_default();
                super::setup_tab::save_show_file(
                    &mut self.setup,
                    orig,
                    &self.state,
                    &self.cue_manager,
                    &self.macro_manager,
                    &self.monitor_manager,
                    &self.palette_manager,
                    &self.gang_manager,
                    &self.pan_link_bindings,
                    &self.stream_deck_config,
                    &self.sidecar_config,
                    self.auto_update_on_recall.load(Ordering::Relaxed),
                    self.snapshot_sync_direction.get(),
                    self.snapshots.scope_editor.console_recall.clone(),
                    (*self.parameter_safe.get()).clone(),
                    &self.runtime,
                    &self.ui_tx,
                );
                self.recovery_dialog = None;
            }
        }
    }

    /// Drive the deferred "Save scope to '<snapshot>'" state machine one frame.
    ///
    /// `Evaluate` runs the widen check on uncontended `try_read`s (retrying next
    /// frame on lock contention). An apply-on-save snapshot whose new scope
    /// names un-captured params transitions to `Confirm`; everything else
    /// (apply-on-recall, or nothing missing) dispatches immediately. `Confirm`
    /// renders the modal and dispatches or cancels on the operator's choice.
    fn process_scope_apply(&mut self, ctx: &egui::Context) {
        let Some(pending) = self.scope_apply_pending.take() else {
            return;
        };
        match pending {
            PendingScopeApply::Evaluate { snapshot_id, scope } => {
                // Needs the snapshot (name, kind, data). On lock contention,
                // keep the request and retry next frame.
                let Ok(mgr) = self.cue_manager.try_read() else {
                    self.scope_apply_pending =
                        Some(PendingScopeApply::Evaluate { snapshot_id, scope });
                    ctx.request_repaint();
                    return;
                };
                let Some(snap) = mgr.get_snapshot(&snapshot_id) else {
                    // Deleted while the editor was open — report honestly.
                    drop(mgr);
                    self.snapshots.scope_editor.finish_scope_save(false);
                    self.snapshots.status_message =
                        Some("Scope not saved — snapshot no longer exists".into());
                    return;
                };
                let name = snap.name.clone();
                // ApplyOnRecall captured everything → no widen risk; apply now.
                if snap.kind == crate::model::snapshot::SnapshotKind::ApplyOnRecall {
                    drop(mgr);
                    self.spawn_scope_apply(snapshot_id, scope, name);
                    return;
                }
                // ApplyOnSave: count params the new scope names that neither the
                // captured data nor a linked palette would supply at recall.
                // Needs the console config counts and the palette map (both via
                // try_read; retry next frame on contention). All guards here are
                // non-blocking try_reads, so holding them together can't
                // deadlock.
                let Ok(state_guard) = self.state.try_read() else {
                    drop(mgr);
                    self.scope_apply_pending =
                        Some(PendingScopeApply::Evaluate { snapshot_id, scope });
                    ctx.request_repaint();
                    return;
                };
                let Ok(palette_guard) = self.palette_manager.try_read() else {
                    drop(state_guard);
                    drop(mgr);
                    self.scope_apply_pending =
                        Some(PendingScopeApply::Evaluate { snapshot_id, scope });
                    ctx.request_repaint();
                    return;
                };
                let missing = snap.missing_scope_value_count(
                    &scope,
                    &palette_guard.palettes,
                    state_guard.config.aux_output_count,
                    state_guard.config.group_output_count,
                    state_guard.config.matrix_input_count,
                );
                drop(palette_guard);
                drop(state_guard);
                drop(mgr);
                if missing == 0 {
                    self.spawn_scope_apply(snapshot_id, scope, name);
                } else {
                    self.scope_apply_pending = Some(PendingScopeApply::Confirm {
                        snapshot_id,
                        scope,
                        name,
                        missing,
                    });
                }
            }
            PendingScopeApply::Confirm {
                snapshot_id,
                scope,
                name,
                missing,
            } => {
                enum Choice {
                    Waiting,
                    Apply,
                    Cancel,
                }
                let mut choice = Choice::Waiting;
                egui::Modal::new(egui::Id::new("scope_widen_confirm_modal")).show(ctx, |ui| {
                    ui.set_min_width(400.0);
                    ui.label(
                        egui::RichText::new("Save scope with un-captured parameters?")
                            .strong()
                            .size(super::theme::FONT_SIZE_SECTION)
                            .color(super::theme::ACCENT_AMBER),
                    );
                    ui.add_space(6.0);
                    ui.label(format!(
                        "{missing} parameter(s) in this scope have no captured value \
                         in '{name}' — they will be skipped at recall until you \
                         re-capture to fill them. Save anyway?"
                    ));
                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add(super::theme::action_button(
                                "Save anyway",
                                super::theme::ACCENT_AMBER,
                                egui::Vec2::new(140.0, 28.0),
                            ))
                            .clicked()
                        {
                            choice = Choice::Apply;
                        }
                        if ui
                            .add(super::theme::action_button(
                                "Cancel",
                                super::theme::btn_neutral(),
                                egui::Vec2::new(120.0, 28.0),
                            ))
                            .clicked()
                        {
                            choice = Choice::Cancel;
                        }
                    });
                });
                match choice {
                    Choice::Waiting => {
                        // Modal still open — carry the request to the next frame.
                        self.scope_apply_pending = Some(PendingScopeApply::Confirm {
                            snapshot_id,
                            scope,
                            name,
                            missing,
                        });
                    }
                    Choice::Apply => self.spawn_scope_apply(snapshot_id, scope, name),
                    Choice::Cancel => {
                        self.snapshots.scope_editor.finish_scope_save(false);
                        self.snapshots.status_message =
                            Some(format!("Scope not saved to '{name}'").into());
                    }
                }
            }
        }
    }

    /// Spawn the async scope write and report the honest result back through the
    /// UI event channel (so a vanished snapshot surfaces instead of a false
    /// "applied" message).
    fn spawn_scope_apply(
        &self,
        snapshot_id: uuid::Uuid,
        scope: crate::model::snapshot::ScopeTemplate,
        name: String,
    ) {
        let cue_mgr = self.cue_manager.clone();
        let tx = self.ui_tx.clone();
        self.runtime.spawn(async move {
            let ok = cue_mgr
                .write()
                .await
                .update_snapshot_scope(snapshot_id, scope);
            let _ = tx.send(UiEvent::SnapshotScopeApplied { name, ok });
        });
    }

    /// Confirmation modal for closing the app while the console link is live
    /// and nothing is unsaved (unsaved changes get `draw_unsaved_prompt`,
    /// which also mentions the link).
    ///
    /// The close itself is intercepted in `update` (vetoed with
    /// `ViewportCommand::CancelClose`, `confirm_close` raised). "Quit"
    /// re-issues the close — now allowed through by `close_confirmed` — and
    /// "Stay connected" simply dismisses the modal. The modal's backdrop blocks
    /// the rest of the UI until the operator chooses.
    fn draw_close_confirm(&mut self, ctx: &egui::Context) {
        if !self.confirm_close {
            return;
        }

        enum Action {
            None,
            Stay,
            Quit,
        }
        let mut action = Action::None;

        egui::Modal::new(egui::Id::new("close_confirm_modal")).show(ctx, |ui| {
            ui.set_min_width(380.0);
            ui.label(
                egui::RichText::new("Quit while connected?")
                    .strong()
                    .size(super::theme::FONT_SIZE_SECTION)
                    .color(super::theme::ACCENT_BLUE),
            );
            ui.add_space(6.0);
            ui.label(
                "The app is still connected to the console. Quitting now drops \
                 the link, so it will stop responding to triggers, macros and \
                 incoming OSC until you reconnect.",
            );
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                if ui
                    .add(super::theme::action_button(
                        "Quit",
                        super::theme::ACCENT_RED,
                        egui::Vec2::new(120.0, 28.0),
                    ))
                    .clicked()
                {
                    action = Action::Quit;
                }
                if ui
                    .add(super::theme::action_button(
                        "Stay connected",
                        super::theme::ACCENT_GREEN,
                        egui::Vec2::new(160.0, 28.0),
                    ))
                    .clicked()
                {
                    action = Action::Stay;
                }
            });
        });

        match action {
            Action::None => {}
            Action::Stay => {
                self.confirm_close = false;
            }
            Action::Quit => {
                self.confirm_close = false;
                self.close_confirmed = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
    }
}

impl HiJackApp {
    /// Edit fingerprint of the show as it is now (`ShowFile::edit_fingerprint`).
    /// Blocks the UI thread on the manager locks, so it only runs on an
    /// explicit action (close, Open, New) or right after a load, save or New.
    /// `None` if the locks stay busy for 2 s.
    fn current_edit_fingerprint(&self) -> Option<u64> {
        let build = super::setup_tab::build_show_file(
            &self.state,
            &self.cue_manager,
            &self.macro_manager,
            &self.monitor_manager,
            &self.palette_manager,
            &self.gang_manager,
            &self.pan_link_bindings,
            &self.stream_deck_config,
            &self.sidecar_config,
            // As a save would write them: they're part of the show (audit R4).
            super::setup_tab::connection_settings_from_setup(
                &self.setup,
                self.auto_update_on_recall.load(Ordering::Relaxed),
                self.snapshot_sync_direction.get(),
            ),
            self.snapshots.scope_editor.console_recall.clone(),
            // As the recall engine has it, so what is saved is what acts.
            (*self.parameter_safe.get()).clone(),
            self.setup.cue_list_window.placement(),
        );
        // The timeout is built inside the async block: tokio timers need the
        // runtime as they're created, and the UI thread is not inside it.
        let show = self
            .runtime
            .block_on(async {
                tokio::time::timeout(std::time::Duration::from_secs(2), build).await
            })
            .ok()?;
        Some(show.edit_fingerprint())
    }

    /// Record the show as it is now as the "no unsaved changes" baseline. If
    /// it can't be read in time, records a value no real show matches, so the
    /// next close, Open or New asks rather than assuming it's saved.
    fn take_saved_baseline(&mut self) {
        self.saved_fingerprint = Some(self.current_edit_fingerprint().unwrap_or(0));
    }

    /// Record a baseline no real show matches, so the next close, Open or New
    /// asks before discarding the show.
    fn mark_unsaved(&mut self) {
        self.saved_fingerprint = Some(0);
    }

    /// True if the show differs from what was last saved, loaded or created.
    /// When the current state can't be read in time, it says yes: asking is
    /// safer than losing work.
    fn has_unsaved_changes(&self) -> bool {
        self.snapshots.has_cue_edits()
            || self
                .saved_fingerprint
                .is_some_and(|saved| self.current_edit_fingerprint() != Some(saved))
    }

    /// Load the show in `path`; saves then go to `save_path`.
    fn open_show(&self, path: std::path::PathBuf, save_path: String) {
        super::setup_tab::load_show_file(
            &self.state,
            &self.cue_manager,
            &self.macro_manager,
            &self.monitor_manager,
            &self.palette_manager,
            &self.gang_manager,
            &self.pan_link_bindings,
            &self.stream_deck_config,
            &self.sidecar_config,
            &self.parameter_safe,
            &self.connected,
            path,
            save_path,
            &self.runtime,
            &self.ui_tx,
        );
    }

    /// Carry out an Open or New from the Setup tab (after the unsaved-changes
    /// check).
    fn carry_out_show_action(&mut self, action: super::setup_tab::ShowAction) {
        match action {
            super::setup_tab::ShowAction::Open(path) => {
                // The path field changes once the load succeeds (audit M6).
                let save_path = path.display().to_string();
                self.open_show(path, save_path);
            }
            // Saves keep going to the original, not into `.s21backups/` where
            // rotation would delete them (audit M6).
            super::setup_tab::ShowAction::Recover { path, save_path } => {
                self.open_show(path, save_path);
            }
            super::setup_tab::ShowAction::New => super::setup_tab::new_show(
                &mut self.setup,
                &self.state,
                &self.cue_manager,
                &self.macro_manager,
                &self.monitor_manager,
                &self.palette_manager,
                &self.gang_manager,
                &self.pan_link_bindings,
                &self.stream_deck_config,
                &self.sidecar_config,
                &self.parameter_safe,
                &self.runtime,
                &self.ui_tx,
            ),
        }
    }

    /// Carry out what a file dialog was opened for. `path` is `None` if it was
    /// cancelled.
    fn file_dialog_done(
        &mut self,
        purpose: super::file_dialog::Purpose,
        path: Option<std::path::PathBuf>,
    ) {
        use super::file_dialog::Purpose;
        // The unsaved-changes prompt opened this dialog and is still up. If it
        // was cancelled meanwhile, the show is saved and nothing more.
        let for_prompt = matches!(purpose, Purpose::SaveShow { .. })
            && self
                .unsaved_prompt
                .as_mut()
                .is_some_and(|p| std::mem::take(&mut p.picking_path));
        let Some(path) = path else {
            return;
        };
        match purpose {
            Purpose::OpenShow => {
                super::setup_tab::remember_last_open_dir(&mut self.setup, &path);
                // Carried out once unsaved changes are checked for (audit H8).
                self.setup.pending_show_action = Some(super::setup_tab::ShowAction::Open(path));
            }
            Purpose::SaveShow { show } => {
                if show != super::show_switch::current_show() {
                    let msg = "Not saved: another show was opened while the file dialog was up";
                    self.setup.show_file_toast =
                        Some(super::setup_tab::ShowFileToast::failed(msg.into()));
                    self.setup.status_message = Some(msg.into());
                    return;
                }
                super::setup_tab::remember_last_open_dir(&mut self.setup, &path);
                let mut target = path.display().to_string();
                super::setup_tab::ensure_show_file_extension(&mut target);
                match self.egui_ctx.get().cloned() {
                    Some(ctx) if for_prompt => self.save_from_prompt(target, &ctx),
                    _ => self.save_show_to(target),
                }
            }
            Purpose::ReportSession => super::setup_tab::pick_report_output(
                &mut self.setup,
                path,
                &self.runtime,
                &self.ui_tx,
            ),
            Purpose::ReportOutput { session } => {
                if let Some(ctx) = self.egui_ctx.get() {
                    super::setup_tab::write_session_report(
                        &mut self.setup,
                        session,
                        path,
                        &self.runtime,
                        &self.ui_tx,
                        ctx,
                    );
                }
            }
        }
    }

    /// Save the show to `target` in the background, as Setup's Save does.
    fn save_show_to(&mut self, target: String) {
        super::setup_tab::save_show_file(
            &mut self.setup,
            target,
            &self.state,
            &self.cue_manager,
            &self.macro_manager,
            &self.monitor_manager,
            &self.palette_manager,
            &self.gang_manager,
            &self.pan_link_bindings,
            &self.stream_deck_config,
            &self.sidecar_config,
            self.auto_update_on_recall.load(Ordering::Relaxed),
            self.snapshot_sync_direction.get(),
            self.snapshots.scope_editor.console_recall.clone(),
            (*self.parameter_safe.get()).clone(),
            &self.runtime,
            &self.ui_tx,
        );
    }

    /// Save for the unsaved-changes prompt, then go on with what it guards. A
    /// failure is shown in it.
    fn save_from_prompt(&mut self, target: String, ctx: &egui::Context) {
        match self.save_blocking(target) {
            Ok(()) => {
                if let Some(prompt) = self.unsaved_prompt.take() {
                    self.continue_after_prompt(prompt.after, ctx);
                }
            }
            Err(e) => {
                if let Some(prompt) = &mut self.unsaved_prompt {
                    prompt.error = Some(e);
                }
            }
        }
    }

    /// Save the show to `target` now, on the UI thread, for the
    /// unsaved-changes prompt.
    fn save_blocking(&mut self, target: String) -> Result<(), String> {
        if super::show_switch::replacing() {
            return Err("Not saved: another show is being opened. Try again".into());
        }
        let conn = super::setup_tab::connection_settings_from_setup(
            &self.setup,
            self.auto_update_on_recall.load(Ordering::Relaxed),
            self.snapshot_sync_direction.get(),
        );
        let build = super::setup_tab::build_show_file(
            &self.state,
            &self.cue_manager,
            &self.macro_manager,
            &self.monitor_manager,
            &self.palette_manager,
            &self.gang_manager,
            &self.pan_link_bindings,
            &self.stream_deck_config,
            &self.sidecar_config,
            conn,
            self.snapshots.scope_editor.console_recall.clone(),
            // As the recall engine has it, so what is saved is what acts.
            (*self.parameter_safe.get()).clone(),
            self.setup.cue_list_window.placement(),
        );
        // This blocks the UI thread, so it can't wait on the locks for ever.
        // Timeouts are built inside the async blocks (see
        // `current_edit_fingerprint`).
        let show = self
            .runtime
            .block_on(async {
                tokio::time::timeout(std::time::Duration::from_secs(2), build).await
            })
            .map_err(|_| "Save failed: the show stayed busy for 2 s. Try again.".to_string())?;
        let fingerprint = show.edit_fingerprint();
        let path = std::path::PathBuf::from(&target);
        let write = async {
            tokio::time::timeout(std::time::Duration::from_secs(10), show.save(&path)).await
        };
        match self.runtime.block_on(write) {
            Ok(Ok(())) => {
                tracing::info!("Show file saved: {}", path.display());
                self.saved_fingerprint = Some(fingerprint);
                self.setup.status_message = Some(format!("Saved: {}", path.display()).into());
                // A new path is only adopted here: a failed save leaves the
                // show where it was.
                self.setup.show_file_path = target;
                Ok(())
            }
            Ok(Err(e)) => {
                tracing::error!("Save failed for {}: {e}", path.display());
                Err(format!("Save failed: {e}"))
            }
            Err(_) => {
                tracing::error!("Save to {} took over 10 s", path.display());
                Err("Save failed: writing the file took over 10 s".into())
            }
        }
    }

    /// "Unsaved changes" modal, raised before Quit, Open or New would drop
    /// work that hasn't been saved (audit H8). Save (then continue), continue
    /// without saving, or cancel.
    fn draw_unsaved_prompt(&mut self, ctx: &egui::Context) {
        let Some(prompt) = &self.unsaved_prompt else {
            return;
        };
        let after = prompt.after.clone();
        let error = prompt.error.clone();
        let picking_path = prompt.picking_path;

        enum Choice {
            Waiting,
            Save,
            Discard,
            Cancel,
        }
        let mut choice = Choice::Waiting;
        let untitled = self.setup.show_file_path.is_empty();
        let cue_edits = self.snapshots.has_cue_edits();
        let connected = self.connected.load(Ordering::Relaxed);
        let (title, discard_label) = match &after {
            AfterUnsavedPrompt::Quit => ("Quit with unsaved changes?", "Quit without saving"),
            AfterUnsavedPrompt::Show(
                super::setup_tab::ShowAction::Open(_)
                | super::setup_tab::ShowAction::Recover { .. },
            ) => ("Open another show?", "Open without saving"),
            AfterUnsavedPrompt::Show(super::setup_tab::ShowAction::New) => {
                ("Start a new show?", "Discard changes")
            }
        };

        egui::Modal::new(egui::Id::new("unsaved_changes_modal")).show(ctx, |ui| {
            ui.set_min_width(440.0);
            ui.label(
                egui::RichText::new(title)
                    .strong()
                    .size(super::theme::FONT_SIZE_SECTION)
                    .color(super::theme::ACCENT_AMBER),
            );
            ui.add_space(6.0);
            ui.label(if untitled {
                "This show has never been saved. Continuing without saving loses it."
            } else {
                "The show has changes that haven't been saved. Continuing without \
                 saving loses them."
            });
            if cue_edits {
                ui.add_space(4.0);
                ui.colored_label(
                    super::theme::TEXT_WARNING,
                    "The Cue Editor holds edits that are not in the cue yet, and saving \
                     the show does not save them. To keep them, cancel and press Save \
                     Cue Changes first.",
                );
            }
            if matches!(after, AfterUnsavedPrompt::Quit) && connected {
                ui.label("Quitting also drops the console link.");
            }
            if untitled
                && let Some(dir) = crate::persistence::backup::untitled_autosave_path()
                    .and_then(|p| crate::persistence::backup::backup_dir(&p))
            {
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new(format!(
                        "Untitled shows are autosaved every {} s to {}.",
                        crate::persistence::backup::AUTOSAVE_INTERVAL.as_secs(),
                        dir.display()
                    ))
                    .weak(),
                );
            }
            if let Some(err) = &error {
                ui.add_space(6.0);
                ui.colored_label(super::theme::ACCENT_RED, err);
            }
            if picking_path {
                ui.add_space(6.0);
                ui.label("Choose where to save it in the file dialog.");
            }
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                let save_label = if untitled { "Save As…" } else { "Save" };
                if ui
                    .add_enabled(
                        !picking_path,
                        super::theme::action_button(
                            save_label,
                            super::theme::ACCENT_GREEN,
                            egui::Vec2::new(120.0, 28.0),
                        ),
                    )
                    .clicked()
                {
                    choice = Choice::Save;
                }
                if ui
                    .add(super::theme::action_button(
                        discard_label,
                        super::theme::ACCENT_RED,
                        egui::Vec2::new(180.0, 28.0),
                    ))
                    .clicked()
                {
                    choice = Choice::Discard;
                }
                if ui
                    .add(super::theme::action_button(
                        "Cancel",
                        super::theme::btn_neutral(),
                        egui::Vec2::new(100.0, 28.0),
                    ))
                    .clicked()
                {
                    choice = Choice::Cancel;
                }
            });
        });

        match choice {
            Choice::Waiting => {}
            Choice::Cancel => self.unsaved_prompt = None,
            Choice::Discard => {
                self.unsaved_prompt = None;
                self.continue_after_prompt(after, ctx);
            }
            // Never saved: ask where first. `file_dialog_done` goes on from
            // there; cancelling the dialog leaves the prompt up.
            Choice::Save if untitled => {
                let opened = super::file_dialog::open(
                    super::setup_tab::first_save_dialog(&self.setup),
                    super::file_dialog::Kind::Save,
                    super::file_dialog::Purpose::SaveShow {
                        show: super::show_switch::current_show(),
                    },
                    &self.runtime,
                    &self.ui_tx,
                );
                if let Some(prompt) = &mut self.unsaved_prompt {
                    prompt.picking_path = opened;
                    prompt.error = (!opened).then(|| super::file_dialog::ALREADY_OPEN.into());
                }
            }
            Choice::Save => self.save_from_prompt(self.setup.show_file_path.clone(), ctx),
        }
    }

    fn continue_after_prompt(&mut self, after: AfterUnsavedPrompt, ctx: &egui::Context) {
        match after {
            AfterUnsavedPrompt::Quit => {
                self.close_confirmed = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            AfterUnsavedPrompt::Show(action) => self.carry_out_show_action(action),
        }
    }
}

impl eframe::App for HiJackApp {
    /// Runs after the window closes, before `main` drops the runtime. A save
    /// or autosave still running then would be cancelled part-way (audit
    /// H8), so give them a bounded time to land.
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        let pending: Vec<_> = std::mem::take(&mut self.setup.save_tasks)
            .into_iter()
            .chain(self.autosave_task.take())
            .filter(|task| !task.is_finished())
            .collect();
        if pending.is_empty() {
            return;
        }
        tracing::info!(
            count = pending.len(),
            "Waiting for saves to finish before exit"
        );
        self.runtime.block_on(async move {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
            for task in pending {
                if tokio::time::timeout_at(deadline, task).await.is_err() {
                    tracing::warn!("A save was still running at exit and may not have completed");
                    break;
                }
            }
        });
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Install embedded fonts (Noto Sans Regular primary + NotoSans symbol
        // fallbacks so Unicode arrows / symbols don't tofu) before the style
        // pass, and swap the CJK fallback to match the help-bubble language so
        // zh/ja/ko render with their region's glyph shapes. Self-gating: only
        // rebuilds when the CJK choice changes, so it's cheap every frame.
        super::fonts::install_fonts_for(ctx, &self.setup.help_language);

        // First-frame init: discover help-bubble translation files and publish
        // the saved language. Later changes are pushed by the Advanced Settings
        // dropdown via `help::set_active_language`.
        static LOCALES_LOADED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        if LOCALES_LOADED.get().is_none() {
            super::help::load_locales();
            super::help::set_active_language(&self.setup.help_language);
            let _ = LOCALES_LOADED.set(());
        }

        // Global fit-to-window + physical-size UI scaling. Must run before any
        // panel is built; the new zoom applies on the next pass.
        self.apply_auto_scale(ctx);

        // First-run window sizing: restore the last saved geometry (or fit
        // on-screen on first run), then reveal the initially-hidden window.
        self.size_window_to_monitor(ctx);

        // Persist size/position (debounced) so the window reopens where the
        // operator left it.
        self.track_window_geometry(ctx);

        // Store context on first frame for async repaint
        let _ = self.egui_ctx.set(ctx.clone());

        // Configure style every frame so changing the colour theme in
        // Advanced Settings hot-switches the UI without a restart.
        super::theme::configure_style(ctx, self.setup.color_theme);

        // egui only repaints on UI events by default — so OSC-driven
        // state changes (faders moving on the desk, parameters arriving
        // from the daemon, "track latest OSC" in the Macros tab) would
        // only redraw when the operator nudges the mouse. Request a
        // 20 ms tick (~50 Hz) so every tab reflects live state without
        // each tab having to opt in. Cheap when nothing changed —
        // egui's diff is layout-only.
        ctx.request_repaint_after(std::time::Duration::from_millis(20));

        // A macro step's value still being typed counts, wherever the operator
        // goes from here.
        if self.active_tab != Tab::Macros || ctx.input(|i| i.viewport().close_requested()) {
            self.macros
                .flush_step_edit(&self.macro_manager, &self.runtime);
        }

        // Drain async events
        self.drain_events();
        self.sync_streamdeck_target();

        // The first frame's show is the "no unsaved changes" baseline until a
        // load, save or New replaces it.
        if self.saved_fingerprint.is_none() {
            self.take_saved_baseline();
        }

        // Intercept a window-close request when it would lose something: unsaved
        // changes (see `draw_unsaved_prompt`; audit H8), or a live console link
        // (see `draw_close_confirm`). The close is vetoed and a modal raised;
        // once the operator confirms (`close_confirmed`) — or when there's
        // nothing to lose — the close proceeds normally.
        if ctx.input(|i| i.viewport().close_requested()) && !self.close_confirmed {
            if self.unsaved_prompt.is_some() || self.confirm_close {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            } else if self.scope_window_asks_first() {
                // The scope window holds changes that are in no show file
                // yet: settle those first, then quit again.
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            } else if self.has_unsaved_changes() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.unsaved_prompt = Some(UnsavedPrompt::new(AfterUnsavedPrompt::Quit));
            } else if self.connected.load(Ordering::Relaxed) {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.confirm_close = true;
            }
        }

        // The Snapshots tab's "Select recalled" box and sort arrows are the
        // only things that change its copies; when one differs from Setup,
        // persist the new value.
        if self.snapshots.select_recalled != self.setup.select_recalled_snapshot
            || self.snapshots.snapshot_sort != self.setup.snapshot_sort
        {
            self.setup.select_recalled_snapshot = self.snapshots.select_recalled;
            self.setup.snapshot_sort = self.snapshots.snapshot_sort;
            super::setup_tab::save_app_preferences(&self.setup);
        }

        // Mirror the Advanced Settings "leave console scope out of
        // auto-selection" preference into the editor. On a change, invalidate
        // the cached dirty generation so auto-preselect re-filters right away.
        {
            let ed = &mut self.snapshots.scope_editor;
            let want = self.setup.exclude_console_scope_from_auto_select;
            if ed.exclude_console_recalled != want {
                ed.exclude_console_recalled = want;
                ed.last_dirty_generation = u64::MAX;
            }
        }

        // Auto-preselect: keep the working scope tracking changed parameters
        // even while the scope editor window is CLOSED, so a capture uses the
        // current changed-since-last-snapshot set instead of a value frozen the
        // last time the editor happened to be open. (When the window is open,
        // draw_scope_window already does this every frame the dirty generation
        // changes.)
        if !self.snapshots.scope_editor.window_open
            && self.snapshots.scope_editor.auto_preselect_modified
            && let Ok(dirty) = self.dirty_tracker.try_read()
        {
            let generation = dirty.generation();
            if generation != self.snapshots.scope_editor.last_dirty_generation {
                self.snapshots
                    .scope_editor
                    .apply_dirty_set(dirty.dirty_set());
                self.snapshots.scope_editor.last_dirty_generation = generation;
            }
        }

        // Periodic autosave during quiet periods (no-op most frames).
        self.maybe_autosave();

        // Tab bar
        egui::TopBottomPanel::top("tab_bar")
            .frame(
                egui::Frame::new()
                    .fill(super::theme::bg_dark())
                    .inner_margin(egui::Margin::symmetric(8, 4)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    // App title
                    ui.label(
                        egui::RichText::new("S21 HiJack")
                            .strong()
                            .size(super::theme::FONT_SIZE_SECTION)
                            .color(super::theme::ACCENT_BLUE),
                    );
                    ui.add_space(16.0);

                    // Tab buttons — filtered by current display mode.
                    // Order: stable tabs first (always visible), then the
                    // two mode-toggleable tabs (Snapshots, Monitor), then
                    // the diagnostic tabs. Keeps Macros..Pan Link in
                    // fixed positions when modes change.
                    let all_tabs = [
                        (Tab::Setup, "Setup"),
                        (Tab::Macros, "Macros"),
                        (Tab::Gangs, "Gangs"),
                        (Tab::PanLink, "Pan Link"),
                        (Tab::Sidecar, "Sidecar"),
                        (Tab::Snapshots, "Snapshots"),
                        (Tab::Monitor, "Monitor"),
                        (Tab::OscLog, "OSC Log"),
                        (Tab::Inspector, "Inspector"),
                        (Tab::Probe, "Probe"),
                    ];
                    let mode = self.setup.ui_mode;
                    let diag = self.setup.show_diagnostics;
                    // If the active tab just got hidden by a mode change,
                    // fall back to Setup so the central panel stays valid.
                    if !mode.tab_visible(self.active_tab, diag) {
                        self.active_tab = Tab::Setup;
                    }
                    for (tab, label) in all_tabs
                        .into_iter()
                        .filter(|(t, _)| mode.tab_visible(*t, diag))
                    {
                        let is_active = self.active_tab == tab;
                        let fill = if is_active {
                            super::theme::ACCENT_BLUE
                        } else {
                            super::theme::btn_neutral()
                        };
                        let text_color = if is_active {
                            super::theme::TEXT_PRIMARY
                        } else {
                            super::theme::neutral_inactive_text()
                        };
                        let btn = egui::Button::new(
                            egui::RichText::new(label).color(text_color).strong(),
                        )
                        .fill(fill)
                        .corner_radius(4.0);
                        let tab_help = match tab {
                            Tab::Setup => HelpKey::TabSetup,
                            Tab::Macros => HelpKey::TabMacros,
                            Tab::Gangs => HelpKey::TabGangs,
                            Tab::PanLink => HelpKey::TabPanLink,
                            Tab::Sidecar => HelpKey::TabSidecar,
                            Tab::Snapshots => HelpKey::TabSnapshots,
                            Tab::Monitor => HelpKey::TabMonitor,
                            Tab::OscLog => HelpKey::TabOscLog,
                            Tab::Inspector => HelpKey::TabInspector,
                            Tab::Probe => HelpKey::TabProbe,
                        };
                        if ui.add(btn).on_hover_text(help(tab_help)).clicked() {
                            self.active_tab = tab;
                        }
                    }

                    // Right-side status group + centred cue transport.
                    //
                    // Layout strategy: the outer right-to-left scope reserves
                    // all the space remaining after the tab buttons. The
                    // status group (Connected dot + Online toggle) is rendered
                    // first so it anchors to the right edge. The cue transport
                    // is then placed in the leftover horizontal slack via a
                    // nested left-to-right sub-region with symmetric padding,
                    // so the strip stays centred between the tabs and the
                    // Online toggle as the window resizes.
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let is_connected =
                            self.connected.load(std::sync::atomic::Ordering::Relaxed);
                        // Reflect link *health*: green healthy, yellow
                        // "Connecting…" when a session is up but the console
                        // isn't currently reachable, red when no session.
                        // Non-blocking: never freeze the UI on the state lock
                        // (heavily written during the inbound dump). A rare
                        // miss falls back to "Connecting" for that frame.
                        let health = self
                            .state
                            .try_read()
                            .map(|s| s.health)
                            .unwrap_or(crate::model::state::ConnectionHealth::Connecting);
                        let (color, text) = super::theme::console_status(is_connected, health);
                        // Dot only (no text label) to reclaim top-bar width; the
                        // status wording is available on hover.
                        super::theme::status_dot(ui, color).on_hover_text(text);

                        ui.add_space(12.0);
                        // Offline mode toggle — freezes all OSC traffic both ways.
                        let mut is_offline = self.offline_mode.load(Ordering::Relaxed);
                        let label = if is_offline { "OFFLINE" } else { "Online" };
                        let fill = if is_offline {
                            super::theme::ACCENT_AMBER
                        } else {
                            super::theme::btn_neutral()
                        };
                        let text_color = if is_offline {
                            super::theme::TEXT_ON_BRIGHT
                        } else {
                            super::theme::neutral_inactive_text()
                        };
                        // Fixed min-size so the button doesn't change
                        // width between "Online" (6 chars) and "OFFLINE"
                        // (7 chars) — the rest of the top bar would
                        // otherwise jiggle every time it's toggled.
                        let btn = egui::Button::new(
                            egui::RichText::new(label).color(text_color).strong(),
                        )
                        .fill(fill)
                        .corner_radius(4.0)
                        .min_size(egui::Vec2::new(80.0, 26.0));
                        if ui
                            .add(btn)
                            .on_hover_text(help(HelpKey::OfflineToggle))
                            .clicked()
                        {
                            is_offline = !is_offline;
                            self.offline_mode.store(is_offline, Ordering::Relaxed);
                            self.offline_held_back = None;
                        }

                        // ── Cue transport strip — centred in the slack
                        // between the tab buttons (left) and the status
                        // group above (right). Hidden in Live music mode
                        // OR when the tab bar's right side doesn't have
                        // enough horizontal room (e.g. diagnostic tabs
                        // visible AND a narrow window) — without this
                        // floor the GO button overflows the allocated
                        // rect and lands on top of the Online toggle.
                        const PREV_W: f32 = 80.0;
                        const GO_W: f32 = 80.0;
                        // Skip — advance without firing — (right of Go) and
                        // Undo (leftmost, where the Cues button used to be; the
                        // cue label now opens the cue-list popup).
                        const SKIP_W: f32 = 44.0;
                        const UNDO_W: f32 = 70.0;
                        // Preferred cue-label width — keeps Prev / Go
                        // anchored as the current cue changes so muscle
                        // memory still hits the buttons.
                        const LABEL_W: f32 = 320.0;
                        // Floor when the window is tight: enough to
                        // read "Cue 12.3" before the ellipsis kicks in.
                        const LABEL_MIN_W: f32 = 60.0;
                        const GAP: f32 = 8.0;
                        // Outer breathing room when the window is wide;
                        // collapses down to MIN_PAD before the label is
                        // allowed to shrink.
                        const PAD_MAX: f32 = 24.0;
                        const MIN_PAD: f32 = 16.0;

                        // Strip's absolute minimum: MIN_PAD on the
                        // left, both buttons + their gaps, label at
                        // its floor, MIN_PAD on the right.
                        const MIN_STRIP_W: f32 = MIN_PAD * 2.0
                            + UNDO_W
                            + PREV_W
                            + GO_W
                            + SKIP_W
                            + GAP * 4.0
                            + LABEL_MIN_W;

                        if mode.cue_transport_visible() && ui.available_width() >= MIN_STRIP_W {
                            // Reserve the right-side gap explicitly: in
                            // the right-to-left parent, add_space here
                            // pushes the cursor leftward by MIN_PAD,
                            // carving an unconditional gap between the
                            // Online toggle and the transport strip.
                            ui.add_space(MIN_PAD);

                            let leftover_w = ui.available_width();
                            let leftover_h = ui.available_height();

                            // Two-stage responsive shrink (operating on
                            // the inner sub-region, with MIN_PAD already
                            // reserved on the right):
                            //   1. Trim left padding from PAD_MAX → MIN_PAD.
                            //   2. Once left padding is at MIN_PAD,
                            //      shrink the cue label toward LABEL_MIN_W.
                            let buttons_w = UNDO_W + PREV_W + GO_W + SKIP_W + GAP * 4.0;
                            let pref_w = buttons_w + LABEL_W;
                            let (pad, label_w) = if leftover_w >= pref_w + PAD_MAX + MIN_PAD {
                                (PAD_MAX, LABEL_W)
                            } else if leftover_w >= pref_w + MIN_PAD * 2.0 {
                                (leftover_w - pref_w - MIN_PAD, LABEL_W)
                            } else {
                                let shrunk = (leftover_w - buttons_w - MIN_PAD).max(LABEL_MIN_W);
                                (MIN_PAD, shrunk)
                            };

                            ui.allocate_ui_with_layout(
                                egui::Vec2::new(leftover_w, leftover_h),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    // Explicit `pad` / `GAP` spaces are the only
                                    // spacing here; zero egui's per-item spacing so
                                    // the width budget above (buttons_w / pref_w /
                                    // label_w) is exact and Skip can't overflow onto
                                    // the Online toggle.
                                    ui.spacing_mut().item_spacing.x = 0.0;
                                    ui.add_space(pad);

                                    // Non-blocking read: never block the UI
                                    // thread on the async lock (a background
                                    // recall/follow writer can hold it). On a
                                    // miss, reuse last frame's cached label.
                                    let (current_cue_text, has_cues) = match self
                                        .cue_manager
                                        .try_read()
                                    {
                                        Ok(mgr) => {
                                            let count = mgr.cue_list.cues.len();
                                            let label = mgr.current_cue().map(|c| {
                                                let name = if c.name.is_empty() {
                                                    String::new()
                                                } else {
                                                    format!(" — {}", c.name)
                                                };
                                                let row = c
                                                    .console_snapshot
                                                    .map(|n| format!(" · row {n}"))
                                                    .unwrap_or_default();
                                                format!("Cue {:.1}{}{}", c.cue_number, name, row)
                                            });
                                            let v = (label, count > 0);
                                            *self.transport_cue_cache.borrow_mut() = v.clone();
                                            v
                                        }
                                        Err(_) => self.transport_cue_cache.borrow().clone(),
                                    };
                                    let transport_enabled = is_connected && has_cues;

                                    // UNDO the last recall (cue or direct
                                    // snapshot), leftmost in the transport.
                                    let has_undo = self
                                        .snapshot_engine
                                        .as_ref()
                                        .map(|e| e.has_undo())
                                        .unwrap_or(false);
                                    let undo_btn = egui::Button::new(
                                        egui::RichText::new("Undo")
                                            .color(super::theme::TEXT_PRIMARY)
                                            .strong(),
                                    )
                                    .fill(super::theme::ACCENT_AMBER)
                                    .corner_radius(4.0)
                                    .min_size(egui::Vec2::new(UNDO_W, 26.0));
                                    if ui
                                        .add_enabled(has_undo, undo_btn)
                                        .on_hover_text(help(HelpKey::CueUndo))
                                        .clicked()
                                    {
                                        super::cue_transport::fire_undo(
                                            &self.snapshot_engine,
                                            &self.runtime,
                                            &self.ui_tx,
                                        );
                                    }

                                    ui.add_space(GAP);

                                    // PREV (red)
                                    let prev_btn = egui::Button::new(
                                        egui::RichText::new("◀ Prev")
                                            .color(super::theme::TEXT_PRIMARY)
                                            .strong(),
                                    )
                                    .fill(super::theme::ACCENT_RED)
                                    .corner_radius(4.0)
                                    .min_size(egui::Vec2::new(PREV_W, 26.0));
                                    if ui
                                        .add_enabled(transport_enabled, prev_btn)
                                        .on_hover_text(help(HelpKey::CuePrev))
                                        .clicked()
                                    {
                                        super::cue_transport::fire_prev(
                                            &self.cue_manager,
                                            &self.palette_manager,
                                            &self.snapshot_engine,
                                            &self.runtime,
                                            &self.ui_tx,
                                        );
                                    }

                                    ui.add_space(GAP);

                                    // Cue label — fixed-width, centred,
                                    // truncated with ellipsis if it would
                                    // overflow. Dimmed `—` when no current cue
                                    // is set. Clicking it opens the cue-list
                                    // popup (replaces the old "Cues" button).
                                    let label_rich = match &current_cue_text {
                                        Some(s) => egui::RichText::new(s)
                                            .color(super::theme::label_color())
                                            .strong(),
                                        None => egui::RichText::new("—")
                                            .color(super::theme::label_disabled()),
                                    };
                                    let label_clicked = ui
                                        .allocate_ui_with_layout(
                                            egui::Vec2::new(label_w, 26.0),
                                            egui::Layout::centered_and_justified(
                                                egui::Direction::LeftToRight,
                                            ),
                                            |ui| {
                                                ui.add(
                                                    egui::Label::new(label_rich)
                                                        .truncate()
                                                        .sense(egui::Sense::click()),
                                                )
                                                .on_hover_text(help(HelpKey::CueListOpen))
                                                .clicked()
                                            },
                                        )
                                        .inner;
                                    if label_clicked {
                                        self.show_cue_list_popup = !self.show_cue_list_popup;
                                    }

                                    ui.add_space(GAP);

                                    // GO (blue)
                                    let go_btn = egui::Button::new(
                                        egui::RichText::new("Go ▶")
                                            .color(super::theme::TEXT_PRIMARY)
                                            .strong(),
                                    )
                                    .fill(super::theme::ACCENT_BLUE)
                                    .corner_radius(4.0)
                                    .min_size(egui::Vec2::new(GO_W, 26.0));
                                    if ui
                                        .add_enabled(transport_enabled, go_btn)
                                        .on_hover_text(help(HelpKey::CueGo))
                                        .clicked()
                                    {
                                        super::cue_transport::fire_go(
                                            &self.cue_manager,
                                            &self.palette_manager,
                                            &self.snapshot_engine,
                                            &self.runtime,
                                            &self.ui_tx,
                                        );
                                    }

                                    ui.add_space(GAP);

                                    // SKIP (advance without firing). The icon —
                                    // a right triangle + bar — is hand-painted
                                    // over an empty button so it always reads as
                                    // one cohesive "skip to next" mark; the old
                                    // `▶|` font composite looked disjointed
                                    // (symbol-vs-text baselines), worse with the
                                    // light theme's heavier face.
                                    let skip_btn = egui::Button::new("")
                                        .fill(super::theme::btn_neutral())
                                        .corner_radius(4.0)
                                        .min_size(egui::Vec2::new(SKIP_W, 26.0));
                                    let skip_resp = ui
                                        .add_enabled(has_cues, skip_btn)
                                        .on_hover_text(help(HelpKey::CueSkip));
                                    super::theme::paint_skip_glyph(
                                        ui.painter(),
                                        skip_resp.rect,
                                        if has_cues {
                                            super::theme::on_fill_text(super::theme::btn_neutral())
                                        } else {
                                            super::theme::TEXT_DISABLED
                                        },
                                    );
                                    if skip_resp.clicked() {
                                        super::cue_transport::fire_skip(
                                            &self.cue_manager,
                                            &self.runtime,
                                        );
                                    }
                                },
                            );
                        }
                    });
                });
            });

        // Capture the content rect (below the tab bar) NOW, before the
        // CentralPanel consumes it. The thin recall-progress lines are painted
        // from here, but only AFTER the CentralPanel renders (further below) so
        // they sit on top of its content yet below any popup window.
        let progress_area = ctx.available_rect();

        // Offline-mode banner — anchored to the bottom of the window so
        // it doesn't push the rest of the UI down when toggled. Drawn
        // before the central panel so the central panel sees the
        // remaining vertical space.
        if self.offline_mode.load(Ordering::Relaxed) {
            egui::TopBottomPanel::bottom("offline_banner")
                .show_separator_line(false)
                .frame(
                    egui::Frame::new()
                        .fill(super::theme::ACCENT_AMBER)
                        .inner_margin(egui::Margin::symmetric(10, 6)),
                )
                .show(ctx, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            egui::RichText::new("⚠ OFFLINE MODE")
                                .strong()
                                .color(super::theme::TEXT_ON_BRIGHT),
                        );
                        ui.label(
                            egui::RichText::new(
                                "— no OSC in/out, no cue triggers. State mirror is \
                                 frozen. Edits will not affect the console.",
                            )
                            .color(super::theme::TEXT_ON_BRIGHT),
                        )
                        .on_hover_help_inline(HelpKey::BannerOffline);
                        if let Some((at, what)) = &self.offline_held_back {
                            ui.label(
                                egui::RichText::new(format!("Last held back ({at}): {what}"))
                                    .strong()
                                    .color(super::theme::TEXT_ON_BRIGHT),
                            );
                        }
                    });
                });
        }

        // Gangs-tab disconnected hint — same bottom-anchored amber
        // banner as the offline notice, so the Gangs UI doesn't shift
        // up/down when the connection state flips. Only shown on the
        // Gangs tab where this hint is relevant.
        if self.active_tab == Tab::Gangs
            && !self.connected.load(Ordering::Relaxed)
            && !self.offline_mode.load(Ordering::Relaxed)
        {
            egui::TopBottomPanel::bottom("gangs_disconnected_banner")
                .show_separator_line(false)
                .frame(
                    egui::Frame::new()
                        .fill(super::theme::ACCENT_AMBER)
                        .inner_margin(egui::Margin::symmetric(10, 6)),
                )
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new("⚠ DISCONNECTED")
                                .strong()
                                .color(super::theme::TEXT_ON_BRIGHT),
                        );
                        ui.label(
                            egui::RichText::new(
                                "— connect to console for gang propagation \
                                 to take effect.",
                            )
                            .color(super::theme::TEXT_ON_BRIGHT),
                        )
                        .on_hover_help_inline(HelpKey::BannerGangsDisconnected);
                    });
                });
        }

        // Snapshots-tab disconnected hint — same bottom-anchored amber
        // banner pattern. Suppressed when the offline banner is already
        // showing so they don't stack.
        if self.active_tab == Tab::Snapshots
            && !self.connected.load(Ordering::Relaxed)
            && !self.offline_mode.load(Ordering::Relaxed)
        {
            egui::TopBottomPanel::bottom("snapshots_disconnected_banner")
                .show_separator_line(false)
                .frame(
                    egui::Frame::new()
                        .fill(super::theme::ACCENT_AMBER)
                        .inner_margin(egui::Margin::symmetric(10, 6)),
                )
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new("⚠ DISCONNECTED")
                                .strong()
                                .color(super::theme::TEXT_ON_BRIGHT),
                        );
                        ui.label(
                            egui::RichText::new("— connect to console to capture snapshots.")
                                .color(super::theme::TEXT_ON_BRIGHT),
                        )
                        .on_hover_help_inline(HelpKey::BannerSnapshotsDisconnected);
                    });
                });
        }

        // Setup-tab console-IP / NIC mismatch warning — fires when a
        // specific NIC is selected and the console IP isn't reachable
        // from it under a /16 mask (first two octets differ). Click
        // anywhere on the strip to dismiss; same as clicking the ⚠
        // icon next to the IP edit. Re-evaluated whenever the IP or
        // NIC changes.
        if self.active_tab == Tab::Setup
            && super::setup_tab::console_ip_mismatch(&self.setup)
            && !self.setup.console_ip_warning_dismissed
        {
            egui::TopBottomPanel::bottom("setup_console_ip_warning")
                .show_separator_line(false)
                .frame(
                    egui::Frame::new()
                        .fill(super::theme::ACCENT_AMBER)
                        .inner_margin(egui::Margin::symmetric(10, 6)),
                )
                .show(ctx, |ui| {
                    let inner = ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new("⚠ NETWORK")
                                .strong()
                                .color(super::theme::TEXT_ON_BRIGHT),
                        );
                        ui.label(
                            egui::RichText::new(
                                "— console IP is not on the selected NIC's network. \
                                 Pick a different NIC or change the console IP to match. \
                                 Click here to dismiss.",
                            )
                            .color(super::theme::TEXT_ON_BRIGHT),
                        )
                        .on_hover_help_inline(HelpKey::BannerNetworkMismatch);
                    });
                    // Make the whole strip clickable so the operator
                    // can dismiss without aiming at the small ⚠ icon.
                    let dismiss_resp = inner.response.interact(egui::Sense::click());
                    if dismiss_resp.clicked() {
                        self.setup.console_ip_warning_dismissed = true;
                    }
                });
        }

        // Gang overlap warning — fires (regardless of active tab)
        // whenever two or more *active* gangs share a channel AND
        // share at least one linked section or the pan link. That's a configuration
        // bug: a parameter change on the shared channel propagates
        // through both gangs in the same dispatch cycle, and any
        // difference between the two paths becomes a race. Always
        // visible until the operator untangles the gangs in the
        // Gangs tab.
        // Non-blocking: a rare lock miss simply hides the warning for one
        // frame rather than stalling the UI thread.
        let overlap_count = self
            .gang_manager
            .try_read()
            .map(|m| m.count_overlap_conflict_channels())
            .unwrap_or(0);
        if overlap_count > 0 {
            egui::TopBottomPanel::bottom("gangs_overlap_warning")
                .show_separator_line(false)
                .frame(
                    egui::Frame::new()
                        .fill(super::theme::ACCENT_AMBER)
                        .inner_margin(egui::Margin::symmetric(10, 6)),
                )
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new("⚠ GANG OVERLAP")
                                .strong()
                                .color(super::theme::TEXT_ON_BRIGHT),
                        );
                        let plural = if overlap_count == 1 { "" } else { "s" };
                        ui.label(
                            egui::RichText::new(format!(
                                "— {overlap_count} channel{plural} appear in multiple active \
                                 gangs sharing parameters. Propagation will fight; remove the \
                                 overlap in the Gangs tab.",
                            ))
                            .color(super::theme::TEXT_ON_BRIGHT),
                        )
                        .on_hover_help_inline(HelpKey::BannerGangOverlap);
                    });
                });
        }

        // Web monitor configured but not running — its URLs/QR codes won't be
        // reachable until the operator Connects. Shown on the Monitor tab,
        // where those URLs/QR live.
        if self.active_tab == Tab::Monitor
            && self.setup.web_port.parse::<u16>().unwrap_or(0) > 0
            && !self.monitor.web_server_running
        {
            egui::TopBottomPanel::bottom("web_server_offline_warning")
                .show_separator_line(false)
                .frame(
                    egui::Frame::new()
                        .fill(super::theme::ACCENT_AMBER)
                        .inner_margin(egui::Margin::symmetric(10, 6)),
                )
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new("⚠ WEB MONITOR")
                                .strong()
                                .color(super::theme::TEXT_ON_BRIGHT),
                        );
                        ui.label(
                            egui::RichText::new(
                                "— not running. Connect to start it; the URLs and QR codes won't \
                                 be reachable until then.",
                            )
                            .color(super::theme::TEXT_ON_BRIGHT),
                        )
                        .on_hover_help_inline(HelpKey::BannerWebMonitorOff);
                    });
                });
        }

        // Sidecar tab: why the surface isn't doing anything — switched off,
        // no MIDI port, or no console. A lock miss hides it for one frame.
        if self.active_tab == Tab::Sidecar
            && !self.offline_mode.load(Ordering::Relaxed)
            && let Ok(cfg) = self.sidecar_config.try_read()
            && let Some((title, text, key)) = super::sidecar_tab::banner(
                cfg.enabled,
                self.sidecar_midi.is_connected(),
                self.connected.load(Ordering::Relaxed),
            )
        {
            egui::TopBottomPanel::bottom("sidecar_warning")
                .show_separator_line(false)
                .frame(
                    egui::Frame::new()
                        .fill(super::theme::ACCENT_AMBER)
                        .inner_margin(egui::Margin::symmetric(10, 6)),
                )
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(title)
                                .strong()
                                .color(super::theme::TEXT_ON_BRIGHT),
                        );
                        ui.label(egui::RichText::new(text).color(super::theme::TEXT_ON_BRIGHT))
                            .on_hover_help_inline(key);
                    });
                });
        }

        // Main content
        egui::CentralPanel::default().show(ctx, |ui| {
            // Reset transient per-tab state when the user navigates away.
            // Pan Link's stage / apply buffer should drop unapplied work
            // and clear the input selection on tab switch — re-entry
            // always lands on a clean slate. Idempotent each frame.
            if self.active_tab != Tab::PanLink {
                self.pan_link.mark_needs_sync();
            }

            match self.active_tab {
                Tab::Setup => {
                    super::setup_tab::draw_setup_tab(
                        ui,
                        &mut self.setup,
                        &self.state,
                        &self.cue_manager,
                        &self.macro_manager,
                        &self.monitor_manager,
                        &self.palette_manager,
                        &self.gang_manager,
                        &self.pan_link_bindings,
                        &self.stream_deck_config,
                        &self.sidecar_config,
                        &self.offline_mode,
                        &self.auto_update_on_recall,
                        &self.snapshot_sync_direction,
                        &self.snapshots.scope_editor.console_recall,
                        &self.parameter_safe,
                        &self.dirty_tracker,
                        &self.last_received,
                        &self.pending_engines,
                        &self.trigger_dispatcher,
                        &self.midi_engine,
                        &self.connected,
                        &mut self.cancel_token,
                        &self.osc_log,
                        &self.send_pace_us,
                        &self.progress,
                        &self.runtime,
                        &self.ui_tx,
                        &self.egui_ctx,
                    );
                }
                Tab::Snapshots => {
                    let qlab_port: u16 = self.setup.qlab_port.parse().unwrap_or(53000);
                    let qlab_patch_app: i32 = self.setup.qlab_patch_app.parse().unwrap_or(1);
                    let qlab_patch_console: i32 =
                        self.setup.qlab_patch_console.parse().unwrap_or(2);
                    let qlab_ip = if self.setup.qlab_ip.is_empty() {
                        "127.0.0.1"
                    } else {
                        self.setup.qlab_ip.as_str()
                    };
                    let cueing = super::snapshots_tab::CueingTarget {
                        system: self.setup.cueing_system,
                        qlab_ip,
                        qlab_port,
                        qlab_patch_app,
                        qlab_patch_console,
                        godot_ip: self.setup.godot_ip.as_str(),
                        godot_port: self.setup.godot_port.trim().parse().unwrap_or(8010),
                    };
                    super::snapshots_tab::draw_snapshots_tab(
                        ui,
                        &mut self.snapshots,
                        &mut self.palettes_ui,
                        &self.state,
                        &self.cue_manager,
                        &self.palette_manager,
                        &self.snapshot_engine,
                        &self.dirty_tracker,
                        &self.auto_update_on_recall,
                        &self.snapshot_sync_direction,
                        self.setup.operating_mode,
                        &cueing,
                        &self.connected,
                        &self.trigger_dispatcher,
                        &self.runtime,
                        &self.ui_tx,
                    );
                }
                Tab::Macros => {
                    self.macros.cueing_system = self.setup.cueing_system;
                    super::macros_tab::draw_macros_tab(
                        ui,
                        &mut self.macros,
                        &self.macro_manager,
                        &self.macro_engine,
                        &self.connected,
                        &self.state,
                        &self.cue_manager,
                        &self.palette_manager,
                        &self.last_received,
                        &self.stream_deck_engine,
                        &self.stream_deck_config,
                        &self.runtime,
                        &self.ui_tx,
                    );
                }
                Tab::Gangs => {
                    super::gangs_tab::draw_gangs_tab(
                        ui,
                        &mut self.gangs,
                        &self.gang_manager,
                        &self.state,
                        &self.runtime,
                    );
                }
                Tab::PanLink => {
                    super::pan_link_tab::draw_pan_link_tab(
                        ui,
                        &mut self.pan_link,
                        &self.pan_link_bindings,
                        &self.state,
                        &self.sender,
                        &self.connected,
                        &self.runtime,
                        self.setup.operating_mode.uses_ipad_protocol(),
                    );
                }
                Tab::Sidecar => {
                    let is_connected = self.connected.load(Ordering::Relaxed);
                    super::sidecar_tab::draw_sidecar_tab(
                        ui,
                        &mut self.sidecar_tab,
                        &mut self.setup,
                        &self.sidecar_config,
                        &self.sidecar_midi,
                        &self.state,
                        &self.last_received,
                        &self.sidecar_learn,
                        &self.sidecar_svc_tx,
                        is_connected,
                        &self.runtime,
                    );
                }
                Tab::Monitor => {
                    super::monitor_tab::draw_monitor_tab(
                        ui,
                        &mut self.monitor,
                        &self.monitor_manager,
                        &self.state,
                        &self.connected,
                        &self.runtime,
                        self.setup.web_port.parse().unwrap_or(0),
                        &mut self.mix_copy.open,
                    );
                }
                Tab::OscLog => {
                    super::osc_log_tab::draw_osc_log_tab(ui, &mut self.osc_log_tab, &self.osc_log);
                }
                Tab::Inspector => {
                    super::inspector_tab::draw_inspector_tab(ui, &mut self.inspector, &self.state);
                }
                Tab::Probe => {
                    super::probe_tab::draw_probe_tab(
                        ui,
                        &mut self.probe,
                        &self.state,
                        &self.ipad_sender,
                        &self.osc_log,
                        self.offline_mode.load(Ordering::Relaxed),
                        &self.setup.console_ip,
                        &self.runtime,
                    );
                }
            }
        });

        // Thin recall-progress lines (green inbound / blue outbound), painted on
        // the background layer AFTER the CentralPanel so they sit on top of its
        // content but BELOW the floating windows below. No layout reflow.
        self.draw_recall_progress(ctx, progress_area);

        // ── Copy aux mix window (opened from the Monitor tab) ──
        self.draw_mix_copy(ctx);

        // ── Scope editor window (floats above any tab) ──
        // Drawn outside the CentralPanel so it can overlay anything. Borrows
        // ConsoleState (and the dirty tracker) for one frame to compute
        // availability, channel names, and the dirty earmark map. try_read()
        // on both so we don't deadlock if a write is in flight; the next
        // frame will redraw.
        if self.snapshots.scope_editor.window_open {
            // The editor always edits the WORKING scope (used by the next
            // capture / re-capture). OK never writes that scope to a snapshot:
            // only the editor's "Save scope to '<snapshot>'" button does,
            // targeting the currently-SELECTED snapshot. (OK does write the
            // cell edits made with the right-click editor, see
            // `spawn_snapshot_edits`.) Both the title and that button name the
            // target, and the target carries the count of cues whose
            // scope_override would mask a scope edit.
            let apply_target = self.snapshots.selected_snapshot_id.and_then(|id| {
                self.cue_manager.try_read().ok().and_then(|m| {
                    m.get_snapshot(&id)
                        .map(|s| super::scope_editor::ScopeApplyTarget {
                            id,
                            name: s.name.clone(),
                            kind: s.kind,
                            override_cue_count: m.cues_with_scope_override_for(id).len(),
                        })
                })
            });
            let window_title = match &apply_target {
                Some(t) => format!("Edit Scope  ·  selected snapshot: {}", t.name),
                None => "Edit Scope  ·  working scope (no snapshot selected)".to_string(),
            };
            if let Ok(state_guard) = self.state.try_read() {
                let dirty_guard = self.dirty_tracker.try_read().ok();
                // What the right-click editor works on, and whether a live
                // value can go to the console right now.
                let env = super::scope_editor::ScopeWindowEnv {
                    selected_snapshot: self.snapshots.selected_snapshot_id,
                    palette_manager: &self.palette_manager,
                    live: if self.offline_mode.load(Ordering::Relaxed) {
                        super::scope_editor::LiveLink::Offline
                    } else if self.sidecar_senders_tx.borrow().is_some() {
                        super::scope_editor::LiveLink::Ready
                    } else {
                        super::scope_editor::LiveLink::Disconnected
                    },
                };
                let outcome = super::scope_editor::draw_scope_window(
                    ctx,
                    &mut self.snapshots.scope_editor,
                    &state_guard,
                    dirty_guard.as_deref(),
                    &self.cue_manager,
                    &self.runtime,
                    &window_title,
                    apply_target.as_ref(),
                    &env,
                );
                // Bus counts, for expanding a legacy scope section when a
                // cell edit takes one parameter out of it.
                let counts = (
                    state_guard.config.aux_output_count,
                    state_guard.config.group_output_count,
                    state_guard.config.matrix_input_count,
                );
                drop(dirty_guard);
                drop(state_guard);

                // OK (or "Save and close"): write the cell edits made with
                // the right-click editor into their snapshots.
                for (snapshot_id, edits) in outcome.snapshot_edits {
                    self.spawn_snapshot_edits(snapshot_id, edits, counts);
                }
                // A live value confirmed in the right-click editor.
                if let Some((addr, value)) = outcome.live_send
                    && let Some(refused) = self.send_live_value(addr, value)
                {
                    self.snapshots.status_message = Some(refused.into());
                }

                // Cancel (or the X) put the safe matrix back: its edits had
                // been acting on recalls since they were made, so say so.
                if outcome.safe_reverted {
                    self.snapshots.status_message = Some("Safe changes discarded (Cancel)".into());
                }

                // Phase C: the toolbar can request a dirty-tracker clear.
                // We can only fulfil it after dropping the read borrow, so
                // do it here outside the render closure.
                if outcome.clear_dirty_requested {
                    let dirty_arc = self.dirty_tracker.clone();
                    self.runtime.spawn(async move {
                        dirty_arc.write().await.clear();
                    });
                }

                // "Save scope to '<snapshot>'": write the current (working) scope
                // into the selected snapshot's scope — captured data untouched.
                // Deferred through `scope_apply_pending` so the widen check can
                // run on uncontended reads (raising a confirm modal for an
                // apply-on-save snapshot whose new scope names un-captured
                // params) before the async write is spawned.
                if outcome.apply_to_selected_requested
                    && let Some(id) = self.snapshots.selected_snapshot_id
                {
                    let name = apply_target
                        .as_ref()
                        .map(|t| t.name.clone())
                        .unwrap_or_default();
                    // Remembered by the editor until the write reports
                    // back (`finish_scope_save`).
                    let scope = self.snapshots.scope_editor.begin_scope_save(name);
                    self.scope_apply_pending = Some(PendingScopeApply::Evaluate {
                        snapshot_id: id,
                        scope,
                    });
                }
            }
        }

        // The safe acts as it is edited: hand the recall engine every change
        // made in the scope window or with the Snapshots tab's SAFE switch.
        // Not while a show is being replaced: the editor still has the safe of
        // the one before.
        if !super::show_switch::replacing() {
            self.publish_parameter_safe();
        }

        // A show double-clicked in Finder (macOS) opens like Open… does.
        if let Some(path) = super::open_documents::take() {
            self.setup.pending_show_action = Some(super::setup_tab::ShowAction::Open(path));
        }

        // Open / New from the Setup tab: check for unsaved changes first.
        if let Some(action) = self.setup.pending_show_action.take() {
            if self.scope_window_asks_first() {
                // Dropped, not queued: the operator answers the scope
                // window's question, then asks for Open or New again.
            } else if self.has_unsaved_changes() {
                self.unsaved_prompt = Some(UnsavedPrompt::new(AfterUnsavedPrompt::Show(action)));
            } else {
                self.carry_out_show_action(action);
            }
        }

        // Resolve any in-flight scope apply (widen check + confirm modal).
        // Runs every frame — including after the editor window closes — so a
        // request made on the last open frame still completes.
        self.process_scope_apply(ctx);

        // Post-capture confirmation popup floats above everything.
        self.draw_capture_confirm(ctx);

        // Corruption-recovery modal (when a load failed on a bad file).
        self.draw_recovery_dialog(ctx);

        // Save / Open outcome, over every tab.
        self.draw_show_file_toast(ctx);

        // Confirmation modal for quitting while connected to the console.
        self.draw_close_confirm(ctx);

        // "Unsaved changes" modal before Quit / Open / New.
        self.draw_unsaved_prompt(ctx);

        // Cue-list popup (opened from the top-bar "Cues" button).
        super::cue_list_popup::draw_cue_list_popup(
            ctx,
            &mut self.show_cue_list_popup,
            &mut self.setup.cue_list_window,
            &self.cue_manager,
            &self.palette_manager,
            &self.snapshot_engine,
            self.connected.load(Ordering::Relaxed),
            &self.runtime,
            &self.ui_tx,
        );
    }
}

/// What the "unsaved changes" modal is guarding.
#[derive(Clone, Debug)]
enum AfterUnsavedPrompt {
    Quit,
    Show(super::setup_tab::ShowAction),
}

/// The "unsaved changes" modal's state.
struct UnsavedPrompt {
    after: AfterUnsavedPrompt,
    /// Why the last Save from the modal failed, shown in it.
    error: Option<String>,
    /// Its Save As… dialog is open.
    picking_path: bool,
}

impl UnsavedPrompt {
    fn new(after: AfterUnsavedPrompt) -> Self {
        Self {
            after,
            error: None,
            picking_path: false,
        }
    }
}

#[cfg(test)]
mod scale_tests {
    use super::*;

    // `compute_target_ppp` returns an *absolute effective pixels-per-point*, so
    // expectations below are ppp values (independent of the display's native
    // scale) — egui itself divides by native inside `set_pixels_per_point`. Every
    // expectation includes the global `COMFORT_FACTOR` the slider's 100% maps to.
    fn approx(p: f32, expected: f32) {
        assert!((p - expected).abs() <= 0.03, "ppp {p} not ≈ {expected}");
    }

    #[test]
    fn large_low_ppi_tv_is_gentle_not_cartoonish() {
        // 40" 4K @100%: ~110 PPI → base ≈ 110/96, native irrelevant.
        approx(
            compute_target_ppp(1.0, Some(110.0), 1.0),
            110.0 / 96.0 * COMFORT_FACTOR,
        );
    }

    #[test]
    fn small_high_ppi_panel_scales_up() {
        // 15" 4K: ~282 PPI → base ≈ 2.94, still under the MAX_PPP ceiling after
        // the comfort factor. The UI reflows / scrolls to fit rather than shrinking.
        approx(
            compute_target_ppp(1.0, Some(282.0), 1.0),
            282.0 / 96.0 * COMFORT_FACTOR,
        );
    }

    #[test]
    fn standard_1080p_not_shrunk_below_unity() {
        // 1080p @100%: native 1.0, ~92 PPI. The PPI fallback is floored at native,
        // so the base is 1.0 (not 92/96 ≈ 0.96) before the comfort factor.
        approx(compute_target_ppp(1.0, Some(92.0), 1.0), COMFORT_FACTOR);
    }

    #[test]
    fn unknown_ppi_respects_os_scale() {
        // No detected PPI → base is the OS scale factor itself (independent of
        // window size; tabs reflow / scroll instead of fit-down-scaling).
        approx(compute_target_ppp(1.0, None, 1.0), COMFORT_FACTOR);
        approx(compute_target_ppp(2.0, None, 1.0), 2.0 * COMFORT_FACTOR);
    }

    #[test]
    fn four_k_at_200_percent_respects_os_scale_not_ppi() {
        // The user's real machine: 15.6" 4K at Windows 200% (native 2.0) with a
        // detected raw-EDID PPI of 283. The OS scale is authoritative, so the base
        // is 2.0 — NOT 283/96 ≈ 2.94, which would override the user's deliberate
        // 200% choice and render the UI ~1.5× too large.
        approx(
            compute_target_ppp(2.0, Some(283.0), 1.0),
            2.0 * COMFORT_FACTOR,
        );
    }

    #[test]
    fn retina_respects_os_scale() {
        // 15" Retina ~220 PPI at native 2.0: respect the OS like every mac app —
        // base 2.0, not 220/96.
        approx(
            compute_target_ppp(2.0, Some(220.0), 1.0),
            2.0 * COMFORT_FACTOR,
        );
    }

    #[test]
    fn windows_125_and_150_respected_not_overridden_by_ppi() {
        // Fractional Windows scales are deliberate OS choices: PPI must not win.
        approx(
            compute_target_ppp(1.25, Some(283.0), 1.0),
            1.25 * COMFORT_FACTOR,
        );
        approx(
            compute_target_ppp(1.5, Some(200.0), 1.0),
            1.5 * COMFORT_FACTOR,
        );
    }

    #[test]
    fn pi_touchscreen_unscaled_gets_ppi_bump() {
        // Raspberry Pi touchscreen: OS does no scaling (native 1.0) but the panel
        // is high-PPI, so the PPI fallback enlarges the UI to a usable size.
        approx(
            compute_target_ppp(1.0, Some(150.0), 1.0),
            150.0 / 96.0 * COMFORT_FACTOR,
        );
        approx(
            compute_target_ppp(1.0, Some(200.0), 1.0),
            200.0 / 96.0 * COMFORT_FACTOR,
        );
    }

    #[test]
    fn high_ppi_4k_at_100_percent_gets_bump() {
        // Misconfigured 4K external left at Windows 100% (native 1.0, ~160 PPI):
        // PPI fallback rescues it from being microscopic.
        approx(
            compute_target_ppp(1.0, Some(160.0), 1.0),
            160.0 / 96.0 * COMFORT_FACTOR,
        );
    }

    #[test]
    fn threshold_boundary_below_uses_ppi_fallback() {
        // Just under the threshold (an unusual fractional scale) still uses the
        // PPI fallback; at/above it the OS scale wins (see the 1.25 test above).
        approx(
            compute_target_ppp(1.05, Some(200.0), 1.0),
            200.0 / 96.0 * COMFORT_FACTOR,
        );
    }

    #[test]
    fn manual_ui_scale_and_clamps_apply() {
        let base = compute_target_ppp(1.0, Some(110.0), 1.0);
        // ui_scale > 1 enlarges (distance viewing) ...
        assert!(compute_target_ppp(1.0, Some(110.0), 1.5) > base);
        // ... but the final result is clamped both ways.
        approx(compute_target_ppp(1.0, Some(110.0), 100.0), MAX_PPP);
        approx(compute_target_ppp(1.0, Some(110.0), 0.001), MIN_PPP);
    }
}

#[cfg(test)]
mod macro_step_tests {
    use super::*;
    use crate::model::channel::ChannelId;
    use crate::model::macro_def::{MacroDef, MacroStep, MacroStepKind};
    use crate::model::palette::ChannelPalette;
    use crate::model::parameter::{PaletteKind, ParameterAddress, ParameterPath, ParameterValue};
    use crate::model::snapshot::{ChannelScope, ScopeTemplate, Snapshot, SnapshotData};

    /// The app without its launch update check: that is a blocking task, and
    /// the only blocking thread of the runtime it is given is kept busy until
    /// that runtime has been shut down.
    fn offline_app(rt: &tokio::runtime::Runtime) -> HiJackApp {
        let launch = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        launch.spawn_blocking(move || {
            let _ = wait.recv();
        });
        let mut app = HiJackApp::new(
            "127.0.0.1",
            1,
            0,
            0,
            OperatingMode::default(),
            None,
            0,
            0,
            0,
            AppPreferences::default(),
            launch.handle().clone(),
            None,
            Default::default(),
            Default::default(),
        );
        launch.shutdown_background();
        drop(release);
        app.runtime = rt.handle().clone();
        app
    }

    /// The banner tells what Offline mode held back. A macro's QLab step is
    /// held back too, and nothing is left over once back online.
    #[test]
    fn offline_mode_holds_back_macro_qlab_steps_and_says_so() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut app = offline_app(&rt);
        let qlab = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        qlab.set_read_timeout(Some(std::time::Duration::from_millis(500)))
            .unwrap();
        app.setup.qlab_port = qlab.local_addr().unwrap().port().to_string();
        let go = |app: &mut HiJackApp| {
            app.ui_tx
                .send(UiEvent::MacroQLabSend {
                    addr: "/go".into(),
                    string_arg: None,
                    label: "QLab GO".into(),
                })
                .unwrap();
            app.drain_events();
            qlab.recv_from(&mut [0u8; 256]).is_ok()
        };
        assert!(go(&mut app), "control: online it is sent");
        assert!(app.offline_held_back.is_none());

        app.offline_mode.store(true, Ordering::Relaxed);
        assert!(!go(&mut app));
        let (_, what) = app.offline_held_back.clone().unwrap();
        assert!(what.contains("QLab GO"), "{what}");

        // One a cue sent just before going online says nothing any more.
        app.offline_held_back = None;
        app.offline_mode.store(false, Ordering::Relaxed);
        app.ui_tx
            .send(UiEvent::OfflineHeldBack("late".into()))
            .unwrap();
        app.drain_events();
        assert!(app.offline_held_back.is_none());
    }

    /// The app goes on while a file dialog is open, so its answer may come to
    /// another show, or to a prompt that has gone.
    #[test]
    fn a_file_dialogs_answer_is_checked_against_what_changed_meanwhile() {
        use crate::ui::file_dialog::Purpose;
        use crate::ui::show_switch::current_show;

        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut app = offline_app(&rt);
        let _ = app.egui_ctx.set(egui::Context::default());
        let dir = std::env::temp_dir().join(format!("s21_hijack_dialog_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        // The folder it remembers already, so the preferences aren't written.
        app.setup.last_open_dir = Some(dir.clone());
        let answer = |app: &mut HiJackApp, purpose, path: Option<std::path::PathBuf>| {
            app.ui_tx
                .send(UiEvent::FileDialogDone { purpose, path })
                .unwrap();
            app.drain_events();
        };
        let quit_prompt = || {
            let mut prompt = UnsavedPrompt::new(AfterUnsavedPrompt::Quit);
            prompt.picking_path = true;
            Some(prompt)
        };
        let save = || Purpose::SaveShow {
            show: current_show(),
        };

        // The name was picked for another show.
        let file = dir.join("other.s21show");
        app.unsaved_prompt = quit_prompt();
        answer(
            &mut app,
            Purpose::SaveShow { show: u64::MAX },
            Some(file.clone()),
        );
        assert!(!file.exists() && !app.close_confirmed);
        let status = app.setup.status_message.as_ref().unwrap().text.clone();
        assert!(status.starts_with("Not saved"), "{status}");

        // Cancelled: the prompt stays, and can ask again.
        app.unsaved_prompt = quit_prompt();
        answer(&mut app, save(), None);
        assert!(app.unsaved_prompt.as_ref().is_some_and(|p| !p.picking_path));
        assert!(!app.close_confirmed);

        // Answered for a prompt that was cancelled meanwhile: saved, no quit.
        app.unsaved_prompt = None;
        answer(&mut app, save(), Some(dir.join("a.s21show")));
        for task in std::mem::take(&mut app.setup.save_tasks) {
            rt.block_on(task).unwrap();
        }
        assert!(dir.join("a.s21show").exists());
        assert!(!app.close_confirmed);

        // Answered for the prompt: saved, then on with quitting.
        app.unsaved_prompt = quit_prompt();
        answer(&mut app, save(), Some(dir.join("b")));
        assert!(dir.join("b.s21show").exists());
        assert!(app.unsaved_prompt.is_none() && app.close_confirmed);

        // Open goes through the check for unsaved changes.
        answer(&mut app, Purpose::OpenShow, Some(file.clone()));
        assert_eq!(
            app.setup.pending_show_action,
            Some(crate::ui::setup_tab::ShowAction::Open(file))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A "Recall Palette" step puts the palette on the channel it names,
    /// which need not be the palette's own, or says why not.
    #[test]
    fn a_recall_palette_step_reaches_the_channel_it_names() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut app = offline_app(&rt);
        let desk = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        desk.set_read_timeout(Some(std::time::Duration::from_millis(1000)))
            .unwrap();
        // `into_parts` spawns the receive loop, so it needs the runtime too.
        let _in_runtime = rt.enter();
        let (sender, _rx) = rt
            .block_on(crate::osc::client::OscClient::new(
                "127.0.0.1:0".parse().unwrap(),
                desk.local_addr().unwrap(),
                None,
            ))
            .unwrap()
            .into_parts();
        app.snapshot_engine = Some(Arc::new(SnapshotEngine::new(
            app.state.clone(),
            sender.clone(),
            app.send_pace_us.clone(),
        )));
        let engine = MacroEngine::new(
            app.state.clone(),
            sender,
            app.macro_manager.clone(),
            app.ui_tx.clone(),
            app.send_pace_us.clone(),
        );

        // The same EQ gain in a palette and in a snapshot, for Input 5.
        let channel = ChannelId::Input(5);
        let gain = ParameterPath::EqBandGain(1);
        let palette = ChannelPalette::new(
            "Vox EQ".into(),
            channel.clone(),
            &[PaletteKind::Eq],
            std::collections::HashMap::from([(gain.clone(), ParameterValue::Float(6.0))]),
        );
        let palette_id = palette.id;
        app.palette_manager
            .blocking_write()
            .palettes
            .insert(palette_id, palette);
        let mut data = SnapshotData::new();
        data.values.insert(
            ParameterAddress {
                channel: channel.clone(),
                parameter: gain.clone(),
            },
            ParameterValue::Float(6.0),
        );
        let snap = Snapshot::new(
            "Vox snapshot".into(),
            ScopeTemplate::new(
                "s".into(),
                vec![ChannelScope::new(
                    channel.clone(),
                    std::collections::HashSet::from([gain]),
                )],
            ),
            data,
            crate::model::snapshot::SnapshotKind::ApplyOnRecall,
        );
        let snap_id = snap.id;
        app.cue_manager.blocking_write().add_snapshot(snap);

        // Run a one-step macro and let the app handle what it emits: the
        // engine's (executed, skipped), and what the desk received.
        let run = |app: &mut HiJackApp, kind: MacroStepKind| {
            app.macros.status_message = None;
            app.palettes_ui.status_message = None;
            let result = rt.block_on(engine.execute(&MacroDef::new(
                "M".into(),
                vec![MacroStep { kind, delay_ms: 0 }],
            )));
            let mut heard = Vec::new();
            let mut buf = [0u8; 512];
            app.drain_events();
            while let Ok((n, _)) = desk.recv_from(&mut buf) {
                let (_, p) = rosc::decoder::decode_udp(&buf[..n]).unwrap();
                heard.push(format!("{p:?}"));
            }
            app.drain_events();
            (result.steps_executed, result.steps_skipped, heard)
        };

        let (_, _, heard) = run(&mut app, MacroStepKind::RecallSnapshot { id: snap_id });
        assert!(
            heard.iter().any(|m| m.contains("/channel/5/eq/0/gain")),
            "control: the snapshot step reaches the desk; heard {heard:?}"
        );

        let palette_on = |channel| MacroStepKind::RecallPalette {
            id: palette_id,
            channel,
        };
        let failure = |app: &HiJackApp| app.macros.status_message.as_ref().map(|m| m.text.clone());
        for n in [5, 7] {
            let (_, _, heard) = run(&mut app, palette_on(ChannelId::Input(n)));
            assert_eq!(heard.len(), 1, "{heard:?}");
            assert!(heard[0].contains(&format!("/channel/{n}/eq/0/gain")));
            assert_eq!(failure(&app), None);
        }

        // A control group has no EQ.
        let (_, _, heard) = run(&mut app, palette_on(ChannelId::ControlGroup(1)));
        assert_eq!(heard, Vec::<String>::new());
        assert!(failure(&app).is_some_and(|m| m.contains("'Vox EQ' not sent")));
    }

    fn show_loaded(family: crate::model::family::ConsoleFamily) -> UiEvent {
        // No connection settings: with them, the app would write this
        // machine's preferences file.
        UiEvent::ShowFileLoaded {
            from: "a.s21show".into(),
            save_path: "a.s21show".into(),
            conn: None,
            family,
            recall: Default::default(),
            parameter_safe: Default::default(),
            cue_list_window: None,
        }
    }

    /// Audit x-recall-1: palette revisions start at 0 with every load, so
    /// after opening another version of the show a palette with new values
    /// looked like the one the desk already had.
    #[test]
    fn opening_a_show_sends_its_palettes_again() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut app = offline_app(&rt);
        let desk = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        desk.set_read_timeout(Some(std::time::Duration::from_millis(300)))
            .unwrap();
        let _in_runtime = rt.enter();
        let (sender, _rx) = rt
            .block_on(crate::osc::client::OscClient::new(
                "127.0.0.1:0".parse().unwrap(),
                desk.local_addr().unwrap(),
                None,
            ))
            .unwrap()
            .into_parts();
        let engine = Arc::new(SnapshotEngine::new(
            app.state.clone(),
            sender,
            app.send_pace_us.clone(),
        ));
        app.snapshot_engine = Some(engine.clone());

        let channel = ChannelId::Input(5);
        let palette = |db: f32| {
            ChannelPalette::new(
                "Vox EQ".into(),
                channel.clone(),
                &[PaletteKind::Eq],
                std::collections::HashMap::from([(
                    ParameterPath::EqBandGain(1),
                    ParameterValue::Float(db),
                )]),
            )
        };
        let first = palette(3.0);
        let id = first.id;
        let mut snap = Snapshot::new(
            "Vox".into(),
            ScopeTemplate::new("s".into(), Vec::new()),
            SnapshotData::new(),
            crate::model::snapshot::SnapshotKind::ApplyOnRecall,
        );
        snap.palette_refs
            .insert((channel.clone(), PaletteKind::Eq), id);
        let cue = crate::model::snapshot::Cue::new(1.0, "one".into()).with_snapshot_id(snap.id);
        let recall = |palette: ChannelPalette| {
            let palettes = std::collections::HashMap::from([(id, palette)]);
            rt.block_on(engine.recall_cue(&cue, Some(&snap), &palettes, false));
            let mut buf = [0u8; 512];
            let mut heard = 0;
            while let Ok((n, _)) = desk.recv_from(&mut buf) {
                let (_, p) = rosc::decoder::decode_udp(&buf[..n]).unwrap();
                heard += usize::from(format!("{p:?}").contains("/channel/5/eq/0/gain"));
            }
            heard
        };
        assert_eq!(recall(first.clone()), 1, "control: the first recall");
        assert_eq!(recall(first.clone()), 0, "control: already on the desk");

        // The show's other version: same palette, other values, revision 0.
        let mut other = palette(-6.0);
        other.id = id;
        assert_eq!(other.content_rev(), first.content_rev());
        app.ui_tx.send(show_loaded(Default::default())).unwrap();
        app.drain_events();
        assert_eq!(recall(other), 1);
    }

    /// Audit ui-main-3: the operator is told when the show is for another
    /// family, and Setup keeps its own.
    #[test]
    fn a_show_for_another_family_is_pointed_out() {
        use crate::model::family::ConsoleFamily;
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut app = offline_app(&rt);
        for (family, noted) in [
            (ConsoleFamily::SSeries, false),
            (ConsoleFamily::Quantum, true),
        ] {
            app.ui_tx.send(show_loaded(family)).unwrap();
            app.drain_events();
            let status = &app.setup.status_message.as_ref().unwrap().text;
            assert_eq!(status.contains("was saved for"), noted, "{status}");
            assert_eq!(app.setup.console_family, ConsoleFamily::SSeries);
        }
    }

    /// Audit ui-main-15: a Go.dot show opened while connected takes over the
    /// cues' Go.dot triggers, and says what needs a reconnect.
    #[test]
    fn a_show_opened_while_connected_moves_the_godot_triggers() {
        use crate::persistence::show_file::CueingSystem;
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut app = offline_app(&rt);
        let mut conn = super::super::setup_tab::connection_settings_from_setup(
            &app.setup,
            false,
            Default::default(),
        );
        app.setup.live_connection = Some(conn.clone());
        app.connected.store(true, Ordering::Relaxed);

        // Only the next message to QLab uses this one.
        conn.qlab_port = 53100;
        app.take_show_connection(&conn);
        assert_eq!(app.trigger_dispatcher.godot_target(), None);
        assert!(app.show_connection_notes(Default::default()).is_empty());

        conn.cueing_system = CueingSystem::GoDot;
        conn.godot_ip = "10.0.0.7".into();
        app.take_show_connection(&conn);
        assert_eq!(
            app.trigger_dispatcher.godot_target(),
            Some(("10.0.0.7".into(), conn.godot_port))
        );
        let notes = app.show_connection_notes(Default::default());
        assert!(notes[0].starts_with("Reconnect"), "{notes:?}");
        // Opening a show leaves the connection alone.
        assert!(app.connected.load(Ordering::Relaxed));
    }

    /// GO without an engine did nothing, silently.
    #[test]
    fn go_without_an_engine_says_so() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut app = offline_app(&rt);
        app.cancel_token = Some(CancellationToken::new());
        app.ui_tx.send(UiEvent::MacroFireGo).unwrap();
        app.drain_events();
        let toast = &app.setup.show_file_toast.as_ref().unwrap().text;
        assert!(toast.contains("still connecting"), "{toast}");
    }

    /// Audit console-link-6: what a connection reports after Disconnect is
    /// not shown.
    #[test]
    fn a_cancelled_connections_reports_are_ignored() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut app = offline_app(&rt);
        let mut report = |token: &CancellationToken| {
            for event in [UiEvent::IpadConnected, UiEvent::WebServerStarted] {
                let event = UiEvent::OfConnection {
                    token: token.clone(),
                    event: Box::new(event),
                };
                app.ui_tx.send(event).unwrap();
            }
            app.drain_events();
            (app.setup.ipad_connected, app.monitor.web_server_running)
        };
        let token = CancellationToken::new();
        token.cancel();
        assert_eq!(report(&token), (false, false));
        assert_eq!(report(&CancellationToken::new()), (true, true));
    }

    /// "Connected" used to wipe a listener's failure off the status line.
    #[test]
    fn a_listener_failure_stays_on_the_status_line() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut app = offline_app(&rt);
        app.setup.status_message = Some("Connecting...".into());
        let events = [
            UiEvent::TriggerListenerFailed("port 53001 in use".into()),
            UiEvent::MonitorServerStarted,
            UiEvent::ConnectionEstablished {
                token: CancellationToken::new(),
            },
        ];
        for event in events {
            app.ui_tx.send(event).unwrap();
        }
        app.drain_events();
        let status = &app.setup.status_message.as_ref().unwrap().text;
        assert!(status.contains("53001"), "{status}");
    }

    /// What the Copy aux mix window asks for goes to the desk through the
    /// recall engine, and the window is told how it went (issue #2).
    #[test]
    fn a_paste_from_the_mix_window_reaches_the_desk_and_is_undone() {
        use crate::ui::mix_copy_window::MixCopyAction;
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut app = offline_app(&rt);
        let level = ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::SendLevel(2),
        };
        let paste = || MixCopyAction::Paste {
            writes: vec![(
                ParameterAddress {
                    channel: ChannelId::Input(1),
                    parameter: ParameterPath::SendLevel(2),
                },
                ParameterValue::Float(-6.0),
            )],
            label: "Undo paste to Aux 2".into(),
        };

        // Not connected: said so, and the window is not left "sending".
        app.run_mix_copy_action(paste());
        assert_eq!(
            app.mix_copy.status(),
            Some("Not connected: nothing was sent")
        );

        let desk = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        desk.set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        let sender = rt.block_on(async {
            crate::osc::client::OscClient::new(
                "127.0.0.1:0".parse().unwrap(),
                desk.local_addr().unwrap(),
                None,
            )
            .await
            .unwrap()
            .into_parts()
            .0
        });
        let engine = Arc::new(SnapshotEngine::new(
            app.state.clone(),
            sender,
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
        ));
        app.snapshot_engine = Some(engine.clone());
        app.state
            .blocking_write()
            .update(level.clone(), ParameterValue::Float(-40.0));
        let got = |desk: &std::net::UdpSocket| {
            let mut buf = [0u8; 512];
            let (n, _) = desk.recv_from(&mut buf).expect("the desk got a message");
            match rosc::decoder::decode_udp(&buf[..n]).unwrap().1 {
                rosc::OscPacket::Message(m) => (m.addr, m.args),
                other => panic!("{other:?}"),
            }
        };
        // The engine's answer comes back over the UI channel.
        let settle = |app: &mut HiJackApp, was: Option<String>| {
            for _ in 0..200 {
                app.drain_events();
                if app.mix_copy.status().map(str::to_string) != was {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            panic!("no answer from the engine");
        };

        let was = app.mix_copy.status().map(str::to_string);
        app.run_mix_copy_action(paste());
        assert_eq!(
            got(&desk),
            (
                "/channel/1/send/2/level".to_string(),
                vec![rosc::OscType::Float(-6.0)]
            )
        );
        settle(&mut app, was);
        assert_eq!(app.mix_copy.status(), Some("Pasted 1 value"));
        assert_eq!(
            app.state.blocking_read().get(&level),
            Some(&ParameterValue::Float(-6.0))
        );
        assert_eq!(
            engine.undo_label().as_deref(),
            Some("Undo paste to Aux 2"),
            "the cue bar's Undo offers it too"
        );

        let was = app.mix_copy.status().map(str::to_string);
        app.run_mix_copy_action(MixCopyAction::Undo);
        assert_eq!(got(&desk).1, vec![rosc::OscType::Float(-40.0)]);
        settle(&mut app, was);
        assert_eq!(
            app.mix_copy.status(),
            Some("Paste undone: 1 value put back")
        );
        assert_eq!(
            app.state.blocking_read().get(&level),
            Some(&ParameterValue::Float(-40.0))
        );

        // A second Undo has nothing left, and says so.
        let was = app.mix_copy.status().map(str::to_string);
        app.run_mix_copy_action(MixCopyAction::Undo);
        settle(&mut app, was);
        assert!(
            app.mix_copy
                .status()
                .unwrap()
                .starts_with("Nothing to undo"),
            "{:?}",
            app.mix_copy.status()
        );
    }
}
