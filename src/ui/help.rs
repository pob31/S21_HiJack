//! Centralized, localization-ready help-bubble (tooltip) catalog.
//!
//! Every help string the UI shows on hover is keyed by a [`HelpKey`] and
//! authored in English here — the canonical reference. [`meta`] is an
//! exhaustive match, so the build fails if a key ever lacks English text:
//! the reference language can never go missing.
//!
//! Call sites pass only the key:
//! ```ignore
//! some_response.on_hover_text(help(HelpKey::CueUndo));
//! ```
//!
//! [`help`] returns the active language's translation, falling back to the
//! English reference per-key when a translation is absent. English is
//! allocation-free (`Cow::Borrowed`); only a translated tooltip clones a
//! short string.
//!
//! Translations live in **external JSON files loaded at runtime** — the UI
//! itself stays English-only, only these bubbles localize, and a new
//! language is added by dropping a file (no recompile). The loader and the
//! active-language plumbing are added in the localization phase; until a
//! locale is active, every bubble renders in English.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};

use eframe::egui;
use tracing::{info, warn};

/// Stable identifier for one help bubble. Adding a tooltip means adding a
/// variant here plus its English text in [`meta`]. The *variant* is the
/// stable key as far as call sites are concerned — renaming it is safe; only
/// the [`HelpMeta::id`] string (the translator-facing JSON key) must stay
/// fixed once shipped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HelpKey {
    // ── Generic ──
    Dismiss,
    PickColor,

    // ── Cue transport / cue list ──
    CueUndo,
    CuePrev,
    CueGo,
    CueSkip,
    CueListOpen,
    CueListJump,

    // ── Top bar / banners (app.rs) ──
    OfflineToggle,
    SnapshotReRecall,

    // ── Advanced settings ──
    AdvancedDiagnostics,
    AdvancedPacing,
    AdvancedScale,

    // ── Main tab bar ──
    TabSetup,
    TabMacros,
    TabGangs,
    TabPanLink,
    TabSidecar,
    TabSnapshots,
    TabMonitor,
    TabOscLog,
    TabInspector,
    TabProbe,

    // ── Shared widgets ──
    LongPressConfirm,

    // ── Macros ──
    MacroLearnReady,
    MacroLearnNeedsConn,
    MacroClearSelection,
    MacroDedupSelected,
    MacroDeleteSelected,
    MacroZeroDelaySelected,
    MacroStepSelectHint,
    MacroKeepOnlyStep,
    MacroDeleteStep,
    MacroResetStepDelay,
    MacroMirrorInbound,
    MacroQlabCueNumber,
    MacroAddSwatch,

    // ── Stream Deck ──
    StreamDeckClose,
    StreamDeckEnable,
    StreamDeckDisable,
    StreamDeckOpenPanel,

    // ── Fader sidecar ──
    SidecarEnable,
    SidecarDisable,
    SidecarInputPort,
    SidecarOutputPort,
    SidecarMidiDisconnect,
    SidecarLearnStart,
    SidecarLearnNeedsConn,
    SidecarLearnConsole,
    SidecarLearnHardware,
    SidecarLearnConfirm,
    SidecarLearnReplace,
    SidecarLearnCancel,
    SidecarLearnRawOsc,
    SidecarBindingEnabled,
    SidecarBindingFeedback,
    SidecarBindingMode,
    SidecarBindingTaper,
    SidecarBindingStep,
    SidecarBindingRelearn,
    SidecarBindingDelete,
    SidecarBindingPort,
    SidecarBindingColor,
    SidecarDisplay,
    SidecarSyncNow,
    SidecarSyncOff,

    // ── Pan Link ──
    PanLinkRevert,
    PanLinkApply,

    // ── Setup ──
    SetupConsoleIp,
    SetupConsoleIpWarning,
    SetupConsolePort,
    SetupLocalPort,
    SetupIpadConsolePort,
    SetupIpadLocalPort,
    SetupIpadReplyPort,
    SetupIpadListenPort,
    SetupIpadIp,
    SetupQlabHost,
    SetupQlabPort,
    SetupQlabPatchApp,
    SetupQlabPatchConsole,
    SetupCueingSystem,
    SetupGodotHost,
    SetupGodotPort,
    SetupTriggerPort,
    SetupMonitorPort,
    SetupOpenShow,
    SetupSaveShow,
    SetupSaveShowAs,
    SetupAdvanced,

    // ── Snapshots ──
    SnapshotAutoUpdate,
    SnapshotSelectRecalled,
    SnapshotSort,
    SnapshotConsoleFollowReq,
    SnapshotRecallNoScopeReq,
    SnapshotBulkShift,

    // ── Scope editor ──
    ScopeNoLiveParam,
    ScopeConsoleConflict,

    // ── Monitor ──
    MonitorAddProfile,
    MonitorEditProfile,
    MonitorProfilePin,
    MonitorReorder,
    MonitorReorderDone,
    MixCopyOpen,
    MixCopyPickInputs,
    MixCopyCopy,
    MixCopyPan,
    MixCopyPaste,
    MixCopyUndo,

    // ── Diagnostics: OSC Log ──
    OscLogFilter,
    OscLogShowIn,
    OscLogShowOut,
    OscLogShowIpadToConsole,
    OscLogShowIpadFromConsole,
    OscLogPause,
    OscLogClear,

    // ── Diagnostics: Inspector ──
    InspectorFilter,
    InspectorTypeAll,
    InspectorTypeFilter,
    InspectorSortHeader,

    // ── Diagnostics: Protocol probe ──
    ProbeSurfacePad,
    ProbeSurfaceSd,
    ProbeSdHost,
    ProbeSdConsolePort,
    ProbeSdLocalPort,
    ProbeChannel,
    ProbePushWindow,
    ProbeWrite,
    ProbePull,
    ProbePush,
    ProbeStop,
    ProbeConfirmActed,
    ProbeConfirmNoEffect,
    ProbeFreePath,
    ProbeFreeKind,
    ProbeFreeValue,
    ProbeChase,
    ProbeNotes,
    ProbeSaveReport,
    ProbeClear,

    // ── Gang parameter sections ──
    GangFaderMutePan,
    GangName,
    GangInputGain,
    GangTrim,
    GangPolarity,
    GangBalanceWidth,
    GangDelay,
    GangDigitube,
    GangEq,
    GangDyn1,
    GangDyn2,
    GangSends,
    GangGroupRouting,
    GangInserts,
    GangCgMembership,
    GangGraphicEq,
    GangMatrixSends,

    // ── Appearance ──
    ThemeDark,
    ThemeLight,

    // ── Palettes ──
    PaletteCapture,
    PaletteRecapture,
    PaletteStoreChanges,
    PaletteStoreAll,
    PaletteRevert,
    PaletteDelete,
    PaletteLinkedOther,

    // ── Snapshot / cue actions ──
    SnapshotCaptureNow,
    SnapshotRecall,
    SnapshotRecapture,
    SnapshotUndo,
    SnapshotApplyScope,
    SnapshotQlabCreateTrigger,
    SnapshotQlabExportFull,
    SnapshotGodotRecall,
    SnapshotGodotIgnoreScope,
    SnapshotGodotExportConsole,
    CueAdd,
    CueSaveChanges,
    CueDiscardChanges,

    // ── Scope-editor templates ──
    ScopeTemplateLoad,
    ScopeTemplateSave,

    // ── Monitor channel picker ──
    MonitorPickerCancel,
    MonitorPickerSave,

    // ── Gang controls ──
    GangEnableToggle,
    GangPause,
    GangNeedsEnable,
    GangRelative,
    GangAbsolute,
    GangPanOff,
    GangPanOn,
    GangPanReversed,
    GangEdit,

    // ── Scope-editor modes / actions ──
    ScopeModeScope,
    ScopeModePreWait,
    ScopeModeFade,
    ScopeClearAll,
    ScopeClearChanges,
    ScopeClearChangesDisabled,
    ScopeModeSafe,
    ScopeSafeToggle,
    ScopeSafeClearAll,
    ScopeSafedCell,
    SnapshotSafeToggle,
    SnapshotSafeEmpty,
    ScopeCellEditorValue,
    ScopeCellEditorSend,
    ScopeCellEditorTiming,
    ScopeCellEditorInScope,
    ScopeCellEditorInScopeAuto,
    ScopeCloseSave,
    ScopeCloseDiscard,
    ScopeEditOpen,

    // ── Setup modes / network ──
    UiModeFull,
    UiModeLiveMusic,
    UiModeTheatre,
    ConnModeMode1,
    ConnModeMode2,
    ConnModeMode3,
    ConnModeDisabled,
    ConnModePadFamily,
    ConsoleFamilySSeries,
    ConsoleFamilySdRange,
    ConsoleFamilyQuantum,
    SetupNetwork,
    SetupCoverage,
    SetupNewShow,
    SetupSessionReport,

    // ── Palettes (capture form) ──
    PaletteChannelType,
    PaletteChannelNumber,
    PaletteName,
    PaletteInclude,
    PaletteRename,

    // ── Monitor channel picker ──
    MonitorRipple,
    MonitorRippleCancel,
    MonitorRippleConfirm,
    MonitorDeselectAll,
    MonitorSelectAll,

    // ── Show recovery dialog ──
    RecoveryLoad,
    RecoveryLoadInvalid,
    RecoverySaveOriginal,
    RecoveryCancel,

    // ── Pan Link ──
    PanLinkClearSelection,

    // ── Recall-scope popup ──
    RecallScopePrevChannel,
    RecallScopeNextChannel,

    // ── Snapshots / cues (secondary) ──
    SnapshotEditScope,
    SnapshotEditExistingScope,
    SnapshotClearScope,
    CueNumber,
    CueName,
    CueConsoleRow,
    SnapshotScopeOverride,
    SnapshotScopeOverrideTemplate,
    ScopeEditorOk,
    ScopeEditorApplyToSnapshot,
    ScopeEditorSaveScopeInSafeMode,
    ScopeOverrideMasksEdit,
    SnapshotPicker,
    ShiftApply,
    ShiftClose,
    ShiftFromRow,
    ShiftDelta,

    // ── More combos ──
    ScopeTemplateCombo,
    GangChannelType,

    // ── Gang editor form ──
    GangNewName,
    GangNewMembers,
    GangSave,
    GangCancelEdit,

    // ── Macros: step builder ──
    MacroNewName,
    MacroCreate,
    MacroRun,
    MacroLearnStopSave,
    MacroLearnDiscard,
    MacroRename,
    MacroTrackDirty,
    MacroAddStepKind,
    MacroAddStepCommit,
    MacroStepMode,
    MacroStepValue,
    MacroStepDelay,
    MacroWizardChannelType,
    MacroWizardChannelNumber,
    MacroWizardSection,
    MacroWizardParameter,
    MacroTargetMacro,
    MacroTargetSnapshot,
    MacroTargetPalette,
    MacroPaletteChannelType,
    MacroPaletteChannelNumber,

    // ── Stream Deck: setup panel ──
    StreamDeckDevice,
    StreamDeckButtonMacro,
    StreamDeckAddStep,

    // ─────────────────────────────────────────────────────────────────────
    // Inline warnings & explanatory text (localization pass 2)
    //
    // These are NOT widget tooltips in the usual sense — they back inline
    // warning strings, validation errors, empty-state hints, mode/feature
    // explanations, and dialog paragraphs that the UI shows as plain text.
    // The English text stays visible on screen; hovering it surfaces this
    // (translatable) bubble so limited-English operators get a translation.
    // ─────────────────────────────────────────────────────────────────────

    // ── Bottom banners (app.rs) ──
    BannerOffline,
    BannerGangsDisconnected,
    BannerSnapshotsDisconnected,
    BannerNetworkMismatch,
    BannerGangOverlap,
    BannerWebMonitorOff,
    BannerSidecarOff,
    BannerSidecarNoSurface,
    BannerSidecarDisconnected,

    // ── Show recovery dialog (text) ──
    RecoveryInfoCorrupt,
    RecoveryInfoNoBackups,
    RecoveryInfoChoose,

    // ── Setup: mode / coverage explanations ──
    SetupInfoMode1,
    SetupInfoMode2,
    SetupInfoLiveMusic,
    SetupInfoTheatre,
    SetupInfoCoverage,
    SetupInfoChooseMode,

    // ── Setup: validation & connection warnings ──
    SetupWarnInvalidConsolePort,
    SetupWarnInvalidLocalPort,
    SetupWarnDuplicatePort,
    SetupWarnInvalidTriggerPort,
    SetupWarnInvalidIpadConsolePort,
    SetupWarnInvalidIpadLocalPort,
    SetupWarnIpadIpRequired,
    SetupWarnInvalidConsoleAddr,
    SetupWarnInvalidLocalIp,
    SetupWarnInvalidIpadIp,
    SetupWarnFilePathRequired,
    SetupWarnConnectionFailed,
    SetupWarnShowFileError,
    SetupWarnShowCorrupt,
    SetupWarnIpadConnFailed,
    SetupWarnIpadSilent,
    SetupWarnShowConnection,
    SetupWarnMonitorServerFailed,
    SetupWarnWebServerFailed,
    SetupWarnTriggerListenerFailed,

    // ── Snapshots / cues (inline text) ──
    SnapshotInfoScopeHint,
    SnapshotInfoEmpty,
    CueInfoEmpty,
    CueInfoConnectToFire,
    ShiftInfoExplain,
    CueWarnNeedsSnapshot,

    // ── Palettes (inline text) ──
    PaletteInfoEmpty,
    PaletteInfoSelectHint,
    PaletteInfoNoSnapshots,
    PaletteWarnInvalidChannel,
    PaletteWarnNoKind,

    // ── Monitor (inline text) ──
    MonitorInfoWebPrepare,
    MonitorWarnNoLan,
    MonitorInfoBrowserHint,
    MonitorInfoNoAux,
    MonitorInfoEmpty,

    // ── Pan Link (inline text) ──
    PanLinkWarnNoInputs,
    PanLinkInfoNoAuxes,
    PanLinkInfoInstructions,

    // ── Macros (inline text) ──
    MacroInfoEmpty,
    MacroInfoSelectToEdit,
    MacroInfoNoSteps,
    MacroInfoSdNoSteps,
    MacroWarnAddStepMissing,

    // ── Gangs (inline text) ──
    GangsInfoEmpty,
    GangsWarnNoMembers,
    GangsWarnNoSection,
    GangsWarnMinMembers,
    GangsWarnReversedPan,
    GangsWarnFaderSpread,

    // ── Advanced settings (inline text) ──
    AdvancedLanguage,
}

