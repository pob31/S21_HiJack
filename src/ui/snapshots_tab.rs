use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use eframe::egui;
use tokio::sync::RwLock;
use uuid::Uuid;

use super::UiEvent;
use super::help::{HelpHover, HelpKey, help};
use super::palettes_ui::{PalettesUiState, draw_palettes_section};
use super::scope_editor::ScopeEditorState;
use super::status::StatusMessage;
use super::theme;
use crate::console::cue_manager::CueManager;
use crate::console::palette_manager::PaletteManager;
use crate::console::snapshot_engine::SnapshotEngine;
use crate::model::cue_trigger::{
    CueTrigger, GoDotVerb, MidiMessage, OscArg, OscTarget, TriggerAction, TriggerTemplate,
};
use crate::model::dirty_tracker::DirtyTracker;
use crate::model::parameter::{ParameterAddress, ParameterValue, parse_finite_f32};
use crate::model::snapshot::{Cue, Snapshot, SnapshotKind};
use crate::model::state::ConsoleState;
use crate::model::sync_direction::{SharedSyncDirection, SnapshotSyncDirection};
use crate::osc::godot_client::GoDotClient;
use crate::osc::godot_cue_builder::{self, GoDotCue};
use crate::osc::godot_reply::GoDotAck;
use crate::osc::qlab_client::QLabClient;
use crate::osc::qlab_cue_builder::{build_snapshot_cues, build_snapshot_load_cue};
use crate::persistence::preferences::{SnapshotSort, SnapshotSortKey};
use crate::persistence::show_file::CueingSystem;

/// Space (px) left below the snapshot list so the status line under the card
/// (and an eventual footer) stay visible when the list fills the column.
const LIST_BOTTOM_RESERVE: f32 = 40.0;
/// Minimum snapshot-list height on short windows; the outer column ScrollArea
/// takes over scrolling below this.
const LIST_MIN_HEIGHT: f32 = 120.0;
/// Column height the Cue Editor's trigger rows leave for what follows them:
/// the Add row and the Cue List card (heading, column header, a few cues).
const TRIGGERS_KEEP_FOR_CUE_LIST: f32 = 300.0;
/// The trigger rows never shrink below this: one OSC row and its test result.
const TRIGGER_ROWS_MIN_HEIGHT: f32 = 150.0;
/// Space the snapshot actions' left column keeps clear before the export
/// column (QLab / Go.dot buttons).
const EXPORT_COLUMN_GAP: f32 = 8.0;

/// `text` as it fits in `max_w` points of `font`: whole, or cut short with
/// "…" (keeping a closing quote, as in `Undo 'Long name…'`). Never shorter
/// than a few characters, so a very narrow card still says what it is.
fn fit_text(ui: &egui::Ui, text: &str, font: &egui::FontId, max_w: f32) -> String {
    let width = |t: &str| {
        ui.painter()
            .layout_no_wrap(t.to_string(), font.clone(), egui::Color32::WHITE)
            .size()
            .x
    };
    if width(text) <= max_w {
        return text.to_string();
    }
    let (body, suffix) = match text.strip_suffix('\'') {
        Some(body) => (body, "…'"),
        None => (text, "…"),
    };
    let chars: Vec<char> = body.chars().collect();
    let mut keep = chars.len();
    while keep > 6 {
        keep -= 1;
        let candidate: String = chars[..keep]
            .iter()
            .collect::<String>()
            .trim_end()
            .to_string()
            + suffix;
        if width(&candidate) <= max_w {
            return candidate;
        }
    }
    chars[..keep.min(chars.len())].iter().collect::<String>() + suffix
}

/// State for the Snapshots tab.
pub struct SnapshotsTabState {
    // Cue management
    pub selected_cue_id: Option<Uuid>,
    /// Type-to-filter text for the Cue Editor snapshot picker dropdown.
    pub cue_editor_snap_filter: String,

    // Cue editor — the single add/edit form. When no cue is selected these
    // buffers compose a NEW cue; when one is selected they mirror it.
    pub last_edited_cue_id: Option<Uuid>,
    pub editing_cue_number: String,
    pub editing_cue_name: String,
    pub editing_local_snapshot: Option<Uuid>,
    pub editing_console_snapshot: String,
    pub editing_scope_override_enabled: bool,
    pub editing_scope_template_id: Option<Uuid>,
    pub editing_cue_notes: String,
    /// UI-side editor rows for the selected cue's external triggers. Built from
    /// `cue.triggers` on selection change, converted back on save.
    pub editing_triggers: Vec<TriggerEditRow>,
    /// The trigger row whose Test is in flight, and the last Test's outcome
    /// (`Ok` = what went out, `Err` = why nothing did), keyed by row id.
    pub trigger_test_pending: Option<Uuid>,
    pub trigger_test_result: Option<(Uuid, Result<String, String>)>,
    /// Whether the form differs from the selected cue, as of the last frame
    /// the two could be compared (the cue manager was readable). Read by the
    /// Cue List, which is drawn after the form, to decide whether a click
    /// away from the cue has to ask first.
    cue_edit_dirty: bool,
    /// A Cue List click that would drop the form's unsaved edits, held while
    /// the "discard / keep editing" question is up: the selection the click
    /// asked for (`Some(None)` = deselect).
    pub pending_cue_selection: Option<Option<Uuid>>,

    // Snapshot management
    pub new_snapshot_name: String,
    pub selected_snapshot_id: Option<Uuid>,
    /// Which snapshot's name is currently mirrored into `new_snapshot_name` for
    /// editing. When a snapshot is selected, its name loads into the capture
    /// "Name:" field so the operator can edit it (Enter renames); cleared back
    /// to `None` when the selection clears so the field returns to naming a NEW
    /// capture. Tracks the loaded id so a re-render doesn't clobber edits.
    pub name_field_snapshot: Option<Uuid>,
    /// Snapshot kind picked at capture time. Defaults to ApplyOnSave so the
    /// behaviour matches v7.
    pub pending_kind: SnapshotKind,
    /// "Select recalled": select each snapshot as it is recalled, so it is
    /// ready to re-capture. Seeded from (and synced back to) app prefs by
    /// the app.
    pub select_recalled: bool,
    /// The cue manager's `recall_seq` last acted on by "Select recalled".
    seen_recall_seq: u64,
    /// Scroll the snapshot list to the selected row on its next draw (set
    /// when "Select recalled" picks a snapshot, or the sort order changes).
    scroll_to_selected_snapshot: bool,
    /// Snapshot list order (the sort arrows above the list). Seeded from and
    /// synced back to app prefs by the app.
    pub snapshot_sort: SnapshotSort,
    /// "On recall" snapshots' in-scope value counts, for the list's
    /// "N of M params". Counting means testing every stored value (often
    /// thousands) against the scope, so it is cached per snapshot and redone
    /// only when the snapshot changes: any edit to its data or scope bumps
    /// `modified_at`, and the value count and scope id are in the key too.
    in_scope_counts: HashMap<Uuid, (InScopeKey, usize)>,

    // Scope
    pub scope_editor: ScopeEditorState,
    pub selected_scope_template_id: Option<Uuid>,
    /// Frames spent retrying a contended "Edit Scope…" open. `Some(n)` means
    /// the seed read (the selected snapshot's scope) was locked when the button
    /// was clicked; we retry for a few frames rather than open with a stale
    /// working-scope fallback. `None` when idle. Runtime-only.
    pub scope_edit_open_retries: Option<u8>,

    // Feedback
    pub status_message: Option<StatusMessage>,

    // Shift console refs modal state.
    pub shift_modal_open: bool,
    pub shift_from_row: String,
    pub shift_delta: String,
    pub shift_status: Option<String>,
    /// Pending result of a console-ref shift. The Apply handler spawns the
    /// shift onto the runtime and stashes this receiver; the modal polls it
    /// non-blockingly each frame instead of blocking the UI thread.
    pub shift_result_rx: Option<std::sync::mpsc::Receiver<(usize, usize)>>,
    /// The "ignore scope" box beside "Go.dot recall cue": the cue recalls
    /// with `/s21/snapshot/recall_full`, every stored parameter.
    pub godot_ignore_scope: bool,
    /// On while an export to QLab or Go.dot runs. See [`start_export`].
    pub export_running: Arc<AtomicBool>,
}

/// Where the Snapshots tab sends its exports: the show's cueing system and,
/// for each, its address. Built by the app from the Setup fields each frame.
pub struct CueingTarget<'a> {
    pub system: CueingSystem,
    pub qlab_ip: &'a str,
    pub qlab_port: u16,
    /// QLab patch for app-targeted (trigger) cues; console patch for the
    /// per-parameter GP OSC export. See `ConnectionSettings::qlab_patch_*`.
    pub qlab_patch_app: i32,
    pub qlab_patch_console: i32,
    pub godot_ip: &'a str,
    pub godot_port: u16,
}

impl Default for SnapshotsTabState {
    fn default() -> Self {
        Self {
            selected_cue_id: None,
            cue_editor_snap_filter: String::new(),
            last_edited_cue_id: None,
            editing_cue_number: String::new(),
            editing_cue_name: String::new(),
            editing_local_snapshot: None,
            editing_console_snapshot: String::new(),
            editing_scope_override_enabled: false,
            editing_scope_template_id: None,
            editing_cue_notes: String::new(),
            editing_triggers: Vec::new(),
            trigger_test_pending: None,
            trigger_test_result: None,
            cue_edit_dirty: false,
            pending_cue_selection: None,
            new_snapshot_name: String::new(),
            selected_snapshot_id: None,
            name_field_snapshot: None,
            pending_kind: SnapshotKind::default(),
            select_recalled: false,
            seen_recall_seq: 0,
            scroll_to_selected_snapshot: false,
            snapshot_sort: SnapshotSort::default(),
            in_scope_counts: HashMap::new(),
            scope_editor: ScopeEditorState::default(),
            selected_scope_template_id: None,
            scope_edit_open_retries: None,
            status_message: None,
            shift_modal_open: false,
            shift_from_row: "1".into(),
            shift_delta: "1".into(),
            shift_status: None,
            shift_result_rx: None,
            godot_ignore_scope: false,
            export_running: Arc::default(),
        }
    }
}

/// The scope override chosen in the cue editor: `Ok(None)` with the box off,
/// `Err` with the box ticked but no template to be found for it. Such a cue
/// used to be stored without an override and recall its snapshot's whole scope.
fn chosen_scope_override(
    snap_state: &SnapshotsTabState,
    mgr: &CueManager,
) -> Result<Option<crate::model::snapshot::ScopeTemplate>, StatusMessage> {
    if !snap_state.editing_scope_override_enabled {
        return Ok(None);
    }
    snap_state
        .editing_scope_template_id
        .and_then(|id| {
            // A deleted template lives on in the cue, which holds its own copy.
            let kept = || {
                let cue = mgr
                    .cue_list
                    .cues
                    .iter()
                    .find(|c| Some(c.id) == snap_state.selected_cue_id)?;
                cue.scope_override.clone().filter(|scope| scope.id == id)
            };
            mgr.scope_templates.get(&id).cloned().or_else(kept)
        })
        .map(Some)
        .ok_or_else(|| "Cue not saved: pick a scope template, or untick Scope Override".into())
}

/// Another show has been opened or created: nothing picked or typed in this
/// tab belongs to it. With a version of the same show, whose cues have the
/// same ids, the form would pass off the old values as edits.
pub fn forget_show(snap_state: &mut SnapshotsTabState) {
    snap_state.selected_cue_id = None;
    snap_state.last_edited_cue_id = None;
    snap_state.pending_cue_selection = None;
    snap_state.cue_edit_dirty = false;
    clear_cue_editor(snap_state);
    snap_state.selected_snapshot_id = None;
    if snap_state.scope_editor.window_open {
        // Its Cancel would bring the old show's fades back.
        snap_state.scope_editor.cancel();
    }
    snap_state.scope_editor.reset_timings();
}

/// Why the desk's state can't be captured at the moment, if it can't: a
/// snapshot would be empty, have gaps, or hold values from before a break.
pub(super) fn capture_blocked(
    console_state: &Arc<RwLock<ConsoleState>>,
    engine: &Option<Arc<SnapshotEngine>>,
) -> Option<&'static str> {
    use crate::model::state::ConnectionHealth;
    let engine = engine.as_ref()?;
    if engine.is_offline() {
        return Some("Offline mode: the app doesn't know where the desk is now");
    }
    // Busy for a frame: go by the rest.
    let health = console_state.try_read().ok().map(|s| s.health);
    if health == Some(ConnectionHealth::Connecting) || engine.has_lost_desk() {
        return Some("The desk isn't answering");
    }
    engine
        .is_reading_desk()
        .then_some("Still reading the desk's values: a few seconds more")
}

/// Blank the cue-editor form buffers so the form is ready to compose a new cue.
/// Called when the cue selection clears and after a cue is added.
fn clear_cue_editor(snap_state: &mut SnapshotsTabState) {
    snap_state.editing_cue_number.clear();
    snap_state.editing_cue_name.clear();
    snap_state.editing_local_snapshot = None;
    snap_state.editing_console_snapshot.clear();
    snap_state.editing_scope_override_enabled = false;
    snap_state.editing_scope_template_id = None;
    snap_state.editing_cue_notes.clear();
    snap_state.editing_triggers.clear();
    snap_state.trigger_test_result = None;
    snap_state.cue_editor_snap_filter.clear();
}

/// "Select recalled": when a snapshot has been recalled since the last look
/// (by a cue, the Recall button or the console), select it, which loads it
/// into the controls above the list ready to re-capture, and scroll the list
/// to it. Only acts on a new recall, so the operator can still pick another
/// snapshot by hand between recalls. Turning the box on selects the latest
/// recall straight away. A busy lock just waits for the next frame.
///
/// "Ready to re-capture" includes the scope: Re-capture saves the WORKING
/// scope, so the recalled snapshot's own scope (and its timings) is loaded
/// into it. Otherwise whatever scope was last worked on (an earlier snapshot,
/// a capture in progress) would be written into this snapshot. Left alone
/// while the scope editor is open (an edit in progress) or while
/// "Auto-preselect modified" drives the working scope.
fn follow_recalled_snapshot(
    snap_state: &mut SnapshotsTabState,
    cue_manager: &Arc<RwLock<CueManager>>,
    aux_count: u16,
    group_count: u16,
    matrix_count: u16,
) {
    if !snap_state.select_recalled {
        return;
    }
    let Ok(mgr) = cue_manager.try_read() else {
        return;
    };
    let seq = mgr.recall_seq();
    if seq == snap_state.seen_recall_seq {
        return;
    }
    snap_state.seen_recall_seq = seq;
    let Some(snap) = mgr.last_recalled().and_then(|id| mgr.snapshots.get(&id)) else {
        return;
    };
    snap_state.selected_snapshot_id = Some(snap.id);
    snap_state.scroll_to_selected_snapshot = true;
    let editor = &mut snap_state.scope_editor;
    if !editor.window_open && !editor.auto_preselect_modified {
        editor.load_template(&snap.scope, aux_count, group_count, matrix_count);
        editor.set_timings_of(snap.id, false);
    }
}

/// Try to open the scope editor, seeded from the selected snapshot's scope.
///
/// Returns `false` ONLY when the `cue_manager` read is contended — the caller
/// should retry next frame rather than open with a stale seed. With no
/// selection (or when the selected snapshot has vanished) it opens seeded from
/// the current working scope. This is the seed-fallback fix: contention no
/// longer silently degrades to the working scope, which previously made an
/// "Edit Scope…" click look like it edited the snapshot when it didn't.
fn try_open_scope_editor(
    snap_state: &mut SnapshotsTabState,
    cue_manager: &Arc<RwLock<CueManager>>,
    aux_count: u16,
    group_count: u16,
    matrix_count: u16,
) -> bool {
    let mut seeded_from = None;
    let seed = match snap_state.selected_snapshot_id {
        Some(id) => {
            let Ok(mgr) = cue_manager.try_read() else {
                return false; // contended — caller retries next frame
            };
            match mgr.get_snapshot(&id) {
                Some(s) => {
                    seeded_from = Some(id);
                    s.scope.clone()
                }
                None => {
                    // Selected snapshot vanished — seed from the working scope.
                    drop(mgr);
                    snap_state.scope_editor.to_scope_template("Editing".into())
                }
            }
        }
        None => snap_state.scope_editor.to_scope_template("Editing".into()),
    };
    snap_state
        .scope_editor
        .open(&seed, aux_count, group_count, matrix_count);
    match seeded_from {
        Some(id) => snap_state.scope_editor.set_timings_of(id, false),
        None => snap_state.scope_editor.set_timings_own(),
    }
    true
}

/// The SAFE switch under "Edit Scope…": shows whether the show's safe is
/// holding parameters back from recalls, and switches it on or off. Disabled
/// while nothing is safed (the matrix is edited in the scope window's Safe
/// tab).
fn draw_safe_switch(ui: &mut egui::Ui, editor: &mut ScopeEditorState) {
    const WIDTH: f32 = 64.0;
    let stored = editor.safe_count() > 0;
    let on = editor.safe().enabled;
    if !stored {
        theme::row_action_button(
            ui,
            "SAFE",
            theme::btn_neutral(),
            WIDTH,
            false,
            help(HelpKey::SnapshotSafeEmpty),
        );
        return;
    }
    let fill = if on {
        theme::SAFE_ACTIVE
    } else {
        theme::SAFE_OFF_ACTIVE
    };
    let mut text = egui::RichText::new("SAFE")
        .color(theme::on_fill_text(fill))
        .strong();
    if !on {
        text = text.strikethrough();
    }
    let clicked = ui
        .scope(|ui| {
            ui.spacing_mut().button_padding = egui::Vec2::new(12.0, 4.0);
            ui.add(
                egui::Button::new(text)
                    .fill(fill)
                    .min_size(egui::Vec2::new(WIDTH, theme::ROW_H))
                    .corner_radius(6.0),
            )
            .on_hover_text(format!(
                "{}\n\n{} safed, {}.",
                help(HelpKey::SnapshotSafeToggle),
                editor.safe_count(),
                if on { "safe ON" } else { "safe OFF" },
            ))
            .clicked()
        })
        .inner;
    if clicked {
        editor.set_safe_enabled(!on);
    }
}

/// The "discard / keep editing" question, raised when a Cue List click would
/// drop the Cue Editor's unsaved edits (selecting another cue, or deselecting
/// this one). Drawn over the cue column. Esc or a click outside it means keep
/// editing.
fn draw_cue_discard_prompt(
    ctx: &egui::Context,
    snap_state: &mut SnapshotsTabState,
    cue_manager: &Arc<RwLock<CueManager>>,
    cue_column: egui::Rect,
) {
    let Some(target) = snap_state.pending_cue_selection else {
        return;
    };
    #[derive(PartialEq)]
    enum Choice {
        Waiting,
        Discard,
        Keep,
    }
    let mut choice = Choice::Waiting;
    // The cue as stored (the form may hold a half-typed number or name).
    let cue_label = cue_manager
        .try_read()
        .ok()
        .and_then(|mgr| {
            let id = snap_state.selected_cue_id?;
            let cue = mgr.cue_list.cues.iter().find(|c| c.id == id)?;
            Some(if cue.name.trim().is_empty() {
                format!("Cue {}", cue.cue_number)
            } else {
                format!("Cue {} '{}'", cue.cue_number, cue.name)
            })
        })
        .unwrap_or_else(|| "The selected cue".into());

    // Centred on the cue column instead of the window, and no wider than it.
    let id = egui::Id::new("cue_discard_prompt_modal");
    let offset = if cue_column.is_positive() {
        cue_column.center() - ctx.content_rect().center()
    } else {
        egui::Vec2::ZERO
    };
    let width = if cue_column.is_positive() {
        (cue_column.width() - 48.0).clamp(280.0, 440.0)
    } else {
        440.0
    };
    let modal = egui::Modal::new(id)
        .area(egui::Modal::default_area(id).anchor(egui::Align2::CENTER_CENTER, offset))
        .show(ctx, |ui| {
            ui.set_width(width);
            ui.label(
                egui::RichText::new("Discard the cue changes?")
                    .strong()
                    .size(theme::FONT_SIZE_SECTION)
                    .color(theme::ACCENT_AMBER),
            );
            ui.add_space(6.0);
            ui.label(format!(
                "{cue_label} has changes that haven't been saved. {} loses them.",
                if target.is_some() {
                    "Selecting another cue"
                } else {
                    "Deselecting it"
                }
            ));
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                if ui
                    .add(theme::action_button(
                        "Discard changes",
                        theme::ACCENT_RED,
                        egui::Vec2::new(150.0, 28.0),
                    ))
                    .on_hover_text(help(HelpKey::CueDiscardChanges))
                    .clicked()
                {
                    choice = Choice::Discard;
                }
                if ui
                    .add(theme::action_button(
                        "Keep editing",
                        theme::btn_neutral(),
                        egui::Vec2::new(120.0, 28.0),
                    ))
                    .clicked()
                {
                    choice = Choice::Keep;
                }
            });
        });
    if choice == Choice::Waiting && modal.should_close() {
        choice = Choice::Keep;
    }
    match choice {
        Choice::Waiting => {}
        Choice::Keep => snap_state.pending_cue_selection = None,
        Choice::Discard => {
            // The form reloads from the new selection (or blanks) next frame.
            snap_state.pending_cue_selection = None;
            snap_state.cue_edit_dirty = false;
            snap_state.selected_cue_id = target;
        }
    }
}

