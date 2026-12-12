//! Phase A: dedicated scope editor window with two-level collapsing.
//!
//! The editor presents one matrix per channel-type group (Inputs, Aux, Groups,
//! Matrix, Control Groups, Graphic EQ, Matrix Inputs). Each group is a
//! collapsible top-level section. Inside an expanded group, parameter sections
//! are themselves collapsible. Rows = individual `ParameterPath` variants
//! (maximum granularity), columns = channels in that group.
//!
//! Every header (corner / channel header / section header label / path row
//! label) is a one-click bulk toggle. Cells with no live data on the console
//! render greyed and ignore clicks. Channel column tooltips show the live
//! channel name from the console.
//!
//! Window state lives in [`state::ScopeEditorState`]. Open/Cancel/OK semantics:
//! opening takes a backup of the current selections; Cancel restores the
//! backup, OK commits the changes. Cancel, and the window's X, ask first
//! (discard / save and close / stay) when something changed.
//!
//! Right-clicking a Scope-tab cell opens a small editor next to it on the
//! value the selected snapshot stores for that cell, with a switch for the
//! cell's place in the scope. Those edits are staged: OK writes them to the
//! snapshot (values, and for the edited cells their place in its scope),
//! Cancel drops them. With no snapshot selected the editor works on the
//! console's live value instead, sent when confirmed. Right-clicking a
//! Pre-wait or Fade cell types its seconds.
//!
//! The toolbar's four mode buttons pick what the grid edits: the working
//! scope (Scope), its per-category timings (Pre-wait, Fade), or the show's
//! safe (Safe). The safe is a separate, show-wide matrix on the same grid,
//! drawn in red: a safed parameter is never sent by a recall, whatever a
//! snapshot's scope says. It is not part of the working scope, so templates
//! and "Save scope to snapshot" leave it alone, and it acts as it is edited.
//! It is the app's own safe, unrelated to the console Recall Safe mirrored by
//! the footer buttons.
//!
//! See [Documentation/DiGiCo S OSC Commandset_OSCpaths.csv] for the source of
//! truth that drives `ParameterPath::available_for_channel`.
//!
//! ## Module layout (audit M5 — split from a 2,040-LOC monolith)
//!
//! - [`state`] — selection / filter / lifecycle state. Pure logic, no egui.
//!   All 18 unit tests live here.
//! - [`channel_grid`] — matrix rendering. Reads / mutates `ScopeEditorState`
//!   via public methods. Pure egui code.
//! - This `mod.rs` — public surface (`draw_scope_window`, `ScopeWindowOutcome`,
//!   `ScopeWindowResult`) plus per-frame `GroupRenderData` assembly that the
//!   matrix renderer consumes.

mod channel_grid;
mod state;

pub use state::{CellTarget, ChannelGroup, ScopeEditMode, ScopeEditorState};

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use eframe::egui;
use tokio::sync::RwLock;
use uuid::Uuid;

use crate::console::cue_manager::CueManager;
use crate::console::palette_manager::PaletteManager;
use crate::model::channel::ChannelId;
use crate::model::dirty_tracker::DirtyTracker;
use crate::model::parameter::{ParameterAddress, ParameterPath, ParameterValue, TimingCategory};
use crate::model::snapshot::{SnapshotCellEdit, SnapshotKind};
use crate::model::state::ConsoleState;
use crate::model::value_text::ValueKind;
use crate::ui::help::{HelpKey, help};
use crate::ui::recall_scope_popup::{RecallPopupKind, draw_recall_popup};
use crate::ui::theme;
use channel_grid::{
    CHANNEL_HEADER_HEIGHT, CellInfoSource, GroupRenderData, MATRIX_INNER_MARGIN,
    draw_channel_group_block, draw_channel_header_row, timing_keys_in_order,
};

// ── Window-rendering entrypoint ─────────────────────────────────────

/// Outcome of a single `draw_scope_window` frame. Carries the window
/// open/close result plus any deferred side effects the caller needs to
/// dispatch on the dirty tracker (which the editor only has read access to
/// during render).
#[derive(Debug, Default)]
pub struct ScopeWindowOutcome {
    pub status: ScopeWindowResult,
    /// True if the operator clicked "Clear changes" — the caller should
    /// acquire a write lock on the dirty tracker and call `clear()`.
    pub clear_dirty_requested: bool,
    /// True if the operator clicked "Save scope to '<snapshot>'" — the caller
    /// should write the current scope (`begin_scope_save`) into the selected
    /// snapshot's scope (data untouched) and report the result with
    /// `finish_scope_save`. The window stays open.
    pub apply_to_selected_requested: bool,
    /// True if Cancel (or the X) put the safe matrix back as it was when the
    /// window opened. Safe edits act as they are made, so the caller tells
    /// the operator they were discarded.
    pub safe_reverted: bool,
    /// Snapshot cell edits made with the right-click editor, handed over by
    /// OK (or "Save and close"): one batch per snapshot id. The caller writes
    /// each with `CueManager::apply_snapshot_edits`. Empty otherwise.
    pub snapshot_edits: Vec<(Uuid, Vec<SnapshotCellEdit>)>,
    /// A live value confirmed in the right-click editor with no snapshot
    /// selected: the caller sends it to the console now.
    pub live_send: Option<(ParameterAddress, ParameterValue)>,
}

/// Whether a value confirmed in the right-click editor's live mode can go to
/// the console right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveLink {
    Ready,
    /// Offline mode: sends are dropped, so none is offered.
    Offline,
    Disconnected,
}

/// What the app tells the window each frame, beyond the console mirror.
pub struct ScopeWindowEnv<'a> {
    /// The snapshot selected in the Snapshots tab. Decides what a right-click
    /// edits: that snapshot's stored value, or with none selected the
    /// console's live value.
    pub selected_snapshot: Option<Uuid>,
    /// For naming the palette a cell is linked to.
    pub palette_manager: &'a Arc<RwLock<PaletteManager>>,
    pub live: LiveLink,
}

/// The snapshot the editor's "Save scope to '<snapshot>'" button targets — the
/// currently-selected snapshot. Assembled by the caller (app.rs) from one
/// `cue_manager` read per frame so the editor closure never holds the guard.
pub struct ScopeApplyTarget {
    /// The snapshot's id — the grid's hover bubbles read its stored values.
    pub id: Uuid,
    pub name: String,
    pub kind: SnapshotKind,
    /// How many cues recall this snapshot with a `scope_override` (which masks
    /// snapshot-scope edits at recall). Zero when none — the warning is hidden.
    pub override_cue_count: usize,
}

/// Result of a single `draw_scope_window` frame.
#[derive(Debug, Default, PartialEq, Eq)]
pub enum ScopeWindowResult {
    /// Window is still open and waiting for user input.
    #[default]
    StillOpen,
    /// User clicked OK; caller should read `to_scope_template`.
    Committed,
    /// User clicked Cancel or closed the window; selections were rolled back.
    Cancelled,
}

