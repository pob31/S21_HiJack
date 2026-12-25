use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use eframe::egui;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info};

use super::UiEvent;
use super::file_dialog;
use super::help::{HelpHover, HelpKey, help};
use super::net_interfaces;
use super::status::StatusMessage;
use super::theme;
use crate::console::connection::ConnectionManager;
use crate::console::cue_manager::CueManager;
use crate::console::gang_engine::GangEngine;
use crate::console::gang_manager::GangManager;
use crate::console::ipad_connection::{self, IpadLinkState};
use crate::console::macro_engine::MacroEngine;
use crate::console::macro_manager::MacroManager;
use crate::console::monitor_engine::MonitorEngine;
use crate::console::monitor_manager::MonitorManager;
use crate::console::palette_manager::PaletteManager;
use crate::console::pan_link_engine::PanLinkEngine;
use crate::console::snapshot_engine::SnapshotEngine;
use crate::model::dirty_tracker::DirtyTracker;
use crate::model::operating_mode::OperatingMode;
use crate::model::osc_log::OscLog;
use crate::model::pan_link::PanLinkBindings;
use crate::model::parameter::PROTOCOL_COVERAGE;
use crate::model::parameter_safe::{ParameterSafe, SharedParameterSafe};
use crate::model::recall_progress::ProgressBars;
use crate::model::recall_scope::ConsoleRecallConfig;
use crate::model::state::{ConnectionHealth, ConsoleState};
use crate::model::sync_direction::{SharedSyncDirection, SnapshotSyncDirection};
use crate::model::ui_mode::{ColorTheme, UiMode};
use crate::osc::client::OscClient;
use crate::osc::ipad_client::{IpadClient, IpadSender};
use crate::osc::monitor_server::MonitorServer;
use crate::osc::trigger_listener::TriggerListener;
use crate::persistence::preferences::AppPreferences;
use crate::persistence::show_file::{ConnectionSettings, CueingSystem, ShowFile, WindowPlacement};

/// State for the Setup tab.
pub struct SetupTabState {
    /// Local IP to bind to (specific interface). Empty or "0.0.0.0" = all interfaces.
    pub local_ip: String,
    /// Interface name (e.g., "en0") for IP_BOUND_IF. Derived from local_ip selection.
    pub interface_name: Option<String>,
    pub console_ip: String,
    pub console_port: String,
    pub local_port: String,
    pub trigger_port: String,
    pub show_file_path: String,
    pub status_message: Option<StatusMessage>,
    /// Outcome of the last Save / Open, shown as a toast over every tab: the
    /// Setup status line sits at the bottom of a scrolling tab, where a save
    /// could succeed or fail without the operator seeing it.
    pub show_file_toast: Option<ShowFileToast>,
    pub operating_mode: OperatingMode,
    /// iPad IP (for Mode 3: real iPad's IP for forwarding responses)
    pub ipad_ip: String,
    /// Console's iPad receive port (daemon sends TO this port on the console)
    pub ipad_console_port: String,
    /// Daemon's iPad receive port (console sends TO this port on the daemon)
    pub ipad_local_port: String,
    /// iPad-side: port the daemon listens on for iPad traffic (Mode 3 only)
    pub ipad_listen_port: String,
    /// iPad-side: port the iPad listens on for daemon responses (Mode 3 only)
    pub ipad_reply_port: String,
    pub ipad_connected: bool,
    /// Mode 2: the console's iPad port doesn't answer, or has stopped to.
    pub ipad_silent: bool,
    /// The connection settings the last Connect used.
    pub live_connection: Option<ConnectionSettings>,
    pub monitor_port: String,
    /// QLab destination IP — defaults to localhost. Can point to a remote Mac
    /// running QLab when the daemon runs on a separate box (e.g. a Linux host).
    pub qlab_ip: String,
    /// QLab destination port (default 53000 — QLab's standard OSC listen port).
    pub qlab_port: String,
    /// QLab network patch (1-based) for cues that target **this app** — the
    /// `/snapshot/recall` trigger cues. Editable string; default "1".
    pub qlab_patch_app: String,
    /// QLab network patch (1-based) for cues that target the **S21 console** —
    /// the per-parameter GP OSC cues. Editable string; default "2".
    pub qlab_patch_console: String,
    /// Which cue system the show works with (Setup → Cueing system). Saved
    /// in the show file.
    pub cueing_system: CueingSystem,
    /// Go.dot destination IP — defaults to localhost.
    pub godot_ip: String,
    /// Go.dot's OSC port (default 8010, Go.dot's own default).
    pub godot_port: String,
    /// Inter-message pacing delay in microseconds during snapshot recall.
    pub send_pace_us: u64,
    /// Global UI scale multiplier (Advanced Settings → Display scale). Folded
    /// on top of the automatic PPI-based scaling; mirrors
    /// `AppPreferences::ui_scale` and is persisted via `save_app_preferences`.
    pub ui_scale: f32,
    /// Active colour theme (Advanced Settings → Appearance). Mirrors
    /// `AppPreferences::color_theme`, persisted via `save_app_preferences`,
    /// and read each frame by `theme::configure_style` for the hot-switch.
    pub color_theme: ColorTheme,
    /// Active help-bubble language code (Advanced Settings → Appearance).
    /// Mirrors `AppPreferences::help_language`; persisted via
    /// `save_app_preferences` and published to `help::set_active_language`.
    pub help_language: String,
    /// Last window inner size / outer position (logical points). Mirror
    /// `AppPreferences::window_size` / `window_pos`; updated each frame by
    /// `HiJackApp::update` from the live viewport and persisted (debounced)
    /// so the window reopens where the operator left it. `None` until the
    /// first frame reports a size.
    pub window_size: Option<[f32; 2]>,
    pub window_pos: Option<[f32; 2]>,
    /// Where the Cue List window goes. Kept in the show file, not in the
    /// app preferences.
    pub cue_list_window: super::cue_list_popup::CueListWindow,
    /// Last directory a show file was opened from or saved to. Mirrors
    /// `AppPreferences::last_open_dir`; seeded at startup, updated whenever a
    /// file dialog picks a file, and persisted via `save_app_preferences` so
    /// the next Open / Save dialog starts in the operator's last-used folder.
    pub last_open_dir: Option<std::path::PathBuf>,
    /// MIDI output settings (machine-bound). Mirrors `AppPreferences::midi`;
    /// seeded at startup, edited in the Setup MIDI panel, applied to the
    /// [`MidiEngine`](crate::console::midi_engine) and persisted in prefs.
    pub midi: crate::persistence::preferences::MidiSettings,
    /// Fader sidecar MIDI port choice (machine-bound). Mirrors
    /// `AppPreferences::sidecar_midi`; seeded at startup, edited in the
    /// Sidecar tab's device card, persisted in prefs.
    pub sidecar_midi: crate::persistence::preferences::SidecarMidiSettings,
    /// Scratch fields for the "add OSC target" form in Advanced Settings.
    pub new_osc_target_name: String,
    pub new_osc_target_host: String,
    pub new_osc_target_port: String,
    /// Source-IP CIDR allowlist for the monitor server (audit C2). Round-trips
    /// through the show file. UI editor is a follow-up; for now operators
    /// edit the JSON directly or use the `--monitor-allow-cidr` CLI flag
    /// (`cli_allowlists`, which wins over this).
    pub monitor_allow_cidrs: Vec<String>,
    /// Source-IP CIDR allowlist for the trigger listener (audit H5). Same
    /// semantics as `monitor_allow_cidrs`.
    pub trigger_allow_cidrs: Vec<String>,
    /// Web monitor server port (editable string; empty / "0" = disabled).
    /// Round-trips through the show file like `monitor_port`.
    pub web_port: String,
    /// Source-IP CIDR allowlist for the web monitor server. Same semantics as
    /// `monitor_allow_cidrs`.
    pub web_allow_cidrs: Vec<String>,
    /// UI display mode — selects which tabs are visible. Persisted both
    /// per-show (in `ConnectionSettings`) and as an app-level default
    /// (in `AppPreferences`) so new sessions resume the operator's last
    /// choice.
    pub ui_mode: UiMode,
    /// Whether the diagnostic tabs (OSC Log, Inspector) are visible.
    /// Operator preference — not persisted per-show.
    pub show_diagnostics: bool,
    /// Scope editor auto-select skips params the console's own recall
    /// restores (Advanced Settings → Snapshots). Persisted in app prefs.
    pub exclude_console_scope_from_auto_select: bool,
    /// Snapshots tab "Select recalled" (select each snapshot as it is
    /// recalled). Persisted in app prefs; the Snapshots tab keeps a copy that
    /// the app syncs back here.
    pub select_recalled_snapshot: bool,
    /// Snapshots tab list order. Persisted in app prefs; synced from the
    /// Snapshots tab's copy by the app, like `select_recalled_snapshot`.
    pub snapshot_sort: crate::persistence::preferences::SnapshotSort,
    /// Which console family this machine talks to. Seeded from preferences.
    /// Opening a show doesn't change it: a show saved for another family puts
    /// that one in `ConsoleState.config` until the next Connect, which writes
    /// this one there.
    pub console_family: crate::model::family::ConsoleFamily,
    /// First-run popup is shown when the app starts with no
    /// `AppPreferences.ui_mode` on disk. Asks the operator to pick a
    /// mode; once dismissed, the choice is saved and this stays false.
    pub show_first_run_popup: bool,
    /// Phase 3 — drives the centered "Parameter coverage" popup window.
    /// Runtime-only; not persisted.
    pub show_coverage_popup: bool,
    /// Drives the bottom-left "Advanced…" footer button on the Setup
    /// tab. When true, the Advanced Settings window is open. Runtime-
    /// only; not persisted.
    pub show_advanced_panel: bool,
    /// Suppresses the "console IP not on the selected NIC's network"
    /// warning (red ⚠ next to the IP edit + amber strip at the
    /// bottom). Set when the operator clicks either dismissal site;
    /// cleared whenever the console IP or selected NIC changes so the
    /// warning re-evaluates. Runtime-only; not persisted.
    pub console_ip_warning_dismissed: bool,
    /// Show-file path passed on the command line (positional CLI arg
    /// or via OS file association). Drained on the first frame the
    /// Setup tab draws — `draw_setup_tab` calls `load_show_file` once
    /// and clears the slot. Runtime-only.
    pub pending_initial_load: Option<std::path::PathBuf>,
    /// The connection flags given with the show file on the command line, and
    /// that file: they win over what it holds, for that one load.
    pub cli_overrides: Option<(String, CliOverrides)>,
    /// The allowlists given on the command line.
    pub cli_allowlists: CliAllowlists,
    /// Latest result of the GitHub release check, shown in the Setup-tab
    /// version footer. Updated by `UiEvent::UpdateCheckResult`. Runtime-only;
    /// starts `Unknown`, flips to `Checking` while a lookup is in flight.
    pub update_status: crate::version::UpdateStatus,
    /// Open or New requested from this tab. The app checks for unsaved
    /// changes before carrying it out. Runtime-only.
    pub pending_show_action: Option<ShowAction>,
    /// Save tasks still running, so quitting can wait for them instead of
    /// cancelling a save half-way. Runtime-only.
    pub save_tasks: Vec<tokio::task::JoinHandle<()>>,
}

/// The connection flags given explicitly on the command line.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CliOverrides {
    pub console_ip: Option<String>,
    pub console_port: Option<u16>,
    pub local_port: Option<u16>,
    pub trigger_port: Option<u16>,
    pub operating_mode: Option<OperatingMode>,
    pub ipad_ip: Option<String>,
    pub ipad_send_port: Option<u16>,
    pub ipad_receive_port: Option<u16>,
    pub monitor_port: Option<u16>,
    pub web_port: Option<u16>,
    pub godot_ip: Option<String>,
    pub godot_port: Option<u16>,
}

/// The source allowlists given on the command line; empty = not given. Unlike
/// [`CliOverrides`] they hold for every show opened in this run, so that
/// opening one without an allowlist doesn't let everyone in, and they aren't
/// saved in the show, which may next be used on another network.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CliAllowlists {
    pub monitor: Vec<String>,
    pub trigger: Vec<String>,
    pub web: Vec<String>,
}

impl CliAllowlists {
    /// Put them over the lists in `conn`. Returns their names, for the status
    /// line.
    pub(crate) fn apply(&self, conn: &mut ConnectionSettings) -> Vec<&'static str> {
        let mut names = Vec::new();
        for (given, field, name) in [
            (
                &self.monitor,
                &mut conn.monitor_allow_cidrs,
                "monitor allowlist",
            ),
            (
                &self.trigger,
                &mut conn.trigger_allow_cidrs,
                "trigger allowlist",
            ),
            (&self.web, &mut conn.web_allow_cidrs, "web allowlist"),
        ] {
            if !given.is_empty() {
                field.clone_from(given);
                names.push(name);
            }
        }
        names
    }
}

impl CliOverrides {
    /// Put them over the settings of the show just opened. Returns their
    /// names, for the status line.
    pub(crate) fn apply(self, conn: &mut ConnectionSettings) -> Vec<&'static str> {
        fn set<T>(
            given: Option<T>,
            field: &mut T,
            name: &'static str,
            names: &mut Vec<&'static str>,
        ) {
            if let Some(value) = given {
                *field = value;
                names.push(name);
            }
        }
        let mut names = Vec::new();
        let n = &mut names;
        set(self.console_ip, &mut conn.console_ip, "console IP", n);
        set(
            self.console_port,
            &mut conn.console_gp_port,
            "console port",
            n,
        );
        set(self.local_port, &mut conn.local_gp_port, "local port", n);
        set(self.trigger_port, &mut conn.trigger_port, "trigger port", n);
        set(self.operating_mode, &mut conn.operating_mode, "mode", n);
        set(self.ipad_ip, &mut conn.ipad_ip, "iPad IP", n);
        set(
            self.ipad_send_port,
            &mut conn.ipad_send_port,
            "iPad send port",
            n,
        );
        set(
            self.ipad_receive_port,
            &mut conn.ipad_receive_port,
            "iPad receive port",
            n,
        );
        set(self.monitor_port, &mut conn.monitor_port, "monitor port", n);
        set(self.web_port, &mut conn.web_port, "web port", n);
        set(self.godot_ip, &mut conn.godot_ip, "Go.dot IP", n);
        set(self.godot_port, &mut conn.godot_port, "Go.dot port", n);
        names
    }
}

/// A show-level action that would replace the current show.
#[derive(Clone, Debug, PartialEq)]
pub enum ShowAction {
    /// Load this file.
    Open(std::path::PathBuf),
    /// Load a backup of a damaged show; saves then go to `save_path`.
    Recover {
        path: std::path::PathBuf,
        save_path: String,
    },
    /// Start an empty show.
    New,
}

impl SetupTabState {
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
        prefs: &AppPreferences,
    ) -> Self {
        Self {
            local_ip: String::new(),
            interface_name: None,
            console_ip: console_ip.to_string(),
            console_port: console_port.to_string(),
            local_port: local_port.to_string(),
            trigger_port: trigger_port.to_string(),
            show_file_path: String::new(),
            status_message: None,
            show_file_toast: None,
            operating_mode,
            ipad_ip: ipad_ip.unwrap_or("").to_string(),
            ipad_console_port: if ipad_send_port > 0 {
                ipad_send_port.to_string()
            } else {
                "8022".to_string()
            },
            ipad_local_port: if ipad_receive_port > 0 {
                ipad_receive_port.to_string()
            } else {
                "8021".to_string()
            },
            ipad_listen_port: "9022".to_string(),
            ipad_reply_port: "9021".to_string(),
            ipad_connected: false,
            ipad_silent: false,
            live_connection: None,
            monitor_port: if monitor_port > 0 {
                monitor_port.to_string()
            } else {
                String::new()
            },
            qlab_ip: "127.0.0.1".to_string(),
            qlab_port: "53000".to_string(),
            qlab_patch_app: "1".to_string(),
            qlab_patch_console: "2".to_string(),
            cueing_system: CueingSystem::default(),
            godot_ip: "127.0.0.1".to_string(),
            godot_port: "8010".to_string(),
            send_pace_us: prefs.send_pace_us,
            ui_scale: prefs.ui_scale,
            color_theme: prefs.color_theme,
            help_language: prefs.help_language.clone(),
            window_size: prefs.window_size,
            window_pos: prefs.window_pos,
            cue_list_window: Default::default(),
            last_open_dir: prefs.last_open_dir.clone(),
            midi: prefs.midi.clone(),
            sidecar_midi: prefs.sidecar_midi.clone(),
            new_osc_target_name: String::new(),
            new_osc_target_host: String::new(),
            new_osc_target_port: "53000".to_string(),
            monitor_allow_cidrs: Vec::new(),
            trigger_allow_cidrs: Vec::new(),
            // Default the web monitor on (matches the headless `--web-port`
            // default); the operator can disable by clearing the field, and a
            // loaded show file overrides this.
            web_port: "8080".to_string(),
            web_allow_cidrs: Vec::new(),
            ui_mode: prefs.ui_mode.unwrap_or_default(),
            show_diagnostics: prefs.show_diagnostics,
            exclude_console_scope_from_auto_select: prefs.exclude_console_scope_from_auto_select,
            select_recalled_snapshot: prefs.select_recalled_snapshot,
            snapshot_sort: prefs.snapshot_sort,
            console_family: prefs.console_family.unwrap_or_default(),
            show_first_run_popup: prefs.ui_mode.is_none(),
            show_coverage_popup: false,
            show_advanced_panel: false,
            console_ip_warning_dismissed: false,
            pending_initial_load: None,
            cli_overrides: None,
            cli_allowlists: Default::default(),
            update_status: crate::version::UpdateStatus::Unknown,
            pending_show_action: None,
            save_tasks: Vec::new(),
        }
    }
}

/// CLI default for the console IP — used as a sentinel by the
/// NIC-selection auto-fill: if the operator hasn't customised the
/// console IP yet, picking a NIC will rewrite the first three octets
/// to match the chosen interface.
pub const DEFAULT_CONSOLE_IP: &str = "192.168.1.1";

/// The stock console/local port pair for a family, used as a sentinel by the
/// family selector the same way [`DEFAULT_CONSOLE_IP`] is by the NIC picker: a
/// field still holding the *outgoing* family's stock value is re-stocked for
/// the incoming one, and anything the operator typed is left alone.
///
/// S-series values match the CLI defaults. Pad families read the profile's
/// conventional External Control ports — the console listens on 8000 and sends
/// to 9000, per the SD App user guide's setup procedure.
pub(crate) fn family_stock_ports(family: crate::model::family::ConsoleFamily) -> (String, String) {
    use crate::model::family::{ConsoleFamily, ConsoleProfile};
    match family {
        ConsoleFamily::SSeries => ("8000".to_string(), "8001".to_string()),
        ConsoleFamily::SdRange | ConsoleFamily::Quantum => {
            let profile = ConsoleProfile::for_family(family);
            (
                profile.default_pad_send_port.to_string(),
                profile.default_pad_receive_port.to_string(),
            )
        }
    }
}

/// Split an IPv4 address into its four octets as string slices.
/// Returns `None` if the input doesn't have exactly four
/// dot-separated parts (e.g. while the user is mid-edit).
fn ipv4_parts(ip: &str) -> Option<[&str; 4]> {
    let mut iter = ip.splitn(4, '.');
    let a = iter.next()?;
    let b = iter.next()?;
    let c = iter.next()?;
    let d = iter.next()?;
    if a.is_empty() || b.is_empty() || c.is_empty() || d.is_empty() {
        return None;
    }
    Some([a, b, c, d])
}

/// True when both `a` and `b` parse as IPv4 and share their first two
/// octets — i.e. they're reachable from each other under a /16 mask
/// (lenient bound; /24 is the common case but /16 catches more).
fn first_two_octets_match(a: &str, b: &str) -> bool {
    match (ipv4_parts(a), ipv4_parts(b)) {
        (Some(pa), Some(pb)) => pa[0] == pb[0] && pa[1] == pb[1],
        _ => false,
    }
}

/// Replace the first three octets of `target` with those of `source`,
/// preserving `target`'s last octet. Used by the NIC auto-fill so
/// picking a NIC like `10.0.5.20` rewrites the default `192.168.1.1`
/// to `10.0.5.1`. Returns `target` unchanged if either side isn't a
/// valid four-octet IPv4 string.
fn align_first_three_octets(target: &str, source: &str) -> String {
    let Some(t) = ipv4_parts(target) else {
        return target.to_string();
    };
    let Some(s) = ipv4_parts(source) else {
        return target.to_string();
    };
    format!("{}.{}.{}.{}", s[0], s[1], s[2], t[3])
}

/// True when the operator has selected a specific NIC and the console
/// IP is on a different /16 — i.e. the warning should fire.
pub fn console_ip_mismatch(setup: &SetupTabState) -> bool {
    !setup.local_ip.is_empty() && !first_two_octets_match(&setup.local_ip, &setup.console_ip)
}

/// Ensure the show-file path has a recognised extension. If it
/// already ends in `.s21show` (the canonical extension) or `.json`
/// (legacy), it's left alone — re-saving over a legacy `.json` show
/// file shouldn't silently rename it. Otherwise `.s21show` is
/// appended. Idempotent and string-only; the caller writes the file.
pub fn ensure_show_file_extension(path: &mut String) {
    if path.is_empty() {
        return;
    }
    let lower = path.to_lowercase();
    if lower.ends_with(".s21show") || lower.ends_with(".json") {
        return;
    }
    path.push_str(".s21show");
}

/// Compact a show-file path for display: `…/<filename>` when the path
/// has a parent directory, just the filename otherwise. Empty paths
/// pass through unchanged so the field reads as empty in the UI.
pub fn truncate_show_path(path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    let p = std::path::Path::new(path);
    match p.file_name() {
        Some(name) => {
            let has_parent = p
                .parent()
                .map(|parent| !parent.as_os_str().is_empty())
                .unwrap_or(false);
            if has_parent {
                format!("…/{}", name.to_string_lossy())
            } else {
                name.to_string_lossy().into_owned()
            }
        }
        None => path.to_string(),
    }
}

/// Seed a file dialog's starting directory with the operator's last-used show
/// folder (`SetupTabState::last_open_dir`) so Open / Save resumes where they
/// last were instead of the OS default. No-op when nothing has been remembered
/// yet or the remembered folder no longer exists (e.g. an unplugged USB stick),
/// in which case rfd falls back to its own default. Callers that already pin a
/// directory (Save As… seeding from the current show path) should not call this.
pub(crate) fn seed_last_open_dir(
    mut dlg: rfd::AsyncFileDialog,
    setup: &SetupTabState,
) -> rfd::AsyncFileDialog {
    if let Some(dir) = setup.last_open_dir.as_ref()
        && dir.is_dir()
    {
        dlg = dlg.set_directory(dir);
    }
    dlg
}

/// Open a file dialog, or say that another one is open.
fn open_file_dialog(
    setup: &mut SetupTabState,
    dialog: rfd::AsyncFileDialog,
    kind: file_dialog::Kind,
    purpose: file_dialog::Purpose,
    runtime: &tokio::runtime::Handle,
    ui_tx: &std::sync::mpsc::Sender<UiEvent>,
) {
    if !file_dialog::open(dialog, kind, purpose, runtime, ui_tx) {
        setup.status_message = Some(file_dialog::ALREADY_OPEN.into());
    }
}

/// The dialog that names a show never saved before.
pub(crate) fn first_save_dialog(setup: &SetupTabState) -> rfd::AsyncFileDialog {
    seed_last_open_dir(
        rfd::AsyncFileDialog::new()
            .add_filter("Show files", &["s21show", "json"])
            .set_file_name("show.s21show"),
        setup,
    )
}

/// Setup → Session report…: pick a console session file, then where to write
/// its HTML report ([`pick_report_output`]).
fn start_session_report(
    setup: &mut SetupTabState,
    runtime: &tokio::runtime::Handle,
    ui_tx: &std::sync::mpsc::Sender<UiEvent>,
) {
    let picker = seed_last_open_dir(
        rfd::AsyncFileDialog::new()
            .add_filter("Console sessions", &["session", "ses"])
            .add_filter("All files", &["*"]),
        setup,
    );
    open_file_dialog(
        setup,
        picker,
        file_dialog::Kind::Pick,
        file_dialog::Purpose::ReportSession,
        runtime,
        ui_tx,
    );
}

/// The session is picked: ask where to write its report.
pub(crate) fn pick_report_output(
    setup: &mut SetupTabState,
    session: std::path::PathBuf,
    runtime: &tokio::runtime::Handle,
    ui_tx: &std::sync::mpsc::Sender<UiEvent>,
) {
    let suggested = crate::session::default_report_path(&session);
    let mut saver = rfd::AsyncFileDialog::new().add_filter("HTML", &["html"]);
    if let Some(name) = suggested.file_name() {
        saver = saver.set_file_name(name.to_string_lossy());
    }
    if let Some(dir) = suggested.parent() {
        saver = saver.set_directory(dir);
    }
    open_file_dialog(
        setup,
        saver,
        file_dialog::Kind::Save,
        file_dialog::Purpose::ReportOutput { session },
        runtime,
        ui_tx,
    );
}

/// Build the report off the UI thread and open it in the browser. The outcome
/// comes back as `UiEvent::SessionReportDone`.
pub(crate) fn write_session_report(
    setup: &mut SetupTabState,
    session: std::path::PathBuf,
    out: std::path::PathBuf,
    runtime: &tokio::runtime::Handle,
    ui_tx: &std::sync::mpsc::Sender<UiEvent>,
    ctx: &egui::Context,
) {
    setup.status_message = Some("Writing session report…".into());
    let tx = ui_tx.clone();
    let ctx = ctx.clone();
    runtime.spawn_blocking(move || {
        let result = crate::session::write_report(&session, &out)
            .map(|()| out.display().to_string())
            .map_err(|e| format!("{}: {e}", session.display()));
        if result.is_ok() {
            ctx.open_url(egui::OpenUrl::new_tab(crate::session::file_url(&out)));
        }
        let _ = tx.send(UiEvent::SessionReportDone(result));
        ctx.request_repaint();
    });
}

/// Record the folder a show file was just opened from or saved to so the next
/// Open / Save dialog starts there. Persists immediately via the app
/// preferences (cross-platform path string). No-op when the path has no parent
/// or the folder is already the remembered one, so we don't rewrite the prefs
/// file on every pick within the same directory.
pub(crate) fn remember_last_open_dir(setup: &mut SetupTabState, path: &std::path::Path) {
    let Some(dir) = path.parent() else {
        return;
    };
    if setup.last_open_dir.as_deref() == Some(dir) {
        return;
    }
    setup.last_open_dir = Some(dir.to_path_buf());
    save_app_preferences(setup);
}