impl SnapshotsTabState {
    /// Whether the Cue Editor holds edits that aren't in the cue yet.
    pub fn has_cue_edits(&self) -> bool {
        self.cue_edit_dirty
    }
}

/// Draw the Snapshots tab.
#[allow(clippy::too_many_arguments)]
pub fn draw_snapshots_tab(
    ui: &mut egui::Ui,
    snap_state: &mut SnapshotsTabState,
    palettes_ui: &mut PalettesUiState,
    console_state: &Arc<RwLock<ConsoleState>>,
    cue_manager: &Arc<RwLock<CueManager>>,
    palette_manager: &Arc<RwLock<PaletteManager>>,
    snapshot_engine: &Option<Arc<SnapshotEngine>>,
    dirty_tracker: &Arc<RwLock<DirtyTracker>>,
    auto_update_on_recall: &Arc<AtomicBool>,
    sync_direction: &SharedSyncDirection,
    // Retained for call-site compatibility; snapshot sync is now unified on GP
    // OSC and works in every mode, so the mode no longer gates the control.
    _operating_mode: crate::model::operating_mode::OperatingMode,
    cueing: &CueingTarget<'_>,
    connected: &Arc<AtomicBool>,
    trigger_dispatcher: &Arc<crate::console::trigger_dispatcher::TriggerDispatcher>,
    runtime: &tokio::runtime::Handle,
    ui_tx: &std::sync::mpsc::Sender<UiEvent>,
) {
    let is_connected = connected.load(Ordering::Relaxed);

    // Read channel counts for scope template loading + migration.
    let (aux_count, group_count, matrix_count) = if let Ok(st) = console_state.try_read() {
        (
            st.config.aux_output_count,
            st.config.group_output_count,
            st.config.matrix_input_count,
        )
    } else {
        (8, 8, 10) // defaults
    };

    // Retry a contended "Edit Scope…" open for a few frames, so the editor
    // opens with the snapshot's real scope rather than a stale working-scope
    // fallback. Gives up after ~30 frames with a status note.
    if let Some(tries) = snap_state.scope_edit_open_retries {
        if try_open_scope_editor(
            snap_state,
            cue_manager,
            aux_count,
            group_count,
            matrix_count,
        ) {
            snap_state.scope_edit_open_retries = None;
        } else if tries >= 30 {
            snap_state.scope_edit_open_retries = None;
            snap_state.status_message = Some(
                "Console busy — couldn't read the snapshot's scope; try Edit Scope again".into(),
            );
        } else {
            snap_state.scope_edit_open_retries = Some(tries + 1);
            ui.ctx().request_repaint();
        }
    }

    follow_recalled_snapshot(
        snap_state,
        cue_manager,
        aux_count,
        group_count,
        matrix_count,
    );

    // Read current cue ID for highlighting
    let current_cue_id = cue_manager
        .try_read()
        .ok()
        .and_then(|mgr| mgr.current_cue().map(|c| c.id));

    // Three-column layout. Each column scrolls independently; lists inside
    // cards have their own bounded ScrollArea so trailing buttons never get
    // pushed off-screen by a long list.
    // Where the cue column is, for the "discard / keep editing" question.
    let mut cue_column_rect = egui::Rect::NOTHING;
    ui.columns(3, |cols| {
        cue_column_rect = cols[2].max_rect();
        // ── Column 1: Scope + Palettes ──
        egui::ScrollArea::vertical()
            .id_salt("snapshot_col1_scroll")
            .auto_shrink([false, false])
            .show(&mut cols[0], |ui| {
                // Palettes section — the only card in the left column now that
                // Scope has moved into the Snapshots card, so its list fills
                // the full column height.
                theme::card_frame().show(ui, |ui| {
                    draw_palettes_section(
                        ui,
                        palettes_ui,
                        console_state,
                        cue_manager,
                        palette_manager,
                        is_connected,
                        runtime,
                        ui_tx,
                    );
                });
            });

        // ── Column 2: Snapshots ──
        egui::ScrollArea::vertical()
            .id_salt("snapshot_col2_scroll")
            .auto_shrink([false, false])
            .show(&mut cols[1], |ui| {
                    // ── Snapshots card ──
                    theme::card_frame().show(ui, |ui| {
                        // Recall toggles sit next to the section title (laid
                        // out right to left: auto-save is the rightmost).
                        theme::section_heading_with(ui, "Snapshots", |ui| {
                            let mut auto = auto_update_on_recall.load(Ordering::Relaxed);
                            if ui
                                .checkbox(&mut auto, "Auto-save previous on recall")
                                .on_hover_text(help(HelpKey::SnapshotAutoUpdate))
                                .changed()
                            {
                                auto_update_on_recall.store(auto, Ordering::Relaxed);
                            }
                            ui.checkbox(&mut snap_state.select_recalled, "Select recalled")
                                .on_hover_text(help(HelpKey::SnapshotSelectRecalled));
                        });

                        // Scope + kind picker. "Edit Scope…" (moved here from
                        // the old left-column Scope card so scope reads as part
                        // of snapshots, not palettes) sits before the "Apply
                        // scope:" selector it relates to. The selector controls
                        // whether the scope is applied at SAVE time (only
                        // in-scope params stored, current behaviour) or at
                        // RECALL time (all params captured; scope filters at
                        // recall, with the option to "Recall without scope" to
                        // restore the entire saved state in one shot).
                        ui.horizontal(|ui| {
                            // "Edit Scope…" always edits the WORKING scope (used
                            // by the next capture), seeded from the selected
                            // snapshot's scope when one is selected — so you can
                            // tweak that snapshot's scope — otherwise from the
                            // current working scope. OK never writes that
                            // scope to a snapshot; save it deliberately via
                            // the editor's "Save scope to '<snapshot>'" button
                            // or by recapturing. (OK does save cell values edited
                            // with a right-click in the editor.)
                            // Not while the window is open: it keeps its
                            // session (and what Cancel goes back to) until
                            // it is closed.
                            let scope_open = snap_state.scope_editor.window_open;
                            if theme::row_action_button(
                                ui,
                                "Edit Scope…",
                                theme::ACCENT_BLUE,
                                110.0,
                                !scope_open,
                                if scope_open {
                                    help(HelpKey::ScopeEditOpen)
                                } else {
                                    help(HelpKey::SnapshotEditScope)
                                },
                            ) && !try_open_scope_editor(
                                snap_state,
                                cue_manager,
                                aux_count,
                                group_count,
                                matrix_count,
                            ) {
                                // Seed read was contended — retry next frames
                                // rather than open with a stale working scope.
                                snap_state.scope_edit_open_retries = Some(0);
                            }
                            ui.add_space(8.0);
                            theme::row_label(ui, "Apply scope:", theme::label_color());
                            ui.radio_value(
                                &mut snap_state.pending_kind,
                                SnapshotKind::ApplyOnSave,
                                "On save",
                            )
                            .on_hover_text(help(HelpKey::SnapshotApplyScope));
                            ui.radio_value(
                                &mut snap_state.pending_kind,
                                SnapshotKind::ApplyOnRecall,
                                "On recall",
                            )
                            .on_hover_text(help(HelpKey::SnapshotApplyScope));
                        });
                        // Scope selection summary (was in the Scope card). The
                        // top-level "Clear" is intentionally gone — the scope
                        // editor window has its own Clear where the effect is
                        // visible.
                        let scope_count = snap_state.scope_editor.selection_count();
                        let scope_channels = snap_state.scope_editor.channel_paths.len();
                        ui.horizontal(|ui| {
                            // The show's safe, right under "Edit Scope…": red
                            // while it holds parameters back from recalls, and
                            // the switch to compare a recall with and without
                            // it. Here rather than on the row above, which has
                            // no room left in a 1280 px window. Fixed width in
                            // every state so the line never shifts.
                            draw_safe_switch(ui, &mut snap_state.scope_editor);
                            ui.label(
                                egui::RichText::new(format!(
                                    "{scope_count} parameter{} selected across {scope_channels} channel{}",
                                    if scope_count == 1 { "" } else { "s" },
                                    if scope_channels == 1 { "" } else { "s" },
                                ))
                                .color(theme::label_weak())
                                .small(),
                            );
                        });

                        // Capture controls. ApplyOnRecall doesn't need a
                        // populated scope (the whole state is captured) so
                        // the selection-count gate only applies to ApplyOnSave.
                        // When a snapshot is selected, mirror its name into the
                        // capture "Name:" field so it can be edited in place
                        // (Enter renames). Cleared to a blank capture field when
                        // the selection clears. Acts only on a change of the
                        // selected id so it never clobbers an in-progress edit.
                        if snap_state.selected_snapshot_id != snap_state.name_field_snapshot {
                            if let Some(id) = snap_state.selected_snapshot_id {
                                if let Ok(mgr) = cue_manager.try_read() {
                                    if let Some(s) = mgr.snapshots.get(&id) {
                                        snap_state.new_snapshot_name = s.name.clone();
                                        // Seed the "Apply scope" radio too, so
                                        // Re-capture keeps the kind unless the
                                        // operator changes it on purpose.
                                        snap_state.pending_kind = s.kind;
                                    }
                                    snap_state.name_field_snapshot = Some(id);
                                }
                            } else {
                                snap_state.new_snapshot_name.clear();
                                snap_state.name_field_snapshot = None;
                            }
                        }

                        // Fetch the selected snapshot's kind AND the count of
                        // cues that recall it with a scope override (which mask
                        // snapshot scope edits) in one read.
                        let selected_info: Option<(SnapshotKind, usize)> = snap_state
                            .selected_snapshot_id
                            .and_then(|id| {
                                cue_manager.try_read().ok().and_then(|mgr| {
                                    mgr.snapshots.get(&id).map(|s| {
                                        (s.kind, mgr.cues_with_scope_override_for(id).len())
                                    })
                                })
                            });
                        let selected_kind: Option<SnapshotKind> =
                            selected_info.map(|(kind, _)| kind);
                        let override_cue_count: usize =
                            selected_info.map(|(_, n)| n).unwrap_or(0);
                        // Re-capture converts the snapshot when the "Apply
                        // scope" radio differs from its stored kind.
                        let kind_change: Option<(SnapshotKind, SnapshotKind)> = selected_kind
                            .filter(|k| *k != snap_state.pending_kind)
                            .map(|k| (k, snap_state.pending_kind));
                        // Converting to On save with nothing in scope would
                        // store an empty snapshot — block it.
                        let recapture_blocked = matches!(
                            kind_change,
                            Some((_, SnapshotKind::ApplyOnSave))
                        ) && snap_state.scope_editor.selection_count() == 0;
                        let has_selection = snap_state.selected_snapshot_id.is_some();

                        // Name row: Capture Now (new snapshot) and Re-capture
                        // (overwrite the selected one) side by side. Returns
                        // Re-capture's left edge so the export buttons on the
                        // next row can line up under it.
                        let recapture_x = ui.horizontal(|ui| {
                            theme::row_label(ui, "Name:", theme::label_color());
                            let name_resp = theme::padded_text_edit_sized(
                                ui,
                                &mut snap_state.new_snapshot_name,
                                220.0,
                                theme::ROW_H,
                                true,
                                "",
                            );
                            // Enter renames the selected snapshot (if one is
                            // selected); "Capture Now" still creates a NEW
                            // snapshot from the field text.
                            if name_resp.lost_focus()
                                && ui.input(|i| i.key_pressed(egui::Key::Enter))
                            {
                                if let Some(id) = snap_state.selected_snapshot_id {
                                    let name = snap_state.new_snapshot_name.clone();
                                    let cue_mgr = cue_manager.clone();
                                    runtime.spawn(async move {
                                        cue_mgr.write().await.rename_snapshot(id, name);
                                    });
                                    snap_state.status_message = Some("Renamed snapshot".into());
                                }
                            }

                            let scope_required = matches!(
                                snap_state.pending_kind,
                                SnapshotKind::ApplyOnSave
                            );
                            let scope_ok = !scope_required
                                || snap_state.scope_editor.selection_count() > 0;
                            let blocked = capture_blocked(console_state, snapshot_engine);
                            let can_capture = is_connected
                                && blocked.is_none()
                                && !snap_state.new_snapshot_name.is_empty()
                                && scope_ok;

                            if theme::row_action_button(
                                ui,
                                "Capture Now",
                                theme::ACCENT_GREEN,
                                110.0,
                                can_capture,
                                blocked.map_or_else(|| help(HelpKey::SnapshotCaptureNow), Into::into),
                            ) {
                                capture_snapshot(
                                    snap_state,
                                    console_state,
                                    cue_manager,
                                    dirty_tracker,
                                    runtime,
                                    ui_tx,
                                );
                            }

                            let recapture_x = ui.cursor().min.x;
                            if theme::row_long_press_button_hover(
                                ui,
                                "Re-capture",
                                theme::ACCENT_BLUE,
                                85.0,
                                has_selection
                                    && is_connected
                                    && blocked.is_none()
                                    && !recapture_blocked,
                                match blocked {
                                    Some(reason) => reason.to_string(),
                                    None => theme::long_press_hover(help(HelpKey::SnapshotRecapture)),
                                },
                            ) {
                                recapture_snapshot(snap_state, console_state, cue_manager, dirty_tracker, runtime, ui_tx);
                            }
                            recapture_x
                        })
                        .inner;

                        // Two columns under the Name row. Left: Recall / Recall full /
                        // Delete, then Undo + pacing. Right: the cueing-system export
                        // buttons (QLab or Go.dot) stacked under Re-capture.
                        // The "Recall full" button is only meaningful for ApplyOnRecall
                        // snapshots — ApplyOnSave snapshots already filtered at capture
                        // time, so the stored data IS the scope and there's nothing extra
                        // to recall. The button is greyed out (with a tooltip) when the
                        // selected snapshot is ApplyOnSave.
                        ui.add_space(4.0);
                        // The export column starts under Re-capture, pulled left
                        // if the card is too narrow for it there. Worked out
                        // first so the left column can keep out of its way: a
                        // long Undo label used to push past it and squeeze the
                        // column to one letter per line.
                        let col_w = if cueing.system == CueingSystem::GoDot { 170.0 } else { 140.0 };
                        let col_x = recapture_x.min(ui.max_rect().right() - col_w);
                        ui.horizontal_top(|ui| {
                            ui.vertical(|ui| {
                                ui.horizontal(|ui| {
                            let engine_ready = snapshot_engine.is_some() && is_connected;

                            if theme::row_action_button(
                                ui,
                                "Recall",
                                theme::ACCENT_GREEN,
                                70.0,
                                has_selection && engine_ready,
                                help(HelpKey::SnapshotRecall),
                            ) {
                                recall_selected_snapshot(
                                    snap_state,
                                    cue_manager,
                                    palette_manager,
                                    snapshot_engine,
                                    runtime,
                                    ui_tx,
                                    /* ignore_scope */ false,
                                );
                            }

                            let can_recall_no_scope = matches!(selected_kind, Some(SnapshotKind::ApplyOnRecall));
                            // Long-press (hold to confirm) — recalling the full
                            // state overrides the snapshot's scope, so it's
                            // guarded. When it's unavailable for the current
                            // selection, hovering explains why.
                            let recall_full_hover = if !can_recall_no_scope && has_selection {
                                help(HelpKey::SnapshotRecallNoScopeReq).to_string()
                            } else {
                                help(HelpKey::LongPressConfirm)
                                    .replace("{ms}", &theme::LONG_PRESS_DURATION_MS.to_string())
                            };
                            if theme::row_long_press_button_hover(
                                ui,
                                "Recall full",
                                theme::ACCENT_AMBER,
                                90.0,
                                has_selection && engine_ready && can_recall_no_scope,
                                recall_full_hover,
                            ) {
                                recall_selected_snapshot(
                                    snap_state,
                                    cue_manager,
                                    palette_manager,
                                    snapshot_engine,
                                    runtime,
                                    ui_tx,
                                    /* ignore_scope */ true,
                                );
                            }

                            if theme::row_long_press_button(
                                ui,
                                "Delete",
                                theme::ACCENT_RED,
                                70.0,
                                has_selection,
                            ) {
                                if let Some(id) = snap_state.selected_snapshot_id {
                                    let cue_mgr = cue_manager.clone();
                                    let pmgr = palette_manager.clone();
                                    runtime.spawn(async move {
                                        cue_mgr.write().await.remove_snapshot(id);
                                        // Drop back-references from every palette so the
                                        // "Linked Snapshots" UI count stays accurate. Recall
                                        // doesn't depend on this list (the forward direction
                                        // is on the snapshot itself, which is now gone), but
                                        // the palette detail pane reads it for display.
                                        pmgr.write().await.unlink_all_from_snapshot(id);
                                    });
                                    snap_state.selected_snapshot_id = None;
                                    snap_state.status_message = Some("Snapshot deleted".into());
                                }
                            }
                                });

                                // ── Undo + pacing ──
                                ui.add_space(2.0);
                                ui.horizontal(|ui| {
                            let engine_ready = snapshot_engine.is_some() && is_connected;
                            let has_undo = snapshot_engine.as_ref().map(|e| e.has_undo()).unwrap_or(false);
                            let undo_label = snapshot_engine
                                .as_ref()
                                .and_then(|e| e.undo_label())
                                .unwrap_or_else(|| "Undo".to_string());

                            // Room before the export column, less a gap and the
                            // button's padding: a longer label is shortened, and
                            // the hover gives it in full.
                            let undo_room = col_x - ui.cursor().min.x - EXPORT_COLUMN_GAP - 24.0;
                            let font_id = egui::TextStyle::Button.resolve(ui.style());
                            let shown_label = fit_text(ui, &undo_label, &font_id, undo_room);
                            let undo_hover = if shown_label == undo_label {
                                theme::long_press_hover(help(HelpKey::SnapshotUndo))
                            } else {
                                format!(
                                    "{undo_label}\n\n{}",
                                    theme::long_press_hover(help(HelpKey::SnapshotUndo))
                                )
                            };
                            if theme::row_long_press_button_hover(
                                ui,
                                &shown_label,
                                theme::ACCENT_AMBER,
                                160.0,
                                has_undo && engine_ready,
                                undo_hover,
                            ) {
                                if let Some(engine) = snapshot_engine.clone() {
                                    let tx = ui_tx.clone();
                                    runtime.spawn(async move {
                                        if let Some(result) = engine.undo_recall().await {
                                            let _ = tx.send(UiEvent::SnapshotCaptured {
                                                name: format!("Undo complete ({} params sent)", result.parameters_sent),
                                                param_count: result.parameters_sent,
                                            });
                                        }
                                    });
                                    snap_state.status_message = Some("Undoing...".into());
                                }
                            }

                            // Pacing now lives in Setup → Advanced…
                            // (single shared setting that also paces
                            // macro OSC sends). Surface the live value
                            // here so operators who used to tune it
                            // from this tab can still see it — when it
                            // fits before the export column.
                            let pace = snapshot_engine
                                .as_ref()
                                .map(|e| e.pace_us())
                                .unwrap_or(0);
                            let pacing = format!("Pacing: {pace} μs (Setup → Advanced…)");
                            let small = egui::TextStyle::Small.resolve(ui.style());
                            let pacing_w = ui
                                .painter()
                                .layout_no_wrap(pacing.clone(), small, egui::Color32::WHITE)
                                .size()
                                .x;
                            let pacing_room =
                                col_x - ui.cursor().min.x - 16.0 - EXPORT_COLUMN_GAP;
                            if pacing_w <= pacing_room {
                                ui.add_space(16.0);
                                ui.label(
                                    egui::RichText::new(pacing)
                                        .small()
                                        .color(theme::label_weak()),
                                );
                            }
                                });
                            });

                            // ── Phase D: cueing-system export buttons ──
                            // The column at `col_x` (see above), never over the
                            // left column.
                            let gap = col_x - ui.cursor().min.x;
                            if gap > 0.0 {
                                ui.add_space(gap);
                            }
                            ui.vertical(|ui| {
                                if cueing.system == CueingSystem::GoDot {
                                    draw_godot_export_buttons(
                                        ui, snap_state, console_state, cue_manager, palette_manager,
                                        cueing, has_selection, runtime, ui_tx,
                                    );
                                } else {
                                    draw_qlab_export_buttons(
                                        ui, snap_state, console_state, cue_manager, palette_manager,
                                        cueing, has_selection, runtime, ui_tx,
                                    );
                                }
                            });
                        });

                        // Say what Re-capture will do to the snapshot's kind.
                        if let Some((_, to)) = kind_change {
                            let msg = match (to, recapture_blocked) {
                                (SnapshotKind::ApplyOnSave, true) => {
                                    "Select scope parameters to convert this snapshot to 'On save'."
                                }
                                (SnapshotKind::ApplyOnSave, false) => {
                                    "⚠ Re-capture will convert this snapshot to 'On save': \
                                     parameters outside the scope are discarded"
                                }
                                (SnapshotKind::ApplyOnRecall, _) => {
                                    "Re-capture will convert this snapshot to 'On recall' \
                                     (captures the whole console state)"
                                }
                            };
                            ui.add_space(2.0);
                            ui.label(
                                egui::RichText::new(msg)
                                    .color(theme::ACCENT_AMBER)
                                    .small(),
                            );
                        }

                        // Warn when cues recall this snapshot with a scope
                        // override — editing the snapshot's scope won't change
                        // what those cues recall (the override wins).
                        if override_cue_count > 0 {
                            ui.add_space(2.0);
                            ui.label(
                                egui::RichText::new(format!(
                                    "⚠ {override_cue_count} cue(s) recall this snapshot with a \
                                     scope override — snapshot scope edits won't affect them"
                                ))
                                .small()
                                .color(theme::ACCENT_AMBER),
                            )
                            .on_hover_text(help(HelpKey::ScopeOverrideMasksEdit));
                        }

                        // Scope hint — rendered just above the list (the last
                        // thing in the card) so when it appears it only pushes
                        // the list down, never the capture / recall controls.
                        // (The disconnected hint itself is a bottom-anchored
                        // banner in `app.rs`, same pattern as the Gangs tab.)
                        if is_connected
                            && matches!(snap_state.pending_kind, SnapshotKind::ApplyOnSave)
                            && snap_state.scope_editor.selection_count() == 0
                        {
                            ui.add_space(4.0);
                            ui.label(egui::RichText::new("Select scope parameters to capture (or switch to 'On recall').").color(theme::label_weak()))
                                .on_hover_help_inline(HelpKey::SnapshotInfoScopeHint);
                        }

                        ui.add_space(6.0);
                        draw_snapshot_sort_row(ui, snap_state);
                        ui.add_space(2.0);

                        // Snapshot list — kept at the bottom of the card so
                        // adding or removing snapshots never shifts the
                        // capture / recall controls above it.
                        // The list is the last item in the card; fill the
                        // remaining column height, reserving room for the
                        // status line below the card / a future footer.
                        let list_height = (ui.available_height() - LIST_BOTTOM_RESERVE)
                            .max(LIST_MIN_HEIGHT);
                        // Same busy-lock guard as the Cue List: a recall or a
                        // capture holds the cue-manager write lock, and an
                        // empty frame would let egui snap the list back to
                        // the top. Hold last frame's height instead.
                        let content_h_id = egui::Id::new("snapshot_list_scroll_content_h");
                        let last_content_h: f32 =
                            ui.ctx().data(|d| d.get_temp(content_h_id)).unwrap_or(0.0);
                        egui::ScrollArea::vertical()
                            .id_salt("snapshot_list_scroll")
                            .max_height(list_height)
                            .show(ui, |ui| {
                                let Ok(mgr) = cue_manager.try_read() else {
                                    ui.allocate_space(egui::vec2(
                                        ui.available_width(),
                                        last_content_h,
                                    ));
                                    ui.ctx().request_repaint();
                                    return;
                                };
                                let top = ui.min_rect().top();
                                {
                                    let mut snapshots: Vec<_> = mgr.snapshots.values().collect();
                                    sort_snapshots(&mut snapshots, snap_state.snapshot_sort);
                                    // The time shown is the one the list is
                                    // sorted by (creation or last change).
                                    let show_created =
                                        snap_state.snapshot_sort.key == SnapshotSortKey::Created;

                                    for snap in snapshots {
                                        let selected = snap_state.selected_snapshot_id == Some(snap.id);
                                        let bg = if selected { theme::bg_elevated() } else { theme::bg_panel() };

                                        let kind_label = match snap.kind {
                                            SnapshotKind::ApplyOnSave => "scope: save",
                                            SnapshotKind::ApplyOnRecall => "scope: recall",
                                        };
                                        let kind_color = match snap.kind {
                                            SnapshotKind::ApplyOnSave => theme::btn_neutral(),
                                            SnapshotKind::ApplyOnRecall => theme::ACCENT_BLUE,
                                        };
                                        let stored = snap.data.parameter_count();
                                        let time = fmt_snapshot_time(if show_created {
                                            snap.created_at
                                        } else {
                                            snap.modified_at
                                        });
                                        // "On save" stored only its scope, so
                                        // every value is recalled. "On recall"
                                        // stored everything and its scope picks
                                        // what a recall sends: show both.
                                        let (meta, meta_hover) = match snap.kind {
                                            SnapshotKind::ApplyOnSave => {
                                                (format!("{stored} params  {time}"), None)
                                            }
                                            SnapshotKind::ApplyOnRecall => {
                                                let in_scope =
                                                    cached_in_scope_count(&mut snap_state.in_scope_counts, snap);
                                                (
                                                    format!("{in_scope} of {stored} params  {time}"),
                                                    Some(format!(
                                                        "{in_scope} of the {stored} captured parameters \
                                                         are in this snapshot's scope: Recall sends \
                                                         those. Recall full sends all {stored}."
                                                    )),
                                                )
                                            }
                                        };
                                        // Whole row in one fixed-height band:
                                        // meta + badge pinned right, name fills
                                        // the rest (truncated, so a long name
                                        // can't wrap and break the baseline).
                                        let row_resp = egui::Frame::new()
                                            .fill(bg)
                                            .stroke(if selected {
                                                egui::Stroke::new(1.0, theme::ACCENT_BLUE)
                                            } else {
                                                egui::Stroke::NONE
                                            })
                                            .corner_radius(4.0)
                                            .inner_margin(egui::Margin::symmetric(8, 4))
                                            .show(ui, |ui| {
                                                let w = ui.available_width();
                                                ui.allocate_ui_with_layout(
                                                    egui::vec2(w, 22.0),
                                                    egui::Layout::right_to_left(egui::Align::Center),
                                                    |ui| {
                                                        ui.spacing_mut().item_spacing.x = 8.0;
                                                        // Meta + badge pinned right; the name fills the
                                                        // remaining width on the LEFT (explicit cell so
                                                        // it doesn't hug the badge). Name and meta use
                                                        // the same body font size, centred in the band,
                                                        // so they share one baseline.
                                                        let meta_resp = ui.label(
                                                            egui::RichText::new(meta)
                                                                .color(theme::label_weak()),
                                                        );
                                                        if let Some(hover) = &meta_hover {
                                                            meta_resp.on_hover_text(hover);
                                                        }
                                                        theme::colored_badge(ui, kind_label, kind_color);
                                                        let name_w = ui.available_width();
                                                        ui.allocate_ui_with_layout(
                                                            egui::vec2(name_w, 22.0),
                                                            egui::Layout::left_to_right(egui::Align::Center),
                                                            |ui| {
                                                                ui.add(
                                                                    egui::Label::new(
                                                                        egui::RichText::new(&snap.name)
                                                                            .strong()
                                                                            .color(theme::label_color()),
                                                                    )
                                                                    .truncate(),
                                                                );
                                                            },
                                                        );
                                                    },
                                                );
                                            })
                                            .response;

                                        if selected && snap_state.scroll_to_selected_snapshot {
                                            row_resp.scroll_to_me(None);
                                            snap_state.scroll_to_selected_snapshot = false;
                                        }
                                        if row_resp.interact(egui::Sense::click()).clicked() {
                                            // Toggle: clicking the selected row deselects it.
                                            snap_state.selected_snapshot_id =
                                                if snap_state.selected_snapshot_id == Some(snap.id) {
                                                    None
                                                } else {
                                                    Some(snap.id)
                                                };
                                        }
                                        ui.add_space(1.0);
                                    }

                                    if mgr.snapshots.is_empty() {
                                        ui.label(egui::RichText::new("No snapshots yet.").color(theme::label_weak()))
                                            .on_hover_help_inline(HelpKey::SnapshotInfoEmpty);
                                    }
                                }
                                let content_h = ui.min_rect().bottom() - top;
                                ui.ctx().data_mut(|d| d.insert_temp(content_h_id, content_h));
                            });
                    });

                    // Status message
                    if let Some(msg) = &snap_state.status_message {
                        ui.add_space(4.0);
                        let resp = ui.colored_label(theme::TEXT_WARNING, &msg.text);
                        if let Some(key) = msg.help {
                            resp.on_hover_help_inline(key);
                        }
                    }
            });

        // ── Column 3: Cue List + reserved Cue Editor slot ──
        egui::ScrollArea::vertical()
            .id_salt("snapshot_col3_scroll")
            .auto_shrink([false, false])
            .show(&mut cols[2], |ui| {
                // Cue Editor card — the single add/edit panel (the old
                // separate "Add Cue" card was merged in). The same fields
                // compose a NEW cue when nothing is selected and edit the
                // selected cue otherwise. First card in the column so the Cue
                // List below can grow.
                theme::card_frame().show(ui, |ui| {
                    let has_selection = snap_state.selected_cue_id.is_some();
                    // Same lock-busy guard as the Cue List below: if the cue
                    // manager is being written (a Save just went out), hold the
                    // card at last frame's height rather than collapsing it for
                    // a frame, which would shove the list up and back down.
                    let editor_h_id = egui::Id::new("cue_editor_card_content_h");
                    let editor_top = ui.cursor().top();
                    let Ok(mgr) = cue_manager.try_read() else {
                        let h: f32 =
                            ui.ctx().data(|d| d.get_temp(editor_h_id)).unwrap_or(0.0);
                        ui.allocate_space(egui::vec2(ui.available_width(), h));
                        ui.ctx().request_repaint();
                        return;
                    };
                    {
                        // Keep the editing buffers in sync with the selection:
                        // load a selected cue's fields; blank them once when the
                        // selection clears so the form is ready to compose a new
                        // cue (guarded on last_edited so in-progress typing for a
                        // new cue isn't wiped every frame).
                        match snap_state.selected_cue_id {
                            Some(cue_id) => {
                                if let Some(cue) =
                                    mgr.cue_list.cues.iter().find(|c| c.id == cue_id)
                                {
                                    if snap_state.last_edited_cue_id != Some(cue_id) {
                                        snap_state.editing_cue_number =
                                            format!("{}", cue.cue_number);
                                        snap_state.editing_cue_name = cue.name.clone();
                                        snap_state.editing_local_snapshot = cue.snapshot_id;
                                        snap_state.editing_console_snapshot = cue
                                            .console_snapshot
                                            .map(|n| n.to_string())
                                            .unwrap_or_default();
                                        snap_state.editing_scope_override_enabled =
                                            cue.scope_override.is_some();
                                        snap_state.editing_scope_template_id =
                                            cue.scope_override.as_ref().map(|s| s.id);
                                        snap_state.editing_cue_notes = cue.notes.clone();
                                        snap_state.editing_triggers = cue
                                            .triggers
                                            .iter()
                                            .map(TriggerEditRow::from_trigger)
                                            .collect();
                                        snap_state.last_edited_cue_id = Some(cue_id);
                                    }
                                }
                            }
                            None => {
                                // Blank the form once on deselect, then drop the
                                // guard so the buffers aren't wiped every frame
                                // (which would make composing a new cue
                                // impossible — typing would vanish each repaint).
                                if snap_state.last_edited_cue_id.is_some() {
                                    clear_cue_editor(snap_state);
                                    snap_state.last_edited_cue_id = None;
                                }
                            }
                        }

                        // Parse the current buffers for the Add gate + handler.
                        // A cue needs a number plus at least one target: a local
                        // snapshot, a console row, or an external trigger.
                        let parsed_num = parse_finite_f32(&snap_state.editing_cue_number);
                        let cs_trim = snap_state.editing_console_snapshot.trim();
                        let parsed_row: Option<i32> =
                            if cs_trim.is_empty() { None } else { cs_trim.parse().ok() };
                        let cs_valid = cs_trim.is_empty() || parsed_row.is_some();
                        let can_add = parsed_num.is_some()
                            && cs_valid
                            && (parsed_row.is_some()
                                || snap_state.editing_local_snapshot.is_some()
                                || !snap_state.editing_triggers.is_empty());

                        // True when the editing buffer differs from the stored
                        // cue — drives whether the heading shows a Save button.
                        let dirty = snap_state
                            .selected_cue_id
                            .and_then(|id| mgr.cue_list.cues.iter().find(|c| c.id == id))
                            .map(|cue| {
                                snap_state.editing_cue_number != format!("{}", cue.cue_number)
                                    || snap_state.editing_cue_name != cue.name
                                    || snap_state.editing_local_snapshot != cue.snapshot_id
                                    || snap_state.editing_console_snapshot
                                        != cue
                                            .console_snapshot
                                            .map(|n| n.to_string())
                                            .unwrap_or_default()
                                    || snap_state.editing_scope_override_enabled
                                        != cue.scope_override.is_some()
                                    || snap_state.editing_scope_template_id
                                        != cue.scope_override.as_ref().map(|s| s.id)
                                    || snap_state.editing_cue_notes != cue.notes
                                    || snap_state
                                        .editing_triggers
                                        .iter()
                                        .map(TriggerEditRow::to_trigger)
                                        .collect::<Vec<_>>()
                                        != cue.triggers
                            })
                            .unwrap_or(false);
                        snap_state.cue_edit_dirty = dirty;

                        // Heading row: title, then right-aligned actions. Left→
                        // right they read [Save?] [Add Cue] [Delete] — Add sits
                        // just left of Delete. Save appears only while a selected
                        // cue has unsaved edits; Add is enabled once the form
                        // describes a valid cue; Delete needs a selection.
                        let mut save_clicked = false;
                        let mut add_clicked = false;
                        let mut delete_clicked = false;
                        ui.horizontal(|ui| {
                            theme::row_spacer(ui);
                            ui.label(
                                egui::RichText::new("Cue Editor")
                                    .size(theme::FONT_SIZE_SECTION)
                                    .strong()
                                    .color(theme::label_color()),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    delete_clicked = theme::row_long_press_button(
                                        ui,
                                        "Delete",
                                        theme::ACCENT_RED,
                                        70.0,
                                        has_selection,
                                    );
                                    add_clicked = theme::row_action_button(
                                        ui,
                                        "Add Cue",
                                        theme::ACCENT_GREEN,
                                        90.0,
                                        can_add,
                                        help(HelpKey::CueAdd),
                                    );
                                    if has_selection && dirty {
                                        save_clicked = theme::row_action_button(
                                            ui,
                                            "Save Cue Changes",
                                            theme::ACCENT_GREEN,
                                            150.0,
                                            true,
                                            help(HelpKey::CueSaveChanges),
                                        );
                                    }
                                },
                            );
                        });
                        ui.add_space(2.0);
                        let underline_w = ui.available_width();
                        let (rect, _) = ui
                            .allocate_exact_size(egui::vec2(underline_w, 1.0), egui::Sense::hover());
                        ui.painter().rect_filled(rect, 0.0, theme::border_subtle());
                        ui.add_space(6.0);

                        // Form — always editable: a blank form composes a new
                        // cue; Add / Save commit it.
                        {
                            // 2-column label|control form. row_label sizes each
                            // label cell to ROW_H (centred); the combo cells use
                            // row_combo so they match.
                            egui::Grid::new("cue_editor_grid")
                                .num_columns(2)
                                .spacing([12.0, 10.0])
                                .show(ui, |ui| {
                                    theme::row_label(ui, "Cue #:", theme::label_color());
                                    theme::padded_text_edit_sized(
                                        ui,
                                        &mut snap_state.editing_cue_number,
                                        70.0,
                                        theme::ROW_H,
                                        true,
                                        "",
                                    )
                                    .on_hover_text(help(HelpKey::CueNumber));
                                    ui.end_row();

                                    theme::row_label(ui, "Name:", theme::label_color());
                                    theme::padded_text_edit_sized(
                                        ui,
                                        &mut snap_state.editing_cue_name,
                                        140.0,
                                        theme::ROW_H,
                                        true,
                                        "",
                                    )
                                    .on_hover_text(help(HelpKey::CueName));
                                    ui.end_row();

                                    theme::row_label(ui, "Local snapshot:", theme::label_color());
                                    let snaps = sorted_snapshot_list(&mgr);
                                    theme::row_combo(ui, 0, |ui| {
                                        filtered_snapshot_combo(
                                            ui,
                                            "cue_editor_local_snapshot",
                                            140.0,
                                            &mut snap_state.editing_local_snapshot,
                                            &mut snap_state.cue_editor_snap_filter,
                                            &snaps,
                                        );
                                    });
                                    ui.end_row();

                                    theme::row_label(ui, "Console snapshot:", theme::label_color());
                                    // Console-snapshot field + the bulk "Shift…"
                                    // action (moved here from the old Add card so
                                    // it sits by the console-row field it acts on).
                                    ui.horizontal(|ui| {
                                        theme::padded_text_edit_sized(
                                            ui,
                                            &mut snap_state.editing_console_snapshot,
                                            70.0,
                                            theme::ROW_H,
                                            true,
                                            "none",
                                        )
                                        .on_hover_text(help(HelpKey::CueConsoleRow));
                                        ui.add_space(6.0);
                                        let shift_resp = ui
                                            .scope(|ui| {
                                                ui.spacing_mut().button_padding =
                                                    egui::Vec2::new(12.0, 4.0);
                                                ui.add(theme::action_button(
                                                    "Shift console snapshots…",
                                                    theme::btn_neutral(),
                                                    egui::Vec2::new(190.0, theme::ROW_H),
                                                ))
                                            })
                                            .inner
                                            .on_hover_text(help(HelpKey::SnapshotBulkShift));
                                        if shift_resp.clicked() {
                                            snap_state.shift_modal_open = true;
                                            snap_state.shift_status = None;
                                        }
                                    });
                                    ui.end_row();
                                });

                            // Checkbox + template selector on one row. The
                            // row_spacer pins it to ROW_H so toggling the
                            // override (which shows/hides the combo) doesn't
                            // shift the Notes field below it.
                            ui.horizontal(|ui| {
                                theme::row_spacer(ui);
                                ui.checkbox(&mut snap_state.editing_scope_override_enabled, "Scope Override").on_hover_text(help(HelpKey::SnapshotScopeOverride));
                                if snap_state.editing_scope_override_enabled {
                                    ui.add_space(8.0);
                                    let current_name = snap_state.editing_scope_template_id
                                        .and_then(|id| mgr.scope_templates.get(&id))
                                        .map(|t| t.name.clone())
                                        .unwrap_or_else(|| "(select)".into());
                                    theme::row_combo(ui, 0, |ui| {
                                        let combo = egui::ComboBox::from_id_salt("scope_override_selector")
                                            .selected_text(&current_name)
                                            .width(140.0)
                                            .height(320.0)
                                            .show_ui(ui, |ui| {
                                                for tmpl in mgr.scope_templates.values() {
                                                    if ui.selectable_label(
                                                        snap_state.editing_scope_template_id == Some(tmpl.id),
                                                        &tmpl.name,
                                                    ).clicked() {
                                                        snap_state.editing_scope_template_id = Some(tmpl.id);
                                                    }
                                                }
                                            });
                                        combo
                                            .response
                                            .on_hover_text(help(HelpKey::SnapshotScopeOverrideTemplate));
                                    });
                                }
                            });
                            ui.label("Notes:");
                            ui.add(
                                egui::TextEdit::multiline(&mut snap_state.editing_cue_notes)
                                    .desired_rows(2)
                                    .desired_width(f32::INFINITY),
                            );

                            // External triggers (QLab / LiveProfessor / MIDI).
                            ui.add_space(6.0);
                            let targets: Vec<OscTarget> =
                                mgr.osc_targets.values().cloned().collect();
                            let user_templates: Vec<TriggerTemplate> =
                                mgr.trigger_templates.values().cloned().collect();
                            // Cap the trigger rows so a long list scrolls in
                            // place instead of pushing the Cue List below
                            // off the screen.
                            let rows_max_h = (ui.available_height() - TRIGGERS_KEEP_FOR_CUE_LIST)
                                .max(TRIGGER_ROWS_MIN_HEIGHT);
                            let actions = draw_external_triggers(
                                ui,
                                &mut snap_state.editing_triggers,
                                &targets,
                                &user_templates,
                                rows_max_h,
                                snap_state.trigger_test_pending,
                                snap_state.trigger_test_result.as_ref(),
                            );
                            if let Some(tmpl) = actions.save_template {
                                let cue_mgr = cue_manager.clone();
                                runtime.spawn(async move {
                                    cue_mgr.write().await.add_trigger_template(tmpl);
                                });
                                snap_state.status_message = Some("Saved trigger template".into());
                            }
                            if let Some((row_id, trig)) = actions.test {
                                // "This snapshot's cue" for a Go.dot test: the
                                // local snapshot picked in the form.
                                let godot_cue_id = snap_state
                                    .editing_local_snapshot
                                    .and_then(|id| mgr.snapshots.get(&id))
                                    .and_then(|snap| snap.godot_cue_id.clone());
                                snap_state.trigger_test_pending = Some(row_id);
                                snap_state.trigger_test_result = None;
                                let dispatcher = trigger_dispatcher.clone();
                                let tx = ui_tx.clone();
                                let repaint = ui.ctx().clone();
                                runtime.spawn(async move {
                                    let result =
                                        dispatcher.test(&trig, godot_cue_id.as_deref()).await;
                                    let _ = tx.send(UiEvent::TriggerTested { row_id, result });
                                    repaint.request_repaint();
                                });
                            }
                        }

                        // ── Add: build a new cue from the current form ──
                        if add_clicked {
                            let scope_override = chosen_scope_override(snap_state, &mgr);
                            if let Err(message) = scope_override {
                                snap_state.status_message = Some(message);
                            } else if let Some(num) = parsed_num {
                                let name = if snap_state.editing_cue_name.trim().is_empty() {
                                    format!("Cue {num}")
                                } else {
                                    snap_state.editing_cue_name.trim().to_string()
                                };
                                let mut cue = Cue::new(num, name);
                                cue.console_snapshot = parsed_row;
                                cue.snapshot_id = snap_state.editing_local_snapshot;
                                cue.scope_override = scope_override.unwrap_or_default();
                                cue.triggers = snap_state
                                    .editing_triggers
                                    .iter()
                                    .map(TriggerEditRow::to_trigger)
                                    .collect();
                                cue.notes = snap_state.editing_cue_notes.clone();
                                let cue_mgr = cue_manager.clone();
                                runtime.spawn(async move {
                                    cue_mgr.write().await.add_cue(cue);
                                });
                                // Reset to a blank form for the next new cue.
                                snap_state.selected_cue_id = None;
                                snap_state.last_edited_cue_id = None;
                                snap_state.cue_edit_dirty = false;
                                clear_cue_editor(snap_state);
                                snap_state.status_message =
                                    Some(format!("Added cue {num}").into());
                            }
                        }

                        // ── Save: apply edits (incl. rename) to selected cue ──
                        if save_clicked {
                            if let Some(cue_id) = snap_state.selected_cue_id {
                                let parsed_num = parse_finite_f32(&snap_state.editing_cue_number);
                                let row_text = snap_state.editing_console_snapshot.trim();
                                let parsed_row: Option<i32> = row_text.parse().ok();
                                let bad_row = !row_text.is_empty() && parsed_row.is_none();
                                // Keep the existing name when the field is
                                // blank (None leaves cue.name untouched) so Save
                                // can't silently un-name a cue — mirroring Add,
                                // which never creates a nameless cue.
                                let name = {
                                    let n = snap_state.editing_cue_name.trim();
                                    if n.is_empty() { None } else { Some(n.to_string()) }
                                };
                                let local = snap_state.editing_local_snapshot;
                                let scope_override = chosen_scope_override(snap_state, &mgr);
                                let notes = snap_state.editing_cue_notes.clone();
                                let triggers: Vec<CueTrigger> = snap_state
                                    .editing_triggers
                                    .iter()
                                    .map(TriggerEditRow::to_trigger)
                                    .collect();
                                if bad_row {
                                    snap_state.status_message = Some(
                                        "Cue not saved: the console snapshot must be a whole number"
                                            .into(),
                                    );
                                } else if let Err(message) = scope_override {
                                    snap_state.status_message = Some(message);
                                } else if local.is_none() && parsed_row.is_none() && triggers.is_empty() {
                                    snap_state.status_message = Some(StatusMessage::with_help(
                                        "Cue needs a Local snapshot, a Console snapshot, an external trigger, or a combination",
                                        HelpKey::CueWarnNeedsSnapshot,
                                    ));
                                } else {
                                    let cue_mgr = cue_manager.clone();
                                    runtime.spawn(async move {
                                        cue_mgr.write().await.update_cue(
                                            cue_id,
                                            parsed_num,
                                            name,
                                            local,
                                            parsed_row,
                                            scope_override.unwrap_or_default(),
                                            triggers,
                                            notes,
                                        );
                                    });
                                    snap_state.status_message = Some("Cue updated".into());
                                    snap_state.last_edited_cue_id = None;
                                    snap_state.cue_edit_dirty = false;
                                }
                            }
                        }

                        if delete_clicked {
                            if let Some(cue_id) = snap_state.selected_cue_id {
                                let cue_mgr = cue_manager.clone();
                                runtime.spawn(async move {
                                    cue_mgr.write().await.remove_cue(cue_id);
                                });
                                snap_state.selected_cue_id = None;
                                snap_state.last_edited_cue_id = None;
                                snap_state.cue_edit_dirty = false;
                                clear_cue_editor(snap_state);
                                snap_state.status_message = Some("Cue deleted".into());
                            }
                        }
                    }
                    drop(mgr);
                    let editor_h = ui.min_rect().bottom() - editor_top;
                    ui.ctx().data_mut(|d| d.insert_temp(editor_h_id, editor_h));
                });

                ui.add_space(8.0);

                // Cue List card — the cue list itself, kept at the bottom of
                // the column so adding or removing cues never shifts the Add
                // Cue or Cue Editor controls above it.
                theme::card_frame().show(ui, |ui| {
                    // Console-sync direction lives next to the Cue List title —
                    // it governs how this list links to the desk's snapshots.
                    theme::section_heading_with(ui, "Cue List", |ui| {
                        let mut dir = sync_direction.get();
                        let before = dir;
                        egui::ComboBox::from_id_salt("snapshot_sync_direction")
                            .selected_text(dir.label())
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut dir,
                                    SnapshotSyncDirection::Off,
                                    SnapshotSyncDirection::Off.label(),
                                )
                                .on_hover_text("No console/app snapshot linkage.");
                                ui.selectable_value(
                                    &mut dir,
                                    SnapshotSyncDirection::AppToConsole,
                                    SnapshotSyncDirection::AppToConsole.label(),
                                )
                                .on_hover_text(
                                    "Firing a cue with a console row fires the desk memory \
                                     over GP OSC (/digico/snapshots/fire).",
                                );
                                ui.selectable_value(
                                    &mut dir,
                                    SnapshotSyncDirection::ConsoleToApp,
                                    SnapshotSyncDirection::ConsoleToApp.label(),
                                )
                                .on_hover_text(
                                    "When the desk reports a snapshot load, recall the first \
                                     matching cue and move the playhead to it.",
                                );
                            });
                        ui.label(
                            egui::RichText::new("Console sync:").color(theme::label_weak()),
                        );
                        if dir != before {
                            sync_direction.set(dir);
                        }
                    });

                    // Ambiguous-follow guard: in Console→App, two cues sharing
                    // one console row can't both be followed (the dispatcher
                    // fires the first match only), so warn. In App→Console,
                    // re-firing a row is fine, so no warning there.
                    if sync_direction.get() == SnapshotSyncDirection::ConsoleToApp {
                        let dup_rows: Vec<i32> = cue_manager
                            .try_read()
                            .ok()
                            .map(|mgr| {
                                let mut counts: std::collections::HashMap<i32, u32> =
                                    std::collections::HashMap::new();
                                for cue in &mgr.cue_list.cues {
                                    if let Some(r) = cue.console_snapshot {
                                        *counts.entry(r).or_insert(0) += 1;
                                    }
                                }
                                let mut d: Vec<i32> = counts
                                    .into_iter()
                                    .filter(|(_, n)| *n > 1)
                                    .map(|(r, _)| r)
                                    .collect();
                                d.sort_unstable();
                                d
                            })
                            .unwrap_or_default();
                        if !dup_rows.is_empty() {
                            let list = dup_rows
                                .iter()
                                .map(|r| r.to_string())
                                .collect::<Vec<_>>()
                                .join(", ");
                            ui.label(
                                egui::RichText::new(format!(
                                    "⚠ Console→App: multiple cues share console row(s) {list}; \
                                     only the first will follow the desk."
                                ))
                                .color(theme::TEXT_WARNING)
                                .small(),
                            );
                            ui.add_space(4.0);
                        }
                    }

                    // Every row (and the header above them) is laid out on the
                    // same fixed columns, computed from the row width by
                    // `cue_columns`: number badge, cue name, snapshot name,
                    // scope flag, console-snapshot pill at the far right. Text
                    // is painted into those rects (truncated with "…"), so
                    // nothing shifts with the length of a name or row number.
                    // `LEAD` is the row frame's left/right inner margin; the
                    // frame's 1px stroke (transparent when unhighlighted) sits
                    // outside it, so the header indents by both.
                    const LEAD: f32 = 8.0;
                    const ROW_STROKE: f32 = 1.0;

                    // Column header.
                    {
                        let (rect, _) = ui.allocate_exact_size(
                            egui::vec2(ui.available_width(), 16.0),
                            egui::Sense::hover(),
                        );
                        let cols = cue_columns(rect.shrink2(egui::vec2(LEAD + ROW_STROKE, 0.0)));
                        let font = egui::TextStyle::Small.resolve(ui.style());
                        let weak = theme::label_weak();
                        let painter = ui.painter();
                        paint_cell_text(painter, cols.num, "Cue", &font, weak, egui::Align::Min);
                        paint_cell_text(painter, cols.name, "Name", &font, weak, egui::Align::Min);
                        paint_cell_text(painter, cols.snap, "Snapshot", &font, weak, egui::Align::Min);
                        paint_cell_text(painter, cols.cs, "CS", &font, weak, egui::Align::Center);
                    }
                    ui.add_space(2.0);

                    // Cue list is the last item in the last card of the column;
                    // fill the remaining column height (same as the snapshot list).
                    let cue_list_height =
                        (ui.available_height() - LIST_BOTTOM_RESERVE).max(LIST_MIN_HEIGHT);
                    // Height of the list's content on the last frame it was
                    // drawn. Saving a cue edit takes the cue-manager write lock,
                    // so the next frame's try_read can fail; drawing nothing
                    // then would shrink the content to zero and egui would clamp
                    // the scroll offset back to the top. Reserving the old
                    // height instead keeps the list where the operator left it.
                    let content_h_id = egui::Id::new("cue_list_scroll_content_h");
                    let last_content_h: f32 =
                        ui.ctx().data(|d| d.get_temp(content_h_id)).unwrap_or(0.0);
                    egui::ScrollArea::vertical()
                        .id_salt("cue_list_scroll")
                        .max_height(cue_list_height)
                        .show(ui, |ui| {
                            let Ok(mgr) = cue_manager.try_read() else {
                                ui.allocate_space(egui::vec2(
                                    ui.available_width(),
                                    last_content_h,
                                ));
                                ui.ctx().request_repaint();
                                return;
                            };
                            let top = ui.min_rect().top();
                            {
                                for cue in &mgr.cue_list.cues {
                                    let selected = snap_state.selected_cue_id == Some(cue.id);
                                    let is_current = current_cue_id == Some(cue.id);
                                    let snap_name = cue
                                        .snapshot_id
                                        .and_then(|id| mgr.snapshots.get(&id))
                                        .map(|s| s.name.as_str())
                                        .unwrap_or("(no overlay)");
                                    let bg = if is_current {
                                        theme::cue_current_bg()
                                    } else if selected {
                                        theme::bg_elevated()
                                    } else {
                                        theme::bg_panel()
                                    };
                                    // The fired cue's red outline used to hide
                                    // the blue "being edited" one; when it is
                                    // both, the rim turns amber instead.
                                    let border_color = if is_current && selected {
                                        // The fired cue's red outline used to
                                        // hide the blue "being edited" one; when
                                        // it is both, the rim turns amber.
                                        theme::ACCENT_AMBER
                                    } else if is_current {
                                        theme::cue_current_border()
                                    } else if selected {
                                        theme::ACCENT_BLUE
                                    } else {
                                        // Transparent, not absent: a frame's
                                        // stroke counts in its size, so rows
                                        // without one were 2px wider inside and
                                        // their columns sat a pixel off.
                                        egui::Color32::TRANSPARENT
                                    };
                                    let mut truncated = false;
                                    let row_resp = egui::Frame::new()
                                        .fill(bg)
                                        .stroke(egui::Stroke::new(ROW_STROKE, border_color))
                                        .corner_radius(4.0)
                                        .inner_margin(egui::Margin::symmetric(LEAD as i8, 4))
                                        .show(ui, |ui| {
                                            let (rect, _) = ui.allocate_exact_size(
                                                egui::vec2(ui.available_width(), CUE_ROW_H),
                                                egui::Sense::hover(),
                                            );
                                            let cols = cue_columns(rect);
                                            let body = egui::TextStyle::Body.resolve(ui.style());
                                            let badge = egui::FontId::proportional(theme::FONT_SIZE_BADGE);
                                            let painter = ui.painter();
                                            // Cue number badge.
                                            let num_bg = if is_current {
                                                theme::ACCENT_RED
                                            } else {
                                                theme::btn_neutral()
                                            };
                                            paint_badge(
                                                painter,
                                                cols.num,
                                                &format!("{:.1}", cue.cue_number),
                                                &badge,
                                                num_bg,
                                                theme::on_fill_text(num_bg),
                                            );
                                            truncated |= paint_cell_text(
                                                painter,
                                                cols.name,
                                                &cue.name,
                                                &body,
                                                theme::label_color(),
                                                egui::Align::Min,
                                            );
                                            truncated |= paint_cell_text(
                                                painter,
                                                cols.snap,
                                                snap_name,
                                                &body,
                                                theme::label_weak(),
                                                egui::Align::Min,
                                            );
                                            if cue.scope_override.is_some() {
                                                paint_badge(
                                                    painter,
                                                    cols.flag,
                                                    "S",
                                                    &badge,
                                                    theme::ACCENT_BLUE,
                                                    theme::on_fill_text(theme::ACCENT_BLUE),
                                                );
                                            }
                                            // Console-snapshot pill: the row
                                            // number only, centred, black on
                                            // amber for contrast.
                                            if let Some(row) = cue.console_snapshot {
                                                paint_badge(
                                                    painter,
                                                    cols.cs,
                                                    &row.to_string(),
                                                    &badge,
                                                    theme::ACCENT_AMBER,
                                                    egui::Color32::BLACK,
                                                );
                                            }
                                        })
                                        .response;
                                    let row_resp = row_resp.interact(egui::Sense::click());
                                    let row_resp = if truncated {
                                        row_resp.on_hover_text(format!(
                                            "{}\nSnapshot: {}",
                                            cue.name, snap_name
                                        ))
                                    } else {
                                        row_resp
                                    };
                                    if row_resp.clicked() {
                                        // Toggle: clicking the selected row deselects it.
                                        let target = if selected { None } else { Some(cue.id) };
                                        if snap_state.cue_edit_dirty {
                                            // Either way the form's unsaved
                                            // edits would go: ask first.
                                            snap_state.pending_cue_selection = Some(target);
                                        } else {
                                            snap_state.selected_cue_id = target;
                                        }
                                    }
                                    ui.add_space(2.0);
                                }
                                if mgr.cue_list.cues.is_empty() {
                                    ui.label(egui::RichText::new("No cues yet. Add one below.").color(theme::label_weak()))
                                        .on_hover_help_inline(HelpKey::CueInfoEmpty);
                                }
                            }
                            let content_h = ui.min_rect().bottom() - top;
                            ui.ctx().data_mut(|d| d.insert_temp(content_h_id, content_h));
                        });
                });
            });
    });

    draw_cue_discard_prompt(ui.ctx(), snap_state, cue_manager, cue_column_rect);

    // ── Shift console refs modal ──
    if snap_state.shift_modal_open {
        // Non-blocking poll of a pending shift's result (the Apply handler
        // runs the shift on the runtime; we never block the UI thread on it).
        if let Some(rx) = &snap_state.shift_result_rx {
            match rx.try_recv() {
                Ok((shifted, cleared)) => {
                    snap_state.shift_status =
                        Some(format!("Shifted {shifted} refs ({cleared} cleared)"));
                    snap_state.shift_result_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    snap_state.shift_result_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        let mut open = true;
        egui::Window::new("Shift console memory refs")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_size([420.0, 180.0])
            .show(ui.ctx(), |ui| {
                theme::hold_window_still(ui);
                ui.label(
                    egui::RichText::new(
                        "Bulk-shift the console-memory row reference on every snapshot. \
                         Use this after inserting or deleting a snapshot on the console \
                         so all linked rows still point to the right place.",
                    )
                    .color(theme::label_weak())
                    .small(),
                )
                .on_hover_help_inline(HelpKey::ShiftInfoExplain);
                ui.add_space(8.0);
                egui::Grid::new("shift_grid")
                    .num_columns(2)
                    .spacing([10.0, 6.0])
                    .show(ui, |ui| {
                        ui.label("Starting row (inclusive):");
                        theme::padded_text_edit(ui, &mut snap_state.shift_from_row, 90.0, true, "")
                            .on_hover_text(help(HelpKey::ShiftFromRow));
                        ui.end_row();
                        ui.label("Delta (e.g. +1 / -1):");
                        theme::padded_text_edit(ui, &mut snap_state.shift_delta, 90.0, true, "")
                            .on_hover_text(help(HelpKey::ShiftDelta));
                        ui.end_row();
                    });
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui
                        .button("Apply")
                        .on_hover_text(help(HelpKey::ShiftApply))
                        .clicked()
                    {
                        let from = snap_state.shift_from_row.trim().parse::<i32>();
                        let delta = snap_state.shift_delta.trim().parse::<i32>();
                        match (from, delta) {
                            (Ok(from), Ok(delta)) => {
                                let cue_mgr = cue_manager.clone();
                                // Fire-and-forget: run the shift on the runtime
                                // and report the result back through a channel
                                // polled each frame above — never block the UI.
                                let (tx_status, rx_status) =
                                    std::sync::mpsc::channel::<(usize, usize)>();
                                runtime.spawn(async move {
                                    let mut mgr = cue_mgr.write().await;
                                    let mut shifted = 0usize;
                                    let mut cleared = 0usize;
                                    for cue in mgr.cue_list.cues.iter_mut() {
                                        if let Some(row) = cue.console_snapshot {
                                            if row >= from {
                                                let new_row = row + delta;
                                                if new_row <= 0 {
                                                    cue.console_snapshot = None;
                                                    cleared += 1;
                                                } else {
                                                    cue.console_snapshot = Some(new_row);
                                                    shifted += 1;
                                                }
                                            }
                                        }
                                    }
                                    let _ = tx_status.send((shifted, cleared));
                                });
                                snap_state.shift_result_rx = Some(rx_status);
                                snap_state.shift_status = Some("Shift in progress…".into());
                            }
                            _ => {
                                snap_state.shift_status =
                                    Some("Both fields must be valid integers".into());
                            }
                        }
                    }
                    if ui
                        .button("Close")
                        .on_hover_text(help(HelpKey::ShiftClose))
                        .clicked()
                    {
                        snap_state.shift_modal_open = false;
                    }
                });
                if let Some(msg) = &snap_state.shift_status {
                    ui.add_space(4.0);
                    ui.label(egui::RichText::new(msg).color(theme::TEXT_WARNING).small());
                }
            });
        if !open {
            snap_state.shift_modal_open = false;
        }
    }
}

