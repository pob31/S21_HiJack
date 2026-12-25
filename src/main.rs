// Many of the daemon's public APIs (engine getters, manager helpers,
// config builders) are deliberately exposed but not yet called from
// internal code — the UI / CLI surface drives them on demand. Removing
// this global allow surfaces ~34 warnings across 23 modules; per-item
// triage is tracked under audit finding M3 in
// `Documentation/AUDIT_2026-04-27.md` and `Documentation/todo.md` §7.
#![allow(dead_code)]
// On Windows, a Rust binary defaults to the "console" subsystem, so launching
// the GUI also pops a terminal window. Mark RELEASE builds as the "windows"
// (GUI) subsystem so no console appears — logs already go to a rotating file
// (see `logging`), not the console, so nothing is lost; the command-line modes
// get one from `win_console`. Debug builds keep the console so `cargo run`
// still shows stdout/tracing during development. No-op on macOS / Linux, which
// have no such subsystem concept.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod console;
mod logging;
mod model;
mod osc;
mod persistence;
mod platform;
mod session;
mod ui;
mod version;
mod web;
#[cfg(windows)]
mod win_console;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

use clap::{CommandFactory, FromArgMatches, Parser};
use tokio::sync::RwLock;
use tracing::{error, info, warn};

use console::connection::ConnectionManager;
use console::cue_manager::CueManager;
use console::gang_engine::GangEngine;
use console::gang_manager::GangManager;
use console::ipad_connection;
use console::macro_actions::{CueingTarget, HeadlessActions};
use console::macro_engine::MacroEngine;
use console::macro_manager::MacroManager;
use console::monitor_engine::MonitorEngine;
use console::monitor_manager::MonitorManager;
use console::palette_manager::PaletteManager;
use console::pan_link_engine::PanLinkEngine;
use console::snapshot_engine::SnapshotEngine;
use model::operating_mode::OperatingMode;
use model::snapshot::CueList;
use osc::monitor_server::MonitorServer;
use osc::trigger_listener::TriggerListener;
use persistence::preferences::AppPreferences;

/// DiGiCo S21/S31 Snapshot Manager Daemon
#[derive(Parser, Debug)]
#[command(name = "s21_hijack", version, about)]
struct Args {
    /// Print the English help-bubble template as JSON (for translators to
    /// redirect into a `locales/<code>.json` file) and exit.
    #[arg(long)]
    dump_help_template: bool,

    /// Write a printable HTML report of a console session file (S21/S31
    /// `.session`, SD or Quantum `.ses`) and exit.
    #[arg(long, value_name = "SESSION")]
    session_report: Option<PathBuf>,

    /// Where `--session-report` writes (default: `<session>_report.html`
    /// next to the session file).
    #[arg(long, value_name = "HTML", requires = "session_report")]
    out: Option<PathBuf>,

    /// Print a console session file as JSON and exit.
    #[arg(long, value_name = "SESSION")]
    dump_session: Option<PathBuf>,

    /// With `--dump-session`: also list the fields that are not decoded yet.
    #[arg(long, requires = "dump_session")]
    raw: bool,

    /// Console IP address
    #[arg(long, default_value = "192.168.1.1")]
    console_ip: String,

    /// Console GP OSC port
    #[arg(long, default_value_t = 8000)]
    console_port: u16,

    /// Local UDP port to bind
    #[arg(long, default_value_t = 8001)]
    local_port: u16,

    /// QLab trigger listener port
    #[arg(long, default_value_t = 53001)]
    trigger_port: u16,

    /// Console iPad protocol port (send target). Overrides --ipad-port.
    #[arg(long)]
    ipad_send_port: Option<u16>,

    /// Local iPad receive port (listen on). Overrides --ipad-port.
    #[arg(long)]
    ipad_receive_port: Option<u16>,

    /// Legacy: single iPad port (used for both send/receive if split args not set)
    #[arg(long, default_value_t = 0)]
    ipad_port: u16,

    /// iPad device IP address (for Mode 3 proxy; optional for Mode 2)
    #[arg(long)]
    ipad_ip: Option<String>,

    /// Operating mode: mode1, mode2, mode3
    #[arg(long, default_value = "mode1")]
    mode: String,

    /// Monitor server port (0 = disabled, default 8025 for autodiscovery)
    #[arg(long, default_value_t = 8025)]
    monitor_port: u16,

    /// Repeatable: source-IP CIDR allowed to talk to the monitor server
    /// (e.g. `192.168.10.0/24`). Empty = accept all.
    #[arg(long = "monitor-allow-cidr")]
    monitor_allow_cidrs: Vec<String>,

    /// Repeatable: source-IP CIDR allowed to talk to the trigger listener.
    /// Empty = accept all.
    #[arg(long = "trigger-allow-cidr")]
    trigger_allow_cidrs: Vec<String>,

    /// Web monitor server port (0 = disabled, default 8080). Serves the
    /// browser-based personal-monitoring surface over HTTP/WebSocket.
    #[arg(long, default_value_t = 8080)]
    web_port: u16,

    /// Repeatable: source-IP CIDR allowed to reach the web monitor server
    /// (e.g. `192.168.10.0/24`). Empty = accept all. LAN use only.
    #[arg(long = "web-allow-cidr")]
    web_allow_cidrs: Vec<String>,

    /// Go.dot's IP, when the show's cueing system is Go.dot. Overrides the
    /// one saved in the show.
    #[arg(long)]
    godot_ip: Option<String>,

    /// Go.dot's OSC port, when the show's cueing system is Go.dot.
    /// Overrides the one saved in the show.
    #[arg(long)]
    godot_port: Option<u16>,

    /// Run in headless mode (no UI, daemon only)
    #[arg(long)]
    headless: bool,

    /// Optional show-file path to load on startup. The OS file
    /// associations (Linux .desktop / Windows .reg / macOS Info.plist)
    /// invoke the binary with this positional argument so
    /// double-clicking a `.s21show` file in a file manager opens it
    /// in the app.
    #[arg(value_name = "SHOW_FILE")]
    show_file: Option<PathBuf>,
}

impl Args {
    /// Resolve effective iPad send port (console's iPad listening port).
    fn effective_ipad_send_port(&self) -> u16 {
        self.ipad_send_port.unwrap_or(self.ipad_port)
    }

