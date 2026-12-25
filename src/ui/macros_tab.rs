use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use eframe::egui;
use tokio::sync::RwLock;
use tracing::info;
use uuid::Uuid;

use super::UiEvent;
use super::help::{HelpHover, HelpKey, help};
use super::status::StatusMessage;
use super::theme;
use crate::console::cue_manager::CueManager;
use crate::console::macro_engine::MacroEngine;
use crate::console::macro_manager::MacroManager;
use crate::console::palette_manager::PaletteManager;
use crate::model::channel::ChannelId;
use crate::model::macro_def::{MacroDef, MacroStep, MacroStepKind, MacroStepMode};
use crate::model::parameter::{
    ParameterAddress, ParameterPath, ParameterSection, ParameterValue, parse_finite_f32,
};
use crate::model::state::ConsoleState;
use crate::model::value_text::ValueKind;
use crate::persistence::show_file::CueingSystem;

/// State for the Macros tab.
pub struct MacrosTabState {
    // Selection
    pub selected_macro_id: Option<Uuid>,

    // Learn mode
    pub learn_name: String,

    // Manual creation
    pub new_macro_name: String,

    // Add step fields
    /// Top-level kind selector — Parameter (full wizard) vs.
    /// app-internal action (Go / Connect / Run macro / Recall).
    pub add_step_kind: AddStepKindChoice,
    pub add_step_channel_type: ChannelTypeChoice,
    pub add_step_channel_number: String,
    /// Cascading wizard: section within the channel (EQ, Sends, …).
    /// `None` until a channel selection is established.
    pub add_step_section: Option<ParameterSection>,
    /// Concrete parameter path within the selected section.
    pub add_step_parameter_path: Option<ParameterPath>,
    pub add_step_mode: StepModeChoice,
    pub add_step_value: String,
    pub add_step_delay: String,
    /// When ON, the Add Step form continuously mirrors the most-recent
    /// inbound parameter from the console — the operator touches the
    /// physical desk, the form follows.
    pub track_latest_osc: bool,
    /// Last address synced from `last_received` so we don't re-overwrite
    /// the form on every frame.
    pub last_synced: Option<ParameterAddress>,
    /// The value last taken over from it.
    pub last_synced_value: Option<ParameterValue>,
    /// The text it was turned into. The form is followed only while it still
    /// says that.
    last_synced_text: String,
    /// What the step value being typed reads as so far.
    pending_step: Option<(Uuid, usize, MacroStepMode)>,
    /// Whether the desk is an S-series one, whose documented ranges apply.
    s_series: bool,
    /// Target IDs / channel for app-action step kinds.
    pub add_step_target_macro: Option<Uuid>,
    pub add_step_target_snapshot: Option<Uuid>,
    pub add_step_target_palette: Option<Uuid>,
    pub add_step_palette_channel_type: ChannelTypeChoice,
    pub add_step_palette_channel_number: String,
    /// QLab cue number for the QLabGoCue step kind. Stored as a string
    /// because QLab cue numbers are free-form (e.g. "1", "2.5", "Q12").
    pub add_step_qlab_cue_number: String,

    // Per-step edit buffers (indexed by step position)
    pub step_mode_edits: Vec<StepModeChoice>,
    pub step_value_edits: Vec<String>,
    pub step_delay_edits: Vec<String>,

    // Feedback
    pub status_message: Option<StatusMessage>,
    pub last_execution_info: Option<String>,

    // Cached snapshots of the macro list and the selected macro's steps.
    // Refreshed only when `try_read()` succeeds; otherwise the previous
    // values are reused so a contended lock (recording session, gang
    // propagation, etc.) doesn't blank the list mid-frame and make
    // selection feel sticky/unresponsive.
    pub cached_list: Vec<(Uuid, String, usize)>,
    pub cached_steps: Option<CachedSteps>,
    /// Index of the step whose "Keep" button was hovered last frame.
    /// Used to highlight every other step targeting the same
    /// (channel, parameter) — those are the rows Keep would remove.
    /// One frame stale, which is acceptable for a hover affordance.
    pub step_keep_hover_idx: Option<usize>,
    /// Multi-selected step indices. Selection model follows the
    /// platform-standard convention:
    ///
    /// - plain click             → single-select
    /// - Ctrl-click / Cmd-click  → toggle this index
    /// - Shift-click             → range from `step_selection_anchor`
    ///   to this index (inclusive)
    ///
    /// Drives the batch action bar (Reset delays / Delete / Keep)
    /// shown above the step list when non-empty.
    pub step_selection: std::collections::HashSet<usize>,
    /// Anchor for Shift-click range selection — set on every plain or
    /// Ctrl/Cmd-click. Cleared with the rest of the selection state.
    pub step_selection_anchor: Option<usize>,
    /// Height of the Add Step section frame measured on the previous
    /// frame, used to anchor that frame to the bottom of the editor's
    /// allocated area on the current frame. `None` on first render
    /// (a generous default is used until the measurement lands).
    pub last_add_step_height: Option<f32>,
    /// TextEdit buffer for the in-place macro name field on the editor
    /// panel. Re-seeded from the manager whenever the selected macro
    /// changes; user edits are committed back on every keystroke.
    pub edit_macro_name: String,
    /// Last `(macro_id, manager_value)` we synced into `edit_macro_name`,
    /// so we can detect external renames (e.g. via the left-column
    /// list) and refresh the buffer without overwriting an in-flight
    /// edit on every frame.
    pub edit_macro_name_synced: Option<(Uuid, String)>,

    // ─── Stream Deck ──────────────────────────────────────────────
    /// Right-column visibility for the Stream Deck setup panel.
    /// Mutually exclusive with `selected_macro_id`: setting one
    /// clears the other so only one occupies the right column.
    pub streamdeck_popup_open: bool,
    /// Index of the currently-selected Stream Deck button slot.
    pub selected_streamdeck_button: Option<usize>,
    /// Combo selection in the Stream Deck "Add step" form: pick from
    /// existing macros.
    pub streamdeck_add_step_target: Option<Uuid>,
    /// Grid layout used when no device is connected — drives the
    /// offline editor so the operator can prepare a button map
    /// without the hardware on the desk. Defaults to `Original`
    /// (3×5, 15 buttons).
    pub streamdeck_virtual_kind: elgato_streamdeck::info::Kind,
    /// User explicitly picked a template from the unified device combo.
    /// Forces the editor into template mode regardless of whether a
    /// device serial is configured. `None` means "follow the configured
    /// serial / connected device". Cleared when the user picks a real
    /// device row.
    pub streamdeck_explicit_template: Option<elgato_streamdeck::info::Kind>,
    /// The show's cueing system, copied in by the app each frame: the
    /// cue steps (QLab Go and the rest) are named after the system they
    /// go to, since under Go.dot they are sent to Go.dot translated.
    pub cueing_system: CueingSystem,
}

/// Cached step data for the currently-selected macro. Read once when the
/// `MacroManager` lock is available, then displayed across subsequent frames
/// even if the lock is contended.
#[derive(Clone)]
pub struct CachedSteps {
    pub macro_id: Uuid,
    pub name: String,
    /// Each step's kind + delay. `kind` discriminates between OSC
    /// parameter writes and the various app-internal commands so the
    /// per-row rendering knows what to draw.
    pub steps: Vec<(MacroStepKind, u32)>,
    pub mark_dirty: bool,
}

impl MacrosTabState {
    /// Store the step value being typed, if it can be read. Leaving its box
    /// does that too, but a click may act on something else before the box is
    /// drawn again, and closing the window never leaves it.
    pub fn flush_step_edit(
        &mut self,
        macro_manager: &Arc<RwLock<MacroManager>>,
        runtime: &tokio::runtime::Handle,
    ) {
        let Some((macro_id, i, mode)) = self.pending_step.take() else {
            return;
        };
        let set = move |mgr: &mut MacroManager| set_step_mode(mgr, &macro_id, i, mode);
        if let Ok(mut mgr) = macro_manager.try_write() {
            set(&mut mgr);
        } else {
            let mgr = macro_manager.clone();
            runtime.spawn(async move { set(&mut *mgr.write().await) });
        }
    }

    /// Forget the picked steps.
    fn clear_step_selection(&mut self) {
        self.step_selection.clear();
        self.step_selection_anchor = None;
    }

    /// Another show has been opened or created. The boxes would go on showing
    /// the old one's steps, and write them into a macro of the same id.
    pub fn forget_show(&mut self) {
        self.selected_macro_id = None;
        self.pending_step = None;
        self.cached_steps = None;
        self.step_mode_edits.clear();
        self.step_value_edits.clear();
        self.step_delay_edits.clear();
        self.edit_macro_name_synced = None;
        self.clear_step_selection();
    }
}

impl Default for MacrosTabState {
    fn default() -> Self {
        Self {
            selected_macro_id: None,
            learn_name: String::new(),
            new_macro_name: String::new(),
            add_step_kind: AddStepKindChoice::Parameter,
            add_step_channel_type: ChannelTypeChoice::Input,
            add_step_channel_number: "1".into(),
            add_step_section: Some(ParameterSection::FaderMutePan),
            add_step_parameter_path: Some(ParameterPath::Fader),
            add_step_mode: StepModeChoice::Fixed,
            add_step_value: "0.0".into(),
            add_step_delay: "0".into(),
            track_latest_osc: true,
            last_synced: None,
            last_synced_value: None,
            last_synced_text: String::new(),
            pending_step: None,
            s_series: true,
            add_step_target_macro: None,
            add_step_target_snapshot: None,
            add_step_target_palette: None,
            add_step_palette_channel_type: ChannelTypeChoice::Input,
            add_step_palette_channel_number: "1".into(),
            add_step_qlab_cue_number: "1".into(),
            step_mode_edits: Vec::new(),
            step_value_edits: Vec::new(),
            step_delay_edits: Vec::new(),
            cached_list: Vec::new(),
            cached_steps: None,
            step_keep_hover_idx: None,
            step_selection: std::collections::HashSet::new(),
            step_selection_anchor: None,
            last_add_step_height: None,
            edit_macro_name: String::new(),
            edit_macro_name_synced: None,
            streamdeck_popup_open: false,
            selected_streamdeck_button: None,
            streamdeck_add_step_target: None,
            streamdeck_virtual_kind: elgato_streamdeck::info::Kind::Original,
            streamdeck_explicit_template: None,
            cueing_system: CueingSystem::QLab,
            status_message: None,
            last_execution_info: None,
        }
    }
}

/// Channel type choices for the Add Step UI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelTypeChoice {
    Input,
    Aux,
    Group,
    Matrix,
    ControlGroup,
    Master,
}

impl ChannelTypeChoice {
    const ALL: [Self; 6] = [
        Self::Input,
        Self::Aux,
        Self::Group,
        Self::Matrix,
        Self::ControlGroup,
        Self::Master,
    ];

    fn label(&self) -> &'static str {
        match self {
            Self::Input => "Input",
            Self::Aux => "Aux",
            Self::Group => "Group",
            Self::Matrix => "Matrix",
            Self::ControlGroup => "CG",
            Self::Master => "Master",
        }
    }

    #[allow(clippy::wrong_self_convention)] // Copy enum; &self/self equivalent here.
    fn to_channel_id(&self, num: u16) -> ChannelId {
        match self {
            Self::Input => ChannelId::Input(num),
            Self::Aux => ChannelId::Aux(num),
            Self::Group => ChannelId::Group(num),
            Self::Matrix => ChannelId::Matrix(num),
            Self::ControlGroup => ChannelId::ControlGroup(num),
            // There is one master, whatever the number field says.
            Self::Master => ChannelId::Master(1),
        }
    }

    /// Decompose a `ChannelId` into `(kind, number)` for the dropdown
    /// pair. GraphicEq / MatrixInput don't have a corresponding choice
    /// and fall through to `Input` — the caller should then re-enter
    /// the section/parameter cascade fresh.
    fn from_channel_id(channel: &ChannelId) -> (Self, u16) {
        match channel {
            ChannelId::Input(n) => (Self::Input, *n),
            ChannelId::Aux(n) => (Self::Aux, *n),
            ChannelId::Group(n) => (Self::Group, *n),
            ChannelId::Matrix(n) => (Self::Matrix, *n),
            ChannelId::ControlGroup(n) => (Self::ControlGroup, *n),
            ChannelId::Master(n) => (Self::Master, *n),
            ChannelId::GraphicEq(n) | ChannelId::MatrixInput(n) => (Self::Input, *n),
        }
    }
}

/// Top-level macro step kind choices for the Add Step UI. Mirrors the
/// `MacroStepKind` model variants but lives here so the UI can switch
/// between them without binding the dropdown to one particular set of
/// IDs / channels (those are stored separately on `MacrosTabState`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddStepKindChoice {
    Parameter,
    GoNextCue,
    GoPreviousCue,
    Connect,
    Disconnect,
    FireMacro,
    RecallSnapshot,
    RecallPalette,
    QLabGo,
    QLabGoCue,
    QLabPanic,
    QLabStop,
    QLabPause,
    QLabResume,
}

impl AddStepKindChoice {
    const ALL: [Self; 14] = [
        Self::Parameter,
        Self::GoNextCue,
        Self::GoPreviousCue,
        Self::Connect,
        Self::Disconnect,
        Self::FireMacro,
        Self::RecallSnapshot,
        Self::RecallPalette,
        Self::QLabGo,
        Self::QLabGoCue,
        Self::QLabPanic,
        Self::QLabStop,
        Self::QLabPause,
        Self::QLabResume,
    ];

    /// The name shown in the step-kind menu. Under Go.dot the cue steps
    /// carry the Go.dot verb they are translated to (the trigger templates'
    /// words), and Pause / Resume say that Go.dot does not take them.
    fn label_for(&self, system: CueingSystem) -> &'static str {
        if system == CueingSystem::GoDot {
            match self {
                Self::QLabGo => return "Go.dot: GO",
                Self::QLabGoCue => return "Go.dot: GO cue #",
                Self::QLabStop => return "Go.dot: Esc",
                Self::QLabPanic => return "Go.dot: double Esc",
                Self::QLabPause => return "QLab Pause (not sent to Go.dot)",
                Self::QLabResume => return "QLab Resume (not sent to Go.dot)",
                _ => {}
            }
        }
        self.label()
    }

    fn label(&self) -> &'static str {
        match self {
            Self::Parameter => "Parameter",
            Self::GoNextCue => "Go (next cue)",
            Self::GoPreviousCue => "Go Back (previous cue)",
            Self::Connect => "Connect",
            Self::Disconnect => "Disconnect",
            Self::FireMacro => "Run Macro",
            Self::RecallSnapshot => "Recall Snapshot",
            Self::RecallPalette => "Recall Palette",
            Self::QLabGo => "QLab Go",
            Self::QLabGoCue => "QLab Go Cue #",
            Self::QLabPanic => "QLab Panic",
            Self::QLabStop => "QLab Stop",
            Self::QLabPause => "QLab Pause",
            Self::QLabResume => "QLab Resume",
        }
    }
}

/// Step mode choices for UI dropdowns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepModeChoice {
    Toggle,
    Fixed,
    Relative,
}

impl StepModeChoice {
    const ALL: [Self; 3] = [Self::Toggle, Self::Fixed, Self::Relative];

    fn label(&self) -> &'static str {
        match self {
            Self::Toggle => "Toggle",
            Self::Fixed => "Fixed",
            Self::Relative => "Relative",
        }
    }

    fn from_mode(mode: &MacroStepMode) -> Self {
        match mode {
            MacroStepMode::Toggle => Self::Toggle,
            MacroStepMode::Fixed(_) => Self::Fixed,
            MacroStepMode::Relative(_) => Self::Relative,
        }
    }
}