/// Format a snapshot's captured values into sorted `(label, value)` display
/// pairs for the post-capture confirmation popup. Channel uses its `Display`;
/// the parameter path has no `Display`, so `{:?}` (matches the Inspector tab).
/// Floats are shown to one decimal; everything else via its natural string.
fn format_captured_params(
    values: &HashMap<ParameterAddress, ParameterValue>,
) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = values
        .iter()
        .map(|(addr, value)| {
            let label = format!("{} · {:?}", addr.channel, addr.parameter);
            let val = match value {
                ParameterValue::Float(f) => format!("{f:.1}"),
                ParameterValue::Bool(b) => b.to_string(),
                ParameterValue::Int(i) => i.to_string(),
                ParameterValue::String(s) => s.clone(),
            };
            (label, val)
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// A snapshot picker combobox with a type-to-filter search field at the top of
/// the dropdown. `snapshots` must be sorted for display. Typing filters the
/// list (case-insensitive substring); when exactly one entry matches, pressing
/// Tab confirms it. Selecting an item (or Tab-confirming) clears the filter and
/// closes the popup. Writes the chosen id (or `None` for "(none)") into `selected`.
fn filtered_snapshot_combo(
    ui: &mut egui::Ui,
    id_salt: &str,
    width: f32,
    selected: &mut Option<Uuid>,
    filter: &mut String,
    snapshots: &[(Uuid, String)],
) {
    let current_name = selected
        .and_then(|id| snapshots.iter().find(|(sid, _)| *sid == id))
        .map(|(_, name)| name.clone())
        .unwrap_or_else(|| "(none)".into());

    // Popup id egui uses for this combo (button id + "popup"), so we can close
    // it ourselves on selection / Tab. CloseOnClickOutside keeps the popup open
    // while the operator clicks/types in the search field.
    let popup_id = ui.make_persistent_id(id_salt).with("popup");

    let resp = egui::ComboBox::from_id_salt(id_salt)
        .selected_text(current_name)
        .width(width)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show_ui(ui, |ui| {
            // Search field, auto-focused when the popup first opens.
            let te = ui.add(
                egui::TextEdit::singleline(filter)
                    .hint_text("type to filter")
                    .desired_width(width),
            );
            if ui.memory(|m| m.focused().is_none()) {
                te.request_focus();
            }

            let needle = filter.to_lowercase();
            let matches: Vec<(Uuid, &str)> = snapshots
                .iter()
                .filter(|(_, name)| needle.is_empty() || name.to_lowercase().contains(&needle))
                .map(|(id, name)| (*id, name.as_str()))
                .collect();

            // Tab confirms when exactly one snapshot matches. consume_key stops
            // egui from also using Tab for focus navigation.
            let tab = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Tab));
            if tab && matches.len() == 1 {
                *selected = Some(matches[0].0);
                filter.clear();
                egui::Popup::close_id(ui.ctx(), popup_id);
                return;
            }

            ui.separator();

            if ui.selectable_label(selected.is_none(), "(none)").clicked() {
                *selected = None;
                filter.clear();
                egui::Popup::close_id(ui.ctx(), popup_id);
            }
            for (id, name) in &matches {
                if ui.selectable_label(*selected == Some(*id), *name).clicked() {
                    *selected = Some(*id);
                    filter.clear();
                    egui::Popup::close_id(ui.ctx(), popup_id);
                }
            }
            if matches.is_empty() && !needle.is_empty() {
                ui.label(egui::RichText::new("No match").color(theme::label_weak()));
            }
        });

    resp.response
        .clone()
        .on_hover_text(help(HelpKey::SnapshotPicker));

    // Popup closed (clicked away / Escape): drop any stale filter text.
    if resp.inner.is_none() && !filter.is_empty() {
        filter.clear();
    }
}