/// One catalog entry: the stable JSON key id plus the canonical English text.
pub struct HelpMeta {
    /// Stable key used in translation JSON files. **Never rename once
    /// shipped** — it is the contract with translator-maintained files.
    pub id: &'static str,
    /// Canonical English text — the reference shown when no translation
    /// exists for the active language.
    pub english: &'static str,
}

/// The catalog: single source of truth mapping each [`HelpKey`] to its JSON
/// id and English text. Exhaustive, so the compiler guarantees no key is
/// ever missing its English reference.
fn meta(key: HelpKey) -> HelpMeta {
    use HelpKey::*;
    let (id, english): (&'static str, &'static str) = match key {
        // ── Generic ──
        Dismiss => ("app.dismiss", "Dismiss"),
        PickColor => ("color.pick", "Pick a color"),

        // ── Cue transport / cue list ──
        CueUndo => ("cue.undo", "Undo the last cue / snapshot recall."),
        CuePrev => ("cue.prev", "Recall the previous cue."),
        CueGo => ("cue.go", "Recall the next cue."),
        CueSkip => (
            "cue.skip",
            "Skip — advance to the next cue without recalling it.",
        ),
        CueListOpen => ("cue.list_open", "Open the cue list."),
        CueListJump => ("cue.list_jump", "Jump to this cue and recall it."),

        // ── Top bar / banners ──
        OfflineToggle => (
            "app.offline_toggle",
            "Offline mode: drops every inbound and outbound OSC message. \
             Cues fire no triggers (OSC, MIDI, Go.dot) and incoming triggers \
             are ignored. Lets you edit show data without affecting the desk. \
             Toggle back to Online to resume: the app then reads every value \
             from the desk again, and gangs and pan links wait until it has.",
        ),
        SnapshotReRecall => (
            "snapshot.re_recall",
            "Re-recall this snapshot now to confirm nothing drifted",
        ),

        // ── Advanced settings ──
        AdvancedDiagnostics => (
            "advanced.diagnostics",
            "Adds OSC Log and Inspector tabs to the main tab bar.",
        ),
        AdvancedPacing => (
            "advanced.pacing",
            "Delay inserted between consecutive OSC messages so a long sequence \
             doesn't flood the console. Applies to snapshot recall and macros. \
             0 = no pacing.",
        ),
        AdvancedScale => (
            "advanced.scale",
            "Manual UI size multiplier, applied on top of the automatic display \
             scaling. 100% = automatic scaling only.",
        ),

        // ── Main tab bar ──
        TabSetup => (
            "tab.setup",
            "Connection, display mode, and show-file load/save.",
        ),
        TabMacros => ("tab.macros", "Record, edit and fire macros."),
        TabGangs => (
            "tab.gangs",
            "Link channels so a parameter change on one propagates to the others.",
        ),
        TabPanLink => (
            "tab.pan_link",
            "Link an input channel's pan to its aux send pans.",
        ),
        TabSidecar => (
            "tab.sidecar",
            "Map hardware MIDI faders and encoders to console parameters \
             or external OSC targets.",
        ),
        TabSnapshots => (
            "tab.snapshots",
            "Capture and recall console state as snapshots and cues.",
        ),
        TabMonitor => (
            "tab.monitor",
            "Live channel meters and remote monitoring clients.",
        ),
        TabOscLog => (
            "tab.osc_log",
            "Live log of OSC traffic to and from the console.",
        ),
        TabInspector => ("tab.inspector", "Inspect the live parameter state mirror."),
        TabProbe => (
            "tab.probe",
            "Verify on real hardware what a console's OSC surface can do: accept \
             writes, answer queries, and report the desk's own moves.",
        ),

        // ── Shared widgets ──
        LongPressConfirm => ("widget.long_press_confirm", "Hold {ms} ms to confirm."),

        // ── Macros ──
        MacroLearnReady => (
            "macro.learn_ready",
            "Record every parameter change made on the console into a new macro.",
        ),
        MacroLearnNeedsConn => (
            "macro.learn_needs_conn",
            "Connect to the console first — Learn captures inbound parameter changes.",
        ),
        MacroClearSelection => ("macro.clear_selection", "Clear the multi-selection"),
        MacroDedupSelected => (
            "macro.dedup_selected",
            "For every selected step, drop the unselected steps with \
             the same (channel, parameter)",
        ),
        MacroDeleteSelected => ("macro.delete_selected", "Remove every selected step"),
        MacroZeroDelaySelected => (
            "macro.zero_delay_selected",
            "Set delay to 0 ms on every selected step",
        ),
        MacroStepSelectHint => (
            "macro.step_select_hint",
            "Click to select; Ctrl/Cmd-click to toggle; \
             Shift-click to range-select.",
        ),
        MacroKeepOnlyStep => (
            "macro.keep_only_step",
            "Keep only this step for its (channel, parameter); \
             remove the rest",
        ),
        MacroDeleteStep => ("macro.delete_step", "Delete this step"),
        MacroResetStepDelay => ("macro.reset_step_delay", "Reset this step's delay to 0 ms"),
        MacroMirrorInbound => (
            "macro.mirror_inbound",
            "Mirror the most-recent inbound parameter from the console into \
             the form below so you can hit Add Step without retyping.",
        ),
        MacroQlabCueNumber => (
            "macro.qlab_cue_number",
            "Cue number — free-form string (numbers, letters, dots). QLab: \
             sent as `/go <number>`. Go.dot: parks its standby on the cue \
             with that exact number, then GO.",
        ),
        MacroAddSwatch => (
            "macro.add_swatch",
            "Add the current color to your saved swatches (per show)",
        ),

        // ── Stream Deck ──
        StreamDeckClose => (
            "streamdeck.close",
            "Close Stream Deck setup and go back to the \
             macro step editor.",
        ),
        StreamDeckEnable => (
            "streamdeck.enable",
            "Enable the Stream Deck integration. Auto-connects to \
             the previously-selected device if it's plugged in; \
             otherwise open Setup… to pick one.",
        ),
        StreamDeckDisable => (
            "streamdeck.disable",
            "Disable the Stream Deck integration. Disconnects the \
             device but preserves your button maps.",
        ),
        StreamDeckOpenPanel => (
            "streamdeck.open_panel",
            "Open the Stream Deck panel — device selection, \
             button grid, per-button macro sequences.",
        ),

        // ── Fader sidecar ──
        SidecarEnable => (
            "sidecar.enable",
            "Enable the sidecar. Starts by pushing the console's current \
             values out to the motors — the hardware never overwrites the \
             console on enable.",
        ),
        SidecarDisable => (
            "sidecar.disable",
            "Temporarily disable the sidecar in both directions. The MIDI \
             connection and all bindings are kept; re-enable is instant.",
        ),
        SidecarInputPort => (
            "sidecar.input_port",
            "MIDI input the sidecar surface sends on. Remembered on this \
             computer and auto-reconnected at launch and after replugs.",
        ),
        SidecarOutputPort => (
            "sidecar.output_port",
            "MIDI output for motor, display and colour feedback. Auto \
             matches the input's port name, including Windows' \
             MIDIIN2/MIDIOUT2 pairs; override if your device exposes \
             differently-named ports.",
        ),
        SidecarMidiDisconnect => (
            "sidecar.midi_disconnect",
            "Disconnect the sidecar MIDI device and stop auto-reconnecting.",
        ),
        SidecarLearnStart => (
            "sidecar.learn_start",
            "Create a binding: first move a fader or knob on the console, \
             then move the sidecar control that should drive it.",
        ),
        SidecarLearnNeedsConn => (
            "sidecar.learn_needs_conn",
            "Connect to the console first — Learn captures the parameter \
             from inbound console traffic. (External OSC targets can be \
             entered without a console.)",
        ),
        SidecarLearnConsole => (
            "sidecar.learn_console",
            "Move the target on the console itself (or in this app). Only \
             continuous parameters (faders, sends, pans, gains) can be \
             bound to a fader or encoder.",
        ),
        SidecarLearnHardware => (
            "sidecar.learn_hardware",
            "Now move the sidecar control. A deliberate move is required — \
             brushing a fader won't bind it. Turn an encoder a few clicks \
             each way: one direction alone doesn't show which encoding it \
             uses. 14-bit pairs, relative encoders and pitch-bend faders are \
             detected automatically. Learning stops after 30 s with nothing \
             detected.",
        ),
        SidecarLearnConfirm => (
            "sidecar.learn_confirm",
            "Save this binding. Motor feedback and a sensible value curve \
             are preset from the target; everything is editable afterwards.",
        ),
        SidecarLearnReplace => (
            "sidecar.learn_replace",
            "This hardware control already drives another binding — \
             confirming replaces that binding.",
        ),
        SidecarLearnCancel => ("sidecar.learn_cancel", "Abandon this learn without saving."),
        SidecarLearnRawOsc => (
            "sidecar.learn_raw_osc",
            "Bind to an external OSC target (host, port, path) instead of \
             a console parameter. The scaled value is appended as a float \
             argument. No motor feedback for external targets.",
        ),
        SidecarBindingEnabled => (
            "sidecar.binding_enabled",
            "Enable or park this one binding (the big ON/OFF switch \
             pauses the whole sidecar).",
        ),
        SidecarBindingFeedback => (
            "sidecar.binding_feedback",
            "Push console changes back to this motorized control.",
        ),
        SidecarBindingMode => (
            "sidecar.binding_mode",
            "How this control's MIDI messages are interpreted. Fix this \
             if auto-detection guessed the wrong relative encoding.",
        ),
        SidecarBindingTaper => (
            "sidecar.binding_taper",
            "Value curve between hardware travel and the target. The \
             fader law puts unity at about 3/4 travel like the console; \
             linear maps travel straight onto a min–max range.",
        ),
        SidecarBindingStep => (
            "sidecar.binding_step",
            "Encoder sensitivity — how many ticks cover the full range.",
        ),
        SidecarBindingRelearn => (
            "sidecar.binding_relearn",
            "Re-capture the hardware control for this binding (keeps the \
             target).",
        ),
        SidecarBindingDelete => ("sidecar.binding_delete", "Delete this binding."),
        SidecarBindingPort => (
            "sidecar.binding_port",
            "Which MIDI port this control is on. A surface with more than \
             eight faders has one port per bank of eight; Learn sets this.",
        ),
        SidecarBindingColor => (
            "sidecar.binding_color",
            "Strip colour shown on the surface. Auto uses the desk's colour \
             for the channel type, as in the channel pickers: blue inputs, \
             purple auxes, burgundy groups and masters, yellow control \
             groups, green matrices.",
        ),
        SidecarDisplay => (
            "sidecar.display",
            "What the surface's displays and colour LEDs speak. Each strip \
             then shows the bound channel's name, the value, and the \
             channel's colour. Mackie Control: two rows of 7 characters and \
             8 colours (X-Touch and compatibles). Asparion D700: three rows \
             and full RGB on the encoders. Off sends no display traffic.",
        ),
        SidecarSyncOff => (
            "sidecar.sync_off",
            "The sidecar is off, so there is nothing to sync. Switch it ON \
             first; switching on syncs the surface by itself.",
        ),
        SidecarSyncNow => (
            "sidecar.sync_now",
            "Push the console's current values to all motorized controls \
             now (\"console wins\").",
        ),

        // ── Pan Link ──
        PanLinkRevert => (
            "panlink.revert",
            "Discard staged changes and resync with the live bindings.",
        ),
        PanLinkApply => (
            "panlink.apply",
            "Commit staged links. Aux send pans don't move until \
             the input main pan next changes.",
        ),

        // ── Setup ──
        SetupConsoleIp => ("setup.console_ip", "S21 console IP address."),
        SetupConsoleIpWarning => (
            "setup.console_ip_warning",
            "Console IP isn't on the selected NIC's network \
             (first two octets differ — unreachable even with /16). \
             Click to dismiss.",
        ),
        SetupConsolePort => (
            "setup.console_port",
            "Console port — daemon sends GP OSC here.",
        ),
        SetupLocalPort => (
            "setup.local_port",
            "Local port the daemon listens on for GP OSC from the console.",
        ),
        SetupIpadConsolePort => (
            "setup.ipad_console_port",
            "Console iPad-protocol port — daemon sends here.",
        ),
        SetupIpadLocalPort => (
            "setup.ipad_local_port",
            "Local port the daemon listens on for iPad-protocol traffic.",
        ),
        SetupIpadReplyPort => (
            "setup.ipad_reply_port",
            "Port on the iPad — daemon sends to it here.",
        ),
        SetupIpadListenPort => (
            "setup.ipad_listen_port",
            "Local port the daemon listens on for iPad→daemon traffic.",
        ),
        SetupQlabPort => (
            "setup.qlab_port",
            "QLab's OSC listen port — daemon sends cue-build commands here.",
        ),
        SetupTriggerPort => (
            "setup.trigger_port",
            "Local port the daemon listens on for cue triggers from QLab.",
        ),
        SetupQlabPatchApp => (
            "setup.qlab_patch_app",
            "QLab network patch for cues that recall via this app \
             (/snapshot/recall). Point that patch at this computer's \
             trigger port in QLab.",
        ),
        SetupQlabPatchConsole => (
            "setup.qlab_patch_console",
            "QLab network patch for per-parameter cues that fire straight \
             at the console. Point that patch at the console's OSC port in \
             QLab.",
        ),
        SetupMonitorPort => (
            "setup.monitor_port",
            "Local port for the Flutter monitor app — leave blank to disable.",
        ),
        SetupOpenShow => (
            "setup.open_show",
            "Pick a show file and load it. Save As… to save to \
             a new path.",
        ),
        SetupSaveShow => (
            "setup.save_show",
            "Save to the path shown above. If empty, prompts for a \
             location.",
        ),
        SetupSaveShowAs => (
            "setup.save_show_as",
            "Pick a new location and save there. Useful when the \
             path field already points at a different file.",
        ),
        SetupIpadIp => (
            "setup.ipad_ip",
            "iPad device IP (required for iPad Proxy mode) — read it off the DiGiCo iPad app.",
        ),
        SetupQlabHost => (
            "setup.qlab_host",
            "QLab host — usually 127.0.0.1 if QLab runs on this machine.",
        ),
        SetupCueingSystem => (
            "setup.cueing_system",
            "Which cue system this show writes cues into and drives from \
             triggers and macros: QLab, or Go.dot. Saved with the show.",
        ),
        SetupGodotHost => (
            "setup.godot_host",
            "Go.dot host — usually 127.0.0.1 if Go.dot runs on this machine.",
        ),
        SetupGodotPort => (
            "setup.godot_port",
            "Go.dot's OSC port (8010 by default) — the app sends cue captures, \
             the declare and the Go.dot triggers here.",
        ),
        SetupAdvanced => (
            "setup.advanced",
            "Pacing, diagnostics, and other application preferences.",
        ),

        // ── Snapshots ──
        SnapshotAutoUpdate => (
            "snapshot.auto_update",
            "When recalling a snapshot, write any dirty parameters \
             within the previous snapshot's scope back into it. \
             Captures mid-show tweaks automatically.",
        ),
        SnapshotSelectRecalled => (
            "snapshot.select_recalled",
            "Select each snapshot as it is recalled (by a cue, the Recall \
             button or the console), so it is ready to re-capture without \
             hunting for it in the list.",
        ),
        SnapshotSort => (
            "snapshot.sort",
            "Sort the snapshot list by name, last change or creation time. \
             Click the active one again to reverse the order.",
        ),
        SnapshotConsoleFollowReq => (
            "snapshot.console_follow_req",
            "Requires Mode 2 or Mode 3 (iPad protocol) — the console \
             snapshot list is only reachable via that protocol.",
        ),
        SnapshotRecallNoScopeReq => (
            "snapshot.recall_no_scope_req",
            "Only available for snapshots captured with 'Apply scope on recall' \
             — ApplyOnSave snapshots already filtered at capture time, so there \
             is nothing outside the saved scope to recall.",
        ),
        SnapshotBulkShift => (
            "snapshot.bulk_shift",
            "Bulk-shift every cue's console snapshot when you've \
             inserted or removed snapshots on the console.",
        ),

        // ── Scope editor ──
        ScopeNoLiveParam => ("scope.no_live_param", "no live parameter"),
        ScopeConsoleConflict => (
            "scope.console_conflict",
            "In console session scope, not safed for this channel",
        ),

        // ── Monitor ──
        MonitorAddProfile => (
            "monitor.add_profile",
            "Create a monitoring profile — choose which auxes and inputs a \
             musician's monitor app may control.",
        ),
        MonitorEditProfile => (
            "monitor.edit_profile",
            "Edit this profile's name and permitted channels.",
        ),
        MonitorProfilePin => (
            "monitor.profile_pin",
            "Optional PIN for the web (browser) login. Leave it blank for \
             name-only login; the native monitor app ignores it.",
        ),
        MonitorReorder => (
            "monitor.reorder",
            "Rearrange this profile's channel order — drag the badges, then \
             click Done.",
        ),
        MonitorReorderDone => (
            "monitor.reorder_done",
            "Finish reordering and save the new channel order.",
        ),
        MixCopyOpen => (
            "monitor.mix_copy_open",
            "Copy one aux's mix (the inputs' send level, pan and on/off) and \
             paste it on other auxes, or on the same aux after the console \
             has changed snapshot.",
        ),
        MixCopyPickInputs => (
            "monitor.mix_copy_pick_inputs",
            "Copy the sends of the inputs you pick only. Shift-click takes \
             every input from the last one clicked.",
        ),
        MixCopyCopy => (
            "monitor.mix_copy_copy",
            "Take the sends to the chosen aux as they are now. They are kept \
             until the next copy, also while the console changes snapshot.",
        ),
        MixCopyPan => (
            "monitor.mix_copy_pan",
            "Pan is pasted only from a stereo aux to a stereo aux. An aux \
             counts as stereo unless the console reports it mono (iPad \
             connection) or it is marked mono in the Pan Link tab.",
        ),
        MixCopyPaste => (
            "monitor.mix_copy_paste",
            "Send the copied mix to the chosen auxes, after a confirmation. \
             Parameters held by the safe are left alone.",
        ),
        MixCopyUndo => (
            "monitor.mix_copy_undo",
            "Put back what the last paste overwrote. Available until the \
             next snapshot or cue recall.",
        ),

        // ── Diagnostics: OSC Log ──
        OscLogFilter => (
            "osc_log.filter",
            "Show only messages whose OSC path contains this text.",
        ),
        OscLogShowIn => (
            "osc_log.show_in",
            "Show inbound GP OSC messages (console → daemon).",
        ),
        OscLogShowOut => (
            "osc_log.show_out",
            "Show outbound GP OSC messages (daemon → console).",
        ),
        OscLogShowIpadToConsole => (
            "osc_log.show_ipad_to_console",
            "Show iPad-protocol messages heading to the console (iPad → Console).",
        ),
        OscLogShowIpadFromConsole => (
            "osc_log.show_ipad_from_console",
            "Show iPad-protocol messages heading to the iPad (Console → iPad).",
        ),
        OscLogPause => (
            "osc_log.pause",
            "Pause or resume live capture. While paused the list stays frozen \
             for inspection; traffic still flows.",
        ),
        OscLogClear => ("osc_log.clear", "Discard every captured message."),

        // ── Diagnostics: Inspector ──
        InspectorFilter => (
            "inspector.filter",
            "Filter rows whose channel, parameter, or value contains this text.",
        ),
        InspectorTypeAll => (
            "inspector.type_all",
            "Show parameters for every channel type.",
        ),
        InspectorTypeFilter => (
            "inspector.type_filter",
            "Show only parameters for this channel type.",
        ),
        InspectorSortHeader => (
            "inspector.sort_header",
            "Click to sort by this column; click again to reverse.",
        ),

        // ── Diagnostics: Protocol probe ──
        ProbeSurfacePad => (
            "probe.surface_pad",
            "Probe the DiGiCo Pad surface: bare paths and dB values, sent down the \
             connection this app already holds. Needs a live connection.",
        ),
        ProbeSurfaceSd => (
            "probe.surface_sd",
            "Probe the \"/sd/\" Other-OSC surface: a /sd path prefix and normalized \
             0..1 values. Opens its own UDP socket, so it works without a connection \
             — but the desk must have that device configured.",
        ),
        ProbeSdHost => (
            "probe.sd_host",
            "IP address of the console's Other-OSC device.",
        ),
        ProbeSdConsolePort => (
            "probe.sd_console_port",
            "Port the console's Other OSC device listens on — probes are sent here. \
             It cannot be the port the Pad device already uses; read it off the \
             desk's External Control page.",
        ),
        ProbeSdLocalPort => (
            "probe.sd_local_port",
            "Port this app listens on for that device's replies. Must match the \
             destination port set on the desk, and must be free on this PC — the \
             live Pad link usually holds 9000. The socket is opened per run and \
             closed again.",
        ),
        ProbeChannel => (
            "probe.channel",
            "Input channel the built-in probes address. Pick one you can afford to \
             change — WRITE tests move the real desk.",
        ),
        ProbePushWindow => (
            "probe.push_window",
            "How long a PUSH test listens after you arm it, in seconds. Long enough \
             to walk to the console and move the control.",
        ),
        ProbeWrite => (
            "probe.write",
            "Send a value and watch the DESK. The app cannot tell whether the console \
             acted, so the row waits for your answer.",
        ),
        ProbePull => (
            "probe.pull",
            "Send \"{path}/?\" with no argument and record whatever comes back, \
             including its type and scaling. Nothing coming back is also a result.",
        ),
        ProbePush => (
            "probe.push",
            "Listen without sending anything, then move that control on the console. \
             This is the decisive test: a surface that never reports the desk's own \
             moves cannot drive ganging.",
        ),
        ProbeStop => (
            "probe.stop",
            "Stop listening now and record what arrived so far.",
        ),
        ProbeConfirmActed => (
            "probe.confirm_acted",
            "You watched the console and the parameter changed.",
        ),
        ProbeConfirmNoEffect => (
            "probe.confirm_no_effect",
            "You watched the console and nothing changed.",
        ),
        ProbeFreePath => (
            "probe.free_path",
            "OSC path to probe, sent exactly as typed after the surface prefix. \
             \"{ch}\" is replaced with the probe channel.",
        ),
        ProbeFreeKind => (
            "probe.free_kind",
            "How the value goes on the wire. Chosen explicitly, not guessed, so the \
             console's boolean format can be measured: float 1.0, int 1 and OSC true \
             are three different messages.",
        ),
        ProbeFreeValue => (
            "probe.free_value",
            "Value to send with a WRITE. Ignored by PULL and PUSH, which send no \
             argument.",
        ),
        ProbeChase => (
            "probe.chase",
            "Load this address and value into the free-form row. Nothing is sent \
             until you press WRITE, PULL or PUSH.",
        ),
        ProbeNotes => (
            "probe.notes",
            "Free text copied verbatim into the saved report — console model, \
             firmware, and anything you saw that the table cannot capture.",
        ),
        ProbeSaveReport => (
            "probe.save_report",
            "Write every result, plus the combinations you never ran, to a Markdown \
             file that can be pasted straight into the project's field notes.",
        ),
        ProbeClear => (
            "probe.clear",
            "Discard every result recorded this session. Save the report first.",
        ),

        // ── Gang parameter sections ──
        GangFaderMutePan => (
            "gang.fader_mute_pan",
            "Channel fader level, mute and solo. Pan has its own OFF/ON/REVERSED \
             control on each gang and is no longer linked by this section.",
        ),
        GangName => ("gang.name", "Channel name string."),
        GangInputGain => (
            "gang.input_gain",
            "Head-amp gain, total/computed gain, gain tracking, phantom \
             power, main/alt input switch, stereo mode (input channels only).",
        ),
        GangTrim => (
            "gang.trim",
            "Channel trim level (-40 dB to +40 dB). Available on input, \
             aux, group and matrix channels.",
        ),
        GangPolarity => (
            "gang.polarity",
            "Phase / polarity invert. Available on input, aux, group and \
             matrix channels.",
        ),
        GangBalanceWidth => (
            "gang.balance_width",
            "Stereo balance (-1 to +1) and width — applies to stereo \
             input channels only (GP OSC, input-only per the S21 chart).",
        ),
        GangDelay => ("gang.delay", "Channel delay time and enable."),
        GangDigitube => ("gang.digitube", "Digitube drive, bias and enable."),
        GangEq => (
            "gang.eq",
            "Parametric EQ — band gains, Q, freq, dynamic-EQ \
             settings, EQ on/off.",
        ),
        GangDyn1 => (
            "gang.dyn1",
            "Dynamics 1 — compressor / gate parameters and on/off.",
        ),
        GangDyn2 => (
            "gang.dyn2",
            "Dynamics 2 — second processor parameters and on/off.",
        ),
        GangSends => (
            "gang.sends",
            "Aux send levels and on/off across all aux buses. \
             Only propagates between members of the same channel type.",
        ),
        GangGroupRouting => (
            "gang.group_routing",
            "Group routing — which group buses the channel feeds. \
             Only propagates between same-type members.",
        ),
        GangInserts => ("gang.inserts", "Insert A / B send / return enable."),
        GangCgMembership => (
            "gang.cg_membership",
            "Control Group membership — which CGs the channel belongs \
             to. Settable via the iPad protocol only (Mode 2 / Mode 3) \
             using CGs_level / CGs_mute bitmasks; GP OSC has no \
             CG-membership writer. Only propagates between same-type \
             members.",
        ),
        GangGraphicEq => (
            "gang.graphic_eq",
            "Graphic EQ band gains. Only meaningful when ganging \
             Graphic EQ channels (GEQ1, GEQ2, …).",
        ),
        GangMatrixSends => (
            "gang.matrix_sends",
            "Matrix-send levels and on/off. Only meaningful when \
             ganging Matrix Input channels (MI1, MI2, …).",
        ),

        // ── Appearance ──
        ThemeDark => ("theme.dark", "Use the dark colour theme."),
        ThemeLight => ("theme.light", "Use the light colour theme."),

        // ── Palettes ──
        PaletteCapture => (
            "palette.capture",
            "Capture the selected channel's chosen processing into a new palette.",
        ),
        PaletteRecapture => (
            "palette.recapture",
            "Overwrite this palette with the current state of its channel.",
        ),
        PaletteStoreChanges => (
            "palette.store_changes",
            "Make this palette's in-session adjustments permanent so they're saved with the show.",
        ),
        PaletteStoreAll => (
            "palette.store_all",
            "Make every palette's in-session adjustments permanent so they're saved with the show.",
        ),
        PaletteRevert => (
            "palette.revert",
            "Discard this palette's in-session changes and reload its last-captured values onto the channel.",
        ),
        PaletteDelete => (
            "palette.delete",
            "Delete this palette and unlink it from any snapshots.",
        ),
        PaletteLinkedOther => ("palette.linked_other", "Currently linked to: \"{name}\"."),

        // ── Snapshot / cue actions ──
        SnapshotCaptureNow => (
            "snapshot.capture_now",
            "Capture the current console state into a new snapshot, filtered by the \
             scope above.",
        ),
        SnapshotRecall => (
            "snapshot.recall",
            "Recall the selected snapshot to the console.",
        ),
        SnapshotRecapture => (
            "snapshot.recapture",
            "Overwrite the selected snapshot with the current console state and scope. \
             If 'Apply scope' differs from the snapshot's, the snapshot is converted to it.",
        ),
        SnapshotUndo => (
            "snapshot.undo",
            "Undo the last snapshot recall, restoring the previous values.",
        ),
        SnapshotApplyScope => (
            "snapshot.apply_scope",
            "When the scope is applied: 'On save' stores only in-scope parameters; \
             'On recall' captures the whole console state and filters it on recall \
             (allowing 'Recall without scope').",
        ),
        SnapshotQlabCreateTrigger => (
            "snapshot.qlab_create_trigger",
            "Create a group in QLab whose GO recalls this snapshot: its first cue \
             fires /snapshot/recall <name>. A second cue in it recalls without \
             the scope. Sent to {target}.",
        ),
        SnapshotQlabExportFull => (
            "snapshot.qlab_export_full",
            "Export one network cue per parameter to QLab (grouped). Sent to {target}.",
        ),
        SnapshotGodotRecall => (
            "snapshot.godot_recall",
            "Capture one OSC cue into Go.dot, after its standby, that recalls \
             this snapshot here (/s21/snapshot/recall with its id). Capturing \
             again updates the same cue. Sent to {target}.",
        ),
        SnapshotGodotIgnoreScope => (
            "snapshot.godot_ignore_scope",
            "The Go.dot recall cue recalls every stored parameter, ignoring \
             the snapshot's scope (/s21/snapshot/recall_full).",
        ),
        SnapshotGodotExportConsole => (
            "snapshot.godot_export_console",
            "Capture one OSC cue into Go.dot holding every stored parameter, \
             sent straight to the console. Declare the console in Go.dot \
             first (prefixes /channel /console /digico). Capturing again \
             updates the same cue. Sent to {target}.",
        ),
        CueAdd => (
            "cue.add",
            "Add a new cue to the list from the fields above.",
        ),
        CueSaveChanges => ("cue.save_changes", "Save the edits to the selected cue."),
        CueDiscardChanges => (
            "cue.discard_changes",
            "Drop the unsaved edits to this cue and go where you clicked.",
        ),

        // ── Scope-editor templates ──
        ScopeTemplateLoad => (
            "scope.template_load",
            "Replace the current selection with the chosen scope template.",
        ),
        ScopeTemplateSave => (
            "scope.template_save",
            "Save the current selection as a new scope template named on the left.",
        ),

        // ── Monitor channel picker ──
        MonitorPickerCancel => (
            "monitor.picker_cancel",
            "Discard changes and close without saving the profile.",
        ),
        MonitorPickerSave => (
            "monitor.picker_save",
            "Save this monitoring profile and close.",
        ),

        // ── Gang controls ──
        GangEnableToggle => (
            "gang.enable_toggle",
            "Enable or disable this gang. While off, moving a member doesn't \
             propagate to the others.",
        ),
        GangPause => (
            "gang.pause",
            "Temporarily suspend propagation without unlinking — members keep \
             their grouping; moves stop mirroring until you resume.",
        ),
        GangNeedsEnable => (
            "gang.needs_enable",
            "Enable the gang first to change its mode or pause it.",
        ),
        GangRelative => (
            "gang.relative",
            "Relative mode: moving a member shifts the others by the same delta, \
             preserving their offsets.",
        ),
        GangAbsolute => (
            "gang.absolute",
            "Absolute mode: moving a member sets the others to the same value.",
        ),
        GangPanOff => (
            "gang.pan_off",
            "Pan OFF: channel pan is not linked across this gang — only the \
             selected sections (fader/mute, EQ, etc.) propagate.",
        ),
        GangPanOn => (
            "gang.pan_on",
            "Pan ON: channel pan is linked and follows the gang's Relative / \
             Absolute mode like any other parameter.",
        ),
        GangPanReversed => (
            "gang.pan_reversed",
            "Pan REVERSED: the pair pans away from centre symmetrically — move \
             one channel right and its partner mirrors left. Needs exactly 2 members.",
        ),
        GangEdit => (
            "gang.edit",
            "Load this gang into the editor below to change its members or linked \
             sections.",
        ),

        // ── Scope-editor modes / actions ──
        ScopeModeScope => (
            "scope.mode_scope",
            "Edit which parameters each channel contributes to the scope.",
        ),
        ScopeModePreWait => (
            "scope.mode_pre_wait",
            "Edit each parameter's pre-wait — the delay before it fires on recall.",
        ),
        ScopeModeFade => (
            "scope.mode_fade",
            "Edit each parameter's fade time on recall.",
        ),
        ScopeClearAll => ("scope.clear_all", "Clear the entire scope selection."),
        ScopeClearChanges => (
            "scope.clear_changes",
            "Discard the highlighted live changes — clears the dirty markers only; \
             nothing is sent to the console.",
        ),
        ScopeClearChangesDisabled => (
            "scope.clear_changes_disabled",
            "No unsent changes to clear.",
        ),
        ScopeModeSafe => (
            "scope.mode_safe",
            "Edit the show's safe: parameters that no recall sends, whatever a \
             snapshot's scope says. One matrix for the whole show, saved with \
             it, and it acts as you edit it. Saving is not affected: a capture \
             still stores these parameters. This is the app's own safe, not the \
             console's Recall Safe.",
        ),
        ScopeSafeToggle => (
            "scope.safe_toggle",
            "Switch the whole safe on or off. Off keeps the matrix but recalls \
             ignore it, to compare a recall with and without the safes.",
        ),
        ScopeSafeClearAll => (
            "scope.safe_clear_all",
            "Un-safe every parameter. The next recall sends them again.",
        ),
        ScopeSafedCell => (
            "scope.safed_cell",
            "Safed: recalls do not send this parameter, in scope or not (Safe tab).",
        ),
        SnapshotSafeToggle => (
            "snapshot.safe_toggle",
            "The show's safe holds some parameters back from every recall. \
             Click to switch it on or off. Choose the parameters in the scope \
             editor's Safe tab.",
        ),
        SnapshotSafeEmpty => (
            "snapshot.safe_empty",
            "No parameter is safed. To hold parameters back from every recall, \
             open Edit Scope… and use the Safe tab.",
        ),
        ScopeCellEditorValue => (
            "scope.cell_editor_value",
            "The value the selected snapshot stores for this cell. Enter, or a \
             click elsewhere, keeps the edit; Esc drops it. Nothing is written \
             to the snapshot until the scope window's OK.",
        ),
        ScopeCellEditorSend => (
            "scope.cell_editor_send",
            "Send this value to the console now. No snapshot is selected, so \
             there is nothing to store it in. It acts like a move on the desk \
             and is not undone by Cancel.",
        ),
        ScopeCellEditorTiming => (
            "scope.cell_editor_timing",
            "Set this cell's time in seconds, 0 to 30.",
        ),
        ScopeCellEditorInScope => (
            "scope.cell_editor_in_scope",
            "Put this cell in or out of the scope. With a snapshot selected, OK \
             also writes this choice to that snapshot's own scope, for this \
             cell only.",
        ),
        ScopeCellEditorInScopeAuto => (
            "scope.cell_editor_in_scope_auto",
            "Auto-preselect modified is choosing the scope. Switch it off to \
             put a cell in or out by hand.",
        ),
        ScopeCloseSave => (
            "scope.close_save",
            "Keep everything as edited, as OK does: the working scope, \
             pre-waits, fades and safes stay, and cell edits are written to \
             their snapshot.",
        ),
        ScopeCloseDiscard => (
            "scope.close_discard",
            "Put the working scope, pre-waits, fades and safes back as they \
             were when the window opened, and drop the cell edits. A scope \
             already saved with 'Save scope to …' stays in its snapshot, and \
             is what the working scope goes back to.",
        ),
        ScopeEditOpen => ("scope.edit_open", "The scope window is already open."),

        // ── Setup modes / network ──
        UiModeFull => (
            "ui_mode.full",
            "Full mode: every tab is shown — Snapshots, Macros, Gangs, Pan Link, \
             Monitor, Palettes.",
        ),
        UiModeLiveMusic => (
            "ui_mode.live_music",
            "Live Music mode: hides Snapshots and the cue transport — for bands \
             working without a cue list.",
        ),
        UiModeTheatre => (
            "ui_mode.theatre",
            "Theatre mode: cue-driven workflow; hides the Monitor tab.",
        ),
        ConnModeMode1 => (
            "conn_mode.mode1",
            "Mode 1: GP OSC only — the open protocol, no iPad.",
        ),
        ConnModeMode2 => (
            "conn_mode.mode2",
            "Mode 2: direct iPad protocol — the daemon talks to the console as an iPad.",
        ),
        ConnModeMode3 => (
            "conn_mode.mode3",
            "Mode 3: iPad proxy — the daemon sits between a real iPad and the console.",
        ),
        ConnModeDisabled => (
            "conn_mode.disabled",
            "Disconnect to change the connection mode.",
        ),
        ConnModePadFamily => (
            "conn_mode.pad_family",
            "SD and Quantum consoles always connect as a DiGiCo Pad device — the connection mode applies to S Series only.",
        ),
        ConsoleFamilySSeries => (
            "console_family.s_series",
            "S21 / S31 — GP OSC plus the iPad protocol. The connection mode below applies.",
        ),
        ConsoleFamilySdRange => (
            "console_family.sd_range",
            "SD range — connects as a DiGiCo Pad device; the connection mode below \
             does not apply. Load the SD command set on the console first.",
        ),
        ConsoleFamilyQuantum => (
            "console_family.quantum",
            "Quantum range — connects as a DiGiCo Pad device; the connection mode below \
             does not apply. Load the Quantum command set on the console first.",
        ),
        SetupNetwork => (
            "setup.network",
            "Local network interface the daemon binds to for OSC — pick the NIC on \
             the console's network, or All interfaces.",
        ),
        SetupCoverage => (
            "setup.coverage",
            "Show which console parameters the daemon currently mirrors.",
        ),
        SetupNewShow => (
            "setup.new_show",
            "Start a new, empty show — clears the current snapshots, macros, gangs \
             and palettes.",
        ),
        SetupSessionReport => (
            "setup.session_report",
            "Write a printable report of a console session file (S21/S31 .session, \
             SD or Quantum .ses): cue sheet with notes, setup sheet, processing, \
             sends and the changes from snapshot to snapshot. It opens in your \
             browser; print it from there. The current show is not touched.",
        ),

        // ── Palettes (capture form) ──
        PaletteChannelType => (
            "palette.channel_type",
            "Channel type to capture the palette from.",
        ),
        PaletteChannelNumber => (
            "palette.channel_number",
            "Channel number to capture the palette from.",
        ),
        PaletteName => ("palette.name", "Name for the new palette."),
        PaletteInclude => (
            "palette.include",
            "Include this processing block (EQ / dynamics) when capturing the palette.",
        ),
        PaletteRename => (
            "palette.rename",
            "Rename this palette — press Enter to apply, Escape to cancel.",
        ),

        // ── Monitor channel picker ──
        MonitorRipple => (
            "monitor.ripple",
            "Range-select inputs: click the first, then the last, to select \
             everything between them.",
        ),
        MonitorRippleCancel => ("monitor.ripple_cancel", "Cancel the range selection."),
        MonitorRippleConfirm => (
            "monitor.ripple_confirm",
            "Select every input between the two you picked.",
        ),
        MonitorDeselectAll => ("monitor.deselect_all", "Clear the input selection."),
        MonitorSelectAll => ("monitor.select_all", "Select every input."),

        // ── Show recovery dialog ──
        RecoveryLoad => (
            "recovery.load",
            "Load this backup / autosave copy into the show.",
        ),
        RecoveryLoadInvalid => (
            "recovery.load_invalid",
            "This copy is corrupt and can't be loaded.",
        ),
        RecoverySaveOriginal => (
            "recovery.save_original",
            "Write the recovered show back to the original file path.",
        ),
        RecoveryCancel => ("recovery.cancel", "Close without recovering."),

        // ── Pan Link ──
        PanLinkClearSelection => (
            "panlink.clear_selection",
            "Clear the selected input channels.",
        ),

        // ── Recall-scope popup ──
        RecallScopePrevChannel => ("recall_scope.prev_channel", "Previous channel."),
        RecallScopeNextChannel => ("recall_scope.next_channel", "Next channel."),

        // ── Snapshots / cues (secondary) ──
        SnapshotEditScope => (
            "snapshot.edit_scope",
            "Open the scope editor on the selected snapshot's scope, or with no \
             snapshot selected on the working scope. OK keeps the result as the \
             working scope, used by the next capture or re-capture. To save it \
             into the selected snapshot, use 'Save scope to …' at the bottom of \
             the editor, or re-capture. Right-click a cell in the editor to \
             change the value the snapshot stores for it; OK saves those edits.",
        ),
        SnapshotEditExistingScope => (
            "snapshot.edit_existing_scope",
            "Edit the selected snapshot's scope and per-category pre-wait / fade \
             in place. Timing changes always apply on recall. On an apply-on-save \
             snapshot, paths you add here recall nothing (their values weren't \
             captured) and paths you remove drop from recall — re-capture to \
             include newly added paths.",
        ),
        SnapshotClearScope => ("snapshot.clear_scope", "Clear the scope selection."),
        CueNumber => (
            "cue.number",
            "Cue number — orders the cue list (e.g. 1, 2.5).",
        ),
        CueName => ("cue.name", "Optional name for the cue."),
        CueConsoleRow => (
            "cue.console_row",
            "Console snapshot row to recall on the desk (iPad-protocol modes).",
        ),
        SnapshotScopeOverride => (
            "snapshot.scope_override",
            "Recall this cue with a different scope than the snapshot's own.",
        ),
        SnapshotScopeOverrideTemplate => (
            "snapshot.scope_override_template",
            "Scope template to apply when recalling this cue.",
        ),
        ScopeEditorOk => (
            "scope.editor_ok",
            "Close the window and keep this scope as the working scope, used by \
             the next capture or re-capture. Also saves the cells edited with a \
             right-click into their snapshot: their values, and for those cells \
             their place in its scope. The rest of the scope is not written to \
             a snapshot: with a snapshot selected, 'Save scope to …' beside \
             Cancel does that.",
        ),
        ScopeEditorApplyToSnapshot => (
            "scope.editor_apply_to_snapshot",
            "Save this scope, with its pre-waits and fades, into the selected \
             snapshot. The values the snapshot stores are not changed, and the \
             window stays open. On an 'On save' snapshot, parameters added \
             beyond what was captured recall nothing until you re-capture.",
        ),
        ScopeEditorSaveScopeInSafeMode => (
            "scope.editor_save_scope_in_safe_mode",
            "This saves the scope, not the safe. Switch to Scope, Pre-wait or \
             Fade to use it.",
        ),
        ScopeOverrideMasksEdit => (
            "scope.override_masks_edit",
            "One or more cues recall this snapshot with a scope override. Those \
             cues use the override, not the snapshot's own scope, so scope \
             edits here won't change what they recall.",
        ),
        SnapshotPicker => (
            "snapshot.picker",
            "Choose which app snapshot this cue recalls (type to filter).",
        ),
        ShiftApply => ("shift.apply", "Apply the row shift to every matching cue."),
        ShiftClose => ("shift.close", "Close without shifting."),
        ShiftFromRow => (
            "shift.from_row",
            "Shift cues whose console snapshot row is at or above this number.",
        ),
        ShiftDelta => (
            "shift.delta",
            "Amount to add to each matching row — negative shifts down; rows \
             reaching 0 are cleared.",
        ),

        // ── More combos ──
        ScopeTemplateCombo => (
            "scope.template_combo",
            "Pick a saved scope template to load, update, or delete.",
        ),
        GangChannelType => ("gang.channel_type", "Channel type for the gang's members."),

        // ── Gang editor form ──
        GangNewName => ("gang.new_name", "Name for the new gang."),
        GangNewMembers => (
            "gang.new_members",
            "Channels to include — range notation like 1-4,7,12 (or I1-4,A1-2,G5 \
             for mixed types).",
        ),
        GangSave => (
            "gang.save",
            "Create the gang from the fields above — saves edits when editing an \
             existing gang.",
        ),
        GangCancelEdit => ("gang.cancel_edit", "Cancel editing and clear the form."),

        // ── Macros: step builder ──
        MacroNewName => ("macro.new_name", "Name for the new macro."),
        MacroCreate => (
            "macro.create",
            "Create a new empty macro with the name on the left.",
        ),
        MacroRun => (
            "macro.run",
            "Run the selected macro now — fires its steps in order.",
        ),
        MacroLearnStopSave => (
            "macro.learn_stop_save",
            "Stop recording and save the captured steps as a new macro.",
        ),
        MacroLearnDiscard => (
            "macro.learn_discard",
            "Stop recording and discard the captured steps.",
        ),
        MacroRename => (
            "macro.rename",
            "Rename this macro — edits apply immediately to the list and any Stream Deck labels.",
        ),
        MacroTrackDirty => (
            "macro.track_dirty",
            "Treat this macro's parameters as modified — its writes mark the affected \
             parameters dirty so auto-update can capture them into snapshots.",
        ),
        MacroAddStepKind => (
            "macro.add_step_kind",
            "Choose what this step does — write a parameter, drive a cue / connection, \
             run another macro, recall a snapshot or palette, or send a QLab command.",
        ),
        MacroAddStepCommit => (
            "macro.add_step_commit",
            "Append a new step to the macro from the fields on this row.",
        ),
        MacroStepMode => (
            "macro.step_mode",
            "How the value is applied: Toggle flips on/off, Fixed sets an absolute value, \
             Relative adds an offset to the live value.",
        ),
        MacroStepValue => (
            "macro.step_value",
            "Value written by this step — an absolute value in Fixed mode, an offset in Relative mode.",
        ),
        MacroStepDelay => (
            "macro.step_delay",
            "Delay in milliseconds before this step fires during playback.",
        ),
        MacroWizardChannelType => (
            "macro.wizard_channel_type",
            "Channel type this parameter step targets.",
        ),
        MacroWizardChannelNumber => (
            "macro.wizard_channel_number",
            "Channel number this parameter step targets.",
        ),
        MacroWizardSection => (
            "macro.wizard_section",
            "Processing section (fader, EQ, dynamics, sends, …) the parameter lives in.",
        ),
        MacroWizardParameter => (
            "macro.wizard_parameter",
            "Specific parameter within the chosen section that this step writes.",
        ),
        MacroTargetMacro => ("macro.target_macro", "Macro this step runs when fired."),
        MacroTargetSnapshot => (
            "macro.target_snapshot",
            "Snapshot this step recalls when fired.",
        ),
        MacroTargetPalette => (
            "macro.target_palette",
            "Palette this step recalls when fired.",
        ),
        MacroPaletteChannelType => (
            "macro.palette_channel_type",
            "Channel type to apply the recalled palette to.",
        ),
        MacroPaletteChannelNumber => (
            "macro.palette_channel_number",
            "Channel number to apply the recalled palette to.",
        ),

        // ── Stream Deck: setup panel ──
        StreamDeckDevice => (
            "streamdeck.device",
            "Pick the Stream Deck to control, or a template to edit a button map offline.",
        ),
        StreamDeckButtonMacro => (
            "streamdeck.button_macro",
            "Macro to add as the next step for the selected button.",
        ),
        StreamDeckAddStep => (
            "streamdeck.add_step",
            "Add the chosen macro as a step on the selected button.",
        ),

        // ── Bottom banners (app.rs) ──
        BannerOffline => (
            "app.banner_offline",
            "Offline mode is on: no OSC is sent or received, cues fire no triggers, \
             incoming triggers are ignored, and the state mirror is frozen. Your edits won't reach the console until you go back online.",
        ),
        BannerGangsDisconnected => (
            "app.banner_gangs_disconnected",
            "Not connected to the console — gang changes are staged but won't \
             propagate to the desk until you connect.",
        ),
        BannerSnapshotsDisconnected => (
            "app.banner_snapshots_disconnected",
            "Not connected to the console — you can't capture snapshots until \
             you connect.",
        ),
        BannerNetworkMismatch => (
            "app.banner_network_mismatch",
            "The console IP isn't on the selected network interface's network. \
             Pick a different NIC or change the console IP so they match. Click \
             the banner to dismiss.",
        ),
        BannerGangOverlap => (
            "app.banner_gang_overlap",
            "One or more channels belong to several active gangs that share \
             parameters. Their propagation will conflict — remove the overlap \
             in the Gangs tab.",
        ),
        BannerWebMonitorOff => (
            "app.banner_web_monitor_off",
            "The web monitor is configured but not running. Connect to start it; \
             its URLs and QR codes won't work until then.",
        ),
        BannerSidecarOff => (
            "app.banner_sidecar_off",
            "The sidecar is switched off: hardware moves don't reach the \
             console, and motors, displays and colours don't follow it. The \
             bindings are kept. Switch it ON in the Sidecar surface card.",
        ),
        BannerSidecarNoSurface => (
            "app.banner_sidecar_no_surface",
            "The sidecar is on but no MIDI port is connected. Pick the \
             surface's input under Port 1 (and Port 2 for a second bank), \
             or plug it in.",
        ),
        BannerSidecarDisconnected => (
            "app.banner_sidecar_disconnected",
            "The sidecar is on but the console isn't connected: hardware \
             moves go nowhere and motors can't follow the desk. Connect in \
             the Setup tab.",
        ),

        // ── Show recovery dialog (text) ──
        RecoveryInfoCorrupt => (
            "recovery.info_corrupt",
            "This show file couldn't be loaded — it looks truncated or has a bad \
             header. Pick a backup or autosave below to recover.",
        ),
        RecoveryInfoNoBackups => (
            "recovery.info_no_backups",
            "No backups or autosaves were found for this show file.",
        ),
        RecoveryInfoChoose => (
            "recovery.info_choose",
            "Choose a backup or autosave to restore — the newest copies are \
             listed first.",
        ),

        // ── Setup: mode / coverage explanations ──
        SetupInfoMode1 => (
            "setup.info_mode1",
            "Mode 1 uses GP OSC only; the iPad protocol isn't used. Switch to \
             Mode 2 or Mode 3 to expose iPad-protocol features.",
        ),
        SetupInfoMode2 => (
            "setup.info_mode2",
            "In Mode 2 the daemon takes the iPad's place on the iPad-protocol \
             socket, so no separate iPad can connect. Use Mode 3 (iPad Proxy) to \
             run the DiGiCo iPad app at the same time.",
        ),
        SetupInfoLiveMusic => (
            "setup.info_live_music",
            "Live Music mode hides Snapshots, so QLab and Go.dot cue triggering is \
             disabled. Switch to Full or Theatre mode to enable them.",
        ),
        SetupInfoTheatre => (
            "setup.info_theatre",
            "Theatre mode targets a single operator on this machine, so the \
             mobile / web monitor is disabled. Switch to Full or Live Music mode \
             to enable it.",
        ),
        SetupInfoCoverage => (
            "setup.info_coverage",
            "Shows which parameters this operating mode can reach. Mode 1 \
             (GP OSC only) can't reach some parameters; Mode 2 / 3 add the iPad \
             protocol for near-complete coverage.",
        ),
        SetupInfoChooseMode => (
            "setup.info_choose_mode",
            "Choose a display mode to get started. You can change it any time on \
             the Setup tab.",
        ),

        // ── Setup: validation & connection warnings ──
        SetupWarnInvalidConsolePort => (
            "setup.warn_invalid_console_port",
            "The console port must be a whole number between 1 and 65535.",
        ),
        SetupWarnInvalidLocalPort => (
            "setup.warn_invalid_local_port",
            "The local port must be a whole number between 1 and 65535.",
        ),
        SetupWarnDuplicatePort => (
            "setup.warn_duplicate_port",
            "Two of the ports this computer listens on are the same, so one would \
             take the other's messages. Give each its own.",
        ),
        SetupWarnInvalidTriggerPort => (
            "setup.warn_invalid_trigger_port",
            "The trigger port must be a whole number between 1 and 65535.",
        ),
        SetupWarnInvalidIpadConsolePort => (
            "setup.warn_invalid_ipad_console_port",
            "The console iPad-protocol port must be a whole number between 1 and 65535.",
        ),
        SetupWarnInvalidIpadLocalPort => (
            "setup.warn_invalid_ipad_local_port",
            "The local iPad-protocol port must be a whole number between 1 and 65535.",
        ),
        SetupWarnIpadIpRequired => (
            "setup.warn_ipad_ip_required",
            "iPad Proxy mode needs the iPad's IP address — read it off the DiGiCo \
             iPad app and enter it before connecting.",
        ),
        SetupWarnInvalidConsoleAddr => (
            "setup.warn_invalid_console_addr",
            "The console IP address is not valid. Enter a numeric address such as \
             192.168.1.10.",
        ),
        SetupWarnInvalidLocalIp => (
            "setup.warn_invalid_local_ip",
            "The local IP address is not valid. Pick a network interface, or clear \
             the field to use every interface.",
        ),
        SetupWarnInvalidIpadIp => (
            "setup.warn_invalid_ipad_ip",
            "The iPad IP address is not valid. Enter the numeric address the DiGiCo \
             iPad app shows, such as 192.168.1.20.",
        ),
        SetupWarnFilePathRequired => (
            "setup.warn_file_path_required",
            "Enter or pick a show-file path first.",
        ),
        SetupWarnConnectionFailed => (
            "setup.warn_connection_failed",
            "The daemon couldn't connect to the console. Check the IP, ports, and \
             that the console is reachable on the selected network.",
        ),
        SetupWarnShowFileError => (
            "setup.warn_show_file_error",
            "The show file could not be loaded or saved. See the message for details.",
        ),
        SetupWarnShowCorrupt => (
            "setup.warn_show_corrupt",
            "The show file appears corrupt. Choose a backup or autosave from the \
             recovery dialog.",
        ),
        SetupWarnIpadConnFailed => (
            "setup.warn_ipad_conn_failed",
            "The iPad-protocol connection failed. Check the iPad IP and ports.",
        ),
        SetupWarnIpadSilent => (
            "setup.warn_ipad_silent",
            "Nothing comes back from the console's iPad port. Check that port and \
             that iPad remote is on at the desk. GP OSC goes on working; what only \
             the iPad protocol carries (analog gain, phantom, graphic EQ) may not \
             reach the desk. The app keeps trying.",
        ),
        SetupWarnShowConnection => (
            "setup.warn_show_connection",
            "Opening a show does not touch a live connection or the console family \
             chosen here. To use the connection settings the show came with, \
             disconnect and connect again.",
        ),
        SetupWarnMonitorServerFailed => (
            "setup.warn_monitor_server_failed",
            "The monitor server couldn't start — most often the port is already \
             in use.",
        ),
        SetupWarnWebServerFailed => (
            "setup.warn_web_server_failed",
            "The web monitor server couldn't start — most often the port is \
             already in use.",
        ),
        SetupWarnTriggerListenerFailed => (
            "setup.warn_trigger_listener_failed",
            "The trigger listener couldn't start, so QLab and other external \
             triggers aren't received. Check the trigger allowlist in Advanced \
             Settings, and that the trigger port isn't already in use.",
        ),

        // ── Snapshots / cues (inline text) ──
        SnapshotInfoScopeHint => (
            "snapshot.info_scope_hint",
            "Select the scope parameters to capture, or switch to 'On recall' to \
             filter when the snapshot is recalled instead.",
        ),
        SnapshotInfoEmpty => (
            "snapshot.info_empty",
            "No snapshots yet. Capture the console state to create one.",
        ),
        CueInfoEmpty => (
            "cue.info_empty",
            "No cues yet. Add one using the fields below.",
        ),
        CueInfoConnectToFire => (
            "cue.info_connect_to_fire",
            "Connect to the console to fire cues.",
        ),
        ShiftInfoExplain => (
            "shift.info_explain",
            "Bulk-shift the console-memory row reference on every snapshot. Use \
             this after inserting or deleting a snapshot on the console so all \
             linked rows still point to the right place.",
        ),
        CueWarnNeedsSnapshot => (
            "cue.warn_needs_snapshot",
            "A cue needs a local snapshot, a console snapshot, or both before it \
             can be saved.",
        ),

        // ── Palettes (inline text) ──
        PaletteInfoEmpty => (
            "palette.info_empty",
            "No palettes yet. Capture one using the controls above.",
        ),
        PaletteInfoSelectHint => (
            "palette.info_select_hint",
            "Select a palette below to edit it and assign it to snapshots.",
        ),
        PaletteInfoNoSnapshots => (
            "palette.info_no_snapshots",
            "No snapshots yet — capture some on the Snapshots tab to link this \
             palette to them.",
        ),
        PaletteWarnInvalidChannel => (
            "palette.warn_invalid_channel",
            "Enter a valid channel number before capturing the palette.",
        ),
        PaletteWarnNoKind => (
            "palette.warn_no_kind",
            "Select at least one of EQ / Dyn1 / Dyn2 to capture into the palette.",
        ),

        // ── Monitor (inline text) ──
        MonitorInfoWebPrepare => (
            "monitor.info_web_prepare",
            "The web monitor starts when you Connect. You can prepare and share \
             QR codes now.",
        ),
        MonitorWarnNoLan => (
            "monitor.warn_no_lan",
            "No LAN network interface was detected. Join a network to get a \
             reachable URL.",
        ),
        MonitorInfoBrowserHint => (
            "monitor.info_browser_hint",
            "Open these addresses in a phone or tablet browser on the same LAN.",
        ),
        MonitorInfoNoAux => (
            "monitor.info_no_aux",
            "Connect to the console to see its aux channels here.",
        ),
        MonitorInfoEmpty => (
            "monitor.info_empty",
            "No monitoring clients (profiles) configured yet. Add one to let a \
             musician control their monitor mix.",
        ),

        // ── Pan Link (inline text) ──
        PanLinkWarnNoInputs => (
            "pan_link.warn_no_inputs",
            "No input channels configured. Connect to the console or load a show \
             file.",
        ),
        PanLinkInfoNoAuxes => ("pan_link.info_no_auxes", "No aux buses configured."),
        PanLinkInfoInstructions => (
            "pan_link.info_instructions",
            "Click inputs to select; Shift+Click for a range. Click stereo aux \
             tiles to stage links across all selected inputs. Diagonal stripes \
             mean a partial link — clicking promotes it to all-linked first.",
        ),

        // ── Macros (inline text) ──
        MacroInfoEmpty => (
            "macro.info_empty",
            "No macros defined yet. Create one to record or build a sequence of \
             steps.",
        ),
        MacroInfoSelectToEdit => (
            "macro.info_select_to_edit",
            "Select a macro on the left to edit its steps.",
        ),
        MacroInfoNoSteps => (
            "macro.info_no_steps",
            "This macro has no steps yet. Add one below, or use Learn mode to \
             record from the console.",
        ),
        MacroInfoSdNoSteps => (
            "macro.info_sd_no_steps",
            "This button has no steps yet. Pick a macro and click Add step on the \
             right.",
        ),
        MacroWarnAddStepMissing => (
            "macro.warn_add_step_missing",
            "A required field for this step kind is missing. Fill it in before \
             adding the step.",
        ),

        // ── Gangs (inline text) ──
        GangsInfoEmpty => (
            "gangs.info_empty",
            "No gang groups configured yet. Create one to link channels together.",
        ),
        GangsWarnNoMembers => (
            "gangs.warn_no_members",
            "No valid channel members were parsed. Use notation like 1-4,7 or \
             I1-4,A1-2.",
        ),
        GangsWarnNoSection => (
            "gangs.warn_no_section",
            "Select at least one parameter section to link.",
        ),
        GangsWarnMinMembers => ("gangs.warn_min_members", "A gang needs at least 2 members."),
        GangsWarnReversedPan => (
            "gangs.warn_reversed_pan",
            "Reversed pan only works with exactly 2 members.",
        ),
        GangsWarnFaderSpread => (
            "gangs.warn_fader_spread",
            "These faders sit at very different levels. In Relative mode the gang \
             preserves each member's offset, so they won't be matched to a single \
             level.",
        ),

        // ── Advanced settings (inline text) ──
        AdvancedLanguage => (
            "advanced.language",
            "Tooltips localise into the chosen language; the rest of the UI stays \
             English. Languages are JSON files in the app's locales folder — drop \
             one in to add a language.",
        ),
    };
    HelpMeta { id, english }
}