/// Draw the Macros tab.
#[allow(clippy::too_many_arguments)]
pub fn draw_macros_tab(
    ui: &mut egui::Ui,
    macros_state: &mut MacrosTabState,
    macro_manager: &Arc<RwLock<MacroManager>>,
    macro_engine: &Option<Arc<MacroEngine>>,
    connected: &Arc<AtomicBool>,
    state: &Arc<RwLock<ConsoleState>>,
    cue_manager: &Arc<RwLock<CueManager>>,
    palette_manager: &Arc<RwLock<PaletteManager>>,
    last_received: &Arc<RwLock<Option<ParameterAddress>>>,
    streamdeck_engine: &Arc<crate::console::streamdeck_engine::StreamDeckEngine>,
    streamdeck_config: &Arc<RwLock<crate::model::streamdeck::StreamDeckConfig>>,
    runtime: &tokio::runtime::Handle,
    ui_tx: &std::sync::mpsc::Sender<UiEvent>,
) {
    let is_connected = connected.load(Ordering::Relaxed);

    // Before the click is acted on: Run must send the value just typed.
    if ui.input(|i| i.pointer.any_pressed()) {
        macros_state.flush_step_edit(macro_manager, runtime);
    }

    // Two-column layout
    let available = ui.available_size();
    let left_width = (available.x * 0.4).min(350.0);
    let panel_height = available.y;

    ui.horizontal(|ui| {
        // ═══ LEFT PANEL ═══
        ui.vertical(|ui| {
            ui.set_width(left_width);
            ui.set_min_height(panel_height);

            egui::ScrollArea::vertical()
                .id_salt("macros_left_scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    // ── Top row: Learn Mode | Stream Deck ──
                    // Each card forces a vertical inner layout — the
                    // outer `horizontal_top` would otherwise propagate
                    // a left_to_right layout into the card body, which
                    // puts the title and button on the *same* row
                    // instead of stacking them.
                    let row_w = ui.available_width();
                    let inter = ui.spacing().item_spacing.x;
                    const SD_W: f32 = 175.0;
                    let learn_w = (row_w - SD_W - inter).max(150.0);
                    ui.horizontal_top(|ui| {
                        ui.allocate_ui(egui::Vec2::new(learn_w, 0.0), |ui| {
                            ui.set_min_width(learn_w);
                            ui.set_max_width(learn_w);
                            theme::card_frame().show(ui, |ui| {
                                ui.vertical(|ui| {
                                    ui.set_min_width(learn_w - 24.0);
                                    ui.set_max_width(learn_w - 24.0);
                                    draw_learn_section(
                                        ui,
                                        macros_state,
                                        macro_manager,
                                        connected,
                                        runtime,
                                        ui_tx,
                                    );
                                });
                            });
                        });
                        ui.allocate_ui(egui::Vec2::new(SD_W, 0.0), |ui| {
                            ui.set_min_width(SD_W);
                            ui.set_max_width(SD_W);
                            theme::card_frame().show(ui, |ui| {
                                ui.vertical(|ui| {
                                    ui.set_min_width(SD_W - 24.0);
                                    ui.set_max_width(SD_W - 24.0);
                                    draw_streamdeck_launcher(
                                        ui,
                                        macros_state,
                                        streamdeck_engine,
                                        streamdeck_config,
                                        runtime,
                                    );
                                });
                            });
                        });
                    });

                    ui.add_space(8.0);

                    // Manual creation + macro list card
                    theme::card_frame().show(ui, |ui| {
                        theme::section_heading(ui, "Macros");

                        // Create new macro — explicitly size every
                        // element to the same row height so the
                        // vertical centring math is unambiguous (the
                        // default button_padding of 12×8 would render
                        // the New button taller than the 28 px
                        // TextEdit, breaking the row).
                        const ROW_H: f32 = 28.0;
                        ui.horizontal(|ui| {
                            ui.add_sized([40.0, ROW_H], egui::Label::new("Name:"));
                            ui.add_sized(
                                [200.0, ROW_H],
                                egui::TextEdit::singleline(&mut macros_state.new_macro_name)
                                    .margin(theme::TEXT_EDIT_MARGIN),
                            )
                            .on_hover_text(help(HelpKey::MacroNewName));
                            let mut clicked = false;
                            ui.scope(|ui| {
                                ui.spacing_mut().button_padding = egui::Vec2::new(12.0, 4.0);
                                let new_btn = theme::action_button(
                                    "New",
                                    theme::ACCENT_GREEN,
                                    egui::Vec2::new(60.0, ROW_H),
                                );
                                clicked = ui
                                    .add(new_btn)
                                    .on_hover_text(help(HelpKey::MacroCreate))
                                    .clicked();
                            });
                            if clicked && !macros_state.new_macro_name.is_empty() {
                                let name = macros_state.new_macro_name.clone();
                                let mgr_clone = macro_manager.clone();
                                runtime.spawn(async move {
                                    let mut mgr = mgr_clone.write().await;
                                    let macro_def = MacroDef::new(name, Vec::new());
                                    mgr.add_macro(macro_def);
                                });
                                macros_state.new_macro_name.clear();
                            }
                        });

                        ui.add_space(8.0);

                        // Macro list
                        draw_macro_list(ui, macros_state, macro_manager);

                        ui.add_space(8.0);

                        // Action buttons
                        draw_action_buttons(
                            ui,
                            macros_state,
                            macro_manager,
                            macro_engine,
                            is_connected,
                            runtime,
                            ui_tx,
                        );
                    });

                    // Status messages
                    if let Some(info) = &macros_state.last_execution_info {
                        ui.add_space(4.0);
                        ui.label(egui::RichText::new(info).color(theme::label_weak()));
                    }
                    if let Some(msg) = &macros_state.status_message {
                        ui.add_space(2.0);
                        let resp = ui.colored_label(theme::TEXT_WARNING, &msg.text);
                        if let Some(key) = msg.help {
                            resp.on_hover_help_inline(key);
                        }
                    }
                });
        });

        ui.add_space(4.0);

        // ═══ RIGHT PANEL: Stream Deck setup OR Step editor ═══
        // Mutually exclusive: clicking Setup… on the SD card opens
        // the SD panel here (same right-column real estate); clicking
        // a macro in the left-column list opens the step editor for
        // that macro instead. Each click also flips the other side
        // so we never show both.
        ui.vertical(|ui| {
            ui.set_min_height(panel_height);

            theme::card_frame().show(ui, |ui| {
                if macros_state.streamdeck_popup_open {
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new("Stream Deck setup")
                                .size(theme::FONT_SIZE_SECTION)
                                .strong()
                                .color(theme::label_color()),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .add(theme::action_button(
                                    "Close",
                                    theme::btn_neutral(),
                                    egui::Vec2::new(60.0, 24.0),
                                ))
                                .on_hover_text(help(HelpKey::StreamDeckClose))
                                .clicked()
                            {
                                macros_state.streamdeck_popup_open = false;
                                macros_state.selected_streamdeck_button = None;
                            }
                        });
                    });
                    ui.add_space(2.0);
                    let sep_w = ui.available_width();
                    let (sep_rect, _) =
                        ui.allocate_exact_size(egui::Vec2::new(sep_w, 1.0), egui::Sense::hover());
                    ui.painter()
                        .rect_filled(sep_rect, 0.0, theme::border_subtle());
                    ui.add_space(6.0);
                    draw_streamdeck_panel(
                        ui,
                        macros_state,
                        streamdeck_engine,
                        streamdeck_config,
                        macro_manager,
                        runtime,
                    );
                } else {
                    draw_step_editor(
                        ui,
                        macros_state,
                        macro_manager,
                        state,
                        cue_manager,
                        palette_manager,
                        last_received,
                        streamdeck_engine,
                        streamdeck_config,
                        runtime,
                    );
                }
            });
        });
    });
}

fn draw_learn_section(
    ui: &mut egui::Ui,
    macros_state: &mut MacrosTabState,
    macro_manager: &Arc<RwLock<MacroManager>>,
    connected: &Arc<AtomicBool>,
    runtime: &tokio::runtime::Handle,
    ui_tx: &std::sync::mpsc::Sender<UiEvent>,
) {
    theme::section_heading(ui, "Learn Mode");

    let is_recording = macro_manager
        .try_read()
        .map(|mgr| mgr.is_recording())
        .unwrap_or(false);

    if is_recording {
        // Recording state — red card
        egui::Frame::new()
            .fill(theme::COLOR_RECORDING_BG)
            .stroke(egui::Stroke::new(1.0, theme::COLOR_RECORDING))
            .corner_radius(6.0)
            .inner_margin(egui::Margin::same(8))
            .show(ui, |ui| {
                let (step_count, elapsed_ms) = macro_manager
                    .try_read()
                    .map(|mgr| (mgr.recording_step_count(), mgr.recording_elapsed_ms()))
                    .unwrap_or((0, 0));

                ui.horizontal(|ui| {
                    ui.colored_label(theme::COLOR_RECORDING, "● REC");
                    ui.label(
                        egui::RichText::new(format!(
                            "{} steps  |  {:.1}s",
                            step_count,
                            elapsed_ms as f64 / 1000.0
                        ))
                        .color(theme::TEXT_PRIMARY),
                    );
                    // The cap used to drop later changes without a word
                    // (audit M18).
                    if step_count >= crate::model::macro_def::MAX_RECORDED_STEPS {
                        ui.colored_label(theme::ACCENT_RED, "full — later changes aren't recorded");
                    }
                });

                ui.horizontal(|ui| {
                    theme::row_label(ui, "Name:", theme::TEXT_PRIMARY);
                    theme::padded_text_edit_sized(
                        ui,
                        &mut macros_state.learn_name,
                        200.0,
                        theme::ROW_H,
                        true,
                        "",
                    );
                });

                ui.horizontal(|ui| {
                    let stop_btn = theme::action_button(
                        "Stop & Save",
                        theme::ACCENT_GREEN,
                        egui::Vec2::new(100.0, 28.0),
                    );
                    if ui
                        .add(stop_btn)
                        .on_hover_text(help(HelpKey::MacroLearnStopSave))
                        .clicked()
                    {
                        let name = if macros_state.learn_name.is_empty() {
                            "Recorded Macro".to_string()
                        } else {
                            macros_state.learn_name.clone()
                        };

                        let mgr_clone = macro_manager.clone();
                        let tx = ui_tx.clone();
                        runtime.spawn(async move {
                            let mut mgr = mgr_clone.write().await;
                            if let Some(recording) = mgr.stop_recording() {
                                let step_count = recording.steps.len();
                                let macro_def = recording.to_macro_def(name);
                                mgr.add_macro(macro_def);
                                let _ = tx.send(UiEvent::MacroRecordingStopped { step_count });
                            }
                        });
                        macros_state.learn_name.clear();
                    }

                    let discard_btn = theme::action_button(
                        "Discard",
                        theme::ACCENT_RED,
                        egui::Vec2::new(80.0, 28.0),
                    );
                    if ui
                        .add(discard_btn)
                        .on_hover_text(help(HelpKey::MacroLearnDiscard))
                        .clicked()
                    {
                        let mgr_clone = macro_manager.clone();
                        runtime.spawn(async move {
                            let mut mgr = mgr_clone.write().await;
                            mgr.stop_recording();
                        });
                    }
                });
            });

        // Request repaint while recording to update elapsed time
        ui.ctx().request_repaint();
    } else {
        // Not recording. The Learn button is gated on a live console
        // connection — without one, no parameter updates ever reach
        // the macro manager and the operator just records silence.
        let is_connected = connected.load(Ordering::Relaxed);
        let learn_btn = theme::action_button(
            "Learn (Record)",
            theme::ACCENT_RED,
            egui::Vec2::new(130.0, 32.0),
        );
        let resp = ui
            .add_enabled(is_connected, learn_btn)
            .on_hover_text(if is_connected {
                help(HelpKey::MacroLearnReady)
            } else {
                help(HelpKey::MacroLearnNeedsConn)
            })
            .on_disabled_hover_text(help(HelpKey::MacroLearnNeedsConn));
        if resp.clicked() {
            let mgr_clone = macro_manager.clone();
            runtime.spawn(async move {
                let mut mgr = mgr_clone.write().await;
                mgr.start_recording();
            });
        }
    }
}

fn draw_macro_list(
    ui: &mut egui::Ui,
    macros_state: &mut MacrosTabState,
    macro_manager: &Arc<RwLock<MacroManager>>,
) {
    // Refresh the cached list opportunistically. When the manager lock is
    // contended (e.g. recording is on, or a load/save is in flight)
    // `try_read()` returns None and we render the cache from the previous
    // frame instead of an empty list — that prevents row flicker which made
    // selection feel sticky during the demo.
    if let Ok(mgr) = macro_manager.try_read() {
        macros_state.cached_list = mgr
            .sorted_macros()
            .into_iter()
            .map(|m| (m.id, m.name.clone(), m.steps.len()))
            .collect();
    }

    if macros_state.cached_list.is_empty() {
        ui.label(egui::RichText::new("No macros defined").color(theme::label_weak()))
            .on_hover_help_inline(HelpKey::MacroInfoEmpty);
        return;
    }

    let list = macros_state.cached_list.clone();
    egui::ScrollArea::vertical()
        .id_salt("macro_list_scroll")
        .max_height(200.0)
        .show(ui, |ui| {
            for (id, name, step_count) in list.iter() {
                let selected = macros_state.selected_macro_id == Some(*id);

                // Allocate the row rect first so we can interact with
                // the whole strip — gives us precise hover detection
                // without the click-target / hover-area mismatch the
                // earlier `interact` chain produced.
                let row_height = 24.0;
                let row_w = ui.available_width();
                let (rect, response) =
                    ui.allocate_exact_size(egui::vec2(row_w, row_height), egui::Sense::click());

                // Background: bright when selected, hover-highlight
                // when the pointer is over the row, faint panel
                // otherwise. Selection also gets a blue left border
                // to make the active row unmistakable.
                let bg = if selected {
                    theme::bg_elevated()
                } else if response.hovered() {
                    // Halfway between panel and elevated so the row
                    // visibly responds to the pointer without
                    // looking selected.
                    theme::bg_elevated()
                } else {
                    theme::bg_panel()
                };
                let painter = ui.painter_at(rect);
                painter.rect_filled(rect, 4.0, bg);
                if selected {
                    painter.rect_stroke(
                        rect,
                        4.0,
                        egui::Stroke::new(1.5, theme::ACCENT_BLUE),
                        egui::StrokeKind::Inside,
                    );
                }

                // Pointer cursor on hover so the row feels clickable.
                if response.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }

                // Render the label + step count inside the row rect.
                let text_y = rect.center().y;
                painter.text(
                    egui::pos2(rect.min.x + 10.0, text_y),
                    egui::Align2::LEFT_CENTER,
                    name,
                    egui::FontId::proportional(14.0),
                    theme::label_color(),
                );
                let count_label = format!("{} steps", step_count);
                painter.text(
                    egui::pos2(rect.max.x - 10.0, text_y),
                    egui::Align2::RIGHT_CENTER,
                    count_label,
                    egui::FontId::proportional(12.0),
                    theme::label_weak(),
                );

                if response.clicked() {
                    macros_state.selected_macro_id = Some(*id);
                    // Selecting a macro takes the right column away
                    // from any open Stream Deck setup.
                    macros_state.streamdeck_popup_open = false;
                    macros_state.selected_streamdeck_button = None;
                    macros_state.step_mode_edits.clear();
                    macros_state.step_value_edits.clear();
                    macros_state.step_delay_edits.clear();
                    macros_state.clear_step_selection();
                }
                ui.add_space(2.0);
            }
        });
}