/// Render the scope editor window. Early-returns `StillOpen` (without drawing)
/// when `state.window_open` is false. The caller should invoke this from the
/// App-level `update()` so the window floats above the central panel.
///
/// `dirty` is the live dirty tracker borrow (from `try_read()`). When `None`
/// the toolbar's three "modified" controls render greyed out — there's no
/// data to show.
pub fn draw_scope_window(
    ctx: &egui::Context,
    state: &mut ScopeEditorState,
    console_state: &ConsoleState,
    dirty: Option<&DirtyTracker>,
    cue_manager: &Arc<RwLock<CueManager>>,
    runtime: &tokio::runtime::Handle,
    window_title: &str,
    // The currently-selected snapshot, if any. Puts the "Save scope to
    // '<snapshot>'" button in the footer (it writes this scope into that
    // snapshot) and drives its scope-override warning.
    apply_target: Option<&ScopeApplyTarget>,
    env: &ScopeWindowEnv,
) -> ScopeWindowOutcome {
    if !state.window_open {
        return ScopeWindowOutcome::default();
    }
    // The grid marks the right-click editor's cell as it draws it; a cell not
    // drawn this frame closes the editor.
    if let Some(editor) = state.cell_editor.as_mut() {
        editor.seen = false;
    }

    // Snapshot templates (id, name) up front so the egui closure doesn't
    // hold the cue_manager read guard while it renders.
    let templates: Vec<(Uuid, String)> = cue_manager
        .try_read()
        .map(|mgr| {
            let mut v: Vec<_> = mgr
                .scope_templates
                .values()
                .map(|t| (t.id, t.name.clone()))
                .collect();
            v.sort_by(|a, b| a.1.cmp(&b.1));
            v
        })
        .unwrap_or_default();
    // Pull the full template for Load (if one is selected) so we don't
    // need to reach back into cue_manager inside the closure.
    let selected_template_full = state.selected_template_id.and_then(|id| {
        cue_manager
            .try_read()
            .ok()
            .and_then(|mgr| mgr.scope_templates.get(&id).cloned())
    });

    // Phase C: if auto-preselect is on AND the dirty tracker's generation
    // has changed since we last looked, replace the selections with the
    // dirty set. Done BEFORE rendering so the matrix shows the new state.
    if state.auto_preselect_modified
        && let Some(d) = dirty
        && d.generation() != state.last_dirty_generation
    {
        state.apply_dirty_set(d.dirty_set());
        state.last_dirty_generation = d.generation();
        // The editor's own rewrite, not an operator change: closing the
        // window must not ask about it.
        state.note_auto_scope_rewrite();
    }

    // Snapshot config + channel names once per frame, BEFORE entering the
    // egui::Window closure that holds an exclusive borrow of state.
    let config = console_state.config.clone();
    let aux_count = config.aux_output_count;
    let group_count = config.group_output_count;
    let matrix_count = config.matrix_input_count;

    // Build per-group data: channels, applicable paths, availability map,
    // channel-name lookup. Done up front so the inner closures don't need
    // ConsoleState anymore.
    //
    // Availability is **static** — sourced from ParameterPath::available_for_channel
    // (the CSV table). Every cell whose path is applicable to the channel type
    // is selectable, regardless of whether the live console has pushed a value
    // for it yet. This lets the operator build a scope BEFORE connecting, and
    // it lets aux/group/matrix/CG cells be selectable from the moment the
    // window opens (the previous live-data check left them all greyed until GP
    // OSC discovery populated the parameter mirror, which made it look like
    // those channel types were missing from the scope).
    //
    // Capturing a (channel, path) cell that has no live value just produces no
    // entry in the snapshot — ConsoleState::capture skips missing parameters
    // silently. No harm.
    let groups_data: Vec<GroupRenderData> = ChannelGroup::all()
        .iter()
        .map(|g| {
            let channels = g.channels_from(&config);
            let paths = ParameterPath::applicable_to(
                &g.representative_channel(),
                aux_count,
                group_count,
                matrix_count,
            );
            // Build the availability map: every (channel, path) pair where the
            // path is statically applicable to the channel type. Within a
            // group every channel has the same type, so every channel gets the
            // same set of available paths. ParameterPath::applicable_to has
            // already filtered the rows, so the set is just `paths` cloned.
            let path_set: HashSet<ParameterPath> = paths.iter().cloned().collect();
            let available: HashMap<ChannelId, HashSet<ParameterPath>> = channels
                .iter()
                .map(|ch| (ch.clone(), path_set.clone()))
                .collect();
            let channel_names = console_state.channel_names_for(&channels);
            // Per-group dirty subset (only the channels in this group).
            let mut dirty_subset: HashMap<ChannelId, HashSet<ParameterPath>> = HashMap::new();
            if let Some(d) = dirty {
                let full = d.dirty_set();
                for ch in &channels {
                    if let Some(paths) = full.get(ch)
                        && !paths.is_empty()
                    {
                        dirty_subset.insert(ch.clone(), paths.clone());
                    }
                }
            }
            GroupRenderData {
                group: *g,
                channels,
                paths,
                available,
                channel_names,
                config: config.clone(),
                dirty: dirty_subset,
            }
        })
        .collect();

    // Global render-order key list for the timing selection — lets the numeric
    // entry box resolve a deterministic "first selected" cell. Empty in Scope
    // mode (the selection only exists in timing modes).
    let timing_order: Vec<(ChannelId, TimingCategory)> =
        timing_keys_in_order(&groups_data, state.edit_mode);

    let mut outcome = ScopeWindowOutcome::default();
    let mut still_open = state.window_open;
    let dirty_has_any = dirty.map(|d| d.has_any()).unwrap_or(false);

    // Open spanning the full application window so the maximum number of
    // channel columns is visible at once. The screen-based default applies on
    // first show for this id; the operator can still resize/move afterward.
    let screen = ctx.content_rect();
    egui::Window::new(window_title)
        // Pin a stable id so a changing title (e.g. "Editing scope: <name>")
        // doesn't reset the window's size/position every frame. The "_full"
        // suffix re-applies the new full-width default once for sessions that
        // persisted the older fixed size.
        .id(egui::Id::new("snapshot_scope_window_full"))
        .collapsible(false)
        .resizable(true)
        .default_pos(screen.left_top() + egui::vec2(8.0, 40.0))
        .default_size([screen.width() - 16.0, (screen.height() - 80.0).max(400.0)])
        // The window's size is remembered, so one sized on a large screen
        // comes back on a smaller one (or after the app window is shrunk).
        // egui then caps its contents at the screen's width and draws the
        // frame around them, which left it 14 px wider than the screen. Cap
        // the contents at the default width, which leaves room for the frame.
        .max_width(screen.width() - 16.0)
        .open(&mut still_open)
        .show(ctx, |ui| {
            theme::hold_window_still(ui);
            // ─ Toolbar ─
            ui.horizontal(|ui| {
                // ── Mode toggle ──
                let mode_btn_size = egui::Vec2::new(70.0, 28.0);
                if ui
                    .add(
                        egui::Button::new("Scope")
                            .selected(state.edit_mode == ScopeEditMode::Scope)
                            .min_size(mode_btn_size),
                    )
                    .on_hover_text(help(HelpKey::ScopeModeScope))
                    .clicked()
                {
                    state.set_edit_mode(ScopeEditMode::Scope);
                }
                if ui
                    .add(
                        egui::Button::new("Pre-wait")
                            .selected(state.edit_mode == ScopeEditMode::PreWait)
                            .min_size(mode_btn_size),
                    )
                    .on_hover_text(help(HelpKey::ScopeModePreWait))
                    .clicked()
                {
                    state.set_edit_mode(ScopeEditMode::PreWait);
                }
                if ui
                    .add(
                        egui::Button::new("Fade")
                            .selected(state.edit_mode == ScopeEditMode::Fade)
                            .min_size(mode_btn_size),
                    )
                    .on_hover_text(help(HelpKey::ScopeModeFade))
                    .clicked()
                {
                    state.set_edit_mode(ScopeEditMode::Fade);
                }
                // Safe: red while safes are stored (muted when the safe is
                // switched off), so they are never forgotten.
                let safe_stored = state.safe_count() > 0;
                let safe_selected = state.edit_mode == ScopeEditMode::Safe;
                let safe_fill = if state.safe().enabled {
                    theme::SAFE_ACTIVE
                } else {
                    theme::SAFE_OFF_ACTIVE
                };
                let mut safe_btn = if safe_stored {
                    egui::Button::new(
                        egui::RichText::new("Safe").color(theme::on_fill_text(safe_fill)),
                    )
                    .fill(safe_fill)
                } else {
                    egui::Button::new("Safe")
                }
                .selected(safe_selected)
                .min_size(mode_btn_size);
                if safe_stored && safe_selected {
                    // A custom fill replaces egui's selected highlight.
                    safe_btn = safe_btn.stroke(egui::Stroke::new(2.0, theme::label_color()));
                }
                if ui
                    .add(safe_btn)
                    .on_hover_text(help(HelpKey::ScopeModeSafe))
                    .clicked()
                {
                    state.set_edit_mode(ScopeEditMode::Safe);
                }
                ui.separator();
                ui.add_space(8.0);

                if state.edit_mode == ScopeEditMode::Scope {
                    let clear_btn = theme::action_button(
                        "Clear All",
                        theme::btn_neutral(),
                        egui::Vec2::new(80.0, 28.0),
                    );
                    if ui
                        .add(clear_btn)
                        .on_hover_text(help(HelpKey::ScopeClearAll))
                        .clicked()
                    {
                        state.clear();
                    }
                    ui.add_space(8.0);
                    let sel_count = state.selection_count();
                    // Fixed width so the badge doesn't grow with the count and
                    // shove the controls after it along the row. Singular
                    // "Selection" for 0 and 1, plural otherwise.
                    theme::colored_badge_sized(
                        ui,
                        &format!(
                            "{sel_count} Selection{}",
                            if sel_count > 1 { "s" } else { "" }
                        ),
                        theme::ACCENT_BLUE,
                        120.0,
                    );
                    ui.add_space(16.0);

                    // ── Phase C: dirty tracker controls ──
                    ui.separator();
                    ui.add_space(8.0);
                    let dirty_available = dirty.is_some();

                    // "Auto-preselect modified" toggle.
                    let auto_resp = ui.add_enabled(
                        dirty_available,
                        egui::Checkbox::new(
                            &mut state.auto_preselect_modified,
                            "Auto-preselect modified",
                        ),
                    );
                    if auto_resp.changed()
                        && state.auto_preselect_modified
                        && let Some(d) = dirty
                    {
                        state.apply_dirty_set(d.dirty_set());
                        state.last_dirty_generation = d.generation();
                    }

                    // "Select modified" one-shot button (hidden when auto is on,
                    // following WFS-DIY behaviour — the auto toggle subsumes it).
                    if !state.auto_preselect_modified {
                        let select_btn = theme::action_button(
                            "Select modified",
                            theme::ACCENT_BLUE,
                            egui::Vec2::new(130.0, 28.0),
                        );
                        if ui
                            .add_enabled(dirty_available && dirty_has_any, select_btn)
                            .clicked()
                            && let Some(d) = dirty
                        {
                            state.apply_dirty_set(d.dirty_set());
                            state.last_dirty_generation = d.generation();
                        }
                    }

                    // "Clear changes" — wipe the dirty set without sending
                    // anything. The actual clear happens in the caller after
                    // this frame returns (we only have a borrow of the tracker).
                    let clear_changes_btn = theme::action_button(
                        "Clear changes",
                        theme::btn_neutral(),
                        egui::Vec2::new(120.0, 28.0),
                    );
                    if ui
                        .add_enabled(dirty_available && dirty_has_any, clear_changes_btn)
                        .on_hover_text(help(HelpKey::ScopeClearChanges))
                        .on_disabled_hover_text(help(HelpKey::ScopeClearChangesDisabled))
                        .clicked()
                    {
                        outcome.clear_dirty_requested = true;
                        state.last_dirty_generation = 0;
                    }

                    ui.add_space(8.0);
                    ui.label(
                        egui::RichText::new("Click any header to bulk toggle.")
                            .color(theme::label_weak())
                            .size(theme::FONT_SIZE_BADGE),
                    );
                } else if state.edit_mode == ScopeEditMode::Safe {
                    // ── Safe panel ──
                    // The switch: red while the safe is on. Off keeps the
                    // matrix but recalls ignore it.
                    let on = state.safe().enabled;
                    let (switch_label, switch_fill) = if on {
                        ("Safe ON", theme::SAFE_ACTIVE)
                    } else {
                        ("Safe OFF", theme::btn_neutral())
                    };
                    if theme::row_action_button(
                        ui,
                        switch_label,
                        switch_fill,
                        90.0,
                        true,
                        help(HelpKey::ScopeSafeToggle),
                    ) {
                        state.set_safe_enabled(!on);
                    }
                    ui.add_space(8.0);
                    let safed = state.safe_count();
                    theme::colored_badge_sized(
                        ui,
                        &format!("{safed} safed"),
                        if safed == 0 {
                            theme::btn_neutral()
                        } else if on {
                            theme::SAFE_ACTIVE
                        } else {
                            theme::SAFE_OFF_ACTIVE
                        },
                        90.0,
                    );
                    ui.add_space(8.0);
                    // Long-press: clearing lets the next recall through.
                    if theme::row_long_press_button_hover(
                        ui,
                        "Clear all safes",
                        theme::btn_neutral(),
                        130.0,
                        safed > 0,
                        theme::long_press_hover(help(HelpKey::ScopeSafeClearAll)),
                    ) {
                        state.clear_safes();
                    }
                    ui.add_space(8.0);
                    ui.label(
                        egui::RichText::new(
                            "Red cells are never sent by a recall. Click any header to bulk toggle.",
                        )
                        .color(theme::label_weak())
                        .size(theme::FONT_SIZE_BADGE),
                    );
                } else {
                    // ── Timing entry panel (Pre-wait / Fade modes) ──
                    // Replaces the scope-only "modified" controls so the strip
                    // stays one row tall and the table keeps its full height.
                    let sel = state.timing_selection_count();
                    theme::colored_badge_sized(
                        ui,
                        &format!("{sel} cell{}", if sel == 1 { "" } else { "s" }),
                        theme::ACCENT_BLUE,
                        80.0,
                    );
                    ui.add_space(8.0);

                    // Clear every pre-wait (Pre-wait mode) or every fade (Fade
                    // mode) in the working scope at once.
                    let (clear_label, clear_hover) = match state.edit_mode {
                        ScopeEditMode::PreWait => (
                            "Clear all pre-waits",
                            "Set every pre-wait in this scope to 0 s (fades kept)",
                        ),
                        _ => (
                            "Clear all fades",
                            "Set every fade time in this scope to 0 s (pre-waits kept)",
                        ),
                    };
                    let any_timing = state.has_any_timing(state.edit_mode);
                    if theme::row_action_button(
                        ui,
                        clear_label,
                        theme::btn_neutral(),
                        140.0,
                        any_timing,
                        clear_hover,
                    ) {
                        state.clear_all_timing(state.edit_mode);
                        state.timing_value_draft = fmt_first_timing(state, &timing_order);
                    }
                    ui.add_space(8.0);

                    if sel == 0 {
                        ui.label(
                            egui::RichText::new(
                                "Click a timing cell to select; drag or Shift-click for a \
                                 rectangle. Drag a selected cell to change its value.",
                            )
                            .color(theme::label_weak())
                            .size(theme::FONT_SIZE_BADGE),
                        );
                    } else {
                        let unit = match state.edit_mode {
                            ScopeEditMode::PreWait => "pre-wait (s):",
                            ScopeEditMode::Fade => "fade (s):",
                            ScopeEditMode::Scope | ScopeEditMode::Safe => "",
                        };
                        theme::row_label(ui, unit, theme::label_color());

                        let resp = theme::padded_text_edit_sized(
                            ui,
                            &mut state.timing_value_draft,
                            70.0,
                            theme::ROW_H,
                            true,
                            "0.0",
                        )
                        .on_hover_text(
                            "Type seconds to set all selected cells. \
                             Or nudge the selection: Up/Down ±0.1 s, \
                             Alt+Up/Down ±1 s, or drag a selected cell.",
                        );

                        // Escape may already have taken focus away inside the
                        // TextEdit this frame, so test the key, not focus.
                        let esc = ui.input(|i| i.key_pressed(egui::Key::Escape));
                        // Focus left the box this frame by any means other than
                        // Escape (Enter, Tab, a click elsewhere). Decided after
                        // the buttons below are drawn, because a mouse press on
                        // a button takes focus a frame BEFORE its click lands:
                        // reverting here (the old behaviour) threw the typed
                        // value away, so OK — the toolbar's or the window's —
                        // then applied the OLD value and the edit was lost.
                        if resp.changed() {
                            state.timing_draft_edited = true;
                        }
                        let blurred = resp.lost_focus() && !esc && state.timing_draft_edited;

                        if esc && (resp.has_focus() || resp.lost_focus()) {
                            // Cancel the edit: revert the box, keep the selection.
                            state.timing_value_draft = fmt_first_timing(state, &timing_order);
                            state.timing_draft_edited = false;
                            resp.surrender_focus();
                        } else if !blurred && !resp.has_focus() && !resp.changed() {
                            // Keep the box showing the first selected cell's
                            // value as the selection changes, without clobbering
                            // what the operator is currently typing.
                            state.timing_value_draft = fmt_first_timing(state, &timing_order);
                            state.timing_draft_edited = false;
                        }

                        ui.add_space(8.0);
                        if theme::row_action_button(
                            ui,
                            "OK",
                            theme::ACCENT_GREEN,
                            56.0,
                            true,
                            "Apply the value to every selected cell",
                        ) {
                            apply_timing_draft(state);
                        }
                        let cancel_resp = ui
                            .scope(|ui| {
                                ui.spacing_mut().button_padding = egui::Vec2::new(12.0, 4.0);
                                ui.add(theme::action_button(
                                    "Cancel",
                                    theme::btn_neutral(),
                                    egui::Vec2::new(70.0, theme::ROW_H),
                                ))
                                .on_hover_text("Revert the entered value")
                            })
                            .inner;
                        if cancel_resp.clicked() {
                            state.timing_value_draft = fmt_first_timing(state, &timing_order);
                            state.timing_draft_edited = false;
                        }
                        let clear_resp = ui
                            .scope(|ui| {
                                ui.spacing_mut().button_padding = egui::Vec2::new(12.0, 4.0);
                                ui.add(theme::action_button(
                                    "Clear selection",
                                    theme::ACCENT_RED,
                                    egui::Vec2::new(120.0, theme::ROW_H),
                                ))
                                .on_hover_text("Deselect all cells")
                            })
                            .inner;
                        if clear_resp.clicked() {
                            state.clear_timing_selection();
                        }

                        // Commit on blur — unless the press that took focus is
                        // on Cancel / Clear selection, which discard the entry.
                        if blurred {
                            if cancel_resp.hovered() || clear_resp.hovered() {
                                state.timing_value_draft = fmt_first_timing(state, &timing_order);
                                state.timing_draft_edited = false;
                            } else {
                                apply_timing_draft(state);
                            }
                        }
                    }
                }
            });

            // Esc with a timing selection active but no text field focused
            // clears the selection (Esc inside the numeric box cancels the edit
            // instead — handled in the toolbar above). Mid-drag, Esc cancels
            // just the drag (handled by the grid), so leave it alone here.
            if state.edit_mode.is_timing()
                && state.cell_editor.is_none()
                && !state.close_prompt
                && !state.timing_selection.is_empty()
                && state.grid_drag.is_none()
                && ui.ctx().memory(|m| m.focused().is_none())
                && ui.input(|i| i.key_pressed(egui::Key::Escape))
            {
                state.clear_timing_selection();
            }

            // Arrow keys nudge the whole selection by a relative amount:
            // Up/Down = ±0.1 s, Alt+Up/Down = ±1.0 s. Only when a selection is
            // active and no text field has focus (so typing in the numeric box
            // is unaffected). `consume_key` stops the keys from also scrolling
            // the group list below.
            if state.edit_mode.is_timing()
                && state.cell_editor.is_none()
                && !state.close_prompt
                && !state.timing_selection.is_empty()
                && ui.ctx().memory(|m| m.focused().is_none())
            {
                let delta = ui.input_mut(|i| {
                    let mut d = 0.0_f32;
                    if i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp) {
                        d += 0.1;
                    }
                    if i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown) {
                        d -= 0.1;
                    }
                    if i.consume_key(egui::Modifiers::ALT, egui::Key::ArrowUp) {
                        d += 1.0;
                    }
                    if i.consume_key(egui::Modifiers::ALT, egui::Key::ArrowDown) {
                        d -= 1.0;
                    }
                    d
                });
                if delta != 0.0 {
                    state.nudge_timing_selection(state.edit_mode, delta);
                    state.timing_value_draft = fmt_first_timing(state, &timing_order);
                }
            }

            // ── Templates row ─────────────────────────────────────────
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                // Templates hold the working scope, not the safe.
                if state.edit_mode == ScopeEditMode::Safe {
                    ui.disable();
                }
                theme::row_label(ui, "Templates:", theme::label_color());
                let current_name = state
                    .selected_template_id
                    .and_then(|id| templates.iter().find(|(tid, _)| *tid == id))
                    .map(|(_, n)| n.clone())
                    .unwrap_or_else(|| "(select)".into());
                theme::row_combo(ui, 0, |ui| {
                    let combo = egui::ComboBox::from_id_salt("scope_editor_templates_combo")
                        .selected_text(&current_name)
                        .width(180.0)
                        .height(320.0)
                        .show_ui(ui, |ui| {
                            if ui
                                .selectable_label(state.selected_template_id.is_none(), "(select)")
                                .clicked()
                            {
                                state.selected_template_id = None;
                            }
                            for (id, name) in &templates {
                                if ui
                                    .selectable_label(state.selected_template_id == Some(*id), name)
                                    .clicked()
                                {
                                    state.selected_template_id = Some(*id);
                                }
                            }
                        });
                    combo
                        .response
                        .on_hover_text(help(HelpKey::ScopeTemplateCombo));
                });

                if theme::row_action_button(
                    ui,
                    "Load",
                    theme::ACCENT_BLUE,
                    70.0,
                    selected_template_full.is_some(),
                    help(HelpKey::ScopeTemplateLoad),
                ) {
                    if let Some(tmpl) = selected_template_full.as_ref() {
                        state.load_template(tmpl, aux_count, group_count, matrix_count);
                    }
                }

                ui.separator();
                ui.add_space(4.0);

                theme::row_label(ui, "Save as:", theme::label_color());
                theme::padded_text_edit_sized(
                    ui,
                    &mut state.template_name_buf,
                    140.0,
                    theme::ROW_H,
                    true,
                    "",
                );
                let can_save = !state.template_name_buf.trim().is_empty();
                if theme::row_action_button(
                    ui,
                    "Save",
                    theme::ACCENT_GREEN,
                    70.0,
                    can_save,
                    help(HelpKey::ScopeTemplateSave),
                ) {
                    let name = state.template_name_buf.trim().to_string();
                    let new_tmpl = state.to_scope_template(name);
                    state.template_name_buf.clear();
                    // Adopt the new template as the selection so a follow-up
                    // Update/Delete targets it without a second click.
                    state.selected_template_id = Some(new_tmpl.id);
                    let cue_mgr = cue_manager.clone();
                    runtime.spawn(async move {
                        cue_mgr.write().await.add_scope_template(new_tmpl);
                    });
                }

                ui.separator();
                ui.add_space(4.0);

                if theme::row_long_press_button(
                    ui,
                    "Update",
                    theme::ACCENT_AMBER,
                    80.0,
                    state.selected_template_id.is_some(),
                ) {
                    if let Some(id) = state.selected_template_id {
                        let existing_name = templates
                            .iter()
                            .find(|(tid, _)| *tid == id)
                            .map(|(_, n)| n.clone())
                            .unwrap_or_else(|| "Untitled".into());
                        let replacement = state.to_scope_template(existing_name);
                        let cue_mgr = cue_manager.clone();
                        runtime.spawn(async move {
                            cue_mgr.write().await.update_scope_template(id, replacement);
                        });
                    }
                }

                if theme::row_long_press_button(
                    ui,
                    "Delete",
                    theme::ACCENT_RED,
                    80.0,
                    state.selected_template_id.is_some(),
                ) {
                    if let Some(id) = state.selected_template_id {
                        let cue_mgr = cue_manager.clone();
                        runtime.spawn(async move {
                            cue_mgr.write().await.remove_scope_template(id);
                        });
                        state.selected_template_id = None;
                    }
                }
            });

            ui.add_space(6.0);
            ui.separator();

            // ─ Per-group matrices (scroll area leaves room for footer) ─
            let footer_height = 60.0; // footer row + separator + margins
            let available = ui.available_height() - footer_height;
            // Vertical-only: each group renders at its full content height and
            // the groups stack, so this outer area scrolls the whole stack.
            // (Horizontal scrolling for channels lives inside each group's body,
            // with the parameter-name column frozen.)
            let mut group_rects: Vec<(ChannelGroup, egui::Rect)> = Vec::new();
            let cell_info = CellInfoSource {
                console: console_state,
                cue_manager,
                snapshot_id: apply_target.map(|t| t.id),
                selected_snapshot: env.selected_snapshot,
                documented_ranges: console_state.config.family
                    == crate::model::family::ConsoleFamily::SSeries,
            };
            let scroll_out = egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .max_height(available.max(100.0))
                .show(ui, |ui| {
                    for data in &groups_data {
                        if data.channels.is_empty() {
                            continue;
                        }
                        if let Some(rect) = draw_channel_group_block(ui, state, data, &cell_info) {
                            group_rects.push((data.group, rect));
                        }
                        ui.add_space(8.0);
                    }
                });

            // Sticky channel-number header: when an expanded group is scrolled so
            // its own header row sits above the viewport, re-pin a copy at the
            // top of the scroll viewport so the channel numbers stay visible
            // while paging through that group's parameters.
            let viewport = scroll_out.inner_rect;
            let vtop = viewport.top();
            let active = group_rects
                .iter()
                .find(|(_, r)| r.top() < vtop && r.bottom() > vtop + CHANNEL_HEADER_HEIGHT + 8.0)
                .copied();
            if let Some((group, rect)) = active
                && let Some(data) = groups_data.iter().find(|d| d.group == group)
            {
                let h_offset = state
                    .matrix_scroll_offset
                    .get(&group)
                    .map(|(x, _)| *x)
                    .unwrap_or(0.0);
                let pos = egui::pos2(rect.left() + MATRIX_INNER_MARGIN, vtop);
                egui::Area::new(egui::Id::new("scope_sticky_header"))
                    .order(egui::Order::Foreground)
                    .movable(false)
                    .fixed_pos(pos)
                    .constrain_to(viewport)
                    .show(ctx, |ui| {
                        ui.set_clip_rect(viewport);
                        // Match the body's channel-strip width so the same
                        // columns are visible at the same offset.
                        ui.set_max_width((viewport.right() - pos.x).max(0.0));
                        // Opaque backing so scrolled rows don't bleed through.
                        let bg = egui::Rect::from_min_size(
                            egui::pos2(rect.left(), vtop),
                            egui::vec2(rect.width(), CHANNEL_HEADER_HEIGHT),
                        );
                        ui.painter().rect_filled(bg, 0.0, theme::bg_panel());
                        draw_channel_header_row(ui, state, data, h_offset, true);
                    });
            }

            // ─ Footer: Console Recall + OK/Cancel ─
            ui.separator();
            ui.horizontal(|ui| {
                // Console Recall buttons (left side). The block layout mirrors
                // the S-series console's own recall-scope screen, so the whole
                // group is hidden on families that don't have it.
                if console_state
                    .config
                    .profile()
                    .supports(crate::model::family::AppFeature::RecallScopeUi)
                {
                    ui.label(
                        // Match the buttons' tiny font (not the slightly-smaller
                        // `.small()`), so the label baseline sits with the button
                        // text to its right rather than reading high.
                        egui::RichText::new("Console Recall:")
                            .color(theme::label_weak())
                            .size(theme::FONT_SIZE_TINY),
                    );
                    let btn_size = egui::Vec2::new(100.0, 24.0);
                    let scope_btn = egui::Button::new(
                        egui::RichText::new("Session Scope")
                            .size(theme::FONT_SIZE_TINY)
                            .color(
                                if state.console_recall.session_scope.active_blocks.is_empty() {
                                    theme::TEXT_SECONDARY
                                } else {
                                    egui::Color32::from_rgb(0, 180, 0)
                                },
                            ),
                    )
                    .fill(theme::btn_neutral())
                    .min_size(btn_size);
                    if ui.add(scope_btn).clicked() {
                        state.recall_popup.open = Some(RecallPopupKind::SessionScope);
                    }
                    for (label, kind) in [
                        ("Input Safe", RecallPopupKind::InputSafe),
                        ("Aux Safe", RecallPopupKind::AuxSafe),
                        ("Group Safe", RecallPopupKind::GroupSafe),
                        ("Matrix Safe", RecallPopupKind::MatrixSafe),
                        ("CG Safe", RecallPopupKind::CgSafe),
                    ] {
                        let btn = egui::Button::new(
                            egui::RichText::new(label).size(theme::FONT_SIZE_TINY),
                        )
                        .fill(theme::btn_neutral())
                        .min_size(egui::Vec2::new(72.0, 24.0));
                        let resp = ui.add(btn);
                        #[cfg(test)]
                        note_rect(ui, "console_recall", resp.rect);
                        if resp.clicked() {
                            state.recall_popup.open = Some(kind);
                            state.recall_popup.selected_channel = 1;
                        }
                    }
                }

                // OK / Cancel (right side). OK commits the WORKING scope used
                // by the next capture; it does not write that scope to a
                // snapshot ("Save scope to …", beside Cancel, does). It does
                // save the cell edits made with the right-click editor.
                // Cancel asks first when something would be lost.
                //
                // Everything the window offers at the bottom is on this one
                // row: the scroll area above leaves room for one row only,
                // and a second one ends up below the bottom of the screen.
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let ok_btn = theme::action_button(
                        "OK",
                        theme::ACCENT_GREEN,
                        egui::Vec2::new(90.0, 28.0),
                    );
                    if ui
                        .add(ok_btn)
                        .on_hover_text(help(HelpKey::ScopeEditorOk))
                        .clicked()
                    {
                        save_and_close(state, &mut outcome);
                    }
                    ui.add_space(8.0);
                    let cancel_btn = theme::action_button(
                        "Cancel",
                        theme::btn_neutral(),
                        egui::Vec2::new(90.0, 28.0),
                    );
                    if ui.add(cancel_btn).clicked() {
                        cancel_or_ask(state, &mut outcome);
                    }
                    // Save this scope into the selected snapshot. Only there
                    // when a snapshot is selected, and named after it. The
                    // window stays open.
                    if let Some(target) = apply_target {
                        ui.add_space(8.0);
                        ui.separator();
                        ui.add_space(8.0);
                        draw_save_scope_button(ui, state, target, &mut outcome);
                    }
                    // Value edits made with the right-click editor, waiting
                    // for OK.
                    let staged = state.staged_count();
                    if staged > 0 {
                        ui.add_space(12.0);
                        theme::colored_badge(
                            ui,
                            &format!(
                                "{staged} cell edit{} staged",
                                if staged == 1 { "" } else { "s" }
                            ),
                            theme::ACCENT_BLUE,
                        );
                    }
                });
            });

            // The right-click editor's popup, last: the grid above has told
            // it where its cell is this frame.
            draw_cell_editor(ui, state, console_state, cue_manager, env, &mut outcome);
        });

    // Honour the X close button (which flips `still_open` to false). Treat
    // closing-via-X as Cancel: close if nothing would be lost, else ask. The
    // window is drawn again next frame while the question is up.
    if !still_open && state.window_open && outcome.status == ScopeWindowResult::StillOpen {
        cancel_or_ask(state, &mut outcome);
    }

    draw_close_prompt(ctx, state, &mut outcome);

    // Render the recall scope/safe popup if open
    draw_recall_popup(
        ctx,
        &mut state.recall_popup,
        &mut state.console_recall,
        console_state,
    );

    outcome
}