/// Every key, in declaration order — drives the translator-template dump and
/// the per-locale completeness test.
pub const ALL_KEYS: &[HelpKey] = &[
    HelpKey::Dismiss,
    HelpKey::PickColor,
    HelpKey::CueUndo,
    HelpKey::CuePrev,
    HelpKey::CueGo,
    HelpKey::CueSkip,
    HelpKey::CueListOpen,
    HelpKey::CueListJump,
    HelpKey::OfflineToggle,
    HelpKey::SnapshotReRecall,
    HelpKey::AdvancedDiagnostics,
    HelpKey::AdvancedPacing,
    HelpKey::AdvancedScale,
    HelpKey::TabSetup,
    HelpKey::TabMacros,
    HelpKey::TabGangs,
    HelpKey::TabPanLink,
    HelpKey::TabSidecar,
    HelpKey::TabSnapshots,
    HelpKey::TabMonitor,
    HelpKey::TabOscLog,
    HelpKey::TabInspector,
    HelpKey::TabProbe,
    HelpKey::LongPressConfirm,
    HelpKey::MacroLearnReady,
    HelpKey::MacroLearnNeedsConn,
    HelpKey::MacroClearSelection,
    HelpKey::MacroDedupSelected,
    HelpKey::MacroDeleteSelected,
    HelpKey::MacroZeroDelaySelected,
    HelpKey::MacroStepSelectHint,
    HelpKey::MacroKeepOnlyStep,
    HelpKey::MacroDeleteStep,
    HelpKey::MacroResetStepDelay,
    HelpKey::MacroMirrorInbound,
    HelpKey::MacroQlabCueNumber,
    HelpKey::MacroAddSwatch,
    HelpKey::StreamDeckClose,
    HelpKey::StreamDeckEnable,
    HelpKey::StreamDeckDisable,
    HelpKey::StreamDeckOpenPanel,
    HelpKey::SidecarEnable,
    HelpKey::SidecarDisable,
    HelpKey::SidecarInputPort,
    HelpKey::SidecarOutputPort,
    HelpKey::SidecarMidiDisconnect,
    HelpKey::SidecarLearnStart,
    HelpKey::SidecarLearnNeedsConn,
    HelpKey::SidecarLearnConsole,
    HelpKey::SidecarLearnHardware,
    HelpKey::SidecarLearnConfirm,
    HelpKey::SidecarLearnReplace,
    HelpKey::SidecarLearnCancel,
    HelpKey::SidecarLearnRawOsc,
    HelpKey::SidecarBindingEnabled,
    HelpKey::SidecarBindingFeedback,
    HelpKey::SidecarBindingMode,
    HelpKey::SidecarBindingTaper,
    HelpKey::SidecarBindingStep,
    HelpKey::SidecarBindingRelearn,
    HelpKey::SidecarBindingDelete,
    HelpKey::SidecarBindingPort,
    HelpKey::SidecarBindingColor,
    HelpKey::SidecarDisplay,
    HelpKey::SidecarSyncNow,
    HelpKey::SidecarSyncOff,
    HelpKey::PanLinkRevert,
    HelpKey::PanLinkApply,
    HelpKey::SetupConsoleIp,
    HelpKey::SetupConsoleIpWarning,
    HelpKey::SetupConsolePort,
    HelpKey::SetupLocalPort,
    HelpKey::SetupIpadConsolePort,
    HelpKey::SetupIpadLocalPort,
    HelpKey::SetupIpadReplyPort,
    HelpKey::SetupIpadListenPort,
    HelpKey::SetupIpadIp,
    HelpKey::SetupQlabHost,
    HelpKey::SetupQlabPort,
    HelpKey::SetupQlabPatchApp,
    HelpKey::SetupQlabPatchConsole,
    HelpKey::SetupCueingSystem,
    HelpKey::SetupGodotHost,
    HelpKey::SetupGodotPort,
    HelpKey::SetupTriggerPort,
    HelpKey::SetupMonitorPort,
    HelpKey::SetupOpenShow,
    HelpKey::SetupSaveShow,
    HelpKey::SetupSaveShowAs,
    HelpKey::SetupAdvanced,
    HelpKey::SnapshotAutoUpdate,
    HelpKey::SnapshotSelectRecalled,
    HelpKey::SnapshotSort,
    HelpKey::SnapshotConsoleFollowReq,
    HelpKey::SnapshotRecallNoScopeReq,
    HelpKey::SnapshotBulkShift,
    HelpKey::ScopeNoLiveParam,
    HelpKey::ScopeConsoleConflict,
    HelpKey::MonitorAddProfile,
    HelpKey::MonitorEditProfile,
    HelpKey::MonitorProfilePin,
    HelpKey::MonitorReorder,
    HelpKey::MonitorReorderDone,
    HelpKey::MixCopyOpen,
    HelpKey::MixCopyPickInputs,
    HelpKey::MixCopyCopy,
    HelpKey::MixCopyPan,
    HelpKey::MixCopyPaste,
    HelpKey::MixCopyUndo,
    HelpKey::OscLogFilter,
    HelpKey::OscLogShowIn,
    HelpKey::OscLogShowOut,
    HelpKey::OscLogShowIpadToConsole,
    HelpKey::OscLogShowIpadFromConsole,
    HelpKey::OscLogPause,
    HelpKey::OscLogClear,
    HelpKey::InspectorFilter,
    HelpKey::InspectorTypeAll,
    HelpKey::InspectorTypeFilter,
    HelpKey::InspectorSortHeader,
    HelpKey::ProbeSurfacePad,
    HelpKey::ProbeSurfaceSd,
    HelpKey::ProbeSdHost,
    HelpKey::ProbeSdConsolePort,
    HelpKey::ProbeSdLocalPort,
    HelpKey::ProbeChannel,
    HelpKey::ProbePushWindow,
    HelpKey::ProbeWrite,
    HelpKey::ProbePull,
    HelpKey::ProbePush,
    HelpKey::ProbeStop,
    HelpKey::ProbeConfirmActed,
    HelpKey::ProbeConfirmNoEffect,
    HelpKey::ProbeFreePath,
    HelpKey::ProbeFreeKind,
    HelpKey::ProbeFreeValue,
    HelpKey::ProbeChase,
    HelpKey::ProbeNotes,
    HelpKey::ProbeSaveReport,
    HelpKey::ProbeClear,
    HelpKey::GangFaderMutePan,
    HelpKey::GangName,
    HelpKey::GangInputGain,
    HelpKey::GangTrim,
    HelpKey::GangPolarity,
    HelpKey::GangBalanceWidth,
    HelpKey::GangDelay,
    HelpKey::GangDigitube,
    HelpKey::GangEq,
    HelpKey::GangDyn1,
    HelpKey::GangDyn2,
    HelpKey::GangSends,
    HelpKey::GangGroupRouting,
    HelpKey::GangInserts,
    HelpKey::GangCgMembership,
    HelpKey::GangGraphicEq,
    HelpKey::GangMatrixSends,
    HelpKey::ThemeDark,
    HelpKey::ThemeLight,
    HelpKey::PaletteCapture,
    HelpKey::PaletteRecapture,
    HelpKey::PaletteStoreChanges,
    HelpKey::PaletteStoreAll,
    HelpKey::PaletteRevert,
    HelpKey::PaletteDelete,
    HelpKey::PaletteLinkedOther,
    HelpKey::SnapshotCaptureNow,
    HelpKey::SnapshotRecall,
    HelpKey::SnapshotRecapture,
    HelpKey::SnapshotUndo,
    HelpKey::SnapshotApplyScope,
    HelpKey::SnapshotQlabCreateTrigger,
    HelpKey::SnapshotQlabExportFull,
    HelpKey::SnapshotGodotRecall,
    HelpKey::SnapshotGodotIgnoreScope,
    HelpKey::SnapshotGodotExportConsole,
    HelpKey::CueAdd,
    HelpKey::CueSaveChanges,
    HelpKey::CueDiscardChanges,
    HelpKey::ScopeTemplateLoad,
    HelpKey::ScopeTemplateSave,
    HelpKey::MonitorPickerCancel,
    HelpKey::MonitorPickerSave,
    HelpKey::GangEnableToggle,
    HelpKey::GangPause,
    HelpKey::GangNeedsEnable,
    HelpKey::GangRelative,
    HelpKey::GangAbsolute,
    HelpKey::GangPanOff,
    HelpKey::GangPanOn,
    HelpKey::GangPanReversed,
    HelpKey::GangEdit,
    HelpKey::ScopeModeScope,
    HelpKey::ScopeModePreWait,
    HelpKey::ScopeModeFade,
    HelpKey::ScopeClearAll,
    HelpKey::ScopeClearChanges,
    HelpKey::ScopeClearChangesDisabled,
    HelpKey::ScopeModeSafe,
    HelpKey::ScopeSafeToggle,
    HelpKey::ScopeSafeClearAll,
    HelpKey::ScopeSafedCell,
    HelpKey::SnapshotSafeToggle,
    HelpKey::SnapshotSafeEmpty,
    HelpKey::ScopeCellEditorValue,
    HelpKey::ScopeCellEditorSend,
    HelpKey::ScopeCellEditorTiming,
    HelpKey::ScopeCellEditorInScope,
    HelpKey::ScopeCellEditorInScopeAuto,
    HelpKey::ScopeCloseSave,
    HelpKey::ScopeCloseDiscard,
    HelpKey::ScopeEditOpen,
    HelpKey::UiModeFull,
    HelpKey::UiModeLiveMusic,
    HelpKey::UiModeTheatre,
    HelpKey::ConnModeMode1,
    HelpKey::ConnModeMode2,
    HelpKey::ConnModeMode3,
    HelpKey::ConnModeDisabled,
    HelpKey::ConnModePadFamily,
    HelpKey::ConsoleFamilySSeries,
    HelpKey::ConsoleFamilySdRange,
    HelpKey::ConsoleFamilyQuantum,
    HelpKey::SetupNetwork,
    HelpKey::SetupCoverage,
    HelpKey::SetupNewShow,
    HelpKey::SetupSessionReport,
    HelpKey::PaletteChannelType,
    HelpKey::PaletteChannelNumber,
    HelpKey::PaletteName,
    HelpKey::PaletteInclude,
    HelpKey::PaletteRename,
    HelpKey::MonitorRipple,
    HelpKey::MonitorRippleCancel,
    HelpKey::MonitorRippleConfirm,
    HelpKey::MonitorDeselectAll,
    HelpKey::MonitorSelectAll,
    HelpKey::RecoveryLoad,
    HelpKey::RecoveryLoadInvalid,
    HelpKey::RecoverySaveOriginal,
    HelpKey::RecoveryCancel,
    HelpKey::PanLinkClearSelection,
    HelpKey::RecallScopePrevChannel,
    HelpKey::RecallScopeNextChannel,
    HelpKey::SnapshotEditScope,
    HelpKey::SnapshotEditExistingScope,
    HelpKey::SnapshotClearScope,
    HelpKey::CueNumber,
    HelpKey::CueName,
    HelpKey::CueConsoleRow,
    HelpKey::SnapshotScopeOverride,
    HelpKey::SnapshotScopeOverrideTemplate,
    HelpKey::ScopeEditorOk,
    HelpKey::ScopeEditorApplyToSnapshot,
    HelpKey::ScopeEditorSaveScopeInSafeMode,
    HelpKey::ScopeOverrideMasksEdit,
    HelpKey::SnapshotPicker,
    HelpKey::ShiftApply,
    HelpKey::ShiftClose,
    HelpKey::ShiftFromRow,
    HelpKey::ShiftDelta,
    HelpKey::ScopeTemplateCombo,
    HelpKey::GangChannelType,
    HelpKey::GangNewName,
    HelpKey::GangNewMembers,
    HelpKey::GangSave,
    HelpKey::GangCancelEdit,
    HelpKey::MacroNewName,
    HelpKey::MacroCreate,
    HelpKey::MacroRun,
    HelpKey::MacroLearnStopSave,
    HelpKey::MacroLearnDiscard,
    HelpKey::MacroRename,
    HelpKey::MacroTrackDirty,
    HelpKey::MacroAddStepKind,
    HelpKey::MacroAddStepCommit,
    HelpKey::MacroStepMode,
    HelpKey::MacroStepValue,
    HelpKey::MacroStepDelay,
    HelpKey::MacroWizardChannelType,
    HelpKey::MacroWizardChannelNumber,
    HelpKey::MacroWizardSection,
    HelpKey::MacroWizardParameter,
    HelpKey::MacroTargetMacro,
    HelpKey::MacroTargetSnapshot,
    HelpKey::MacroTargetPalette,
    HelpKey::MacroPaletteChannelType,
    HelpKey::MacroPaletteChannelNumber,
    HelpKey::StreamDeckDevice,
    HelpKey::StreamDeckButtonMacro,
    HelpKey::StreamDeckAddStep,
    // Inline warnings & explanatory text (localization pass 2)
    HelpKey::BannerOffline,
    HelpKey::BannerGangsDisconnected,
    HelpKey::BannerSnapshotsDisconnected,
    HelpKey::BannerNetworkMismatch,
    HelpKey::BannerGangOverlap,
    HelpKey::BannerWebMonitorOff,
    HelpKey::BannerSidecarOff,
    HelpKey::BannerSidecarNoSurface,
    HelpKey::BannerSidecarDisconnected,
    HelpKey::RecoveryInfoCorrupt,
    HelpKey::RecoveryInfoNoBackups,
    HelpKey::RecoveryInfoChoose,
    HelpKey::SetupInfoMode1,
    HelpKey::SetupInfoMode2,
    HelpKey::SetupInfoLiveMusic,
    HelpKey::SetupInfoTheatre,
    HelpKey::SetupInfoCoverage,
    HelpKey::SetupInfoChooseMode,
    HelpKey::SetupWarnInvalidConsolePort,
    HelpKey::SetupWarnInvalidLocalPort,
    HelpKey::SetupWarnDuplicatePort,
    HelpKey::SetupWarnInvalidTriggerPort,
    HelpKey::SetupWarnInvalidIpadConsolePort,
    HelpKey::SetupWarnInvalidIpadLocalPort,
    HelpKey::SetupWarnIpadIpRequired,
    HelpKey::SetupWarnInvalidConsoleAddr,
    HelpKey::SetupWarnInvalidLocalIp,
    HelpKey::SetupWarnInvalidIpadIp,
    HelpKey::SetupWarnFilePathRequired,
    HelpKey::SetupWarnConnectionFailed,
    HelpKey::SetupWarnShowFileError,
    HelpKey::SetupWarnShowCorrupt,
    HelpKey::SetupWarnIpadConnFailed,
    HelpKey::SetupWarnIpadSilent,
    HelpKey::SetupWarnShowConnection,
    HelpKey::SetupWarnMonitorServerFailed,
    HelpKey::SetupWarnWebServerFailed,
    HelpKey::SetupWarnTriggerListenerFailed,
    HelpKey::SnapshotInfoScopeHint,
    HelpKey::SnapshotInfoEmpty,
    HelpKey::CueInfoEmpty,
    HelpKey::CueInfoConnectToFire,
    HelpKey::ShiftInfoExplain,
    HelpKey::CueWarnNeedsSnapshot,
    HelpKey::PaletteInfoEmpty,
    HelpKey::PaletteInfoSelectHint,
    HelpKey::PaletteInfoNoSnapshots,
    HelpKey::PaletteWarnInvalidChannel,
    HelpKey::PaletteWarnNoKind,
    HelpKey::MonitorInfoWebPrepare,
    HelpKey::MonitorWarnNoLan,
    HelpKey::MonitorInfoBrowserHint,
    HelpKey::MonitorInfoNoAux,
    HelpKey::MonitorInfoEmpty,
    HelpKey::PanLinkWarnNoInputs,
    HelpKey::PanLinkInfoNoAuxes,
    HelpKey::PanLinkInfoInstructions,
    HelpKey::MacroInfoEmpty,
    HelpKey::MacroInfoSelectToEdit,
    HelpKey::MacroInfoNoSteps,
    HelpKey::MacroInfoSdNoSteps,
    HelpKey::MacroWarnAddStepMissing,
    HelpKey::GangsInfoEmpty,
    HelpKey::GangsWarnNoMembers,
    HelpKey::GangsWarnNoSection,
    HelpKey::GangsWarnMinMembers,
    HelpKey::GangsWarnReversedPan,
    HelpKey::GangsWarnFaderSpread,
    HelpKey::AdvancedLanguage,
];