fn draw_action_buttons(
    ui: &mut egui::Ui,
    macros_state: &mut MacrosTabState,
    macro_manager: &Arc<RwLock<MacroManager>>,
    macro_engine: &Option<Arc<MacroEngine>>,
    is_connected: bool,
    runtime: &tokio::runtime::Handle,
    ui_tx: &std::sync::mpsc::Sender<UiEvent>,
) {
    let has_selection = macros_state.selected_macro_id.is_some();

    ui.horizontal(|ui| {
        // Run Macro
        let run_btn = theme::action_button("Run", theme::ACCENT_GREEN, egui::Vec2::new(70.0, 28.0));
        if ui
            .add_enabled(has_selection && is_connected, run_btn)
            .on_hover_text(help(HelpKey::MacroRun))
            .clicked()
        {
            if let Some(id) = macros_state.selected_macro_id {
                fire_macro_by_id(id, macro_manager, macro_engine, runtime, ui_tx);
            }
        }

        // (Macros will be driven externally — e.g. Streamdeck —
        // when that lands. No in-app quick-trigger control today.)

        // Delete — long-press to confirm, matching the Connect /
        // Disconnect transport buttons on the Setup tab. Hold for half
        // a second; releasing early or dragging off cancels.
        if theme::long_press_button(
            ui,
            "Delete",
            theme::ACCENT_RED,
            egui::Vec2::new(70.0, 28.0),
            has_selection,
            theme::LONG_PRESS_DURATION_MS,
        ) {
            if let Some(id) = macros_state.selected_macro_id {
                let mgr_clone = macro_manager.clone();
                runtime.spawn(async move {
                    let mut mgr = mgr_clone.write().await;
                    mgr.remove_macro(id);
                });
                macros_state.selected_macro_id = None;
                macros_state.step_mode_edits.clear();
                macros_state.step_value_edits.clear();
                macros_state.step_delay_edits.clear();
            }
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn draw_step_editor(
    ui: &mut egui::Ui,
    macros_state: &mut MacrosTabState,
    macro_manager: &Arc<RwLock<MacroManager>>,
    state: &Arc<RwLock<ConsoleState>>,
    cue_manager: &Arc<RwLock<CueManager>>,
    palette_manager: &Arc<RwLock<PaletteManager>>,
    last_received: &Arc<RwLock<Option<ParameterAddress>>>,
    streamdeck_engine: &Arc<crate::console::streamdeck_engine::StreamDeckEngine>,
    streamdeck_config: &Arc<RwLock<crate::model::streamdeck::StreamDeckConfig>>,
    runtime: &tokio::runtime::Handle,
) {
    if let Ok(console) = state.try_read() {
        macros_state.s_series =
            console.config.family == crate::model::family::ConsoleFamily::SSeries;
    }
    let Some(selected_id) = macros_state.selected_macro_id else {
        theme::section_heading(ui, "Step Editor");
        ui.label(
            egui::RichText::new("Select a macro to edit its steps").color(theme::label_weak()),
        )
        .on_hover_help_inline(HelpKey::MacroInfoSelectToEdit);
        return;
    };

    // Refresh the cached step view when the lock is available; otherwise
    // fall back to whatever we cached on the last successful read. Same
    // reason as `draw_macro_list`: a contended manager lock should not blank
    // out the editor mid-frame.
    if let Ok(mgr) = macro_manager.try_read() {
        match mgr.get_macro(&selected_id) {
            Some(m) => {
                macros_state.cached_steps = Some(CachedSteps {
                    macro_id: m.id,
                    name: m.name.clone(),
                    steps: m
                        .steps
                        .iter()
                        .map(|s| (s.kind.clone(), s.delay_ms))
                        .collect(),
                    mark_dirty: m.mark_dirty,
                });
            }
            None => {
                // Macro was actually deleted while we held the lock — clear cache.
                if macros_state
                    .cached_steps
                    .as_ref()
                    .is_some_and(|c| c.macro_id == selected_id)
                {
                    macros_state.cached_steps = None;
                }
            }
        }
    }

    // If our cached steps don't match the current selection, treat as not
    // yet loaded (don't show stale data from a previously-selected macro).
    let cache_matches = macros_state
        .cached_steps
        .as_ref()
        .is_some_and(|c| c.macro_id == selected_id);

    let Some(cached) = macros_state.cached_steps.clone().filter(|_| cache_matches) else {
        ui.label(egui::RichText::new("Loading macro…").color(theme::label_weak()));
        return;
    };
    let macro_name = cached.name;
    let steps = cached.steps;
    let mark_dirty = cached.mark_dirty;

    // Ensure edit buffers match step count. The mode / value buffers
    // are only meaningful for `Parameter`-kind steps; for app-action
    // kinds they get default placeholder values that the UI never
    // surfaces (the rendering loop skips the mode/value combos for
    // non-Parameter rows).
    let step_count = steps.len();
    if macros_state.step_mode_edits.len() != step_count {
        macros_state.step_mode_edits = steps
            .iter()
            .map(|(kind, _)| match kind {
                MacroStepKind::Parameter { mode, .. } => StepModeChoice::from_mode(mode),
                _ => StepModeChoice::Fixed,
            })
            .collect();
        macros_state.step_value_edits = steps
            .iter()
            .map(|(kind, _)| match kind {
                MacroStepKind::Parameter { mode, address } => mode_value_string(address, mode),
                _ => String::new(),
            })
            .collect();
        macros_state.step_delay_edits = steps.iter().map(|(_, d)| d.to_string()).collect();
    }

    // Deferred actions
    let mut action: Option<StepAction> = None;

    // Anchor Add Step to the bottom of the editor's available area:
    // render the heading + scroll area on top, then a flexible spacer
    // that pushes Add Step to the bottom. The spacer's height is
    // (avail - measured_add_step_h - heading/checkbox/scroll/etc.).
    // We size the ScrollArea by the previous frame's measured Add Step
    // height so the steps area + spacer + Add Step exactly fill the
    // editor's vertical extent and Add Step's bottom edge always lines
    // up with the editor's bottom.
    let avail_h = ui.available_height();
    {
        // Re-sync the name buffer whenever the selected macro changes
        // OR an external rename lands (left-column list). Skips while
        // the operator is still typing into the buffer for this same
        // macro so we don't clobber in-flight edits.
        let needs_sync = match &macros_state.edit_macro_name_synced {
            Some((id, last)) => *id != selected_id || last != &macro_name,
            None => true,
        };
        if needs_sync {
            macros_state.edit_macro_name = macro_name.clone();
            macros_state.edit_macro_name_synced = Some((selected_id, macro_name.clone()));
        }

        // Editable macro name. Sits where the section heading used to
        // — same visual weight (large + bold) but typeable. Commits
        // on every keystroke so the left-column list and Stream Deck
        // labels stay in sync as the operator types.
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("Macro:")
                    .strong()
                    .color(theme::label_color())
                    .size(theme::FONT_SIZE_SECTION),
            );
            let resp = ui
                .add(
                    egui::TextEdit::singleline(&mut macros_state.edit_macro_name)
                        .desired_width(ui.available_width() - 60.0)
                        .font(egui::FontId::proportional(theme::FONT_SIZE_SECTION)),
                )
                .on_hover_text(help(HelpKey::MacroRename));
            if resp.changed() {
                let mgr = macro_manager.clone();
                let cfg = streamdeck_config.clone();
                let eng = streamdeck_engine.clone();
                let new_name = macros_state.edit_macro_name.clone();
                runtime.spawn(async move {
                    {
                        let mut m = mgr.write().await;
                        if let Some(mac) = m.get_macro_mut(&selected_id) {
                            mac.name = new_name.clone();
                            mac.touch();
                        }
                    }
                    // Push the new name to any Stream Deck button currently
                    // displaying this macro so its label updates immediately
                    // rather than waiting for the next button-config change.
                    let cfg_r = cfg.read().await;
                    for (idx, button) in cfg_r.buttons.iter().enumerate() {
                        if let Some(step) = button.next_step()
                            && step.macro_id == selected_id
                        {
                            eng.refresh_button(idx as u8, new_name.clone(), step.color);
                        }
                    }
                });
                macros_state.edit_macro_name_synced =
                    Some((selected_id, macros_state.edit_macro_name.clone()));
            }
        });
        // Match the underline `theme::section_heading` paints so this
        // hand-rolled header sits visually flush with other section
        // headings elsewhere in the app.
        ui.add_space(2.0);
        let strip_w = ui.available_width();
        let (rect, _) = ui.allocate_exact_size(egui::vec2(strip_w, 1.0), egui::Sense::hover());
        ui.painter().rect_filled(rect, 0.0, theme::border_subtle());
        ui.add_space(6.0);

        // Drop selections that point past the current step
        // count — a previous Delete or load may have shrunk
        // the list.
        macros_state.step_selection.retain(|&i| i < steps.len());

        // Toggle + multi-select action bar share the same row so the
        // batch buttons appearing when a selection exists doesn't
        // shove the steps area (and therefore Add Step) down. Action
        // buttons right-anchor; the checkbox sits on the left where
        // it always was.
        ui.horizontal(|ui| {
            let mut dirty_toggle = mark_dirty;
            if ui
                .checkbox(&mut dirty_toggle, "Track as modified parameters")
                .on_hover_text(help(HelpKey::MacroTrackDirty))
                .changed()
            {
                let mgr = macro_manager.clone();
                let new_val = dirty_toggle;
                runtime.spawn(async move {
                    let mut mgr = mgr.write().await;
                    if let Some(m) = mgr.get_macro_mut(&selected_id) {
                        m.mark_dirty = new_val;
                        m.touch();
                    }
                });
            }
            if !macros_state.step_selection.is_empty() {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    // Right-to-left: add buttons in reverse visual
                    // order so they read [Selected: N] [Reset…]
                    // [Delete] [Keep] [Clear] from left to right.
                    if ui
                        .small_button("Clear")
                        .on_hover_text(help(HelpKey::MacroClearSelection))
                        .clicked()
                    {
                        macros_state.step_selection.clear();
                        macros_state.step_selection_anchor = None;
                    }
                    if ui
                        .small_button("Keep")
                        .on_hover_text(help(HelpKey::MacroDedupSelected))
                        .clicked()
                    {
                        let indices: Vec<usize> =
                            macros_state.step_selection.iter().copied().collect();
                        action = Some(StepAction::BatchKeepOnly(indices));
                    }
                    if ui
                        .small_button("Delete")
                        .on_hover_text(help(HelpKey::MacroDeleteSelected))
                        .clicked()
                    {
                        let indices: Vec<usize> =
                            macros_state.step_selection.iter().copied().collect();
                        action = Some(StepAction::BatchDelete(indices));
                    }
                    if ui
                        .small_button("Reset delays to 0")
                        .on_hover_text(help(HelpKey::MacroZeroDelaySelected))
                        .clicked()
                    {
                        let indices: Vec<usize> =
                            macros_state.step_selection.iter().copied().collect();
                        action = Some(StepAction::BatchResetDelays(indices));
                    }
                    ui.label(
                        egui::RichText::new(format!(
                            "Selected: {}",
                            macros_state.step_selection.len()
                        ))
                        .strong()
                        .color(theme::ACCENT_BLUE),
                    );
                });
            }
        });

        if steps.is_empty() {
            ui.label(
                egui::RichText::new("No steps — add one below or use Learn mode")
                    .color(theme::label_weak()),
            )
            .on_hover_help_inline(HelpKey::MacroInfoNoSteps);
            macros_state.step_keep_hover_idx = None;
        } else {
            // Address of the step whose "Keep" button was hovered last
            // frame, if any. Rows targeting the same address get a tinted
            // border this frame so the operator can see which steps Keep
            // would remove. Cleared when nothing is hovered.
            let keep_hover_address: Option<ParameterAddress> = macros_state
                .step_keep_hover_idx
                .and_then(|idx| steps.get(idx))
                .and_then(|(kind, _)| match kind {
                    MacroStepKind::Parameter { address, .. } => Some(address.clone()),
                    _ => None,
                });
            let mut new_keep_hover_idx: Option<usize> = None;
            let mut hovered_drop_idx: Option<usize> = None;

            // ScrollArea height = (editor area) − (Add Step
            // measured last frame) − gap. Anchors Add Step's
            // bottom edge to the editor's bottom edge in
            // steady-state, with a one-frame correction when
            // the form's height changes (kind switch).
            let reserved = macros_state.last_add_step_height.unwrap_or(280.0) + 8.0;
            let scroll_h =
                (avail_h - reserved - 60.0/* heading + checkbox + selection bar overhead */)
                    .max(80.0);
            egui::ScrollArea::vertical()
                .id_salt("step_editor_scroll")
                .auto_shrink([false, false])
                .max_height(scroll_h)
                .show(ui, |ui| {
                    // Force every row to render at the same width by
                    // sizing the inner horizontal layout to the scroll
                    // viewport's width — leaves a small gutter for the
                    // scrollbar and the frame's inner_margin.
                    let row_inner_w = (ui.available_width() - 28.0).max(120.0);
                    // Fixed badge width so the `#N` column doesn't
                    // jiggle as numbers grow (`#1` vs `#999`) and the
                    // OSC path always starts at the same x.
                    let badge_w = step_badge_fixed_width(ui);
                    for (i, (kind, _delay)) in steps.iter().enumerate() {
                        // Tint this row's frame when its address matches
                        // the Keep-hovered step's address (and isn't itself
                        // the hovered step — the operator already knows
                        // which row their pointer is on).
                        let is_keep_match = match (kind, &keep_hover_address) {
                            (MacroStepKind::Parameter { address, .. }, Some(target)) => {
                                address == target && macros_state.step_keep_hover_idx != Some(i)
                            }
                            _ => false,
                        };
                        let mut frame = theme::elevated_frame();
                        let is_selected = macros_state.step_selection.contains(&i);
                        if is_keep_match {
                            // Only the *color* of the stroke changes —
                            // keeping the width at 1.0 means the highlight
                            // doesn't shift surrounding rows or change the
                            // box's outer size.
                            frame = frame.stroke(egui::Stroke::new(1.0, theme::ACCENT_RED));
                        } else if is_selected {
                            // Yellow-tinted background fill so the
                            // selection is impossible to miss; the
                            // dashed yellow border (painted below) adds
                            // a second redundant cue. A border alone
                            // proved too subtle in the previous pass.
                            frame = frame.fill(egui::Color32::from_rgb(60, 52, 12)).stroke(
                                egui::Stroke::new(1.0, egui::Color32::from_rgb(255, 230, 0)),
                            );
                        }
                        let row_inner = frame.show(ui, |ui| {
                            ui.set_min_width(row_inner_w);
                            // Pre-allocate a fixed-height strip with
                            // `Align::Center` on the cross axis so every
                            // widget on the row is positioned with its
                            // vertical centre at the same y. Without an
                            // explicit row height, ComboBoxes /
                            // TextEdits / labels each pick their own
                            // natural height and `Align::Center` only
                            // centres each one inside its own box —
                            // which left them landing on slightly
                            // different midlines.
                            ui.allocate_ui_with_layout(
                                egui::vec2(row_inner_w, 24.0),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.spacing_mut().interact_size.y = 20.0;
                                    // Drag handle replaces the old Up/Dn
                                    // buttons — same painted dot grip the SD
                                    // step list uses. Rest of the row is not
                                    // a drag source.
                                    draw_drag_handle(ui, i);
                                    // Clickable `#N` badge doubles as a
                                    // multi-select toggle. Plain click
                                    // selects only this step; Shift-click
                                    // toggles without clearing the rest.
                                    let badge_resp = step_number_badge(
                                        ui,
                                        &format!("#{}", i + 1),
                                        theme::btn_neutral(),
                                        is_selected,
                                        badge_w,
                                    )
                                    .on_hover_text(help(HelpKey::MacroStepSelectHint));
                                    let mut selection_click = false;
                                    if badge_resp.clicked() {
                                        selection_click = true;
                                    }
                                    // ── Left side: address (or kind) ──
                                    // Left-justified inside a fixed-width
                                    // slot so addresses align column-wise
                                    // across rows; long ones truncate with
                                    // an ellipsis instead of stretching the
                                    // row. The label senses clicks so it
                                    // doubles as a wide selection target —
                                    // aiming at the small `#N` badge was
                                    // fiddly.
                                    match kind {
                                        MacroStepKind::Parameter { address, .. } => {
                                            let addr_resp = ui
                                                .allocate_ui_with_layout(
                                                    egui::vec2(200.0, 20.0),
                                                    egui::Layout::left_to_right(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        ui.add(
                                                            egui::Label::new(
                                                                egui::RichText::new(format!(
                                                                    "{}",
                                                                    address
                                                                ))
                                                                .color(theme::label_color()),
                                                            )
                                                            .truncate()
                                                            .sense(egui::Sense::click()),
                                                        )
                                                    },
                                                )
                                                .inner;
                                            if addr_resp.clicked() {
                                                selection_click = true;
                                            }
                                        }
                                        _ => {
                                            // App-action steps render as a
                                            // single descriptive label,
                                            // also clickable for selection.
                                            let kind_resp = ui.add(
                                                egui::Label::new(
                                                    egui::RichText::new(describe_step_kind(
                                                        kind,
                                                        macros_state.cueing_system,
                                                    ))
                                                        .color(theme::label_color())
                                                        .strong(),
                                                )
                                                .sense(egui::Sense::click()),
                                            );
                                            if kind_resp.clicked() {
                                                selection_click = true;
                                            }
                                        }
                                    }
                                    // ── Right side: mode/value/ms/▶0◀/Del/Keep ──
                                    // Anchored to the row's right edge so the
                                    // varying width of the address (left side)
                                    // doesn't shift the controls horizontally.
                                    // Items are added in reverse visual order
                                    // because `right_to_left` lays out from
                                    // the right edge inward.
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            // Lock the height *and* the
                                            // padding for every interactive
                                            // widget on this row so the box
                                            // edges (not just the centres)
                                            // line up. ComboBox and TextEdit
                                            // pick different intrinsic
                                            // heights from these two values
                                            // — overriding both pins them
                                            // to the same outline.
                                            const W_H: f32 = 20.0;
                                            ui.spacing_mut().interact_size.y = W_H;
                                            ui.spacing_mut().button_padding = egui::vec2(8.0, 2.0);

                                            // Keep (rightmost)
                                            let keep_resp = ui
                                                .add_sized(
                                                    [44.0, W_H],
                                                    egui::Button::new("Keep").small(),
                                                )
                                                .on_hover_text(help(HelpKey::MacroKeepOnlyStep));
                                            if keep_resp.hovered() {
                                                new_keep_hover_idx = Some(i);
                                            }
                                            if keep_resp.clicked() {
                                                action = Some(StepAction::KeepOnly(i));
                                            }
                                            // Del
                                            if ui
                                                .add_sized(
                                                    [40.0, W_H],
                                                    egui::Button::new("Del").small(),
                                                )
                                                .on_hover_text(help(HelpKey::MacroDeleteStep))
                                                .clicked()
                                            {
                                                action = Some(StepAction::Delete(i));
                                            }
                                            ui.separator();
                                            // ▶0◀ reset (U+25B6 / U+25C0 from
                                            // NotoSansSymbols)
                                            if ui
                                                .add_sized(
                                                    [40.0, W_H],
                                                    egui::Button::new("\u{25B6}0\u{25C0}").small(),
                                                )
                                                .on_hover_text(help(HelpKey::MacroResetStepDelay))
                                                .clicked()
                                            {
                                                macros_state.step_delay_edits[i] = "0".into();
                                                action = Some(StepAction::UpdateDelay(i));
                                            }
                                            // Delay TextEdit
                                            let delay_resp = ui
                                                .add_sized(
                                                    [50.0, W_H],
                                                    egui::TextEdit::singleline(
                                                        &mut macros_state.step_delay_edits[i],
                                                    ),
                                                )
                                                .on_hover_text(help(HelpKey::MacroStepDelay));
                                            if delay_resp.changed() || delay_resp.lost_focus() {
                                                action = Some(StepAction::UpdateDelay(i));
                                            }
                                            ui.label("ms:");
                                            // Mode + Value (Parameter only).
                                            // Order in code = right-to-left,
                                            // so Value is added first (right
                                            // of Mode visually) and Mode last
                                            // (leftmost).
                                            if let MacroStepKind::Parameter { .. } = kind {
                                                if matches!(
                                                    macros_state.step_mode_edits[i],
                                                    StepModeChoice::Fixed
                                                        | StepModeChoice::Relative
                                                ) {
                                                    let resp = ui
                                                        .add_sized(
                                                            [60.0, W_H],
                                                            egui::TextEdit::singleline(
                                                                &mut macros_state
                                                                    .step_value_edits[i],
                                                            ),
                                                        )
                                                        .on_hover_text(help(
                                                            HelpKey::MacroStepValue,
                                                        ));
                                                    // Taken over when the typing is done:
                                                    // half a number is a number too.
                                                    if resp.changed()
                                                        && let MacroStepKind::Parameter {
                                                            address,
                                                            ..
                                                        } = kind
                                                    {
                                                        macros_state.pending_step = typed_mode(
                                                            &address.parameter,
                                                            macros_state.step_mode_edits[i],
                                                            &macros_state.step_value_edits[i],
                                                            macros_state.s_series,
                                                        )
                                                        .map(|mode| (selected_id, i, mode));
                                                    }
                                                    if resp.lost_focus()
                                                        && let MacroStepKind::Parameter {
                                                            address,
                                                            mode,
                                                        } = kind
                                                    {
                                                        let stored = mode_value_string(address, mode);
                                                        let text = &mut macros_state.step_value_edits[i];
                                                        if *text != stored {
                                                            let typed = typed_mode(
                                                                &address.parameter,
                                                                macros_state.step_mode_edits[i],
                                                                text,
                                                                macros_state.s_series,
                                                            );
                                                            if typed.is_none() {
                                                                macros_state.status_message = Some(
                                                                    format!(
                                                                        "\"{text}\" is not a value for \
                                                                         {}: the step is unchanged",
                                                                        address.parameter.label()
                                                                    )
                                                                    .into(),
                                                                );
                                                            }
                                                            // As it is stored, so a value
                                                            // held to its range shows.
                                                            *text = mode_value_string(
                                                                address,
                                                                typed.as_ref().unwrap_or(mode),
                                                            );
                                                            action = typed.map(|m| StepAction::SetMode(i, m));
                                                        }
                                                    }
                                                }
                                                // Mode ComboBox — wrap in a
                                                // fixed-size allocation so the
                                                // combo's button matches the
                                                // height of the surrounding
                                                // widgets.
                                                ui.allocate_ui_with_layout(
                                                    egui::vec2(80.0, W_H),
                                                    egui::Layout::left_to_right(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        let mode_id =
                                                            ui.id().with(("step_mode", i));
                                                        let step_mode_combo =
                                                            egui::ComboBox::from_id_salt(mode_id)
                                                                .width(80.0)
                                                                .selected_text(
                                                                    macros_state.step_mode_edits[i]
                                                                        .label(),
                                                                )
                                                                .show_ui(ui, |ui| {
                                                                    for choice in
                                                                        StepModeChoice::ALL
                                                                    {
                                                                        if ui
                                                                            .selectable_value(
                                                                                &mut macros_state
                                                                                    .step_mode_edits
                                                                                    [i],
                                                                                choice,
                                                                                choice.label(),
                                                                            )
                                                                            .changed()
                                                                        {
                                                                        if let MacroStepKind::Parameter {
                                                                            address,
                                                                            ..
                                                                        } = kind
                                                                        {
                                                                            let mode = typed_mode(
                                                                                &address.parameter,
                                                                                choice,
                                                                                &macros_state.step_value_edits[i],
                                                                                macros_state.s_series,
                                                                            )
                                                                            .unwrap_or_else(|| {
                                                                                let live = state.try_read().ok();
                                                                                seeded_mode(
                                                                                    &address.parameter,
                                                                                    choice,
                                                                                    live.as_ref()
                                                                                        .and_then(|s| s.get(address)),
                                                                                )
                                                                            });
                                                                            if mode != MacroStepMode::Toggle {
                                                                                macros_state.step_value_edits[i] =
                                                                                    mode_value_string(address, &mode);
                                                                            }
                                                                            action = Some(StepAction::SetMode(i, mode));
                                                                        }
                                                                        }
                                                                    }
                                                                });
                                                        step_mode_combo.response.on_hover_text(
                                                            help(HelpKey::MacroStepMode),
                                                        );
                                                    },
                                                );
                                            }
                                        },
                                    );

                                    // Click anywhere on the row's
                                    // background (i.e. outside any of
                                    // the interactive widgets above) is
                                    // also a selection target. This
                                    // uses egui's deprecated `interact_bg`
                                    // because it correctly registers the
                                    // sensor at the ui's *initial* widget
                                    // rect — i.e. *behind* the widgets
                                    // added during this frame — so
                                    // clicks on Mode / Value / Del /
                                    // Keep still fire those widgets.
                                    #[allow(deprecated)]
                                    let bg_resp = ui.interact_bg(egui::Sense::click());
                                    if bg_resp.clicked() {
                                        selection_click = true;
                                    }

                                    // ── Apply selection click ──
                                    // Funnels the badge / address /
                                    // background-click into one
                                    // modifier-aware decision so all
                                    // selection paths share the same
                                    // semantics.
                                    if selection_click {
                                        let mods = ui.ctx().input(|input| input.modifiers);
                                        let shift = mods.shift;
                                        // `command` = Cmd on macOS, Ctrl
                                        // elsewhere — the platform-
                                        // standard "individual toggle"
                                        // modifier.
                                        let cmd = mods.command;
                                        match (shift, cmd, macros_state.step_selection_anchor) {
                                            // Shift-click with a known
                                            // anchor → range select.
                                            // Adding Cmd preserves the
                                            // existing selection set
                                            // outside the new range.
                                            (true, _, Some(anchor)) => {
                                                let (lo, hi) = if anchor <= i {
                                                    (anchor, i)
                                                } else {
                                                    (i, anchor)
                                                };
                                                if !cmd {
                                                    macros_state.step_selection.clear();
                                                }
                                                for j in lo..=hi {
                                                    macros_state.step_selection.insert(j);
                                                }
                                                // Anchor unchanged so
                                                // subsequent Shift-clicks
                                                // grow / contract from
                                                // the same start point.
                                            }
                                            // Cmd-click (no Shift) →
                                            // toggle this index; move
                                            // anchor here.
                                            (false, true, _) => {
                                                if !macros_state.step_selection.insert(i) {
                                                    macros_state.step_selection.remove(&i);
                                                }
                                                macros_state.step_selection_anchor = Some(i);
                                            }
                                            // Plain click (or Shift-click
                                            // with no anchor yet) → single
                                            // select, set anchor.
                                            _ => {
                                                macros_state.step_selection.clear();
                                                macros_state.step_selection.insert(i);
                                                macros_state.step_selection_anchor = Some(i);
                                            }
                                        }
                                    }
                                },
                            );
                        });
                        let row_resp = row_inner.response;

                        // Paint the dashed yellow border *after* the
                        // frame renders so it stands out from the 1 px
                        // solid red Keep-hover stroke. Insets the rect
                        // by 2 px so the dashes sit clearly inside the
                        // existing 1 px frame stroke rather than
                        // overlapping it (the overlap was the reason
                        // the previous border was hard to spot).
                        if is_selected && !is_keep_match {
                            paint_dashed_rect_border(
                                ui.painter(),
                                row_resp.rect.shrink(2.0),
                                7.0,
                                5.0,
                                egui::Stroke::new(2.0, egui::Color32::from_rgb(255, 230, 0)),
                            );
                        }

                        // Drop-target hover marker — same pattern as the
                        // SD step list. A blue line at the top of the row
                        // tells the operator where the dragged step would
                        // land on release.
                        if let Some(payload) = row_resp.dnd_hover_payload::<usize>() {
                            if *payload != i {
                                hovered_drop_idx = Some(i);
                                let stroke = egui::Stroke::new(2.0, theme::ACCENT_BLUE);
                                ui.painter().hline(
                                    row_resp.rect.x_range(),
                                    row_resp.rect.top(),
                                    stroke,
                                );
                            }
                        }
                        if let Some(payload) = row_resp.dnd_release_payload::<usize>() {
                            let from = *payload;
                            if from != i {
                                action = Some(StepAction::Reorder { from, to: i });
                            }
                        }
                        let _ = hovered_drop_idx; // silence unused warning when no drop active
                        ui.add_space(2.0);
                    }
                });
            macros_state.step_keep_hover_idx = new_keep_hover_idx;
        }

        // ── Spacer + Add Step pinned at the bottom ──
        // Pad the residual vertical space so Add Step's frame lands
        // flush with the editor's bottom edge. `available_height()`
        // here is whatever's left after the heading + checkbox +
        // selection bar + scroll area; subtract Add Step's measured
        // height (one frame of latency) and an 8 px gap.
        let measured = macros_state.last_add_step_height.unwrap_or(280.0);
        let pad = (ui.available_height() - measured - 8.0).max(0.0);
        ui.add_space(pad);

        // Stretch the frame to match the step rows above. Without
        // this the frame sized to its content (the cascaded wizard's
        // intrinsic width), leaving an awkward narrow box. A wider
        // frame also makes the inner row-collapse below worthwhile.
        let frame_w = ui.available_width();
        let add_step_resp = theme::elevated_frame().show(ui, |ui| {
            ui.set_min_width(frame_w - 24.0);
            draw_add_step(
                ui,
                macros_state,
                selected_id,
                macro_manager,
                state,
                cue_manager,
                palette_manager,
                last_received,
                runtime,
            );
        });
        macros_state.last_add_step_height = Some(add_step_resp.response.rect.height());
    }

    // Process deferred action — runs once after both the steps area
    // and the Add Step section have rendered, so any action queued by
    // either side is applied before the next frame.
    if let Some(act) = action {
        apply_step_action(act, selected_id, macros_state, macro_manager, runtime);
    }
}