    /// Resolve effective iPad receive port (our local listen port).
    fn effective_ipad_receive_port(&self) -> u16 {
        self.ipad_receive_port.unwrap_or(self.ipad_port)
    }

    /// Whether this run talks to the terminal rather than opening the window.
    fn uses_console(&self) -> bool {
        self.headless
            || self.dump_help_template
            || self.dump_session.is_some()
            || self.session_report.is_some()
    }

    /// The source allowlists for the GUI. Headless reads the flags itself.
    fn cli_allowlists(&self) -> ui::setup_tab::CliAllowlists {
        ui::setup_tab::CliAllowlists {
            monitor: self.monitor_allow_cidrs.clone(),
            trigger: self.trigger_allow_cidrs.clone(),
            web: self.web_allow_cidrs.clone(),
        }
    }
}

/// Print a command-line error, `--help` or `--version`, and exit.
fn exit_with(e: clap::Error) -> ! {
    #[cfg(windows)]
    win_console::attach(false);
    e.exit()
}

fn main() {
    let matches = Args::command()
        .try_get_matches()
        .unwrap_or_else(|e| exit_with(e));
    let args = Args::from_arg_matches(&matches).unwrap_or_else(|e| exit_with(e));
    #[cfg(windows)]
    if args.uses_console() {
        win_console::attach(args.headless);
    }
    let cli_overrides = cli_overrides(&args, &matches);

    // Translator helper: print the English help-bubble template as JSON and
    // exit before any logging, so stdout carries only the template — redirect
    // it into a `locales/<code>.json` file, set `_name`, and translate values.
    if args.dump_help_template {
        println!("{}", ui::help::english_template_json());
        return;
    }

    // Console session files: one-shot commands that exit before logging, so
    // stdout carries only their output.
    if let Some(path) = &args.dump_session {
        let opts = session::LoadOptions {
            include_raw: args.raw,
        };
        match session::load_with(path, opts) {
            Ok(doc) => match serde_json::to_string_pretty(&doc) {
                Ok(json) => println!("{json}"),
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            },
            Err(e) => {
                eprintln!("{}: {e}", path.display());
                std::process::exit(1);
            }
        }
        return;
    }
    if let Some(path) = &args.session_report {
        let out = args
            .out
            .clone()
            .unwrap_or_else(|| session::default_report_path(path));
        match session::write_report(path, &out) {
            Ok(()) => println!("{}", out.display()),
            Err(e) => {
                eprintln!("{}: {e}", path.display());
                std::process::exit(1);
            }
        }
        return;
    }

    // Initialize logging (stdout + rotating file) and the crash-capturing
    // panic hook. The returned guard flushes the async file writer on exit, so
    // it must stay alive for the whole program — hold it across both the
    // headless and UI branches below.
    let _log_guard = logging::init();
    info!(
        "S21 HiJack v{} on {}/{} — logs at {}",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        logging::log_dir()
            .map(|d| d.display().to_string())
            .unwrap_or_else(|| "<stdout only>".to_string()),
    );

    let mode = OperatingMode::from_cli(&args.mode).unwrap_or_default();

    info!(
        "S21 HiJack starting — console {}:{}, local port {}, trigger port {}, mode={}, ipad_send={}, ipad_recv={}, ipad_ip={:?}, monitor_port={}, headless={}",
        args.console_ip,
        args.console_port,
        args.local_port,
        args.trigger_port,
        mode,
        args.effective_ipad_send_port(),
        args.effective_ipad_receive_port(),
        args.ipad_ip,
        args.monitor_port,
        args.headless
    );

    if args.headless {
        let runtime = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        runtime.block_on(run_headless(args));
    } else {
        run_ui(args, cli_overrides);
    }
}

/// The connection flags typed on the command line, as opposed to their
/// defaults: in the GUI they win over the settings of the show given with them.
fn cli_overrides(args: &Args, matches: &clap::ArgMatches) -> ui::setup_tab::CliOverrides {
    let given = |id| matches.value_source(id) == Some(clap::parser::ValueSource::CommandLine);
    // `--ipad-port 0` means "not set".
    let ipad_port = (given("ipad_port") && args.ipad_port > 0).then_some(args.ipad_port);
    ui::setup_tab::CliOverrides {
        console_ip: given("console_ip").then(|| args.console_ip.clone()),
        console_port: given("console_port").then_some(args.console_port),
        local_port: given("local_port").then_some(args.local_port),
        trigger_port: given("trigger_port").then_some(args.trigger_port),
        operating_mode: given("mode")
            .then(|| OperatingMode::from_cli(&args.mode))
            .flatten(),
        ipad_ip: args.ipad_ip.clone(),
        ipad_send_port: args.ipad_send_port.or(ipad_port),
        ipad_receive_port: args.ipad_receive_port.or(ipad_port),
        monitor_port: given("monitor_port").then_some(args.monitor_port),
        web_port: given("web_port").then_some(args.web_port),
        godot_ip: args.godot_ip.clone(),
        godot_port: args.godot_port,
    }
}

/// Load the show named on the command line for headless mode.
///
/// Headless used to ignore the argument, so on the Pi deployment every
/// manager started empty and `/cue/go` and `/snapshot/recall` did nothing,
/// with no warning (audit H6). A file that fails to load now stops the
/// daemon with the reason, rather than running a show that silently isn't
/// there. Running with no file is allowed but warned about.
async fn load_headless_show(
    path: Option<&std::path::Path>,
) -> Option<persistence::show_file::ShowFile> {
    let Some(path) = path else {
        warn!(
            "No show file given: cues, snapshots, macros, palettes and gangs are empty, \
             so cue and snapshot triggers will do nothing. Pass the .s21show path as the \
             last argument."
        );
        return None;
    };
    match persistence::show_file::ShowFile::load(path).await {
        Ok(show) => {
            info!(
                path = %path.display(),
                cues = show.cue_list.cues.len(),
                snapshots = show.snapshots.len(),
                macros = show.macros.len(),
                palettes = show.palettes.len(),
                gangs = show.gang_groups.len(),
                "Show file loaded"
            );
            Some(show)
        }
        Err(e) => {
            error!(path = %path.display(), "Failed to load show file: {e}");
            std::process::exit(1);
        }
    }
}