/// The stable JSON key id for a help bubble (the translator-facing key).
pub fn key_id(key: HelpKey) -> &'static str {
    meta(key).id
}

/// The canonical English text for a help bubble.
pub fn english(key: HelpKey) -> &'static str {
    meta(key).english
}

/// Resolve a help bubble to the active language, falling back to the English
/// reference per-key when no translation exists. Returns a `Cow` so the common
/// English path allocates nothing; only a translated bubble clones a short
/// string.
pub fn help(key: HelpKey) -> Cow<'static, str> {
    let m = meta(key);
    match active_locale() {
        None => Cow::Borrowed(m.english),
        Some(loc) => match loc.get(m.id) {
            Some(translated) => Cow::Owned(translated.to_owned()),
            None => Cow::Borrowed(m.english),
        },
    }
}

/// Resolve a *prose-backing* help bubble — one attached to text the UI already
/// shows verbatim on screen in English (banners, empty-state hints, inline
/// warnings, mode explanations). Unlike a widget tooltip, such a bubble earns
/// its place only when it can show something the visible text can't: a
/// translation. So this returns the active language's translation, or `None`
/// when English is active — or when the active locale has no entry for this key
/// (its English fallback would just repeat the on-screen prose). The caller
/// skips the hover on `None`, so a redundant English bubble never appears.
///
/// Pair with [`HelpHover::on_hover_help_inline`] at call sites; widget tooltips
/// that explain an icon or short label keep using [`help`] so they always show.
pub fn help_inline(key: HelpKey) -> Option<Cow<'static, str>> {
    let loc = active_locale()?;
    let translated = loc.get(meta(key).id)?;
    Some(Cow::Owned(translated.to_owned()))
}