/// Draw the "Add Step" controls.
#[allow(clippy::too_many_arguments)]
fn draw_add_step(
    ui: &mut egui::Ui,
    macros_state: &mut MacrosTabState,
    macro_id: Uuid,
    macro_manager: &Arc<RwLock<MacroManager>>,
    state: &Arc<RwLock<ConsoleState>>,
    cue_manager: &Arc<RwLock<CueManager>>,
    palette_manager: &Arc<RwLock<PaletteManager>>,
    last_received: &Arc<RwLock<Option<ParameterAddress>>>,
    runtime: &tokio::runtime::Handle,
) {
    // ── Row 1: title + Kind + Track-latest-OSC + Add Step button ──
    // The Add Step button right-anchors so the section reads top-down
    // as "header strip / kind-specific form / done", with the call to
    // action visible at the top regardless of which sub-form is on
    // screen below.
    let mut add_clicked = false;
    ui.allocate_ui_with_layout(
        egui::vec2(ui.available_width(), 26.0),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.spacing_mut().interact_size.y = 22.0;
            ui.spacing_mut().button_padding = egui::vec2(8.0, 2.0);
            ui.label(
                egui::RichText::new("Add Step")
                    .strong()
                    .color(theme::label_color()),
            );
            ui.add_space(8.0);
            ui.label("Kind:");
            ui.allocate_ui_with_layout(
                egui::vec2(180.0, 22.0),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    let kind_combo = egui::ComboBox::from_id_salt("add_step_kind")
                        .width(180.0)
                        .selected_text(
                            macros_state
                                .add_step_kind
                                .label_for(macros_state.cueing_system),
                        )
                        .show_ui(ui, |ui| {
                            ui.set_min_width(180.0);
                            ui.set_max_width(180.0);
                            let system = macros_state.cueing_system;
                            for k in AddStepKindChoice::ALL {
                                ui.selectable_value(
                                    &mut macros_state.add_step_kind,
                                    k,
                                    k.label_for(system),
                                );
                            }
                        });
                    kind_combo
                        .response
                        .on_hover_text(help(HelpKey::MacroAddStepKind));
                },
            );
            ui.add_space(8.0);
            ui.checkbox(&mut macros_state.track_latest_osc, "Track latest OSC")
                .on_hover_text(help(HelpKey::MacroMirrorInbound));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let add_btn = theme::action_button(
                    "Add Step",
                    theme::ACCENT_GREEN,
                    egui::Vec2::new(90.0, 24.0),
                );
                if ui
                    .add(add_btn)
                    .on_hover_text(help(HelpKey::MacroAddStepCommit))
                    .clicked()
                {
                    add_clicked = true;
                }
            });
        },
    );

    // ── Row 2: kind-specific picker + Mode/Value (Parameter only) + Delay ──
    // All on a single horizontal line. Picker fns now render inline
    // (their internal `ui.horizontal` wrappers were stripped) so they
    // flow naturally into this row.
    ui.allocate_ui_with_layout(
        egui::vec2(ui.available_width(), 26.0),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.spacing_mut().interact_size.y = 22.0;
            ui.spacing_mut().button_padding = egui::vec2(8.0, 2.0);

            match macros_state.add_step_kind {
                AddStepKindChoice::Parameter => {
                    draw_parameter_wizard(ui, macros_state, state, last_received);
                }
                AddStepKindChoice::FireMacro => {
                    draw_fire_macro_picker(ui, macros_state, macro_id, macro_manager);
                }
                AddStepKindChoice::RecallSnapshot => {
                    draw_snapshot_picker(ui, macros_state, cue_manager);
                }
                AddStepKindChoice::RecallPalette => {
                    draw_palette_picker(ui, macros_state, palette_manager);
                }
                AddStepKindChoice::QLabGoCue => {
                    ui.label("Cue #:");
                    ui.add_sized(
                        [80.0, 22.0],
                        egui::TextEdit::singleline(&mut macros_state.add_step_qlab_cue_number)
                            .hint_text("e.g. 1, 2.5, Q12"),
                    )
                    .on_hover_text(help(HelpKey::MacroQlabCueNumber));
                }
                AddStepKindChoice::GoNextCue
                | AddStepKindChoice::GoPreviousCue
                | AddStepKindChoice::Connect
                | AddStepKindChoice::Disconnect
                | AddStepKindChoice::QLabGo
                | AddStepKindChoice::QLabPanic
                | AddStepKindChoice::QLabStop
                | AddStepKindChoice::QLabPause
                | AddStepKindChoice::QLabResume => {
                    // No additional fields for these kinds.
                }
            }

            // Mode + Value only for Parameter kind.
            if matches!(macros_state.add_step_kind, AddStepKindChoice::Parameter) {
                ui.separator();
                ui.allocate_ui_with_layout(
                    egui::vec2(80.0, 22.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        let mode_combo = egui::ComboBox::from_id_salt("add_mode")
                            .width(80.0)
                            .selected_text(macros_state.add_step_mode.label())
                            .show_ui(ui, |ui| {
                                ui.set_min_width(80.0);
                                ui.set_max_width(80.0);
                                for m in StepModeChoice::ALL {
                                    ui.selectable_value(
                                        &mut macros_state.add_step_mode,
                                        m,
                                        m.label(),
                                    );
                                }
                            });
                        mode_combo
                            .response
                            .on_hover_text(help(HelpKey::MacroStepMode));
                    },
                );
                if matches!(
                    macros_state.add_step_mode,
                    StepModeChoice::Fixed | StepModeChoice::Relative
                ) {
                    ui.label("Value:");
                    ui.add_sized(
                        [60.0, 22.0],
                        egui::TextEdit::singleline(&mut macros_state.add_step_value),
                    )
                    .on_hover_text(help(HelpKey::MacroStepValue));
                }
            }

            ui.separator();
            ui.label("Delay:");
            ui.add_sized(
                [50.0, 22.0],
                egui::TextEdit::singleline(&mut macros_state.add_step_delay),
            )
            .on_hover_text(help(HelpKey::MacroStepDelay));
            ui.label("ms");
        },
    );

    if add_clicked {
        let delay_ms: u32 = macros_state.add_step_delay.parse().unwrap_or(0);

        let Some(kind) = build_step_kind(macros_state, macro_id) else {
            macros_state.status_message = Some(StatusMessage::with_help(
                "Add Step: a required field is missing, or its value can't be read",
                HelpKey::MacroWarnAddStepMissing,
            ));
            return;
        };

        let step = MacroStep { kind, delay_ms };

        let mgr_clone = macro_manager.clone();
        runtime.spawn(async move {
            let mut mgr = mgr_clone.write().await;
            if let Some(m) = mgr.get_macro_mut(&macro_id) {
                m.steps.push(step);
                m.touch();
            }
        });

        // Reset edit buffers so they refresh on next frame
        macros_state.step_mode_edits.clear();
        macros_state.step_value_edits.clear();
        macros_state.step_delay_edits.clear();
    }
}

/// Cascading-dropdown wizard for picking a `Parameter` step's address +
/// mode + value. Channel Type → Channel # → Section → Parameter.
fn draw_parameter_wizard(
    ui: &mut egui::Ui,
    macros_state: &mut MacrosTabState,
    state: &Arc<RwLock<ConsoleState>>,
    last_received: &Arc<RwLock<Option<ParameterAddress>>>,
) {
    // Live-OSC sync — runs before rendering so the dropdowns reflect
    // the latest address in this same frame. Only resyncs when the
    // address changes.
    if macros_state.track_latest_osc {
        if let Ok(latest) = last_received.try_read() {
            if let Some(addr) = latest.as_ref()
                && let Ok(console) = state.try_read()
            {
                let new_address = macros_state.last_synced.as_ref() != Some(addr);
                if new_address {
                    apply_address_to_form(macros_state, addr);
                    macros_state.last_synced = Some(addr.clone());
                }
                // The control may still be moving: follow its value, so that
                // Add Step takes where it stopped. But only while the form is
                // as it was left here, or the operator's own choices in it
                // would be written over.
                let untouched = || {
                    let number = macros_state.add_step_channel_number.parse().unwrap_or(0);
                    macros_state.add_step_mode == StepModeChoice::Fixed
                        && macros_state.add_step_value == macros_state.last_synced_text
                        && macros_state.add_step_parameter_path.as_ref() == Some(&addr.parameter)
                        && macros_state.add_step_channel_type.to_channel_id(number) == addr.channel
                };
                let value = console.get(addr);
                if let Some(value) = value
                    && (new_address
                        || macros_state.last_synced_value.as_ref() != Some(value) && untouched())
                {
                    let text = crate::model::value_text::edit_text(&addr.parameter, value);
                    macros_state.add_step_mode = StepModeChoice::Fixed;
                    macros_state.add_step_value = text.clone();
                    macros_state.last_synced_text = text;
                    macros_state.last_synced_value = Some(value.clone());
                }
            }
        }
    }

    let config = state
        .try_read()
        .map(|s| s.config.clone())
        .unwrap_or_default();

    // Render cascaded items inline into the caller's row — the parent
    // sets up the row's height and spacing, and the rest of the Add
    // Step row (Mode / Value / Delay) follows on the same horizontal
    // line.
    const W_H: f32 = 22.0;

    // Channel type
    ui.allocate_ui_with_layout(
        egui::vec2(70.0, W_H),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            let ct_combo = egui::ComboBox::from_id_salt("add_ch_type")
                .width(70.0)
                .selected_text(macros_state.add_step_channel_type.label())
                .show_ui(ui, |ui| {
                    ui.set_min_width(70.0);
                    ui.set_max_width(70.0);
                    for ch in ChannelTypeChoice::ALL {
                        if ui
                            .selectable_value(
                                &mut macros_state.add_step_channel_type,
                                ch,
                                ch.label(),
                            )
                            .changed()
                        {
                            macros_state.add_step_section = None;
                            macros_state.add_step_parameter_path = None;
                        }
                    }
                });
            ct_combo
                .response
                .on_hover_text(help(HelpKey::MacroWizardChannelType));
        },
    );

    // Channel number
    ui.add_sized(
        [40.0, W_H],
        egui::TextEdit::singleline(&mut macros_state.add_step_channel_number),
    )
    .on_hover_text(help(HelpKey::MacroWizardChannelNumber));

    // Section
    let ch_num: u16 = macros_state
        .add_step_channel_number
        .parse()
        .unwrap_or(1)
        .max(1);
    let channel = macros_state.add_step_channel_type.to_channel_id(ch_num);
    let sections = ParameterSection::applicable_to(&channel);
    if let Some(sec) = &macros_state.add_step_section {
        if !sections.contains(sec) {
            macros_state.add_step_section = None;
            macros_state.add_step_parameter_path = None;
        }
    }
    if macros_state.add_step_section.is_none() {
        macros_state.add_step_section = sections.first().cloned();
    }
    let section_label = macros_state
        .add_step_section
        .as_ref()
        .map(|s| s.to_string())
        .unwrap_or_else(|| "—".into());
    ui.allocate_ui_with_layout(
        egui::vec2(140.0, W_H),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            let section_combo = egui::ComboBox::from_id_salt("add_section")
                .width(140.0)
                .selected_text(section_label)
                .show_ui(ui, |ui| {
                    ui.set_min_width(140.0);
                    ui.set_max_width(140.0);
                    for sec in &sections {
                        let label = sec.to_string();
                        let mut tmp = macros_state.add_step_section.clone();
                        if ui
                            .selectable_value(&mut tmp, Some(sec.clone()), label)
                            .changed()
                        {
                            macros_state.add_step_section = tmp;
                            macros_state.add_step_parameter_path = None;
                        }
                    }
                });
            section_combo
                .response
                .on_hover_text(help(HelpKey::MacroWizardSection));
        },
    );

    // Parameter (within section)
    let paths = match &macros_state.add_step_section {
        Some(sec) => sec.paths_for(&channel, &config),
        None => Vec::new(),
    };
    if let Some(p) = &macros_state.add_step_parameter_path {
        if !paths.contains(p) {
            macros_state.add_step_parameter_path = None;
        }
    }
    if macros_state.add_step_parameter_path.is_none() {
        macros_state.add_step_parameter_path = paths.first().cloned();
    }
    let path_label = macros_state
        .add_step_parameter_path
        .as_ref()
        .map(|p| p.label_with_config(&config))
        .unwrap_or_else(|| "—".into());
    ui.allocate_ui_with_layout(
        egui::vec2(220.0, W_H),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            let param_combo = egui::ComboBox::from_id_salt("add_param")
                .width(220.0)
                .selected_text(path_label)
                .show_ui(ui, |ui| {
                    ui.set_min_width(220.0);
                    ui.set_max_width(220.0);
                    for p in &paths {
                        let label = p.label_with_config(&config);
                        let mut tmp = macros_state.add_step_parameter_path.clone();
                        ui.selectable_value(&mut tmp, Some(p.clone()), label);
                        if tmp != macros_state.add_step_parameter_path {
                            macros_state.add_step_parameter_path = tmp;
                        }
                    }
                });
            param_combo
                .response
                .on_hover_text(help(HelpKey::MacroWizardParameter));
        },
    );
}

/// Mirror an inbound parameter address into the Add Step form's
/// channel / section / path selectors.
fn apply_address_to_form(macros_state: &mut MacrosTabState, addr: &ParameterAddress) {
    let (ch_choice, num) = ChannelTypeChoice::from_channel_id(&addr.channel);
    macros_state.add_step_channel_type = ch_choice;
    macros_state.add_step_channel_number = num.to_string();
    macros_state.add_step_section = Some(addr.parameter.section());
    macros_state.add_step_parameter_path = Some(addr.parameter.clone());
}

fn draw_fire_macro_picker(
    ui: &mut egui::Ui,
    macros_state: &mut MacrosTabState,
    current_macro_id: Uuid,
    macro_manager: &Arc<RwLock<MacroManager>>,
) {
    let macros: Vec<(Uuid, String)> = macro_manager
        .try_read()
        .map(|mgr| {
            mgr.sorted_macros()
                .iter()
                .filter(|m| m.id != current_macro_id)
                .map(|m| (m.id, m.name.clone()))
                .collect()
        })
        .unwrap_or_default();

    let selected_label = macros_state
        .add_step_target_macro
        .and_then(|id| {
            macros
                .iter()
                .find(|(mid, _)| *mid == id)
                .map(|(_, n)| n.clone())
        })
        .unwrap_or_else(|| "— select macro —".into());

    ui.label("Macro:");
    ui.allocate_ui_with_layout(
        egui::vec2(220.0, 22.0),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            let macro_combo = egui::ComboBox::from_id_salt("add_step_target_macro")
                .width(220.0)
                .selected_text(selected_label)
                .show_ui(ui, |ui| {
                    ui.set_min_width(220.0);
                    ui.set_max_width(220.0);
                    for (id, name) in &macros {
                        ui.selectable_value(
                            &mut macros_state.add_step_target_macro,
                            Some(*id),
                            name,
                        );
                    }
                });
            macro_combo
                .response
                .on_hover_text(help(HelpKey::MacroTargetMacro));
        },
    );
}