// ── Save scope to the selected snapshot ──────────────────────────────

/// Longest snapshot name the footer's save button spells out; a longer one
/// is cut, and the button's hover gives it in full.
const SAVE_SCOPE_NAME_CHARS: usize = 18;

/// "Save scope to 'Verse 1'", with a long name cut to fit the footer.
fn save_scope_label(name: &str) -> String {
    if name.chars().count() <= SAVE_SCOPE_NAME_CHARS {
        format!("Save scope to '{name}'")
    } else {
        let cut: String = name.chars().take(SAVE_SCOPE_NAME_CHARS - 1).collect();
        format!("Save scope to '{}…'", cut.trim_end())
    }
}

/// The footer's "Save scope to '<snapshot>'" button: writes the working
/// scope, with its pre-waits and fades, into the selected snapshot. The
/// values the snapshot stores are untouched and the window stays open. Drawn
/// in the footer's right-to-left row, so the warning that follows it in the
/// code sits to its left.
fn draw_save_scope_button(
    ui: &mut egui::Ui,
    state: &ScopeEditorState,
    target: &ScopeApplyTarget,
    outcome: &mut ScopeWindowOutcome,
) {
    // This saves the working scope, never the safe: not offered while the
    // grid shows the safe matrix.
    let enabled = state.edit_mode != ScopeEditMode::Safe;
    let kind = match target.kind {
        SnapshotKind::ApplyOnSave => "On save",
        SnapshotKind::ApplyOnRecall => "On recall",
    };
    let hover = format!(
        "{}\n\nSnapshot: '{}' (scope applied: {kind}).",
        help(HelpKey::ScopeEditorApplyToSnapshot),
        target.name
    );
    let label = save_scope_label(&target.name);
    let button = theme::action_button(&label, theme::ACCENT_BLUE, egui::Vec2::new(150.0, 28.0));
    let resp = ui.add_enabled(enabled, button);
    #[cfg(test)]
    note_rect(ui, "save_scope", resp.rect);
    if resp
        .on_hover_text(hover)
        .on_disabled_hover_text(help(HelpKey::ScopeEditorSaveScopeInSafeMode))
        .clicked()
    {
        outcome.apply_to_selected_requested = true;
    }

    if target.override_cue_count > 0 {
        // Spelled out where the row has room, a bare sign otherwise; the
        // hover explains either.
        let n = target.override_cue_count;
        let text = if ui.available_width() >= 420.0 {
            format!("⚠ {n} cue override{}", if n == 1 { "" } else { "s" })
        } else {
            "⚠".to_string()
        };
        ui.add_space(4.0);
        let resp = ui.label(
            egui::RichText::new(text)
                .color(theme::ACCENT_AMBER)
                .size(theme::FONT_SIZE_BADGE),
        );
        #[cfg(test)]
        note_rect(ui, "override_warning", resp.rect);
        resp.on_hover_text(help(HelpKey::ScopeOverrideMasksEdit));
    }
}