/// `Response` extension for prose-backing help bubbles. `.on_hover_help_inline(key)`
/// replaces `.on_hover_text(help(key))` at sites whose visible text *is* the
/// English bubble: it attaches the hover only when [`help_inline`] yields a
/// translation, so in English no duplicate bubble is shown. Returns the
/// `Response` either way, so it chains exactly like `on_hover_text`.
pub trait HelpHover {
    fn on_hover_help_inline(self, key: HelpKey) -> Self;
}

impl HelpHover for egui::Response {
    fn on_hover_help_inline(self, key: HelpKey) -> Self {
        match help_inline(key) {
            Some(text) => self.on_hover_text(text),
            None => self,
        }
    }
}

// ─── Runtime-loaded translations ────────────────────────────────────────
//
// The UI is English-only; only these help bubbles localize. Translations live
// in external JSON files (`<config>/s21_hijack/locales/<code>.json`), each a
// flat `{ "<key id>": "<text>", "_name": "<display name>" }` object. English
// is never a file — it is the in-binary reference from `meta()`, so the app
// always works even with no locale files present. A new language is added by
// dropping a file; no recompile.

/// Language code for the built-in English reference.
pub const ENGLISH_CODE: &str = "en";
/// Display name for the built-in English reference.
pub const ENGLISH_NAME: &str = "English";
/// Reserved file stem (`template.json`) — the checked-in English reference for
/// translators; ignored at load so it never appears as a selectable language.
const TEMPLATE_STEM: &str = "template";