fn draw_snapshot_picker(
    ui: &mut egui::Ui,
    macros_state: &mut MacrosTabState,
    cue_manager: &Arc<RwLock<CueManager>>,
) {
    let mut snapshots: Vec<(Uuid, String)> = cue_manager
        .try_read()
        .map(|mgr| {
            mgr.snapshots
                .values()
                .map(|s| (s.id, s.name.clone()))
                .collect()
        })
        .unwrap_or_default();
    snapshots.sort_by(|a, b| a.1.cmp(&b.1));

    let selected_label: String = macros_state
        .add_step_target_snapshot
        .and_then(|id| {
            snapshots
                .iter()
                .find(|(sid, _)| *sid == id)
                .map(|(_, n)| n.clone())
        })
        .unwrap_or_else(|| "— select snapshot —".into());

    ui.label("Snapshot:");
    ui.allocate_ui_with_layout(
        egui::vec2(220.0, 22.0),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            let snapshot_combo = egui::ComboBox::from_id_salt("add_step_target_snapshot")
                .width(220.0)
                .selected_text(selected_label)
                .show_ui(ui, |ui| {
                    ui.set_min_width(220.0);
                    ui.set_max_width(220.0);
                    for (id, name) in &snapshots {
                        ui.selectable_value(
                            &mut macros_state.add_step_target_snapshot,
                            Some(*id),
                            name,
                        );
                    }
                });
            snapshot_combo
                .response
                .on_hover_text(help(HelpKey::MacroTargetSnapshot));
        },
    );
}

fn draw_palette_picker(
    ui: &mut egui::Ui,
    macros_state: &mut MacrosTabState,
    palette_manager: &Arc<RwLock<PaletteManager>>,
) {
    let mut palettes: Vec<(Uuid, String)> = palette_manager
        .try_read()
        .map(|mgr| {
            mgr.palettes
                .values()
                .map(|p| (p.id, p.name.clone()))
                .collect()
        })
        .unwrap_or_default();
    palettes.sort_by(|a, b| a.1.cmp(&b.1));

    let selected_label: String = macros_state
        .add_step_target_palette
        .and_then(|id| {
            palettes
                .iter()
                .find(|(pid, _)| *pid == id)
                .map(|(_, n)| n.clone())
        })
        .unwrap_or_else(|| "— select palette —".into());

    ui.label("Palette:");
    ui.allocate_ui_with_layout(
        egui::vec2(220.0, 22.0),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            let palette_combo = egui::ComboBox::from_id_salt("add_step_target_palette")
                .width(220.0)
                .selected_text(selected_label)
                .show_ui(ui, |ui| {
                    ui.set_min_width(220.0);
                    ui.set_max_width(220.0);
                    for (id, name) in &palettes {
                        ui.selectable_value(
                            &mut macros_state.add_step_target_palette,
                            Some(*id),
                            name,
                        );
                    }
                });
            palette_combo
                .response
                .on_hover_text(help(HelpKey::MacroTargetPalette));
        },
    );
    ui.label("Target channel:");
    ui.allocate_ui_with_layout(
        egui::vec2(70.0, 22.0),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            let palette_ct_combo = egui::ComboBox::from_id_salt("add_step_palette_ch_type")
                .width(70.0)
                .selected_text(macros_state.add_step_palette_channel_type.label())
                .show_ui(ui, |ui| {
                    ui.set_min_width(70.0);
                    ui.set_max_width(70.0);
                    for ch in ChannelTypeChoice::ALL {
                        ui.selectable_value(
                            &mut macros_state.add_step_palette_channel_type,
                            ch,
                            ch.label(),
                        );
                    }
                });
            palette_ct_combo
                .response
                .on_hover_text(help(HelpKey::MacroPaletteChannelType));
        },
    );
    ui.add_sized(
        [40.0, 22.0],
        egui::TextEdit::singleline(&mut macros_state.add_step_palette_channel_number),
    )
    .on_hover_text(help(HelpKey::MacroPaletteChannelNumber));
}

/// Build a `MacroStepKind` from the current Add Step form state.
/// Returns `None` if a required field for the chosen kind is missing
/// (e.g. no target snapshot selected).
fn build_step_kind(
    macros_state: &MacrosTabState,
    _current_macro_id: Uuid,
) -> Option<MacroStepKind> {
    match macros_state.add_step_kind {
        AddStepKindChoice::Parameter => {
            let ch_num: u16 = macros_state
                .add_step_channel_number
                .parse()
                .unwrap_or(1)
                .max(1);
            let channel = macros_state.add_step_channel_type.to_channel_id(ch_num);
            let parameter = macros_state.add_step_parameter_path.clone()?;
            let mode = typed_mode(
                &parameter,
                macros_state.add_step_mode,
                &macros_state.add_step_value,
                macros_state.s_series,
            )?;
            Some(MacroStepKind::Parameter {
                address: ParameterAddress { channel, parameter },
                mode,
            })
        }
        AddStepKindChoice::GoNextCue => Some(MacroStepKind::GoNextCue),
        AddStepKindChoice::GoPreviousCue => Some(MacroStepKind::GoPreviousCue),
        AddStepKindChoice::Connect => Some(MacroStepKind::Connect),
        AddStepKindChoice::Disconnect => Some(MacroStepKind::Disconnect),
        AddStepKindChoice::QLabGo => Some(MacroStepKind::QLabGo),
        AddStepKindChoice::QLabGoCue => {
            let cue_number = macros_state.add_step_qlab_cue_number.trim().to_string();
            if cue_number.is_empty() {
                return None;
            }
            Some(MacroStepKind::QLabGoCue { cue_number })
        }
        AddStepKindChoice::QLabPanic => Some(MacroStepKind::QLabPanic),
        AddStepKindChoice::QLabStop => Some(MacroStepKind::QLabStop),
        AddStepKindChoice::QLabPause => Some(MacroStepKind::QLabPause),
        AddStepKindChoice::QLabResume => Some(MacroStepKind::QLabResume),
        AddStepKindChoice::FireMacro => macros_state
            .add_step_target_macro
            .map(|id| MacroStepKind::FireMacro { id }),
        AddStepKindChoice::RecallSnapshot => macros_state
            .add_step_target_snapshot
            .map(|id| MacroStepKind::RecallSnapshot { id }),
        AddStepKindChoice::RecallPalette => {
            let id = macros_state.add_step_target_palette?;
            let ch_num: u16 = macros_state
                .add_step_palette_channel_number
                .parse()
                .unwrap_or(1)
                .max(1);
            let channel = macros_state
                .add_step_palette_channel_type
                .to_channel_id(ch_num);
            Some(MacroStepKind::RecallPalette { id, channel })
        }
    }
}

/// Actions deferred from the step editor to avoid borrow conflicts.
enum StepAction {
    MoveUp(usize),
    MoveDown(usize),
    /// Drag-to-reorder: take the step at `from` and re-insert it at
    /// `to` (after removal). `from == to` is a no-op.
    Reorder {
        from: usize,
        to: usize,
    },
    Delete(usize),
    SetMode(usize, MacroStepMode),
    UpdateDelay(usize),
    /// Keep only the step at this index; remove every other step targeting
    /// the same `(channel, parameter)` address.
    KeepOnly(usize),
    /// Multi-select batch: zero out the delay on every listed index.
    BatchResetDelays(Vec<usize>),
    /// Multi-select batch: delete every listed index.
    BatchDelete(Vec<usize>),
    /// Multi-select batch: run KeepOnly on each listed index.
    BatchKeepOnly(Vec<usize>),
}

fn apply_step_action(
    action: StepAction,
    macro_id: Uuid,
    macros_state: &mut MacrosTabState,
    macro_manager: &Arc<RwLock<MacroManager>>,
    runtime: &tokio::runtime::Handle,
) {
    // The selection is by position: once steps move, a batch action would hit
    // others than the ones picked.
    if !matches!(
        action,
        StepAction::SetMode(..) | StepAction::UpdateDelay(_) | StepAction::BatchResetDelays(_)
    ) {
        macros_state.clear_step_selection();
    }
    match action {
        StepAction::MoveUp(i) => {
            let mgr_clone = macro_manager.clone();
            runtime.spawn(async move {
                let mut mgr = mgr_clone.write().await;
                if let Some(m) = mgr.get_macro_mut(&macro_id) {
                    if i > 0 && i < m.steps.len() {
                        m.steps.swap(i, i - 1);
                        m.touch();
                    }
                }
            });
            // Swap edit buffers too
            if i > 0 && i < macros_state.step_mode_edits.len() {
                macros_state.step_mode_edits.swap(i, i - 1);
                macros_state.step_value_edits.swap(i, i - 1);
                macros_state.step_delay_edits.swap(i, i - 1);
            }
        }
        StepAction::MoveDown(i) => {
            let mgr_clone = macro_manager.clone();
            runtime.spawn(async move {
                let mut mgr = mgr_clone.write().await;
                if let Some(m) = mgr.get_macro_mut(&macro_id) {
                    if i + 1 < m.steps.len() {
                        m.steps.swap(i, i + 1);
                        m.touch();
                    }
                }
            });
            if i + 1 < macros_state.step_mode_edits.len() {
                macros_state.step_mode_edits.swap(i, i + 1);
                macros_state.step_value_edits.swap(i, i + 1);
                macros_state.step_delay_edits.swap(i, i + 1);
            }
        }
        StepAction::Reorder { from, to } => {
            if from != to {
                let mgr_clone = macro_manager.clone();
                runtime.spawn(async move {
                    let mut mgr = mgr_clone.write().await;
                    if let Some(m) = mgr.get_macro_mut(&macro_id) {
                        if from < m.steps.len() && to < m.steps.len() {
                            let item = m.steps.remove(from);
                            m.steps.insert(to, item);
                            m.touch();
                        }
                    }
                });
                // Mirror the reorder onto the edit buffers so the UI
                // doesn't flash a stale value/mode/delay on the next
                // frame before the manager write lands.
                let len = macros_state.step_mode_edits.len();
                if from < len && to < len {
                    let m = macros_state.step_mode_edits.remove(from);
                    macros_state.step_mode_edits.insert(to, m);
                    let v = macros_state.step_value_edits.remove(from);
                    macros_state.step_value_edits.insert(to, v);
                    let d = macros_state.step_delay_edits.remove(from);
                    macros_state.step_delay_edits.insert(to, d);
                }
            }
        }
        StepAction::Delete(i) => {
            let mgr_clone = macro_manager.clone();
            runtime.spawn(async move {
                let mut mgr = mgr_clone.write().await;
                if let Some(m) = mgr.get_macro_mut(&macro_id) {
                    if i < m.steps.len() {
                        m.steps.remove(i);
                        m.touch();
                    }
                }
            });
            // Clear edit buffers to force refresh
            macros_state.step_mode_edits.clear();
            macros_state.step_value_edits.clear();
            macros_state.step_delay_edits.clear();
        }
        StepAction::SetMode(i, new_mode) => {
            macros_state.pending_step = None;
            let mgr_clone = macro_manager.clone();
            runtime.spawn(async move {
                let mut mgr = mgr_clone.write().await;
                set_step_mode(&mut mgr, &macro_id, i, new_mode);
            });
        }
        StepAction::UpdateDelay(i) => {
            let delay_str = macros_state.step_delay_edits[i].clone();
            let mgr_clone = macro_manager.clone();
            runtime.spawn(async move {
                let mut mgr = mgr_clone.write().await;
                if let Some(m) = mgr.get_macro_mut(&macro_id) {
                    if let Some(step) = m.steps.get_mut(i) {
                        step.delay_ms = delay_str.parse().unwrap_or(step.delay_ms);
                        m.touch();
                    }
                }
            });
        }
        StepAction::KeepOnly(i) => {
            let mgr_clone = macro_manager.clone();
            runtime.spawn(async move {
                let mut mgr = mgr_clone.write().await;
                if let Some(m) = mgr.get_macro_mut(&macro_id) {
                    if let Some((_new_idx, removed)) = m.keep_only_step(i) {
                        info!(
                            macro_id = %macro_id,
                            removed,
                            "Macro: kept step #{i}, removed {removed} duplicates",
                        );
                    }
                }
            });
            // Invalidate the edit buffers so they rebuild from the new step list.
            macros_state.step_mode_edits.clear();
            macros_state.step_value_edits.clear();
            macros_state.step_delay_edits.clear();
        }
        StepAction::BatchResetDelays(mut indices) => {
            indices.sort_unstable();
            indices.dedup();
            // Mirror the change onto the edit buffers immediately so
            // the UI doesn't flash the previous values for a frame.
            for &i in &indices {
                if let Some(buf) = macros_state.step_delay_edits.get_mut(i) {
                    *buf = "0".into();
                }
            }
            let mgr_clone = macro_manager.clone();
            runtime.spawn(async move {
                let mut mgr = mgr_clone.write().await;
                if let Some(m) = mgr.get_macro_mut(&macro_id) {
                    for i in indices {
                        if let Some(step) = m.steps.get_mut(i) {
                            step.delay_ms = 0;
                        }
                    }
                    m.touch();
                }
            });
        }
        StepAction::BatchDelete(mut indices) => {
            // Sort descending so removals don't shift later indices.
            indices.sort_unstable_by(|a, b| b.cmp(a));
            indices.dedup();
            let mgr_clone = macro_manager.clone();
            runtime.spawn(async move {
                let mut mgr = mgr_clone.write().await;
                if let Some(m) = mgr.get_macro_mut(&macro_id) {
                    for i in indices {
                        if i < m.steps.len() {
                            m.steps.remove(i);
                        }
                    }
                    m.touch();
                }
            });
            macros_state.step_mode_edits.clear();
            macros_state.step_value_edits.clear();
            macros_state.step_delay_edits.clear();
            macros_state.step_selection.clear();
        }
        StepAction::BatchKeepOnly(mut indices) => {
            // Each KeepOnly may shift earlier indices, so process the
            // selected steps in descending order — removals always
            // happen at indices > the next one we touch.
            indices.sort_unstable_by(|a, b| b.cmp(a));
            indices.dedup();
            let mgr_clone = macro_manager.clone();
            runtime.spawn(async move {
                let mut mgr = mgr_clone.write().await;
                if let Some(m) = mgr.get_macro_mut(&macro_id) {
                    let mut total_removed = 0usize;
                    for i in indices {
                        if let Some((_new_idx, removed)) = m.keep_only_step(i) {
                            total_removed += removed;
                        }
                    }
                    if total_removed > 0 {
                        info!(
                            macro_id = %macro_id,
                            removed = total_removed,
                            "Macro: batch keep removed {total_removed} duplicates",
                        );
                    }
                }
            });
            macros_state.step_mode_edits.clear();
            macros_state.step_value_edits.clear();
            macros_state.step_delay_edits.clear();
            macros_state.step_selection.clear();
        }
    }
}

/// Fire a macro by ID — used from the Macros tab Run button.
pub fn fire_macro_by_id(
    id: Uuid,
    macro_manager: &Arc<RwLock<MacroManager>>,
    macro_engine: &Option<Arc<MacroEngine>>,
    runtime: &tokio::runtime::Handle,
    ui_tx: &std::sync::mpsc::Sender<UiEvent>,
) {
    let Some(engine) = macro_engine.clone() else {
        tracing::error!(macro_id = %id, "Macro Run clicked but macro_engine is None");
        let _ = ui_tx.send(UiEvent::MacroExecutionFailed(
            "macro engine not initialised — reconnect to console".into(),
        ));
        return;
    };
    let mgr_clone = macro_manager.clone();
    let tx = ui_tx.clone();

    runtime.spawn(async move {
        let mgr = mgr_clone.read().await;
        let Some(macro_def) = mgr.get_macro(&id).cloned() else {
            let _ = tx.send(UiEvent::MacroExecutionFailed(
                "macro no longer exists".into(),
            ));
            return;
        };
        drop(mgr);

        let result = engine.execute(&macro_def).await;
        info!(
            name = %result.macro_name,
            executed = result.steps_executed,
            skipped = result.steps_skipped,
            "Macro executed from UI"
        );
        let _ = tx.send(UiEvent::MacroExecuted {
            name: result.macro_name,
            steps_executed: result.steps_executed,
            steps_skipped: result.steps_skipped,
        });
    });
}

/// Compact human-readable label for a non-Parameter macro step kind.
/// Used by the steps list to render app-action rows. Parameter steps
/// have their own dedicated rendering path that shows the address +
/// mode + value. Under Go.dot the cue steps are named by the Go.dot verb
/// they are sent as (`godot_cue_builder::macro_step_messages`).
fn describe_step_kind(kind: &MacroStepKind, system: CueingSystem) -> String {
    if system == CueingSystem::GoDot {
        match kind {
            MacroStepKind::QLabGo => return "Go.dot: GO".into(),
            MacroStepKind::QLabGoCue { cue_number } => {
                return format!("Go.dot: GO cue {cue_number}");
            }
            MacroStepKind::QLabStop => return "Go.dot: Esc".into(),
            MacroStepKind::QLabPanic => return "Go.dot: double Esc".into(),
            MacroStepKind::QLabPause => return "QLab Pause (not sent to Go.dot)".into(),
            MacroStepKind::QLabResume => return "QLab Resume (not sent to Go.dot)".into(),
            _ => {}
        }
    }
    match kind {
        MacroStepKind::Parameter { .. } => "Parameter".into(),
        MacroStepKind::GoNextCue => "Go (next cue)".into(),
        MacroStepKind::GoPreviousCue => "Go Back (previous cue)".into(),
        MacroStepKind::Connect => "Connect to console".into(),
        MacroStepKind::Disconnect => "Disconnect from console".into(),
        MacroStepKind::FireMacro { id } => format!("Run Macro {id}"),
        MacroStepKind::RecallSnapshot { id } => format!("Recall Snapshot {id}"),
        MacroStepKind::RecallPalette { id, channel } => {
            format!("Recall Palette {id} on {channel}")
        }
        MacroStepKind::QLabGo => "QLab Go".into(),
        MacroStepKind::QLabGoCue { cue_number } => format!("QLab Go Cue #{cue_number}"),
        MacroStepKind::QLabPanic => "QLab Panic".into(),
        MacroStepKind::QLabStop => "QLab Stop".into(),
        MacroStepKind::QLabPause => "QLab Pause".into(),
        MacroStepKind::QLabResume => "QLab Resume".into(),
    }
}

/// Extract the value string from a MacroStepMode.
fn mode_value_string(address: &ParameterAddress, mode: &MacroStepMode) -> String {
    use crate::model::value_text::{coerce_kind, edit_text};
    let path = &address.parameter;
    match mode {
        MacroStepMode::Toggle => String::new(),
        MacroStepMode::Fixed(v) => edit_text(path, &coerce_kind(path, v).unwrap_or(v.clone())),
        // With its unit, but a distance has no "-inf" or "C".
        MacroStepMode::Relative(offset) => match path.entry_hint(ValueKind::Float) {
            hint if hint.starts_with("ms") => edit_text(path, &ParameterValue::Float(*offset)),
            _ => format!("{offset}"),
        },
    }
}