// ── Connection diagram layout constants ──
//
// Five framed sections form a W: Console + Server + iPad on top,
// QLab + Monitor offset below into the gaps. The Server is the larger
// central hub; the four satellites are smaller. Phase 5 makes section
// widths adaptive to the window width — Console/iPad/QLab/Monitor scale
// between MIN_W_SAT and MAX_W_SAT, the Server hub between MIN_W_HUB and
// MAX_W_HUB. Above MAX, the extra width spills into larger gaps; below
// MAX, the gaps stay tight and the section widths shrink linearly until
// they hit MIN.
const MIN_W_SAT: f32 = 220.0;
const MAX_W_SAT: f32 = 260.0;
const MIN_W_HUB: f32 = 360.0;
const MAX_W_HUB: f32 = 440.0;
const SECT_GAP: f32 = 6.0;
/// Hard cap on the inter-section gap as a defence-in-depth — keeps things
/// sane even if `available_width` over-reports for some reason. With the
/// Phase-6 frame-padding fix, Phase-8 short Connection-Mode labels (so the
/// Server hub really does fit `MAX_W_HUB`), the gap should fill the window
/// up to this generous cap without pushing iPad past the right edge.
const MAX_GAP: f32 = 400.0;
/// Total horizontal padding consumed by `theme::elevated_frame()`
/// (`inner_margin = 10` per side). The 4 satellite frames each add this
/// to their rendered footprint on top of the inner content `w_sat`.
const SAT_FRAME_PAD: f32 = 20.0;
/// Total horizontal padding consumed by `theme::card_frame()` with
/// `outer_margin = 0` (Server hub: `inner_margin = 12` per side).
const HUB_FRAME_PAD: f32 = 24.0;
/// Per-frame stroke overhead — `Frame::stroke` draws 1 px on each side
/// outside the allocated content rect. egui's `allocate_rect` reserves
/// only `inner_margin + outer_margin`, so stroke effectively pushes the
/// rendered footprint 2 px wider than the math suggests. Counted three
/// times (Console + Server + iPad) when sizing the top row.
const FRAME_STROKE_PAD: f32 = 2.0;
/// Small safety pad for AA / sub-pixel rounding so the iPad section's
/// right edge never quite reaches the Connection card's inner edge.
const LAYOUT_SAFETY: f32 = 4.0;
/// Min height for the three top-row sections (Console / Server / iPad).
/// Trimmed from 480 to 420 to remove visible dead space below the content
/// — Console's max content (4 grid rows + iPad-protocol status + identity
/// grid + 2 wrapped channel-config badge rows) still fits comfortably.
const MIN_TOP_HEIGHT: f32 = 420.0;
/// Min height for the two bottom-row sections (QLab / Monitor).
/// Sized to comfortably exceed both panels' natural content heights so
/// they render at the same height — Monitor (Server↔Mobile/Web row only)
/// would otherwise be much shorter than QLab (IP + 3-row port grid).
const MIN_BOT_HEIGHT: f32 = 180.0;
/// Width of every port-number `TextEdit` in the W-diagram. Chosen wide
/// enough to display 5-digit ports (53000, 8001, 8025, …) plus the
/// 6 px inner margin without truncation. Forced via `ui.add_sized`
/// because egui's `Grid` only honours `desired_width` as a hint and
/// can squeeze columns down to the actual text width otherwise.
const PORT_EDIT_W: f32 = 90.0;
/// Height of every port-number `TextEdit`.
const PORT_EDIT_H: f32 = 26.0;
/// Inner margin for port-number `TextEdit`s — gives the digits a bit
/// of breathing room inside the box.
const PORT_EDIT_MARGIN: egui::Margin = egui::Margin::symmetric(6, 4);

/// Help key for a UI-mode toggle (the Display-Mode row and the first-run popup
/// share these).
fn ui_mode_help(mode: UiMode) -> HelpKey {
    match mode {
        UiMode::Full => HelpKey::UiModeFull,
        UiMode::LiveMusic => HelpKey::UiModeLiveMusic,
        UiMode::Theatre => HelpKey::UiModeTheatre,
    }
}

/// Help key for a connection-mode toggle.
fn conn_mode_help(mode: OperatingMode) -> HelpKey {
    match mode {
        OperatingMode::Mode1 => HelpKey::ConnModeMode1,
        OperatingMode::Mode2 => HelpKey::ConnModeMode2,
        OperatingMode::Mode3 => HelpKey::ConnModeMode3,
    }
}

fn console_family_help(family: crate::model::family::ConsoleFamily) -> HelpKey {
    use crate::model::family::ConsoleFamily as F;
    match family {
        F::SSeries => HelpKey::ConsoleFamilySSeries,
        F::SdRange => HelpKey::ConsoleFamilySdRange,
        F::Quantum => HelpKey::ConsoleFamilyQuantum,
    }
}

/// Render a port-number `TextEdit` with the standard width / height /
/// margin. `enabled` controls interaction (becomes greyed out when
/// `is_connected` is true). Optional `hint` paints placeholder text
/// when the field is empty.
fn port_edit_enabled(
    ui: &mut egui::Ui,
    value: &mut String,
    enabled: bool,
    hint: &str,
    hover: impl Into<egui::WidgetText>,
) -> egui::Response {
    let resp = ui
        .add_enabled_ui(enabled, |ui| {
            let mut edit = egui::TextEdit::singleline(value).margin(PORT_EDIT_MARGIN);
            if !hint.is_empty() {
                edit = edit.hint_text(hint);
            }
            ui.add_sized([PORT_EDIT_W, PORT_EDIT_H], edit)
        })
        .inner;
    resp.on_hover_text(hover)
}

/// Render a port-number `TextEdit` whose visibility is gated by `visible`
/// — used for the Mode-1 iPad rows in the Console satellite which keep
/// their slot but render invisibly so the grid layout doesn't shift.
/// Forces the same width / height / margin as `port_edit_enabled`.
fn port_edit_visible(
    ui: &mut egui::Ui,
    value: &mut String,
    visible: bool,
    enabled: bool,
    hover: impl Into<egui::WidgetText>,
) -> egui::Response {
    let builder = if visible {
        egui::UiBuilder::new()
    } else {
        egui::UiBuilder::new().invisible()
    };
    let resp = ui
        .scope_builder(builder, |ui| {
            ui.add_enabled_ui(visible && enabled, |ui| {
                ui.add_sized(
                    [PORT_EDIT_W, PORT_EDIT_H],
                    egui::TextEdit::singleline(value).margin(PORT_EDIT_MARGIN),
                )
            })
            .inner
        })
        .inner;
    if visible {
        resp.on_hover_text(hover)
    } else {
        resp
    }
}

/// Compute (w_sat, w_hub, inter-section gap) from `available_width`. See the
/// constants block above for the scaling rules.
///
/// `available_width` is the *outer* card-body width that the diagram must fit
/// inside. The 3 top-row frames consume an overhead of inner-margin plus 1 px
/// stroke each side, plus a small AA / rounding pad, on top of the content
/// widths — see `frame_overhead` below.
fn compute_diagram_widths(available_width: f32) -> (f32, f32, f32) {
    let frame_overhead = 2.0 * (SAT_FRAME_PAD + FRAME_STROKE_PAD)
        + (HUB_FRAME_PAD + FRAME_STROKE_PAD)
        + LAYOUT_SAFETY;
    let avail = (available_width - frame_overhead).max(0.0);
    let target = (avail - 2.0 * SECT_GAP).max(0.0);
    let max_total = 2.0 * MAX_W_SAT + MAX_W_HUB;
    let min_total = 2.0 * MIN_W_SAT + MIN_W_HUB;
    if target >= max_total {
        let extra = ((target - max_total) / 2.0).min(MAX_GAP - SECT_GAP);
        (MAX_W_SAT, MAX_W_HUB, SECT_GAP + extra)
    } else if target >= min_total {
        let scale = (target - min_total) / (max_total - min_total);
        (
            MIN_W_SAT + scale * (MAX_W_SAT - MIN_W_SAT),
            MIN_W_HUB + scale * (MAX_W_HUB - MIN_W_HUB),
            SECT_GAP,
        )
    } else {
        (MIN_W_SAT, MIN_W_HUB, SECT_GAP)
    }
}

/// Render a framed peer section with a coloured title row and an optional
/// right-aligned status indicator (dot + colored label).
///
/// `use_card_frame` picks the heavier `card_frame()` for the Server hub;
/// the satellites use the lighter `elevated_frame()`.
/// `min_height` keeps the section box at a constant height across modes
/// so the bottom row stays anchored.
fn peer_section(
    ui: &mut egui::Ui,
    title: &str,
    title_color: egui::Color32,
    width: f32,
    min_height: f32,
    use_card_frame: bool,
    header_status: Option<(egui::Color32, &str)>,
    body: impl FnOnce(&mut egui::Ui),
) {
    // The Server hub uses the heavier `card_frame` for visual prominence,
    // but its default outer_margin (4 px symmetric) would push it out of
    // line with the elevated_frame satellites in the W-row. Force zero
    // outer_margin so all five sections sit flush in the horizontal flow.
    let frame = if use_card_frame {
        theme::card_frame().outer_margin(egui::Margin::ZERO)
    } else {
        theme::elevated_frame()
    };
    frame.show(ui, |ui| {
        // Force a vertical layout — when a section sits inside a parent
        // horizontal layout (the W-diagram rows), the frame's inner UI
        // inherits that direction and lays the title, IP field, grid all
        // out side-by-side, blowing the section's width budget.
        ui.vertical(|ui| {
            ui.set_min_width(width);
            ui.set_max_width(width);
            ui.set_min_height(min_height);
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(title)
                        .strong()
                        .color(title_color)
                        .size(theme::FONT_SIZE_BODY),
                );
                if let Some((color, text)) = header_status {
                    let avail = ui.available_size();
                    ui.allocate_ui_with_layout(
                        avail,
                        egui::Layout::right_to_left(egui::Align::Center),
                        |ui| {
                            ui.colored_label(color, egui::RichText::new(text).small());
                            theme::status_dot(ui, color);
                        },
                    );
                }
            });
            ui.add_space(4.0);
            body(ui);
        });
    });
}

/// Width of each button of the Cueing system toggle (QLab | Go.dot).
const CUEING_BTN_W: f32 = 72.0;

/// The Go.dot half of the Cueing system card: where Go.dot listens, and the
/// trigger port its answers come back to. Mirrors the QLab half's layout.
fn draw_godot_fields(ui: &mut egui::Ui, setup: &mut SetupTabState, w_sat: f32, is_connected: bool) {
    ui.horizontal(|ui| {
        theme::row_label(ui, "IP:", theme::label_color());
        ui.add_space(6.0);
        theme::padded_text_edit_sized(
            ui,
            &mut setup.godot_ip,
            w_sat - 100.0,
            theme::ROW_H,
            !is_connected,
            "127.0.0.1",
        )
        .on_hover_text(help(HelpKey::SetupGodotHost));
    });
    ui.add_space(6.0);

    egui::Grid::new("godot_flow_grid")
        .num_columns(3)
        .spacing([6.0, 6.0])
        .show(ui, |ui| {
            ui.label("");
            ui.label("");
            ui.label(
                egui::RichText::new("Server")
                    .strong()
                    .color(theme::ACCENT_GREEN),
            );
            ui.end_row();

            // Go.dot listen (godot_port) ← Server Tx
            port_edit_enabled(
                ui,
                &mut setup.godot_port,
                !is_connected,
                "8010",
                help(HelpKey::SetupGodotPort),
            );
            ui.label(egui::RichText::new("◀").color(theme::label_weak()));
            ui.label(egui::RichText::new("Tx").color(theme::label_weak()));
            ui.end_row();

            // Go.dot Tx → Server listen (trigger_port)
            ui.label(egui::RichText::new("Tx").color(theme::label_weak()));
            ui.label(egui::RichText::new("▶").color(theme::label_weak()));
            port_edit_enabled(
                ui,
                &mut setup.trigger_port,
                !is_connected,
                "",
                help(HelpKey::SetupTriggerPort),
            );
            ui.end_row();
        });

    ui.add_space(8.0);
    ui.label(
        egui::RichText::new(
            "Answers arrive on the trigger port; the menu is served on the web port.",
        )
        .small()
        .color(theme::label_weak()),
    );
}