/// A loaded translation table for one language.
pub struct Locale {
    /// Language code — the file stem (e.g. `fr`), used for selection.
    code: String,
    /// Human-readable name for the picker (the file's `_name`, else `code`).
    name: String,
    /// key id → translated text.
    map: HashMap<String, String>,
}

impl Locale {
    fn get(&self, id: &str) -> Option<&str> {
        self.map.get(id).map(String::as_str)
    }
}

/// All discovered locales, loaded once at startup. English is implicit and not
/// stored here.
static LOCALES: OnceLock<Vec<Arc<Locale>>> = OnceLock::new();

/// The active language. `None` = English (the reference) — the fast path. A
/// single rare writer (the operator changes the setting) plus many readers
/// (every hovered widget), so a plain `RwLock` is ample.
fn active_cell() -> &'static RwLock<Option<Arc<Locale>>> {
    static ACTIVE: OnceLock<RwLock<Option<Arc<Locale>>>> = OnceLock::new();
    ACTIVE.get_or_init(|| RwLock::new(None))
}

fn active_locale() -> Option<Arc<Locale>> {
    active_cell().read().ok().and_then(|guard| guard.clone())
}

/// Directories scanned for `<code>.json` translation files, in increasing
/// priority — a language present in a later directory overrides the same code
/// from an earlier one:
///
/// 1. The translations shipped with a build: `../share/s21_hijack/locales/`
///    from the executable, where `install-linux.sh` puts them, then `locales/`
///    beside it (every other package).
/// 2. `assets/locales/` under the working directory — the project tree when
///    running from source (`cargo run`).
/// 3. `<config>/s21_hijack/locales/` beside `preferences.json` — per-machine
///    operator overrides, user-writable without admin rights.
fn locale_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            dirs.extend(shipped_locale_dirs(parent));
        }
    }
    dirs.push(PathBuf::from("assets").join("locales"));
    if let Some(cfg) = dirs::config_dir() {
        dirs.push(cfg.join("s21_hijack").join("locales"));
    }
    dirs
}