// ═══ Stream Deck UI ════════════════════════════════════════════════
//
// The Stream Deck UI lives in a floating `egui::Window` rather than
// inline in the left column for two reasons:
//   1. Some devices (XL: 4×8) have button grids that are wider than
//      the 350 px left column will ever be — even at MK1 sizes a long
//      macro list pushed the section off-screen.
//   2. The popup floats over the rest of the tab so the operator can
//      drag it around and dismiss it without losing context.

/// Compact launcher button in the left column: opens / closes the
/// floating Stream Deck panel. Shows a tiny status dot so connection
/// state is visible at a glance even with the panel closed.
fn draw_streamdeck_launcher(
    ui: &mut egui::Ui,
    macros_state: &mut MacrosTabState,
    engine: &Arc<crate::console::streamdeck_engine::StreamDeckEngine>,
    config: &Arc<RwLock<crate::model::streamdeck::StreamDeckConfig>>,
    runtime: &tokio::runtime::Handle,
) {
    let cfg_snapshot = config
        .try_read()
        .ok()
        .map(|c| c.clone())
        .unwrap_or_default();
    let connected = engine.is_connected();
    let dot_color = if connected {
        theme::COLOR_CONNECTED
    } else if cfg_snapshot.enabled {
        theme::COLOR_CONNECTING
    } else {
        theme::TEXT_DISABLED
    };

    // Card heading: title text + right-aligned status dot, then a
    // separator line below — mirrors `theme::section_heading`'s look
    // but inlines the dot so the separator paints across the full row
    // (a plain `section_heading` inside a `ui.horizontal` runs the
    // separator next to the title on the same row instead).
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new("Stream Deck")
                .size(theme::FONT_SIZE_SECTION)
                .strong()
                .color(theme::label_color()),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            theme::status_dot(ui, dot_color);
        });
    });
    ui.add_space(2.0);
    let sep_w = ui.available_width();
    let (sep_rect, _) = ui.allocate_exact_size(egui::Vec2::new(sep_w, 1.0), egui::Sense::hover());
    ui.painter()
        .rect_filled(sep_rect, 0.0, theme::border_subtle());
    ui.add_space(6.0);

    // ── State toggle + Setup… on a single row ──
    // Label is the current STATE ("ON" / "OFF") and colour matches
    // it — like a physical rocker. "Enable" / "Disable" labels read
    // ambiguously (does it describe state or action?); ON / OFF is
    // unambiguous and pairs with the colour at a glance.
    let toggle_label = if cfg_snapshot.enabled { "ON" } else { "OFF" };
    let toggle_color = if cfg_snapshot.enabled {
        theme::ACCENT_GREEN
    } else {
        theme::ACCENT_RED
    };
    // Wide enough that the longer label ("Setup…") fits inside the forced
    // width in the light theme's heavier font, so both buttons render at the
    // same size instead of one growing past it.
    const BTN_W: f32 = 80.0;
    const BTN_H: f32 = 32.0;
    ui.horizontal(|ui| {
        // Small vertical padding so the forced BTN_H wins for the heavier
        // font too (text + 2·padding stays under BTN_H); both buttons then
        // render at exactly BTN_W × BTN_H and line up.
        ui.spacing_mut().button_padding = egui::Vec2::new(8.0, 2.0);
        let toggle_resp = ui
            .add_sized(
                [BTN_W, BTN_H],
                theme::action_button(toggle_label, toggle_color, egui::Vec2::new(BTN_W, BTN_H)),
            )
            .on_hover_text(if cfg_snapshot.enabled {
                help(HelpKey::StreamDeckDisable)
            } else {
                help(HelpKey::StreamDeckEnable)
            });
        if toggle_resp.clicked() {
            let new_enabled = !cfg_snapshot.enabled;
            let cfg = config.clone();
            runtime.spawn(async move {
                cfg.write().await.enabled = new_enabled;
            });
            if new_enabled {
                if let Some(serial) = cfg_snapshot.device_serial.clone() {
                    let available = engine.available_devices();
                    if available.iter().any(|d| d.serial == serial) {
                        engine.connect(serial);
                    }
                }
            } else {
                engine.disconnect();
            }
        }
        if ui
            .add_sized(
                [BTN_W, BTN_H],
                theme::action_button(
                    "Setup…",
                    theme::btn_neutral(),
                    egui::Vec2::new(BTN_W, BTN_H),
                ),
            )
            .on_hover_text(help(HelpKey::StreamDeckOpenPanel))
            .clicked()
        {
            macros_state.streamdeck_popup_open = !macros_state.streamdeck_popup_open;
            if macros_state.streamdeck_popup_open {
                // Opening SD setup takes the right column from the
                // step editor; clear macro selection so the two
                // never compete.
                macros_state.selected_macro_id = None;
            } else {
                macros_state.selected_streamdeck_button = None;
            }
        }
    });
}

/// Body of the Stream Deck setup panel. Rendered in the right
/// column of the Macros tab when `streamdeck_popup_open` is true,
/// taking over from the macro step editor (mutually exclusive).
fn draw_streamdeck_panel(
    ui: &mut egui::Ui,
    macros_state: &mut MacrosTabState,
    engine: &Arc<crate::console::streamdeck_engine::StreamDeckEngine>,
    config: &Arc<RwLock<crate::model::streamdeck::StreamDeckConfig>>,
    macro_manager: &Arc<RwLock<MacroManager>>,
    runtime: &tokio::runtime::Handle,
) {
    // Read a snapshot of the config + connected device. `try_read`
    // keeps the UI responsive even when the engine is mid-write.
    let cfg_snapshot = config
        .try_read()
        .ok()
        .map(|c| c.clone())
        .unwrap_or_default();
    let connected = engine.connected_device();
    let available = engine.available_devices();
    let enabled = cfg_snapshot.enabled;

    // The Enable / Disable toggle lives in the Stream Deck card on
    // the Macros tab itself — not duplicated here. This panel is
    // strictly for device selection + per-button editing.

    // ── Unified device combo: connected/available devices on top,
    // separator, offline templates below. Selecting a real device
    // saves the serial and (when enabled) connects; selecting a
    // template forces template mode for offline editing without
    // touching the configured serial — so the auto-reconnect still
    // works when the device is plugged back in.
    use elgato_streamdeck::info::Kind as SdKind;

    let template_kinds: [SdKind; 7] = [
        SdKind::Original,
        SdKind::Mini,
        SdKind::Mk2,
        SdKind::Xl,
        SdKind::Plus,
        SdKind::Pedal,
        SdKind::Neo,
    ];

    let saved_serial_kind: Option<SdKind> = cfg_snapshot
        .device_serial
        .as_deref()
        .and_then(|s| available.iter().find(|d| d.serial == s).map(|d| d.kind));

    // Editing layout precedence: connected > explicit template >
    // saved serial's kind (when available) > virtual_kind fallback.
    let kind = if let Some(c) = &connected {
        c.kind
    } else if let Some(k) = macros_state.streamdeck_explicit_template {
        k
    } else if let Some(k) = saved_serial_kind {
        k
    } else {
        macros_state.streamdeck_virtual_kind
    };

    let selected_label: String = if let Some(c) = &connected {
        c.label.clone()
    } else if let Some(k) = macros_state.streamdeck_explicit_template {
        format!("Template: {}", virtual_kind_label(k))
    } else if let Some(s) = cfg_snapshot.device_serial.as_deref() {
        available
            .iter()
            .find(|d| d.serial == s)
            .map(|d| format!("{} (not connected)", d.label))
            .unwrap_or_else(|| format!("{s} (unplugged)"))
    } else if available.is_empty() {
        "No device detected".into()
    } else {
        "Select device…".into()
    };

    ui.horizontal(|ui| {
        theme::row_label(ui, "Device:", theme::label_color());
        theme::row_combo(ui, 0, |ui| {
            let device_combo = egui::ComboBox::from_id_salt("streamdeck_device")
                .width(260.0)
                .selected_text(selected_label)
                .show_ui(ui, |ui| {
                    ui.label(
                        egui::RichText::new("Connected / Available")
                            .small()
                            .color(theme::label_weak()),
                    );
                    if available.is_empty() {
                        ui.label(
                            egui::RichText::new("(none — plug one in)")
                                .small()
                                .color(theme::label_weak()),
                        );
                    }
                    for dev in &available {
                        let is_selected = connected.is_none()
                            && macros_state.streamdeck_explicit_template.is_none()
                            && cfg_snapshot.device_serial.as_deref() == Some(dev.serial.as_str())
                            || connected
                                .as_ref()
                                .map(|c| c.serial == dev.serial)
                                .unwrap_or(false);
                        let suffix = if connected
                            .as_ref()
                            .map(|c| c.serial == dev.serial)
                            .unwrap_or(false)
                        {
                            "  ● connected"
                        } else {
                            ""
                        };
                        let label = format!("{}  ({}){suffix}", dev.label, dev.serial);
                        if ui.selectable_label(is_selected, label).clicked() {
                            let serial = dev.serial.clone();
                            let cfg = config.clone();
                            let s = serial.clone();
                            runtime.spawn(async move {
                                cfg.write().await.device_serial = Some(s);
                            });
                            macros_state.streamdeck_explicit_template = None;
                            if enabled {
                                engine.connect(serial);
                            }
                        }
                    }

                    ui.separator();
                    ui.label(
                        egui::RichText::new("Templates (offline editing)")
                            .small()
                            .color(theme::label_weak()),
                    );
                    for k in template_kinds {
                        let is_selected = connected.is_none()
                            && macros_state.streamdeck_explicit_template == Some(k);
                        let label = format!("Template: {}", virtual_kind_label(k));
                        if ui.selectable_label(is_selected, label).clicked() {
                            macros_state.streamdeck_explicit_template = Some(k);
                            macros_state.streamdeck_virtual_kind = k;
                            // If a real device is currently connected,
                            // disconnect so the template view actually
                            // takes effect. The deck stays off until it is
                            // picked in this list again (the status line
                            // says so): a disconnect is not retried. The
                            // configured `device_serial` is kept.
                            if connected.is_some() {
                                engine.disconnect();
                            }
                        }
                    }
                });
            device_combo
                .response
                .on_hover_text(help(HelpKey::StreamDeckDevice));
        });
    });

    ui.add_space(4.0);

    // ── Status line ──
    let status = match (&connected, enabled) {
        (Some(c), _) => format!("Connected: {}", c.label),
        (None, true) if macros_state.streamdeck_explicit_template.is_some() => {
            "Template view — pick the deck in the list to reconnect.".into()
        }
        (None, true) => "Disconnected — editing offline.".into(),
        (None, false) => "OFF — editing offline.".into(),
    };
    ui.colored_label(
        if connected.is_some() {
            theme::COLOR_CONNECTED
        } else {
            theme::label_weak()
        },
        status,
    );

    // ── Button grid + Add-step panel side-by-side ──
    ui.add_space(8.0);
    let cols_f = kind.column_count().max(1) as f32;
    let rows = kind.row_count().max(1) as usize;
    let key_count = kind.key_count();
    let spacing = 4.0_f32;
    // Match the device's actual LCD pixel size (72 px on MK1) — no
    // point rendering bigger than the real button on screen.
    let cell_w = 72.0_f32;
    let cell_h = cell_w;
    let grid_w = cols_f * cell_w + (cols_f - 1.0) * spacing;

    let macro_names: std::collections::HashMap<Uuid, String> = macro_manager
        .try_read()
        .map(|mgr| {
            mgr.macros
                .iter()
                .map(|(id, m)| (*id, m.name.clone()))
                .collect()
        })
        .unwrap_or_default();
    let sorted_macros: Vec<(Uuid, String)> = {
        let mut v: Vec<_> = macro_names
            .iter()
            .map(|(id, name)| (*id, name.clone()))
            .collect();
        v.sort_by_key(|a| a.1.to_lowercase());
        v
    };

    let mut clicked_idx: Option<usize> = None;
    let selected = macros_state.selected_streamdeck_button;
    let buttons = cfg_snapshot.buttons.clone();
    ui.horizontal_top(|ui| {
        // Left: button grid
        ui.allocate_ui(egui::Vec2::new(grid_w, 0.0), |ui| {
            ui.vertical(|ui| {
                for r in 0..rows {
                    ui.horizontal(|ui| {
                        for col in 0..(cols_f as usize) {
                            let idx = r * cols_f as usize + col;
                            if idx >= key_count as usize {
                                break;
                            }
                            let next = buttons.get(idx).and_then(|b| b.next_step());
                            let label = next
                                .map(|s| {
                                    macro_names
                                        .get(&s.macro_id)
                                        .cloned()
                                        .unwrap_or_else(|| "(deleted)".into())
                                })
                                .unwrap_or_else(|| "—".into());
                            let step_color = next
                                .map(|s| s.color)
                                .unwrap_or(crate::model::streamdeck::StepColor::BLACK);
                            let has_step = next.is_some();
                            let is_selected = selected == Some(idx);
                            // Empty cell → keep the existing UI tone so
                            // it reads as a placeholder. A populated
                            // cell uses the step's chosen LCD color, so
                            // the on-screen grid mirrors what shows on
                            // the deck. Selection adds a blue stroke
                            // ring so the active cell still pops.
                            let fill = if has_step {
                                step_color_to_color32(step_color)
                            } else if is_selected {
                                theme::ACCENT_BLUE
                            } else {
                                theme::btn_neutral()
                            };
                            let stroke_color = if is_selected {
                                theme::ACCENT_BLUE
                            } else {
                                theme::border_subtle()
                            };
                            let text_color = if has_step {
                                let t = step_color.contrast_text();
                                egui::Color32::from_rgb(t.r, t.g, t.b)
                            } else {
                                theme::on_fill_text(fill)
                            };
                            let btn = egui::Button::new(
                                egui::RichText::new(label).color(text_color).small(),
                            )
                            .fill(fill)
                            .stroke(egui::Stroke::new(
                                if is_selected { 2.0 } else { 1.0 },
                                stroke_color,
                            ))
                            .corner_radius(4.0)
                            .min_size(egui::Vec2::new(cell_w, cell_h))
                            .truncate();
                            if ui.add_sized([cell_w, cell_h], btn).clicked() {
                                clicked_idx = Some(idx);
                            }
                            if col + 1 < cols_f as usize {
                                ui.add_space(spacing);
                            }
                        }
                    });
                    if r + 1 < rows {
                        ui.add_space(spacing);
                    }
                }
            });
        });

        // Right: Add-step (only when a button is selected). No
        // "Button #N — Close" header — the selected button itself is
        // the visual indicator of selection (highlighted blue), and
        // re-clicking it on the grid deselects.
        if let Some(button_idx) = selected {
            ui.add_space(12.0);
            ui.vertical(|ui| {
                ui.set_min_width(220.0);
                ui.set_max_width(260.0);

                theme::elevated_frame().show(ui, |ui| {
                    ui.label(
                        egui::RichText::new(format!("Add step to button #{}", button_idx + 1))
                            .strong()
                            .color(theme::label_color()),
                    );
                    let selected_label = macros_state
                        .streamdeck_add_step_target
                        .and_then(|id| {
                            sorted_macros
                                .iter()
                                .find(|(mid, _)| *mid == id)
                                .map(|(_, n)| n.clone())
                        })
                        .unwrap_or_else(|| "— select macro —".into());
                    theme::row_combo(ui, 0, |ui| {
                        let sd_macro_combo = egui::ComboBox::from_id_salt("sd_add_step_macro")
                            .width(200.0)
                            .selected_text(selected_label)
                            .show_ui(ui, |ui| {
                                for (id, name) in &sorted_macros {
                                    ui.selectable_value(
                                        &mut macros_state.streamdeck_add_step_target,
                                        Some(*id),
                                        name,
                                    );
                                }
                                if sorted_macros.is_empty() {
                                    ui.colored_label(
                                        theme::label_weak(),
                                        "(no macros — create one in the left panel)",
                                    );
                                }
                            });
                        sd_macro_combo
                            .response
                            .on_hover_text(help(HelpKey::StreamDeckButtonMacro));
                    });
                    ui.add_space(4.0);
                    if ui
                        .add(theme::action_button(
                            "Add step",
                            theme::ACCENT_GREEN,
                            egui::Vec2::new(80.0, 26.0),
                        ))
                        .on_hover_text(help(HelpKey::StreamDeckAddStep))
                        .clicked()
                    {
                        if let Some(macro_id) = macros_state.streamdeck_add_step_target {
                            let cfg = config.clone();
                            let mgr = macro_manager.clone();
                            let eng = engine.clone();
                            runtime.spawn(async move {
                                // The config lock is released before the
                                // macro manager's is taken, as everywhere
                                // else (audit H4).
                                let next = {
                                    let mut cfg_w = cfg.write().await;
                                    // Grow on demand: when editing a
                                    // template offline (no device connect
                                    // path triggered), the buttons vec may
                                    // not yet cover this index.
                                    if cfg_w.buttons.len() <= button_idx {
                                        cfg_w.buttons.resize_with(button_idx + 1, Default::default);
                                    }
                                    let b = &mut cfg_w.buttons[button_idx];
                                    b.steps.push(crate::model::streamdeck::StreamDeckStep {
                                        macro_id,
                                        ..Default::default()
                                    });
                                    b.next_step().map(|s| (s.macro_id, s.color))
                                };
                                let label = match next {
                                    Some((id, _)) => mgr
                                        .read()
                                        .await
                                        .get_macro(&id)
                                        .map(|m| m.name.clone())
                                        .unwrap_or_default(),
                                    None => String::new(),
                                };
                                let bg = next
                                    .map(|(_, color)| color)
                                    .unwrap_or(crate::model::streamdeck::StepColor::BLACK);
                                eng.refresh_button(button_idx as u8, label, bg);
                            });
                        }
                    }
                });
            });
        }
    });

    if let Some(idx) = clicked_idx {
        // Re-clicking the already-selected button toggles selection
        // off (replaces the dropped Close button). Otherwise select
        // the newly-clicked button.
        if macros_state.selected_streamdeck_button == Some(idx) {
            macros_state.selected_streamdeck_button = None;
            macros_state.streamdeck_add_step_target = None;
        } else {
            macros_state.selected_streamdeck_button = Some(idx);
            macros_state.streamdeck_add_step_target = None;
        }
    }

    // ── Below: explanation + step list (when button selected) ──
    if let Some(button_idx) = macros_state.selected_streamdeck_button {
        let button = cfg_snapshot
            .buttons
            .get(button_idx)
            .cloned()
            .unwrap_or_default();
        let next_name = button
            .next_step()
            .map(|s| {
                macro_names
                    .get(&s.macro_id)
                    .cloned()
                    .unwrap_or_else(|| "(deleted)".into())
            })
            .unwrap_or_else(|| "—".into());

        ui.add_space(8.0);
        // Wrap explanation to the grid's width — keeps the body
        // visually grouped with the grid above instead of stretching
        // across the whole popup.
        ui.allocate_ui(egui::Vec2::new(grid_w, 0.0), |ui| {
            ui.set_max_width(grid_w);
            ui.label(
                egui::RichText::new(format!(
                    "Each press fires the next step in this list, then advances \
                     the cursor. Wraps back to step 1 after the last step. \
                     Currently next-to-fire: {next_name}"
                ))
                .small()
                .color(theme::label_weak()),
            );
        });
        ui.add_space(6.0);

        // Step list with drag-handles + × delete + color picker.
        draw_streamdeck_step_list(
            ui,
            button_idx,
            &button,
            &macro_names,
            cfg_snapshot.user_swatches.clone(),
            config,
            macro_manager,
            engine,
            runtime,
        );
    }

    // Drop selection if it points beyond the current grid's button
    // count — swapping to a smaller virtual layout or connecting a
    // smaller device shouldn't leave a stale out-of-range selection.
    if let Some(idx) = macros_state.selected_streamdeck_button {
        if (idx as u8) >= key_count {
            macros_state.selected_streamdeck_button = None;
        }
    }
}