/// Draw the Setup tab.
#[allow(clippy::too_many_arguments)]
pub fn draw_setup_tab(
    ui: &mut egui::Ui,
    setup: &mut SetupTabState,
    state: &Arc<RwLock<ConsoleState>>,
    cue_manager: &Arc<RwLock<CueManager>>,
    macro_manager: &Arc<RwLock<MacroManager>>,
    monitor_manager: &Arc<RwLock<MonitorManager>>,
    palette_manager: &Arc<RwLock<PaletteManager>>,
    gang_manager: &Arc<RwLock<GangManager>>,
    pan_link_bindings: &Arc<RwLock<PanLinkBindings>>,
    stream_deck_config: &Arc<RwLock<crate::model::streamdeck::StreamDeckConfig>>,
    sidecar_config: &Arc<RwLock<crate::model::sidecar::SidecarConfig>>,
    offline_mode: &Arc<AtomicBool>,
    auto_update_on_recall: &Arc<AtomicBool>,
    sync_direction: &SharedSyncDirection,
    console_recall: &ConsoleRecallConfig,
    parameter_safe: &SharedParameterSafe,
    dirty_tracker: &Arc<RwLock<DirtyTracker>>,
    last_received: &Arc<RwLock<Option<crate::model::parameter::ParameterAddress>>>,
    pending_engines: &Arc<std::sync::Mutex<Option<crate::ui::PendingEngines>>>,
    trigger_dispatcher: &Arc<crate::console::trigger_dispatcher::TriggerDispatcher>,
    midi_engine: &Arc<crate::console::midi_engine::MidiEngine>,
    connected: &Arc<AtomicBool>,
    cancel_token: &mut Option<CancellationToken>,
    osc_log: &OscLog,
    send_pace_us: &Arc<std::sync::atomic::AtomicU64>,
    progress: &ProgressBars,
    runtime: &tokio::runtime::Handle,
    ui_tx: &std::sync::mpsc::Sender<UiEvent>,
    egui_ctx: &Arc<std::sync::OnceLock<egui::Context>>,
) {
    let is_connected = connected.load(Ordering::Relaxed);

    // Auto-load on startup: a CLI positional show-file (or a file
    // opened via OS association) is queued in `pending_initial_load`
    // and drained on the first Setup-tab draw. Loading is async; the
    // helper spawns a task and reports progress via `ui_tx`, so this
    // returns immediately and the rest of the frame proceeds normally.
    if let Some(path) = setup.pending_initial_load.take() {
        let save_path = path.display().to_string();
        load_show_file(
            state,
            cue_manager,
            macro_manager,
            monitor_manager,
            palette_manager,
            gang_manager,
            pan_link_bindings,
            stream_deck_config,
            sidecar_config,
            parameter_safe,
            connected,
            path,
            save_path,
            runtime,
            ui_tx,
        );
    }

    // First-run popup — shown once per machine until the operator picks a mode.
    if setup.show_first_run_popup {
        draw_first_run_popup(ui, setup);
    }

    // Reserve a fixed strip at the bottom of the tab for the "Advanced…"
    // footer button so it stays anchored regardless of scroll position.
    // The body is the existing ScrollArea, sized to (avail - footer_h).
    // The strip is taller than the 28 px button (+4 px lead) on purpose so the
    // button floats clear of the window's bottom edge rather than sitting flush.
    let avail_h = ui.available_height();
    let footer_h: f32 = 48.0;
    let body_h = (avail_h - footer_h - 6.0).max(120.0);

    // Minimum width at which the connection diagram still renders without
    // clipping (frame overhead + 2 satellites + hub at MIN width, tight gaps,
    // card margins). Below this the body scrolls horizontally instead of
    // clipping the iPad section.
    const SETUP_MIN_BODY_W: f32 = 920.0;
    let view_w = ui.available_width();
    ui.allocate_ui(egui::vec2(view_w, body_h), |ui| {
    egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
        // Bound the content width to the viewport — egui reports available_width
        // as INFINITY inside a horizontal ScrollArea, which would blow up the
        // available_width-based diagram layout — but never below the diagram's
        // minimum, so a narrow window scrolls rather than clipping.
        let content_w = view_w.max(SETUP_MIN_BODY_W);
        ui.set_min_width(content_w);
        ui.set_max_width(content_w);
        // ── Connection card (W-diagram: hub + 4 satellites) ──
        // Phase 2: the Server hub absorbs Display Mode + Connection Mode +
        // Show File controls; the Console satellite absorbs Channel Config
        // and the console identity readout. The right-column cards
        // (Show File, Console) are gone.
        theme::card_frame().show(ui, |ui| {
            // ── Top strip: heading + Connect/Disconnect + global status ──
            // The heading replaces the previous `theme::section_heading()` call
            // so the Connect button lives at the top of the card next to the
            // status, instead of below the diagram.
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("Connection")
                        .size(theme::FONT_SIZE_SECTION)
                        .strong()
                        .color(theme::label_color()),
                );
                let avail = ui.available_size();
                ui.allocate_ui_with_layout(
                    avail,
                    egui::Layout::right_to_left(egui::Align::Center),
                    |ui| {
                        // Status label/dot is intentionally NOT shown here —
                        // the outer app header already shows global connected
                        // state, and the Console / iPad satellite headers show
                        // per-peer state. Duplicating it next to the button
                        // adds noise without information.
                        if !is_connected {
                            // Sized to fit "Disconnect" so the button
                            // doesn't change width across the connect /
                            // disconnect transition — keeps the right-
                            // aligned controls anchored.
                            if theme::long_press_button(
                                ui,
                                "Connect",
                                theme::ACCENT_GREEN,
                                egui::Vec2::new(120.0, 32.0),
                                true,
                                theme::LONG_PRESS_DURATION_MS,
                            ) {
                                start_connection(
                                    setup, state, cue_manager, macro_manager, monitor_manager,
                                    palette_manager, gang_manager, pan_link_bindings, offline_mode,
                                    auto_update_on_recall, sync_direction, parameter_safe, dirty_tracker,
                                    last_received,
                                    pending_engines,
                                    trigger_dispatcher,
                                    connected, cancel_token, osc_log,
                                    send_pace_us,
                                    progress,
                                    runtime, ui_tx, egui_ctx,
                                );
                            }
                        } else if theme::long_press_button(
                            ui,
                            "Disconnect",
                            theme::ACCENT_RED,
                            egui::Vec2::new(120.0, 32.0),
                            true,
                            theme::LONG_PRESS_DURATION_MS,
                        ) {
                            do_disconnect(connected, cancel_token, ui_tx);
                        }
                    },
                );
            });
            ui.add_space(2.0);
            // Match the underline emitted by `theme::section_heading()` so this
            // hand-rolled strip looks consistent with section headings elsewhere.
            let strip_w = ui.available_width();
            let (rect, _) = ui.allocate_exact_size(egui::Vec2::new(strip_w, 1.0), egui::Sense::hover());
            ui.painter().rect_filled(rect, 0.0, theme::border_subtle());
            ui.add_space(6.0);

            // Both are S-series concepts. A Pad-only family carries everything
            // over its single Pad link, drawn as the console satellite — and it
            // keeps whatever mode was last selected for an S21, so without this
            // gate a Quantum session left in Mode 3 would paint a second,
            // permanently disconnected "iPad" link that never had a job to do.
            let family_uses_gp = crate::model::family::ConnectionScheme::resolve(
                setup.console_family,
                setup.operating_mode,
            )
            .uses_gp();
            let uses_ipad = family_uses_gp && setup.operating_mode.uses_ipad_protocol();
            let is_proxy = family_uses_gp && setup.operating_mode == OperatingMode::Mode3;

            let console_status = {
                // Non-blocking read so the Setup tab never freezes on the
                // state lock during a heavy inbound dump.
                let health = state
                    .try_read()
                    .map(|s| s.health)
                    .unwrap_or(ConnectionHealth::Connecting);
                Some(theme::console_status(is_connected, health))
            };
            let ipad_status = if is_proxy {
                Some(if setup.ipad_connected {
                    (theme::COLOR_CONNECTED, "Connected")
                } else {
                    (theme::COLOR_DISCONNECTED, "Not connected")
                })
            } else {
                None
            };

            // ── Top row: Console (small) | Server (large hub) | iPad (small) ──
            // Section widths and inter-section gap come from `compute_diagram_widths`
            // (see helper above) so the diagram fits any window width: shrink
            // section widths down to MIN when squeezed, grow gaps when there's
            // extra space.
            //
            // Trim one Connection-card inner padding off the width fed to the
            // gap solver. The laid-out row (panels + gaps) was edging the
            // surrounding card_frame wider than its slot — egui grows a frame to
            // fit content that exceeds its content rect — which raised a
            // horizontal scrollbar. `HUB_FRAME_PAD` is exactly the Connection
            // card's own inner_margin (12 px per side), so reserving it here
            // keeps the row inside the card. Tune this term if a right-edge gap
            // appears (too much) or the scrollbar persists (too little).
            let diagram_w = (ui.available_width() - HUB_FRAME_PAD).max(0.0);
            let (w_sat, w_hub, gap) = compute_diagram_widths(diagram_w);

            ui.horizontal(|ui| {
                // Zero the inter-item spacing so the row's total horizontal
                // footprint is exactly `2*w_sat + w_hub + 2*gap` (matching
                // what `compute_diagram_widths` solved for). Default
                // `item_spacing.x = 10` would otherwise insert 40 px of
                // unaccounted space between siblings, pushing the iPad
                // satellite past the right edge of the card.
                ui.spacing_mut().item_spacing.x = 0.0;
                // Console (S21) satellite — top-left
                peer_section(ui, "Console (S21)", theme::ACCENT_BLUE, w_sat, MIN_TOP_HEIGHT, false, console_status, |ui| {
                    ui.horizontal(|ui| {
                        theme::row_label(ui, "IP:", theme::label_color());
                        ui.add_space(6.0);
                        let mismatch = console_ip_mismatch(setup);
                        let show_warn_icon = mismatch && !setup.console_ip_warning_dismissed;
                        // Reserve 24 px on the right of the edit for the
                        // warning icon button. Keeping it constant avoids
                        // the edit width jumping when the warning appears
                        // or is dismissed.
                        let edit_w = w_sat - 100.0 - 24.0;
                        let resp = theme::padded_text_edit_sized(
                            ui,
                            &mut setup.console_ip,
                            edit_w,
                            theme::ROW_H,
                            !is_connected,
                            "",
                        )
                        .on_hover_text(help(HelpKey::SetupConsoleIp));
                        if resp.changed() {
                            // Operator edited the IP — let the warning
                            // re-evaluate against the new value.
                            setup.console_ip_warning_dismissed = false;
                        }
                        if show_warn_icon {
                            let warn_btn = egui::Button::new(
                                egui::RichText::new("⚠")
                                    .color(theme::ACCENT_RED)
                                    .strong(),
                            )
                            .frame(false)
                            .min_size(egui::Vec2::new(20.0, 20.0));
                            if ui
                                .add(warn_btn)
                                .on_hover_text(help(HelpKey::SetupConsoleIpWarning))
                                .clicked()
                            {
                                setup.console_ip_warning_dismissed = true;
                            }
                        }
                    });
                    ui.add_space(6.0);

                    egui::Grid::new("console_flow_grid")
                        .num_columns(3)
                        .spacing([6.0, 6.0])
                        .show(ui, |ui| {
                            ui.label(egui::RichText::new("S21").strong().color(theme::ACCENT_BLUE));
                            ui.label("");
                            ui.label(egui::RichText::new("Server").strong().color(theme::ACCENT_GREEN));
                            ui.end_row();

                            // GP OSC port pair (always active, every mode).
                            ui.label(
                                egui::RichText::new("GP OSC")
                                    .small()
                                    .color(theme::label_weak()),
                            );
                            ui.label("");
                            ui.label("");
                            ui.end_row();

                            port_edit_enabled(
                                ui,
                                &mut setup.console_port,
                                !is_connected,
                                "",
                                help(HelpKey::SetupConsolePort),
                            );
                            ui.label(egui::RichText::new("◀").color(theme::label_weak()));
                            ui.label(egui::RichText::new("Tx").color(theme::label_weak()));
                            ui.end_row();

                            ui.label(egui::RichText::new("Tx").color(theme::label_weak()));
                            ui.label(egui::RichText::new("▶").color(theme::label_weak()));
                            port_edit_enabled(
                                ui,
                                &mut setup.local_port,
                                !is_connected,
                                "",
                                help(HelpKey::SetupLocalPort),
                            );
                            ui.end_row();

                            // iPad rows are always rendered so the grid emits
                            // the same height in every Connection Mode; in
                            // Mode 1 they're invisible (and thus disabled, by
                            // egui semantics) so identity + channel config
                            // below stay at a fixed Y-coordinate.
                            //
                            // iPad-protocol port pair caption — only active in
                            // Modes 2/3 (Direct iPad / Proxy), so it's hidden
                            // in Mode 1 along with the rows it heads.
                            ui.add_visible(
                                uses_ipad,
                                egui::Label::new(
                                    egui::RichText::new("iPad protocol")
                                        .small()
                                        .color(theme::ACCENT_ORANGE),
                                ),
                            );
                            ui.label("");
                            ui.label("");
                            ui.end_row();

                            port_edit_visible(
                                ui,
                                &mut setup.ipad_console_port,
                                uses_ipad,
                                !is_connected,
                                help(HelpKey::SetupIpadConsolePort),
                            );
                            ui.add_visible(
                                uses_ipad,
                                egui::Label::new(egui::RichText::new("◀").color(theme::label_weak())),
                            );
                            ui.add_visible(
                                uses_ipad,
                                egui::Label::new(egui::RichText::new("Tx").color(theme::label_weak())),
                            );
                            ui.end_row();

                            ui.add_visible(
                                uses_ipad,
                                egui::Label::new(egui::RichText::new("Tx").color(theme::label_weak())),
                            );
                            ui.add_visible(
                                uses_ipad,
                                egui::Label::new(egui::RichText::new("▶").color(theme::label_weak())),
                            );
                            port_edit_visible(
                                ui,
                                &mut setup.ipad_local_port,
                                uses_ipad,
                                !is_connected,
                                help(HelpKey::SetupIpadLocalPort),
                            );
                            ui.end_row();
                        });

                    // Always render a status row so its height matches across
                    // all three Connection Modes. Mode 2 shows the actual iPad
                    // protocol status; Modes 1 and 3 use a transparent
                    // placeholder of the exact same allocation pattern, so the
                    // identity grid + channel-config badges below stay at a
                    // fixed Y-coordinate.
                    ui.horizontal(|ui| {
                        let (color, text) = if uses_ipad && !is_proxy {
                            if setup.ipad_connected {
                                (theme::COLOR_CONNECTED, "iPad protocol connected")
                            } else if is_connected && setup.ipad_silent {
                                (theme::TEXT_WARNING, "iPad port not answering")
                            } else if is_connected {
                                (theme::TEXT_WARNING, "iPad protocol connecting…")
                            } else {
                                (theme::COLOR_DISCONNECTED, "iPad protocol disconnected")
                            }
                        } else {
                            (egui::Color32::TRANSPARENT, "iPad protocol")
                        };
                        theme::status_dot(ui, color);
                        ui.colored_label(color, text);
                    });

                    // ── Console identity + channel configuration ──
                    if let Ok(st) = state.try_read() {
                        let cfg = &st.config;
                        ui.add_space(8.0);
                        ui.separator();
                        ui.add_space(4.0);

                        if !cfg.console_name.is_empty() || !cfg.console_serial.is_empty() {
                            egui::Grid::new("console_identity_grid")
                                .num_columns(2)
                                .spacing([8.0, 2.0])
                                .show(ui, |ui| {
                                    if !cfg.console_name.is_empty() {
                                        ui.label(egui::RichText::new("Console:").color(theme::label_weak()).small());
                                        ui.label(egui::RichText::new(&cfg.console_name).strong().small());
                                        ui.end_row();
                                    }
                                    if !cfg.console_serial.is_empty() {
                                        ui.label(egui::RichText::new("Serial:").color(theme::label_weak()).small());
                                        ui.label(egui::RichText::new(&cfg.console_serial).small());
                                        ui.end_row();
                                    }
                                    if let Some(ref session) = cfg.session_filename {
                                        ui.label(egui::RichText::new("Session:").color(theme::label_weak()).small());
                                        ui.label(egui::RichText::new(session).small());
                                        ui.end_row();
                                    }
                                });
                            ui.add_space(6.0);
                        }

                        ui.label(egui::RichText::new("Channel Configuration").color(theme::label_weak()).small());
                        ui.add_space(2.0);
                        // 5 channel-count pills sized to fit 3 per row
                        // with the panel's item_spacing as the gutter,
                        // then a Params pill on its own right-justified
                        // row at half the panel width (room for 5-digit
                        // values up to ~12000).
                        let panel_w = ui.available_width();
                        let item_spacing = ui.spacing().item_spacing.x;
                        let badge_w = ((panel_w - 2.0 * item_spacing) / 3.0).max(40.0);
                        let badges = [
                            (format!("Inputs: {}", cfg.input_channel_count), theme::CH_INPUT),
                            (format!("Aux: {}", cfg.aux_output_count), theme::CH_AUX),
                            (format!("Groups: {}", cfg.group_output_count), theme::CH_GROUP),
                            (format!("Matrix: {}", cfg.matrix_output_count), theme::CH_MATRIX),
                            (format!("CGs: {}", cfg.control_group_count), theme::CH_CG),
                        ];
                        for chunk in badges.chunks(3) {
                            ui.horizontal(|ui| {
                                for (text, color) in chunk {
                                    theme::colored_badge_sized(ui, text, *color, badge_w);
                                }
                            });
                            ui.add_space(2.0);
                        }
                        // Params on its own row, right-justified.
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            theme::colored_badge_sized(
                                ui,
                                &format!("Params: {}", st.parameter_count()),
                                theme::ACCENT_BLUE,
                                panel_w * 0.5,
                            );
                        });
                    }
                });

                ui.add_space(gap);

                // Server (This Computer) — central hub
                peer_section(ui, "This Computer", theme::ACCENT_GREEN, w_hub, MIN_TOP_HEIGHT, true, None, |ui| {
                    // Unified button padding for the whole panel —
                    // keeps every action row (Display / Connection
                    // Mode toggles, Parameter coverage…, Open…, Save /
                    // Save As… / New) at the same rendered height by
                    // ensuring no button's natural size (text + 2 *
                    // padding.y) exceeds the shared 28 px min_size, so the
                    // forced 28 px wins and every button lines up with the
                    // 28 px row labels. The vertical padding is small so this
                    // holds for the light theme's heavier (taller) font too —
                    // the visible inner padding still comes from centring the
                    // text in the 28 px button, not from this value.
                    ui.spacing_mut().button_padding = egui::Vec2::new(10.0, 2.0);
                    // Each main labeled row is its own 2-column grid that shares
                    // a fixed `LABEL_COL_W`, so labels line up across sections
                    // and widgets all start at the same X. Sub-rows
                    // (continuation lines under a label) render *outside* the
                    // grid with a matching `add_space` indent — avoids the
                    // "missing label" look of empty col-0 cells and gives the
                    // sub-row content the full hub width to grow into.
                    // Wide enough for the longest label ("Connection Mode:") in
                    // the light theme's heavier font — otherwise that one grid's
                    // column outgrows the others and its button group shifts
                    // right, breaking the cross-row left alignment.
                    const LABEL_COL_W: f32 = 156.0;
                    const GRID_SPACING_X: f32 = 14.0;
                    let subrow_indent = LABEL_COL_W + GRID_SPACING_X;
                    let server_grid = |id: &'static str| {
                        egui::Grid::new(id)
                            .num_columns(2)
                            .spacing([GRID_SPACING_X, 8.0])
                            .min_col_width(LABEL_COL_W)
                    };
                    // Single shared button width used by every button
                    // row in this panel: Display-Mode toggles, Network
                    // combo, Connection-Mode toggles, Parameter coverage,
                    // Open…, Save / Save As… / New. With 3 buttons +
                    // 2 gaps spanning (w_hub − subrow_indent), every
                    // row reaches the same right edge — visually
                    // regular at every window size.
                    let item_spacing_x = ui.spacing().item_spacing.x;
                    let action_btn_w = ((w_hub - subrow_indent - 2.0 * item_spacing_x) / 3.0)
                        .max(50.0);
                    let action_row_w = 3.0 * action_btn_w + 2.0 * item_spacing_x;

                    // ── Display Mode ──
                    server_grid("server_display_grid").show(ui, |ui| {
                        theme::row_label(ui, "Display Mode:", theme::label_color());
                        ui.horizontal(|ui| {
                            // All 3 toggles share `action_btn_w` so the
                            // row spans `action_row_w` — same width as
                            // every other button row in this panel.
                            // button_padding is set panel-wide above.
                            for mode in UiMode::ALL {
                                let is_active = setup.ui_mode == mode;
                                let fill = if is_active { theme::ACCENT_BLUE } else { theme::btn_neutral() };
                                let text_color = if is_active { theme::TEXT_PRIMARY } else { theme::neutral_inactive_text() };
                                let btn = egui::Button::new(
                                    egui::RichText::new(mode.label()).color(text_color),
                                )
                                .fill(fill)
                                .corner_radius(4.0)
                                .min_size(egui::Vec2::new(action_btn_w, 28.0));
                                if ui
                                    .add_sized([action_btn_w, 28.0], btn)
                                    .on_hover_text(help(ui_mode_help(mode)))
                                    .clicked()
                                    && setup.ui_mode != mode
                                {
                                    setup.ui_mode = mode;
                                    save_app_preferences(setup);
                                }
                            }
                        });
                        ui.end_row();
                    });

                    // (Diagnostics toggle moved to Setup → Advanced…)
                    ui.add_space(8.0);
                    ui.separator();
                    ui.add_space(6.0);

                    // ── Network + bind-IP read-out ──
                    server_grid("server_network_grid").show(ui, |ui| {
                        theme::row_label(ui, "Network:", theme::label_color());
                        ui.add_enabled_ui(!is_connected, |ui| {
                            let interfaces = net_interfaces::list_interfaces();
                            let current_label = if setup.local_ip.is_empty() {
                                "All interfaces (0.0.0.0)".to_string()
                            } else {
                                interfaces
                                    .iter()
                                    .find(|i| i.ip.to_string() == setup.local_ip)
                                    .map(|i| i.label())
                                    .unwrap_or_else(|| setup.local_ip.clone())
                            };
                            theme::row_combo(ui, 0, |ui| {
                            let nic = egui::ComboBox::from_id_salt("nic_select")
                                .selected_text(&current_label)
                                .width(action_row_w)
                                .show_ui(ui, |ui| {
                                    if ui
                                        .selectable_label(
                                            setup.local_ip.is_empty(),
                                            "All interfaces (0.0.0.0)",
                                        )
                                        .clicked()
                                    {
                                        setup.local_ip.clear();
                                        setup.interface_name = None;
                                        // Selection changed — let the
                                        // mismatch warning re-evaluate.
                                        setup.console_ip_warning_dismissed = false;
                                    }
                                    for iface in &interfaces {
                                        let label = iface.label();
                                        let selected = setup.local_ip == iface.ip.to_string();
                                        if ui.selectable_label(selected, &label).clicked() {
                                            setup.local_ip = iface.ip.to_string();
                                            setup.interface_name = Some(iface.name.clone());
                                            // If the operator hasn't
                                            // customised the console IP
                                            // yet, rewrite the first
                                            // three octets to match
                                            // the chosen NIC.
                                            if setup.console_ip == DEFAULT_CONSOLE_IP {
                                                setup.console_ip = align_first_three_octets(
                                                    &setup.console_ip,
                                                    &setup.local_ip,
                                                );
                                            }
                                            setup.console_ip_warning_dismissed = false;
                                        }
                                    }
                                });
                            nic.response.on_hover_text(help(HelpKey::SetupNetwork));
                            });
                        });
                        ui.end_row();
                    });

                    ui.add_space(8.0);
                    ui.separator();
                    ui.add_space(6.0);

                    // ── Console Family ──
                    // Sits above Connection Mode because it subsumes it: on a
                    // Pad-only family the mode selector has no effect (see
                    // `ConnectionScheme::resolve`).
                    server_grid("server_family_grid").show(ui, |ui| {
                        theme::row_label(ui, "Console Family:", theme::label_color());
                        ui.horizontal(|ui| {
                            for family in crate::model::family::ConsoleFamily::ALL {
                                let is_active = setup.console_family == family;
                                let fill = if is_active { theme::ACCENT_BLUE } else { theme::btn_neutral() };
                                let text_color = if is_active { theme::TEXT_PRIMARY } else { theme::neutral_inactive_text() };
                                let btn = egui::Button::new(
                                    egui::RichText::new(family.label()).color(text_color),
                                )
                                .fill(fill)
                                .corner_radius(4.0)
                                .min_size(egui::Vec2::new(action_btn_w, 28.0));
                                if ui
                                    .add_enabled_ui(!is_connected, |ui| {
                                        ui.add_sized([action_btn_w, 28.0], btn)
                                    })
                                    .inner
                                    .on_hover_text(help(console_family_help(family)))
                                    .on_disabled_hover_text(help(HelpKey::ConnModeDisabled))
                                    .clicked()
                                    && setup.console_family != family
                                {
                                    // Re-stock the port pair for the incoming
                                    // family, but only where the operator has
                                    // left the outgoing family's stock value.
                                    let (prev_console, prev_local) =
                                        family_stock_ports(setup.console_family);
                                    let (next_console, next_local) = family_stock_ports(family);
                                    if setup.console_port == prev_console {
                                        setup.console_port = next_console;
                                    }
                                    if setup.local_port == prev_local {
                                        setup.local_port = next_local;
                                    }
                                    setup.console_family = family;
                                    save_app_preferences(setup);
                                    // Push into the live config so family-gated
                                    // UI updates without waiting for a connect.
                                    let st = state.clone();
                                    runtime.spawn(async move {
                                        st.write().await.config.family = family;
                                    });
                                }
                            }
                        });
                        ui.end_row();
                    });
                    ui.add_space(4.0);

                    // ── Connection Mode ──
                    // The mode is an S-series concept: a Pad-only family always
                    // resolves to one Pad link whatever is selected here, so grey
                    // the row out rather than let it look like it chose something.
                    let mode_applies = crate::model::family::ConnectionScheme::resolve(
                        setup.console_family,
                        setup.operating_mode,
                    )
                    .uses_gp();
                    server_grid("server_conn_grid").show(ui, |ui| {
                        theme::row_label(ui, "Connection Mode:", theme::label_color());
                        ui.horizontal(|ui| {
                            // button_padding is set panel-wide above.
                            for mode in [OperatingMode::Mode1, OperatingMode::Mode2, OperatingMode::Mode3] {
                                let is_active = setup.operating_mode == mode;
                                let fill = if is_active { theme::ACCENT_BLUE } else { theme::btn_neutral() };
                                let text_color = if is_active { theme::TEXT_PRIMARY } else { theme::neutral_inactive_text() };
                                let btn = egui::Button::new(
                                    egui::RichText::new(mode.short_label()).color(text_color),
                                )
                                .fill(fill)
                                .corner_radius(4.0)
                                .min_size(egui::Vec2::new(action_btn_w, 28.0));
                                if ui
                                    .add_enabled_ui(!is_connected && mode_applies, |ui| {
                                        ui.add_sized([action_btn_w, 28.0], btn)
                                    })
                                    .inner
                                    .on_hover_text(help(conn_mode_help(mode)))
                                    .on_disabled_hover_text(help(if mode_applies {
                                        HelpKey::ConnModeDisabled
                                    } else {
                                        HelpKey::ConnModePadFamily
                                    }))
                                    .clicked()
                                {
                                    setup.operating_mode = mode;
                                }
                            }
                        });
                        ui.end_row();
                    });
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.add_space(subrow_indent);
                        // Parameter coverage spans the full action row
                        // width — keeps the central panel's button
                        // grid edges aligned even though this is one
                        // button instead of three.
                        if ui
                            .add(theme::action_button(
                                "Parameter coverage…",
                                theme::btn_neutral(),
                                egui::Vec2::new(action_row_w, 28.0),
                            ))
                            .on_hover_text(help(HelpKey::SetupCoverage))
                            .clicked()
                        {
                            setup.show_coverage_popup = true;
                        }
                    });

                    ui.add_space(8.0);
                    ui.separator();
                    ui.add_space(6.0);

                    // ── Show File ──
                    // Set by either the "Open…" button or a click on the empty
                    // file field; the actual (blocking, native) file dialog runs
                    // once after the grid closes so the borrow of `setup` inside
                    // the grid closure stays simple.
                    let mut open_show_dialog = false;
                    server_grid("server_show_file_grid").show(ui, |ui| {
                        theme::row_label(ui, "Show file:", theme::label_color());
                        ui.horizontal(|ui| {
                            // Display only the filename with a leading
                            // "…/" so a long path doesn't blow out the
                            // panel. The full path stays in
                            // `setup.show_file_path` (source of truth);
                            // we render a non-interactive TextEdit so
                            // the look matches an editable field, with
                            // the full path on hover.
                            let mut display = truncate_show_path(&setup.show_file_path);
                            let is_empty = setup.show_file_path.is_empty();
                            // Field + Open span the same `action_row_w`
                            // as the Save / Save As… / New row below,
                            // so the grid lines up: edit + gap + Open
                            // = 3*action_btn_w + 2*gaps  →
                            // edit = 2*action_btn_w + 1*gap.
                            let edit_w = 2.0 * action_btn_w + item_spacing_x;
                            // Match the action-button height (28 px)
                            // used by Open… / Save / Save As… / New
                            // so the entire show-file area shares one
                            // baseline. The default TEXT_EDIT_HEIGHT
                            // of 26 px would leave the field 2 px
                            // shorter than the buttons next to it.
                            let row_h = 28.0;
                            let mut field = egui::TextEdit::singleline(&mut display)
                                .margin(theme::TEXT_EDIT_MARGIN)
                                .interactive(false);
                            // With no show loaded, hint that the field itself is
                            // a shortcut to the picker (see the click sense below).
                            if is_empty {
                                field = field.hint_text("Click to open a show file…");
                            }
                            let resp = ui.add_sized([edit_w, row_h], field);
                            if is_empty {
                                // The field is non-interactive (display-only), so
                                // its own response never reports clicks. Overlay
                                // a click sense on the same rect so tapping the
                                // empty field opens the picker — same action as
                                // the Open… button next to it.
                                let click = ui.interact(
                                    resp.rect,
                                    resp.id.with("open_on_click"),
                                    egui::Sense::click(),
                                );
                                if click.hovered() {
                                    ui.ctx()
                                        .set_cursor_icon(egui::CursorIcon::PointingHand);
                                }
                                if click.clicked() {
                                    open_show_dialog = true;
                                }
                                click.on_hover_text(help(HelpKey::SetupOpenShow));
                            } else {
                                resp.on_hover_text(setup.show_file_path.clone());
                            }
                            // Open button — inherits the panel-level
                            // button_padding so it lands at the same
                            // 28 px height as every other action row.
                            if ui
                                .add(theme::action_button(
                                    "Open…",
                                    theme::ACCENT_GREEN,
                                    egui::Vec2::new(action_btn_w, 28.0),
                                ))
                                .on_hover_text(help(HelpKey::SetupOpenShow))
                                .clicked()
                            {
                                open_show_dialog = true;
                            }
                        });
                        ui.end_row();
                    });
                    if open_show_dialog {
                        let dlg = seed_last_open_dir(
                            rfd::AsyncFileDialog::new()
                                .add_filter("Show files", &["s21show", "json"])
                                .add_filter("All files", &["*"]),
                            setup,
                        );
                        open_file_dialog(
                            setup, dlg, file_dialog::Kind::Pick,
                            file_dialog::Purpose::OpenShow, runtime, ui_tx,
                        );
                    }
                    ui.add_space(4.0);
                    // 3 buttons (Save / Save As… / New) reusing the
                    // shared `action_btn_w` so the row mirrors every
                    // other button row in this panel. Load was
                    // dropped — Open… picks AND loads in one step.
                    ui.horizontal(|ui| {
                        ui.add_space(subrow_indent);
                        let save_hover = format!(
                            "{}\n\n{}",
                            help(HelpKey::SetupSaveShow),
                            help(HelpKey::LongPressConfirm)
                                .replace("{ms}", &theme::LONG_PRESS_DURATION_MS.to_string()),
                        );
                        if theme::long_press_button_hover(
                            ui,
                            "Save",
                            theme::ACCENT_RED,
                            egui::Vec2::new(action_btn_w, 28.0),
                            true,
                            theme::LONG_PRESS_DURATION_MS,
                            save_hover,
                        ) {
                            let mut target = setup.show_file_path.clone();
                            if target.is_empty() {
                                let dlg = first_save_dialog(setup);
                                open_file_dialog(
                                    setup, dlg, file_dialog::Kind::Save,
                                    file_dialog::Purpose::SaveShow {
                                        show: super::show_switch::current_show(),
                                    },
                                    runtime, ui_tx,
                                );
                            } else {
                                ensure_show_file_extension(&mut target);
                                save_show_file(
                                    setup, target, state, cue_manager, macro_manager, monitor_manager,
                                    palette_manager, gang_manager, pan_link_bindings,
                                    stream_deck_config, sidecar_config,
                                    auto_update_on_recall.load(Ordering::Relaxed),
                                    sync_direction.get(),
                                    console_recall.clone(),
                                    (*parameter_safe.get()).clone(),
                                    runtime, ui_tx,
                                );
                            }
                        }

                        let save_as_btn = theme::action_button(
                            "Save As…",
                            theme::ACCENT_RED,
                            egui::Vec2::new(action_btn_w, 28.0),
                        );
                        if ui
                            .add(save_as_btn)
                            .on_hover_text(help(HelpKey::SetupSaveShowAs))
                            .clicked()
                        {
                            // Pre-seed the dialog with the current path's
                            // directory + filename when available; otherwise
                            // fall back to the last-used folder (if any) and
                            // the default `show.s21show` name.
                            let mut dlg = first_save_dialog(setup);
                            if !setup.show_file_path.is_empty() {
                                let p = std::path::Path::new(&setup.show_file_path);
                                if let Some(dir) = p.parent() {
                                    dlg = dlg.set_directory(dir);
                                }
                                if let Some(name) = p.file_name() {
                                    dlg = dlg.set_file_name(name.to_string_lossy());
                                }
                            }
                            open_file_dialog(
                                setup, dlg, file_dialog::Kind::Save,
                                file_dialog::Purpose::SaveShow {
                                    show: super::show_switch::current_show(),
                                },
                                runtime, ui_tx,
                            );
                        }

                        let new_hover = format!(
                            "{}\n\n{}",
                            help(HelpKey::SetupNewShow),
                            help(HelpKey::LongPressConfirm)
                                .replace("{ms}", &theme::LONG_PRESS_DURATION_MS.to_string()),
                        );
                        if theme::long_press_button_hover(
                            ui,
                            "New",
                            theme::ACCENT_ORANGE,
                            egui::Vec2::new(action_btn_w, 28.0),
                            true,
                            theme::LONG_PRESS_DURATION_MS,
                            new_hover,
                        ) {
                            // Carried out by the app once it has checked for
                            // unsaved changes (audit H8). See `new_show`.
                            setup.pending_show_action = Some(ShowAction::New);
                        }
                    });
                    ui.add_space(4.0);
                    // Read-only tool for console session files; it never
                    // touches the current show, so no unsaved-changes check.
                    ui.horizontal(|ui| {
                        ui.add_space(subrow_indent);
                        if ui
                            .add(theme::action_button(
                                "Session report…",
                                theme::ACCENT_BLUE,
                                egui::Vec2::new(action_btn_w * 2.0 + 4.0, 28.0),
                            ))
                            .on_hover_text(help(HelpKey::SetupSessionReport))
                            .clicked()
                        {
                            start_session_report(setup, runtime, ui_tx);
                        }
                    });
                });

                ui.add_space(gap);

                // iPad satellite — slot stays a constant w_sat × MIN_TOP_HEIGHT
                // box across all modes (so centering math doesn't change), but
                // the visible content varies:
                //   Mode 1 → greyed-out frame (the console handles iPad-protocol directly).
                //   Mode 2 → frame with explanatory text only (no IP / ports / status).
                //   Mode 3 → full IP + Tx/Rx + status content.
                match setup.operating_mode {
                    OperatingMode::Mode1 => {
                        peer_section(ui, "iPad", theme::label_disabled(), w_sat, MIN_TOP_HEIGHT, false, None, |ui| {
                            ui.label(
                                egui::RichText::new(
                                    "Mode 1 is GP OSC only — the iPad protocol is not used. \
                                     Switch to Mode 2 or Mode 3 to expose iPad-protocol features.",
                                )
                                .color(theme::label_disabled())
                                .small(),
                            )
                            .on_hover_help_inline(HelpKey::SetupInfoMode1);
                        });
                    }
                    OperatingMode::Mode2 => {
                        peer_section(ui, "iPad", theme::ACCENT_ORANGE, w_sat, MIN_TOP_HEIGHT, false, None, |ui| {
                            ui.label(
                                egui::RichText::new(
                                    "In Mode 2 the server replaces the iPad on the iPad-protocol \
                                     socket — no separate iPad device can be connected. To run \
                                     the official DiGiCo iPad app at the same time, switch to \
                                     Mode 3 (iPad Proxy).",
                                )
                                .color(theme::label_weak())
                                .small(),
                            )
                            .on_hover_help_inline(HelpKey::SetupInfoMode2);
                        });
                    }
                    OperatingMode::Mode3 => {
                        peer_section(ui, "iPad", theme::ACCENT_ORANGE, w_sat, MIN_TOP_HEIGHT, false, ipad_status, |ui| {
                            ui.horizontal(|ui| {
                                theme::row_label(ui, "IP:", theme::label_color());
                                ui.add_space(6.0);
                                theme::padded_text_edit_sized(
                                    ui,
                                    &mut setup.ipad_ip,
                                    w_sat - 120.0,
                                    theme::ROW_H,
                                    !is_connected,
                                    "e.g. 192.168.1.50",
                                )
                                .on_hover_text(help(HelpKey::SetupIpadIp));
                            });
                            ui.add_space(6.0);

                            egui::Grid::new("ipad_flow_grid")
                                .num_columns(3)
                                .spacing([6.0, 6.0])
                                .show(ui, |ui| {
                                    ui.label(egui::RichText::new("Server").strong().color(theme::ACCENT_GREEN));
                                    ui.label("");
                                    ui.label(egui::RichText::new("iPad").strong().color(theme::ACCENT_ORANGE));
                                    ui.end_row();

                                    ui.label(egui::RichText::new("Tx").color(theme::label_weak()));
                                    ui.label(egui::RichText::new("▶").color(theme::label_weak()));
                                    port_edit_enabled(
                                        ui,
                                        &mut setup.ipad_reply_port,
                                        !is_connected,
                                        "",
                                        help(HelpKey::SetupIpadReplyPort),
                                    );
                                    ui.end_row();

                                    port_edit_enabled(
                                        ui,
                                        &mut setup.ipad_listen_port,
                                        !is_connected,
                                        "",
                                        help(HelpKey::SetupIpadListenPort),
                                    );
                                    ui.label(egui::RichText::new("◀").color(theme::label_weak()));
                                    ui.label(egui::RichText::new("Tx").color(theme::label_weak()));
                                    ui.end_row();
                                });
                        });
                    }
                }
            });

            // Bottom-row activity follows the Display Mode tab rules:
            //   LiveMusic hides Snapshots → no cueing → grey out QLab.
            //   Theatre hides Monitor → no mobile clients → grey out Monitor.
            //   Full shows both fully active.
            // Both boxes always render so the diagram stays balanced; the
            // inactive one shows as a greyed-out shell rather than vanishing.
            let qlab_active = setup.ui_mode != UiMode::LiveMusic;
            let monitor_active = setup.ui_mode != UiMode::Theatre;

            ui.add_space(SECT_GAP);

            // ── Bottom row: QLab (offset left) | Monitor (offset right) ──
            // Offsets land each box in the gap between the top-row sections.
            ui.horizontal(|ui| {
                // Same zero-item-spacing trick as the top row so the offset
                // arithmetic below matches the actual rendered positions.
                ui.spacing_mut().item_spacing.x = 0.0;
                // Bottom row anchors QLab / Monitor at the *boundaries* of
                // the central Server hub:
                //   QLab.center    = Server.left_edge
                //   Monitor.center = Server.right_edge
                // Top-row x layout:  Console=[0, S], gap, Server=[S+g, S+g+H],
                //                    gap, iPad=[S+2g+H, 2S+2g+H].
                // QLab.left = (S+g) − S/2 = S/2 + g
                // Monitor.left − QLab.right = (S/2 + g + H) − (3S/2 + g) = H − S
                // Rendered widths include inner_margin + stroke so they
                // match what egui actually allocates.
                let sat_rendered = w_sat + SAT_FRAME_PAD + FRAME_STROKE_PAD;
                let hub_rendered = w_hub + HUB_FRAME_PAD + FRAME_STROKE_PAD;
                let qlab_lead = sat_rendered / 2.0 + gap;
                let inner_gap = (hub_rendered - sat_rendered).max(0.0);

                ui.add_space(qlab_lead);

                if qlab_active {
                // Cueing-system satellite — bottom-left: QLab or Go.dot, each
                // with its own fields under the toggle.
                peer_section(ui, "Cueing system", theme::ACCENT_AMBER, w_sat, MIN_BOT_HEIGHT, false, None, |ui| {
                    ui.horizontal(|ui| {
                        for system in [CueingSystem::QLab, CueingSystem::GoDot] {
                            let is_active = setup.cueing_system == system;
                            let fill = if is_active { theme::ACCENT_BLUE } else { theme::btn_neutral() };
                            let text_color = if is_active { theme::TEXT_PRIMARY } else { theme::neutral_inactive_text() };
                            let btn = egui::Button::new(
                                egui::RichText::new(system.label()).color(text_color),
                            )
                            .fill(fill)
                            .corner_radius(4.0);
                            if ui
                                .add_enabled_ui(!is_connected, |ui| {
                                    ui.add_sized([CUEING_BTN_W, theme::ROW_H], btn)
                                })
                                .inner
                                .on_hover_text(help(HelpKey::SetupCueingSystem))
                                .clicked()
                            {
                                setup.cueing_system = system;
                            }
                        }
                    });
                    ui.add_space(6.0);

                    if setup.cueing_system == CueingSystem::GoDot {
                        draw_godot_fields(ui, setup, w_sat, is_connected);
                        return;
                    }

                    ui.horizontal(|ui| {
                        theme::row_label(ui, "IP:", theme::label_color());
                        ui.add_space(6.0);
                        theme::padded_text_edit_sized(
                            ui,
                            &mut setup.qlab_ip,
                            w_sat - 100.0,
                            theme::ROW_H,
                            !is_connected,
                            "127.0.0.1",
                        )
                        .on_hover_text(help(HelpKey::SetupQlabHost));
                    });
                    ui.add_space(6.0);

                    // QLab on the left, Server (= This Computer) on the
                    // right — mirrors the panel's physical layout. Port rows
                    // ordered QLab-listen first, then Server-listen. Only the
                    // "Server" side is labelled; the QLab side is already
                    // named by the card title, so no second "QLab" header.
                    egui::Grid::new("qlab_flow_grid")
                        .num_columns(3)
                        .spacing([6.0, 6.0])
                        .show(ui, |ui| {
                            ui.label("");
                            ui.label("");
                            ui.label(
                                egui::RichText::new("Server")
                                    .strong()
                                    .color(theme::ACCENT_GREEN),
                            );
                            ui.end_row();

                            // QLab listen (qlab_port) ← Server Tx
                            port_edit_enabled(
                                ui,
                                &mut setup.qlab_port,
                                !is_connected,
                                "53000",
                                help(HelpKey::SetupQlabPort),
                            );
                            ui.label(egui::RichText::new("◀").color(theme::label_weak()));
                            ui.label(egui::RichText::new("Tx").color(theme::label_weak()));
                            ui.end_row();

                            // QLab Tx → Server listen (trigger_port)
                            ui.label(egui::RichText::new("Tx").color(theme::label_weak()));
                            ui.label(egui::RichText::new("▶").color(theme::label_weak()));
                            port_edit_enabled(
                                ui,
                                &mut setup.trigger_port,
                                !is_connected,
                                "",
                                help(HelpKey::SetupTriggerPort),
                            );
                            ui.end_row();
                        });

                    ui.add_space(8.0);
                    ui.label(
                        egui::RichText::new("Cue target patches")
                            .small()
                            .color(theme::label_weak()),
                    );
                    ui.add_space(2.0);

                    // Which QLab network patch each export targets, and the
                    // destination the operator should point that patch at in
                    // QLab. App cues recall via the trigger listener; console
                    // cues fire GP OSC straight at the desk.
                    let app_dest = format!(
                        "{}:{}",
                        if setup.local_ip.is_empty() {
                            "<this computer>"
                        } else {
                            setup.local_ip.as_str()
                        },
                        setup.trigger_port,
                    );
                    let console_dest = format!(
                        "{}:{}",
                        if setup.console_ip.is_empty() {
                            "<console>"
                        } else {
                            setup.console_ip.as_str()
                        },
                        setup.console_port,
                    );
                    egui::Grid::new("qlab_patch_grid")
                        .num_columns(3)
                        .spacing([6.0, 6.0])
                        .show(ui, |ui| {
                            theme::row_label(ui, "App", theme::label_color());
                            port_edit_enabled(
                                ui,
                                &mut setup.qlab_patch_app,
                                !is_connected,
                                "1",
                                help(HelpKey::SetupQlabPatchApp),
                            );
                            ui.label(
                                egui::RichText::new(format!("▶ {app_dest}"))
                                    .color(theme::label_weak()),
                            );
                            ui.end_row();

                            theme::row_label(ui, "Console", theme::label_color());
                            port_edit_enabled(
                                ui,
                                &mut setup.qlab_patch_console,
                                !is_connected,
                                "2",
                                help(HelpKey::SetupQlabPatchConsole),
                            );
                            ui.label(
                                egui::RichText::new(format!("▶ {console_dest}"))
                                    .color(theme::label_weak()),
                            );
                            ui.end_row();
                        });
                });
                } else {
                    peer_section(ui, "Cueing system", theme::label_disabled(), w_sat, MIN_BOT_HEIGHT, false, None, |ui| {
                        ui.label(
                            egui::RichText::new(
                                "Live Music mode hides Snapshots, so QLab and Go.dot cue \
                                 triggering is disabled. Switch to Full or Theatre mode to \
                                 enable them.",
                            )
                            .color(theme::label_disabled())
                            .small(),
                        )
                        .on_hover_help_inline(HelpKey::SetupInfoLiveMusic);
                    });
                }

                // Inner gap: span the Server's extra width plus gaps so
                // Monitor lands in the Server↔iPad gap.
                ui.add_space(inner_gap);

                if monitor_active {
                // Monitor satellite — bottom-right
                peer_section(ui, "Monitor", theme::label_weak(), w_sat, MIN_BOT_HEIGHT, false, None, |ui| {
                    egui::Grid::new("monitor_flow_grid")
                        .num_columns(3)
                        .spacing([6.0, 6.0])
                        .show(ui, |ui| {
                            ui.label(egui::RichText::new("Server").strong().color(theme::ACCENT_GREEN));
                            ui.label("");
                            ui.label(egui::RichText::new("Mobile / Web").strong().color(theme::label_color()));
                            ui.end_row();

                            // Editable port goes directly in the flow grid —
                            // no separate "Port:" row above, since the value
                            // is the only knob this satellite exposes.
                            port_edit_enabled(
                                ui,
                                &mut setup.monitor_port,
                                !is_connected,
                                "off",
                                help(HelpKey::SetupMonitorPort),
                            );
                            ui.label(egui::RichText::new("↔").color(theme::label_weak()));
                            ui.label(
                                egui::RichText::new("native app (UDP)").color(theme::label_weak()),
                            );
                            ui.end_row();

                            // Web monitor port — browser clients over HTTP/WebSocket.
                            port_edit_enabled(
                                ui,
                                &mut setup.web_port,
                                !is_connected,
                                "off",
                                help(HelpKey::SetupMonitorPort),
                            );
                            ui.label(egui::RichText::new("↔").color(theme::label_weak()));
                            ui.label(egui::RichText::new("web browser").color(theme::label_weak()));
                            ui.end_row();
                        });
                });
                } else {
                    peer_section(ui, "Monitor", theme::label_disabled(), w_sat, MIN_BOT_HEIGHT, false, None, |ui| {
                        ui.label(
                            egui::RichText::new(
                                "Theatre mode targets a single operator on this machine, so the \
                                 mobile / web monitor is disabled. Switch to Full or Live Music \
                                 mode to enable it.",
                            )
                            .color(theme::label_disabled())
                            .small(),
                        )
                        .on_hover_help_inline(HelpKey::SetupInfoTheatre);
                    });
                }
            });

            // Status message — one-line warning when the daemon couldn't bring
            // a port up, etc. The Connect button itself moved to the top-strip.
            if let Some(msg) = &setup.status_message {
                ui.add_space(8.0);
                let resp = ui.colored_label(theme::TEXT_WARNING, &msg.text);
                if let Some(key) = msg.help {
                    resp.on_hover_help_inline(key);
                }
            }
        });

        // ── Parameter-coverage popup ──
        // Centered modal-ish window so toggling it never reflows the diagram.
        // Closes via the title-bar X, the Escape key, or any click outside
        // the window's rect — the conventional dismiss-modal pattern.
        if setup.show_coverage_popup {
            let mut open = setup.show_coverage_popup;
            let popup = egui::Window::new("Parameter coverage for this mode")
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .collapsible(false)
                .resizable(false)
                .open(&mut open)
                .show(ui.ctx(), |ui| {
                    // On a Pad-only console the GP column simply does not
                    // exist, so scoring a row as reachable because GP OSC
                    // covers it would promise a dialect the desk never speaks.
                    let pad_only = !crate::model::family::ConnectionScheme::resolve(
                        setup.console_family,
                        setup.operating_mode,
                    )
                    .uses_gp();
                    let uses_ipad = pad_only || setup.operating_mode.uses_ipad_protocol();
                    ui.label(
                        egui::RichText::new(if pad_only {
                            "SD / Quantum consoles carry every parameter over the Pad protocol — the connection mode does not apply."
                        } else if uses_ipad {
                            "Mode uses GP OSC + iPad protocol — almost everything is reachable."
                        } else {
                            "Mode 1 is GP OSC only — several parameters require switching to Mode 2 or 3."
                        })
                        .color(theme::label_weak()),
                    )
                    .on_hover_help_inline(HelpKey::SetupInfoCoverage);
                    ui.add_space(6.0);
                    egui::Grid::new("protocol_coverage_grid_popup")
                        .num_columns(2)
                        .spacing([12.0, 2.0])
                        .show(ui, |ui| {
                            ui.label(egui::RichText::new("Parameter").strong());
                            ui.label(egui::RichText::new("Available?").strong());
                            ui.end_row();
                            for row in PROTOCOL_COVERAGE {
                                let available = if pad_only {
                                    row.ipad
                                } else {
                                    row.gp || (uses_ipad && row.ipad)
                                };
                                let (mark, color) = if available {
                                    ("yes", theme::label_color())
                                } else if pad_only {
                                    ("not on this console", theme::label_weak())
                                } else if row.gp || row.ipad {
                                    ("needs Mode 2/3", theme::label_weak())
                                } else {
                                    ("console surface only", theme::label_weak())
                                };
                                ui.label(row.label);
                                ui.label(egui::RichText::new(mark).color(color));
                                ui.end_row();
                            }
                        });
                });
            setup.show_coverage_popup = open;

            // Click-outside-to-close: only treat clicks that land outside the
            // window's full rect as a dismiss. Skip frames where the
            // click was inside the window itself (interactions with grid
            // contents, scrolling, etc.) so the popup doesn't fight its own
            // event handling.
            if setup.show_coverage_popup {
                if let Some(popup) = popup {
                    let popup_rect = popup.response.rect;
                    let clicked_outside = ui.ctx().input(|i| {
                        i.pointer.any_click()
                            && !i
                                .pointer
                                .interact_pos()
                                .map(|p| popup_rect.contains(p))
                                .unwrap_or(false)
                    });
                    if clicked_outside {
                        setup.show_coverage_popup = false;
                    }
                }
                if ui.ctx().input(|i| i.key_pressed(egui::Key::Escape)) {
                    setup.show_coverage_popup = false;
                }
            }
        }
    });
    });

    // ── Footer: Advanced Settings (left) + version / update check (right) ──
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        if ui
            .add(theme::action_button(
                "Advanced…",
                theme::btn_neutral(),
                egui::Vec2::new(110.0, 28.0),
            ))
            .on_hover_text(help(HelpKey::SetupAdvanced))
            .clicked()
        {
            setup.show_advanced_panel = !setup.show_advanced_panel;
        }

        // Version label + update-check state + re-check button, anchored to the
        // bottom-right corner of the tab.
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            draw_version_footer(ui, setup, runtime, ui_tx);
        });
    });

    // The window floats above everything via `ui.ctx()`; not clipped
    // by the body's allocated rect. Copy the open flag out and write
    // back so we don't double-borrow `setup` for the window's content.
    let mut open = setup.show_advanced_panel;
    super::advanced_settings::draw_advanced_settings_window(
        ui.ctx(),
        &mut open,
        setup,
        send_pace_us,
        cue_manager,
        midi_engine,
        runtime,
    );
    setup.show_advanced_panel = open;
}