/// Where a footer widget landed this frame, for the layout tests.
#[cfg(test)]
fn note_rect(ui: &egui::Ui, what: &'static str, rect: egui::Rect) {
    ui.ctx()
        .data_mut(|d| d.insert_temp(egui::Id::new(("scope_window_rect", what)), rect));
}

// ── OK, Cancel and the close confirmation ────────────────────────────

/// OK, and the confirmation's "Save and close": keep the working scope,
/// timings and safe as edited, and hand the staged value edits to the caller
/// to write into their snapshots. An entry still open in the right-click
/// editor is settled first; if it cannot be read the window stays open with
/// the reason shown in the editor.
fn save_and_close(state: &mut ScopeEditorState, outcome: &mut ScopeWindowOutcome) {
    if state.resolve_cell_editor().is_err() {
        return;
    }
    outcome.snapshot_edits = state.commit();
    outcome.status = ScopeWindowResult::Committed;
}

/// Cancel, and the window's X: close at once when nothing would be lost,
/// otherwise raise the confirmation (drawn by [`draw_close_prompt`]).
fn cancel_or_ask(state: &mut ScopeEditorState, outcome: &mut ScopeWindowOutcome) {
    if let Some(safe_reverted) = state.request_close() {
        outcome.safe_reverted = safe_reverted;
        outcome.status = ScopeWindowResult::Cancelled;
    }
}