/// Where a build's own translations are, for an executable in `bin_dir`.
fn shipped_locale_dirs(bin_dir: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(prefix) = bin_dir.parent() {
        dirs.push(prefix.join("share").join("s21_hijack").join("locales"));
    }
    dirs.push(bin_dir.join("locales"));
    dirs
}

/// Parse one locale from JSON text: a flat `{ id: text }` object with an
/// optional `_name` display-name field (defaults to `code`). Separate from
/// [`load_locales`] so the parse logic is unit-testable without the filesystem.
fn parse_locale(code: &str, text: &str) -> Result<Locale, serde_json::Error> {
    let mut map: HashMap<String, String> = serde_json::from_str(text)?;
    let name = map.remove("_name").unwrap_or_else(|| code.to_owned());
    Ok(Locale {
        code: code.to_owned(),
        name,
        map,
    })
}

/// Load translation files from every [`locale_dirs`] directory and publish the
/// merged set. Call once at startup, before the UI reads any tooltip.
/// Best-effort: missing directories yield nothing; malformed files are logged
/// and skipped. A language found in a higher-priority directory replaces the
/// same code from a lower one.
pub fn load_locales() {
    // Keyed by lower-cased code so a later directory overrides an earlier one.
    let mut by_code: std::collections::BTreeMap<String, Locale> = std::collections::BTreeMap::new();
    for dir in locale_dirs() {
        for locale in scan_locale_dir(&dir) {
            by_code.insert(locale.code.to_lowercase(), locale);
        }
    }
    let mut locales: Vec<Arc<Locale>> = by_code.into_values().map(Arc::new).collect();
    locales.sort_by_key(|l| l.name.to_lowercase());
    // `set` fails only if called twice; loading once at startup is the contract.
    let _ = LOCALES.set(locales);
}