/// The address to bind from the Setup tab's local IP field: blank means every
/// interface. `None` if, once trimmed, it isn't an IP address (audit M3).
fn bind_ip_from(field: &str) -> Option<IpAddr> {
    match field.trim() {
        "" => Some(IpAddr::V4(Ipv4Addr::UNSPECIFIED)),
        ip => ip.parse().ok(),
    }
}

/// The first two of these ports that are the same, 0 being none.
fn same_port_twice<'a>(ports: &[(&'a str, u16)]) -> Option<(&'a str, &'a str, u16)> {
    ports.iter().enumerate().find_map(|(i, &(a, port))| {
        let (b, _) = ports[i + 1..]
            .iter()
            .find(|(_, p)| *p == port && port != 0)?;
        Some((a, *b, port))
    })
}

/// Disconnect from the console: cancel all tasks and reset state.
pub(crate) fn do_disconnect(
    connected: &Arc<AtomicBool>,
    cancel_token: &mut Option<CancellationToken>,
    ui_tx: &std::sync::mpsc::Sender<UiEvent>,
) {
    info!("Disconnecting from console");
    if let Some(token) = cancel_token.take() {
        token.cancel();
    }
    connected.store(false, Ordering::Relaxed);
    let _ = ui_tx.send(UiEvent::Disconnected);
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn start_connection(
    setup: &mut SetupTabState,
    state: &Arc<RwLock<ConsoleState>>,
    cue_manager: &Arc<RwLock<CueManager>>,
    macro_manager: &Arc<RwLock<MacroManager>>,
    monitor_manager: &Arc<RwLock<MonitorManager>>,
    palette_manager: &Arc<RwLock<PaletteManager>>,
    gang_manager: &Arc<RwLock<GangManager>>,
    pan_link_bindings: &Arc<RwLock<PanLinkBindings>>,
    offline_mode: &Arc<AtomicBool>,
    auto_update_on_recall: &Arc<AtomicBool>,
    sync_direction: &SharedSyncDirection,
    parameter_safe: &SharedParameterSafe,
    dirty_tracker: &Arc<RwLock<DirtyTracker>>,
    last_received: &Arc<RwLock<Option<crate::model::parameter::ParameterAddress>>>,
    pending_engines: &Arc<std::sync::Mutex<Option<crate::ui::PendingEngines>>>,
    trigger_dispatcher: &Arc<crate::console::trigger_dispatcher::TriggerDispatcher>,
    connected: &Arc<AtomicBool>,
    cancel_token: &mut Option<CancellationToken>,
    osc_log: &OscLog,
    send_pace_us: &Arc<std::sync::atomic::AtomicU64>,
    progress: &ProgressBars,
    runtime: &tokio::runtime::Handle,
    ui_tx: &std::sync::mpsc::Sender<UiEvent>,
    egui_ctx: &Arc<std::sync::OnceLock<egui::Context>>,
) {
    // Go.dot triggers go to the show's Go.dot while it is the cueing system
    // (both connection paths fire cue triggers).
    trigger_dispatcher.set_godot_target(godot_trigger_target(setup));
    setup.ipad_connected = false;
    setup.ipad_silent = false;

    // Pad-only families (SD/Quantum) have no GP OSC dialect and no S-series
    // mode semantics, so they take their own connection path entirely. Branch
    // before any field parsing below: most of it is GP/iPad-specific, and a
    // stale S-series-only value (an iPad port left blank from a previous show,
    // say) would otherwise reject a Pad connect with an irrelevant message.
    if crate::model::family::ConnectionScheme::resolve(setup.console_family, setup.operating_mode)
        == crate::model::family::ConnectionScheme::PadDirect
    {
        start_pad_connection(
            setup,
            state,
            cue_manager,
            macro_manager,
            gang_manager,
            pan_link_bindings,
            offline_mode,
            auto_update_on_recall,
            sync_direction,
            parameter_safe,
            dirty_tracker,
            last_received,
            pending_engines,
            trigger_dispatcher,
            connected,
            cancel_token,
            osc_log,
            send_pace_us,
            progress,
            runtime,
            ui_tx,
            egui_ctx,
        );
        return;
    }

    let console_port: u16 = match setup.console_port.parse() {
        Ok(p) => p,
        Err(_) => {
            setup.status_message = Some(StatusMessage::with_help(
                "Invalid console port",
                HelpKey::SetupWarnInvalidConsolePort,
            ));
            return;
        }
    };
    let local_port: u16 = match setup.local_port.parse() {
        Ok(p) => p,
        Err(_) => {
            setup.status_message = Some(StatusMessage::with_help(
                "Invalid local port",
                HelpKey::SetupWarnInvalidLocalPort,
            ));
            return;
        }
    };
    let trigger_port: u16 = match setup.trigger_port.parse() {
        Ok(p) => p,
        Err(_) => {
            setup.status_message = Some(StatusMessage::with_help(
                "Invalid trigger port",
                HelpKey::SetupWarnInvalidTriggerPort,
            ));
            return;
        }
    };

    // Parse iPad fields
    let operating_mode = setup.operating_mode;
    let ipad_console_port: u16 = if operating_mode.uses_ipad_protocol() {
        match setup.ipad_console_port.parse() {
            Ok(p) if p > 0 => p,
            _ => {
                setup.status_message = Some(StatusMessage::with_help(
                    "Invalid console iPad port",
                    HelpKey::SetupWarnInvalidIpadConsolePort,
                ));
                return;
            }
        }
    } else {
        0
    };
    let ipad_local_port: u16 = if operating_mode.uses_ipad_protocol() {
        match setup.ipad_local_port.parse() {
            Ok(p) => p,
            Err(_) => {
                setup.status_message = Some(StatusMessage::with_help(
                    "Invalid local iPad port",
                    HelpKey::SetupWarnInvalidIpadLocalPort,
                ));
                return;
            }
        }
    } else {
        0
    };
    let ipad_listen_port: u16 = if operating_mode == OperatingMode::Mode3 {
        setup.ipad_listen_port.parse().unwrap_or(9022)
    } else {
        0
    };
    let ipad_reply_port: u16 = if operating_mode == OperatingMode::Mode3 {
        setup.ipad_reply_port.parse().unwrap_or(9021)
    } else {
        0
    };
    // Mode 3 proxies console traffic to a specific iPad — its IP is required
    // (read it off the DiGiCo iPad app). No autodiscovery.
    if operating_mode == OperatingMode::Mode3 && setup.ipad_ip.trim().is_empty() {
        setup.status_message = Some(StatusMessage::with_help(
            "Enter the iPad IP (shown in the DiGiCo app) to connect in iPad Proxy mode",
            HelpKey::SetupWarnIpadIpRequired,
        ));
        return;
    }
    // IPs are trimmed and parsed here, up front: a stray space or an IPv6
    // literal used to reach an `.expect()` in the connect task (audit M3).
    // Only Mode 3 uses the iPad's IP; elsewhere it's a placeholder.
    let ipad_ip: IpAddr = if operating_mode == OperatingMode::Mode3 {
        match setup.ipad_ip.trim().parse() {
            Ok(ip) => ip,
            Err(_) => {
                setup.status_message = Some(StatusMessage::with_help(
                    "Invalid iPad IP address",
                    HelpKey::SetupWarnInvalidIpadIp,
                ));
                return;
            }
        }
    } else {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    };
    let Some(bind_ip) = bind_ip_from(&setup.local_ip) else {
        setup.status_message = Some(StatusMessage::with_help(
            "Invalid local IP address",
            HelpKey::SetupWarnInvalidLocalIp,
        ));
        return;
    };
    let local_ip = setup.local_ip.trim();
    // Derive interface name from local_ip if not explicitly set (e.g., after loading a show file)
    let iface_name = setup.interface_name.clone().or_else(|| {
        if !local_ip.is_empty() {
            net_interfaces::interface_for_ip(local_ip)
        } else {
            None
        }
    });
    // Update the stored interface_name so subsequent connects don't need to re-derive
    if setup.interface_name.is_none() && iface_name.is_some() {
        setup.interface_name = iface_name.clone();
    }

    let monitor_port: u16 = setup.monitor_port.parse().unwrap_or(0);
    let web_port: u16 = setup.web_port.parse().unwrap_or(0);

    // The web server's port is TCP, so it can't clash with these.
    let udp_ports = [
        ("Local port", local_port),
        ("Trigger port", trigger_port),
        ("Monitor port", monitor_port),
        ("Local iPad port", ipad_local_port),
        ("iPad listen port", ipad_listen_port),
    ];
    if let Some((a, b, port)) = same_port_twice(&udp_ports) {
        setup.status_message = Some(StatusMessage::with_help(
            format!("{a} and {b} are both {port}: each needs its own"),
            HelpKey::SetupWarnDuplicatePort,
        ));
        return;
    }

    // Go.dot, when it is the show's cueing system: the app declares itself
    // there once its trigger listener and web server are up.
    let godot_link = match godot_link_from_setup(setup, trigger_port, web_port) {
        Ok(link) => link,
        Err(message) => {
            setup.status_message = Some(message.into());
            return;
        }
    };

    let console_addr = match setup.console_ip.trim().parse::<IpAddr>() {
        Ok(ip) => SocketAddr::new(ip, console_port),
        Err(_) => {
            setup.status_message = Some(StatusMessage::with_help(
                "Invalid console address",
                HelpKey::SetupWarnInvalidConsoleAddr,
            ));
            return;
        }
    };
    let local_addr = SocketAddr::new(bind_ip, local_port);
    // On every interface, whichever one is picked for the desk: QLab or Go.dot
    // on this computer sends to 127.0.0.1, and their answers come here too
    // (audit 2026-12-25, osc-integration-1). The allowlist limits the sources.
    let trigger_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), trigger_port);

    setup.status_message = Some("Connecting...".into());

    // Idempotency: if a previous connection is still live, cancel + drop its
    // token first. Otherwise a second Connect (e.g. a macro-driven one) would
    // overwrite `*cancel_token`, orphaning the old connection's tasks and
    // sockets forever — exactly the "OSC monitor still shows data after stop"
    // / "reconnect doesn't work" / stacked-connection failure.
    if let Some(old) = cancel_token.take() {
        info!("start_connection: cancelling existing connection before (re)connect");
        old.cancel();
    }
    connected.store(false, Ordering::Relaxed);

    // Create a cancellation token for all tasks in this connection
    let token = CancellationToken::new();
    *cancel_token = Some(token.clone());

    let st = state.clone();
    let cue_mgr = cue_manager.clone();
    let macro_mgr = macro_manager.clone();
    let mon_mgr = monitor_manager.clone();
    let pmgr_arc = palette_manager.clone();
    let gang_mgr = gang_manager.clone();
    let pl_bindings = pan_link_bindings.clone();
    let offline = offline_mode.clone();
    let auto_update_flag = auto_update_on_recall.clone();
    let follow_dir = sync_direction.clone();
    let safe_handle = parameter_safe.clone();
    let dirty = dirty_tracker.clone();
    let last_recv = last_received.clone();
    let conn_flag = connected.clone();
    let tx = ui_tx.clone();
    let ctx = egui_ctx.clone();
    let send_pace_us = send_pace_us.clone();
    let progress = progress.clone();
    let live = connection_in_effect(setup);
    let monitor_allow_cidrs = live.monitor_allow_cidrs.clone();
    let trigger_allow_cidrs = live.trigger_allow_cidrs.clone();
    let web_allow_cidrs = live.web_allow_cidrs.clone();
    let log = osc_log.clone();
    // Separate clone for the iPad connection (the GP OSC `log` above is moved
    // into `into_parts_with_log`). Lets iPad traffic appear in the OSC Log.
    let ipad_log = osc_log.clone();
    let pending = pending_engines.clone();
    let trigger_dispatcher = trigger_dispatcher.clone();
    let console_family = setup.console_family;
    setup.live_connection = Some(live);
    // For what a cancelled connection must not report any more.
    let report = {
        let (tx, token) = (tx.clone(), token.clone());
        move |event| {
            let _ = tx.send(UiEvent::OfConnection {
                token: token.clone(),
                event: Box::new(event),
            });
        }
    };
    runtime.spawn(async move {
        // Create OscClient manually so we can build GangEngine with the sender
        let client = match OscClient::new(local_addr, console_addr, iface_name.as_deref()).await {
            Ok(c) => c,
            Err(e) => {
                error!("Connection failed: {e}");
                let _ = tx.send(UiEvent::ConnectionFailed {
                    token: token.clone(),
                    message: e.to_string(),
                });
                if let Some(ctx) = ctx.get() {
                    ctx.request_repaint();
                }
                return;
            }
        };
        let (mut osc_sender, rx) = client.into_parts_with_log(Some(log), token.clone());
        // Wire the offline gate into the sender so outbound writes are
        // dropped when offline mode is on.
        osc_sender.set_offline_flag(offline.clone());

        // Lock-free console-load suppression window, shared between the snapshot
        // engine (arms it on fire), the connection loop (reads it to skip
        // gang/pan propagation and dirty marks during the desk's load flood),
        // and the palette absorb loop (skips absorbing that flood).
        let console_load_suppression: crate::console::snapshot_engine::ConsoleLoadSuppression =
            std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));

        // Live palette tracking: fold in-session operator EQ/Dyn tweaks into the
        // active snapshot's linked palettes so they ripple to every linked
        // snapshot without re-capture. Cancelled with the connection.
        tokio::spawn(crate::console::palette_tracker::run_absorb_loop(
            st.clone(),
            cue_mgr.clone(),
            pmgr_arc.clone(),
            dirty.clone(),
            console_load_suppression.clone(),
            token.clone(),
        ));

        // Look-ahead recall cache: pre-resolves the next cues' recall data
        // in the idle time between cues so the recall hot path skips the
        // resolve passes. The managers bump its model generation on every
        // edit; the snapshot engine consults it at recall start. Cancelled
        // with the connection (a reconnect builds a fresh one).
        let recall_cache = Arc::new(crate::console::recall_cache::RecallCache::new());
        cue_mgr.write().await.set_model_gen(recall_cache.clone());
        pmgr_arc.write().await.set_model_gen(recall_cache.clone());
        tokio::spawn(crate::console::recall_cache::run_precompute_loop(
            recall_cache.clone(),
            cue_mgr.clone(),
            pmgr_arc.clone(),
            token.clone(),
        ));

        // Shared sent-value log: engines record writes, the inbound chain
        // screens the iPad link's echoes of those writes from gang/pan
        // propagation (GP OSC doesn't echo, so it's inert in Mode 1).
        let sent_log = crate::console::console_tx::SentLog::new();
        // A show saved for another family has put that one in the config, and
        // the profile would then keep the engines off GP OSC.
        st.write().await.config.family = console_family;
        // Console profile: the Pad wire quirks every engine encodes with,
        // derived from the config the show (or the default) supplied.
        let profile = Arc::new(st.read().await.config.profile());

        // Create GangEngine with the sender
        let gang_engine = Arc::new(RwLock::new(GangEngine::new(st.clone(), osc_sender.clone())));
        gang_engine.write().await.set_sent_log(sent_log.clone());
        gang_engine.write().await.set_profile(profile.clone());

        // Create PanLinkEngine with the same sender + shared bindings.
        let pan_link_engine = Arc::new(RwLock::new(PanLinkEngine::new(
            st.clone(),
            osc_sender.clone(),
            pl_bindings.clone(),
            dirty.clone(),
            gang_mgr.clone(),
        )));
        pan_link_engine.write().await.set_sent_log(sent_log.clone());
        pan_link_engine.write().await.set_profile(profile.clone());

        // Channel carrying the desk's current snapshot row to the follow-mode
        // dispatcher (spawned below). Fed by BOTH the GP OSC state-mirror loop
        // (via `DaemonState.console_snapshot_tx`, so Console→App follow works
        // in every mode) and the iPad inbound dispatch when present.
        let (snap_event_tx, snap_event_rx) = tokio::sync::mpsc::channel::<i32>(16);
        let mut snap_event_rx = Some(snap_event_rx);

        // Live operator-override registry, shared between the snapshot engine
        // (registers addresses under timed recall) and the connection loop
        // (drops one when the operator grabs it on the desk).
        let automation_override: crate::console::automation_registry::AutomationOverride =
            std::sync::Arc::new(crate::console::automation_registry::AutomationRegistry::new());

        let daemon = crate::console::connection::DaemonState {
            state: st.clone(),
            macro_manager: macro_mgr.clone(),
            gang_engine: gang_engine.clone(),
            gang_manager: gang_mgr,
            pan_link_engine: pan_link_engine.clone(),
            dirty_tracker: dirty.clone(),
            offline_mode: offline.clone(),
            // Inbound (green) bar: the console dump / resend flood.
            recall_progress: progress.inbound.clone(),
            last_received: last_recv.clone(),
            console_snapshot_tx: Some(snap_event_tx.clone()),
            console_load_suppression: console_load_suppression.clone(),
            automation_override: Some(automation_override.clone()),
            sent_log: sent_log.clone(),
        };
        let manager =
            ConnectionManager::connect_from_parts(osc_sender, rx, daemon.clone(), token.clone());

        info!("Connected to console via UI");
        // Present the link as "Connecting…" (yellow) the instant we go
        // connected — the socket is bound but the desk hasn't answered yet.
        // Set it here (not only in run_loop) so a reconnect can't flash the
        // previous session's green for a frame before run_loop resets it.
        st.write().await.health = ConnectionHealth::Connecting;
        // Disconnect may have come while the socket was being set up.
        if token.is_cancelled() {
            info!("Connection cancelled before it came up");
            return;
        }
        conn_flag.store(true, Ordering::Relaxed);

        // Create SnapshotEngine (mut so we can set iPad sender before wrapping in Arc).
        // Pacing is shared via the Arc<AtomicU64> handed in — owned by
        // HiJackApp, written by the Advanced Settings UI, read by both
        // engines on each loop iteration.
        let mut snapshot_engine =
            SnapshotEngine::new(st.clone(), manager.sender(), send_pace_us.clone());
        snapshot_engine.set_dirty_tracker(dirty.clone());
        // Outbound (blue) bar: snapshot/cue recall sends.
        snapshot_engine.set_recall_progress(progress.outbound.clone());
        snapshot_engine.set_cue_manager(cue_mgr.clone());
        snapshot_engine.set_auto_update_flag(auto_update_flag.clone());
        // Per-show sync direction: gates App→Console GP OSC fires on recall.
        snapshot_engine.set_sync_direction(follow_dir.clone());
        // The show's safe: parameters no recall may send.
        snapshot_engine.set_parameter_safe(safe_handle.clone());
        // Share the console-load suppression window so a fire tells the
        // connection loop to skip gang/pan propagation of the desk's flood.
        snapshot_engine.set_console_load_suppression(console_load_suppression.clone());
        // Share the live-override registry so an operator move on the desk
        // cancels the matching parameter's pre-wait/fade.
        snapshot_engine.set_automation_override(automation_override.clone());
        // Disconnect ends a running fade.
        snapshot_engine.set_connection_token(token.clone());
        snapshot_engine.set_sent_log(sent_log.clone());
        snapshot_engine.set_profile(profile.clone());
        // Look-ahead recall cache (created above, next to the absorb loop).
        snapshot_engine.set_recall_cache(recall_cache.clone());
        // External cue triggers (QLab / LiveProfessor / MIDI) fire at the end
        // of each cue recall via this app-lifetime dispatcher.
        snapshot_engine.set_trigger_dispatcher(trigger_dispatcher.clone());
        let console_fire_suppression = snapshot_engine.console_fire_suppression();

        // iPad connection (Mode 2 or 3). The `snap_event_tx` / `snap_event_rx`
        // pair was created above (before the daemon) so the GP OSC mirror loop
        // can also feed the follow dispatcher.

        // Captured iPad sender to hand back to the App alongside the engines.
        let mut app_ipad_sender: Option<IpadSender> = None;

        if operating_mode.uses_ipad_protocol() && ipad_console_port > 0 {
            let console_ipad_addr = SocketAddr::new(console_addr.ip(), ipad_console_port);
            let local_ipad_addr = SocketAddr::new(bind_ip, ipad_local_port);

            match operating_mode {
                OperatingMode::Mode2 => {
                    let (report_link, report_ctx) = (report.clone(), ctx.clone());
                    let link_report = move |link| {
                        report_link(match link {
                            IpadLinkState::Answering => UiEvent::IpadConnected,
                            IpadLinkState::NoReply => UiEvent::IpadSilent { lost: false },
                            IpadLinkState::Lost => UiEvent::IpadSilent { lost: true },
                        });
                        if let Some(ctx) = report_ctx.get() {
                            ctx.request_repaint();
                        }
                    };
                    // The handshake goes on in the background: waiting for it
                    // here left GO and the trigger port dead for ten seconds.
                    match ipad_connection::connect_mode2(
                        console_ipad_addr,
                        local_ipad_addr,
                        daemon.clone(),
                        token.clone(),
                        iface_name.as_deref(),
                        Some(ipad_log.clone()),
                        Box::new(link_report),
                    )
                    .await
                    {
                        Ok(ipad_sender) => {
                            snapshot_engine.set_ipad_sender(Some(ipad_sender.clone()));
                            gang_engine
                                .write()
                                .await
                                .set_ipad_sender(Some(ipad_sender.clone()));
                            pan_link_engine
                                .write()
                                .await
                                .set_ipad_sender(Some(ipad_sender.clone()));
                            app_ipad_sender = Some(ipad_sender);
                        }
                        Err(e) => {
                            error!("UI Mode 2: iPad connection failed: {e}");
                            report(UiEvent::IpadConnectionFailed(e.to_string()));
                        }
                    }
                }
                OperatingMode::Mode3 => {
                    // Two-socket proxy:
                    // Socket 1 (console-side): bind to ipad_local_port, send to console:ipad_console_port
                    // Socket 2 (iPad-side): bind to ipad_listen_port, send to iPad:ipad_reply_port
                    let ipad_listener_addr = SocketAddr::new(bind_ip, ipad_listen_port);
                    // Parsed and required for Mode 3 in start_connection.
                    let ipad_target = SocketAddr::new(ipad_ip, ipad_reply_port);

                    match ipad_connection::connect_mode3_proxy(
                        console_ipad_addr,
                        local_ipad_addr,
                        ipad_listener_addr,
                        ipad_target,
                        daemon.clone(),
                        token.clone(),
                        iface_name.clone(),
                        Some(ipad_log.clone()),
                    )
                    .await
                    {
                        Ok(ipad_sender) => {
                            info!("UI Mode 3: iPad proxy started");
                            let mut ipad_sender = ipad_sender;
                            ipad_sender.set_offline_flag(offline.clone());
                            snapshot_engine.set_ipad_sender(Some(ipad_sender.clone()));
                            gang_engine
                                .write()
                                .await
                                .set_ipad_sender(Some(ipad_sender.clone()));
                            pan_link_engine
                                .write()
                                .await
                                .set_ipad_sender(Some(ipad_sender.clone()));
                            app_ipad_sender = Some(ipad_sender);
                            report(UiEvent::IpadConnected);
                        }
                        Err(e) => {
                            error!("UI Mode 3: iPad proxy setup failed: {e}");
                            report(UiEvent::IpadConnectionFailed(e.to_string()));
                        }
                    }
                }
                OperatingMode::Mode1 => {}
            }
        }

        let engine = Arc::new(snapshot_engine);

        // Construct MacroEngine here, BEFORE the trigger-listener branch, so
        // that even when the trigger port can't be bound (already in use by
        // another instance, blocked by the OS, etc.) the UI Run-macro button
        // still has an engine to work with. Previously this lived inside the
        // trigger-listener `Ok` arm and was lost on bind failure, leaving
        // `App.macro_engine` permanently `None`.
        let mut macro_eng = MacroEngine::new(
            st.clone(),
            manager.sender(),
            macro_mgr.clone(),
            tx.clone(),
            send_pace_us.clone(),
        );
        macro_eng.set_dirty_tracker(dirty.clone());
        // Outbound (blue) bar: macro recall sends.
        macro_eng.set_recall_progress(progress.outbound.clone());
        // Wire the iPad sender so recorded iPad-only parameter steps (analog
        // gain, phantom, GEQ bands, …) fall back to the iPad protocol on
        // playback instead of being skipped — matching the gang/snapshot
        // engines below.
        macro_eng.set_ipad_sender(app_ipad_sender.clone());
        macro_eng.set_sent_log(sent_log.clone());
        macro_eng.set_automation_override(automation_override.clone());
        macro_eng.set_slots_taken(engine.slots_taken());
        macro_eng.set_connection_token(token.clone());
        macro_eng.set_profile(profile.clone());
        let macro_eng = Arc::new(macro_eng);

        // The sidecar service's write path, built here rather than in the
        // pickup so both this task and the Pad-only one deliver a single
        // identical, pre-wired handle. Uses *this* connection's iPad sender.
        let mut sidecar_tx = crate::console::console_tx::ConsoleTx::with_pad(
            manager.sender(),
            app_ipad_sender.clone(),
        );
        sidecar_tx.set_sent_log(sent_log.clone());
        sidecar_tx.set_profile(profile.clone());

        // Hand the freshly-built engines back to the App so UI buttons can
        // use them. This is the missing wire-up: the App fields used to be
        // initialised to `None` and never populated, so Run / Recall buttons
        // looked enabled but silently no-oped at runtime.
        // Not if Disconnect has cancelled this connection meanwhile
        // (audit M2). Checked under the slot's lock
        // so a cancelled connection can't overwrite a newer one's engines.
        if let Ok(mut slot) = pending.lock()
            && !token.is_cancelled()
        {
            *slot = Some(crate::ui::PendingEngines {
                sender: Some(manager.sender()),
                snapshot_engine: engine.clone(),
                macro_engine: macro_eng.clone(),
                ipad_sender: app_ipad_sender.clone(),
                console_tx: sidecar_tx,
                daemon: daemon.clone(),
                token: token.clone(),
            });
        }

        // Its listeners would only be in the way of the next connection's ports.
        if token.is_cancelled() {
            info!("Connection cancelled while it was coming up");
            return;
        }

        // Spawn the follow-mode dispatcher: when the iPad inbound dispatch
        // sees a `/Snapshots/Current_Snapshot` echo and forwards it via
        // `snap_event_tx`, this task looks up the first matching app
        // snapshot in cue-list order and fires its recall. Echoes from
        // our own console-memory writes are filtered via the suppression
        // map populated by `SnapshotEngine::fire_console_memory_if_needed`.
        if let Some(rx) = snap_event_rx.take() {
            let follow_engine = engine.clone();
            let follow_dispatcher = trigger_dispatcher.clone();
            let follow_cue_mgr = cue_mgr.clone();
            let follow_palette_mgr = pmgr_arc.clone();
            let follow_dir_clone = follow_dir.clone();
            let suppression = console_fire_suppression.clone();
            tokio::spawn(async move {
                let mut rx = rx;
                while let Some(mut row) = rx.recv().await {
                    // Only follow the desk when direction is Console→App.
                    if !follow_dir_clone.get().follows_console() {
                        continue;
                    }
                    // Coalesce whatever is ALREADY queued (latest wins) at no
                    // latency cost. Duplicate same-row reports never reach
                    // this channel — every reporter site (GP OSC dispatcher,
                    // Mode 2 mirror, Mode 3 capture) dedupes against the
                    // shared ConsoleState.current_console_snapshot under the
                    // state write lock — so a backlog only forms when the
                    // desk steps faster than we drain.
                    while let Ok(next) = rx.try_recv() {
                        row = next;
                    }
                    // Was this echo caused by our own fire? Drop it.
                    if follow_row_suppressed(&suppression, row).await {
                        debug!(row, "Follow: suppressed (our own fire)");
                        continue;
                    }

                    let mut hit = classify_follow_row(&follow_cue_mgr, row).await;
                    // Fast path: the reported row matches the NEXT cue — the
                    // operator pressed NEXT on the desk — so recall right away
                    // with no settling window. (A desk transient re-reporting
                    // the OLD row lands on the already_current skip below, so
                    // it can't trigger a wrong recall.) Anything else — a
                    // jump, an unknown row, a possible transient — keeps the
                    // original 120 ms coalescing window so a stale row
                    // arriving just before the real one is still folded into
                    // a single recall of the latest value.
                    if !(hit.is_next || hit.already_current) {
                        while let Ok(Some(next)) =
                            tokio::time::timeout(std::time::Duration::from_millis(120), rx.recv())
                                .await
                        {
                            row = next;
                        }
                        if follow_row_suppressed(&suppression, row).await {
                            debug!(row, "Follow: suppressed (our own fire)");
                            continue;
                        }
                        hit = classify_follow_row(&follow_cue_mgr, row).await;
                    }

                    // Already on this cue → don't re-recall (avoids a redundant
                    // overlay re-send fighting the desk on a duplicate report).
                    if hit.already_current {
                        debug!(row, "Follow: matched cue already current — skipping");
                        continue;
                    }

                    // Move the current-cue pointer to the matched cue — even a
                    // row-only cue with no overlay — so the top-bar label and the
                    // cue-list highlight track the desk. (Read guard above is
                    // already dropped, so this write can't deadlock.)
                    let mut mgr = follow_cue_mgr.write().await;
                    if let Some(id) = hit.matched_cue_id {
                        mgr.set_current_cue_id(id);
                    }

                    let Some(mut cue) = hit.cue else {
                        debug!(row, "Follow: no cue matches this row");
                        continue;
                    };
                    // The desk already loaded its own memory: don't re-fire
                    // the row. The cue's external triggers DO fire — a GO on
                    // the desk is a GO, and QLab / MIDI gear must follow it.
                    cue.console_snapshot = None;
                    // Take the cue's place in the order of GOs with the pointer.
                    let claim = follow_engine.claim_followed_cue();
                    drop(mgr);
                    let engine = follow_engine.clone();
                    let Some(snapshot) = hit.snapshot else {
                        // Row-only cue: nothing to recall, the pointer moved
                        // above; its triggers still go out.
                        if cue.triggers.is_empty() {
                            debug!(
                                row,
                                "Follow: matched row-only cue (no overlay); pointer moved"
                            );
                        } else {
                            info!(
                                row,
                                triggers = cue.triggers.len(),
                                "Follow: row-only cue, firing its external triggers"
                            );
                        }
                        let dispatcher = follow_dispatcher.clone();
                        tokio::spawn(async move {
                            engine.desk_took_over(claim).await;
                            dispatcher.fire_for(&cue.triggers, None).await;
                        });
                        continue;
                    };
                    info!(row, name = %snapshot.name, "Follow: recalling app snapshot");
                    // Clone palettes and drop the read guard before the recall
                    // await (avoids the palette<->state ABBA deadlock; see
                    // palette_tracker.rs).
                    let palettes = follow_palette_mgr.read().await.palettes.clone();
                    // On a task of its own: a timed cue ends with its last
                    // fade, and until then the next GO on the desk would go
                    // unnoticed (audit 2026-12-25, recall-1).
                    //
                    // Recall through the CUE path so per-category pre-wait /
                    // fade timing (and the cue's scope override) apply — the
                    // plain `recall` is instant, so a desk GO used to jump
                    // every timed fader. It fires the cue's triggers as well.
                    tokio::spawn(async move {
                        let result = engine
                            .recall_cue_claimed(
                                Some(claim),
                                &cue,
                                Some(&snapshot),
                                &palettes,
                                false,
                            )
                            .await;
                        info!(
                            sent = result.parameters_sent,
                            skipped = result.parameters_skipped,
                            "Follow recall complete"
                        );
                    });
                }
            });
        }

        // Start trigger listener (with cancellation so port is freed on disconnect)
        let mut listener_ok = false;
        let trigger_allowlist =
            crate::persistence::show_file::parse_cidr_allowlist(&trigger_allow_cidrs);
        // A bad allowlist fails the start like a bind error would (audit M14).
        match async {
            TriggerListener::start_with_cancel(
                trigger_addr,
                token.clone(),
                None,
                trigger_allowlist?,
            )
            .await
        }
        .await
        {
            Ok(mut trigger_rx) => {
                listener_ok = true;
                let trigger_cue_mgr = cue_mgr.clone();
                let trigger_macro_mgr = manager.macro_manager();
                let trigger_palette_mgr = pmgr_arc.clone();
                let trigger_engine = engine.clone();
                let trigger_macro_eng = macro_eng.clone();
                let trigger_token = token.clone();
                let trigger_offline = offline.clone();
                let trigger_tx = tx.clone();

                // Spawn trigger processing
                tokio::spawn(async move {
                    use crate::console::trigger_dispatch;
                    loop {
                        tokio::select! {
                            _ = trigger_token.cancelled() => {
                                info!("Trigger listener shutting down");
                                break;
                            }
                            Some(event) = trigger_rx.recv() => {
                                if trigger_offline.load(Ordering::Relaxed) {
                                    if let Some(what) = trigger_dispatch::describe(&event) {
                                        info!("Offline mode: incoming {what} ignored");
                                        let _ = trigger_tx.send(UiEvent::OfflineHeldBack(
                                            format!("incoming {what} ignored"),
                                        ));
                                    }
                                    continue;
                                }
                                trigger_dispatch::handle_trigger_event(
                                    event,
                                    &trigger_cue_mgr,
                                    &trigger_palette_mgr,
                                    &trigger_macro_mgr,
                                    &trigger_macro_eng,
                                    &trigger_engine,
                                )
                                .await;
                            }
                            else => break,
                        }
                    }
                });
            }
            Err(e) => {
                error!("Failed to start trigger listener: {e}");
                report(UiEvent::TriggerListenerFailed(e.to_string()));
            }
        }

        // Shared monitor plumbing: the native UDP server (the existing Flutter /
        // OSC path) and the web server both feed one command stream and both
        // subscribe one state-event broadcast. The engine runs if EITHER is on.
        let run_monitor_engine = monitor_port > 0 || web_port > 0;
        let (monitor_cmd_tx, monitor_rx) =
            tokio::sync::mpsc::channel::<crate::osc::monitor_server::MonitorCommand>(256);
        let (events_tx, _) = tokio::sync::broadcast::channel::<
            crate::console::monitor_event::MonitorStateEvent,
        >(1024);

        // Native UDP monitor server (if enabled) — unchanged OSC path + fan-out.
        if monitor_port > 0 {
            let monitor_addr: SocketAddr = format!("0.0.0.0:{}", monitor_port)
                .parse()
                .expect("Invalid monitor address");
            let monitor_allowlist =
                crate::persistence::show_file::parse_cidr_allowlist(&monitor_allow_cidrs);
            match async {
                MonitorServer::start_with_cancel(
                    monitor_addr,
                    token.clone(),
                    iface_name.as_deref(),
                    monitor_allowlist?,
                    monitor_cmd_tx.clone(),
                )
                .await
            }
            .await
            {
                Ok(monitor_sender) => {
                    info!(port = monitor_port, "Monitor server started via UI");
                    report(UiEvent::MonitorServerStarted);
                    tokio::spawn(crate::console::monitor_event::run_udp_fanout(
                        events_tx.subscribe(),
                        monitor_sender,
                        mon_mgr.clone(),
                    ));
                }
                Err(e) => {
                    error!("Failed to start monitor server: {e}");
                    report(UiEvent::MonitorServerFailed(e.to_string()));
                }
            }
        }

        // Web monitor server (if enabled) — shares the command channel + broadcast.
        let mut web_ok = false;
        if web_port > 0 {
            let web_addr: SocketAddr = format!("0.0.0.0:{}", web_port)
                .parse()
                .expect("Invalid web address");
            let web_allowlist =
                crate::persistence::show_file::parse_cidr_allowlist(&web_allow_cidrs);
            let web_ctx = crate::web::WebContext {
                state: st.clone(),
                manager: mon_mgr.clone(),
                commands: monitor_cmd_tx.clone(),
                events: events_tx.clone(),
                offline_mode: offline.clone(),
                conn_counter: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
                cue_manager: cue_mgr.clone(),
                macro_manager: macro_mgr.clone(),
            };
            match async {
                crate::web::start_web_server(web_addr, token.clone(), web_allowlist?, web_ctx).await
            }
            .await
            {
                Ok(()) => {
                    info!(port = web_port, "Web server started via UI");
                    web_ok = true;
                    report(UiEvent::WebServerStarted);
                }
                Err(e) => {
                    error!("Failed to start web server: {e}");
                    report(UiEvent::WebServerFailed(e.to_string()));
                }
            }
        }

        // Go.dot: declare the app as the device /s21, and again whenever its
        // menu changes, for as long as this connection lasts. Go.dot answers
        // on the trigger listener, and fetches the menu from the web server
        // (query port 0 when it isn't up).
        if let Some(mut link) = godot_link {
            if !web_ok {
                link.query_port = 0;
            }
            if listener_ok {
                let notify = report.clone();
                let notify_ctx = ctx.clone();
                tokio::spawn(crate::console::godot_link::run_declare_loop(
                    link,
                    cue_mgr.clone(),
                    macro_mgr.clone(),
                    token.clone(),
                    move |notice| {
                        notify(UiEvent::GoDotNotice(notice));
                        if let Some(ctx) = notify_ctx.get() {
                            ctx.request_repaint();
                        }
                    },
                ));
            } else {
                report(UiEvent::GoDotNotice(
                    crate::console::godot_link::GoDotNotice::Failed(
                        "the trigger listener did not start, and Go.dot answers on it".into(),
                    ),
                ));
            }
        }

        // Monitor engine loop: drains the unified command stream and runs the
        // 20 Hz poll. Active whenever either transport is enabled.
        if run_monitor_engine {
            let mut monitor_engine =
                MonitorEngine::new(st.clone(), manager.sender(), events_tx.clone());
            monitor_engine.set_sent_log(sent_log.clone());
            monitor_engine.set_profile(profile.clone());
            let mon_mgr_loop = mon_mgr.clone();
            let monitor_token = token.clone();
            let mut monitor_rx = monitor_rx;
            tokio::spawn(async move {
                let mut last_send_state = std::collections::HashMap::new();
                let mut last_aux_state = std::collections::HashMap::new();
                let mut last_generation: u64 = 0;
                let mut last_push_times = std::collections::HashMap::new();
                let mut last_aux_push_times = std::collections::HashMap::new();
                let mut poll_interval = tokio::time::interval(std::time::Duration::from_millis(10));
                loop {
                    tokio::select! {
                        _ = monitor_token.cancelled() => {
                            info!("Monitor engine shutting down");
                            break;
                        }
                        Some(cmd) = monitor_rx.recv() => {
                            let mut mgr = mon_mgr_loop.write().await;
                            monitor_engine.handle_command(cmd, &mut mgr).await;
                        }
                        _ = poll_interval.tick() => {
                            let mgr = mon_mgr_loop.read().await;
                            monitor_engine.poll_and_push_state_changes(
                                &mut last_send_state,
                                &mut last_aux_state,
                                &mut last_generation,
                                &mut last_push_times,
                                &mut last_aux_push_times,
                                &mgr,
                            ).await;
                        }
                    }
                }
            });
        } else {
            drop(monitor_rx);
        }

        let _ = tx.send(UiEvent::ConnectionEstablished {
            token: token.clone(),
        });
        if let Some(ctx) = ctx.get() {
            ctx.request_repaint();
        }
    });
}