/// The "discard / save and close / stay" confirmation, shown when Cancel or
/// the X would lose changes. Esc or a click outside it means Stay.
fn draw_close_prompt(
    ctx: &egui::Context,
    state: &mut ScopeEditorState,
    outcome: &mut ScopeWindowOutcome,
) {
    if !state.close_prompt {
        return;
    }
    #[derive(PartialEq)]
    enum Choice {
        Waiting,
        Save,
        Discard,
        Stay,
    }
    let mut choice = Choice::Waiting;
    let changed = state.unsaved_summary();
    let live_sends = state.live_sends();

    let modal = egui::Modal::new(egui::Id::new("scope_close_prompt_modal")).show(ctx, |ui| {
        ui.set_min_width(460.0);
        ui.label(
            egui::RichText::new("Close the scope window?")
                .strong()
                .size(theme::FONT_SIZE_SECTION)
                .color(theme::ACCENT_AMBER),
        );
        ui.add_space(6.0);
        ui.label(format!("Not saved yet: {}.", changed.join(", ")));
        if live_sends > 0 {
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(format!(
                    "{live_sends} value{} already sent to the console stay{} as sent.",
                    if live_sends == 1 { "" } else { "s" },
                    if live_sends == 1 { "s" } else { "" },
                ))
                .color(theme::label_weak()),
            );
        }
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            if ui
                .add(theme::action_button(
                    "Save and close",
                    theme::ACCENT_GREEN,
                    egui::Vec2::new(150.0, 28.0),
                ))
                .on_hover_text(help(HelpKey::ScopeCloseSave))
                .clicked()
            {
                choice = Choice::Save;
            }
            if ui
                .add(theme::action_button(
                    "Discard changes",
                    theme::ACCENT_RED,
                    egui::Vec2::new(160.0, 28.0),
                ))
                .on_hover_text(help(HelpKey::ScopeCloseDiscard))
                .clicked()
            {
                choice = Choice::Discard;
            }
            if ui
                .add(theme::action_button(
                    "Stay",
                    theme::btn_neutral(),
                    egui::Vec2::new(100.0, 28.0),
                ))
                .clicked()
            {
                choice = Choice::Stay;
            }
        });
    });
    if choice == Choice::Waiting && modal.should_close() {
        choice = Choice::Stay;
    }
    match choice {
        Choice::Waiting => {}
        Choice::Stay => state.close_prompt = false,
        Choice::Save => {
            state.close_prompt = false;
            save_and_close(state, outcome);
        }
        Choice::Discard => {
            outcome.safe_reverted = state.cancel();
            outcome.status = ScopeWindowResult::Cancelled;
        }
    }
}

// ── Right-click cell editor ──────────────────────────────────────────

/// Draw the right-click editor's popup next to its cell, and act on what
/// happens in it. Called at the end of the window's contents, after the grid
/// has told the editor where its cell is this frame.
///
/// - Enter, or the popup's button, confirms and closes.
/// - A click outside settles the entry (see `resolve_cell_editor`): a
///   snapshot or timing entry is kept, a live one is dropped.
/// - Esc drops the entry.
fn draw_cell_editor(
    ui: &mut egui::Ui,
    state: &mut ScopeEditorState,
    console_state: &ConsoleState,
    cue_manager: &Arc<RwLock<CueManager>>,
    env: &ScopeWindowEnv,
    outcome: &mut ScopeWindowOutcome,
) {
    let Some(editor) = state.cell_editor.as_ref() else {
        return;
    };
    // What a parameter cell edits changed under the editor (another snapshot
    // was selected, for instance by "Select recalled" after a cue GO, or the
    // selection was cleared): the entry no longer means what it did.
    if matches!(editor.target, CellTarget::Param { .. }) && editor.snapshot != env.selected_snapshot
    {
        state.close_cell_editor();
        return;
    }
    // The cell was scrolled or collapsed out of view.
    let Some([x0, y0, x1, y1]) = editor.anchor.filter(|_| editor.seen) else {
        if state.resolve_cell_editor().is_err() {
            state.close_cell_editor();
        }
        return;
    };
    let cell = egui::Rect::from_min_max(egui::pos2(x0, y0), egui::pos2(x1, y1));
    // A new id per opening: right-clicking another cell is a new popup, which
    // the click that opened it cannot close.
    let popup_id = egui::Id::new(("scope_cell_editor", editor.serial));
    let esc = ui.input(|i| i.key_pressed(egui::Key::Escape));

    let mut confirm = false;
    let shown = egui::Popup::new(popup_id, ui.ctx().clone(), cell, ui.layer_id())
        .open(true)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .gap(4.0)
        .show(|ui| {
            cell_editor_contents(
                ui,
                state,
                console_state,
                cue_manager,
                env,
                popup_id,
                &mut confirm,
            );
        });

    if confirm {
        let live = state.cell_editor.as_ref().is_some_and(|ed| ed.is_live());
        if (!live || env.live == LiveLink::Ready)
            && let Ok(Some(send)) = state.apply_cell_draft()
        {
            state.note_live_send();
            outcome.live_send = Some(send);
        }
        return;
    }
    if shown.is_some_and(|r| r.response.should_close()) {
        if esc {
            state.close_cell_editor();
        } else {
            // On an unreadable entry the editor stays open and says why.
            let _ = state.resolve_cell_editor();
        }
    }
}

/// The entry box. Returns true when Enter was pressed in it. Losing focus
/// any other way writes a snapshot or timing entry where it belongs without
/// closing the editor; a live entry is only ever sent on purpose.
fn editor_entry(
    ui: &mut egui::Ui,
    state: &mut ScopeEditorState,
    popup_id: egui::Id,
    width: f32,
    hint: &str,
) -> bool {
    let Some(editor) = state.cell_editor.as_mut() else {
        return false;
    };
    let entry_id = popup_id.with("entry");
    let resp = ui.add_sized(
        [width, theme::ROW_H],
        egui::TextEdit::singleline(&mut editor.draft)
            .id(entry_id)
            .margin(theme::TEXT_EDIT_MARGIN)
            .hint_text(hint),
    );
    if editor.focus_pending {
        // The entry opens with the keyboard and its text selected, so typing
        // replaces the value shown.
        resp.request_focus();
        editor.focus_pending = false;
        let end = editor.draft.chars().count();
        let mut text_state = egui::TextEdit::load_state(ui.ctx(), entry_id).unwrap_or_default();
        text_state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::two(
                egui::text::CCursor::new(0),
                egui::text::CCursor::new(end),
            )));
        text_state.store(ui.ctx(), entry_id);
    }
    if resp.changed() {
        editor.edited = true;
        editor.error = None;
    }
    let (enter, esc) = ui.input(|i| {
        (
            i.key_pressed(egui::Key::Enter),
            i.key_pressed(egui::Key::Escape),
        )
    });
    let enter = resp.lost_focus() && enter;
    if resp.lost_focus() && !enter && !esc && !editor.is_live() {
        let _ = state.commit_cell_draft();
    }
    enter
}