/// What an "On recall" snapshot's cached in-scope count depends on.
type InScopeKey = (chrono::DateTime<chrono::Utc>, usize, Uuid);

/// The snapshot's in-scope value count, from `cache` when the snapshot is
/// unchanged since it was counted (see `SnapshotsTabState::in_scope_counts`).
fn cached_in_scope_count(cache: &mut HashMap<Uuid, (InScopeKey, usize)>, snap: &Snapshot) -> usize {
    let key = (snap.modified_at, snap.data.values.len(), snap.scope.id);
    match cache.get(&snap.id) {
        Some((k, n)) if *k == key => *n,
        _ => {
            let n = snap.in_scope_value_count();
            cache.insert(snap.id, (key, n));
            n
        }
    }
}

/// Height of a Cue List row's content (the badges' height).
const CUE_ROW_H: f32 = 22.0;

/// One Cue List row's column rects (also used for the header).
struct CueColumns {
    num: egui::Rect,
    name: egui::Rect,
    snap: egui::Rect,
    flag: egui::Rect,
    cs: egui::Rect,
}

/// Split a Cue List row into fixed columns: number badge on the left,
/// console-snapshot pill on the far right with the scope flag before it, and
/// the space between shared by the cue name (55%) and the snapshot name.
/// Pure geometry, so every row and the header line up to the pixel.
fn cue_columns(row: egui::Rect) -> CueColumns {
    const NUM_W: f32 = 44.0;
    const CS_W: f32 = 40.0;
    const FLAG_W: f32 = 18.0;
    const GAP: f32 = 6.0;
    let col = |l: f32, r: f32| egui::Rect::from_x_y_ranges(l..=r.max(l), row.y_range());
    let cs = col(row.right() - CS_W, row.right());
    let flag = col(cs.left() - GAP - FLAG_W, cs.left() - GAP);
    let num = col(row.left(), row.left() + NUM_W);
    let flex_l = num.right() + GAP;
    let flex_w = (flag.left() - GAP - flex_l - GAP).max(0.0);
    let name = col(flex_l, flex_l + flex_w * 0.55);
    let snap = col(name.right() + GAP, flag.left() - GAP);
    CueColumns {
        num,
        name,
        snap,
        flag,
        cs,
    }
}