/// Connect to a Pad-only console (SD / Quantum).
///
/// Mirrors [`start_connection`]'s shape — a synchronous parse/validate phase,
/// then one spawned task — but builds the whole session on the Pad surface:
/// no GP socket is bound at all, and the engines write through a
/// [`ConsoleTx::pad_only`](crate::console::console_tx::ConsoleTx::pad_only)
/// path instead of a GP sender.
///
/// Deliberately minimal for this phase. The palette absorb loop, the recall
/// look-ahead cache, follow-mode dispatch, the trigger listener and the
/// monitor/web servers are **not** started here; they are S-series-proven
/// paths that will be brought over once the S21 regression run has cleared
/// the phases already shipped. `Documentation/QUANTUM_VERIFICATION.md` states
/// that scope for testers.
#[allow(clippy::too_many_arguments)]
pub(crate) fn start_pad_connection(
    setup: &mut SetupTabState,
    state: &Arc<RwLock<ConsoleState>>,
    cue_manager: &Arc<RwLock<CueManager>>,
    macro_manager: &Arc<RwLock<MacroManager>>,
    gang_manager: &Arc<RwLock<GangManager>>,
    pan_link_bindings: &Arc<RwLock<PanLinkBindings>>,
    offline_mode: &Arc<AtomicBool>,
    auto_update_on_recall: &Arc<AtomicBool>,
    sync_direction: &SharedSyncDirection,
    parameter_safe: &SharedParameterSafe,
    dirty_tracker: &Arc<RwLock<DirtyTracker>>,
    last_received: &Arc<RwLock<Option<crate::model::parameter::ParameterAddress>>>,
    pending_engines: &Arc<std::sync::Mutex<Option<crate::ui::PendingEngines>>>,
    trigger_dispatcher: &Arc<crate::console::trigger_dispatcher::TriggerDispatcher>,
    connected: &Arc<AtomicBool>,
    cancel_token: &mut Option<CancellationToken>,
    osc_log: &OscLog,
    send_pace_us: &Arc<std::sync::atomic::AtomicU64>,
    progress: &ProgressBars,
    runtime: &tokio::runtime::Handle,
    ui_tx: &std::sync::mpsc::Sender<UiEvent>,
    egui_ctx: &Arc<std::sync::OnceLock<egui::Context>>,
) {
    // A Pad session needs exactly two ports, with the same meaning as the GP
    // pair: where the console listens, and where we do.
    let console_port: u16 = match setup.console_port.parse() {
        Ok(p) => p,
        Err(_) => {
            setup.status_message = Some(StatusMessage::with_help(
                "Invalid console port",
                HelpKey::SetupWarnInvalidConsolePort,
            ));
            return;
        }
    };
    let local_port: u16 = match setup.local_port.parse() {
        Ok(p) => p,
        Err(_) => {
            setup.status_message = Some(StatusMessage::with_help(
                "Invalid local port",
                HelpKey::SetupWarnInvalidLocalPort,
            ));
            return;
        }
    };

    // Parsed up front, as in start_connection (audit M3).
    let Some(bind_ip) = bind_ip_from(&setup.local_ip) else {
        setup.status_message = Some(StatusMessage::with_help(
            "Invalid local IP address",
            HelpKey::SetupWarnInvalidLocalIp,
        ));
        return;
    };
    let local_ip = setup.local_ip.trim();
    let iface_name = setup.interface_name.clone().or_else(|| {
        if !local_ip.is_empty() {
            net_interfaces::interface_for_ip(local_ip)
        } else {
            None
        }
    });
    if setup.interface_name.is_none() && iface_name.is_some() {
        setup.interface_name = iface_name.clone();
    }

    let console_addr = match setup.console_ip.trim().parse::<IpAddr>() {
        Ok(ip) => SocketAddr::new(ip, console_port),
        Err(_) => {
            setup.status_message = Some(StatusMessage::with_help(
                "Invalid console address",
                HelpKey::SetupWarnInvalidConsoleAddr,
            ));
            return;
        }
    };
    let local_addr = SocketAddr::new(bind_ip, local_port);

    setup.status_message = Some("Connecting...".into());

    // Same idempotency rule as the GP path: cancel any live connection before
    // replacing the token, or its tasks and sockets are orphaned forever.
    if let Some(old) = cancel_token.take() {
        info!("start_pad_connection: cancelling existing connection before (re)connect");
        old.cancel();
    }
    connected.store(false, Ordering::Relaxed);

    let token = CancellationToken::new();
    *cancel_token = Some(token.clone());

    // Read the operator's family choice here: the selector pushes it into the
    // live config through a spawned write that may not have landed yet.
    let console_family = setup.console_family;
    setup.live_connection = Some(connection_settings_from_setup(
        setup,
        false,
        Default::default(),
    ));

    let st = state.clone();
    let cue_mgr = cue_manager.clone();
    let macro_mgr = macro_manager.clone();
    let gang_mgr = gang_manager.clone();
    let pl_bindings = pan_link_bindings.clone();
    let offline = offline_mode.clone();
    let auto_update_flag = auto_update_on_recall.clone();
    let follow_dir = sync_direction.clone();
    let safe_handle = parameter_safe.clone();
    let dirty = dirty_tracker.clone();
    let last_recv = last_received.clone();
    let conn_flag = connected.clone();
    let tx = ui_tx.clone();
    let ctx = egui_ctx.clone();
    let send_pace_us = send_pace_us.clone();
    let progress = progress.clone();
    let log = osc_log.clone();
    let pending = pending_engines.clone();
    let trigger_dispatcher = trigger_dispatcher.clone();

    runtime.spawn(async move {
        // Bind first: the sender has to exist before the engines that write
        // through it, hence `connect_pad_from_parts` rather than `connect_pad`.
        let client = match IpadClient::new(local_addr, console_addr, iface_name.as_deref()).await {
            Ok(c) => c,
            Err(e) => {
                error!("Pad connection failed: {e}");
                let _ = tx.send(UiEvent::ConnectionFailed {
                    token: token.clone(),
                    message: e.to_string(),
                });
                if let Some(ctx) = ctx.get() {
                    ctx.request_repaint();
                }
                return;
            }
        };
        // The link's own loops run on a child of the connection's token. A
        // failed handshake stops them by cancelling only the child, so the
        // connection's token stays live and the UI still shows the failure
        // (it drops events from cancelled connections: audit R6). Disconnect
        // cancels the parent, which cancels the child too.
        let link = token.child_token();
        let (mut pad_sender, rx) = client.into_parts_with_cancel(link.clone());
        // Per-clone fields — set before the sender is cloned into the write
        // path below, or those clones log nothing and ignore offline mode.
        pad_sender.set_log(Some(log.clone()));
        pad_sender.set_offline_flag(offline.clone());

        // The profile below decides the write surface, so the config has to
        // carry the family the operator actually picked.
        st.write().await.config.family = console_family;

        let console_load_suppression: crate::console::snapshot_engine::ConsoleLoadSuppression =
            std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let sent_log = crate::console::console_tx::SentLog::new();
        let profile = Arc::new(st.read().await.config.profile());

        // One write path, shared by every engine. The sent-value log must be
        // attached *before* it is cloned: the log inside this handle and
        // `DaemonState.sent_log` have to be the same instance, or the desk's
        // echo of our own gang/pan write comes back looking like an operator
        // move and propagates again.
        let mut console_tx =
            crate::console::console_tx::ConsoleTx::pad_only(pad_sender.clone(), profile.clone());
        console_tx.set_sent_log(sent_log.clone());

        let gang_engine = Arc::new(RwLock::new(GangEngine::from_tx(
            st.clone(),
            console_tx.clone(),
        )));
        let pan_link_engine = Arc::new(RwLock::new(PanLinkEngine::from_tx(
            st.clone(),
            console_tx.clone(),
            pl_bindings.clone(),
            dirty.clone(),
            gang_mgr.clone(),
        )));
        let automation_override: crate::console::automation_registry::AutomationOverride =
            std::sync::Arc::new(crate::console::automation_registry::AutomationRegistry::new());

        let daemon = crate::console::connection::DaemonState {
            state: st.clone(),
            macro_manager: macro_mgr.clone(),
            gang_engine: gang_engine.clone(),
            gang_manager: gang_mgr,
            pan_link_engine: pan_link_engine.clone(),
            dirty_tracker: dirty.clone(),
            offline_mode: offline.clone(),
            // Inbound (green) bar: the paced `/?` enumeration sweep.
            recall_progress: progress.inbound.clone(),
            last_received: last_recv.clone(),
            // Follow-mode dispatch is not started in this phase.
            console_snapshot_tx: None,
            console_load_suppression: console_load_suppression.clone(),
            automation_override: Some(automation_override.clone()),
            sent_log: sent_log.clone(),
        };

        // Yellow the instant the socket is bound, before the desk has said
        // anything: `theme::console_status` reads the connected flag first, so
        // without this the dot stays red for the whole handshake.
        st.write().await.health = ConnectionHealth::Connecting;
        // Disconnect may have come while the socket was being set up; the
        // flag then belongs to whatever connection comes next (audit R6).
        if token.is_cancelled() {
            info!("Pad connection cancelled before it came up");
            return;
        }
        conn_flag.store(true, Ordering::Relaxed);

        if let Err(e) = crate::console::pad_connection::connect_pad_from_parts(
            pad_sender.clone(),
            rx,
            daemon.clone(),
            profile.clone(),
            link.clone(),
            Some(log.clone()),
        )
        .await
        {
            error!("Pad connection failed: {e}");
            // The receive loop is already spawned and holding the local port;
            // cancel so it releases now rather than at the next connect.
            link.cancel();
            // The connected flag is left to the UI: it clears it on this
            // event only while this connection is still the current one.
            let _ = tx.send(UiEvent::ConnectionFailed {
                token: token.clone(),
                message: e.to_string(),
            });
            if let Some(ctx) = ctx.get() {
                ctx.request_repaint();
            }
            return;
        }
        // A desk that never answered still returns Ok here, leaving health at
        // Connecting — a yellow dot that never greens is the honest signal.

        // The handshake can sit for ten seconds against a slow or silent desk,
        // which is ample time for the operator to give up and hit Disconnect.
        // Publishing engines now would re-raise the connected flag over a loop
        // that has already been cancelled, leaving the UI claiming a live link
        // to a dead socket.
        if token.is_cancelled() {
            info!("Pad connection: cancelled during handshake, not publishing engines");
            return;
        }

        let mut snapshot_engine =
            SnapshotEngine::from_tx(st.clone(), console_tx.clone(), send_pace_us.clone());
        snapshot_engine.set_dirty_tracker(dirty.clone());
        snapshot_engine.set_recall_progress(progress.outbound.clone());
        snapshot_engine.set_cue_manager(cue_mgr.clone());
        snapshot_engine.set_auto_update_flag(auto_update_flag.clone());
        // Console-memory fire is GP-only; on this surface it warns instead.
        snapshot_engine.set_sync_direction(follow_dir.clone());
        // The show's safe: parameters no recall may send.
        snapshot_engine.set_parameter_safe(safe_handle.clone());
        snapshot_engine.set_console_load_suppression(console_load_suppression.clone());
        snapshot_engine.set_automation_override(automation_override.clone());
        // Disconnect ends a running fade.
        snapshot_engine.set_connection_token(token.clone());
        // Cue triggers (QLab / LiveProfessor / MIDI) are dialect-independent.
        snapshot_engine.set_trigger_dispatcher(trigger_dispatcher.clone());
        let engine = Arc::new(snapshot_engine);

        let mut macro_eng = MacroEngine::from_tx(
            st.clone(),
            console_tx.clone(),
            macro_mgr.clone(),
            tx.clone(),
            send_pace_us.clone(),
        );
        macro_eng.set_dirty_tracker(dirty.clone());
        macro_eng.set_recall_progress(progress.outbound.clone());
        macro_eng.set_automation_override(automation_override.clone());
        macro_eng.set_slots_taken(engine.slots_taken());
        macro_eng.set_connection_token(token.clone());
        let macro_eng = Arc::new(macro_eng);

        // Checked again under the slot's lock: see start_connection (audit M2).
        if let Ok(mut slot) = pending.lock()
            && !token.is_cancelled()
        {
            *slot = Some(crate::ui::PendingEngines {
                // No GP socket exists on this console.
                sender: None,
                snapshot_engine: engine.clone(),
                macro_engine: macro_eng.clone(),
                ipad_sender: Some(pad_sender.clone()),
                console_tx: console_tx.clone(),
                daemon: daemon.clone(),
                token: token.clone(),
            });
        }

        let _ = tx.send(UiEvent::ConnectionEstablished {
            token: token.clone(),
        });
        if let Some(ctx) = ctx.get() {
            ctx.request_repaint();
        }
    });
}