/// A command-line IP address (IPv4 or IPv6, no port), or exit with a message.
/// Formatting `"{ip}:{port}"` and parsing that rejected IPv6 literals, and
/// panicked on a bad `--ipad-ip` (audit M3).
fn ip_arg(what: &str, ip: &str) -> IpAddr {
    ip.trim().parse().unwrap_or_else(|e| {
        error!("Invalid {what} {ip:?}: {e}");
        std::process::exit(1);
    })
}

/// A listener's source allowlist, or exit with a message. Headless has no
/// screen to show a listener that didn't start, so a bad list stops the
/// daemon instead of leaving monitoring or the web page off without a word
/// (audit M14).
fn allowlist_arg(flag: &str, raw: &[String]) -> Vec<model::cidr::Ipv4Cidr> {
    persistence::show_file::parse_cidr_allowlist(raw).unwrap_or_else(|e| {
        error!("Invalid {flag}: {e}");
        std::process::exit(1);
    })
}

/// A listening address on every interface.
fn any_addr(port: u16) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port)
}

/// Go.dot's address, when the loaded show's cueing system is Go.dot: its
/// saved address, unless `--godot-ip` / `--godot-port` say otherwise.
fn headless_godot_target(
    args: &Args,
    show: Option<&persistence::show_file::ShowFile>,
) -> Option<(String, u16)> {
    let connection = &show?.connection;
    if connection.cueing_system != persistence::show_file::CueingSystem::GoDot {
        return None;
    }
    let godot_ip = args
        .godot_ip
        .clone()
        .unwrap_or_else(|| connection.godot_ip.clone());
    Some((
        godot_ip.trim().to_string(),
        args.godot_port.unwrap_or(connection.godot_port),
    ))
}

/// Where the macros' cue steps go: Go.dot, or the QLab address saved in the
/// show (this computer when there is none, as in the UI).
fn headless_cueing_target(
    args: &Args,
    show: Option<&persistence::show_file::ShowFile>,
) -> CueingTarget {
    if let Some((ip, port)) = headless_godot_target(args, show) {
        return CueingTarget::GoDot { ip, port };
    }
    let connection = show.map(|s| s.connection.clone()).unwrap_or_default();
    let ip = match connection.qlab_ip.trim() {
        "" => "127.0.0.1".to_string(),
        ip => ip.to_string(),
    };
    CueingTarget::QLab {
        ip,
        port: connection.qlab_port,
    }
}

/// Why this show can't run headless at all, if it can't: SD and Quantum desks
/// have no GP OSC, the only console link headless opens by itself. It used to
/// say "Connected successfully" and send nothing.
fn headless_refusal(show: &persistence::show_file::ShowFile) -> Option<String> {
    let has_gp = show
        .console_config
        .profile()
        .has_surface(model::family::ConsoleSurface::SSeriesGp);
    (!has_gp).then(|| {
        format!(
            "This show is for a console of the {} family. Headless mode only connects to an \
             S21 or S31: run the app with its window for this console.",
            show.console_config.family.label()
        )
    })
}

/// What the show uses that headless mode doesn't do, one sentence each. Keep
/// the list in the README's headless section in step.
fn headless_limits(show: &persistence::show_file::ShowFile) -> Vec<&'static str> {
    use model::cue_trigger::TriggerAction;
    use model::macro_def::MacroStepKind;

    let direction = show.connection.effective_sync_direction();
    let midi = show
        .cue_list
        .cues
        .iter()
        .flat_map(|c| &c.triggers)
        .any(|t| t.enabled && matches!(t.action, TriggerAction::Midi { .. }));
    let connects = show
        .macros
        .iter()
        .flat_map(|m| &m.steps)
        .any(|s| matches!(s.kind, MacroStepKind::Connect | MacroStepKind::Disconnect));
    let palettes = show.snapshots.iter().any(|s| !s.palette_refs.is_empty());

    [
        (
            direction.follows_console(),
            "The show follows the console's snapshots (Console → App). Headless mode does not: \
             a snapshot loaded on the desk recalls nothing here, and cues load none on the desk.",
        ),
        (
            midi,
            "The show has cues with MIDI triggers. Headless mode has no MIDI port, so they are \
             not sent.",
        ),
        (
            connects,
            "The show has macros with Connect or Disconnect steps. Headless mode skips them.",
        ),
        (
            palettes,
            "The show has snapshots linked to palettes. Headless mode recalls the stored \
             palettes, but changes made on the desk are not taken into them.",
        ),
        (
            show.stream_deck.enabled,
            "The show uses a Stream Deck. Headless mode does not run it.",
        ),
        (
            show.sidecar.enabled,
            "The show uses the fader sidecar. Headless mode does not run it.",
        ),
    ]
    .into_iter()
    .filter_map(|(used, sentence)| used.then_some(sentence))
    .collect()
}

/// Go.dot's address and the app's ports for the declare, when the loaded
/// show's cueing system is Go.dot (see [`headless_godot_target`]). The web
/// port is the query port when the web server started, 0 when it is off.
fn headless_godot_link(
    args: &Args,
    show: Option<&persistence::show_file::ShowFile>,
    web_ok: bool,
) -> Option<console::godot_link::GoDotLink> {
    let (godot_ip, godot_port) = headless_godot_target(args, show)?;
    Some(console::godot_link::GoDotLink {
        godot_ip,
        godot_port,
        trigger_port: args.trigger_port,
        query_port: if web_ok { args.web_port } else { 0 },
    })
}