/// Paint `text` in `rect`, vertically centred and aligned per `align`,
/// truncated with "…" to the rect's width. Returns whether it was truncated.
fn paint_cell_text(
    painter: &egui::Painter,
    rect: egui::Rect,
    text: &str,
    font: &egui::FontId,
    color: egui::Color32,
    align: egui::Align,
) -> bool {
    if rect.width() <= 0.0 {
        return !text.is_empty();
    }
    let mut job = egui::text::LayoutJob::simple_singleline(text.to_string(), font.clone(), color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(rect.width());
    let galley = painter.layout_job(job);
    let x = match align {
        egui::Align::Min => rect.left(),
        egui::Align::Center => rect.center().x - galley.size().x / 2.0,
        egui::Align::Max => rect.right() - galley.size().x,
    };
    let truncated = galley.elided;
    let pos = egui::pos2(x, rect.center().y - galley.size().y / 2.0);
    painter.galley(pos, galley, color);
    truncated
}

/// Paint a filled badge over the whole of `rect` with `text` centred in it.
fn paint_badge(
    painter: &egui::Painter,
    rect: egui::Rect,
    text: &str,
    font: &egui::FontId,
    fill: egui::Color32,
    text_color: egui::Color32,
) {
    painter.rect_filled(rect, 4.0, fill);
    paint_cell_text(
        painter,
        rect.shrink2(egui::vec2(3.0, 0.0)),
        text,
        font,
        text_color,
        egui::Align::Center,
    );
}

/// Collect snapshots as `(id, name)` sorted by name (case-insensitive) for the
/// filterable pickers.
fn sorted_snapshot_list(mgr: &CueManager) -> Vec<(Uuid, String)> {
    let mut out: Vec<(Uuid, String)> = mgr
        .snapshots
        .values()
        .map(|s| (s.id, s.name.clone()))
        .collect();
    out.sort_by(|a, b| natural_cmp(&a.1, &b.1));
    out
}

/// The sort row above the snapshot list: one button per key, the active one
/// carrying its direction arrow. Clicking the active key flips the direction;
/// clicking another picks it in its usual direction (names A→Z, times newest
/// first). The list then scrolls to keep the selected snapshot in view.
fn draw_snapshot_sort_row(ui: &mut egui::Ui, snap_state: &mut SnapshotsTabState) {
    ui.horizontal(|ui| {
        // Give the row the sort buttons' height before adding the label, so
        // the label is centred on their text rather than on the default
        // (shorter) row height, which left it riding high.
        let button_h = (ui.text_style_height(&egui::TextStyle::Button)
            + 2.0 * ui.spacing().button_padding.y)
            .max(ui.spacing().interact_size.y);
        ui.set_min_height(button_h);
        ui.label(egui::RichText::new("Sort:").color(theme::label_weak()));
        for (key, label) in [
            (SnapshotSortKey::Name, "Name"),
            (SnapshotSortKey::Modified, "Modified"),
            (SnapshotSortKey::Created, "Created"),
        ] {
            let sort = snap_state.snapshot_sort;
            let active = sort.key == key;
            let text = if active {
                format!("{label} {}", if sort.ascending { "▲" } else { "▼" })
            } else {
                label.to_string()
            };
            if ui
                .selectable_label(active, text)
                .on_hover_text(help(HelpKey::SnapshotSort))
                .clicked()
            {
                snap_state.snapshot_sort = if active {
                    SnapshotSort {
                        key,
                        ascending: !sort.ascending,
                    }
                } else {
                    SnapshotSort {
                        key,
                        ascending: key.default_ascending(),
                    }
                };
                snap_state.scroll_to_selected_snapshot = true;
            }
        }
    });
}

/// Order the snapshot list. Ties (same name, same second) fall back to name
/// and then id, so rows never swap places between frames.
fn sort_snapshots(snapshots: &mut [&Snapshot], sort: SnapshotSort) {
    snapshots.sort_by(|a, b| {
        let primary = match sort.key {
            SnapshotSortKey::Name => natural_cmp(&a.name, &b.name),
            SnapshotSortKey::Modified => a.modified_at.cmp(&b.modified_at),
            SnapshotSortKey::Created => a.created_at.cmp(&b.created_at),
        };
        let primary = if sort.ascending {
            primary
        } else {
            primary.reverse()
        };
        primary
            .then_with(|| natural_cmp(&a.name, &b.name))
            .then_with(|| a.id.cmp(&b.id))
    });
}

/// Compare names the way an operator reads them: runs of digits by value
/// ("9 Prelude" before "10 System", "Snap 2" before "Snap 10"), the rest
/// case-insensitively. Equal by that measure, the plain strings decide, so
/// the order is total.
fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let (mut x, mut y) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (x.peek().copied(), y.peek().copied()) {
            (None, None) => return a.cmp(b),
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(cx), Some(cy)) if cx.is_ascii_digit() && cy.is_ascii_digit() => {
                let take = |it: &mut std::iter::Peekable<std::str::Chars<'_>>| {
                    let mut run = String::new();
                    while let Some(c) = it.peek().copied().filter(char::is_ascii_digit) {
                        run.push(c);
                        it.next();
                    }
                    run
                };
                let (ra, rb) = (take(&mut x), take(&mut y));
                let (na, nb) = (ra.trim_start_matches('0'), rb.trim_start_matches('0'));
                let ord = na.len().cmp(&nb.len()).then_with(|| na.cmp(nb));
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (Some(cx), Some(cy)) => {
                let ord = cx.to_lowercase().cmp(cy.to_lowercase());
                if ord != Ordering::Equal {
                    return ord;
                }
                x.next();
                y.next();
            }
        }
    }
}

/// A snapshot time for the list, in local time: just the time for today,
/// with the date for older ones (a show file can span days).
fn fmt_snapshot_time(at: chrono::DateTime<chrono::Utc>) -> String {
    let local = at.with_timezone(&chrono::Local);
    if local.date_naive() == chrono::Local::now().date_naive() {
        local.format("%H:%M:%S").to_string()
    } else {
        local.format("%d %b %H:%M").to_string()
    }
}

// ─── External cue triggers (cue editor) ────────────────────────────────

/// Which MIDI message a trigger row edits.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MidiKind {
    Cc,
    NoteOn,
    NoteOff,
    Pc,
}

impl MidiKind {
    fn label(self) -> &'static str {
        match self {
            MidiKind::Cc => "Control Change",
            MidiKind::NoteOn => "Note On",
            MidiKind::NoteOff => "Note Off",
            MidiKind::Pc => "Program Change",
        }
    }

    /// Labels for the two data fields; the second is `None` for Program Change.
    fn field_labels(self) -> (&'static str, Option<&'static str>) {
        match self {
            MidiKind::Cc => ("cc:", Some("val:")),
            MidiKind::NoteOn | MidiKind::NoteOff => ("note:", Some("vel:")),
            MidiKind::Pc => ("program:", None),
        }
    }
}

/// The action half of a [`TriggerEditRow`] — string-backed so text fields don't
/// fight the user mid-edit (parsed back to typed values on save).
pub enum TriggerEditKind {
    Osc {
        target_id: Option<Uuid>,
        host: String,
        port: String,
        path: String,
        args_text: String,
    },
    Midi {
        msg_type: MidiKind,
        channel: String,
        d1: String,
        d2: String,
    },
    /// A Go.dot verb; `number` is the cue number of the `[N]` verbs, kept
    /// apart so switching verbs doesn't lose it.
    GoDot { verb: GoDotVerb, number: String },
}

/// UI-side editable representation of one [`CueTrigger`]. Converted from/to the
/// stored trigger on selection change / save.
pub struct TriggerEditRow {
    pub id: Uuid,
    pub label: String,
    pub enabled: bool,
    pub kind: TriggerEditKind,
}

impl TriggerEditRow {
    fn new_osc() -> Self {
        Self {
            id: Uuid::new_v4(),
            label: "OSC /go".into(),
            enabled: true,
            kind: TriggerEditKind::Osc {
                target_id: None,
                host: "127.0.0.1".into(),
                port: "53000".into(),
                path: "/go".into(),
                args_text: String::new(),
            },
        }
    }

    fn new_midi() -> Self {
        Self {
            id: Uuid::new_v4(),
            label: "MIDI Program Change".into(),
            enabled: true,
            kind: TriggerEditKind::Midi {
                msg_type: MidiKind::Pc,
                channel: "1".into(),
                d1: "0".into(),
                d2: "0".into(),
            },
        }
    }

    /// Build an editor row from a stored trigger.
    pub fn from_trigger(t: &CueTrigger) -> Self {
        let kind = match &t.action {
            TriggerAction::Osc {
                target_id,
                host,
                port,
                path,
                args,
            } => TriggerEditKind::Osc {
                target_id: *target_id,
                host: host.clone().unwrap_or_default(),
                port: port.map(|p| p.to_string()).unwrap_or_default(),
                path: path.clone(),
                args_text: osc_args_to_text(args),
            },
            TriggerAction::Midi { message } => {
                let (msg_type, channel, d1, d2) = match *message {
                    MidiMessage::ControlChange {
                        channel,
                        controller,
                        value,
                    } => (MidiKind::Cc, channel, controller, value),
                    MidiMessage::NoteOn {
                        channel,
                        note,
                        velocity,
                    } => (MidiKind::NoteOn, channel, note, velocity),
                    MidiMessage::NoteOff {
                        channel,
                        note,
                        velocity,
                    } => (MidiKind::NoteOff, channel, note, velocity),
                    MidiMessage::ProgramChange { channel, program } => {
                        (MidiKind::Pc, channel, program, 0)
                    }
                };
                TriggerEditKind::Midi {
                    msg_type,
                    channel: channel.to_string(),
                    d1: d1.to_string(),
                    d2: d2.to_string(),
                }
            }
            TriggerAction::GoDot { verb } => TriggerEditKind::GoDot {
                number: verb.number().unwrap_or("1").to_string(),
                verb: verb.clone(),
            },
        };
        Self {
            id: t.id,
            label: t.label.clone(),
            enabled: t.enabled,
            kind,
        }
    }

    /// Convert back to a stored trigger (parsing the string fields).
    pub fn to_trigger(&self) -> CueTrigger {
        let action = match &self.kind {
            TriggerEditKind::Osc {
                target_id,
                host,
                port,
                path,
                args_text,
            } => TriggerAction::Osc {
                target_id: *target_id,
                host: if host.trim().is_empty() {
                    None
                } else {
                    Some(host.trim().to_string())
                },
                port: port.trim().parse().ok(),
                path: path.clone(),
                args: parse_osc_args(args_text),
            },
            TriggerEditKind::Midi {
                msg_type,
                channel,
                d1,
                d2,
            } => {
                let ch = channel.trim().parse().unwrap_or(1);
                let a = d1.trim().parse().unwrap_or(0);
                let b = d2.trim().parse().unwrap_or(0);
                let message = match msg_type {
                    MidiKind::Cc => MidiMessage::ControlChange {
                        channel: ch,
                        controller: a,
                        value: b,
                    },
                    MidiKind::NoteOn => MidiMessage::NoteOn {
                        channel: ch,
                        note: a,
                        velocity: b,
                    },
                    MidiKind::NoteOff => MidiMessage::NoteOff {
                        channel: ch,
                        note: a,
                        velocity: b,
                    },
                    MidiKind::Pc => MidiMessage::ProgramChange {
                        channel: ch,
                        program: a,
                    },
                };
                TriggerAction::Midi { message }
            }
            TriggerEditKind::GoDot { verb, number } => TriggerAction::GoDot {
                verb: verb.with_number(number.trim()),
            },
        };
        CueTrigger {
            id: self.id,
            label: self.label.clone(),
            enabled: self.enabled,
            action,
        }
    }
}