/// Where the cue triggers' Go.dot verbs go: the Go.dot address in Setup
/// when Go.dot is the show's cueing system, nowhere otherwise.
pub(crate) fn godot_trigger_target(setup: &SetupTabState) -> Option<(String, u16)> {
    (setup.cueing_system == CueingSystem::GoDot).then(|| {
        (
            setup.godot_ip.trim().to_string(),
            setup.godot_port.trim().parse().unwrap_or(8010),
        )
    })
}

/// Where Go.dot is and what the app declares there, from the Setup fields;
/// `None` when the show's cueing system is QLab. An unreadable Go.dot port
/// is refused with the status line to show, as the other ports are.
pub(crate) fn godot_link_from_setup(
    setup: &SetupTabState,
    trigger_port: u16,
    web_port: u16,
) -> Result<Option<crate::console::godot_link::GoDotLink>, &'static str> {
    if setup.cueing_system != CueingSystem::GoDot {
        return Ok(None);
    }
    let godot_port = match setup.godot_port.trim().parse::<u16>() {
        Ok(port) if port > 0 => port,
        _ => return Err("Invalid Go.dot port"),
    };
    Ok(Some(crate::console::godot_link::GoDotLink {
        godot_ip: setup.godot_ip.trim().to_string(),
        godot_port,
        trigger_port,
        query_port: web_port,
    }))
}

/// Assemble `ConnectionSettings` from the live Setup-tab fields. Shared by
/// the manual Save path and the autosave scheduler so the two never drift.
pub(crate) fn connection_settings_from_setup(
    setup: &SetupTabState,
    auto_update_on_recall: bool,
    sync_direction: SnapshotSyncDirection,
) -> ConnectionSettings {
    ConnectionSettings {
        local_ip: setup.local_ip.clone(),
        console_ip: setup.console_ip.clone(),
        console_gp_port: setup.console_port.parse().unwrap_or(8024),
        local_gp_port: setup.local_port.parse().unwrap_or(8023),
        trigger_port: setup.trigger_port.parse().unwrap_or(53001),
        operating_mode: setup.operating_mode,
        ipad_ip: setup.ipad_ip.clone(),
        ipad_send_port: setup.ipad_console_port.parse().unwrap_or(0),
        ipad_receive_port: setup.ipad_local_port.parse().unwrap_or(0),
        ipad_listen_port: setup.ipad_listen_port.parse().unwrap_or(0),
        ipad_reply_port: setup.ipad_reply_port.parse().unwrap_or(0),
        monitor_port: setup.monitor_port.parse().unwrap_or(0),
        qlab_ip: setup.qlab_ip.clone(),
        qlab_port: setup.qlab_port.parse().unwrap_or(53000),
        qlab_patch_app: setup.qlab_patch_app.parse().unwrap_or(1),
        qlab_patch_console: setup.qlab_patch_console.parse().unwrap_or(2),
        cueing_system: setup.cueing_system,
        godot_ip: setup.godot_ip.clone(),
        godot_port: setup.godot_port.parse().unwrap_or(8010),
        send_pace_us: setup.send_pace_us,
        auto_update_on_recall,
        snapshot_sync_direction: sync_direction,
        console_snapshot_follow_legacy: None,
        monitor_allow_cidrs: setup.monitor_allow_cidrs.clone(),
        trigger_allow_cidrs: setup.trigger_allow_cidrs.clone(),
        web_port: setup.web_port.parse().unwrap_or(0),
        web_allow_cidrs: setup.web_allow_cidrs.clone(),
        ui_mode: setup.ui_mode,
    }
}

/// What a Connect would use now: the Setup fields, with the allowlists given
/// on the command line.
fn connection_in_effect(setup: &SetupTabState) -> ConnectionSettings {
    let mut conn = connection_settings_from_setup(setup, false, Default::default());
    setup.cli_allowlists.apply(&mut conn);
    conn
}

/// Put the command line's flags in the Setup fields, for a start without a
/// show or one whose show fails to load.
pub(crate) fn apply_cli_overrides(setup: &mut SetupTabState, flags: CliOverrides) {
    let mut conn = connection_settings_from_setup(setup, false, Default::default());
    flags.apply(&mut conn);
    apply_connection_settings(setup, &conn);
}

/// Put a loaded show's network settings in the Setup fields.
///
/// Blank and 0 mean something in most of them: the monitor port off, QLab or
/// Go.dot on this computer, every interface, no iPad. They used to be skipped,
/// so the previous show's values stayed and the next Save wrote them into this
/// one. Only the fields that can't be blank (the console's address, the ports
/// a connection needs) keep what they had.
pub(crate) fn apply_connection_settings(setup: &mut SetupTabState, conn: &ConnectionSettings) {
    if setup.local_ip != conn.local_ip {
        setup.local_ip = conn.local_ip.clone();
        // It belongs to the old address; Connect looks the new one up.
        setup.interface_name = None;
        setup.console_ip_warning_dismissed = false;
    }
    if !conn.console_ip.is_empty() {
        setup.console_ip = conn.console_ip.clone();
    }
    setup.operating_mode = conn.operating_mode;
    for (port, field) in [
        (conn.console_gp_port, &mut setup.console_port),
        (conn.local_gp_port, &mut setup.local_port),
        (conn.trigger_port, &mut setup.trigger_port),
        (conn.ipad_send_port, &mut setup.ipad_console_port),
        (conn.ipad_receive_port, &mut setup.ipad_local_port),
        (conn.ipad_listen_port, &mut setup.ipad_listen_port),
        (conn.ipad_reply_port, &mut setup.ipad_reply_port),
        (conn.qlab_port, &mut setup.qlab_port),
        (conn.godot_port, &mut setup.godot_port),
    ] {
        if port > 0 {
            *field = port.to_string();
        }
    }
    let or_blank = |port: u16| {
        if port > 0 {
            port.to_string()
        } else {
            String::new()
        }
    };
    setup.monitor_port = or_blank(conn.monitor_port);
    setup.web_port = or_blank(conn.web_port);
    setup.ipad_ip = conn.ipad_ip.clone();
    setup.qlab_ip = conn.qlab_ip.clone();
    if conn.qlab_patch_app > 0 {
        setup.qlab_patch_app = conn.qlab_patch_app.to_string();
    }
    if conn.qlab_patch_console > 0 {
        setup.qlab_patch_console = conn.qlab_patch_console.to_string();
    }
    // A show from before the toggle is a QLab show, whatever the last one was.
    setup.cueing_system = conn.cueing_system;
    setup.godot_ip = conn.godot_ip.clone();
    setup.monitor_allow_cidrs = conn.monitor_allow_cidrs.clone();
    setup.trigger_allow_cidrs = conn.trigger_allow_cidrs.clone();
    setup.web_allow_cidrs = conn.web_allow_cidrs.clone();
}

/// Whether the Setup fields ask for another connection than the live one:
/// opening a show changes the fields, not the connection. Settings that act
/// without a reconnect (QLab's address, the pacing) don't count.
pub(crate) fn needs_reconnect(setup: &SetupTabState) -> bool {
    let Some(live) = &setup.live_connection else {
        return false;
    };
    let now = connection_in_effect(setup);
    let uses_gp =
        crate::model::family::ConnectionScheme::resolve(setup.console_family, setup.operating_mode)
            .uses_gp();
    // Each setting counts only where something uses it.
    let key = |c: &ConnectionSettings| {
        let gp = uses_gp.then(|| {
            (
                c.operating_mode,
                (c.trigger_port, c.trigger_allow_cidrs.clone()),
                c.monitor_port,
                (c.monitor_port > 0).then(|| c.monitor_allow_cidrs.clone()),
                c.web_port,
                (c.web_port > 0).then(|| c.web_allow_cidrs.clone()),
                c.operating_mode
                    .uses_ipad_protocol()
                    .then_some((c.ipad_send_port, c.ipad_receive_port)),
                (c.operating_mode == OperatingMode::Mode3).then(|| {
                    (
                        c.ipad_ip.trim().to_string(),
                        c.ipad_listen_port,
                        c.ipad_reply_port,
                    )
                }),
                // The Go.dot the app has declared itself in.
                (c.cueing_system == CueingSystem::GoDot)
                    .then(|| (c.godot_ip.trim().to_string(), c.godot_port)),
            )
        });
        (
            c.local_ip.trim().to_string(),
            c.console_ip.trim().to_string(),
            c.console_gp_port,
            c.local_gp_port,
            gp,
        )
    };
    key(live) != key(&now)
}

/// Gather the full session state from the manager Arcs into a `ShowFile`.
/// Shared by manual Save and autosave.
///
/// Each lock is taken, copied from and released before the next. Holding
/// all nine at once put this in two lock-order cycles, one with the inbound
/// gang path and one with the Stream Deck refresh, either of which could
/// freeze the UI, inbound and save together (audit H4).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn build_show_file(
    state: &Arc<RwLock<ConsoleState>>,
    cue_manager: &Arc<RwLock<CueManager>>,
    macro_manager: &Arc<RwLock<MacroManager>>,
    monitor_manager: &Arc<RwLock<MonitorManager>>,
    palette_manager: &Arc<RwLock<PaletteManager>>,
    gang_manager: &Arc<RwLock<GangManager>>,
    pan_link_bindings: &Arc<RwLock<PanLinkBindings>>,
    stream_deck_config: &Arc<RwLock<crate::model::streamdeck::StreamDeckConfig>>,
    sidecar_config: &Arc<RwLock<crate::model::sidecar::SidecarConfig>>,
    connection: ConnectionSettings,
    console_recall: ConsoleRecallConfig,
    parameter_safe: ParameterSafe,
    cue_list_window: Option<WindowPlacement>,
) -> ShowFile {
    let console_config = state.read().await.config.clone();
    let (scope_templates, snapshots, cue_list, osc_targets, trigger_templates) = {
        let mgr = cue_manager.read().await;
        (
            mgr.scope_templates.values().cloned().collect(),
            mgr.snapshots.values().cloned().collect(),
            mgr.cue_list.clone(),
            mgr.osc_targets.values().cloned().collect(),
            mgr.trigger_templates.values().cloned().collect(),
        )
    };
    let macros = macro_manager
        .read()
        .await
        .macros
        .values()
        .cloned()
        .collect();
    let monitor_clients = monitor_manager
        .read()
        .await
        .clients
        .values()
        .cloned()
        .collect();
    let palettes = palette_manager
        .read()
        .await
        .palettes
        .values()
        .cloned()
        .collect();
    let gang_groups = gang_manager.read().await.groups.values().cloned().collect();
    let pan_link = pan_link_bindings.read().await.clone();
    let stream_deck = stream_deck_config.read().await.clone();
    let sidecar = sidecar_config.read().await.clone();

    ShowFile {
        version: crate::persistence::show_file::SHOW_FORMAT_VERSION,
        app_version: crate::version::APP_VERSION.to_string(),
        console_config,
        connection,
        scope_templates,
        snapshots,
        cue_list,
        macros,
        palettes,
        monitor_clients,
        gang_groups,
        console_recall,
        parameter_safe,
        pan_link,
        stream_deck,
        osc_targets,
        trigger_templates,
        sidecar,
        cue_list_window,
    }
}

/// Everything a show file fills, as the Open and New tasks hold it.
#[derive(Clone)]
struct ShowTargets {
    state: Arc<RwLock<ConsoleState>>,
    cue_manager: Arc<RwLock<CueManager>>,
    macro_manager: Arc<RwLock<MacroManager>>,
    monitor_manager: Arc<RwLock<MonitorManager>>,
    palette_manager: Arc<RwLock<PaletteManager>>,
    gang_manager: Arc<RwLock<GangManager>>,
    pan_link_bindings: Arc<RwLock<PanLinkBindings>>,
    stream_deck_config: Arc<RwLock<crate::model::streamdeck::StreamDeckConfig>>,
    sidecar_config: Arc<RwLock<crate::model::sidecar::SidecarConfig>>,
    parameter_safe: SharedParameterSafe,
}

/// Replace every manager's content with `show`'s, so nothing of the previous
/// show survives. Open and New both go through here: New used to clear only
/// the cues, snapshots, macros and palettes, and the old gangs, pan link,
/// monitor profiles, Stream Deck and sidecar setups carried into the new
/// show (audit M4). The console config is taken only when
/// `take_console_config`, since a connected desk is authoritative. Returns
/// the parts the UI thread applies itself.
async fn apply_show(
    show: ShowFile,
    t: &ShowTargets,
    take_console_config: bool,
) -> (
    ConnectionSettings,
    ConsoleRecallConfig,
    ParameterSafe,
    Option<WindowPlacement>,
) {
    let mut mgr = t.cue_manager.write().await;
    // With the cues, not when the UI gets to it: a GO right after them would
    // run the new show's snapshot under the old show's safe.
    t.parameter_safe.set(show.parameter_safe.clone());
    mgr.replace_cue_list(show.cue_list);
    mgr.snapshots.clear();
    for snap in show.snapshots {
        mgr.snapshots.insert(snap.id, snap);
    }
    mgr.scope_templates.clear();
    for tmpl in show.scope_templates {
        mgr.scope_templates.insert(tmpl.id, tmpl);
    }
    // External-trigger targets + user templates (v17).
    mgr.osc_targets.clear();
    for target in show.osc_targets {
        mgr.osc_targets.insert(target.id, target);
    }
    mgr.trigger_templates.clear();
    for tmpl in show.trigger_templates {
        mgr.trigger_templates.insert(tmpl.id, tmpl);
    }
    // Direct field writes bypass the manager's hooked mutators —
    // invalidate the look-ahead recall cache explicitly.
    mgr.bump_model_gen();
    drop(mgr);

    // Restore macros
    let mut mmgr = t.macro_manager.write().await;
    mmgr.macros.clear();
    for macro_def in show.macros {
        mmgr.macros.insert(macro_def.id, macro_def);
    }
    drop(mmgr);

    // Restore palettes (EQ, Compressor, Gate)
    let mut pmgr = t.palette_manager.write().await;
    pmgr.palettes.clear();
    for palette in show.palettes {
        pmgr.palettes.insert(palette.id, palette);
    }
    pmgr.bump_model_gen();
    drop(pmgr);

    // Restore monitor clients
    let mut monmgr = t.monitor_manager.write().await;
    monmgr.clients.clear();
    for client in show.monitor_clients {
        monmgr.clients.insert(client.id, client);
    }
    drop(monmgr);

    // Restore gang groups
    let mut gmgr = t.gang_manager.write().await;
    gmgr.groups.clear();
    for group in show.gang_groups {
        gmgr.groups.insert(group.id, group);
    }
    drop(gmgr);

    // Restore pan link bindings
    {
        let mut pl = t.pan_link_bindings.write().await;
        *pl = show.pan_link;
    }

    // Restore Stream Deck config (device + per-button maps).
    // The engine will pick up the new state on the next
    // frame via the UI's Connect/Disconnect logic.
    {
        let mut sd = t.stream_deck_config.write().await;
        *sd = show.stream_deck;
    }

    // Restore fader sidecar bindings + master enable. The
    // sidecar service reads this shared config each event,
    // so the new table takes effect immediately.
    {
        let mut sc = t.sidecar_config.write().await;
        *sc = show.sidecar;
    }

    // Restore console config (channel counts, plus_mode, bus
    // split) so offline editing works. Skip if already
    // connected — the live console is authoritative.
    if take_console_config {
        let mut s = t.state.write().await;
        s.config = show.console_config.clone();
    }

    (
        show.connection,
        show.console_recall,
        show.parameter_safe,
        show.cue_list_window,
    )
}