fn virtual_kind_label(kind: elgato_streamdeck::info::Kind) -> &'static str {
    use elgato_streamdeck::info::Kind as K;
    match kind {
        K::Original | K::OriginalV2 => "Stream Deck Original — 3×5 (15 buttons)",
        K::Mk2 => "Stream Deck Mk2 — 3×5 (15 buttons)",
        K::Mini | K::MiniMk2 => "Stream Deck Mini — 2×3 (6 buttons)",
        K::Xl | K::XlV2 => "Stream Deck XL — 4×8 (32 buttons)",
        K::Plus => "Stream Deck Plus — 2×4 (8 keys + dials)",
        K::Pedal => "Stream Deck Pedal — 1×3 (3 pedals)",
        K::Neo => "Stream Deck Neo — 2×4 (8 keys)",
        _ => "Stream Deck (custom)",
    }
}

/// Step list for the currently-selected Stream Deck button.
/// Each row is a drag-source: drag onto another row to reorder.
/// `×` deletes the step. The colored chip on each row opens the
/// swatch picker, persisting changes (and the user_swatches set)
/// back to the show file. Step changes refresh the LCD label +
/// background asynchronously via the engine.
#[allow(clippy::too_many_arguments)]
/// Apply `edit` to one Stream Deck button, then refresh its LCD with the
/// now-next step. The config lock is released before the macro manager is
/// read: holding one while waiting on the other is what formed the H4
/// lock-order cycles.
async fn edit_button_and_refresh(
    config: Arc<RwLock<crate::model::streamdeck::StreamDeckConfig>>,
    macro_manager: Arc<RwLock<MacroManager>>,
    engine: Arc<crate::console::streamdeck_engine::StreamDeckEngine>,
    button_idx: usize,
    edit: impl FnOnce(&mut crate::model::streamdeck::StreamDeckButton),
) {
    let next = {
        let mut cfg_w = config.write().await;
        let Some(b) = cfg_w.buttons.get_mut(button_idx) else {
            return;
        };
        edit(b);
        b.next_step().map(|s| (s.macro_id, s.color))
    };
    let label = match next {
        Some((macro_id, _)) => macro_manager
            .read()
            .await
            .get_macro(&macro_id)
            .map(|m| m.name.clone())
            .unwrap_or_default(),
        None => String::new(),
    };
    let bg = next
        .map(|(_, color)| color)
        .unwrap_or(crate::model::streamdeck::StepColor::BLACK);
    engine.refresh_button(button_idx as u8, label, bg);
}

fn draw_streamdeck_step_list(
    ui: &mut egui::Ui,
    button_idx: usize,
    button: &crate::model::streamdeck::StreamDeckButton,
    macro_names: &std::collections::HashMap<Uuid, String>,
    mut user_swatches: Vec<crate::model::streamdeck::StepColor>,
    config: &Arc<RwLock<crate::model::streamdeck::StreamDeckConfig>>,
    macro_manager: &Arc<RwLock<MacroManager>>,
    engine: &Arc<crate::console::streamdeck_engine::StreamDeckEngine>,
    runtime: &tokio::runtime::Handle,
) {
    if button.steps.is_empty() {
        ui.label(
            egui::RichText::new("No steps yet — pick a macro and click Add step on the right.")
                .color(theme::label_weak()),
        )
        .on_hover_help_inline(HelpKey::MacroInfoSdNoSteps);
        return;
    }

    // Deferred actions so we mutate after the loop.
    let mut delete_at: Option<usize> = None;
    let mut move_from_to: Option<(usize, usize)> = None;
    let mut color_change: Option<(usize, crate::model::streamdeck::StepColor)> = None;
    let user_swatches_initial = user_swatches.clone();

    egui::ScrollArea::vertical()
        .id_salt("sd_button_step_scroll")
        .max_height((ui.available_height() - 24.0).max(80.0))
        .show(ui, |ui| {
            for (i, step) in button.steps.iter().enumerate() {
                let is_current = i == button.current_step as usize;
                let row_inner = theme::elevated_frame().show(ui, |ui| {
                    ui.horizontal(|ui| {
                        // Drag handle. Only this region initiates a
                        // drag — clicks on the swatch, name, and Del
                        // elsewhere in the row work normally. The
                        // bundled font lacks `⋮` and `≡`, so we
                        // paint a 2×3 dot grip ourselves.
                        draw_drag_handle(ui, i);
                        theme::colored_badge(
                            ui,
                            &format!("#{}", i + 1),
                            if is_current {
                                theme::ACCENT_BLUE
                            } else {
                                theme::btn_neutral()
                            },
                        );
                        // LCD background color for this step.
                        let mut color = step.color;
                        if color_swatch_picker(
                            ui,
                            ("sd_step_color", button_idx, i),
                            &mut color,
                            &mut user_swatches,
                        ) && color != step.color
                        {
                            color_change = Some((i, color));
                        }
                        let name = macro_names
                            .get(&step.macro_id)
                            .cloned()
                            .unwrap_or_else(|| "(deleted)".into());
                        ui.label(egui::RichText::new(name).color(theme::label_color()));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .small_button(egui::RichText::new("Del").color(theme::ACCENT_RED))
                                .on_hover_text(help(HelpKey::MacroDeleteStep))
                                .clicked()
                            {
                                delete_at = Some(i);
                            }
                        });
                    });
                });
                let response = row_inner.response;

                // If a drag is hovering over this row, draw a thin
                // accent line to show where it would land on drop.
                if let Some(payload) = response.dnd_hover_payload::<usize>() {
                    if *payload != i {
                        let stroke = egui::Stroke::new(2.0, theme::ACCENT_BLUE);
                        ui.painter()
                            .hline(response.rect.x_range(), response.rect.top(), stroke);
                    }
                }
                if let Some(payload) = response.dnd_release_payload::<usize>() {
                    let from = *payload;
                    if from != i {
                        move_from_to = Some((from, i));
                    }
                }

                ui.add_space(2.0);
            }
        });

    if let Some(idx) = delete_at {
        let cfg = config.clone();
        let mgr = macro_manager.clone();
        let eng = engine.clone();
        runtime.spawn(edit_button_and_refresh(
            cfg,
            mgr,
            eng,
            button_idx,
            move |b| {
                if idx < b.steps.len() {
                    b.steps.remove(idx);
                    if b.current_step as usize >= b.steps.len() {
                        b.current_step = 0;
                    }
                }
            },
        ));
    }

    if let Some((from, to)) = move_from_to {
        let cfg = config.clone();
        let mgr = macro_manager.clone();
        let eng = engine.clone();
        runtime.spawn(edit_button_and_refresh(
            cfg,
            mgr,
            eng,
            button_idx,
            move |b| {
                if from < b.steps.len() && to < b.steps.len() {
                    let item = b.steps.remove(from);
                    b.steps.insert(to, item);
                }
            },
        ));
    }

    if let Some((idx, new_color)) = color_change {
        let cfg = config.clone();
        let mgr = macro_manager.clone();
        let eng = engine.clone();
        runtime.spawn(edit_button_and_refresh(
            cfg,
            mgr,
            eng,
            button_idx,
            move |b| {
                if let Some(s) = b.steps.get_mut(idx) {
                    s.color = new_color;
                }
            },
        ));
    }

    if user_swatches != user_swatches_initial {
        let cfg = config.clone();
        let new_swatches = user_swatches.clone();
        runtime.spawn(async move {
            cfg.write().await.user_swatches = new_swatches;
        });
    }
}

/// Painted drag-handle: a 2×3 dot grip the user can grab to reorder a
/// step row. Returns the response so callers can read drag state if
/// they need to. Sets the dnd payload to `payload` while being dragged.
///
/// The bundled NotoSans build lacks `⋮`, `≡` and friends — those
/// glyphs render as empty boxes — so we paint dots ourselves.
/// Clickable badge — same look as `theme::colored_badge` but reports
/// clicks. Used as the `#N` step-number badge that doubles as a
/// multi-select toggle (Shift-click extends without clearing). The
/// theme helper is hover-only and we don't want to widen its API
/// surface for this one site.
/// Paint a dashed rectangle border. Uses `Shape::dashed_line` so the
/// dashes share antialiasing with the rest of the painter's output;
/// paints into a fresh layer above the parent so the dashed border
/// always wins the z-order against the solid 1 px frame stroke
/// underneath.
fn paint_dashed_rect_border(
    painter: &egui::Painter,
    rect: egui::Rect,
    dash_len: f32,
    gap: f32,
    stroke: egui::Stroke,
) {
    let pts = [
        rect.left_top(),
        rect.right_top(),
        rect.right_bottom(),
        rect.left_bottom(),
        rect.left_top(),
    ];
    for w in pts.windows(2) {
        let shapes = egui::Shape::dashed_line(&[w[0], w[1]], stroke, dash_len, gap);
        painter.extend(shapes);
    }
}

fn step_number_badge(
    ui: &mut egui::Ui,
    text: &str,
    bg_color: egui::Color32,
    selected: bool,
    width: f32,
) -> egui::Response {
    let padding_y = 4.0;
    let text_galley = ui.painter().layout_no_wrap(
        text.to_string(),
        egui::FontId::proportional(theme::FONT_SIZE_BADGE),
        theme::on_fill_text(bg_color),
    );
    let height = text_galley.size().y + padding_y * 2.0;
    let (rect, resp) = ui.allocate_exact_size(egui::Vec2::new(width, height), egui::Sense::click());
    ui.painter().rect_filled(rect, 4.0, bg_color);
    if selected {
        ui.painter().rect_stroke(
            rect,
            4.0,
            egui::Stroke::new(2.0, theme::ACCENT_BLUE),
            egui::StrokeKind::Inside,
        );
    }
    let text_pos = rect.center() - text_galley.size() / 2.0;
    ui.painter()
        .galley(text_pos, text_galley, theme::on_fill_text(bg_color));
    resp
}

/// Width of the `#N` badge needed to comfortably fit step numbers up
/// to `#10000`. Computed from the badge font once per frame in the
/// step editor so every row's badge has the same width and the OSC
/// path column lines up across all rows regardless of step index.
fn step_badge_fixed_width(ui: &egui::Ui) -> f32 {
    let g = ui.painter().layout_no_wrap(
        "#10000".into(),
        egui::FontId::proportional(theme::FONT_SIZE_BADGE),
        theme::TEXT_PRIMARY,
    );
    g.size().x + 16.0
}

fn draw_drag_handle(ui: &mut egui::Ui, payload: usize) -> egui::Response {
    let size = egui::Vec2::new(14.0, 22.0);
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click_and_drag());
    let resp = resp.on_hover_cursor(egui::CursorIcon::Grab);
    let painter = ui.painter();
    let dot_color = if resp.hovered() || resp.dragged() {
        theme::label_color()
    } else {
        theme::label_weak()
    };
    let center = rect.center();
    for &dx in &[-3.0_f32, 3.0] {
        for &dy in &[-6.5_f32, 0.0, 6.5] {
            painter.circle_filled(center + egui::vec2(dx, dy), 1.6, dot_color);
        }
    }
    resp.dnd_set_drag_payload(payload);
    resp
}

// ─── HSL ↔ RGB helpers (used by the custom-color pad below) ──────────

fn hsl_to_rgb(h: f32, s: f32, l: f32) -> (u8, u8, u8) {
    if s == 0.0 {
        let v = (l * 255.0).round().clamp(0.0, 255.0) as u8;
        return (v, v, v);
    }
    let q = if l < 0.5 {
        l * (1.0 + s)
    } else {
        l + s - l * s
    };
    let p = 2.0 * l - q;
    let h_norm = (h / 360.0).rem_euclid(1.0);
    let r = hue_to_rgb_component(p, q, h_norm + 1.0 / 3.0);
    let g = hue_to_rgb_component(p, q, h_norm);
    let b = hue_to_rgb_component(p, q, h_norm - 1.0 / 3.0);
    (
        (r * 255.0).round().clamp(0.0, 255.0) as u8,
        (g * 255.0).round().clamp(0.0, 255.0) as u8,
        (b * 255.0).round().clamp(0.0, 255.0) as u8,
    )
}

fn hue_to_rgb_component(p: f32, q: f32, mut t: f32) -> f32 {
    if t < 0.0 {
        t += 1.0;
    }
    if t > 1.0 {
        t -= 1.0;
    }
    if t < 1.0 / 6.0 {
        return p + (q - p) * 6.0 * t;
    }
    if t < 1.0 / 2.0 {
        return q;
    }
    if t < 2.0 / 3.0 {
        return p + (q - p) * (2.0 / 3.0 - t) * 6.0;
    }
    p
}

fn rgb_to_hsl(r: u8, g: u8, b: u8) -> (f32, f32, f32) {
    let rf = r as f32 / 255.0;
    let gf = g as f32 / 255.0;
    let bf = b as f32 / 255.0;
    let max = rf.max(gf).max(bf);
    let min = rf.min(gf).min(bf);
    let l = (max + min) / 2.0;
    if (max - min).abs() < f32::EPSILON {
        return (0.0, 0.0, l);
    }
    let d = max - min;
    let s = if l > 0.5 {
        d / (2.0 - max - min)
    } else {
        d / (max + min)
    };
    let h = if (max - rf).abs() < f32::EPSILON {
        ((gf - bf) / d) + (if gf < bf { 6.0 } else { 0.0 })
    } else if (max - gf).abs() < f32::EPSILON {
        (bf - rf) / d + 2.0
    } else {
        (rf - gf) / d + 4.0
    };
    (h * 60.0, s, l)
}

/// Click-and-drag hue/lightness pad. The X axis sweeps hue (0..360°),
/// the Y axis sweeps lightness (top → white, middle → saturated,
/// bottom → black). A small marker shows the currently-selected
/// color's position.
///
/// Replaces the egui built-in color_edit_button_srgb popup, which
/// didn't dispatch its events reliably when nested inside our own
/// swatch-picker popup — clicks on its sliders silently dropped.
fn hue_lightness_pad(ui: &mut egui::Ui, current: &mut crate::model::streamdeck::StepColor) -> bool {
    use crate::model::streamdeck::StepColor;
    let size = egui::Vec2::new(220.0, 90.0);
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click_and_drag());

    // Build the gradient as a Mesh — one column per hue strip, each
    // a top-half (white→hue) and bottom-half (hue→black) quad with
    // vertex colors interpolated by the renderer.
    let cols: usize = 60;
    let mut mesh = egui::Mesh::default();
    let mid_y = rect.min.y + rect.height() / 2.0;
    for c in 0..cols {
        let h0 = (c as f32 / cols as f32) * 360.0;
        let h1 = ((c + 1) as f32 / cols as f32) * 360.0;
        let hue_left = h0;
        let hue_right = h1;
        let x0 = rect.min.x + (c as f32 / cols as f32) * rect.width();
        let x1 = rect.min.x + ((c + 1) as f32 / cols as f32) * rect.width();
        let top_l = {
            let (r, g, b) = hsl_to_rgb(hue_left, 1.0, 1.0);
            egui::Color32::from_rgb(r, g, b)
        };
        let top_r = {
            let (r, g, b) = hsl_to_rgb(hue_right, 1.0, 1.0);
            egui::Color32::from_rgb(r, g, b)
        };
        let mid_l = {
            let (r, g, b) = hsl_to_rgb(hue_left, 1.0, 0.5);
            egui::Color32::from_rgb(r, g, b)
        };
        let mid_r = {
            let (r, g, b) = hsl_to_rgb(hue_right, 1.0, 0.5);
            egui::Color32::from_rgb(r, g, b)
        };
        let bot_l = {
            let (r, g, b) = hsl_to_rgb(hue_left, 1.0, 0.0);
            egui::Color32::from_rgb(r, g, b)
        };
        let bot_r = {
            let (r, g, b) = hsl_to_rgb(hue_right, 1.0, 0.0);
            egui::Color32::from_rgb(r, g, b)
        };

        let push_quad = |mesh: &mut egui::Mesh,
                         tl_pos: egui::Pos2,
                         tr_pos: egui::Pos2,
                         bl_pos: egui::Pos2,
                         br_pos: egui::Pos2,
                         tl_c: egui::Color32,
                         tr_c: egui::Color32,
                         bl_c: egui::Color32,
                         br_c: egui::Color32| {
            let v0 = mesh.vertices.len() as u32;
            let uv = egui::epaint::WHITE_UV;
            mesh.vertices.push(egui::epaint::Vertex {
                pos: tl_pos,
                uv,
                color: tl_c,
            });
            mesh.vertices.push(egui::epaint::Vertex {
                pos: tr_pos,
                uv,
                color: tr_c,
            });
            mesh.vertices.push(egui::epaint::Vertex {
                pos: bl_pos,
                uv,
                color: bl_c,
            });
            mesh.vertices.push(egui::epaint::Vertex {
                pos: br_pos,
                uv,
                color: br_c,
            });
            mesh.indices
                .extend(&[v0, v0 + 1, v0 + 2, v0 + 1, v0 + 2, v0 + 3]);
        };

        // Top half: white → mid.
        push_quad(
            &mut mesh,
            egui::pos2(x0, rect.min.y),
            egui::pos2(x1, rect.min.y),
            egui::pos2(x0, mid_y),
            egui::pos2(x1, mid_y),
            top_l,
            top_r,
            mid_l,
            mid_r,
        );
        // Bottom half: mid → black.
        push_quad(
            &mut mesh,
            egui::pos2(x0, mid_y),
            egui::pos2(x1, mid_y),
            egui::pos2(x0, rect.max.y),
            egui::pos2(x1, rect.max.y),
            mid_l,
            mid_r,
            bot_l,
            bot_r,
        );
    }
    ui.painter().add(egui::Shape::mesh(mesh));

    // Outer border so the pad reads as a discrete control.
    ui.painter().rect_stroke(
        rect,
        3.0,
        egui::Stroke::new(1.0, theme::border_subtle()),
        egui::StrokeKind::Inside,
    );

    // Current-color marker. Convert StepColor → HSL and project onto
    // the pad. Skip when the current color isn't representable on the
    // pad (e.g. a desaturated grey only sits on the H = 0 column,
    // which is fine but the marker would look wrong).
    let (h, s, l) = rgb_to_hsl(current.r, current.g, current.b);
    if s > 0.05 || !(0.02..=0.98).contains(&l) {
        let x = rect.min.x + (h / 360.0) * rect.width();
        let y = rect.min.y + (1.0 - l) * rect.height();
        let center = egui::pos2(x, y);
        ui.painter()
            .circle_stroke(center, 5.0, egui::Stroke::new(2.0, egui::Color32::WHITE));
        ui.painter()
            .circle_stroke(center, 5.0, egui::Stroke::new(1.0, egui::Color32::BLACK));
    }

    // Drag interaction — every frame the pointer is held inside the
    // rect we re-derive the color from its position. `dragged()`
    // covers click-and-drag; `clicked()` covers a single click.
    let mut changed = false;
    if resp.dragged() || resp.clicked() {
        if let Some(pos) = resp.interact_pointer_pos() {
            let x_norm = ((pos.x - rect.min.x) / rect.width()).clamp(0.0, 1.0);
            let y_norm = ((pos.y - rect.min.y) / rect.height()).clamp(0.0, 1.0);
            let hue = x_norm * 360.0;
            let lightness = 1.0 - y_norm;
            let (r, g, b) = hsl_to_rgb(hue, 1.0, lightness);
            *current = StepColor::new(r, g, b);
            changed = true;
        }
    }
    changed
}