/// "Input 12 — Kick", or just "Input 12" when the desk has no name for it.
fn editor_channel_title(console_state: &ConsoleState, ch: &ChannelId) -> String {
    let names = console_state.channel_names_for(std::slice::from_ref(ch));
    match names.get(ch).map(|n| n.trim()).filter(|n| !n.is_empty()) {
        Some(name) => format!("{ch} — {name}"),
        None => ch.to_string(),
    }
}

fn editor_note(ui: &mut egui::Ui, text: impl Into<String>, color: egui::Color32) {
    ui.label(
        egui::RichText::new(text)
            .color(color)
            .size(theme::FONT_SIZE_BADGE),
    );
}

/// What the popup shows, by kind of cell.
fn cell_editor_contents(
    ui: &mut egui::Ui,
    state: &mut ScopeEditorState,
    console_state: &ConsoleState,
    cue_manager: &Arc<RwLock<CueManager>>,
    env: &ScopeWindowEnv,
    popup_id: egui::Id,
    confirm: &mut bool,
) {
    ui.set_min_width(250.0);
    ui.set_max_width(320.0);
    let Some(editor) = state.cell_editor.as_ref() else {
        return;
    };
    let target = editor.target.clone();
    let kind = editor.kind;
    let live_mode = editor.is_live();
    let snapshot = editor.snapshot;
    let original = editor.original.clone();
    let live_value = editor.live.clone();
    let title = |ui: &mut egui::Ui, text: String| {
        ui.label(
            egui::RichText::new(text)
                .strong()
                .color(theme::label_color()),
        );
    };

    match target {
        CellTarget::Timing { ch, cat } => {
            let what = match state.edit_mode {
                ScopeEditMode::Fade => "fade",
                _ => "pre-wait",
            };
            title(
                ui,
                format!(
                    "{} — {} {what}",
                    editor_channel_title(console_state, &ch),
                    cat.label()
                ),
            );
            ui.horizontal(|ui| {
                if editor_entry(ui, state, popup_id, 90.0, "seconds") {
                    *confirm = true;
                }
                theme::row_label(ui, "s", theme::label_weak());
                if theme::row_action_button(
                    ui,
                    "OK",
                    theme::ACCENT_GREEN,
                    56.0,
                    true,
                    help(HelpKey::ScopeCellEditorTiming),
                ) {
                    *confirm = true;
                }
            });
        }
        CellTarget::Param { ch, path } => {
            let addr = crate::model::parameter::ParameterAddress {
                channel: ch.clone(),
                parameter: path.clone(),
            };
            title(
                ui,
                format!(
                    "{} — {}",
                    editor_channel_title(console_state, &ch),
                    path.label_with_config(&console_state.config)
                ),
            );

            // What this entry is: a stored value, or the desk itself.
            // The snapshot's name and palette link are read here, once per
            // frame while the popup is open.
            let (snapshot_name, palette_id) = match snapshot {
                Some(id) => cue_manager
                    .try_read()
                    .ok()
                    .and_then(|mgr| {
                        mgr.get_snapshot(&id)
                            .map(|s| (Some(s.name.clone()), s.palette_ref_for(&addr)))
                    })
                    .unwrap_or((None, None)),
                None => (None, None),
            };
            if live_mode {
                editor_note(
                    ui,
                    "Console value. No snapshot is selected, so this changes the desk.",
                    theme::ACCENT_AMBER,
                );
            } else {
                editor_note(
                    ui,
                    match &snapshot_name {
                        Some(name) => format!("Stored in '{name}'"),
                        None => "Stored in the selected snapshot".into(),
                    },
                    theme::label_weak(),
                );
            }

            ui.horizontal(|ui| {
                if kind == ValueKind::Bool {
                    let on = state
                        .cell_editor
                        .as_ref()
                        .is_some_and(|ed| ed.draft == "on");
                    let unset = state
                        .cell_editor
                        .as_ref()
                        .is_some_and(|ed| ed.draft.is_empty());
                    let label = if unset {
                        "not set"
                    } else if on {
                        "ON"
                    } else {
                        "OFF"
                    };
                    if theme::toggle_block(ui, label, on)
                        .on_hover_text(help(HelpKey::ScopeCellEditorValue))
                        .clicked()
                    {
                        state.set_editor_bool(!on);
                    }
                } else {
                    let hint = path.entry_hint(kind);
                    if editor_entry(ui, state, popup_id, 130.0, hint) {
                        *confirm = true;
                    }
                }
                if live_mode {
                    let edited = state.cell_editor.as_ref().is_some_and(|ed| ed.edited);
                    if theme::row_action_button(
                        ui,
                        "Send",
                        theme::ACCENT_AMBER,
                        70.0,
                        edited && env.live == LiveLink::Ready,
                        help(HelpKey::ScopeCellEditorSend),
                    ) {
                        *confirm = true;
                    }
                } else if kind != ValueKind::Bool
                    && theme::row_action_button(
                        ui,
                        "OK",
                        theme::ACCENT_GREEN,
                        56.0,
                        true,
                        help(HelpKey::ScopeCellEditorValue),
                    )
                {
                    *confirm = true;
                }
            });

            if live_mode {
                match env.live {
                    LiveLink::Ready => {}
                    LiveLink::Offline => {
                        editor_note(ui, "Offline mode: nothing is sent.", theme::ACCENT_RED)
                    }
                    LiveLink::Disconnected => {
                        editor_note(ui, "Not connected to a console.", theme::ACCENT_RED)
                    }
                }
            } else if let Some(live) = &live_value {
                editor_note(
                    ui,
                    format!(
                        "Console now: {}",
                        crate::model::value_text::edit_text(&path, live)
                    ),
                    theme::label_weak(),
                );
            }

            // The scope switch. While the editor rewrites the scope by
            // itself, a hand choice would not last, so it is not offered.
            ui.add_space(4.0);
            let in_scope = state.editor_cell_in_scope();
            let auto = state.auto_preselect_modified;
            let scope_resp = ui
                .add_enabled_ui(!auto, |ui| theme::toggle_block(ui, "In scope", in_scope))
                .inner
                .on_hover_text(help(HelpKey::ScopeCellEditorInScope))
                .on_disabled_hover_text(help(HelpKey::ScopeCellEditorInScopeAuto));
            if scope_resp.clicked() {
                state.set_editor_in_scope(!in_scope);
            }

            // Notes: what the operator should know before leaving the cell.
            if !live_mode {
                let staged = snapshot.and_then(|id| state.staged_cell(id, &ch, &path));
                let has_value = original.is_some() || staged.is_some_and(|c| c.value.is_some());
                if let Some(pid) = palette_id {
                    let palette = env
                        .palette_manager
                        .try_read()
                        .ok()
                        .and_then(|m| m.palettes.get(&pid).map(|p| p.name.clone()));
                    editor_note(
                        ui,
                        match palette {
                            Some(name) => format!(
                                "Linked to palette '{name}': recall sends the palette's value."
                            ),
                            None => "Linked to a palette: recall sends the palette's value.".into(),
                        },
                        theme::ACCENT_AMBER,
                    );
                }
                if !has_value {
                    editor_note(
                        ui,
                        if state.editor_cell_in_scope() {
                            "No value stored: this cell recalls nothing until one is entered."
                        } else {
                            "No value stored for this cell."
                        },
                        theme::label_weak(),
                    );
                }
                if staged.is_some() {
                    editor_note(
                        ui,
                        "Edited. OK saves it to the snapshot.",
                        theme::STAGED_MARK,
                    );
                }
            }
        }
    }

    if let Some(error) = state.cell_editor.as_ref().and_then(|ed| ed.error.clone()) {
        editor_note(ui, error, theme::ACCENT_RED);
    }
}
/// Format the first-selected timing cell's value for the numeric box (one
/// decimal, matching the cells), or "" when the selection is empty.
fn fmt_first_timing(state: &ScopeEditorState, order: &[(ChannelId, TimingCategory)]) -> String {
    state
        .first_timing_value(state.edit_mode, order)
        .map(|v| format!("{v:.1}"))
        .unwrap_or_default()
}