/// What the show-file toast says. See [`SetupTabState::show_file_toast`].
#[derive(Clone, Debug)]
pub struct ShowFileToast {
    pub text: String,
    pub kind: ShowFileToastKind,
    pub since: std::time::Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShowFileToastKind {
    /// A save in progress: stays until it ends.
    Busy,
    /// Done: fades after a few seconds.
    Done,
    /// Something was not done, and trying again will do: fades too.
    Notice,
    /// Failed: stays until dismissed.
    Failed,
}

impl ShowFileToast {
    fn new(text: String, kind: ShowFileToastKind) -> Self {
        Self {
            text,
            kind,
            since: std::time::Instant::now(),
        }
    }
    pub fn busy(text: String) -> Self {
        Self::new(text, ShowFileToastKind::Busy)
    }
    pub fn done(text: String) -> Self {
        Self::new(text, ShowFileToastKind::Done)
    }
    pub fn notice(text: String) -> Self {
        Self::new(text, ShowFileToastKind::Notice)
    }
    pub fn failed(text: String) -> Self {
        Self::new(text, ShowFileToastKind::Failed)
    }
}

/// Open the show at `path`. `save_path` is where saves go afterwards: `path`
/// itself, or for a backup being recovered, the original show's path. The
/// Setup tab's path changes only once the load succeeds; after a failed load
/// it still names the file of the show in memory, so the next save can't
/// write that show over the file that failed (audit M6).
#[allow(clippy::too_many_arguments)]
pub(crate) fn load_show_file(
    state: &Arc<RwLock<ConsoleState>>,
    cue_manager: &Arc<RwLock<CueManager>>,
    macro_manager: &Arc<RwLock<MacroManager>>,
    monitor_manager: &Arc<RwLock<MonitorManager>>,
    palette_manager: &Arc<RwLock<PaletteManager>>,
    gang_manager: &Arc<RwLock<GangManager>>,
    pan_link_bindings: &Arc<RwLock<PanLinkBindings>>,
    stream_deck_config: &Arc<RwLock<crate::model::streamdeck::StreamDeckConfig>>,
    sidecar_config: &Arc<RwLock<crate::model::sidecar::SidecarConfig>>,
    parameter_safe: &SharedParameterSafe,
    connected: &Arc<AtomicBool>,
    path: std::path::PathBuf,
    save_path: String,
    runtime: &tokio::runtime::Handle,
    ui_tx: &std::sync::mpsc::Sender<UiEvent>,
) {
    let targets = ShowTargets {
        state: state.clone(),
        cue_manager: cue_manager.clone(),
        macro_manager: macro_manager.clone(),
        monitor_manager: monitor_manager.clone(),
        palette_manager: palette_manager.clone(),
        gang_manager: gang_manager.clone(),
        pan_link_bindings: pan_link_bindings.clone(),
        stream_deck_config: stream_deck_config.clone(),
        sidecar_config: sidecar_config.clone(),
        parameter_safe: parameter_safe.clone(),
    };
    let conn_flag = connected.clone();
    let tx = ui_tx.clone();
    let path_str = path.display().to_string();
    let switch = crate::ui::show_switch::begin();

    runtime.spawn(async move {
        let on_disk = load_and_apply(
            &path, path_str, save_path, &targets, &conn_flag, &tx, &switch,
        )
        .await;
        let _ = tx.send(UiEvent::ShowSwitchDone(switch));
        // Backup-on-load: copy the exact on-disk bytes into the
        // `.s21backups/` subfolder (keep the last few). Best-effort, and last:
        // a slow disk must not hold up the show.
        if let Some(bytes) = on_disk
            && let Err(e) = crate::persistence::backup::write_and_rotate(
                &path,
                crate::persistence::backup::BackupKind::Backup,
                &bytes,
            )
            .await
        {
            tracing::warn!(error = %e, "Backup-on-load failed");
        }
    });
}

/// The body of [`load_show_file`]'s task: load, apply, report. Returns the
/// file's bytes to back up.
async fn load_and_apply(
    path: &std::path::Path,
    path_str: String,
    save_path: String,
    targets: &ShowTargets,
    conn_flag: &AtomicBool,
    tx: &std::sync::mpsc::Sender<UiEvent>,
    switch: &crate::ui::show_switch::ShowSwitch,
) -> Option<Vec<u8>> {
    match ShowFile::load(path).await {
        Ok(show) => {
            // Read before the UI hears of the show: a Save may follow. Not for
            // a recovery: the file is already a copy inside `.s21backups/`,
            // and backing it up made `.s21backups/.s21backups/`.
            let on_disk = if path_str == save_path {
                tokio::fs::read(path)
                    .await
                    .inspect_err(|e| tracing::warn!(error = %e, "Backup-on-load: re-read failed"))
                    .ok()
            } else {
                None
            };
            let family = show.console_config.family;
            switch.replacing_show();
            let (conn, recall, parameter_safe, cue_list_window) =
                apply_show(show, targets, !conn_flag.load(Ordering::Relaxed)).await;

            info!("Show file loaded: {path_str}");

            let _ = tx.send(UiEvent::ShowFileLoaded {
                from: path_str,
                save_path,
                conn: Some(Box::new(conn)),
                family,
                recall,
                parameter_safe,
                cue_list_window,
            });
            on_disk
        }
        Err(e) => {
            error!("Load failed for {path_str}: {e}");
            if crate::persistence::backup::is_corruption_error(&e) {
                // Truncated / bad-header file — offer recovery from the
                // backups and autosaves of this same show.
                let candidates = crate::persistence::backup::list_recovery_candidates(path).await;
                let _ = tx.send(UiEvent::ShowFileCorrupt {
                    path: path_str,
                    candidates,
                });
            } else {
                let _ = tx.send(UiEvent::ShowFileError(format!("Load failed: {e}")));
            }
            None
        }
    }
}

/// Start an empty show: everything a show file holds is emptied, through the
/// same step as Open (audit M4), and the file path is forgotten. The console
/// config stays: it describes the desk, not the show.
#[allow(clippy::too_many_arguments)]
pub(crate) fn new_show(
    setup: &mut SetupTabState,
    state: &Arc<RwLock<ConsoleState>>,
    cue_manager: &Arc<RwLock<CueManager>>,
    macro_manager: &Arc<RwLock<MacroManager>>,
    monitor_manager: &Arc<RwLock<MonitorManager>>,
    palette_manager: &Arc<RwLock<PaletteManager>>,
    gang_manager: &Arc<RwLock<GangManager>>,
    pan_link_bindings: &Arc<RwLock<PanLinkBindings>>,
    stream_deck_config: &Arc<RwLock<crate::model::streamdeck::StreamDeckConfig>>,
    sidecar_config: &Arc<RwLock<crate::model::sidecar::SidecarConfig>>,
    parameter_safe: &SharedParameterSafe,
    runtime: &tokio::runtime::Handle,
    ui_tx: &std::sync::mpsc::Sender<UiEvent>,
) {
    let targets = ShowTargets {
        state: state.clone(),
        cue_manager: cue_manager.clone(),
        macro_manager: macro_manager.clone(),
        monitor_manager: monitor_manager.clone(),
        palette_manager: palette_manager.clone(),
        gang_manager: gang_manager.clone(),
        pan_link_bindings: pan_link_bindings.clone(),
        stream_deck_config: stream_deck_config.clone(),
        sidecar_config: sidecar_config.clone(),
        parameter_safe: parameter_safe.clone(),
    };
    let tx = ui_tx.clone();
    let switch = crate::ui::show_switch::begin();
    runtime.spawn(async move {
        let empty = ShowFile::new(crate::model::config::ConsoleConfig::default());
        switch.replacing_show();
        apply_show(empty, &targets, false).await;
        let _ = tx.send(UiEvent::NewShowCreated);
        let _ = tx.send(UiEvent::ShowSwitchDone(switch));
    });
    setup.show_file_path.clear();
    setup.status_message = Some("New show created".into());
}

#[allow(clippy::too_many_arguments)]
/// Save the show to `target`. The Setup tab's show path only moves to
/// `target` once the save has succeeded (on `ShowFileSaved`), so a failed Save
/// As leaves it on the file the show last came from or went to.
pub(crate) fn save_show_file(
    setup: &mut SetupTabState,
    target: String,
    state: &Arc<RwLock<ConsoleState>>,
    cue_manager: &Arc<RwLock<CueManager>>,
    macro_manager: &Arc<RwLock<MacroManager>>,
    monitor_manager: &Arc<RwLock<MonitorManager>>,
    palette_manager: &Arc<RwLock<PaletteManager>>,
    gang_manager: &Arc<RwLock<GangManager>>,
    pan_link_bindings: &Arc<RwLock<PanLinkBindings>>,
    stream_deck_config: &Arc<RwLock<crate::model::streamdeck::StreamDeckConfig>>,
    sidecar_config: &Arc<RwLock<crate::model::sidecar::SidecarConfig>>,
    auto_update_on_recall: bool,
    sync_direction: SnapshotSyncDirection,
    console_recall: ConsoleRecallConfig,
    parameter_safe: ParameterSafe,
    runtime: &tokio::runtime::Handle,
    ui_tx: &std::sync::mpsc::Sender<UiEvent>,
) {
    if target.is_empty() {
        setup.status_message = Some(StatusMessage::with_help(
            "Enter a file path first",
            HelpKey::SetupWarnFilePathRequired,
        ));
        return;
    }

    // The show's content may be the new one's already, and the path not yet.
    if super::show_switch::replacing() {
        setup.status_message = Some("Not saved: another show is being opened. Try again".into());
        return;
    }

    let path = std::path::PathBuf::from(&target);
    let st = state.clone();
    let cue_mgr = cue_manager.clone();
    let macro_mgr = macro_manager.clone();
    let mon_mgr = monitor_manager.clone();
    let pmgr_arc = palette_manager.clone();
    let gang_mgr = gang_manager.clone();
    let pl_bindings = pan_link_bindings.clone();
    let sd_config = stream_deck_config.clone();
    let sc_config = sidecar_config.clone();
    let tx = ui_tx.clone();
    let path_str = target;

    // Capture connection settings from current UI state
    let conn_settings =
        connection_settings_from_setup(setup, auto_update_on_recall, sync_direction);
    let cue_list_window = setup.cue_list_window.placement();
    setup.show_file_toast = Some(ShowFileToast::busy(format!("Saving {path_str}…")));
    let show_id = super::show_switch::current_show();

    let task = runtime.spawn(async move {
        let show = build_show_file(
            &st,
            &cue_mgr,
            &macro_mgr,
            &mon_mgr,
            &pmgr_arc,
            &gang_mgr,
            &pl_bindings,
            &sd_config,
            &sc_config,
            conn_settings,
            console_recall,
            parameter_safe,
            cue_list_window,
        )
        .await;
        let fingerprint = show.edit_fingerprint();

        match show.save(&path).await {
            Ok(()) => {
                info!("Show file saved: {path_str}");
                let _ = tx.send(UiEvent::ShowFileSaved {
                    path: path_str,
                    fingerprint,
                    show: show_id,
                });
            }
            Err(e) => {
                error!("Save failed for {path_str}: {e}");
                let _ = tx.send(UiEvent::ShowFileError(format!("Save failed: {e}")));
            }
        }
    });
    // Kept so quitting can wait for the save to land (audit H8).
    setup.save_tasks.retain(|t| !t.is_finished());
    setup.save_tasks.push(task);
}

/// Kick off a GitHub "latest release" check on a background thread, flipping
/// `update_status` to `Checking` so the footer shows progress. The blocking
/// HTTPS lookup runs on the runtime's blocking pool; its result returns to the
/// UI thread as `UiEvent::UpdateCheckResult`. Used both for the auto-check at
/// launch and the manual "Check for updates" button — and is fail-silent
/// (offline / rate-limited just yields `UpdateStatus::Failed`).
pub(crate) fn spawn_update_check(
    setup: &mut SetupTabState,
    runtime: &tokio::runtime::Handle,
    ui_tx: &std::sync::mpsc::Sender<UiEvent>,
) {
    setup.update_status = crate::version::UpdateStatus::Checking;
    let tx = ui_tx.clone();
    runtime.spawn_blocking(move || {
        let status = crate::version::check_latest_release();
        let _ = tx.send(UiEvent::UpdateCheckResult(status));
    });
}

/// Outcome of matching a desk-reported snapshot row against the cue list.
/// `is_next` flags the common "operator pressed NEXT on the desk" case so
/// the follow dispatcher can recall immediately instead of sitting out the
/// coalescing window.
struct FollowRowMatch {
    matched_cue_id: Option<uuid::Uuid>,
    /// The matched cue itself, so the follow recall honours its scope
    /// override and the effective scope's pre-wait / fade timing.
    cue: Option<crate::model::snapshot::Cue>,
    snapshot: Option<crate::model::snapshot::Snapshot>,
    already_current: bool,
    is_next: bool,
}

/// One short cue-manager read: find the first cue whose console row matches,
/// capture its overlay snapshot, and classify it against the playhead. The
/// guard is dropped on return, before the caller awaits anything else.
async fn classify_follow_row(cue_mgr: &Arc<RwLock<CueManager>>, row: i32) -> FollowRowMatch {
    let mgr = cue_mgr.read().await;
    let current = mgr.current_cue().map(|c| c.id);
    let next = mgr.next_cue().map(|c| c.id);
    let mut hit_id = None;
    let mut hit_cue = None;
    let mut hit_snap = None;
    for cue in &mgr.cue_list.cues {
        if cue.console_snapshot == Some(row) {
            hit_id = Some(cue.id);
            hit_cue = Some(cue.clone());
            hit_snap = cue
                .snapshot_id
                .and_then(|id| mgr.snapshots.get(&id).cloned());
            break;
        }
    }
    FollowRowMatch {
        matched_cue_id: hit_id,
        cue: hit_cue,
        snapshot: hit_snap,
        already_current: hit_id.is_some() && hit_id == current,
        is_next: hit_id.is_some() && hit_id == next,
    }
}

/// Was this row echo caused by our own console-memory fire? Consumes the
/// suppression entry either way (an expired entry is just dropped).
async fn follow_row_suppressed(
    suppression: &crate::console::snapshot_engine::ConsoleFireSuppression,
    row: i32,
) -> bool {
    let mut sup = suppression.write().await;
    match sup.remove(&row) {
        Some(when) => {
            when.elapsed().as_millis()
                < crate::console::snapshot_engine::CONSOLE_FIRE_SUPPRESSION_MS
        }
        None => false,
    }
}

/// Bottom-right of the Setup tab: the running version, the GitHub release-check
/// state, and a manual "Check for updates" button. The caller wraps this in a
/// right-to-left layout, so widgets are added in visual right→left order.
fn draw_version_footer(
    ui: &mut egui::Ui,
    setup: &mut SetupTabState,
    runtime: &tokio::runtime::Handle,
    ui_tx: &std::sync::mpsc::Sender<UiEvent>,
) {
    use crate::version::UpdateStatus;

    // Far right: re-check button (disabled while a check is already running).
    let checking = matches!(setup.update_status, UpdateStatus::Checking);
    if ui
        .add_enabled(
            !checking,
            theme::action_button(
                "Check for updates",
                theme::btn_neutral(),
                egui::Vec2::new(150.0, 24.0),
            ),
        )
        .on_hover_text("Check GitHub for a newer release of S21 HiJack")
        .clicked()
    {
        spawn_update_check(setup, runtime, ui_tx);
    }

    ui.add_space(8.0);

    // Check result, just left of the button.
    match setup.update_status.clone() {
        UpdateStatus::Unknown => {}
        UpdateStatus::Checking => {
            ui.label(egui::RichText::new("Checking…").color(theme::label_weak()));
        }
        UpdateStatus::UpToDate => {
            ui.label(egui::RichText::new("Up to date").color(theme::ACCENT_GREEN));
        }
        UpdateStatus::Available { version, url } => {
            if url.is_empty() {
                ui.label(
                    egui::RichText::new(format!("Update available: v{version}"))
                        .color(theme::ACCENT_ORANGE)
                        .strong(),
                );
            } else {
                ui.hyperlink_to(
                    egui::RichText::new(format!("Update available: v{version} ↗"))
                        .color(theme::ACCENT_ORANGE)
                        .strong(),
                    url,
                )
                .on_hover_text("Open the release page on GitHub");
            }
        }
        UpdateStatus::Failed(reason) => {
            // Neutral wording: covers both "offline / rate-limited" and the
            // pre-first-release "no releases yet" case without alarming the
            // operator. The specific reason is on hover.
            ui.label(egui::RichText::new("Update check unavailable").color(theme::label_weak()))
                .on_hover_text(reason);
        }
    }

    ui.add_space(12.0);

    // The running version itself, anchored furthest left of this group.
    ui.label(
        egui::RichText::new(format!("v{}", crate::version::APP_VERSION)).color(theme::label_weak()),
    )
    .on_hover_text("Running version of S21 HiJack");
}

/// Persist the current UI mode + diagnostic toggle as the application
/// default. Failure is logged at warn level — the in-memory state still
/// applies for the session.
pub(crate) fn save_app_preferences(setup: &SetupTabState) {
    let prefs = AppPreferences {
        ui_mode: Some(setup.ui_mode),
        show_diagnostics: setup.show_diagnostics,
        exclude_console_scope_from_auto_select: setup.exclude_console_scope_from_auto_select,
        select_recalled_snapshot: setup.select_recalled_snapshot,
        snapshot_sort: setup.snapshot_sort,
        send_pace_us: setup.send_pace_us,
        ui_scale: setup.ui_scale,
        color_theme: setup.color_theme,
        help_language: setup.help_language.clone(),
        window_size: setup.window_size,
        window_pos: setup.window_pos,
        last_open_dir: setup.last_open_dir.clone(),
        midi: setup.midi.clone(),
        sidecar_midi: setup.sidecar_midi.clone(),
        // Named explicitly: the operator picks this in the Setup tab, so the
        // UI's value must win over whatever the spread would reload from disk.
        console_family: Some(setup.console_family),
        // Quirk overrides still have no UI — carry the on-disk value through
        // so a hand-edited override survives a save from here.
        ..AppPreferences::load()
    };
    if let Err(e) = prefs.save() {
        tracing::warn!(error = %e, "Failed to save app preferences");
    }
}

/// Modal welcome popup shown on first launch (no `AppPreferences` on
/// disk yet). Asks the operator to pick a display mode and remembers
/// the choice for next time.
fn draw_first_run_popup(ui: &mut egui::Ui, setup: &mut SetupTabState) {
    let ctx = ui.ctx().clone();
    egui::Window::new("Welcome to S21 HiJack")
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .show(&ctx, |ui| {
            ui.set_min_width(360.0);
            ui.label(
                egui::RichText::new("Choose a display mode to get started.")
                    .strong()
                    .size(theme::FONT_SIZE_BODY),
            )
            .on_hover_help_inline(HelpKey::SetupInfoChooseMode);
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new("You can change this any time on the Setup tab.")
                    .color(theme::label_weak()),
            );
            ui.add_space(10.0);

            let descriptions = [
                (UiMode::Full, "All tabs visible — every feature available."),
                (
                    UiMode::LiveMusic,
                    "Macros, gangs, and personal monitoring. Hides the cueing tab.",
                ),
                (
                    UiMode::Theatre,
                    "Macros, gangs, cueing, and palettes. Hides the monitoring tab.",
                ),
            ];

            for (mode, desc) in descriptions {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if ui
                        .add_sized(
                            [120.0, 32.0],
                            egui::Button::new(egui::RichText::new(mode.label()).strong()),
                        )
                        .on_hover_text(help(ui_mode_help(mode)))
                        .clicked()
                    {
                        setup.ui_mode = mode;
                        setup.show_first_run_popup = false;
                        save_app_preferences(setup);
                    }
                    ui.label(egui::RichText::new(desc).color(theme::label_weak()));
                });
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::snapshot::CueList;

    /// The unsaved-changes check (audit H8) compares fingerprints of
    /// `build_show_file` output. An unchanged show must fingerprint the same
    /// Audit M4: New empties everything a show file holds. It used to clear
    /// only the cues, snapshots, macros and palettes, so the old gangs, pan
    /// link, monitor profiles and hardware setups were saved into the new show.
    #[tokio::test(flavor = "multi_thread")]
    async fn new_show_leaves_nothing_of_the_old_show() {
        use crate::model::channel::ChannelId;
        use crate::model::gang::GangGroup;
        use crate::model::monitor::MonitorClient;
        use crate::model::parameter::ParameterSection;
        use crate::model::sidecar::SidecarConfig;
        use crate::model::streamdeck::StreamDeckConfig;

        let state = Arc::new(RwLock::new(ConsoleState::new(
            crate::model::config::ConsoleConfig::default(),
        )));
        let cues = Arc::new(RwLock::new(CueManager::new(CueList::default())));
        let macros = Arc::new(RwLock::new(MacroManager::new()));
        let monitors = Arc::new(RwLock::new(MonitorManager::new()));
        let palettes = Arc::new(RwLock::new(PaletteManager::new()));
        let gangs = Arc::new(RwLock::new(GangManager::new()));
        let pan_link = Arc::new(RwLock::new(PanLinkBindings::default()));
        let stream_deck: Arc<RwLock<StreamDeckConfig>> = Arc::new(RwLock::new(Default::default()));
        let sidecar: Arc<RwLock<SidecarConfig>> = Arc::new(RwLock::new(Default::default()));

        monitors
            .write()
            .await
            .add_client(MonitorClient::new("Drums".into(), vec![1], vec![]));
        gangs.write().await.add_group(GangGroup::new(
            "Kick".into(),
            vec![ChannelId::Input(1), ChannelId::Input(2)],
            std::collections::HashSet::from([ParameterSection::FaderMutePan]),
        ));
        pan_link.write().await.active.insert((1, 2));
        stream_deck.write().await.enabled = true;
        sidecar.write().await.enabled = true;
        let safe = SharedParameterSafe::new(ParameterSafe {
            enabled: false,
            ..Default::default()
        });

        let mut setup = SetupTabState::new(
            "192.168.1.1",
            8000,
            8001,
            53000,
            OperatingMode::Mode1,
            None,
            0,
            0,
            0,
            &crate::persistence::preferences::AppPreferences::default(),
        );
        setup.show_file_path = "old.s21show".into();
        let (tx, rx) = std::sync::mpsc::channel();
        new_show(
            &mut setup,
            &state,
            &cues,
            &macros,
            &monitors,
            &palettes,
            &gangs,
            &pan_link,
            &stream_deck,
            &sidecar,
            &safe,
            &tokio::runtime::Handle::current(),
            &tx,
        );
        let events = tokio::task::spawn_blocking(move || {
            let next = || rx.recv_timeout(std::time::Duration::from_secs(2));
            (next(), next())
        })
        .await
        .unwrap();
        assert!(
            matches!(events.0, Ok(UiEvent::NewShowCreated)),
            "{events:?}"
        );
        // Autosave stays off until the UI has handled the result.
        assert!(
            matches!(events.1, Ok(UiEvent::ShowSwitchDone(_))),
            "{events:?}"
        );

        assert!(setup.show_file_path.is_empty());
        assert!(monitors.read().await.clients.is_empty());
        assert!(gangs.read().await.groups.is_empty());
        assert_eq!(*pan_link.read().await, PanLinkBindings::default());
        assert!(!stream_deck.read().await.enabled);
        assert!(!sidecar.read().await.enabled);
        assert_eq!(*safe.get(), ParameterSafe::default());
    }

    /// Audit model-persistence-3: an opened show's safe holds from the moment
    /// its cues can be fired, and neither the UI nor the backup delays it.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_opened_shows_safe_comes_with_its_cues() {
        let dir = std::env::temp_dir().join(format!("s21_safe_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("show.s21show");
        let mut show = ShowFile::new(crate::model::config::ConsoleConfig::default());
        show.parameter_safe.channel_paths.insert(
            crate::model::channel::ChannelId::Input(1),
            [crate::model::parameter::ParameterPath::Fader].into(),
        );
        let safe_of_show = show.parameter_safe.clone();
        show.save(&path).await.unwrap();

        let cues = Arc::new(RwLock::new(CueManager::new(CueList::default())));
        let safe = SharedParameterSafe::default();
        let (tx, rx) = std::sync::mpsc::channel();
        load_show_file(
            &Arc::new(RwLock::new(ConsoleState::new(Default::default()))),
            &cues,
            &Arc::new(RwLock::new(MacroManager::new())),
            &Arc::new(RwLock::new(MonitorManager::new())),
            &Arc::new(RwLock::new(PaletteManager::new())),
            &Arc::new(RwLock::new(GangManager::new())),
            &Arc::new(RwLock::new(PanLinkBindings::default())),
            &Default::default(),
            &Default::default(),
            &safe,
            &Arc::new(AtomicBool::new(true)),
            path.clone(),
            path.display().to_string(),
            &tokio::runtime::Handle::current(),
            &tx,
        );
        let backups = dir.join(".s21backups");
        tokio::task::spawn_blocking(move || {
            let next = || rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
            assert!(matches!(next(), UiEvent::ShowFileLoaded { .. }));
            // No UI has handled that event here.
            assert_eq!(*safe.get(), safe_of_show);
            assert!(matches!(next(), UiEvent::ShowSwitchDone(_)));
            // The backup still gets written.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while std::fs::read_dir(&backups).map_or(0, |d| d.count()) == 0 {
                assert!(std::time::Instant::now() < deadline, "no backup");
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        })
        .await
        .unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Audit M3: the local IP field is trimmed and validated instead of
    /// reaching an `.expect()` in the connect task.
    #[test]
    fn local_ip_field_is_trimmed_and_validated() {
        use std::net::Ipv6Addr;
        assert_eq!(bind_ip_from(""), Some(IpAddr::V4(Ipv4Addr::UNSPECIFIED)));
        assert_eq!(bind_ip_from("   "), Some(IpAddr::V4(Ipv4Addr::UNSPECIFIED)));
        assert_eq!(
            bind_ip_from(" 192.168.1.5 "),
            Some(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 5)))
        );
        // Used to panic: `format!("{ip}:{port}")` is no socket address for v6.
        assert_eq!(bind_ip_from("::1"), Some(IpAddr::V6(Ipv6Addr::LOCALHOST)));
        assert_eq!(
            SocketAddr::new(bind_ip_from("::1").unwrap(), 8000).to_string(),
            "[::1]:8000"
        );
        assert_eq!(bind_ip_from("192.168.1"), None);
        assert_eq!(bind_ip_from("console.local"), None);
    }

    /// Audit H8: the unsaved-changes check gives the same value for the same
    /// show however the managers were filled, and an edit changes it.
    #[tokio::test]
    async fn unsaved_check_is_stable_until_an_edit() {
        use crate::model::macro_def::MacroDef;

        // Everything but the macros is shared, as in the app (a fresh
        // `CueList` gets a fresh id, which *is* a different show).
        let state = Arc::new(RwLock::new(ConsoleState::new(
            crate::model::config::ConsoleConfig::default(),
        )));
        let cues = Arc::new(RwLock::new(CueManager::new(CueList::default())));
        let monitors = Arc::new(RwLock::new(MonitorManager::new()));
        let palettes = Arc::new(RwLock::new(PaletteManager::new()));
        let gangs = Arc::new(RwLock::new(GangManager::new()));
        let pan_link = Arc::new(RwLock::new(PanLinkBindings::default()));
        let stream_deck = Arc::new(RwLock::new(Default::default()));
        let sidecar = Arc::new(RwLock::new(Default::default()));
        let fingerprint = async |macros: &Arc<RwLock<MacroManager>>, console_ip: &str| {
            let conn = ConnectionSettings {
                console_ip: console_ip.into(),
                ..ConnectionSettings::default()
            };
            build_show_file(
                &state,
                &cues,
                macros,
                &monitors,
                &palettes,
                &gangs,
                &pan_link,
                &stream_deck,
                &sidecar,
                conn,
                ConsoleRecallConfig::default(),
                ParameterSafe::default(),
                None,
            )
            .await
            .edit_fingerprint()
        };

        let defs: Vec<MacroDef> = (0..8)
            .map(|i| MacroDef::new(format!("M{i}"), vec![]))
            .collect();
        let forward = Arc::new(RwLock::new(MacroManager::new()));
        let backward = Arc::new(RwLock::new(MacroManager::new()));
        for def in &defs {
            forward.write().await.macros.insert(def.id, def.clone());
        }
        for def in defs.iter().rev() {
            backward.write().await.macros.insert(def.id, def.clone());
        }

        let saved = fingerprint(&forward, "10.0.0.1").await;
        assert_eq!(fingerprint(&forward, "10.0.0.1").await, saved);
        assert_eq!(fingerprint(&backward, "10.0.0.1").await, saved);
        // The console IP is kept only in the show (audit R4).
        assert_ne!(fingerprint(&forward, "192.168.1.5").await, saved);

        let extra = MacroDef::new("Extra".into(), vec![]);
        forward.write().await.macros.insert(extra.id, extra);
        assert_ne!(fingerprint(&forward, "10.0.0.1").await, saved);
    }

    /// The sentinel rule the family selector applies: re-stock a port field
    /// only where it still holds the outgoing family's stock value.
    fn restock(
        from: crate::model::family::ConsoleFamily,
        to: crate::model::family::ConsoleFamily,
        ports: (&str, &str),
    ) -> (String, String) {
        let (prev_console, prev_local) = family_stock_ports(from);
        let (next_console, next_local) = family_stock_ports(to);
        let console = if ports.0 == prev_console {
            next_console
        } else {
            ports.0.to_string()
        };
        let local = if ports.1 == prev_local {
            next_local
        } else {
            ports.1.to_string()
        };
        (console, local)
    }

    #[test]
    fn switching_family_restocks_only_untouched_ports() {
        use crate::model::family::ConsoleFamily::{Quantum, SSeries};

        // Stock S-series pair follows the family across.
        assert_eq!(
            restock(SSeries, Quantum, ("8000", "8001")),
            ("8000".to_string(), "9000".to_string())
        );
        // …and back again, losslessly.
        assert_eq!(
            restock(Quantum, SSeries, ("8000", "9000")),
            ("8000".to_string(), "8001".to_string())
        );
        // An operator-entered local port survives the switch untouched, even
        // though the console port beside it is still stock and does move.
        assert_eq!(
            restock(SSeries, Quantum, ("8000", "9999")),
            ("8000".to_string(), "9999".to_string())
        );
        // Both edited: nothing is rewritten.
        assert_eq!(
            restock(SSeries, Quantum, ("7000", "7001")),
            ("7000".to_string(), "7001".to_string())
        );
    }

    #[test]
    fn pad_families_stock_the_profile_external_control_ports() {
        use crate::model::family::{ConsoleFamily, ConsoleProfile};

        // The desk's External Control page is configured Send=9000 /
        // Receive=8000 from the console's point of view, so we send to 8000
        // and listen on 9000. Pin it to the profile so the two cannot drift.
        for family in [ConsoleFamily::SdRange, ConsoleFamily::Quantum] {
            let profile = ConsoleProfile::for_family(family);
            let (console_port, local_port) = family_stock_ports(family);
            assert_eq!(console_port, profile.default_pad_send_port.to_string());
            assert_eq!(local_port, profile.default_pad_receive_port.to_string());
        }
    }

    #[test]
    fn first_two_octets_match_under_slash_16() {
        assert!(first_two_octets_match("192.168.1.1", "192.168.5.42"));
        assert!(first_two_octets_match("10.0.5.20", "10.0.99.1"));
        assert!(!first_two_octets_match("192.168.1.1", "10.0.0.1"));
        assert!(!first_two_octets_match("192.168.1.1", "192.169.1.1"));
        // Garbage / partial input → no match.
        assert!(!first_two_octets_match("not-an-ip", "192.168.1.1"));
        assert!(!first_two_octets_match("", "192.168.1.1"));
    }

    #[test]
    fn align_first_three_octets_preserves_last() {
        assert_eq!(
            align_first_three_octets("192.168.1.1", "10.0.5.20"),
            "10.0.5.1"
        );
        assert_eq!(
            align_first_three_octets("192.168.1.42", "172.16.99.1"),
            "172.16.99.42"
        );
        // No-op when source already matches.
        assert_eq!(
            align_first_three_octets("192.168.1.1", "192.168.1.10"),
            "192.168.1.1"
        );
        // Bad input → return target unchanged.
        assert_eq!(align_first_three_octets("garbage", "10.0.0.1"), "garbage");
        assert_eq!(
            align_first_three_octets("192.168.1.1", "garbage"),
            "192.168.1.1"
        );
    }

    #[test]
    fn ensure_show_file_extension_appends_when_missing() {
        let mut p = "/tmp/mygig".to_string();
        ensure_show_file_extension(&mut p);
        assert_eq!(p, "/tmp/mygig.s21show");
    }

    #[test]
    fn ensure_show_file_extension_keeps_s21show() {
        let mut p = "/tmp/mygig.s21show".to_string();
        ensure_show_file_extension(&mut p);
        assert_eq!(p, "/tmp/mygig.s21show");
    }

    #[test]
    fn ensure_show_file_extension_keeps_legacy_json() {
        // Re-saving over a legacy JSON file keeps the .json extension
        // — no surprise renames.
        let mut p = "/tmp/oldshow.json".to_string();
        ensure_show_file_extension(&mut p);
        assert_eq!(p, "/tmp/oldshow.json");
    }

    #[test]
    fn ensure_show_file_extension_handles_uppercase() {
        let mut p = "/tmp/Show.S21SHOW".to_string();
        ensure_show_file_extension(&mut p);
        assert_eq!(p, "/tmp/Show.S21SHOW");
    }

    #[test]
    fn ensure_show_file_extension_empty_is_noop() {
        let mut p = String::new();
        ensure_show_file_extension(&mut p);
        assert!(p.is_empty());
    }

    #[test]
    fn ensure_show_file_extension_unknown_extension_appends() {
        // A weird extension (.txt) gets `.s21show` appended on top.
        let mut p = "/tmp/notes.txt".to_string();
        ensure_show_file_extension(&mut p);
        assert_eq!(p, "/tmp/notes.txt.s21show");
    }

    // ── Following the desk ──────────────────────────────────────────

    use crate::model::channel::ChannelId;
    use crate::model::palette::ChannelPalette;
    use crate::model::parameter::{
        PaletteKind, ParameterAddress, ParameterPath, ParameterSection, ParameterValue,
        TimingCategory,
    };
    use crate::model::snapshot::{
        CategoryTiming, ChannelScope, Cue, ScopeTemplate, Snapshot, SnapshotData, SnapshotKind,
    };
    use rosc::{OscMessage, OscPacket, OscType};
    use std::time::{Duration, Instant};

    /// A loopback stand-in for the desk, with the app connected to it through
    /// the real `start_connection` in Console→App follow.
    struct FakeDesk {
        socket: Arc<tokio::net::UdpSocket>,
        app: SocketAddr,
        received: Arc<std::sync::Mutex<Vec<(Instant, String, Vec<OscType>)>>>,
        palettes: Arc<RwLock<PaletteManager>>,
        cues: Arc<RwLock<CueManager>>,
        token: Option<CancellationToken>,
        pending: Arc<std::sync::Mutex<Option<crate::ui::PendingEngines>>>,
    }

    impl Drop for FakeDesk {
        fn drop(&mut self) {
            if let Some(t) = self.token.take() {
                t.cancel();
            }
        }
    }

    impl FakeDesk {
        async fn connect(cue_mgr: CueManager, palette_mgr: PaletteManager) -> Self {
            let socket = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
            let app = std::net::UdpSocket::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap();
            let received = Arc::new(std::sync::Mutex::new(Vec::new()));
            {
                let (socket, received) = (socket.clone(), received.clone());
                tokio::spawn(async move {
                    let mut buf = [0u8; 65536];
                    while let Ok((n, _)) = socket.recv_from(&mut buf).await {
                        if let Ok((_, OscPacket::Message(m))) = rosc::decoder::decode_udp(&buf[..n])
                        {
                            received
                                .lock()
                                .unwrap()
                                .push((Instant::now(), m.addr, m.args));
                        }
                    }
                });
            }
            let mut setup = SetupTabState::new(
                "127.0.0.1",
                socket.local_addr().unwrap().port(),
                app.port(),
                0,
                OperatingMode::Mode1,
                None,
                0,
                0,
                0,
                &AppPreferences::default(),
            );
            setup.web_port = String::new();
            let state = Arc::new(RwLock::new(ConsoleState::new(
                crate::model::config::ConsoleConfig::default(),
            )));
            let cues = Arc::new(RwLock::new(cue_mgr));
            let palettes = Arc::new(RwLock::new(palette_mgr));
            let pending = Arc::new(std::sync::Mutex::new(None));
            let dispatcher = crate::console::trigger_dispatcher::TriggerDispatcher::new(
                crate::console::midi_engine::MidiEngine::new(),
                cues.clone(),
                None,
            );
            let (tx, _rx) = std::sync::mpsc::channel();
            let mut token = None;
            start_connection(
                &mut setup,
                &state,
                &cues,
                &Arc::new(RwLock::new(MacroManager::new())),
                &Arc::new(RwLock::new(MonitorManager::new())),
                &palettes,
                &Arc::new(RwLock::new(GangManager::new())),
                &Arc::new(RwLock::new(PanLinkBindings::default())),
                &Arc::new(AtomicBool::new(false)),
                &Arc::new(AtomicBool::new(false)),
                &SharedSyncDirection::new(SnapshotSyncDirection::ConsoleToApp),
                &SharedParameterSafe::default(),
                &Arc::new(RwLock::new(DirtyTracker::new())),
                &Arc::new(RwLock::new(None)),
                &pending,
                &dispatcher,
                &Arc::new(AtomicBool::new(false)),
                &mut token,
                &OscLog::new(),
                &Arc::new(std::sync::atomic::AtomicU64::new(0)),
                &ProgressBars::default(),
                &tokio::runtime::Handle::current(),
                &tx,
                &Arc::new(std::sync::OnceLock::new()),
            );
            assert!(token.is_some(), "{:?}", setup.show_file_path);
            let desk = Self {
                socket,
                app,
                received,
                palettes,
                cues,
                token,
                pending,
            };
            desk.wait_for(Duration::from_secs(5), |p, _| {
                p == "/console/channel/counts"
            })
            .await
            .expect("the app connected");
            let counts = [48, 16, 8, 10, 8, 1].map(OscType::Int).to_vec();
            desk.send("/console/channel/counts", counts).await;
            desk.wait_for(Duration::from_secs(5), |p, _| p == "/console/resend")
                .await
                .expect("the app asked for the dump");
            tokio::time::sleep(Duration::from_millis(200)).await;
            desk
        }

        async fn send(&self, path: &str, args: Vec<OscType>) {
            let packet = OscPacket::Message(OscMessage {
                addr: path.into(),
                args,
            });
            self.socket
                .send_to(&rosc::encoder::encode(&packet).unwrap(), self.app)
                .await
                .unwrap();
        }

        async fn send_param(&self, addr: &ParameterAddress, db: f32) {
            let (path, args) =
                crate::osc::encode::encode_parameter(addr, &ParameterValue::Float(db)).unwrap();
            self.send(&path, args).await;
        }

        /// NEXT on the desk: it reports the memory it has loaded.
        async fn go(&self, row: i32) -> Instant {
            self.received.lock().unwrap().clear();
            self.send("/digico/snapshots/fire", vec![OscType::Int(row)])
                .await;
            Instant::now()
        }

        async fn wait_for(
            &self,
            limit: Duration,
            want: impl Fn(&str, &[OscType]) -> bool,
        ) -> Option<Instant> {
            let end = Instant::now() + limit;
            loop {
                let hit = self
                    .received
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|(_, p, a)| want(p, a))
                    .map(|(t, _, _)| *t);
                if hit.is_some() || Instant::now() > end {
                    return hit;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }

        /// How long after `from` the desk got `addr` = `db`.
        async fn landed(
            &self,
            from: Instant,
            limit: Duration,
            addr: &ParameterAddress,
            db: f32,
        ) -> Option<Duration> {
            let (path, _) =
                crate::osc::encode::encode_parameter(addr, &ParameterValue::Float(db)).unwrap();
            self.wait_for(limit, |p, a| {
                p == path && matches!(a, [OscType::Float(v)] if (v - db).abs() < 0.01)
            })
            .await
            .map(|t| t.duration_since(from))
        }
    }

    fn input(ch: u16, parameter: ParameterPath) -> ParameterAddress {
        ParameterAddress {
            channel: ChannelId::Input(ch),
            parameter,
        }
    }

    /// Snapshot setting one fader, faded over `fade` seconds if non-zero.
    fn one_fader(name: &str, ch: u16, db: f32, fade: f32) -> Snapshot {
        let mut scope = ChannelScope::from_sections(
            ChannelId::Input(ch),
            std::collections::HashSet::from([ParameterSection::FaderMutePan]),
        );
        if fade > 0.0 {
            scope.category_timings.insert(
                TimingCategory::Fader,
                CategoryTiming {
                    pre_wait_secs: 0.0,
                    fade_time_secs: fade,
                },
            );
        }
        Snapshot::new(
            name.into(),
            ScopeTemplate::new(name.into(), vec![scope]),
            SnapshotData {
                values: std::collections::HashMap::from([(
                    input(ch, ParameterPath::Fader),
                    ParameterValue::Float(db),
                )]),
            },
            SnapshotKind::ApplyOnSave,
        )
    }

    /// Cue list where cue `n` sits on desk memory `n` and recalls snapshot `n`.
    fn cues_on_rows(snaps: Vec<Snapshot>) -> CueManager {
        let mut mgr = CueManager::new(CueList::default());
        for (i, snap) in snaps.into_iter().enumerate() {
            let mut cue = Cue::new(i as f32 + 1.0, snap.name.clone()).with_snapshot_id(snap.id);
            cue.console_snapshot = Some(i as i32 + 1);
            mgr.add_snapshot(snap);
            mgr.add_cue(cue);
        }
        mgr
    }

    /// Desk NEXT for cue 1, NEXT again 700 ms later for cue 2. Returns how
    /// long after the second press cue 2's fader and trigger went out, how many
    /// cue 1 fade steps followed it, and the current cue 300 ms after it.
    async fn follow_two_rows(fade: f32) -> (Duration, Duration, usize, Option<f32>) {
        use crate::model::cue_trigger::{CueTrigger, TriggerAction};
        let qlab = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut mgr = cues_on_rows(vec![
            one_fader("One", 1, -30.0, fade),
            one_fader("Two", 2, -7.0, 0.0),
        ]);
        mgr.cue_list.cues[1]
            .triggers
            .push(CueTrigger::new(TriggerAction::Osc {
                target_id: None,
                host: Some("127.0.0.1".into()),
                port: Some(qlab.local_addr().unwrap().port()),
                path: "/go".into(),
                args: vec![],
            }));
        let desk = FakeDesk::connect(mgr, PaletteManager::new()).await;
        for ch in [1, 2] {
            desk.send_param(&input(ch, ParameterPath::Fader), 0.0).await;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;

        desk.go(1).await;
        desk.wait_for(Duration::from_secs(1), |p, _| p == "/channel/1/fader")
            .await
            .expect("control: cue 1 is recalled");
        tokio::time::sleep(Duration::from_millis(700)).await;

        let pressed = desk.go(2).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let current = desk.cues.read().await.current_cue().map(|c| c.cue_number);
        let mut buf = [0u8; 64];
        tokio::time::timeout(Duration::from_secs(10), qlab.recv(&mut buf))
            .await
            .expect("cue 2's trigger goes out")
            .unwrap();
        let trigger = pressed.elapsed();
        let fader = desk
            .landed(
                pressed,
                Duration::from_secs(10),
                &input(2, ParameterPath::Fader),
                -7.0,
            )
            .await
            .expect("cue 2 is recalled in the end");
        let stale = desk
            .received
            .lock()
            .unwrap()
            .iter()
            .filter(|(t, p, _)| {
                p == "/channel/1/fader" && t.duration_since(pressed) > Duration::from_millis(200)
            })
            .count();
        (fader, trigger, stale, current)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn desk_go_during_a_fade_is_followed_at_once() {
        let control = follow_two_rows(0.0).await;
        println!("control, cue 1 instant: {control:?}");
        assert!(
            control.0 < Duration::from_millis(300),
            "control {control:?}"
        );
        assert_eq!(control.3, Some(2.0));

        let faded = follow_two_rows(4.0).await;
        assert!(
            faded.0 < Duration::from_secs(1) && faded.1 < Duration::from_secs(1),
            "desk GO 0.7 s into a 4 s fade: (cue 2 fader delay, trigger delay, late cue 1 \
             fade steps, current cue 0.3 s after GO) = {faded:?}; with an instant cue 1: {control:?}"
        );
    }

    /// Follows desk memories 1 and 2, whose snapshots link one EQ palette, and
    /// says how long after memory 2 the palette was sent again, if it was.
    /// `forget` drops the engine's last-sent record in between.
    async fn follow_shared_palette(forget: bool) -> Option<Duration> {
        let eq = input(5, ParameterPath::EqBandGain(1));
        let mut palette_mgr = PaletteManager::new();
        let palette = ChannelPalette::new(
            "Vox EQ".into(),
            ChannelId::Input(5),
            &[PaletteKind::Eq],
            std::collections::HashMap::from([(
                ParameterPath::EqBandGain(1),
                ParameterValue::Float(3.0),
            )]),
        );
        let (pid, rev) = (palette.id, palette.content_rev());
        palette_mgr.add_palette(palette);
        let mut a = one_fader("A", 1, -5.0, 0.0);
        let mut b = one_fader("B", 2, -7.0, 0.0);
        for snap in [&mut a, &mut b] {
            snap.palette_refs
                .insert((ChannelId::Input(5), PaletteKind::Eq), pid);
        }
        let desk = FakeDesk::connect(cues_on_rows(vec![a, b]), palette_mgr).await;
        let limit = Duration::from_secs(2);

        // Memory 1 loads with an old EQ; following it sends A and the palette.
        let t = desk.go(1).await;
        desk.send_param(&eq, -9.0).await;
        assert!(
            desk.landed(t, limit, &eq, 3.0).await.is_some(),
            "control: the first recall sends the palette"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        if forget {
            let slot = desk.pending.lock().unwrap();
            slot.as_ref()
                .unwrap()
                .snapshot_engine
                .clear_last_sent_palettes();
        }

        // Memory 2 loads, again with an old EQ of its own.
        let t = desk.go(2).await;
        desk.send_param(&eq, -6.0).await;
        assert!(
            desk.landed(t, limit, &input(2, ParameterPath::Fader), -7.0)
                .await
                .is_some(),
            "control: B was recalled"
        );
        assert_eq!(
            desk.palettes.read().await.palettes[&pid].content_rev(),
            rev,
            "control: the palette itself is unchanged"
        );
        desk.landed(t, limit, &eq, 3.0).await
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn follow_resends_a_palette_the_desk_overwrote() {
        let control = follow_shared_palette(true).await;
        assert!(
            control.is_some(),
            "control: sent once the last-sent record is cleared"
        );
        let real = follow_shared_palette(false).await;
        assert!(
            real.is_some(),
            "memory 2 put EQ gain -6 on the desk and B links the +3 palette, but the app \
             did not send it within 2 s ({real:?}); with the record cleared: {control:?}"
        );
    }

    /// A UDP port nothing listens on.
    async fn free_port() -> u16 {
        let probe = tokio::net::UdpSocket::bind("0.0.0.0:0").await.unwrap();
        probe.local_addr().unwrap().port()
    }

    /// Setup for a connection that needs no desk, in `mode`.
    async fn deskless_setup(mode: OperatingMode) -> SetupTabState {
        let mut setup = SetupTabState::new(
            "127.0.0.1",
            9,
            0,
            free_port().await,
            mode,
            None,
            9,
            free_port().await,
            0,
            &AppPreferences::default(),
        );
        setup.web_port.clear();
        setup
    }

    /// Connect with the GUI's `start_connection`, send `/cue/go` from this
    /// machine to `cue_dest` at the trigger port, and say whether it moved the
    /// cue pointer. `nic`: what picking an entry in the interface list stores.
    async fn go_reaches_the_app(
        nic: Option<&net_interfaces::NetInterface>,
        cue_dest: IpAddr,
        offline: bool,
    ) -> bool {
        let mut setup = deskless_setup(OperatingMode::Mode1).await;
        if let Some(nic) = nic {
            setup.local_ip = nic.ip.to_string();
            setup.interface_name = Some(nic.name.clone());
            setup.console_ip = nic.ip.to_string();
        }
        connect_and_go(setup, Default::default(), cue_dest, offline)
            .await
            .0
    }

    /// The same for any Setup, with the show's console `config`. Also returns
    /// the engines the connection handed to the UI.
    async fn connect_and_go(
        mut setup: SetupTabState,
        config: crate::model::config::ConsoleConfig,
        cue_dest: IpAddr,
        offline: bool,
    ) -> (bool, Option<crate::ui::PendingEngines>) {
        use crate::console::midi_engine::MidiEngine;
        use crate::console::trigger_dispatcher::TriggerDispatcher;
        use crate::model::snapshot::Cue;
        use tokio::net::UdpSocket;

        let cues = Arc::new(RwLock::new(CueManager::new(CueList::default())));
        cues.write().await.add_cue(Cue::new(1.0, "one".into()));
        let trigger_port: u16 = setup.trigger_port.parse().unwrap();
        let pending = Arc::new(std::sync::Mutex::new(None));

        let (tx, rx) = std::sync::mpsc::channel();
        let mut cancel = None;
        start_connection(
            &mut setup,
            &Arc::new(RwLock::new(ConsoleState::new(config))),
            &cues,
            &Arc::new(RwLock::new(MacroManager::new())),
            &Arc::new(RwLock::new(MonitorManager::new())),
            &Arc::new(RwLock::new(PaletteManager::new())),
            &Arc::new(RwLock::new(GangManager::new())),
            &Arc::new(RwLock::new(PanLinkBindings::default())),
            &Arc::new(AtomicBool::new(offline)),
            &Arc::new(AtomicBool::new(false)),
            &Default::default(),
            &Default::default(),
            &Arc::new(RwLock::new(DirtyTracker::new())),
            &Arc::new(RwLock::new(None)),
            &pending,
            &TriggerDispatcher::new(MidiEngine::new(), cues.clone(), None),
            &Arc::new(AtomicBool::new(false)),
            &mut cancel,
            &OscLog::new(),
            &Arc::new(std::sync::atomic::AtomicU64::new(0)),
            &ProgressBars::new(),
            &tokio::runtime::Handle::current(),
            &tx,
            &Arc::new(std::sync::OnceLock::new()),
        );
        // Up, and without an error about the listener.
        tokio::task::spawn_blocking(move || {
            loop {
                let event = match rx.recv_timeout(std::time::Duration::from_secs(5)) {
                    Ok(UiEvent::OfConnection { event, .. }) => Ok(*event),
                    event => event,
                };
                match event {
                    Ok(UiEvent::ConnectionEstablished { .. }) => break,
                    Ok(
                        e @ (UiEvent::TriggerListenerFailed(_) | UiEvent::ConnectionFailed { .. }),
                    ) => {
                        panic!("setup: {e:?}")
                    }
                    Ok(_) => {}
                    Err(e) => panic!("setup: not connected: {e}"),
                }
            }
        })
        .await
        .unwrap();

        // As GoDotClient and QLab do: an unspecified-source socket.
        let peer = UdpSocket::bind("0.0.0.0:0").await.unwrap();
        let go = rosc::encoder::encode(&rosc::OscPacket::Message(rosc::OscMessage {
            addr: "/cue/go".into(),
            args: vec![],
        }))
        .unwrap();
        peer.send_to(&go, (cue_dest, trigger_port)).await.unwrap();
        let mut moved = false;
        for _ in 0..40 {
            moved = cues.read().await.current_cue_number() == Some(1.0);
            if moved {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        cancel.unwrap().cancel();
        let engines = pending.lock().unwrap().take();
        (moved, engines)
    }

    /// Audit x-gaps-2: the GUI ignored the allowlist, web port and Go.dot
    /// flags. An allowlist must restrict also once a show without one is open,
    /// and isn't saved in that show.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn network_flags_count_in_the_gui() {
        let mut setup = deskless_setup(OperatingMode::Mode1).await;
        let flags = CliOverrides {
            web_port: Some(0),
            godot_ip: Some("10.0.0.9".into()),
            godot_port: Some(9011),
            ..Default::default()
        };
        setup.web_port = "8080".into();
        apply_cli_overrides(&mut setup, flags);
        assert_eq!(setup.web_port, "");
        assert_eq!((&*setup.godot_ip, &*setup.godot_port), ("10.0.0.9", "9011"));

        let local = IpAddr::V4(Ipv4Addr::LOCALHOST);
        for (allowed, moves) in [("127.0.0.0/8", true), ("10.255.0.0/16", false)] {
            let mut setup = deskless_setup(OperatingMode::Mode1).await;
            setup.cli_allowlists = CliAllowlists {
                trigger: vec![allowed.into()],
                ..Default::default()
            };
            let mut show = connection_settings_from_setup(&setup, false, Default::default());
            show.trigger_allow_cidrs = vec!["192.0.2.0/24".into()];
            apply_connection_settings(&mut setup, &show);
            let saved = connection_settings_from_setup(&setup, false, Default::default());
            assert_eq!(saved.trigger_allow_cidrs, show.trigger_allow_cidrs);
            show.trigger_allow_cidrs.clear();
            apply_connection_settings(&mut setup, &show);
            let (moved, _) = connect_and_go(setup, Default::default(), local, false).await;
            assert_eq!(moved, moves, "{allowed}");
        }
    }

    /// Audit console-link-5: in Mode 2, GO and the trigger port waited ten
    /// seconds for the iPad handshake. `connect_and_go` allows five.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mode_2_takes_cues_before_the_ipad_handshake_is_over() {
        let setup = deskless_setup(OperatingMode::Mode2).await;
        let local = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let (moved, engines) = connect_and_go(setup, Default::default(), local, false).await;
        assert!(moved);
        assert!(engines.unwrap().ipad_sender.is_some());
    }

    /// Audit ui-main-3: a show saved for a Quantum kept every write off GP
    /// OSC on an S21 connection.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_family_set_here_wins_over_the_shows() {
        use crate::model::family::ConsoleFamily;
        let setup = deskless_setup(OperatingMode::Mode1).await;
        assert_eq!(setup.console_family, ConsoleFamily::SSeries);
        let config = crate::model::config::ConsoleConfig {
            family: ConsoleFamily::Quantum,
            ..Default::default()
        };
        let local = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let (_, engines) = connect_and_go(setup, config, local, false).await;
        let engines = engines.unwrap();
        assert!(engines.console_tx.has_gp());
        assert_eq!(
            engines.daemon.state.read().await.config.family,
            ConsoleFamily::SSeries
        );
    }

    /// Audit console-link-7: two equal local ports used to share the packets.
    #[test]
    fn equal_local_ports_are_found() {
        let ports = [("a", 8001), ("b", 0), ("c", 0), ("d", 8021)];
        assert_eq!(same_port_twice(&ports), None);
        let ports = [("a", 8001), ("b", 8021), ("c", 0), ("d", 8021)];
        assert_eq!(same_port_twice(&ports), Some(("b", "d", 8021)));
    }

    /// Audit model-persistence-2 and ui-main-4: a show's blank and 0 fields
    /// replace the previous show's, and the interface goes with its address.
    #[tokio::test]
    async fn a_shows_blank_connection_fields_are_taken() {
        let mut setup = deskless_setup(OperatingMode::Mode1).await;
        setup.monitor_port = "8025".into();
        setup.qlab_ip = "10.0.0.1".into();
        setup.godot_ip = "10.0.0.2".into();
        setup.ipad_ip = "10.0.0.3".into();
        setup.local_ip = "10.0.0.4".into();
        setup.interface_name = Some("eth9".into());
        setup.console_ip = "10.0.0.5".into();
        let mut conn =
            connection_settings_from_setup(&setup, false, SnapshotSyncDirection::default());

        apply_connection_settings(&mut setup, &conn);
        assert_eq!(setup.interface_name.as_deref(), Some("eth9"));

        conn.monitor_port = 0;
        for ip in [
            &mut conn.qlab_ip,
            &mut conn.godot_ip,
            &mut conn.ipad_ip,
            &mut conn.local_ip,
            &mut conn.console_ip,
        ] {
            ip.clear();
        }
        apply_connection_settings(&mut setup, &conn);
        assert_eq!(setup.monitor_port, "");
        assert_eq!(setup.qlab_ip, "");
        assert_eq!(setup.godot_ip, "");
        assert_eq!(setup.ipad_ip, "");
        assert_eq!(setup.local_ip, "");
        assert_eq!(setup.interface_name, None);
        // There is no connecting without one.
        assert_eq!(setup.console_ip, "10.0.0.5");
        // And a Save writes them back as they were.
        let saved = connection_settings_from_setup(&setup, false, SnapshotSyncDirection::default());
        assert_eq!((saved.monitor_port, saved.qlab_ip.as_str()), (0, ""));

        conn.local_ip = "10.0.1.4".into();
        setup.interface_name = Some("eth9".into());
        apply_connection_settings(&mut setup, &conn);
        assert_eq!(
            (setup.local_ip.as_str(), setup.interface_name),
            ("10.0.1.4", None)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn offline_mode_ignores_an_incoming_go() {
        let local = IpAddr::V4(Ipv4Addr::LOCALHOST);
        assert!(go_reaches_the_app(None, local, false).await, "control");
        assert!(!go_reaches_the_app(None, local, true).await);
    }

    /// Audit osc-integration-1: a cue from QLab or Go.dot on this computer
    /// (the default address, 127.0.0.1) arrives whichever interface is picked.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn local_cues_arrive_with_an_interface_picked() {
        // Where the app talks to Go.dot by default.
        let local = crate::osc::godot_client::godot_addr("", 8010).unwrap().ip();
        assert_eq!(local, IpAddr::V4(Ipv4Addr::LOCALHOST));
        let nics = net_interfaces::list_interfaces();
        let Some(nic) = nics.first() else {
            return; // no network on this machine
        };

        assert!(
            go_reaches_the_app(None, local, false).await,
            "control: All interfaces"
        );
        let own_ip = go_reaches_the_app(Some(nic), IpAddr::V4(nic.ip), false).await;
        assert!(own_ip, "control: the picked address");
        let on_loopback = go_reaches_the_app(Some(nic), local, false).await;
        assert!(
            on_loopback,
            "/cue/go to {local} was lost with {} picked",
            nic.label()
        );
    }
}