/// Format OSC args for the editor text field. Floats always carry a decimal
/// point so [`parse_osc_args`] re-reads them as floats (a stable round-trip),
/// unlike [`format_osc_args`] which is tuned for friendly log display.
fn osc_args_to_text(args: &[OscArg]) -> String {
    args.iter()
        .map(|a| match a {
            OscArg::Int(i) => i.to_string(),
            OscArg::Float(f) => {
                let s = f.to_string();
                if s.contains('.') || s.contains('e') || s.contains('E') {
                    s
                } else {
                    format!("{s}.0")
                }
            }
            OscArg::Str(s) => {
                format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
            }
            OscArg::Bool(b) => b.to_string(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A leading `"quoted string"` of `s`, unescaped, and what follows it. It ends
/// at a `"` with a space or nothing after it. `\"` and `\\` are escapes; any
/// other backslash stands for itself.
fn split_quoted(s: &str) -> Option<(String, &str)> {
    let mut rest = s.strip_prefix('"')?;
    let mut text = String::new();
    loop {
        let c = rest.chars().next()?;
        let after = &rest[c.len_utf8()..];
        match c {
            '\\' if after.starts_with(['"', '\\']) => {
                text.push_str(&after[..1]);
                rest = &after[1..];
                continue;
            }
            '"' if after.chars().next().is_none_or(char::is_whitespace) => {
                return Some((text, after));
            }
            _ => text.push(c),
        }
        rest = after;
    }
}

/// Parse a space-separated args string into typed OSC args. `"quoted"` → string
/// (see [`split_quoted`]); `true`/`false` → bool; a bare integer (no `.`) → int;
/// otherwise a float; anything else → string.
fn parse_osc_args(s: &str) -> Vec<OscArg> {
    let mut rest = s.trim_start();
    let mut args = Vec::new();
    while !rest.is_empty() {
        if let Some((text, after)) = split_quoted(rest) {
            args.push(OscArg::Str(text));
            rest = after.trim_start();
        } else {
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            args.push(parse_osc_arg(&rest[..end]));
            rest = rest[end..].trim_start();
        }
    }
    args
}

/// One token of [`parse_osc_args`].
fn parse_osc_arg(tok: &str) -> OscArg {
    if tok.len() >= 2 && tok.starts_with('"') && tok.ends_with('"') {
        return OscArg::Str(tok[1..tok.len() - 1].to_string());
    }
    if tok == "true" {
        return OscArg::Bool(true);
    }
    if tok == "false" {
        return OscArg::Bool(false);
    }
    if !tok.contains('.') {
        if let Ok(i) = tok.parse::<i32>() {
            return OscArg::Int(i);
        }
    }
    if let Some(f) = parse_finite_f32(tok) {
        return OscArg::Float(f);
    }
    OscArg::Str(tok.to_string())
}

/// What the operator asked for in the External Triggers sub-section.
#[derive(Default)]
struct TriggerPanelActions {
    /// "Save as template" on a row: the caller persists it.
    save_template: Option<TriggerTemplate>,
    /// "Test" on a row: the row's id and the trigger as it stands in the form.
    test: Option<(Uuid, CueTrigger)>,
}

/// Draw the cue editor's External Triggers sub-section, editing `rows` in place.
/// The rows scroll within `rows_max_h`. `test_pending` / `test_result` show a
/// row's Test in flight and its outcome.
#[allow(clippy::too_many_arguments)]
fn draw_external_triggers(
    ui: &mut egui::Ui,
    rows: &mut Vec<TriggerEditRow>,
    targets: &[OscTarget],
    user_templates: &[TriggerTemplate],
    rows_max_h: f32,
    test_pending: Option<Uuid>,
    test_result: Option<&(Uuid, Result<String, String>)>,
) -> TriggerPanelActions {
    ui.add_space(6.0);
    ui.separator();
    ui.label(
        egui::RichText::new("External Triggers")
            .strong()
            .color(theme::label_color()),
    );

    let mut delete_idx: Option<usize> = None;
    let mut move_up: Option<usize> = None;
    let mut move_down: Option<usize> = None;
    let mut actions = TriggerPanelActions::default();
    let len = rows.len();
    // Set when a row is added, so the next frame scrolls it into view.
    let scroll_to_end_id = egui::Id::new("cue_triggers_scroll_to_end");
    let scroll_to_end: bool = ui
        .ctx()
        .data_mut(|d| d.remove_temp(scroll_to_end_id))
        .unwrap_or(false);

    egui::ScrollArea::vertical()
        .id_salt("cue_triggers_scroll")
        .max_height(rows_max_h)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            for (i, row) in rows.iter_mut().enumerate() {
                let group = ui.group(|ui| {
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut row.enabled, "")
                            .on_hover_text("Enable/disable this trigger without deleting it");
                        ui.add(
                            egui::TextEdit::singleline(&mut row.label)
                                .desired_width(170.0)
                                .hint_text("label"),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .small_button("×")
                                .on_hover_text("Remove trigger")
                                .clicked()
                            {
                                delete_idx = Some(i);
                            }
                            if ui
                                .add_enabled(i + 1 < len, egui::Button::new("▼").small())
                                .clicked()
                            {
                                move_down = Some(i);
                            }
                            if ui
                                .add_enabled(i > 0, egui::Button::new("▲").small())
                                .clicked()
                            {
                                move_up = Some(i);
                            }
                            if ui
                                .small_button("★")
                                .on_hover_text("Save this trigger as a reusable template")
                                .clicked()
                            {
                                let trig = row.to_trigger();
                                actions.save_template =
                                    Some(TriggerTemplate::user(row.label.clone(), trig.action));
                            }
                            let testing = test_pending == Some(row.id);
                            if ui
                                .add_enabled(!testing, egui::Button::new("Test").small())
                                .on_hover_text(
                                    "Send this trigger now, as it stands in the form \
                                     (even unticked or unsaved), to check it reaches \
                                     QLab, the MIDI device or Go.dot.",
                                )
                                .clicked()
                            {
                                actions.test = Some((row.id, row.to_trigger()));
                            }
                        });
                    });

                    match &mut row.kind {
                        TriggerEditKind::Osc {
                            target_id,
                            host,
                            port,
                            path,
                            args_text,
                        } => {
                            ui.horizontal(|ui| {
                                ui.label("OSC →");
                                let sel_name = target_id
                                    .and_then(|id| targets.iter().find(|t| t.id == id))
                                    .map(|t| t.name.clone())
                                    .unwrap_or_else(|| "(inline host)".into());
                                egui::ComboBox::from_id_salt(("trig_target", i))
                                    .selected_text(sel_name)
                                    .width(150.0)
                                    .show_ui(ui, |ui| {
                                        if ui
                                            .selectable_label(target_id.is_none(), "(inline host)")
                                            .clicked()
                                        {
                                            *target_id = None;
                                        }
                                        for t in targets {
                                            if ui
                                                .selectable_label(
                                                    *target_id == Some(t.id),
                                                    format!("{} ({}:{})", t.name, t.host, t.port),
                                                )
                                                .clicked()
                                            {
                                                *target_id = Some(t.id);
                                            }
                                        }
                                    });
                            });
                            if target_id.is_none() {
                                ui.horizontal(|ui| {
                                    ui.label("host:");
                                    ui.add(
                                        egui::TextEdit::singleline(host)
                                            .desired_width(120.0)
                                            .hint_text("127.0.0.1"),
                                    );
                                    ui.label("port:");
                                    ui.add(
                                        egui::TextEdit::singleline(port)
                                            .desired_width(56.0)
                                            .hint_text("53000"),
                                    );
                                });
                            }
                            ui.horizontal(|ui| {
                                ui.label("path:");
                                ui.add(
                                    egui::TextEdit::singleline(path)
                                        .desired_width(200.0)
                                        .hint_text("/go"),
                                );
                            });
                            ui.horizontal(|ui| {
                                ui.label("args:");
                                ui.add(
                                    egui::TextEdit::singleline(args_text)
                                        .desired_width(200.0)
                                        .hint_text("e.g. 12 \"Q3\" 0.5"),
                                )
                                .on_hover_text(
                                    "Space-separated. Bare integers → int, decimals → float, \
                                     true/false → bool, \"quoted\"/other → string. \
                                     Quote a string with spaces; type \\\" for a \
                                     quote mark inside it.",
                                );
                            });
                        }
                        TriggerEditKind::Midi {
                            msg_type,
                            channel,
                            d1,
                            d2,
                        } => {
                            ui.horizontal(|ui| {
                                ui.label("MIDI:");
                                egui::ComboBox::from_id_salt(("trig_midi", i))
                                    .selected_text(msg_type.label())
                                    .width(150.0)
                                    .show_ui(ui, |ui| {
                                        for k in [
                                            MidiKind::Cc,
                                            MidiKind::NoteOn,
                                            MidiKind::NoteOff,
                                            MidiKind::Pc,
                                        ] {
                                            if ui.selectable_label(*msg_type == k, k.label()).clicked() {
                                                *msg_type = k;
                                            }
                                        }
                                    });
                                ui.label("ch:");
                                ui.add(egui::TextEdit::singleline(channel).desired_width(36.0));
                            });
                            ui.horizontal(|ui| {
                                let (l1, l2) = msg_type.field_labels();
                                ui.label(l1);
                                ui.add(egui::TextEdit::singleline(d1).desired_width(44.0));
                                if let Some(l2) = l2 {
                                    ui.label(l2);
                                    ui.add(egui::TextEdit::singleline(d2).desired_width(44.0));
                                }
                            });
                        }
                        TriggerEditKind::GoDot { verb, number } => {
                            ui.horizontal(|ui| {
                                ui.label("Go.dot:");
                                egui::ComboBox::from_id_salt(("trig_godot", i))
                                    .selected_text(verb.name())
                                    .width(200.0)
                                    .show_ui(ui, |ui| {
                                        for choice in GoDotVerb::all(number) {
                                            if ui
                                                .selectable_label(verb.same_kind(&choice), choice.name())
                                                .clicked()
                                            {
                                                *verb = choice;
                                            }
                                        }
                                    });
                            })
                            .response
                            .on_hover_text(
                                "Sent to the Go.dot address in Setup when this cue is recalled; \
                                 \"this snapshot's cue\" is the cue its snapshot was captured into.",
                            );
                            if verb.number().is_some() {
                                ui.horizontal(|ui| {
                                    ui.label("cue number:");
                                    ui.add(
                                        egui::TextEdit::singleline(number)
                                            .desired_width(70.0)
                                            .hint_text("12"),
                                    )
                                    .on_hover_text("Go.dot's cue number, as exact text: 12 is not 12.0.");
                                });
                            }
                        }
                    }

                    // This row's Test: in flight, or its outcome.
                    if test_pending == Some(row.id) {
                        ui.label(
                            egui::RichText::new("Sending…")
                                .small()
                                .color(theme::label_weak()),
                        );
                    } else if let Some((id, result)) = test_result
                        && *id == row.id
                    {
                        match result {
                            Ok(sent) => ui.label(
                                egui::RichText::new(format!("✔ Sent: {sent}"))
                                    .small()
                                    .color(theme::ACCENT_GREEN),
                            ),
                            Err(why) => ui.label(
                                egui::RichText::new(format!("✖ Not sent: {why}"))
                                    .small()
                                    .color(theme::TEXT_WARNING),
                            ),
                        };
                    }
                });
                if scroll_to_end && i + 1 == len {
                    group.response.scroll_to_me(Some(egui::Align::Max));
                }
            }
        });

    if let Some(i) = delete_idx {
        rows.remove(i);
    }
    if let Some(i) = move_up {
        rows.swap(i, i - 1);
    }
    if let Some(i) = move_down {
        rows.swap(i, i + 1);
    }

    // All three controls pinned to ROW_H (row_action_button / row_combo) so the
    // Add row lines up instead of the combo towering over the buttons.
    let count_before_add = rows.len();
    ui.horizontal(|ui| {
        if theme::row_action_button(
            ui,
            "+ OSC",
            theme::btn_neutral(),
            80.0,
            true,
            "Add a custom OSC trigger",
        ) {
            rows.push(TriggerEditRow::new_osc());
        }
        if theme::row_action_button(
            ui,
            "+ MIDI",
            theme::btn_neutral(),
            84.0,
            true,
            "Add a custom MIDI trigger",
        ) {
            rows.push(TriggerEditRow::new_midi());
        }
        theme::row_combo(ui, 0, |ui| {
            egui::ComboBox::from_id_salt("trig_add_template")
                .selected_text("+ from template…")
                .width(220.0)
                .height(320.0)
                .show_ui(ui, |ui| {
                    for tmpl in TriggerTemplate::builtins() {
                        if ui.selectable_label(false, &tmpl.name).clicked() {
                            rows.push(TriggerEditRow::from_trigger(&CueTrigger::from_template(
                                &tmpl,
                            )));
                        }
                    }
                    if !user_templates.is_empty() {
                        ui.separator();
                        for tmpl in user_templates {
                            if ui.selectable_label(false, &tmpl.name).clicked() {
                                rows.push(TriggerEditRow::from_trigger(
                                    &CueTrigger::from_template(tmpl),
                                ));
                            }
                        }
                    }
                });
        });
    });

    // A new row lands at the bottom of the capped list: bring it into view.
    if rows.len() > count_before_add {
        ui.ctx().data_mut(|d| d.insert_temp(scroll_to_end_id, true));
    }

    actions
}

fn capture_snapshot(
    snap_state: &mut SnapshotsTabState,
    console_state: &Arc<RwLock<ConsoleState>>,
    cue_manager: &Arc<RwLock<CueManager>>,
    dirty_tracker: &Arc<RwLock<DirtyTracker>>,
    runtime: &tokio::runtime::Handle,
    ui_tx: &std::sync::mpsc::Sender<UiEvent>,
) {
    if snap_state.scope_editor.timings_are_stored() {
        snap_state.scope_editor.reset_timings();
    }
    let scope = snap_state
        .scope_editor
        .to_scope_template(snap_state.new_snapshot_name.clone());
    let name = snap_state.new_snapshot_name.clone();
    let kind = snap_state.pending_kind;
    let st = console_state.clone();
    let cue_mgr = cue_manager.clone();
    let dirty = dirty_tracker.clone();
    let tx = ui_tx.clone();

    runtime.spawn(async move {
        // The live mirror already tracks the surface (the console echoes every
        // fader/parameter move into it), so we capture it directly. We do NOT
        // request a /console/resend here — that is a multi-second full dump
        // whose flood races the capture and clobbers the live values.
        let state_guard = st.read().await;
        let data = state_guard.capture(&scope, kind);
        drop(state_guard);

        // Format for the confirmation popup before `data` moves into the snapshot.
        let params = format_captured_params(&data.values);
        let snapshot = Snapshot::new(name.clone(), scope, data, kind);
        let snapshot_id = snapshot.id;
        cue_mgr.write().await.add_snapshot(snapshot);

        // Phase C: capture establishes a new baseline — anything that
        // changes from now on is "modified since the last snapshot".
        // Mirrors WFS-DIY's clear-on-store behaviour.
        dirty.write().await.clear();

        let _ = tx.send(UiEvent::SnapshotCaptureConfirm {
            snapshot_id,
            name,
            params,
        });
    });

    snap_state.status_message =
        Some(format!("Capturing '{}'...", snap_state.new_snapshot_name).into());
    snap_state.new_snapshot_name.clear();
    // The pre-waits/fades now belong to the new snapshot; drop them from the
    // working scope so the NEXT capture doesn't silently inherit them.
    snap_state.scope_editor.reset_timings();
}

fn recapture_snapshot(
    snap_state: &mut SnapshotsTabState,
    console_state: &Arc<RwLock<ConsoleState>>,
    cue_manager: &Arc<RwLock<CueManager>>,
    dirty_tracker: &Arc<RwLock<DirtyTracker>>,
    runtime: &tokio::runtime::Handle,
    ui_tx: &std::sync::mpsc::Sender<UiEvent>,
) {
    let Some(snap_id) = snap_state.selected_snapshot_id else {
        return;
    };

    // Recapture applies the current WORKING scope (from the scope editor) — both
    // the scope AND fresh console data. So the workflow is: edit the scope, then
    // recapture to "save" the new scope and re-grab the desk state under it.
    // It also applies the "Apply scope" radio, so a snapshot can be converted
    // between On save and On recall (the radio is seeded from the snapshot's
    // own kind on selection, so an untouched radio keeps the kind as is).
    let kind = snap_state.pending_kind;
    let mut working_scope = snap_state.scope_editor.to_scope_template(
        cue_manager
            .try_read()
            .ok()
            .and_then(|m| m.get_snapshot(&snap_id).map(|s| s.name.clone()))
            .unwrap_or_default(),
    );

    // Pre-waits and fades that are another snapshot's, or none at all, say
    // nothing about this one: it keeps its own.
    let keep_timings = snap_state.scope_editor.timings_are_not_for(snap_id);

    let st = console_state.clone();
    let cue_mgr = cue_manager.clone();
    let dirty = dirty_tracker.clone();
    let tx = ui_tx.clone();

    runtime.spawn(async move {
        let (name, old_kind) = {
            let mgr = cue_mgr.read().await;
            let Some(existing) = mgr.snapshots.get(&snap_id) else {
                return;
            };
            if keep_timings {
                working_scope.take_timings_from(&existing.scope);
            }
            (existing.name.clone(), existing.kind)
        };

        // Capture the live mirror directly with the working scope (no
        // /console/resend — see `capture_snapshot`).
        let mut data = {
            let state_guard = st.read().await;
            state_guard.capture(&working_scope, kind)
        };
        // What the app hasn't read from the desk yet keeps its stored value: a
        // Re-capture updates a snapshot, it doesn't punch holes in it.
        if let Some(existing) = cue_mgr.read().await.snapshots.get(&snap_id) {
            for (addr, value) in &existing.data.values {
                if (kind == SnapshotKind::ApplyOnRecall || working_scope.contains(addr))
                    && !data.values.contains_key(addr)
                {
                    data.values.insert(addr.clone(), value.clone());
                }
            }
        }

        // Format for the confirmation popup before `data` moves into the store.
        let params = format_captured_params(&data.values);
        {
            let mut mgr = cue_mgr.write().await;
            mgr.update_snapshot(snap_id, data);
            mgr.update_snapshot_scope(snap_id, working_scope);
            if kind != old_kind {
                mgr.set_snapshot_kind(snap_id, kind);
            }
        }

        // Phase C: re-capture also re-anchors the dirty baseline.
        dirty.write().await.clear();

        let _ = tx.send(UiEvent::SnapshotCaptureConfirm {
            snapshot_id: snap_id,
            name,
            params,
        });
    });

    snap_state.status_message = Some("Re-capturing (scope + data)...".into());
    // The editor goes on holding this snapshot's timings, or a second
    // Re-capture would store a scope without any. Those of another snapshot
    // must go: they are not what was stored here.
    if keep_timings {
        snap_state.scope_editor.reset_timings();
    } else {
        snap_state.scope_editor.set_timings_of(snap_id, true);
    }
}

/// Recall the currently-selected snapshot, optionally bypassing the scope.
///
/// `ignore_scope = false` is the standard recall: filter by `snapshot.scope`
/// (or, if the snapshot is `ApplyOnSave`, the scope filter is a no-op since
/// the stored data is already inside the scope).
///
/// `ignore_scope = true` only makes sense for `ApplyOnRecall` snapshots:
/// fire every stored parameter regardless of scope, so the operator can jump
/// into a cue list mid-show without dragging accumulated partial changes
/// along. The button gating in the UI prevents this from being clicked on
/// `ApplyOnSave` snapshots, but the engine handles either input gracefully.
#[allow(clippy::too_many_arguments)]
fn recall_selected_snapshot(
    snap_state: &mut SnapshotsTabState,
    cue_manager: &Arc<RwLock<CueManager>>,
    palette_manager: &Arc<RwLock<PaletteManager>>,
    snapshot_engine: &Option<Arc<SnapshotEngine>>,
    runtime: &tokio::runtime::Handle,
    ui_tx: &std::sync::mpsc::Sender<UiEvent>,
    ignore_scope: bool,
) {
    let Some(snap_id) = snap_state.selected_snapshot_id else {
        return;
    };
    recall_snapshot_by_id(
        snap_id,
        cue_manager,
        palette_manager,
        snapshot_engine,
        runtime,
        ui_tx,
        ignore_scope,
    );
    snap_state.status_message = Some(if ignore_scope {
        "Recalling without scope...".into()
    } else {
        "Recalling...".into()
    });
}

/// Recall a snapshot by id (no `SnapshotsTabState` needed). Used by the tab's
/// Recall buttons (via `recall_selected_snapshot`) and by the post-capture
/// confirmation popup's "Reload to verify" button. Emits `SnapshotRecalled`
/// on completion. No-op if the engine isn't connected or the id is unknown.
#[allow(clippy::too_many_arguments)]
pub fn recall_snapshot_by_id(
    snap_id: Uuid,
    cue_manager: &Arc<RwLock<CueManager>>,
    palette_manager: &Arc<RwLock<PaletteManager>>,
    snapshot_engine: &Option<Arc<SnapshotEngine>>,
    runtime: &tokio::runtime::Handle,
    ui_tx: &std::sync::mpsc::Sender<UiEvent>,
    ignore_scope: bool,
) {
    let Some(engine) = snapshot_engine.clone() else {
        return;
    };
    let cue_mgr = cue_manager.clone();
    let pmgr = palette_manager.clone();
    let tx = ui_tx.clone();

    runtime.spawn(async move {
        // Read the snapshot + scope under the cue-manager lock.
        let mgr = cue_mgr.read().await;
        let Some(snapshot) = mgr.snapshots.get(&snap_id).cloned() else {
            return;
        };
        let scope = snapshot.scope.clone();
        let name = snapshot.name.clone();
        drop(mgr);

        // Clone palettes and drop the read guard BEFORE the recall await:
        // holding it across the recall (which takes state.write per param) forms
        // an ABBA deadlock with the palette-absorb loop. See palette_tracker.rs.
        let palettes = pmgr.read().await.palettes.clone();
        let result = engine
            .recall(&snapshot, &scope, &palettes, ignore_scope)
            .await;

        // Emit a recall-specific event so the status reads "Recalled …",
        // not "Captured …". The handler adds the "(N params sent)" suffix.
        let display = if ignore_scope {
            format!("{name} (no scope)")
        } else {
            name.clone()
        };
        let _ = tx.send(UiEvent::SnapshotRecalled {
            name: display,
            params_sent: result.parameters_sent,
        });
    });
}

/// An export to QLab or Go.dot in progress, until this is dropped.
struct ExportGuard(Arc<AtomicBool>);

impl Drop for ExportGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Start an export, or `None` while another one runs. QLab builds cues
/// through its one "selected" cue, so two exports would write into each
/// other's; two first captures of a snapshot would make two Go.dot cues.
fn start_export(snap_state: &mut SnapshotsTabState) -> Option<ExportGuard> {
    if snap_state.export_running.swap(true, Ordering::SeqCst) {
        snap_state.status_message = Some("An export is still running: wait for it to end".into());
        return None;
    }
    Some(ExportGuard(snap_state.export_running.clone()))
}

/// Phase D: spawn a background task that builds the per-parameter QLab
/// export (one network cue per stored parameter, all in a group) and fires
/// it at the configured QLab address. Reports success/failure via
/// `UiEvent::SnapshotCaptured` (used here as a generic status message
/// channel — Phase D doesn't have a dedicated event variant).
fn qlab_export_full_snapshot(
    snap_state: &mut SnapshotsTabState,
    console_state: &Arc<RwLock<ConsoleState>>,
    cue_manager: &Arc<RwLock<CueManager>>,
    palette_manager: &Arc<RwLock<PaletteManager>>,
    qlab_ip: String,
    qlab_port: u16,
    qlab_patch: i32,
    runtime: &tokio::runtime::Handle,
    ui_tx: &std::sync::mpsc::Sender<UiEvent>,
) {
    let Some(snap_id) = snap_state.selected_snapshot_id else {
        return;
    };
    let Some(running) = start_export(snap_state) else {
        return;
    };
    let cue_mgr = cue_manager.clone();
    let pal_mgr = palette_manager.clone();
    let st = console_state.clone();
    let tx = ui_tx.clone();

    runtime.spawn(async move {
        let _running = running;
        // Pull the snapshot under the cue-manager lock.
        let mgr = cue_mgr.read().await;
        let Some(snapshot) = mgr.snapshots.get(&snap_id).cloned() else {
            return;
        };
        drop(mgr);

        let pmgr = pal_mgr.read().await;
        let palettes = pmgr.palettes.clone();
        drop(pmgr);

        // The cues carry GP bus numbers, so they need the desk's bus split.
        let layout = st.read().await.config.mix_output_types.clone();
        let layout = (!layout.is_empty()).then_some(layout);
        let sequence = build_snapshot_cues(&snapshot, &palettes, qlab_patch, layout.as_deref());
        let child_count = sequence.network_cues.len();

        match QLabClient::new(&qlab_ip, qlab_port).await {
            Ok(client) => match client.send_sequence(&sequence).await {
                Ok(sent) => {
                    let _ = tx.send(UiEvent::SnapshotCaptured {
                        name: format!(
                            "Exported '{}' to QLab: {child_count} cues, {sent} OSC messages",
                            snapshot.name
                        ),
                        param_count: child_count,
                    });
                }
                Err(e) => {
                    let _ = tx.send(UiEvent::SnapshotCaptured {
                        name: format!("QLab export failed: {e}"),
                        param_count: 0,
                    });
                }
            },
            Err(e) => {
                let _ = tx.send(UiEvent::SnapshotCaptured {
                    name: format!("QLab connect failed: {e}"),
                    param_count: 0,
                });
            }
        }
    });

    snap_state.status_message = Some("Exporting to QLab...".into());
}