/// Parse the numeric box and apply it to every selected timing cell, then
/// canonicalise the box text. A no-op on unparseable input — the operator keeps
/// their text so a typo can be fixed rather than silently lost.
fn apply_timing_draft(state: &mut ScopeEditorState) {
    if let Some(secs) = ScopeEditorState::parse_timing_secs(&state.timing_value_draft) {
        state.apply_timing_value_to_selection(state.edit_mode, secs);
        state.timing_value_draft = format!("{secs:.1}");
        state.timing_draft_edited = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::config::ConsoleConfig;
    use crate::model::parameter::ParameterSection;
    use crate::model::parameter_safe::ParameterSafe;
    use crate::model::snapshot::{CueList, ScopeTemplate};

    /// One frame of the scope window on a large screen, as the app draws it.
    fn draw_frame(
        ctx: &egui::Context,
        state: &mut ScopeEditorState,
        console: &ConsoleState,
        cue_manager: &Arc<RwLock<CueManager>>,
        runtime: &tokio::runtime::Handle,
    ) -> ScopeWindowOutcome {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1600.0, 1000.0),
            )),
            ..Default::default()
        };
        let mut outcome = ScopeWindowOutcome::default();
        let palette_manager = Arc::new(RwLock::new(PaletteManager::new()));
        let env = ScopeWindowEnv {
            selected_snapshot: None,
            palette_manager: &palette_manager,
            live: LiveLink::Disconnected,
        };
        let _ = ctx.run(input, |ctx| {
            outcome = draw_scope_window(
                ctx,
                state,
                console,
                None,
                cue_manager,
                runtime,
                "t",
                None,
                &env,
            );
        });
        outcome
    }

    /// The window draws in all four modes, with every group and a section
    /// open, with safes stored and the safe on or off: no mode reaches a
    /// branch written for another, and drawing changes nothing by itself.
    #[test]
    fn the_window_draws_in_every_mode_with_safes_stored() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let cue_manager = Arc::new(RwLock::new(CueManager::new(CueList::default())));
        let console = ConsoleState::new(ConsoleConfig::default());
        let ctx = egui::Context::default();

        let mut state = ScopeEditorState::default();
        let mut safe = ParameterSafe::default();
        for (ch, path) in [
            (ChannelId::Input(1), ParameterPath::Fader),
            (ChannelId::Input(2), ParameterPath::Mute),
            (ChannelId::Group(1), ParameterPath::Fader),
        ] {
            safe.channel_paths.entry(ch).or_default().insert(path);
        }
        state.set_safe_from_show(safe.clone());
        state.open(&ScopeTemplate::new("empty".into(), vec![]), 8, 8, 10);
        // A working scope that overlaps the safe, so the Scope tab draws the
        // "safed" corner marks.
        state.toggle_cell(&ChannelId::Input(1), &ParameterPath::Fader);
        for group in ChannelGroup::all() {
            state.expanded_groups.insert(*group);
            state
                .expanded_sections
                .insert((*group, ParameterSection::FaderMutePan));
        }

        for enabled in [true, false] {
            state.set_safe_enabled(enabled);
            let rev = state.safe_rev();
            for mode in [
                ScopeEditMode::Scope,
                ScopeEditMode::PreWait,
                ScopeEditMode::Fade,
                ScopeEditMode::Safe,
            ] {
                state.set_edit_mode(mode);
                for _ in 0..2 {
                    let outcome =
                        draw_frame(&ctx, &mut state, &console, &cue_manager, runtime.handle());
                    assert_eq!(outcome.status, ScopeWindowResult::StillOpen, "{mode:?}");
                    assert!(!outcome.safe_reverted);
                }
            }
            assert_eq!(state.safe_rev(), rev, "drawing alone is not an edit");
            assert_eq!(state.safe().channel_paths, safe.channel_paths);
            assert_eq!(state.selection_count(), 1);
        }
    }

    // ── Right-click editor and close confirmation, with real input ──

    /// A rig that draws the window with a chosen snapshot selection, link
    /// state and input events, the way the app does each frame.
    struct Rig {
        runtime: tokio::runtime::Runtime,
        cue_manager: Arc<RwLock<CueManager>>,
        palette_manager: Arc<RwLock<PaletteManager>>,
        console: ConsoleState,
        ctx: egui::Context,
        state: ScopeEditorState,
        selected: Option<Uuid>,
        live: LiveLink,
        screen: egui::Vec2,
        /// Cues said to recall the selected snapshot with a scope override.
        override_cues: usize,
    }

    impl Rig {
        /// The window open on an empty scope, Inputs and their Fader / Mute /
        /// Pan section expanded, drawn until the layout has settled.
        fn new() -> Self {
            let mut rig = Rig {
                runtime: tokio::runtime::Runtime::new().unwrap(),
                cue_manager: Arc::new(RwLock::new(CueManager::new(CueList::default()))),
                palette_manager: Arc::new(RwLock::new(PaletteManager::new())),
                console: ConsoleState::new(ConsoleConfig::default()),
                ctx: egui::Context::default(),
                state: ScopeEditorState::default(),
                selected: None,
                live: LiveLink::Ready,
                screen: egui::vec2(1600.0, 1000.0),
                override_cues: 0,
            };
            rig.state
                .open(&ScopeTemplate::new("empty".into(), vec![]), 8, 8, 10);
            rig.state.expanded_groups.insert(ChannelGroup::Inputs);
            rig.state
                .expanded_sections
                .insert((ChannelGroup::Inputs, ParameterSection::FaderMutePan));
            for _ in 0..4 {
                rig.frame(vec![]);
            }
            rig
        }

        fn frame(&mut self, events: Vec<egui::Event>) -> ScopeWindowOutcome {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, self.screen)),
                events,
                ..Default::default()
            };
            // The selected snapshot as the app hands it to the window.
            let target = self.selected.and_then(|id| {
                let mgr = self.cue_manager.blocking_read();
                mgr.get_snapshot(&id).map(|s| ScopeApplyTarget {
                    id,
                    name: s.name.clone(),
                    kind: s.kind,
                    override_cue_count: self.override_cues,
                })
            });
            let env = ScopeWindowEnv {
                selected_snapshot: self.selected,
                palette_manager: &self.palette_manager,
                live: self.live,
            };
            let mut outcome = ScopeWindowOutcome::default();
            let _ = self.ctx.run(input, |ctx| {
                outcome = draw_scope_window(
                    ctx,
                    &mut self.state,
                    &self.console,
                    None,
                    &self.cue_manager,
                    self.runtime.handle(),
                    "t",
                    target.as_ref(),
                    &env,
                );
            });
            outcome
        }

        /// Where a footer widget was drawn in the last frame, if it was.
        fn rect_of(&self, what: &'static str) -> Option<egui::Rect> {
            self.ctx
                .data(|d| d.get_temp(egui::Id::new(("scope_window_rect", what))))
        }

        /// Where a Scope-tab cell is on screen: open the editor on it through
        /// the state, let the grid report the cell, and close it again.
        fn cell_center(&mut self, ch: &ChannelId, path: &ParameterPath) -> egui::Pos2 {
            // As the selection stands, or the window would close it at once.
            let info = state::ParamCellInfo {
                snapshot: self.selected,
                ..Default::default()
            };
            self.state.open_param_editor(ch, path, info);
            self.frame(vec![]);
            let [x0, y0, x1, y1] = self
                .state
                .cell_editor
                .as_ref()
                .and_then(|ed| ed.anchor)
                .expect("the cell is on screen");
            self.state.close_cell_editor();
            self.frame(vec![]);
            egui::pos2((x0 + x1) / 2.0, (y0 + y1) / 2.0)
        }

        /// Move there, press and release `button`, one event per frame.
        fn click(&mut self, pos: egui::Pos2, button: egui::PointerButton) -> ScopeWindowOutcome {
            self.frame(vec![egui::Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                self.frame(vec![egui::Event::PointerButton {
                    pos,
                    button,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                }]);
            }
            self.frame(vec![])
        }

        fn key(&mut self, key: egui::Key) -> ScopeWindowOutcome {
            for pressed in [true, false] {
                self.frame(vec![egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }]);
            }
            self.frame(vec![])
        }

        fn type_text(&mut self, text: &str) {
            self.frame(vec![egui::Event::Text(text.into())]);
        }

        /// Add a snapshot storing Input 1's fader at −5 dB, in its scope,
        /// and select it.
        fn select_snapshot_with_fader(&mut self) -> Uuid {
            use crate::model::snapshot::{ChannelScope, Snapshot, SnapshotData};
            let addr = ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::Fader,
            };
            let mut data = SnapshotData::new();
            data.values.insert(addr, ParameterValue::Float(-5.0));
            let snap = Snapshot::new(
                "Verse".into(),
                ScopeTemplate::new(
                    "s".into(),
                    vec![ChannelScope::new(
                        ChannelId::Input(1),
                        HashSet::from([ParameterPath::Fader]),
                    )],
                ),
                data,
                SnapshotKind::ApplyOnSave,
            );
            let id = snap.id;
            self.cue_manager.blocking_write().add_snapshot(snap);
            self.selected = Some(id);
            id
        }
    }

    /// The footer is one row, and all of it is on screen: the save button
    /// used to sit on a second row that ended up below the bottom edge.
    /// Checked with everything the row can hold: a long snapshot name, the
    /// scope-override warning and a staged cell edit. The second pass shrinks
    /// the screen under a window sized for the first one, which used to
    /// leave the window wider than the screen.
    #[test]
    fn the_save_scope_button_is_on_screen_and_asks_for_the_save() {
        let rig = Rig::new();
        // No snapshot selected: no button.
        assert_eq!(rig.rect_of("save_scope"), None);

        for screen in [egui::vec2(1600.0, 1000.0), egui::vec2(1280.0, 720.0)] {
            let mut rig = Rig::new();
            rig.screen = screen;
            let id = rig.select_snapshot_with_fader();
            rig.cue_manager
                .blocking_write()
                .snapshots
                .get_mut(&id)
                .unwrap()
                .name = "A snapshot with quite a long name".into();
            rig.override_cues = 12;
            let (ch, path) = input_fader(1);
            rig.state.open_param_editor(
                &ch,
                &path,
                state::ParamCellInfo {
                    snapshot: Some(id),
                    stored: Some(ParameterValue::Float(-5.0)),
                    snapshot_in_scope: Some(true),
                    ..Default::default()
                },
            );
            rig.state.set_editor_in_scope(false);
            rig.state.close_cell_editor();
            assert_eq!(rig.state.staged_count(), 1);
            for _ in 0..6 {
                rig.frame(vec![]);
            }

            let on_screen = egui::Rect::from_min_size(egui::Pos2::ZERO, screen);
            let window = rig
                .ctx
                .memory(|m| m.area_rect(egui::Id::new("snapshot_scope_window_full")))
                .expect("the window is open");
            assert!(on_screen.contains_rect(window), "{screen:?}: {window:?}");
            let button = rig.rect_of("save_scope").expect("the button is drawn");
            let warning = rig
                .rect_of("override_warning")
                .expect("the warning is drawn");
            let recall = rig.rect_of("console_recall").expect("the recall buttons");
            assert!(on_screen.contains_rect(button), "{screen:?}: {button:?}");
            assert!(on_screen.contains_rect(warning), "{screen:?}: {warning:?}");
            assert!(
                warning.left() > recall.right(),
                "{screen:?}: the right side runs into the Console Recall buttons \
                 ({warning:?} / {recall:?})"
            );

            // A click asks the app for the save and leaves the window open.
            let pos = button.center();
            let mut asked = false;
            rig.frame(vec![egui::Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                asked |= rig
                    .frame(vec![egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    }])
                    .apply_to_selected_requested;
            }
            assert!(asked, "{screen:?}");
            assert!(rig.state.window_open);

            // Not offered on the Safe tab: it saves the scope, not the safe.
            rig.state.set_edit_mode(ScopeEditMode::Safe);
            rig.frame(vec![]);
            let mut asked = false;
            for pressed in [true, false] {
                asked |= rig
                    .frame(vec![egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    }])
                    .apply_to_selected_requested;
            }
            assert!(!asked, "{screen:?}");
        }
    }

    #[test]
    fn a_long_snapshot_name_is_cut_on_the_save_button() {
        assert_eq!(save_scope_label("Verse 1"), "Save scope to 'Verse 1'");
        assert_eq!(
            save_scope_label("Eighteen chars ok!"),
            "Save scope to 'Eighteen chars ok!'"
        );
        assert_eq!(
            save_scope_label("A snapshot with quite a long name"),
            "Save scope to 'A snapshot with q…'"
        );
    }

    fn input_fader(ch: u16) -> (ChannelId, ParameterPath) {
        (ChannelId::Input(ch), ParameterPath::Fader)
    }

    /// Right-click a cell with a snapshot selected: the editor opens on what
    /// that snapshot stores. Type a value, Enter: it is staged, the cell is
    /// not toggled, and OK hands the edit over for the snapshot.
    #[test]
    fn right_click_edits_the_stored_value_and_ok_hands_it_over() {
        let mut rig = Rig::new();
        let id = rig.select_snapshot_with_fader();
        let (ch, path) = input_fader(1);
        let cell = rig.cell_center(&ch, &path);

        rig.click(cell, egui::PointerButton::Secondary);
        let ed = rig.state.cell_editor.as_ref().expect("the editor opened");
        assert_eq!(
            ed.target,
            CellTarget::Param {
                ch: ch.clone(),
                path: path.clone()
            }
        );
        assert_eq!(ed.snapshot, Some(id));
        assert_eq!(ed.draft, "-5 dB");
        assert_eq!(
            rig.state.selection_count(),
            0,
            "a right-click is not a toggle"
        );

        // The entry has the keyboard with its text selected: typing replaces
        // the value shown.
        rig.type_text("-12");
        assert_eq!(rig.state.cell_editor.as_ref().unwrap().draft, "-12");
        assert!(rig.state.cell_editor.as_ref().unwrap().edited);
        rig.key(egui::Key::Enter);
        assert!(rig.state.cell_editor.is_none(), "Enter confirms and closes");
        assert_eq!(
            rig.state.staged_cell(id, &ch, &path).unwrap().value,
            Some(ParameterValue::Float(-12.0))
        );
        assert!(rig.state.has_unsaved_changes());

        // Cancel now asks instead of closing.
        assert_eq!(rig.state.request_close(), None);
        rig.frame(vec![]);
        assert!(rig.state.window_open && rig.state.close_prompt);
        // Esc on the question means Stay.
        rig.key(egui::Key::Escape);
        assert!(rig.state.window_open && !rig.state.close_prompt);
        assert_eq!(rig.state.staged_count(), 1);

        // OK: the edit comes out for its snapshot and the window closes.
        let mut outcome = ScopeWindowOutcome::default();
        save_and_close(&mut rig.state, &mut outcome);
        assert_eq!(outcome.status, ScopeWindowResult::Committed);
        assert_eq!(outcome.snapshot_edits.len(), 1);
        assert_eq!(outcome.snapshot_edits[0].0, id);
        assert_eq!(
            outcome.snapshot_edits[0].1[0].value,
            Some(ParameterValue::Float(-12.0))
        );
        assert!(!rig.state.window_open);
    }

    /// While the editor is open a left click on the grid only dismisses it;
    /// the next left click toggles as usual. Esc drops a typed entry.
    #[test]
    fn a_left_click_dismisses_the_editor_without_toggling() {
        let mut rig = Rig::new();
        let id = rig.select_snapshot_with_fader();
        let (ch1, path) = input_fader(1);
        let (ch2, _) = input_fader(2);
        let cell1 = rig.cell_center(&ch1, &path);
        let cell2 = rig.cell_center(&ch2, &path);

        rig.click(cell1, egui::PointerButton::Secondary);
        assert!(rig.state.cell_editor.is_some());
        rig.type_text("-7");

        // A click elsewhere keeps the typed value (staged) and closes.
        rig.click(cell2, egui::PointerButton::Primary);
        assert!(rig.state.cell_editor.is_none());
        assert_eq!(rig.state.selection_count(), 0, "the click did not toggle");
        assert_eq!(
            rig.state.staged_cell(id, &ch1, &path).unwrap().value,
            Some(ParameterValue::Float(-7.0))
        );

        // The grid is live again.
        rig.click(cell2, egui::PointerButton::Primary);
        assert!(rig.state.is_cell_selected(&ch2, &path));

        // Right-clicking another cell moves the editor there.
        rig.click(cell1, egui::PointerButton::Secondary);
        rig.click(cell2, egui::PointerButton::Secondary);
        assert_eq!(
            rig.state.cell_editor.as_ref().map(|ed| ed.target.clone()),
            Some(CellTarget::Param {
                ch: ch2.clone(),
                path: path.clone()
            })
        );

        // Esc drops what is typed.
        rig.type_text("-40");
        rig.key(egui::Key::Escape);
        assert!(rig.state.cell_editor.is_none());
        assert!(rig.state.staged_cell(id, &ch2, &path).is_none());
    }

    /// With no snapshot selected the editor is on the console's value: Enter
    /// hands it over to be sent, a click away drops it, and offline nothing
    /// is offered.
    #[test]
    fn with_no_snapshot_the_editor_sends_the_live_value_on_enter_only() {
        let mut rig = Rig::new();
        let (ch, path) = input_fader(1);
        let (ch2, _) = input_fader(2);
        let cell = rig.cell_center(&ch, &path);
        let cell2 = rig.cell_center(&ch2, &path);

        rig.click(cell, egui::PointerButton::Secondary);
        assert!(rig.state.cell_editor.as_ref().unwrap().is_live());
        rig.type_text("-6");
        // A click away: dropped, nothing sent.
        let outcome = rig.click(cell2, egui::PointerButton::Primary);
        assert!(rig.state.cell_editor.is_none());
        assert!(outcome.live_send.is_none());

        // Enter sends. The value comes out in the frame Enter is pressed.
        rig.click(cell, egui::PointerButton::Secondary);
        rig.type_text("-6");
        let sent = rig.frame(vec![egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }]);
        assert_eq!(
            sent.live_send,
            Some((
                ParameterAddress {
                    channel: ch.clone(),
                    parameter: path.clone()
                },
                ParameterValue::Float(-6.0)
            ))
        );
        assert_eq!(rig.state.live_sends(), 1);
        assert_eq!(rig.state.staged_count(), 0);
        assert!(!rig.state.has_unsaved_changes());

        // Offline: Enter does not send, and the entry is kept.
        rig.live = LiveLink::Offline;
        rig.click(cell, egui::PointerButton::Secondary);
        rig.type_text("-9");
        let outcome = rig.key(egui::Key::Enter);
        assert!(outcome.live_send.is_none());
        assert_eq!(rig.state.live_sends(), 1);
    }

    /// Right-click a timing cell to type its seconds; a right-drag on the
    /// grid paints nothing.
    #[test]
    fn right_click_types_a_timing_and_right_drag_paints_nothing() {
        let mut rig = Rig::new();
        let (ch, path) = input_fader(1);
        let cell = rig.cell_center(&ch, &path);

        // A right-button drag across cells used to start a paint drag.
        let far = cell + egui::vec2(60.0, 0.0);
        rig.frame(vec![egui::Event::PointerMoved(cell)]);
        rig.frame(vec![egui::Event::PointerButton {
            pos: cell,
            button: egui::PointerButton::Secondary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        }]);
        rig.frame(vec![egui::Event::PointerMoved(far)]);
        rig.frame(vec![egui::Event::PointerButton {
            pos: far,
            button: egui::PointerButton::Secondary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }]);
        rig.frame(vec![]);
        assert_eq!(rig.state.selection_count(), 0);
        assert!(rig.state.grid_drag.is_none());

        // The timing rows take the place of the path rows' neighbours, so
        // find the fader timing cell the same way: through the editor.
        rig.state.set_edit_mode(ScopeEditMode::Fade);
        rig.frame(vec![]);
        rig.state
            .open_timing_editor(&ChannelId::Input(1), TimingCategory::Fader);
        rig.frame(vec![]);
        let [x0, y0, x1, y1] = rig
            .state
            .cell_editor
            .as_ref()
            .and_then(|ed| ed.anchor)
            .expect("the timing cell is on screen");
        rig.state.close_cell_editor();
        rig.frame(vec![]);
        let timing_cell = egui::pos2((x0 + x1) / 2.0, (y0 + y1) / 2.0);

        rig.click(timing_cell, egui::PointerButton::Secondary);
        assert_eq!(
            rig.state.cell_editor.as_ref().map(|ed| ed.target.clone()),
            Some(CellTarget::Timing {
                ch: ChannelId::Input(1),
                cat: TimingCategory::Fader
            })
        );
        assert_eq!(
            rig.state.timing_selection_count(),
            0,
            "not a selection click"
        );
        rig.type_text("3.5");
        rig.key(egui::Key::Enter);
        assert!(rig.state.cell_editor.is_none());
        assert_eq!(
            rig.state.channel_timings[&(ChannelId::Input(1), TimingCategory::Fader)].fade_time_secs,
            3.5
        );
    }

    /// The selected snapshot changing under the editor closes it (the entry
    /// no longer means what it did) and keeps what was already staged.
    #[test]
    fn a_change_of_selected_snapshot_closes_the_editor() {
        let mut rig = Rig::new();
        let id = rig.select_snapshot_with_fader();
        let (ch, path) = input_fader(1);
        let cell = rig.cell_center(&ch, &path);

        rig.click(cell, egui::PointerButton::Secondary);
        rig.type_text("-8");
        rig.key(egui::Key::Enter);
        rig.click(cell, egui::PointerButton::Secondary);
        rig.type_text("9");
        // "Select recalled" moved the selection.
        rig.selected = Some(Uuid::new_v4());
        rig.frame(vec![]);
        assert!(rig.state.cell_editor.is_none());
        assert_eq!(
            rig.state.staged_cell(id, &ch, &path).unwrap().value,
            Some(ParameterValue::Float(-8.0)),
            "the confirmed edit stays with its snapshot; the half-typed one is gone"
        );
        // A right-click on a selection that cannot be read opens nothing.
        rig.click(cell, egui::PointerButton::Secondary);
        assert!(rig.state.cell_editor.is_none());
    }
}