// ─── Stream Deck color swatch picker ─────────────────────────────────

/// The eleven hard-coded standard swatches: black, white, then the
/// rainbow. One row in the picker popup.
fn standard_swatches() -> [(crate::model::streamdeck::StepColor, &'static str); 11] {
    use crate::model::streamdeck::StepColor;
    [
        (StepColor::new(0, 0, 0), "Black"),
        (StepColor::new(255, 255, 255), "White"),
        (StepColor::new(255, 0, 0), "Red"),
        (StepColor::new(255, 140, 0), "Orange"),
        (StepColor::new(255, 230, 0), "Yellow"),
        (StepColor::new(0, 200, 0), "Green"),
        (StepColor::new(0, 200, 200), "Cyan"),
        (StepColor::new(0, 90, 255), "Blue"),
        (StepColor::new(75, 0, 200), "Indigo"),
        (StepColor::new(170, 0, 255), "Violet"),
        (StepColor::new(255, 0, 200), "Magenta"),
    ]
}

fn step_color_to_color32(c: crate::model::streamdeck::StepColor) -> egui::Color32 {
    egui::Color32::from_rgb(c.r, c.g, c.b)
}

/// Render a swatch button. `selected` draws a brighter border so the
/// operator can see which swatch is currently active. The chip is
/// generously sized at 22×22 so it reads clearly against the row
/// frame and is an easy click target.
fn swatch_button(
    ui: &mut egui::Ui,
    color: crate::model::streamdeck::StepColor,
    selected: bool,
) -> egui::Response {
    let size = egui::Vec2::new(22.0, 22.0);
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
    let painter = ui.painter();
    painter.rect_filled(rect, 3.0, step_color_to_color32(color));
    let stroke = if selected {
        egui::Stroke::new(2.0, theme::ACCENT_BLUE)
    } else {
        egui::Stroke::new(1.0, theme::TEXT_SECONDARY)
    };
    painter.rect_stroke(rect, 3.0, stroke, egui::StrokeKind::Inside);
    resp
}

/// Color picker triggered by clicking a small colored chip. Returns
/// `true` iff `current` was modified by user interaction this frame
/// (so the caller can persist the change).
///
/// Layout inside the popup, top-to-bottom:
///   • Standard swatches row (black, white, rainbow)
///   • User swatches row (right-click to remove) + "Save" button to add
///     the current color
///   • egui's built-in RGB color picker for ad-hoc colors
pub fn color_swatch_picker(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash,
    current: &mut crate::model::streamdeck::StepColor,
    user_swatches: &mut Vec<crate::model::streamdeck::StepColor>,
) -> bool {
    let popup_id = ui.id().with(("sd_color_picker", &id_salt));
    let chip_resp = swatch_button(ui, *current, false).on_hover_text(help(HelpKey::PickColor));
    let mut changed = false;
    egui::Popup::from_toggle_button_response(&chip_resp)
        .id(popup_id)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| {
            ui.set_min_width(220.0);

            ui.label(
                egui::RichText::new("Standard")
                    .color(theme::label_weak())
                    .small(),
            );
            ui.horizontal_wrapped(|ui| {
                for (color, name) in standard_swatches() {
                    if swatch_button(ui, color, color == *current)
                        .on_hover_text(name)
                        .clicked()
                    {
                        *current = color;
                        changed = true;
                    }
                }
            });

            ui.add_space(4.0);
            ui.label(
                egui::RichText::new("Yours (right-click to remove)")
                    .color(theme::label_weak())
                    .small(),
            );
            let mut remove_idx: Option<usize> = None;
            ui.horizontal_wrapped(|ui| {
                if user_swatches.is_empty() {
                    ui.label(
                        egui::RichText::new("(none yet — pick a color below and Save)")
                            .small()
                            .color(theme::label_weak()),
                    );
                }
                for (i, color) in user_swatches.iter().enumerate() {
                    let resp = swatch_button(ui, *color, *color == *current);
                    if resp.clicked() {
                        *current = *color;
                        changed = true;
                    }
                    if resp.secondary_clicked() {
                        remove_idx = Some(i);
                    }
                }
            });
            if let Some(i) = remove_idx {
                user_swatches.remove(i);
                changed = true;
            }

            ui.add_space(4.0);
            ui.separator();
            ui.label(
                egui::RichText::new("Custom — drag to pick")
                    .color(theme::label_weak())
                    .small(),
            );
            ui.label(
                egui::RichText::new(
                    "Left/right = hue, top = lighter (white), bottom = darker (black).",
                )
                .small()
                .color(theme::label_weak()),
            );
            if hue_lightness_pad(ui, current) {
                changed = true;
            }
            ui.horizontal(|ui| {
                if ui
                    .small_button("Save swatch")
                    .on_hover_text(help(HelpKey::MacroAddSwatch))
                    .clicked()
                    && !user_swatches.contains(current)
                {
                    user_swatches.push(*current);
                    changed = true;
                }
            });
        });

    changed
}

/// Read what was typed for a step on `path`, in the kind of value that
/// parameter holds. `None` if it can't be read. The kind used to be guessed
/// from the text, so "-10" on a fader became a whole number.
///
/// `s_series`: the desk's documented ranges apply, as in the scope editor.
fn typed_value(path: &ParameterPath, text: &str, s_series: bool) -> Option<ParameterValue> {
    use crate::model::value_text::{coerce_kind, parse_value_text};
    let range = if s_series {
        path.value_range()
    } else {
        path.universal_range()
    };
    parse_value_text(path, text, path.value_kind(), range)
        .ok()
        // "0.0" for a switch.
        .or_else(|| match path.value_kind() {
            ValueKind::Float => None,
            _ => coerce_kind(path, &ParameterValue::Float(parse_finite_f32(text)?)),
        })
}

/// The mode for `choice` with the text typed for it, if that can be read.
fn typed_mode(
    path: &ParameterPath,
    choice: StepModeChoice,
    text: &str,
    s_series: bool,
) -> Option<MacroStepMode> {
    use crate::model::value_text::parse_value_text;
    Some(match choice {
        StepModeChoice::Toggle => MacroStepMode::Toggle,
        StepModeChoice::Fixed => MacroStepMode::Fixed(typed_value(path, text, s_series)?),
        // A distance, in the parameter's unit: its range is no limit to it.
        StepModeChoice::Relative => match parse_value_text(path, text, ValueKind::Float, None) {
            Ok(ParameterValue::Float(offset)) => MacroStepMode::Relative(offset),
            _ => return None,
        },
    })
}

fn set_step_mode(mgr: &mut MacroManager, macro_id: &Uuid, i: usize, new_mode: MacroStepMode) {
    if let Some(m) = mgr.get_macro_mut(macro_id)
        && let Some(step) = m.steps.get_mut(i)
        // App-action kinds (GoNextCue etc.) have no mode.
        && let MacroStepKind::Parameter { mode, .. } = &mut step.kind
    {
        *mode = new_mode;
        m.touch();
    }
}

/// What a step gets when its mode is switched to `choice` and the text in its
/// box can't be read for it: where the control is now, or a distance of 0.
fn seeded_mode(
    path: &ParameterPath,
    choice: StepModeChoice,
    live: Option<&ParameterValue>,
) -> MacroStepMode {
    match choice {
        StepModeChoice::Toggle => MacroStepMode::Toggle,
        StepModeChoice::Relative => MacroStepMode::Relative(0.0),
        StepModeChoice::Fixed => MacroStepMode::Fixed(
            live.cloned()
                .or_else(|| typed_value(path, "0", true))
                .unwrap_or(ParameterValue::Float(0.0)),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cue_steps_are_named_after_the_cueing_system() {
        let go_cue = MacroStepKind::QLabGoCue {
            cue_number: "12".into(),
        };
        assert_eq!(
            describe_step_kind(&go_cue, CueingSystem::QLab),
            "QLab Go Cue #12"
        );
        assert_eq!(
            describe_step_kind(&go_cue, CueingSystem::GoDot),
            "Go.dot: GO cue 12"
        );
        assert_eq!(
            describe_step_kind(&MacroStepKind::QLabPanic, CueingSystem::GoDot),
            "Go.dot: double Esc"
        );
        assert_eq!(
            describe_step_kind(&MacroStepKind::QLabPause, CueingSystem::GoDot),
            "QLab Pause (not sent to Go.dot)"
        );
        // A step that is not a cue step reads the same either way.
        assert_eq!(
            describe_step_kind(&MacroStepKind::GoNextCue, CueingSystem::GoDot),
            describe_step_kind(&MacroStepKind::GoNextCue, CueingSystem::QLab)
        );
        assert_eq!(
            AddStepKindChoice::QLabStop.label_for(CueingSystem::QLab),
            "QLab Stop"
        );
        assert_eq!(
            AddStepKindChoice::QLabStop.label_for(CueingSystem::GoDot),
            "Go.dot: Esc"
        );
        assert_eq!(
            AddStepKindChoice::Parameter.label_for(CueingSystem::GoDot),
            "Parameter"
        );
    }

    /// Centre of the first text drawn that reads exactly `want`.
    fn text_pos(shapes: &[egui::epaint::ClippedShape], want: &str) -> Option<egui::Pos2> {
        fn find(s: &egui::Shape, want: &str) -> Option<egui::Pos2> {
            match s {
                egui::Shape::Text(t) if t.galley.text() == want => {
                    Some(t.pos + t.galley.rect.center().to_vec2())
                }
                egui::Shape::Vec(v) => v.iter().find_map(|s| find(s, want)),
                _ => None,
            }
        }
        shapes.iter().find_map(|c| find(&c.shape, want))
    }

    /// A macro of Fixed steps on Input 1, in a manager.
    fn fixed_macro(
        steps: Vec<(ParameterPath, ParameterValue)>,
    ) -> (Uuid, Arc<RwLock<MacroManager>>) {
        use crate::model::macro_def::{MacroDef, MacroStep};
        let def = MacroDef::new(
            "M".into(),
            steps
                .into_iter()
                .map(|(parameter, v)| {
                    MacroStep::parameter(
                        ParameterAddress {
                            channel: ChannelId::Input(1),
                            parameter,
                        },
                        MacroStepMode::Fixed(v),
                        0,
                    )
                })
                .collect(),
        );
        let id = def.id;
        let mut mgr = MacroManager::new();
        mgr.add_macro(def);
        (id, Arc::new(RwLock::new(mgr)))
    }

    /// Audit ui-editors-1: clicking into a learned step's Value box and away
    /// again leaves the step's value as it was.
    #[test]
    fn leaving_a_value_box_does_not_change_the_step() {
        let original = [
            ParameterValue::Float(-10.5), // control: has a decimal point
            ParameterValue::Float(-10.0),
            ParameterValue::String("Kick".into()),
        ];
        let (id, mgr) = fixed_macro(vec![
            (ParameterPath::Trim, original[0].clone()),
            (ParameterPath::Fader, original[1].clone()),
            (ParameterPath::Name, original[2].clone()),
        ]);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let deck = crate::console::streamdeck_engine::StreamDeckEngine::new(ui_tx.clone());
        let deck_cfg = Arc::new(RwLock::new(Default::default()));
        let console = Arc::new(RwLock::new(ConsoleState::new(Default::default())));
        let cues = Arc::new(RwLock::new(CueManager::new(Default::default())));
        let palettes = Arc::new(RwLock::new(PaletteManager::new()));
        let last = Arc::new(RwLock::new(None));
        let mut st = MacrosTabState::default();
        st.selected_macro_id = Some(id);
        let ctx = egui::Context::default();
        let mut frame = |events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1800.0, 1000.0),
                )),
                events,
                ..Default::default()
            };
            ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    draw_macros_tab(
                        ui,
                        &mut st,
                        &mgr,
                        &None,
                        &Arc::new(AtomicBool::new(false)),
                        &console,
                        &cues,
                        &palettes,
                        &last,
                        &deck,
                        &deck_cfg,
                        rt.handle(),
                        &ui_tx,
                    );
                });
            })
            .shapes
        };
        for _ in 0..4 {
            frame(vec![]);
        }
        let shapes = frame(vec![]);
        let paths = [
            ParameterPath::Trim,
            ParameterPath::Fader,
            ParameterPath::Name,
        ];
        let boxes: Vec<_> = original
            .iter()
            .zip(&paths)
            .map(|(v, path)| {
                text_pos(&shapes, &crate::model::value_text::edit_text(path, v))
                    .expect("the value box")
            })
            .collect();
        // Into each box, then into empty space; nothing is typed.
        for pos in boxes {
            for p in [pos, egui::pos2(1790.0, 990.0)] {
                frame(vec![egui::Event::PointerMoved(p)]);
                for pressed in [true, false] {
                    frame(vec![egui::Event::PointerButton {
                        pos: p,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    }]);
                }
                frame(vec![]);
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
        let mgr = mgr.blocking_read();
        let after: Vec<_> = mgr
            .get_macro(&id)
            .unwrap()
            .steps
            .iter()
            .map(|s| match &s.kind {
                MacroStepKind::Parameter {
                    mode: MacroStepMode::Fixed(v),
                    ..
                } => v.clone(),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(after[0], original[0], "control");
        assert_eq!(
            after, original,
            "values after focus and blur, nothing typed"
        );
    }

    /// Audit ganging-macros-13: after a macro sets a fader from typed text,
    /// the next desk move still moves a Relative gang sibling by the delta.
    #[tokio::test]
    async fn a_typed_whole_number_keeps_the_gang_offset() {
        use crate::console::inbound::{InboundSource, apply_inbound_parameter};
        use crate::model::gang::{GangGroup, GangMode};
        let fader = |n| ParameterAddress {
            channel: ChannelId::Input(n),
            parameter: ParameterPath::Fader,
        };
        let mut results = Vec::new();
        for typed in ["0.0", "0"] {
            // Type the value into the step, the way the step editor does.
            let (id, mgr) = fixed_macro(vec![(ParameterPath::Fader, ParameterValue::Float(-10.5))]);
            let mut st = MacrosTabState::default();
            let mode = typed_mode(&ParameterPath::Fader, StepModeChoice::Fixed, typed, true);
            let before = mgr.read().await.get_macro(&id).unwrap().steps[0].clone();
            apply_step_action(
                StepAction::SetMode(0, mode.expect("readable")),
                id,
                &mut st,
                &mgr,
                &tokio::runtime::Handle::current(),
            );
            for _ in 0..200 {
                if mgr.read().await.get_macro(&id).unwrap().steps[0].kind != before.kind {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            let def = mgr.read().await.get_macro(&id).unwrap().clone();
            assert_ne!(def.steps[0].kind, before.kind, "the edit was applied");

            // A console with In1 at -10 and In2 15 dB below unity, ganged.
            let desk = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let (sender, _rx) = crate::osc::client::OscClient::new(
                "127.0.0.1:0".parse().unwrap(),
                desk.local_addr().unwrap(),
                None,
            )
            .await
            .unwrap()
            .into_parts();
            let console = Arc::new(RwLock::new(ConsoleState::new(Default::default())));
            console
                .write()
                .await
                .update(fader(1), ParameterValue::Float(-10.0));
            console
                .write()
                .await
                .update(fader(2), ParameterValue::Float(-15.0));
            let daemon =
                crate::console::connection::test_support::daemon_with_state(console.clone()).await;
            let mut gang = GangGroup::new(
                "1+2".into(),
                vec![ChannelId::Input(1), ChannelId::Input(2)],
                std::collections::HashSet::from([ParameterSection::FaderMutePan]),
            );
            gang.mode = GangMode::Relative;
            daemon.gang_manager.write().await.add_group(gang);

            let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
            let engine = MacroEngine::new(
                console.clone(),
                sender,
                mgr.clone(),
                ui_tx,
                Arc::new(std::sync::atomic::AtomicU64::new(0)),
            );
            assert_eq!(engine.execute(&def).await.steps_executed, 1);
            let mut buf = [0u8; 256];
            let (n, _) = desk.recv_from(&mut buf).await.unwrap();
            let (_, wire) = rosc::decoder::decode_udp(&buf[..n]).unwrap();
            let mirror = console.read().await.get(&fader(1)).cloned();

            // The operator nudges In1 down 0.3 dB on the desk.
            apply_inbound_parameter(
                &daemon,
                &fader(1),
                &ParameterValue::Float(-0.3),
                InboundSource::GpOsc,
            )
            .await;
            let sibling = match console.read().await.get(&fader(2)) {
                Some(ParameterValue::Float(v)) => *v,
                other => panic!("{other:?}"),
            };
            results.push((typed, sibling, format!("{wire:?}, mirror {mirror:?}")));
        }
        assert!((results[0].1 - -15.3).abs() < 0.01, "control: {results:#?}");
        assert!(
            (results[1].1 - -15.3).abs() < 0.01,
            "In2 should go -15.0 -> -15.3; (typed, In2, sent): {results:#?}"
        );
    }

    #[test]
    fn typed_steps_keep_their_unit_and_sign() {
        use ParameterPath as P;
        let relative = |path: &P, text| typed_mode(path, StepModeChoice::Relative, text, true);
        let offset = |v| Some(MacroStepMode::Relative(v));
        assert_eq!(relative(&P::HighpassFrequency, "-100 Hz"), offset(-100.0));
        assert_eq!(relative(&P::Dyn1Threshold(1), "+3 dB"), offset(3.0));
        assert_eq!(relative(&P::DelayTime, "5"), offset(0.005));
        assert_eq!(relative(&P::Fader, "x"), None);

        // Ranges are the S-series', and only there.
        let fixed = |text, s| typed_value(&P::DelayTime, text, s);
        assert_eq!(fixed("900 ms", true), Some(ParameterValue::Float(0.682)));
        assert_eq!(fixed("900 ms", false), Some(ParameterValue::Float(0.9)));
        assert_eq!(fixed("900", true), None, "refused, not held to 682");
        assert_eq!(
            typed_value(&P::Mute, "0.0", true),
            Some(ParameterValue::Bool(false))
        );

        // Seconds saved as a whole number read as seconds.
        let release = ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: P::Dyn2Release,
        };
        let shown = mode_value_string(&release, &MacroStepMode::Fixed(ParameterValue::Int(2)));
        assert_eq!(shown, "2 s");
    }
}
