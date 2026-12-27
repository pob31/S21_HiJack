pub mod advanced_settings;
pub mod app;
pub mod channel_tile;
pub mod cue_list_popup;
pub mod cue_transport;
pub mod fake_fullscreen;
pub mod file_dialog;
pub mod fonts;
pub mod gang_member_picker;
pub mod gangs_tab;
pub mod help;
pub mod inspector_tab;
pub mod macros_tab;
pub mod mix_copy_window;
pub mod monitor_channel_picker;
pub mod monitor_tab;
pub mod net_interfaces;
pub mod open_documents;
pub mod osc_log_tab;
pub mod palettes_ui;
pub mod pan_link_tab;
pub mod probe_tab;
pub mod recall_scope_popup;
pub mod scope_editor;
pub mod setup_tab;
pub mod sidecar_tab;
pub mod snapshots_tab;
pub mod status;
pub mod theme;

/// Active UI tab. The previous `Live` variant was retired when the GO /
/// PREV / current-cue transport moved into the top-bar strip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    Setup,
    Snapshots,
    Macros,
    Gangs,
    PanLink,
    Sidecar,
    Monitor,
    OscLog,
    Inspector,
    Probe,
}

/// Engine handles produced by the connect-console async task.
///
/// The task that establishes the console connection constructs the OSC sender
/// and the snapshot/macro engines, then drops them into a shared
/// `Arc<Mutex<Option<PendingEngines>>>`. The egui `update()` loop polls that
/// slot each frame and moves the handles into `HiJackApp` so UI buttons (Run
/// macro, Recall snapshot) can use them. Without this hand-off, the App
/// fields stay `None` and UI-driven actions silently no-op.
pub struct PendingEngines {
    /// GP OSC sender — `None` on a Pad-only (SD/Quantum) session, where no GP
    /// socket is bound at all.
    pub sender: Option<crate::osc::client::OscSender>,
    pub snapshot_engine: std::sync::Arc<crate::console::snapshot_engine::SnapshotEngine>,
    pub macro_engine: std::sync::Arc<crate::console::macro_engine::MacroEngine>,
    pub ipad_sender: Option<crate::osc::ipad_client::IpadSender>,
    /// Pre-wired console write path for the sidecar service: this connection's
    /// sent-value log (echo screening) and console profile are already attached
    /// by the connect task, so the pickup hands it over rather than rebuilding
    /// one — and a Pad-only session can hand over a GP-less path.
    pub console_tx: crate::console::console_tx::ConsoleTx,
    /// This connection's shared state, handed to the sidecar service so a
    /// hardware move runs the full operator-change chain (audit H7).
    pub daemon: crate::console::connection::DaemonState,
    /// The connection these engines belong to. The pickup drops them if it
    /// has been cancelled since (audit M2).
    pub token: tokio_util::sync::CancellationToken,
}

/// Opens and News in progress. Autosave stays out of a show that is half
/// replaced: it reads the managers one at a time, so running alongside
/// `apply_show` it could save half the old show and half the new one, under
/// whichever path the Setup tab had at the time. There is one show per
/// process, so this is process-wide.
pub mod show_switch {
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

    static PENDING: AtomicUsize = AtomicUsize::new(0);
    static EPOCH: AtomicU64 = AtomicU64::new(0);
    static REPLACING: AtomicUsize = AtomicUsize::new(0);
    static APPLIED: AtomicU64 = AtomicU64::new(0);

    /// One Open or New, pending until this is dropped. The task hands it
    /// back to the UI in [`UiEvent::ShowSwitchDone`](super::UiEvent), after
    /// its result, so it lasts until the UI has applied that result too.
    #[derive(Debug)]
    pub struct ShowSwitch {
        replacing: AtomicBool,
    }

    /// Start a switch. Call on the UI thread, before spawning its task.
    pub fn begin() -> ShowSwitch {
        EPOCH.fetch_add(1, Ordering::SeqCst);
        PENDING.fetch_add(1, Ordering::SeqCst);
        ShowSwitch {
            replacing: AtomicBool::new(false),
        }
    }