/// Run in headless mode — the original daemon behavior.
async fn run_headless(args: Args) {
    let console_addr = SocketAddr::new(ip_arg("console IP", &args.console_ip), args.console_port);
    let local_addr = any_addr(args.local_port);
    // Checked before anything connects; only for the listeners that will run.
    let monitor_allowlist = if args.monitor_port > 0 {
        allowlist_arg("--monitor-allow-cidr", &args.monitor_allow_cidrs)
    } else {
        Vec::new()
    };
    let web_allowlist = if args.web_port > 0 {
        allowlist_arg("--web-allow-cidr", &args.web_allow_cidrs)
    } else {
        Vec::new()
    };
    let trigger_allowlist = allowlist_arg("--trigger-allow-cidr", &args.trigger_allow_cidrs);

    // Load the show before anything connects, so every manager starts
    // populated and the console config is right from the first message.
    let show = load_headless_show(args.show_file.as_deref()).await;
    if let Some(show) = &show {
        if let Some(refusal) = headless_refusal(show) {
            error!("{refusal}");
            std::process::exit(1);
        }
        for limit in headless_limits(show) {
            warn!("{limit}");
        }
    }

    // Set up macro, monitor, and gang systems
    let mut macros = MacroManager::new();
    let mut monitors = MonitorManager::new();
    let mut gangs = GangManager::new();
    let mut pan_link = model::pan_link::PanLinkBindings::default();
    if let Some(show) = &show {
        macros.macros = show.macros.iter().map(|m| (m.id, m.clone())).collect();
        monitors.clients = show
            .monitor_clients
            .iter()
            .map(|c| (c.id, c.clone()))
            .collect();
        for group in &show.gang_groups {
            gangs.add_group(group.clone());
        }
        pan_link = show.pan_link.clone();
    }
    let macro_manager = Arc::new(RwLock::new(macros));
    let monitor_manager = Arc::new(RwLock::new(monitors));
    let gang_manager = Arc::new(RwLock::new(gangs));
    // Phase C: dirty tracker for "select modified" / "auto-preselect modified".
    let dirty_tracker = Arc::new(RwLock::new(model::dirty_tracker::DirtyTracker::new()));

    // Create state + OscClient so we can build GangEngine before spawning the
    // loop. Headless doesn't load AppPreferences (no UI), so the console
    // family comes from the loaded show file or stays at the S-series default.
    let state = {
        let config = show
            .as_ref()
            .map(|s| s.console_config.clone())
            .unwrap_or_default();
        Arc::new(RwLock::new(model::state::ConsoleState::new(config)))
    };
    let client = match osc::client::OscClient::new(local_addr, console_addr, None).await {
        Ok(c) => c,
        Err(e) => {
            error!("Failed to create OSC client: {e}");
            std::process::exit(1);
        }
    };
    let (sender, rx) = client.into_parts();

    let gang_engine = Arc::new(RwLock::new(GangEngine::new(state.clone(), sender.clone())));

    let pan_link_bindings = Arc::new(RwLock::new(pan_link));
    let pan_link_engine = Arc::new(RwLock::new(PanLinkEngine::new(
        state.clone(),
        sender.clone(),
        pan_link_bindings.clone(),
        dirty_tracker.clone(),
        gang_manager.clone(),
    )));

    let cancel_token = tokio_util::sync::CancellationToken::new();
    let offline_mode = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let last_received = Arc::new(tokio::sync::RwLock::new(None));
    let recall_progress = Arc::new(model::recall_progress::RecallProgress::new());
    let console_load_suppression: console::snapshot_engine::ConsoleLoadSuppression =
        Arc::new(std::sync::atomic::AtomicU64::new(0));
    let automation_override: console::automation_registry::AutomationOverride =
        Arc::new(console::automation_registry::AutomationRegistry::new());
    // Shared sent-value log: engines record writes, the inbound chain screens
    // the iPad link's echoes of those writes from gang/pan propagation.
    let sent_log = console::console_tx::SentLog::new();
    // Console profile: supplies the Pad wire quirks every engine encodes with.
    // Derived from the (default or show-restored) config at connect time.
    let profile = Arc::new(state.read().await.config.profile());
    gang_engine.write().await.set_sent_log(sent_log.clone());
    gang_engine.write().await.set_profile(profile.clone());
    pan_link_engine.write().await.set_sent_log(sent_log.clone());
    pan_link_engine.write().await.set_profile(profile.clone());
    let daemon = console::connection::DaemonState {
        state,
        macro_manager: macro_manager.clone(),
        gang_engine: gang_engine.clone(),
        gang_manager: gang_manager.clone(),
        pan_link_engine: pan_link_engine.clone(),
        dirty_tracker: dirty_tracker.clone(),
        offline_mode: offline_mode.clone(),
        recall_progress: recall_progress.clone(),
        last_received,
        // Headless has no follow-mode dispatcher to feed.
        console_snapshot_tx: None,
        console_load_suppression: console_load_suppression.clone(),
        automation_override: Some(automation_override.clone()),
        sent_log: sent_log.clone(),
    };
    let manager = ConnectionManager::connect_from_parts(
        sender.clone(),
        rx,
        daemon.clone(),
        cancel_token.clone(),
    );
    info!("Connected successfully");

    // Parse operating mode
    let mode = OperatingMode::from_cli(&args.mode).unwrap_or_default();

    // Set up snapshot, macro, and palette systems
    let mut cues = CueManager::new(CueList::default());
    let mut palettes = PaletteManager::new();
    if let Some(show) = &show {
        cues.replace_cue_list(show.cue_list.clone());
        cues.snapshots = show.snapshots.iter().map(|s| (s.id, s.clone())).collect();
        cues.scope_templates = show
            .scope_templates
            .iter()
            .map(|t| (t.id, t.clone()))
            .collect();
        cues.osc_targets = show.osc_targets.iter().map(|t| (t.id, t.clone())).collect();
        cues.trigger_templates = show
            .trigger_templates
            .iter()
            .map(|t| (t.id, t.clone()))
            .collect();
        palettes.palettes = show.palettes.iter().map(|p| (p.id, p.clone())).collect();
    }
    let cue_manager = Arc::new(RwLock::new(cues));
    let palette_manager = Arc::new(RwLock::new(palettes));
    // Shared pacing: same Arc handed to both engines. Headless mode
    // doesn't load AppPreferences (no UI), so start at zero — pacing
    // is mainly a UI-tweakable affordance for live operation.
    let send_pace_us = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let mut snapshot_engine =
        SnapshotEngine::new(manager.state(), manager.sender(), send_pace_us.clone());
    snapshot_engine.set_dirty_tracker(dirty_tracker.clone());
    snapshot_engine.set_recall_progress(recall_progress.clone());
    snapshot_engine.set_console_load_suppression(console_load_suppression.clone());
    snapshot_engine.set_automation_override(automation_override.clone());
    snapshot_engine.set_connection_token(cancel_token.clone());
    snapshot_engine.set_sent_log(sent_log.clone());
    snapshot_engine.set_profile(profile.clone());
    // The recall behaviour the show was saved with, as the UI applies it.
    // Network settings stay with the command line.
    snapshot_engine.set_cue_manager(cue_manager.clone());
    if let Some(show) = &show {
        let sync_direction = model::sync_direction::SharedSyncDirection::default();
        sync_direction.set(show.connection.effective_sync_direction());
        snapshot_engine.set_sync_direction(sync_direction);
        snapshot_engine.set_auto_update_flag(Arc::new(std::sync::atomic::AtomicBool::new(
            show.connection.auto_update_on_recall,
        )));
        // The show's safe: parameters no recall may send. Fixed for the run,
        // since headless mode has no editor.
        snapshot_engine.set_parameter_safe(model::parameter_safe::SharedParameterSafe::new(
            show.parameter_safe.clone(),
        ));
    }
    // Look-ahead recall cache: pre-resolves the next cues' recall data in
    // the idle time between cues — matters most on the small SBC targets
    // headless mode is built for. Managers bump it on edits; the engine
    // consults it at recall start.
    let recall_cache = Arc::new(console::recall_cache::RecallCache::new());
    cue_manager
        .write()
        .await
        .set_model_gen(recall_cache.clone());
    palette_manager
        .write()
        .await
        .set_model_gen(recall_cache.clone());
    tokio::spawn(console::recall_cache::run_precompute_loop(
        recall_cache.clone(),
        cue_manager.clone(),
        palette_manager.clone(),
        cancel_token.clone(),
    ));
    snapshot_engine.set_recall_cache(recall_cache);
    // External cue triggers (headless): MIDI engine + dispatcher. No OSC log in
    // headless; OSC triggers with named targets (from a loaded show) and inline
    // host/port still fire. MIDI auto-connect isn't wired headless (no prefs UI).
    let midi_engine = console::midi_engine::MidiEngine::new();
    let trigger_dispatcher = console::trigger_dispatcher::TriggerDispatcher::new(
        midi_engine.clone(),
        cue_manager.clone(),
        None,
    );
    trigger_dispatcher.set_godot_target(headless_godot_target(&args, show.as_ref()));
    snapshot_engine.set_trigger_dispatcher(trigger_dispatcher.clone());
    // The macros' app steps (GO, Recall Snapshot, QLab GO, …). With no UI
    // thread to carry them out, `HeadlessActions` does, started below.
    let (macro_action_tx, macro_action_rx) = std::sync::mpsc::channel::<ui::UiEvent>();
    let mut macro_engine = MacroEngine::new(
        manager.state(),
        manager.sender(),
        macro_manager.clone(),
        macro_action_tx,
        send_pace_us.clone(),
    );
    macro_engine.set_dirty_tracker(dirty_tracker.clone());
    macro_engine.set_recall_progress(recall_progress.clone());
    macro_engine.set_sent_log(sent_log.clone());
    macro_engine.set_automation_override(automation_override.clone());
    macro_engine.set_slots_taken(snapshot_engine.slots_taken());
    macro_engine.set_profile(profile.clone());
    macro_engine.set_fixed_connection();
    // Wrapped in `Arc` after the iPad sender is wired in below (see the
    // `ipad_sender_for_monitor` block), so iPad-only macro steps can fall
    // back to the iPad protocol on playback like the gang/snapshot engines.

    // iPad protocol connection (Mode 2 or 3)
    let send_port = args.effective_ipad_send_port();
    let recv_port = args.effective_ipad_receive_port();
    let mut ipad_sender_for_monitor = None;

    if mode.uses_ipad_protocol() && send_port == 0 {
        error!(
            "{mode}: no console iPad port given (--ipad-send-port), so the iPad protocol is not \
             started: parameters that only it can set (gain, phantom, graphic EQ, …) are skipped"
        );
    }
    if mode.uses_ipad_protocol() && send_port > 0 {
        let console_ipad_addr = SocketAddr::new(console_addr.ip(), send_port);

        match mode {
            OperatingMode::Mode2 => {
                // Port 0 (not set): the OS picks one.
                let ipad_local = any_addr(recv_port);
                match ipad_connection::connect_mode2(
                    console_ipad_addr,
                    ipad_local,
                    daemon.clone(),
                    cancel_token.clone(),
                    None,
                    None,             // headless: no OSC Log
                    Box::new(|_| {}), // the log has it
                )
                .await
                {
                    Ok(ipad_sender) => {
                        ipad_sender_for_monitor = Some(ipad_sender.clone());
                        snapshot_engine.set_ipad_sender(Some(ipad_sender));
                    }
                    Err(e) => {
                        error!("Mode 2: iPad connection failed: {e}");
                    }
                }
            }
            OperatingMode::Mode3 => {
                let local_console_addr = any_addr(recv_port);
                // In headless mode, use recv_port+1000 for iPad listener by
                // default. Checked: `recv_port + 1000` overflowed near 65535.
                let ports = recv_port
                    .checked_add(1000)
                    .map(|listen| (listen, listen - 1));
                // Mode 3 proxies to a specific iPad — its IP is required
                // (no autodiscovery). Skip the proxy if --ipad-ip is absent
                // or not an IP address.
                let target_ip = args
                    .ipad_ip
                    .as_deref()
                    .map(|ip| ip.trim().parse::<IpAddr>());
                match (target_ip, ports) {
                    (None, _) => {
                        error!(
                            "Mode 3: --ipad-ip is required (the DiGiCo iPad app shows it) — \
                             iPad proxy not started"
                        );
                    }
                    (Some(Err(e)), _) => {
                        error!("Mode 3: invalid --ipad-ip ({e}) — iPad proxy not started");
                    }
                    (_, None) => {
                        error!(
                            recv_port,
                            "Mode 3: iPad receive port too high for the proxy's ports \
                             (it +1000) — iPad proxy not started"
                        );
                    }
                    (Some(Ok(ip)), Some((ipad_listen_port, ipad_reply_port))) => {
                        let ipad_listen_addr = any_addr(ipad_listen_port);
                        let ipad_target = SocketAddr::new(ip, ipad_reply_port);
                        match ipad_connection::connect_mode3_proxy(
                            console_ipad_addr,
                            local_console_addr,
                            ipad_listen_addr,
                            ipad_target,
                            daemon.clone(),
                            cancel_token.clone(),
                            None,
                            None, // headless: no OSC Log
                        )
                        .await
                        {
                            Ok(ipad_sender) => {
                                info!(ipad_ip = %ip, "Mode 3: iPad proxy started");
                                ipad_sender_for_monitor = Some(ipad_sender.clone());
                                snapshot_engine.set_ipad_sender(Some(ipad_sender));
                            }
                            Err(e) => {
                                error!("Mode 3: iPad proxy setup failed: {e}");
                            }
                        }
                    }
                }
            }
            OperatingMode::Mode1 => {}
        }
    }

    // Wire iPad sender into gang, pan link & macro engines (for iPad-only parameters)
    if let Some(ref ipad) = ipad_sender_for_monitor {
        gang_engine
            .write()
            .await
            .set_ipad_sender(Some(ipad.clone()));
        pan_link_engine
            .write()
            .await
            .set_ipad_sender(Some(ipad.clone()));
        macro_engine.set_ipad_sender(Some(ipad.clone()));
    }
    let macro_engine = Arc::new(macro_engine);

    // Shared monitor plumbing: one command channel (the UDP server and every
    // WebSocket both feed it) and one state-event broadcast (the UDP fan-out
    // and every WebSocket both subscribe). The engine drains the unified
    // command stream and runs whenever either transport is enabled.
    let run_monitor_engine = args.monitor_port > 0 || args.web_port > 0;
    let (monitor_cmd_tx, monitor_cmd_rx) =
        tokio::sync::mpsc::channel::<osc::monitor_server::MonitorCommand>(256);
    let (monitor_events_tx, _) =
        tokio::sync::broadcast::channel::<console::monitor_event::MonitorStateEvent>(1024);

    // Native UDP monitor server (if enabled): reply socket + UDP fan-out task.
    if args.monitor_port > 0 {
        let monitor_addr = any_addr(args.monitor_port);
        match MonitorServer::start_with_cancel(
            monitor_addr,
            cancel_token.clone(),
            None,
            monitor_allowlist,
            monitor_cmd_tx.clone(),
        )
        .await
        {
            Ok(monitor_sender) => {
                info!(port = args.monitor_port, "Monitor server started");
                tokio::spawn(console::monitor_event::run_udp_fanout(
                    monitor_events_tx.subscribe(),
                    monitor_sender,
                    monitor_manager.clone(),
                ));
            }
            Err(e) => {
                error!("Failed to start monitor server: {e}");
            }
        }
    }

    // Monitor engine loop (if either transport is active).
    if run_monitor_engine {
        let mut monitor_engine =
            MonitorEngine::new(manager.state(), manager.sender(), monitor_events_tx.clone());
        monitor_engine.set_ipad_sender(ipad_sender_for_monitor);
        monitor_engine.set_sent_log(sent_log.clone());
        monitor_engine.set_profile(profile.clone());
        let mon_mgr = monitor_manager.clone();
        let mut monitor_rx = monitor_cmd_rx;
        tokio::spawn(async move {
            let mut last_send_state = std::collections::HashMap::new();
            let mut last_aux_state = std::collections::HashMap::new();
            let mut last_generation: u64 = 0;
            let mut last_push_times = std::collections::HashMap::new();
            let mut last_aux_push_times = std::collections::HashMap::new();
            let mut poll_interval = tokio::time::interval(std::time::Duration::from_millis(10));
            loop {
                tokio::select! {
                    Some(cmd) = monitor_rx.recv() => {
                        let mut mgr = mon_mgr.write().await;
                        monitor_engine.handle_command(cmd, &mut mgr).await;
                    }
                    _ = poll_interval.tick() => {
                        let mgr = mon_mgr.read().await;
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
        // Nothing will drain the command channel; release the receiver.
        drop(monitor_cmd_rx);
    }

    // Web monitor server (if enabled): shares the command channel + broadcast.
    let mut web_ok = false;
    if args.web_port > 0 {
        let web_addr = any_addr(args.web_port);
        let web_ctx = web::WebContext {
            state: manager.state(),
            manager: monitor_manager.clone(),
            commands: monitor_cmd_tx.clone(),
            events: monitor_events_tx.clone(),
            offline_mode: offline_mode.clone(),
            conn_counter: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            cue_manager: cue_manager.clone(),
            macro_manager: macro_manager.clone(),
        };
        match web::start_web_server(web_addr, cancel_token.clone(), web_allowlist, web_ctx).await {
            Ok(()) => {
                info!(port = args.web_port, "Web server started");
                web_ok = true;
            }
            Err(e) => error!("Failed to start web server: {e}"),
        }
    }

    // Start QLab trigger listener
    let trigger_addr = any_addr(args.trigger_port);

    let mut trigger_rx = match TriggerListener::start_with_cancel(
        trigger_addr,
        cancel_token.clone(),
        None,
        trigger_allowlist,
    )
    .await
    {
        Ok(rx) => rx,
        Err(e) => {
            error!("Failed to start trigger listener: {e}");
            std::process::exit(1);
        }
    };

    // Go.dot, when it is the show's cueing system: declare the app as the
    // device /s21 (its answers come to the trigger listener started above),
    // and again whenever the menu changes. The outcome goes to the log.
    if let Some(link) = headless_godot_link(&args, show.as_ref(), web_ok) {
        tokio::spawn(console::godot_link::run_declare_loop(
            link,
            cue_manager.clone(),
            macro_manager.clone(),
            cancel_token.clone(),
            |notice| {
                if notice.is_problem() {
                    warn!("{}", notice.sentence());
                } else {
                    info!("{}", notice.sentence());
                }
            },
        ));
    }

    // Spawn trigger processing task
    let trigger_cue_mgr = cue_manager.clone();
    let trigger_macro_mgr = macro_manager.clone();
    let trigger_palette_mgr = palette_manager.clone();
    let trigger_macro_eng = macro_engine.clone();
    let trigger_engine = Arc::new(snapshot_engine);
    HeadlessActions {
        cue_manager: cue_manager.clone(),
        palette_manager: palette_manager.clone(),
        snapshot_engine: trigger_engine.clone(),
        cueing: headless_cueing_target(&args, show.as_ref()),
    }
    .spawn(macro_action_rx);
    let reply_socket = tokio::net::UdpSocket::bind("0.0.0.0:0").await.ok();

    tokio::spawn(async move {
        while let Some(event) = trigger_rx.recv().await {
            console::trigger_dispatch::handle_trigger_event(
                event,
                &trigger_cue_mgr,
                &trigger_palette_mgr,
                &trigger_macro_mgr,
                &trigger_macro_eng,
                &trigger_engine,
                reply_socket.as_ref(),
            )
            .await;
        }
    });

    // Wait for shutdown signal
    info!("Daemon running (headless). Press Ctrl+C to stop.");
    match tokio::signal::ctrl_c().await {
        Ok(()) => {
            info!("Shutdown signal received");
        }
        Err(e) => {
            error!("Failed to listen for shutdown signal: {e}");
        }
    }

    // Log final state
    let state = manager.state();
    let count = state.read().await.parameter_count();
    info!(count, "Final state mirror parameter count");

    let mgr = cue_manager.read().await;
    info!(
        snapshots = mgr.snapshots.len(),
        cues = mgr.cue_list.cues.len(),
        scope_templates = mgr.scope_templates.len(),
        "Final snapshot system state"
    );

    let mmgr = macro_manager.read().await;
    info!(macros = mmgr.macros.len(), "Final macro system state");

    let pmgr = palette_manager.read().await;
    info!(
        palettes = pmgr.palettes.len(),
        "Final EQ palette system state"
    );

    let mon_mgr = monitor_manager.read().await;
    info!(
        clients = mon_mgr.clients.len(),
        connected = mon_mgr.connected_count(),
        "Final monitor system state"
    );

    let gmgr = gang_manager.read().await;
    info!(gangs = gmgr.groups.len(), "Final gang system state");

    info!("Daemon stopped.");
}

/// Run with the egui UI.
fn run_ui(args: Args, cli_overrides: ui::setup_tab::CliOverrides) {
    let runtime = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");

    let mode = OperatingMode::from_cli(&args.mode).unwrap_or_default();
    let prefs = AppPreferences::load();

    let app = ui::app::HiJackApp::new(
        &args.console_ip,
        args.console_port,
        args.local_port,
        args.trigger_port,
        mode,
        args.ipad_ip.as_deref(),
        args.effective_ipad_send_port(),
        args.effective_ipad_receive_port(),
        args.monitor_port,
        prefs,
        runtime.handle().clone(),
        args.show_file.clone(),
        cli_overrides,
        args.cli_allowlists(),
    );

    // Load the app icon. Embedded at compile time so the binary is
    // self-contained — no runtime dependency on assets/icon.png being
    // present next to the executable.
    let icon = load_app_icon();

    let mut viewport = eframe::egui::ViewportBuilder::default()
        // Fallback size used only if the monitor size can't be read on the first
        // frame; normally the app resizes itself to 95% of the monitor (see
        // `HiJackApp::update`). Wide enough that the top-bar cue transport
        // (Cues / Prev / Go / Skip) is fully visible.
        .with_inner_size([1800.0, 950.0])
        .with_min_inner_size([900.0, 520.0])
        // Start hidden so the first-frame resize to 95% of the monitor doesn't
        // flash at the fallback size; revealed once sized.
        .with_visible(false)
        .with_title("S21 HiJack")
        .with_app_id("s21_hijack");
    if let Some(icon) = icon {
        viewport = viewport.with_icon(icon);
    }

    let native_options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    // Keep runtime alive — it's dropped after run_native returns (window closed)
    let _runtime_guard = runtime;

    // macOS: a show double-clicked in Finder arrives as an Apple Event, not
    // as an argument; take it over before the event loop starts. No-op
    // elsewhere, where `show_file` above carries it.
    ui::open_documents::install();

    eframe::run_native(
        "S21 HiJack",
        native_options,
        Box::new(|cc| {
            ui::open_documents::set_repaint_context(&cc.egui_ctx);
            // macOS: full screen stays on the current Space instead of moving
            // the window to its own (main thread, NSApp up). No-op elsewhere.
            ui::fake_fullscreen::install();
            Ok(Box::new(app))
        }),
    )
    .unwrap_or_else(|e| {
        error!("eframe error: {e}");
    });

    info!("UI closed.");
}

/// Load the app icon for the window title bar / dock / taskbar.
///
/// The 256x256 PNG at `assets/icon.png` is embedded into the binary at
/// compile time via `include_bytes!` and decoded into raw RGBA on first
/// call. Returns None and logs a warning if decoding fails so a broken
/// icon doesn't prevent the app from starting.
fn load_app_icon() -> Option<eframe::egui::IconData> {
    const ICON_PNG: &[u8] = include_bytes!("../assets/icon.png");
    match image::load_from_memory(ICON_PNG) {
        Ok(img) => {
            let rgba = img.to_rgba8();
            let (width, height) = rgba.dimensions();
            Some(eframe::egui::IconData {
                rgba: rgba.into_raw(),
                width,
                height,
            })
        }
        Err(e) => {
            warn!("Failed to decode app icon: {e}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use persistence::show_file::{CueingSystem, ShowFile};

    fn go_dot_show() -> ShowFile {
        let mut show = ShowFile::new(model::config::ConsoleConfig::default());
        show.connection.cueing_system = CueingSystem::GoDot;
        show.connection.godot_ip = "10.0.0.7".into();
        show.connection.godot_port = 9010;
        show
    }

    /// Audit x-gaps-3: a flag typed on the command line wins over the show
    /// given with it; a flag left at its default doesn't.
    #[test]
    fn flags_typed_with_a_show_win_over_it() {
        let overrides = |argv: &[&str]| {
            let matches = Args::command().get_matches_from(argv);
            cli_overrides(&Args::from_arg_matches(&matches).unwrap(), &matches)
        };
        let show = || {
            let mut conn = go_dot_show().connection;
            conn.console_ip = "10.0.0.5".into();
            conn.console_gp_port = 8024;
            conn.monitor_port = 8026;
            conn
        };

        let mut conn = show();
        assert!(
            overrides(&["s21_hijack", "gig"])
                .apply(&mut conn)
                .is_empty()
        );
        assert_eq!(conn.console_ip, "10.0.0.5");

        let argv = [
            "s21_hijack",
            "--console-ip",
            "192.168.1.10",
            "--mode",
            "mode2",
            "--monitor-port",
            "0",
            "--ipad-port",
            "8030",
            "--web-port",
            "8090",
            "--godot-ip",
            "10.0.0.9",
            "--godot-port",
            "9011",
            // Typed, though it is the default.
            "--trigger-port",
            "53001",
            "gig",
        ];
        let mut conn = show();
        conn.trigger_port = 53005;
        let names = overrides(&argv).apply(&mut conn);
        assert_eq!(names.len(), 9, "{names:?}");
        assert_eq!(conn.console_ip, "192.168.1.10");
        assert_eq!(conn.operating_mode, OperatingMode::Mode2);
        assert_eq!((conn.monitor_port, conn.trigger_port), (0, 53001));
        assert_eq!((conn.ipad_send_port, conn.ipad_receive_port), (8030, 8030));
        assert_eq!(conn.web_port, 8090);
        assert_eq!(
            (conn.godot_ip.as_str(), conn.godot_port),
            ("10.0.0.9", 9011)
        );
        assert_eq!(conn.console_gp_port, 8024, "not on the command line");
    }

    /// Audit x-gaps-8: on Windows only these get the terminal's console. The
    /// GUI must not: a Ctrl+C typed there would end the show.
    #[test]
    fn only_the_command_line_modes_use_the_console() {
        let uses = |argv: &[&str]| Args::parse_from(argv).uses_console();
        assert!(!uses(&["s21_hijack"]));
        assert!(!uses(&["s21_hijack", "--mode", "mode2", "gig.s21show"]));
        assert!(uses(&["s21_hijack", "--headless"]));
        assert!(uses(&["s21_hijack", "--dump-session", "a.session"]));
        assert!(uses(&["s21_hijack", "--session-report", "a.session"]));
        assert!(uses(&["s21_hijack", "--dump-help-template"]));
    }

    /// Headless declares only for a Go.dot show, with the show's address
    /// unless the command line says otherwise, and the web port as the query
    /// port only when the web server is up.
    #[test]
    fn headless_declares_for_a_go_dot_show() {
        let args = Args::parse_from(["s21_hijack", "--headless", "--trigger-port", "53001"]);
        let link = headless_godot_link(&args, Some(&go_dot_show()), true).unwrap();
        assert_eq!(
            link,
            console::godot_link::GoDotLink {
                godot_ip: "10.0.0.7".into(),
                godot_port: 9010,
                trigger_port: 53001,
                query_port: 8080,
            }
        );
        assert_eq!(
            headless_godot_link(&args, Some(&go_dot_show()), false)
                .unwrap()
                .query_port,
            0
        );

        let args = Args::parse_from([
            "s21_hijack",
            "--godot-ip",
            "192.168.1.20",
            "--godot-port",
            "8011",
        ]);
        let link = headless_godot_link(&args, Some(&go_dot_show()), true).unwrap();
        assert_eq!(
            (link.godot_ip.as_str(), link.godot_port),
            ("192.168.1.20", 8011)
        );

        let qlab = ShowFile::new(model::config::ConsoleConfig::default());
        assert!(headless_godot_link(&args, Some(&qlab), true).is_none());
        assert!(headless_godot_link(&args, None, true).is_none());
    }

    /// Cue steps in macros go to the show's cueing system, at the address
    /// saved in the show.
    #[test]
    fn headless_cue_steps_go_to_the_shows_cueing_system() {
        let args = Args::parse_from(["s21_hijack", "--headless"]);
        let mut show = ShowFile::new(model::config::ConsoleConfig::default());
        let qlab = |ip: &str, port| CueingTarget::QLab {
            ip: ip.into(),
            port,
        };
        assert_eq!(
            headless_cueing_target(&args, Some(&show)),
            qlab("127.0.0.1", 53000)
        );
        show.connection.qlab_ip = "10.0.0.2".into();
        show.connection.qlab_port = 53010;
        assert_eq!(
            headless_cueing_target(&args, Some(&show)),
            qlab("10.0.0.2", 53010)
        );
        assert_eq!(
            headless_cueing_target(&args, Some(&go_dot_show())),
            CueingTarget::GoDot {
                ip: "10.0.0.7".into(),
                port: 9010
            }
        );
    }

    /// Headless opens no Pad link, so an SD or Quantum show is refused.
    #[test]
    fn headless_refuses_a_show_for_a_pad_only_console() {
        use model::family::ConsoleFamily;
        for family in ConsoleFamily::ALL {
            let mut show = ShowFile::new(model::config::ConsoleConfig::default());
            show.console_config.family = family;
            assert_eq!(
                headless_refusal(&show).is_some(),
                family != ConsoleFamily::SSeries,
                "{family:?}"
            );
        }
    }

    /// Each thing the show uses that headless leaves out is warned about.
    #[test]
    fn headless_names_what_it_leaves_out() {
        use model::cue_trigger::{CueTrigger, MidiMessage, TriggerAction};
        use model::macro_def::{MacroDef, MacroStep, MacroStepKind};
        use model::sync_direction::SnapshotSyncDirection;

        let plain = || ShowFile::new(model::config::ConsoleConfig::default());
        assert_eq!(headless_limits(&plain()), Vec::<&str>::new());

        let only = |change: &dyn Fn(&mut ShowFile), word: &str| {
            let mut show = plain();
            change(&mut show);
            let limits = headless_limits(&show);
            assert_eq!(limits.len(), 1, "{word}: {limits:?}");
            assert!(limits[0].contains(word), "{word}: {limits:?}");
        };
        only(
            &|s| {
                s.connection.snapshot_sync_direction = SnapshotSyncDirection::ConsoleToApp;
            },
            "Console → App",
        );
        only(
            &|s| {
                let mut cue = model::snapshot::Cue::new(1.0, "Cue".into());
                cue.triggers.push(CueTrigger::new(TriggerAction::Midi {
                    message: MidiMessage::ProgramChange {
                        channel: 1,
                        program: 1,
                    },
                }));
                s.cue_list.cues.push(cue);
            },
            "MIDI",
        );
        only(
            &|s| {
                let kind = MacroStepKind::Disconnect;
                let steps = vec![MacroStep { kind, delay_ms: 0 }];
                s.macros.push(MacroDef::new("M".into(), steps));
            },
            "Disconnect",
        );
        only(&|s| s.stream_deck.enabled = true, "Stream Deck");
        only(&|s| s.sidecar.enabled = true, "sidecar");
    }
}