/// Phase D: spawn a background task that builds the single-trigger-cue
/// QLab sequence (one network cue whose customString is `/snapshot/recall
/// <name>`) and fires it. Used for large snapshots where pushing every
/// parameter as its own cue would stall QLab.
fn qlab_create_trigger_cue(
    snap_state: &mut SnapshotsTabState,
    cue_manager: &Arc<RwLock<CueManager>>,
    qlab_ip: String,
    qlab_port: u16,
    qlab_patch: i32,
    runtime: &tokio::runtime::Handle,
    ui_tx: &std::sync::mpsc::Sender<UiEvent>,
) {
    let Some(snap_id) = snap_state.selected_snapshot_id else {
        return;
    };
    let Some(running) = start_export(snap_state) else {
        return;
    };
    let cue_mgr = cue_manager.clone();
    let tx = ui_tx.clone();

    runtime.spawn(async move {
        let _running = running;
        let mgr = cue_mgr.read().await;
        let Some(snapshot) = mgr.snapshots.get(&snap_id).cloned() else {
            return;
        };
        drop(mgr);

        let sequence = build_snapshot_load_cue(&snapshot.name, qlab_patch);

        match QLabClient::new(&qlab_ip, qlab_port).await {
            Ok(client) => match client.send_sequence(&sequence).await {
                Ok(sent) => {
                    let _ = tx.send(UiEvent::SnapshotCaptured {
                        name: format!(
                            "Trigger cue created in QLab for '{}' ({sent} OSC messages)",
                            snapshot.name
                        ),
                        param_count: sent,
                    });
                }
                Err(e) => {
                    let _ = tx.send(UiEvent::SnapshotCaptured {
                        name: format!("QLab trigger cue failed: {e}"),
                        param_count: 0,
                    });
                }
            },
            Err(e) => {
                let _ = tx.send(UiEvent::SnapshotCaptured {
                    name: format!("QLab connect failed: {e}"),
                    param_count: 0,
                });
            }
        }
    });

    snap_state.status_message = Some("Creating QLab trigger cue...".into());
}

/// The QLab half of the export row (Phase D), two flavours mirroring
/// WFS-DIY's snapshot exports:
///
/// - "QLab trigger cue" — a single network cue whose customString is
///   `/snapshot/recall <name>`. Best for large snapshots: QLab fires one cue
///   and the app does the heavy lifting via the Phase E listener.
/// - "QLab export" — one network cue per stored parameter, all in a group.
///   QLab holds the data and fires each cue directly to the console. Best for
///   small snapshots where the operator wants the cues visible inside QLab.
#[allow(clippy::too_many_arguments)]
fn draw_qlab_export_buttons(
    ui: &mut egui::Ui,
    snap_state: &mut SnapshotsTabState,
    console_state: &Arc<RwLock<ConsoleState>>,
    cue_manager: &Arc<RwLock<CueManager>>,
    palette_manager: &Arc<RwLock<PaletteManager>>,
    cueing: &CueingTarget<'_>,
    has_selection: bool,
    runtime: &tokio::runtime::Handle,
    ui_tx: &std::sync::mpsc::Sender<UiEvent>,
) {
    let can_export = has_selection && !snap_state.export_running.load(Ordering::SeqCst);
    let target = format!("{}:{}", cueing.qlab_ip, cueing.qlab_port);

    // Kept as explicit scoped buttons (not row_action_button) because we need
    // each Response for its tooltip.
    let trigger_resp = ui
        .scope(|ui| {
            ui.spacing_mut().button_padding = egui::Vec2::new(12.0, 4.0);
            ui.add_enabled(
                can_export,
                theme::action_button(
                    "QLab trigger cue",
                    theme::ACCENT_BLUE,
                    egui::Vec2::new(140.0, theme::ROW_H),
                ),
            )
        })
        .inner
        .on_hover_text(help(HelpKey::SnapshotQlabCreateTrigger).replace("{target}", &target));
    if trigger_resp.clicked() {
        qlab_create_trigger_cue(
            snap_state,
            cue_manager,
            cueing.qlab_ip.to_string(),
            cueing.qlab_port,
            cueing.qlab_patch_app,
            runtime,
            ui_tx,
        );
    }

    let export_resp = ui
        .scope(|ui| {
            ui.spacing_mut().button_padding = egui::Vec2::new(12.0, 4.0);
            ui.add_enabled(
                can_export,
                theme::action_button(
                    "QLab export",
                    theme::ACCENT_BLUE,
                    egui::Vec2::new(110.0, theme::ROW_H),
                ),
            )
        })
        .inner
        .on_hover_text(help(HelpKey::SnapshotQlabExportFull).replace("{target}", &target));
    if export_resp.clicked() {
        qlab_export_full_snapshot(
            snap_state,
            console_state,
            cue_manager,
            palette_manager,
            cueing.qlab_ip.to_string(),
            cueing.qlab_port,
            cueing.qlab_patch_console,
            runtime,
            ui_tx,
        );
    }
}

/// The Go.dot half of the export row: "Go.dot recall cue" (with its
/// "ignore scope" box) and "Go.dot console capture". Each captures one cue
/// after Go.dot's standby, or updates the cue the snapshot already has
/// there (contract `docs/godot-authoring-protocol-0.1.md` §7.2).
#[allow(clippy::too_many_arguments)]
fn draw_godot_export_buttons(
    ui: &mut egui::Ui,
    snap_state: &mut SnapshotsTabState,
    console_state: &Arc<RwLock<ConsoleState>>,
    cue_manager: &Arc<RwLock<CueManager>>,
    palette_manager: &Arc<RwLock<PaletteManager>>,
    cueing: &CueingTarget<'_>,
    has_selection: bool,
    runtime: &tokio::runtime::Handle,
    ui_tx: &std::sync::mpsc::Sender<UiEvent>,
) {
    let can_export = has_selection && !snap_state.export_running.load(Ordering::SeqCst);
    let target = format!(
        "{}:{}",
        if cueing.godot_ip.trim().is_empty() {
            "127.0.0.1"
        } else {
            cueing.godot_ip.trim()
        },
        cueing.godot_port
    );

    let recall_resp = ui
        .scope(|ui| {
            ui.spacing_mut().button_padding = egui::Vec2::new(12.0, 4.0);
            ui.add_enabled(
                can_export,
                theme::action_button(
                    "Go.dot recall cue",
                    theme::ACCENT_BLUE,
                    egui::Vec2::new(140.0, theme::ROW_H),
                ),
            )
        })
        .inner
        .on_hover_text(help(HelpKey::SnapshotGodotRecall).replace("{target}", &target));
    if recall_resp.clicked() {
        let ignore_scope = snap_state.godot_ignore_scope;
        godot_capture(
            snap_state,
            console_state,
            cue_manager,
            palette_manager,
            GoDotExport::Recall { ignore_scope },
            cueing,
            runtime,
            ui_tx,
        );
    }
    ui.checkbox(&mut snap_state.godot_ignore_scope, "ignore scope")
        .on_hover_text(help(HelpKey::SnapshotGodotIgnoreScope));

    let console_resp = ui
        .scope(|ui| {
            ui.spacing_mut().button_padding = egui::Vec2::new(12.0, 4.0);
            ui.add_enabled(
                can_export,
                theme::action_button(
                    "Go.dot console capture",
                    theme::ACCENT_BLUE,
                    egui::Vec2::new(170.0, theme::ROW_H),
                ),
            )
        })
        .inner
        .on_hover_text(help(HelpKey::SnapshotGodotExportConsole).replace("{target}", &target));
    if console_resp.clicked() {
        godot_capture(
            snap_state,
            console_state,
            cue_manager,
            palette_manager,
            GoDotExport::Console,
            cueing,
            runtime,
            ui_tx,
        );
    }
}

/// Which of the two Go.dot captures to make.
#[derive(Clone, Copy, Debug, PartialEq)]
enum GoDotExport {
    /// One message back to this app: `/s21/snapshot/recall s:"<uuid>"`, or
    /// `recall_full` with "ignore scope".
    Recall { ignore_scope: bool },
    /// One message per stored parameter, straight at the console.
    Console,
}