    impl ShowSwitch {
        /// The file has been read, and the show in memory is about to be
        /// replaced. Until here it can still be saved, which matters when an
        /// Open hangs on a dead network share.
        pub fn replacing_show(&self) {
            if !self.replacing.swap(true, Ordering::SeqCst) {
                REPLACING.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    impl Drop for ShowSwitch {
        fn drop(&mut self) {
            PENDING.fetch_sub(1, Ordering::SeqCst);
            if self.replacing.load(Ordering::SeqCst) {
                REPLACING.fetch_sub(1, Ordering::SeqCst);
            }
        }
    }

    /// True while any Open or New is under way.
    pub fn in_progress() -> bool {
        PENDING.load(Ordering::SeqCst) > 0
    }

    /// True while the show in memory may be part one show, part another, or not
    /// belong to the path the UI has for it.
    pub fn replacing() -> bool {
        REPLACING.load(Ordering::SeqCst) > 0
    }

    /// The UI has gone over to another show. An Open that fails never gets here.
    pub fn applied() {
        APPLIED.fetch_add(1, Ordering::SeqCst);
    }

    /// Changes each time the UI goes over to another show: a save that sees it
    /// change was of the show before.
    pub fn current_show() -> u64 {
        APPLIED.load(Ordering::SeqCst)
    }

    /// Changes each time a switch starts: an autosave that sees it change
    /// while it was reading the show throws that read away.
    pub fn epoch() -> u64 {
        EPOCH.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        // Other tests may start switches of their own at the same time, so
        // this only checks what they can't undo.
        #[test]
        fn a_switch_is_pending_until_dropped_and_moves_the_epoch() {
            let before = epoch();
            let switch = begin();
            assert!(in_progress());
            assert!(epoch() > before);
            drop(switch);
        }
    }
}

/// Events sent from async tasks back to the UI thread.
#[derive(Debug)]
pub enum UiEvent {
    /// A cue-editor trigger row's Test finished: `Ok` = what went out,
    /// `Err` = why nothing did.
    TriggerTested {
        row_id: uuid::Uuid,
        result: Result<String, String>,
    },
    /// Carries its connection's token: the UI ignores the event if that
    /// connection has been cancelled since (audit M1/M2).
    ConnectionEstablished {
        token: tokio_util::sync::CancellationToken,
    },
    /// What a connection's own tasks report (its iPad link, its servers),
    /// ignored in the same way.
    OfConnection {
        token: tokio_util::sync::CancellationToken,
        event: Box<UiEvent>,
    },
    /// As `ConnectionEstablished`, ignored once its connection is cancelled.
    ConnectionFailed {
        token: tokio_util::sync::CancellationToken,
        message: String,
    },
    Disconnected,
    SnapshotCaptured {
        name: String,
        param_count: usize,
    },
    /// A capture / re-capture finished — drives the post-capture
    /// confirmation popup (lists the recorded params, offers an immediate
    /// re-recall). Separate from `SnapshotCaptured` (still used by undo /
    /// QLab export as a generic status channel).
    SnapshotCaptureConfirm {
        snapshot_id: uuid::Uuid,
        name: String,
        /// Pre-formatted (label, value) pairs, sorted for stable display.
        params: Vec<(String, String)>,
    },
    /// A snapshot recall finished. Distinct from `SnapshotCaptured` so the
    /// status line reads "Recalled …" rather than "Captured …".
    SnapshotRecalled {
        name: String,
        params_sent: usize,
    },
    /// Result of writing a scope into a snapshot (the scope editor's "Apply
    /// Scope to Snapshot"). `ok == false` means no snapshot with that id was
    /// found — it was deleted while the editor was open. Drives an honest
    /// status message after the async write completes.
    SnapshotScopeApplied {
        name: String,
        ok: bool,
    },
    /// Result of writing the scope editor's cell edits into a snapshot (OK,
    /// or "Save and close"). `None` means no snapshot with that id was found:
    /// it was deleted while the editor was open.
    SnapshotEditsApplied(Option<(String, crate::model::snapshot::CellEditsApplied)>),
    /// Result of sending one value typed in the scope editor's live entry.
    LiveValueSent {
        addr: crate::model::parameter::ParameterAddress,
        sent: bool,
    },
    /// A pasted aux mix has gone to the console (the Copy aux mix window).
    MixPasted(crate::console::snapshot_engine::MixPasteResult),
    /// The undo of a pasted aux mix is over: how many values it put back, or
    /// `None` when there was no paste left to undo.
    MixPasteUndone(Option<usize>),
    CueRecalled {
        cue_number: f32,
        params_sent: usize,
    },
    MacroExecuted {
        name: String,
        steps_executed: usize,
        steps_skipped: usize,
    },
    /// Macro could not be executed (engine missing, macro not found, etc.).
    /// Surfaces the reason in the Macros tab status area so the operator
    /// gets feedback instead of a silent no-op when the Run button is clicked.
    MacroExecutionFailed(String),
    MacroRecordingStopped {
        step_count: usize,
    },
    PaletteCaptured {
        name: String,
        param_count: usize,
    },
    PaletteLinked {
        palette_name: String,
        snapshot_name: String,
    },
    /// A bulk assign/clear from an assign-overlay header / snapshot-name click.
    PaletteBulkAssigned {
        palette_name: String,
        linked: bool,
        count: usize,
    },
    PaletteUpdated {
        name: String,
        affected_count: usize,
    },
    /// Operator hit "Revert changes" on a palette: drop its in-session working
    /// overlay and reload the last-captured (stored) values onto the channel.
    PaletteRevert {
        palette_id: uuid::Uuid,
    },
    /// A show was opened from `from`; saves now go to `save_path` (the same
    /// file, or the original show's for a recovered backup).
    /// `ConnectionSettings` is boxed to keep the enum's largest variant
    /// small enough not to trip `clippy::large_enum_variant` — the struct
    /// has many `String`/`Vec<String>` fields and grows over time.
    ShowFileLoaded {
        from: String,
        save_path: String,
        conn: Option<Box<crate::persistence::show_file::ConnectionSettings>>,
        /// The console family the show was saved for.
        family: crate::model::family::ConsoleFamily,
        recall: crate::model::recall_scope::ConsoleRecallConfig,
        parameter_safe: crate::model::parameter_safe::ParameterSafe,
        cue_list_window: Option<crate::persistence::show_file::WindowPlacement>,
    },
    /// A save finished. `fingerprint` is the edit fingerprint of what was
    /// written, which becomes the "no unsaved changes" baseline.
    /// `show` is [`show_switch::current_show`] as it was when the save started.
    ShowFileSaved {
        path: String,
        fingerprint: u64,
        show: u64,
    },
    ShowFileError(String),
    /// A file dialog was answered; `path` is `None` if it was cancelled.
    FileDialogDone {
        purpose: file_dialog::Purpose,
        path: Option<std::path::PathBuf>,
    },
    /// Offline mode kept a cue trigger from going out or coming in; the
    /// sentence says which, for the banner.
    OfflineHeldBack(String),
    /// Setup → Session report… finished: the written path, or the error.
    SessionReportDone(Result<String, String>),
    /// New finished clearing the show, so the UI can take a fresh
    /// "no unsaved changes" baseline.
    NewShowCreated,
    /// An Open or New is over, and its result event (sent just before) has
    /// been handled. Dropping the guard lets autosave run again.
    ShowSwitchDone(show_switch::ShowSwitch),
    /// An autosave write task finished. `wrote` is false when the content
    /// fingerprint was unchanged (nothing written). Carries the new
    /// fingerprint so the UI updates its dedup baseline and clears the
    /// in-flight guard. After a failed write, `error` says why and the
    /// fingerprint is the previous one, so the next interval tries again
    /// (audit R9).
    AutosaveCompleted {
        fingerprint: u64,
        wrote: bool,
        error: Option<String>,
    },
    /// A load failed because the file looks truncated or has a bad header.
    /// Carries the original path and the recovery candidates (backups +
    /// autosaves) found for that show, so the UI can offer recovery.
    ShowFileCorrupt {
        path: String,
        candidates: Vec<crate::persistence::backup::RecoveryCandidate>,
    },
    IpadConnected,
    IpadConnectionFailed(String),
    /// Mode 2: the console's iPad port doesn't answer. `lost`: it did before.
    IpadSilent {
        lost: bool,
    },
    /// GO, Prev or a cue's own Fire was asked for with no engine to carry it
    /// out: no connection, or one still being set up.
    CueNotFired,
    FadeProgress {
        cue_number: f32,
        progress: f32,
        done: bool,
    },
    MonitorClientConnected {
        name: String,
    },
    MonitorClientDisconnected {
        name: String,
    },
    MonitorServerStarted,
    MonitorServerFailed(String),
    WebServerStarted,
    WebServerFailed(String),
    /// The QLab / external trigger listener didn't start (a bad allowlist,
    /// or the port in use). It used to be logged only (audit M14).
    TriggerListenerFailed(String),
    /// What declaring the app in Go.dot came to: its `/godot/declared` and
    /// `/godot/described` answers, or why it failed. Shown as the Setup
    /// status line.
    GoDotNotice(crate::console::godot_link::GoDotNotice),
    /// A snapshot's cue was made or updated in Go.dot.
    GoDotCaptured {
        /// `created` or `updated`.
        outcome: String,
        /// The cue's number and name in Go.dot, as they now stand.
        number: String,
        name: String,
        /// How many messages the cue holds.
        messages: usize,
        /// Which capture it was: "recall cue" or "console capture".
        what: String,
    },
    /// A capture into Go.dot failed; the sentence says why, for the
    /// Snapshots status line.
    GoDotCaptureFailed(String),

    // ─── App-internal commands triggered by macro steps ──────────────
    //
    // The macro engine emits these events instead of calling app-side
    // helpers directly — keeps the engine ↔ UI coupling thin (the
    // engine doesn't need handles to CueManager, SnapshotEngine, the
    // setup-tab connection helpers, etc.). The UI thread drains them
    // in `HiJackApp::drain_events` and dispatches to the appropriate
    // existing handler (cue_transport::fire_go etc.).
    //
    /// Macro step requested a Go (advance to next cue).
    MacroFireGo,
    /// Macro step requested a Prev (step back to previous cue).
    MacroFirePrev,
    /// Macro step requested a console connect using current Setup
    /// settings.
    MacroConnect,
    /// Macro step requested a disconnect. **Note:** this tears down
    /// the connection running the macro — subsequent steps in the
    /// same macro will not execute, except a Connect.
    MacroDisconnect,
    /// Macro step requested a direct snapshot recall (bypasses cue
    /// list).
    MacroRecallSnapshot {
        snapshot_id: uuid::Uuid,
    },
    /// Macro step requested applying a palette to a specific channel.
    MacroRecallPalette {
        palette_id: uuid::Uuid,
        channel: crate::model::channel::ChannelId,
    },
    /// Macro step requested a QLab OSC action — send `addr` (with the
    /// optional `string_arg`) to the configured QLab destination.
    /// `label` is the human-readable action name shown in failure
    /// messages. The macro engine constructs the address; the app
    /// thread just routes it to QLab using the current Setup-tab
    /// QLab IP / port.
    MacroQLabSend {
        addr: String,
        string_arg: Option<String>,
        label: String,
    },

    // ─── Stream Deck integration ─────────────────────────────────────
    //
    // The Stream Deck engine runs on a dedicated background thread
    // (HID I/O is sync). Button presses and connection-state changes
    // arrive here and are drained on the UI thread, which then fires
    // the next-to-fire macro for the pressed button and/or refreshes
    // the LCD via the engine's command channel.
    //
    /// One physical button on the connected Stream Deck was pressed
    /// (transition to "down"). `button_idx` is the device's 0-based
    /// row-major index.
    StreamDeckButtonPressed {
        button_idx: usize,
    },
    /// Connection succeeded; UI should resize its config to match
    /// `button_count` and push initial LCD labels.
    StreamDeckConnected {
        device_name: String,
        button_count: u8,
    },
    /// Device dropped (unplugged, read error, or operator disabled).
    StreamDeckDisconnected,
    /// Driver-level error, surfaced as a status string for the UI.
    StreamDeckError {
        message: String,
    },

    // ─── Fader sidecar ───────────────────────────────────────────────
    //
    // The sidecar MIDI engine runs on a dedicated background thread
    // (midir handles are !Send). Connection-state changes arrive here;
    // the app thread updates the Sidecar tab status and triggers a
    // console-wins surface sync on (re)connect. Hardware *events*
    // don't pass through here — they flow straight to the sidecar
    // service over its own channel.
    //
    /// A sidecar port slot's MIDI input (+ optional feedback output)
    /// connected. `port` is 0-based.
    SidecarMidiConnected {
        port: u8,
        input: String,
        output: Option<String>,
    },
    /// A port slot's feedback output came up after its input.
    SidecarOutputConnected {
        port: u8,
    },
    /// A sidecar port slot dropped (unplugged or operator disconnect).
    SidecarMidiDisconnected {
        port: u8,
    },
    /// Driver-level error, surfaced as a status string for the UI.
    SidecarError {
        message: String,
    },

    // ─── App update check ────────────────────────────────────────────
    /// Result of a GitHub "latest release" lookup (auto on launch or the
    /// Setup-tab "Check for updates" button). Drained on the UI thread into
    /// `setup.update_status` for the version footer.
    UpdateCheckResult(crate::version::UpdateStatus),
}