/// Scan one directory for `<code>.json` translation files. Best-effort: a
/// missing directory yields nothing; malformed files are logged and skipped.
/// `en.json` and `template.json` are ignored — English is the in-binary
/// reference and `template.json` is the translator starting point.
fn scan_locale_dir(dir: &Path) -> Vec<Locale> {
    let mut out = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return out,
        Err(e) => {
            warn!(?dir, error = %e, "Failed to read locales directory");
            return out;
        }
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Some(code) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if code.eq_ignore_ascii_case(ENGLISH_CODE) || code.eq_ignore_ascii_case(TEMPLATE_STEM) {
            continue;
        }
        match std::fs::read_to_string(&path) {
            Ok(text) => match parse_locale(code, &text) {
                Ok(locale) => {
                    let translated = ALL_KEYS
                        .iter()
                        .filter(|k| locale.get(key_id(**k)).is_some())
                        .count();
                    let total = ALL_KEYS.len();
                    info!(
                        code = %locale.code,
                        name = %locale.name,
                        translated,
                        total,
                        path = %path.display(),
                        "Loaded help-bubble locale"
                    );
                    out.push(locale);
                }
                Err(e) => warn!(?path, error = %e, "Skipping malformed locale file"),
            },
            Err(e) => warn!(?path, error = %e, "Failed to read locale file"),
        }
    }
    out
}

/// `(code, display name)` for every selectable language — English first, then
/// each discovered locale. Safe before [`load_locales`] (yields just English).
pub fn available_languages() -> Vec<(String, String)> {
    let mut out = vec![(ENGLISH_CODE.to_owned(), ENGLISH_NAME.to_owned())];
    if let Some(locales) = LOCALES.get() {
        out.extend(locales.iter().map(|l| (l.code.clone(), l.name.clone())));
    }
    out
}

/// Display name for a language code (for showing the current selection). Falls
/// back to the code itself for an unknown / removed language.
pub fn language_name(code: &str) -> String {
    if code.is_empty() || code.eq_ignore_ascii_case(ENGLISH_CODE) {
        return ENGLISH_NAME.to_owned();
    }
    LOCALES
        .get()
        .and_then(|locales| locales.iter().find(|l| l.code.eq_ignore_ascii_case(code)))
        .map(|l| l.name.clone())
        .unwrap_or_else(|| code.to_owned())
}

/// Publish the active help-bubble language by code. An empty code, `"en"`, or
/// an unknown / not-yet-loaded code selects the English reference. Cheap; call
/// once at startup from the saved preference and whenever it changes.
pub fn set_active_language(code: &str) {
    let chosen = if code.is_empty() || code.eq_ignore_ascii_case(ENGLISH_CODE) {
        None
    } else {
        LOCALES
            .get()
            .and_then(|locales| locales.iter().find(|l| l.code.eq_ignore_ascii_case(code)))
            .cloned()
    };
    if let Ok(mut active) = active_cell().write() {
        *active = chosen;
    }
}

/// The English reference as a pretty-printed JSON object (`id` → text, plus a
/// `_name`), sorted by id. This is the template a translator copies to start a
/// new `<code>.json`; English itself is always served from the in-binary
/// reference, so the file is a convenience, not a runtime input.
pub fn english_template_json() -> String {
    let mut map: std::collections::BTreeMap<&str, &str> = std::collections::BTreeMap::new();
    map.insert("_name", ENGLISH_NAME);
    for key in ALL_KEYS {
        map.insert(key_id(*key), english(*key));
    }
    serde_json::to_string_pretty(&map).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn key_ids_are_unique_and_nonempty() {
        let mut seen = HashSet::new();
        for key in ALL_KEYS {
            let id = key_id(*key);
            assert!(!id.is_empty(), "{key:?} has an empty id");
            assert!(seen.insert(id), "duplicate help id: {id}");
            assert!(!english(*key).is_empty(), "{key:?} has empty English text");
        }
    }

    #[test]
    fn english_template_is_valid_json_with_every_key() {
        let json = english_template_json();
        let parsed: HashMap<String, String> =
            serde_json::from_str(&json).expect("template must be valid JSON");
        // Every key id, plus the `_name` meta field.
        assert_eq!(parsed.len(), ALL_KEYS.len() + 1);
        for key in ALL_KEYS {
            assert_eq!(
                parsed.get(key_id(*key)).map(String::as_str),
                Some(english(*key)),
                "template missing/mismatched for {key:?}"
            );
        }
    }

    #[test]
    fn active_language_resolution_and_fallback() {
        // Default: nothing active → the English reference.
        set_active_language("");
        assert_eq!(help(HelpKey::CueUndo), english(HelpKey::CueUndo));

        // Publish a partial French locale straight into the active cell. The
        // file-loading path needs the filesystem; this exercises the
        // translate-vs-fallback resolution. `tests` is a child module, so the
        // private `Locale` / `active_cell` are in scope.
        let mut map = HashMap::new();
        map.insert(key_id(HelpKey::CueUndo).to_string(), "Annuler".to_string());
        *active_cell().write().unwrap() = Some(Arc::new(Locale {
            code: "fr".to_string(),
            name: "Français".to_string(),
            map,
        }));

        // Present key → translated; absent key → English fallback.
        assert_eq!(help(HelpKey::CueUndo), "Annuler");
        assert_eq!(help(HelpKey::CueGo), english(HelpKey::CueGo));

        // Prose-backing bubbles: a translated key surfaces its translation, but
        // a key with no entry yields None (its English fallback would only
        // repeat the on-screen prose, so the caller skips the hover).
        assert_eq!(help_inline(HelpKey::CueUndo).as_deref(), Some("Annuler"));
        assert_eq!(help_inline(HelpKey::CueGo), None);

        // Unknown and English codes reset to the English reference (no locales
        // are loaded in the test binary).
        set_active_language("zz");
        assert_eq!(help(HelpKey::CueUndo), english(HelpKey::CueUndo));
        set_active_language(ENGLISH_CODE);
        assert_eq!(help(HelpKey::CueUndo), english(HelpKey::CueUndo));

        // English active → every prose-backing bubble is suppressed, so it
        // never duplicates the English text already on screen.
        assert_eq!(help_inline(HelpKey::CueUndo), None);
    }

    #[test]
    fn parse_locale_extracts_name_and_translations() {
        let json = r#"{ "_name": "Français", "cue.undo": "Annuler" }"#;
        let loc = parse_locale("fr", json).unwrap();
        assert_eq!(loc.code, "fr");
        assert_eq!(loc.name, "Français");
        assert_eq!(loc.get(key_id(HelpKey::CueUndo)), Some("Annuler"));
        // Absent key → None, so `help` falls back to the English reference.
        assert_eq!(loc.get(key_id(HelpKey::CueGo)), None);
    }

    #[test]
    fn parse_locale_without_name_uses_code() {
        let loc = parse_locale("de", "{}").unwrap();
        assert_eq!(loc.name, "de");
    }

    #[test]
    fn english_template_parses_back_as_a_complete_locale() {
        // Feeding the shipped template back through the loader yields a locale
        // that "translates" every key to its English text — proving the
        // template and the loader agree on the key ids.
        let loc = parse_locale("en-copy", &english_template_json()).unwrap();
        for key in ALL_KEYS {
            assert_eq!(loc.get(key_id(*key)), Some(english(*key)));
        }
    }

    #[test]
    fn project_locales_dir_loads_committed_translations() {
        // Tests run with the crate root as the working directory, so the
        // in-repo `assets/locales` is the project source. The committed French
        // file must parse and expose its translations.
        let locales = scan_locale_dir(Path::new("assets/locales"));
        let fr = locales
            .iter()
            .find(|l| l.code == "fr")
            .expect("assets/locales/fr.json should load");
        assert_eq!(fr.name, "Français");
        assert_eq!(
            fr.get(key_id(HelpKey::CueGo)),
            Some("Rappeler le cue suivant.")
        );
    }

    #[test]
    fn committed_template_matches_catalog() {
        // `assets/locales/template.json` is the checked-in English reference
        // for translators. It must stay in sync with the catalog — regenerate
        // it with `--dump-help-template` when keys change.
        let on_disk = std::fs::read_to_string("assets/locales/template.json")
            .expect("assets/locales/template.json should exist");
        let on_disk: HashMap<String, String> = serde_json::from_str(&on_disk).unwrap();
        let generated: HashMap<String, String> =
            serde_json::from_str(&english_template_json()).unwrap();
        assert_eq!(
            on_disk, generated,
            "template.json is stale — regenerate with `--dump-help-template`"
        );
    }

    /// Audit surfaces-sessions-6: an installed Linux copy looked nowhere for
    /// the translations. `install-linux.sh` puts the binary in `$PREFIX/bin`.
    #[test]
    fn an_installed_copy_finds_its_translations() {
        let dirs = shipped_locale_dirs(Path::new("/usr/local/bin"));
        assert_eq!(
            dirs,
            [
                PathBuf::from("/usr/local/share/s21_hijack/locales"),
                PathBuf::from("/usr/local/bin/locales"),
            ]
        );
    }

    #[test]
    fn reference_files_are_not_loaded_as_languages() {
        // `template.json` / `en.json` are references, not selectable languages.
        let locales = scan_locale_dir(Path::new("assets/locales"));
        assert!(
            !locales
                .iter()
                .any(|l| l.code.eq_ignore_ascii_case("template"))
        );
        assert!(!locales.iter().any(|l| l.code.eq_ignore_ascii_case("en")));
    }
}