/// Spawn a capture of the selected snapshot into Go.dot: build the cue,
/// give it the snapshot's Go.dot identifier (or a fresh one), capture it
/// after Go.dot's standby (or update it in place), and report. The identifier
/// is kept on the snapshot (an edit: the show then differs from what was
/// saved) when the cue is in Go.dot or may be, so the next capture updates it.
/// Reports `UiEvent::GoDotCaptured`, or `GoDotCaptureFailed` on a refusal or
/// silence.
#[allow(clippy::too_many_arguments)]
fn godot_capture(
    snap_state: &mut SnapshotsTabState,
    console_state: &Arc<RwLock<ConsoleState>>,
    cue_manager: &Arc<RwLock<CueManager>>,
    palette_manager: &Arc<RwLock<PaletteManager>>,
    export: GoDotExport,
    cueing: &CueingTarget<'_>,
    runtime: &tokio::runtime::Handle,
    ui_tx: &std::sync::mpsc::Sender<UiEvent>,
) {
    let Some(snap_id) = snap_state.selected_snapshot_id else {
        return;
    };
    let Some(running) = start_export(snap_state) else {
        return;
    };
    let cue_mgr = cue_manager.clone();
    let pal_mgr = palette_manager.clone();
    let st = console_state.clone();
    let tx = ui_tx.clone();
    let godot_ip = cueing.godot_ip.to_string();
    let godot_port = cueing.godot_port;

    runtime.spawn(async move {
        let _running = running;
        let Some(snapshot) = cue_mgr.read().await.snapshots.get(&snap_id).cloned() else {
            return;
        };
        let mut cue: GoDotCue = match export {
            GoDotExport::Recall { ignore_scope } => {
                godot_cue_builder::build_snapshot_recall_cue(&snapshot, ignore_scope)
            }
            GoDotExport::Console => {
                let palettes = pal_mgr.read().await.palettes.clone();
                // The cues carry GP bus numbers, so they need the desk's bus split.
                let layout = st.read().await.config.mix_output_types.clone();
                let layout = (!layout.is_empty()).then_some(layout);
                godot_cue_builder::build_console_capture(&snapshot, &palettes, layout.as_deref())
            }
        };
        cue.id = snapshot
            .godot_cue_id
            .clone()
            .filter(|id| godot_cue_builder::is_cue_id(id))
            .unwrap_or_else(godot_cue_builder::new_cue_id);
        let what = match export {
            GoDotExport::Recall { .. } => "recall cue",
            GoDotExport::Console => "console capture",
        };

        let result = match GoDotClient::new(&godot_ip, godot_port).await {
            Ok(client) => {
                client
                    .capture(godot_cue_builder::WHERE_STANDBY, "", &cue)
                    .await
            }
            Err(e) => Err(e),
        };
        let may_exist = match &result {
            Ok(_) => true,
            Err(e) => e.cue_may_exist(),
        };
        if may_exist
            && !cue_mgr
                .write()
                .await
                .set_godot_cue_id(snap_id, cue.id.clone())
        {
            tracing::warn!(%snap_id, cue.id, "Go.dot capture: the snapshot was deleted meanwhile");
        }
        match result {
            Ok(acks) => {
                let (outcome, number, name) = match acks.first() {
                    Some(GoDotAck::Captured {
                        outcome,
                        number,
                        name,
                        ..
                    }) => (outcome.clone(), number.clone(), name.clone()),
                    _ => ("created".to_string(), String::new(), cue.name.clone()),
                };
                let _ = tx.send(UiEvent::GoDotCaptured {
                    outcome,
                    number,
                    name,
                    messages: cue.messages.len(),
                    what: what.to_string(),
                });
            }
            Err(e) => {
                let incomplete = if may_exist {
                    " The cue may be in Go.dot, incomplete: capture it again, which updates \
                     that same cue."
                } else {
                    ""
                };
                let _ = tx.send(UiEvent::GoDotCaptureFailed(format!(
                    "Go.dot {what} for '{}' failed: {e}{incomplete}",
                    snapshot.name
                )));
            }
        }
    });

    snap_state.status_message = Some(match export {
        GoDotExport::Recall { .. } => "Capturing the recall cue into Go.dot...".into(),
        GoDotExport::Console => "Capturing the console into Go.dot...".into(),
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::channel::ChannelId;
    use crate::model::parameter::ParameterPath;

    #[test]
    fn trigger_args_round_trip_through_the_editor() {
        let s = |t: &str| OscArg::Str(t.into());
        let args = vec![
            s("Act 1"),
            // What an earlier version stored for a typed "Act 1".
            s("\"Act"),
            s("1\""),
            s(""),
            s("  two  spaces\t"),
            s("say \"hi\" now"),
            s("C:\\dir\\"),
            s("\\\""),
            s("12"),
            s("true"),
            s("Übung 1"),
            OscArg::Int(-3),
            OscArg::Float(2.0),
            OscArg::Float(1e-10),
            OscArg::Float(f32::MAX),
            OscArg::Bool(false),
        ];
        assert_eq!(parse_osc_args(&osc_args_to_text(&args)), args);
        for a in args {
            let one = [a];
            assert_eq!(parse_osc_args(&osc_args_to_text(&one)), one);
        }
    }

    #[test]
    fn typed_trigger_args() {
        let s = |t: &str| OscArg::Str(t.into());
        assert_eq!(
            parse_osc_args(r#" /cue "Act 1" 12 "Q3"  0.5 true "#),
            [
                s("/cue"),
                s("Act 1"),
                OscArg::Int(12),
                s("Q3"),
                OscArg::Float(0.5),
                OscArg::Bool(true)
            ]
        );
        assert_eq!(parse_osc_args(r#""say \"hi\"""#), [s("say \"hi\"")]);
        // As before quoting took spaces: lone quote marks and backslashes.
        assert_eq!(parse_osc_args(r#"5" "Act"#), [s("5\""), s("\"Act")]);
        assert_eq!(parse_osc_args(r#""a"b" ""#), [s("a\"b"), s("\"")]);
        assert_eq!(parse_osc_args(r#""C:\x\""#), [s("C:\\x\\")]);
    }

    /// A snapshot whose scope is the fader of `scope_input`.
    fn snapshot(mgr: &mut CueManager, name: &str, scope_input: u16) -> Uuid {
        let scope = crate::model::snapshot::ChannelScope::new(
            ChannelId::Input(scope_input),
            std::collections::HashSet::from([ParameterPath::Fader]),
        );
        let snap = Snapshot::new(
            name.into(),
            crate::model::snapshot::ScopeTemplate::new("scope".into(), vec![scope]),
            crate::model::snapshot::SnapshotData::new(),
            SnapshotKind::ApplyOnRecall,
        );
        let id = snap.id;
        mgr.add_snapshot(snap);
        id
    }

    // ── Exports to QLab and Go.dot ──

    /// A second QLab export would send its `/cue/selected/*` messages in
    /// between the first one's.
    #[test]
    fn a_second_export_waits_for_the_first() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        // As when connected: an export needs the trigger listener.
        let _listening = crate::osc::qlab_reply::global().listening();
        let qlab = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        qlab.set_read_timeout(Some(std::time::Duration::from_millis(400)))
            .unwrap();
        let port = qlab.local_addr().unwrap().port();
        let mut mgr = CueManager::new(crate::model::snapshot::CueList::default());
        let id = snapshot(&mut mgr, "Verse", 1);
        let cues = Arc::new(RwLock::new(mgr));
        let (tx, rx) = std::sync::mpsc::channel();
        let mut state = SnapshotsTabState {
            selected_snapshot_id: Some(id),
            ..Default::default()
        };
        for _ in 0..2 {
            qlab_create_trigger_cue(
                &mut state,
                &cues,
                "127.0.0.1".into(),
                port,
                1,
                rt.handle(),
                &tx,
            );
        }
        let refused = state.status_message.as_ref().unwrap().text.clone();
        assert!(refused.contains("still running"), "{refused}");
        let mut buf = [0u8; 1024];
        let mut groups = 0;
        while let Ok((n, _)) = qlab.recv_from(&mut buf) {
            let (_, p) = rosc::decoder::decode_udp(&buf[..n]).unwrap();
            groups += usize::from(format!("{p:?}").contains("\"/new\""));
        }
        assert_eq!(groups, 1);

        // Nobody answers, so the export gives up, and another one may start.
        rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while state.export_running.load(Ordering::SeqCst) {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// A capture whose answer was lost may have made its cue: the next one
    /// must name the same cue, not draw a new identifier.
    #[test]
    fn a_failed_go_dot_capture_is_retried_on_the_same_cue() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let godot = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        godot
            .set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        let mut mgr = CueManager::new(crate::model::snapshot::CueList::default());
        let id = snapshot(&mut mgr, "Verse", 1);
        let cues = Arc::new(RwLock::new(mgr));
        let console = Arc::new(RwLock::new(ConsoleState::new(
            crate::model::config::ConsoleConfig::default(),
        )));
        let palettes = Arc::new(RwLock::new(PaletteManager::new()));
        let (tx, rx) = std::sync::mpsc::channel();
        let mut state = SnapshotsTabState {
            selected_snapshot_id: Some(id),
            ..Default::default()
        };
        let cueing = CueingTarget {
            system: CueingSystem::GoDot,
            qlab_ip: "127.0.0.1",
            qlab_port: 53000,
            qlab_patch_app: 1,
            qlab_patch_console: 2,
            godot_ip: "127.0.0.1",
            godot_port: godot.local_addr().unwrap().port(),
        };
        let mut captured_id = || {
            state.export_running = Arc::default();
            godot_capture(
                &mut state,
                &console,
                &cues,
                &palettes,
                GoDotExport::Recall {
                    ignore_scope: false,
                },
                &cueing,
                rt.handle(),
                &tx,
            );
            let mut buf = [0u8; 2048];
            let (n, _) = godot.recv_from(&mut buf).unwrap();
            let (_, p) = rosc::decoder::decode_udp(&buf[..n]).unwrap();
            let rosc::OscPacket::Message(m) = p else {
                panic!("expected a message");
            };
            let failure = match rx.recv_timeout(std::time::Duration::from_secs(5)) {
                Ok(UiEvent::GoDotCaptureFailed(text)) => text,
                other => panic!("{other:?}"),
            };
            assert!(failure.contains("capture it again"), "{failure}");
            format!("{:?}", m.args[3])
        };
        let first = captured_id();
        assert_eq!(captured_id(), first);
        let kept = cues.blocking_read().snapshots[&id].godot_cue_id.clone();
        assert!(first.contains(&kept.unwrap()));
    }

    // ── Leaving a cue with unsaved edits, with real input ──

    /// A rig that draws the whole tab and feeds it input events, the way the
    /// app does each frame, on a show with two cues.
    struct CueRig {
        runtime: tokio::runtime::Runtime,
        ctx: egui::Context,
        state: SnapshotsTabState,
        palettes_ui: PalettesUiState,
        console: Arc<RwLock<ConsoleState>>,
        cue_manager: Arc<RwLock<CueManager>>,
        palette_manager: Arc<RwLock<PaletteManager>>,
        dirty_tracker: Arc<RwLock<DirtyTracker>>,
        dispatcher: Arc<crate::console::trigger_dispatcher::TriggerDispatcher>,
        ui_tx: std::sync::mpsc::Sender<UiEvent>,
        _ui_rx: std::sync::mpsc::Receiver<UiEvent>,
        cues: [Uuid; 2],
    }

    const SCREEN: egui::Vec2 = egui::vec2(1600.0, 1000.0);

    impl CueRig {
        fn new() -> Self {
            let mut mgr = CueManager::new(crate::model::snapshot::CueList::default());
            let mut ids = Vec::new();
            for (num, name) in [(1.0, "Overture"), (2.0, "Finale")] {
                let mut cue = Cue::new(num, name.into());
                cue.console_snapshot = Some(num as i32);
                ids.push(cue.id);
                mgr.add_cue(cue);
            }
            let cue_manager = Arc::new(RwLock::new(mgr));
            let (ui_tx, ui_rx) = std::sync::mpsc::channel();
            let mut rig = CueRig {
                runtime: tokio::runtime::Runtime::new().unwrap(),
                ctx: egui::Context::default(),
                state: SnapshotsTabState::default(),
                palettes_ui: PalettesUiState::default(),
                console: Arc::new(RwLock::new(ConsoleState::new(
                    crate::model::config::ConsoleConfig::default(),
                ))),
                dispatcher: crate::console::trigger_dispatcher::TriggerDispatcher::new(
                    crate::console::midi_engine::MidiEngine::new(),
                    cue_manager.clone(),
                    None,
                ),
                cue_manager,
                palette_manager: Arc::new(RwLock::new(PaletteManager::new())),
                dirty_tracker: Arc::new(RwLock::new(DirtyTracker::new())),
                ui_tx,
                _ui_rx: ui_rx,
                cues: [ids[0], ids[1]],
            };
            for _ in 0..4 {
                rig.frame(vec![]);
            }
            rig
        }

        fn frame(&mut self, events: Vec<egui::Event>) {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, SCREEN)),
                events,
                ..Default::default()
            };
            let auto_update = Arc::new(AtomicBool::new(false));
            let connected = Arc::new(AtomicBool::new(false));
            let sync = SharedSyncDirection::new(SnapshotSyncDirection::Off);
            let cueing = CueingTarget {
                system: CueingSystem::default(),
                qlab_ip: "127.0.0.1",
                qlab_port: 53000,
                qlab_patch_app: 1,
                qlab_patch_console: 2,
                godot_ip: "127.0.0.1",
                godot_port: 53100,
            };
            let _ = self.ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    draw_snapshots_tab(
                        ui,
                        &mut self.state,
                        &mut self.palettes_ui,
                        &self.console,
                        &self.cue_manager,
                        &self.palette_manager,
                        &None,
                        &self.dirty_tracker,
                        &auto_update,
                        &sync,
                        crate::model::operating_mode::OperatingMode::default(),
                        &cueing,
                        &connected,
                        &self.dispatcher,
                        self.runtime.handle(),
                        &self.ui_tx,
                    );
                });
            });
        }

        /// Move there, press and release, one event per frame.
        fn click(&mut self, pos: egui::Pos2) {
            self.frame(vec![egui::Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                self.frame(vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                }]);
            }
            self.frame(vec![]);
        }

        fn key(&mut self, key: egui::Key) {
            for pressed in [true, false] {
                self.frame(vec![egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }]);
            }
            self.frame(vec![]);
        }

        /// Where a cue's row is in the list: with nothing selected and nothing
        /// edited, click up the cue column from the bottom (the list is the
        /// last thing in it) until that cue is the selection.
        fn row_of(&mut self, cue: Uuid) -> egui::Pos2 {
            assert!(self.state.selected_cue_id.is_none());
            let x = SCREEN.x * 5.0 / 6.0;
            let mut y = SCREEN.y - 4.0;
            while y > SCREEN.y / 3.0 {
                let pos = egui::pos2(x, y);
                self.click(pos);
                match self.state.selected_cue_id {
                    Some(id) if id == cue => {
                        self.click(pos); // deselect again
                        assert!(self.state.selected_cue_id.is_none());
                        return pos;
                    }
                    Some(_) => self.click(pos),
                    None => {}
                }
                y -= 5.0;
            }
            panic!("the cue's row is not on screen");
        }

        /// The question's popup, when it is up.
        fn prompt_rect(&self) -> Option<egui::Rect> {
            self.state.pending_cue_selection?;
            self.ctx
                .memory(|m| m.area_rect(egui::Id::new("cue_discard_prompt_modal")))
        }

        /// Click the popup's "Discard changes" (its first, bottom-left button).
        fn click_discard(&mut self) {
            let rect = self.prompt_rect().expect("the question is up");
            self.click(egui::pos2(rect.left() + 50.0, rect.bottom() - 20.0));
        }
    }

    /// Clicking away from a cue whose form has unsaved edits asks first, over
    /// the cue column: keeping (Esc) leaves the cue and its edits as they
    /// were, discarding goes where the click asked. Without edits the click
    /// just selects.
    #[test]
    fn leaving_an_edited_cue_asks_before_dropping_the_edits() {
        let mut rig = CueRig::new();
        let [first, second] = rig.cues;
        let row_first = rig.row_of(first);
        let row_second = rig.row_of(second);

        // Nothing edited: clicks move the selection freely.
        rig.click(row_first);
        assert_eq!(rig.state.selected_cue_id, Some(first));
        rig.click(row_second);
        assert_eq!(rig.state.selected_cue_id, Some(second));
        rig.click(row_first);
        assert_eq!(rig.state.editing_cue_name, "Overture");
        assert!(rig.prompt_rect().is_none());

        // Edit the name, then click the other cue: the question comes up over
        // the cue column and nothing has moved yet.
        rig.state.editing_cue_name = "Overture (long)".into();
        rig.frame(vec![]);
        rig.click(row_second);
        assert_eq!(rig.state.pending_cue_selection, Some(Some(second)));
        assert_eq!(rig.state.selected_cue_id, Some(first));
        let popup = rig.prompt_rect().expect("the question is up");
        let column_left = SCREEN.x * 2.0 / 3.0;
        assert!(
            popup.left() >= column_left && popup.right() <= SCREEN.x,
            "the popup {popup:?} sits on the cue column"
        );
        assert!(
            (popup.center().x - SCREEN.x * 5.0 / 6.0).abs() < 12.0,
            "{popup:?}"
        );

        // A click outside it (here on the list behind) reaches nothing and
        // means keep editing.
        rig.click(row_second);
        assert_eq!(rig.state.pending_cue_selection, None);
        assert_eq!(rig.state.selected_cue_id, Some(first));
        assert_eq!(rig.state.editing_cue_name, "Overture (long)");

        // So does Esc.
        rig.click(row_second);
        assert_eq!(rig.state.pending_cue_selection, Some(Some(second)));
        rig.key(egui::Key::Escape);
        assert_eq!(rig.state.pending_cue_selection, None);
        assert_eq!(rig.state.selected_cue_id, Some(first));
        assert_eq!(rig.state.editing_cue_name, "Overture (long)");

        // Ask again and discard: the other cue is selected and loaded.
        rig.click(row_second);
        assert_eq!(rig.state.pending_cue_selection, Some(Some(second)));
        rig.click_discard();
        assert_eq!(rig.state.pending_cue_selection, None);
        assert_eq!(rig.state.selected_cue_id, Some(second));
        assert_eq!(rig.state.editing_cue_name, "Finale");
        assert_eq!(
            rig.cue_manager.blocking_read().cue_list.cues[0].name,
            "Overture",
            "the discarded edit never reached the cue"
        );

        // Deselecting an edited cue (clicking its own row) asks too.
        rig.state.editing_cue_notes = "watch the conductor".into();
        rig.frame(vec![]);
        rig.click(row_second);
        assert_eq!(rig.state.pending_cue_selection, Some(None));
        assert_eq!(rig.state.selected_cue_id, Some(second));
        rig.click_discard();
        assert_eq!(rig.state.selected_cue_id, None);
        assert!(rig.state.editing_cue_notes.is_empty());
        assert!(rig.state.editing_cue_name.is_empty());
    }

    #[test]
    fn cue_columns_are_fixed_ordered_and_pill_hugs_the_right_edge() {
        let row = egui::Rect::from_min_size(egui::pos2(10.0, 50.0), egui::vec2(500.0, 22.0));
        let c = cue_columns(row);
        // Left to right, no overlaps.
        let order = [c.num, c.name, c.snap, c.flag, c.cs];
        for pair in order.windows(2) {
            assert!(pair[0].right() <= pair[1].left(), "{pair:?}");
        }
        assert_eq!(c.num.left(), row.left());
        assert_eq!(c.cs.right(), row.right());
        // The pill is the same width whatever the row number; the names share
        // what is left, the cue name taking the larger part.
        assert_eq!(
            c.cs.width(),
            cue_columns(row.expand2(egui::vec2(80.0, 0.0))).cs.width()
        );
        assert!(c.name.width() > c.snap.width());
        // Too narrow for the names: they collapse to nothing, never negative.
        let tiny = cue_columns(egui::Rect::from_min_size(row.min, egui::vec2(60.0, 22.0)));
        assert!(tiny.name.width() >= 0.0 && tiny.snap.width() >= 0.0);
    }

    #[test]
    fn natural_cmp_reads_numbers_by_value() {
        use std::cmp::Ordering::*;
        assert_eq!(natural_cmp("9 Prelude Bach", "10 System de jeu"), Less);
        assert_eq!(natural_cmp("Snap 2", "Snap 10"), Less);
        assert_eq!(natural_cmp("snap 2", "Snap 3"), Less, "case-insensitive");
        assert_eq!(natural_cmp("Cue 007", "Cue 7b"), Less);
        assert_eq!(natural_cmp("Intro", "Intro 2"), Less);
        assert_eq!(natural_cmp("abc", "abc"), Equal);
        // Equal when read naturally, the raw strings still decide.
        assert_ne!(natural_cmp("Cue 7", "Cue 07"), Equal);
    }

    #[test]
    fn sort_snapshots_by_each_key_and_direction() {
        let at = |s: i64| chrono::DateTime::from_timestamp(s, 0).unwrap();
        let make = |name: &str, created: i64, modified: i64| {
            let mut s = Snapshot::new(
                name.into(),
                crate::model::snapshot::ScopeTemplate::new("scope".into(), vec![]),
                crate::model::snapshot::SnapshotData::new(),
                SnapshotKind::ApplyOnRecall,
            );
            s.created_at = at(created);
            s.modified_at = at(modified);
            s
        };
        // Created in name order; "10 b" re-captured last, "9 a" never.
        let all = [
            make("2 c", 100, 150),
            make("9 a", 200, 200),
            make("10 b", 300, 900),
        ];
        let order = |key, ascending| {
            let mut v: Vec<&Snapshot> = all.iter().collect();
            sort_snapshots(&mut v, SnapshotSort { key, ascending });
            v.iter().map(|s| s.name.as_str()).collect::<Vec<_>>()
        };
        use SnapshotSortKey::*;
        assert_eq!(order(Name, true), ["2 c", "9 a", "10 b"]);
        assert_eq!(order(Name, false), ["10 b", "9 a", "2 c"]);
        assert_eq!(order(Modified, false), ["10 b", "9 a", "2 c"]);
        assert_eq!(order(Modified, true), ["2 c", "9 a", "10 b"]);
        assert_eq!(order(Created, true), ["2 c", "9 a", "10 b"]);
        assert_eq!(order(Created, false), ["10 b", "9 a", "2 c"]);

        // Same modification time: name breaks the tie, in either direction.
        let tied = [make("B", 1, 5), make("A", 2, 5)];
        for ascending in [true, false] {
            let mut v: Vec<&Snapshot> = tied.iter().collect();
            sort_snapshots(
                &mut v,
                SnapshotSort {
                    key: Modified,
                    ascending,
                },
            );
            assert_eq!(v[0].name, "A");
        }
    }

    #[test]
    fn select_recalled_follows_each_new_recall_only() {
        let mut mgr = CueManager::new(crate::model::snapshot::CueList::default());
        let (a, b) = (snapshot(&mut mgr, "A", 1), snapshot(&mut mgr, "B", 2));
        let cue_manager = Arc::new(RwLock::new(mgr));
        let recall = |id| cue_manager.try_write().unwrap().set_last_recalled(id);
        let follow =
            |st: &mut SnapshotsTabState| follow_recalled_snapshot(st, &cue_manager, 8, 8, 10);
        let mut st = SnapshotsTabState::default();

        // Off: recalls leave the selection alone.
        recall(a);
        follow(&mut st);
        assert_eq!(st.selected_snapshot_id, None);

        // Turning it on picks up the latest recall straight away.
        st.select_recalled = true;
        follow(&mut st);
        assert_eq!(st.selected_snapshot_id, Some(a));
        assert!(st.scroll_to_selected_snapshot);

        // The operator picks another snapshot by hand: no recall since, so
        // the next frames leave that choice alone.
        st.selected_snapshot_id = Some(b);
        follow(&mut st);
        assert_eq!(st.selected_snapshot_id, Some(b));

        // Recalling the same snapshot again still counts as a new recall.
        recall(a);
        follow(&mut st);
        assert_eq!(st.selected_snapshot_id, Some(a));

        recall(b);
        follow(&mut st);
        assert_eq!(st.selected_snapshot_id, Some(b));

        // A recalled snapshot that has since been deleted selects nothing.
        st.selected_snapshot_id = None;
        recall(Uuid::new_v4());
        follow(&mut st);
        assert_eq!(st.selected_snapshot_id, None);
    }

    /// Re-capture saves the working scope, so "Select recalled" loads the
    /// recalled snapshot's scope into it, not leaving the previous one there
    /// to be written into the wrong snapshot.
    #[test]
    fn select_recalled_loads_the_recalled_snapshots_scope() {
        let mut mgr = CueManager::new(crate::model::snapshot::CueList::default());
        let (a, b) = (snapshot(&mut mgr, "A", 1), snapshot(&mut mgr, "B", 2));
        let cue_manager = Arc::new(RwLock::new(mgr));
        let recall = |id| cue_manager.try_write().unwrap().set_last_recalled(id);
        let follow =
            |st: &mut SnapshotsTabState| follow_recalled_snapshot(st, &cue_manager, 8, 8, 10);
        let scoped_inputs = |st: &SnapshotsTabState| {
            let mut v: Vec<ChannelId> = st.scope_editor.channel_paths.keys().cloned().collect();
            v.sort_by_key(|c| format!("{c:?}"));
            v
        };
        let mut st = SnapshotsTabState {
            select_recalled: true,
            ..Default::default()
        };

        recall(a);
        follow(&mut st);
        assert_eq!(scoped_inputs(&st), vec![ChannelId::Input(1)]);
        recall(b);
        follow(&mut st);
        assert_eq!(scoped_inputs(&st), vec![ChannelId::Input(2)]);

        // An open scope editor (an edit in progress) is not clobbered…
        st.scope_editor.window_open = true;
        recall(a);
        follow(&mut st);
        assert_eq!(st.selected_snapshot_id, Some(a));
        assert_eq!(scoped_inputs(&st), vec![ChannelId::Input(2)]);
        st.scope_editor.window_open = false;

        // …nor is a working scope that "Auto-preselect modified" drives.
        st.scope_editor.auto_preselect_modified = true;
        recall(a);
        follow(&mut st);
        assert_eq!(scoped_inputs(&st), vec![ChannelId::Input(2)]);
    }

    #[test]
    fn format_captured_params_sorts_and_formats() {
        let mut values: HashMap<ParameterAddress, ParameterValue> = HashMap::new();
        values.insert(
            ParameterAddress {
                channel: ChannelId::Input(41),
                parameter: ParameterPath::Fader,
            },
            ParameterValue::Float(0.04),
        );
        values.insert(
            ParameterAddress {
                channel: ChannelId::Input(41),
                parameter: ParameterPath::Mute,
            },
            ParameterValue::Bool(false),
        );
        values.insert(
            ParameterAddress {
                channel: ChannelId::Input(42),
                parameter: ParameterPath::Fader,
            },
            ParameterValue::Float(-10.04),
        );

        let out = format_captured_params(&values);

        // Sorted by label string.
        let labels: Vec<&str> = out.iter().map(|(l, _)| l.as_str()).collect();
        assert_eq!(
            labels,
            vec!["Input 41 · Fader", "Input 41 · Mute", "Input 42 · Fader"]
        );
        // Floats rounded to one decimal; bool as text.
        assert_eq!(out[0].1, "0.0");
        assert_eq!(out[1].1, "false");
        assert_eq!(out[2].1, "-10.0");
    }

    /// Audit ui-main-5: Re-capturing the recalled snapshot twice keeps its fade.
    #[test]
    fn a_second_recapture_keeps_the_fades() {
        use crate::model::parameter::{ParameterAddress, ParameterValue, TimingCategory};
        use crate::model::snapshot::CategoryTiming;

        let mut rig = CueRig::new();
        rig.state.select_recalled = true;
        let addr = ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::Fader,
        };
        let id = {
            let mut mgr = rig.cue_manager.blocking_write();
            let id = snapshot(&mut mgr, "Verse", 1);
            let mut scope = mgr.get_snapshot(&id).unwrap().scope.clone();
            scope.channel_scopes[0].category_timings.insert(
                TimingCategory::all_variants()[0],
                CategoryTiming {
                    fade_time_secs: 5.0,
                    ..Default::default()
                },
            );
            assert!(mgr.update_snapshot_scope(id, scope));
            mgr.set_last_recalled(id);
            id
        };
        // The tab follows the recall: selection, scope and timings.
        rig.frame(vec![]);
        assert_eq!(rig.state.selected_snapshot_id, Some(id));

        // What the desk holds, one Re-capture, and what is stored after it.
        let mut recapture = |db: f32| {
            rig.console
                .blocking_write()
                .update(addr.clone(), ParameterValue::Float(db));
            recapture_snapshot(
                &mut rig.state,
                &rig.console,
                &rig.cue_manager,
                &rig.dirty_tracker,
                rig.runtime.handle(),
                &rig.ui_tx,
            );
            rig._ui_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("the capture confirmation");
            for _ in 0..3 {
                rig.frame(vec![]);
            }
            assert_eq!(rig.state.selected_snapshot_id, Some(id), "still selected");
            let mgr = rig.cue_manager.blocking_read();
            let snap = mgr.get_snapshot(&id).unwrap();
            let ch = &snap.scope.channel_scopes[0];
            assert!(ch.paths.contains(&ParameterPath::Fader), "scope kept");
            assert_eq!(
                snap.data.values.get(&addr),
                Some(&ParameterValue::Float(db)),
                "re-captured"
            );
            ch.category_timings
                .values()
                .map(|t| t.fade_time_secs)
                .collect::<Vec<_>>()
        };
        assert_eq!(recapture(-3.0), [5.0], "control: the first keeps the fade");
        assert_eq!(recapture(-4.0), [5.0], "fades after the second Re-capture");
    }

    /// Pre-waits and fades stay with their snapshot: a Re-capture of another
    /// one keeps its own, and the next new one doesn't take them along.
    #[test]
    fn timings_do_not_move_to_another_snapshot() {
        use crate::model::parameter::TimingCategory;
        use crate::model::snapshot::CategoryTiming;
        let mut rig = CueRig::new();
        rig.state.select_recalled = true;
        let (a, b) = {
            let mut mgr = rig.cue_manager.blocking_write();
            let ids = [("A", 5.0), ("B", 7.0)].map(|(name, fade)| {
                let id = snapshot(&mut mgr, name, 1);
                let mut scope = mgr.get_snapshot(&id).unwrap().scope.clone();
                scope.channel_scopes[0].category_timings.insert(
                    TimingCategory::all_variants()[0],
                    CategoryTiming {
                        fade_time_secs: fade,
                        ..Default::default()
                    },
                );
                assert!(mgr.update_snapshot_scope(id, scope));
                id
            });
            mgr.set_last_recalled(ids[0]);
            (ids[0], ids[1])
        };
        rig.frame(vec![]);
        let fades = |rig: &CueRig, id: &Uuid| -> Vec<f32> {
            let mgr = rig.cue_manager.blocking_read();
            mgr.get_snapshot(id).unwrap().scope.channel_scopes[0]
                .category_timings
                .values()
                .map(|t| t.fade_time_secs)
                .collect()
        };
        let store = |rig: &mut CueRig, new: Option<&str>| {
            let act = match new {
                Some(name) => {
                    rig.state.new_snapshot_name = name.into();
                    capture_snapshot
                }
                None => recapture_snapshot,
            };
            act(
                &mut rig.state,
                &rig.console,
                &rig.cue_manager,
                &rig.dirty_tracker,
                rig.runtime.handle(),
                &rig.ui_tx,
            );
            match rig._ui_rx.recv_timeout(std::time::Duration::from_secs(5)) {
                Ok(UiEvent::SnapshotCaptureConfirm { snapshot_id, .. }) => snapshot_id,
                other => panic!("{other:?}"),
            }
        };
        store(&mut rig, None);
        assert_eq!(fades(&rig, &a), [5.0]);
        let new = store(&mut rig, Some("New"));
        assert!(fades(&rig, &new).is_empty());

        rig.state.selected_snapshot_id = Some(b);
        store(&mut rig, None);
        assert_eq!(fades(&rig, &b), [7.0]);
        assert_eq!(fades(&rig, &a), [5.0]);
    }
}
