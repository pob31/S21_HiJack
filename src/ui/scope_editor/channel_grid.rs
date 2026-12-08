//! Matrix rendering for the scope editor — the channel × parameter grid that
//! drives every selection / pre-wait / fade interaction. Pure egui code; all
//! state lives in [`super::state::ScopeEditorState`] and is mutated via
//! public methods.
//!
//! Each group's matrix is a frozen-pane table: the first column (parameter /
//! section / timing labels) stays put under horizontal scroll, and the header
//! row (channel numbers) stays put under vertical scroll. egui has no
//! `position: sticky`, so this is built from four regions whose scroll offsets
//! are synchronized — the body grid is the master, and the frozen header strip
//! (x) and label column (y) follow it (one frame behind, invisible at 50 Hz).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use eframe::egui;
use tokio::sync::RwLock;
use uuid::Uuid;

use super::state::{
    ChannelGroup, GridDrag, ScopeEditMode, ScopeEditorState, cell_available, group_paths_by_section,
};
use crate::console::cue_manager::CueManager;
use crate::console::sidecar_display::format_value;
use crate::model::channel::ChannelId;
use crate::model::config::ConsoleConfig;
use crate::model::parameter::{
    ParameterAddress, ParameterPath, ParameterSection, ParameterValue, TimingCategory,
};
use crate::model::snapshot::CategoryTiming;
use crate::model::state::ConsoleState;
use crate::ui::help::{HelpKey, help};
use crate::ui::theme;

/// Where a cell's hover bubble reads its values: the live desk mirror and the
/// selected snapshot (the editor's apply target). The snapshot is looked up
/// only while a cell is hovered, so the grid holds no `cue_manager` guard and
/// copies no snapshot data per frame.
pub(super) struct CellInfoSource<'a> {
    pub console: &'a ConsoleState,
    pub cue_manager: &'a Arc<RwLock<CueManager>>,
    pub snapshot_id: Option<Uuid>,
}

/// What the selected snapshot holds for one cell.
enum Stored {
    /// No snapshot is selected (or it couldn't be read this frame).
    NoSnapshot,
    /// The snapshot has no value for this cell.
    Missing,
    Value(String),
}

impl CellInfoSource<'_> {
    /// The selected snapshot's stored value for `addr`, formatted.
    fn stored_param(&self, addr: &ParameterAddress) -> Stored {
        let Some(id) = self.snapshot_id else {
            return Stored::NoSnapshot;
        };
        let Ok(mgr) = self.cue_manager.try_read() else {
            return Stored::NoSnapshot;
        };
        match mgr.get_snapshot(&id) {
            None => Stored::NoSnapshot,
            Some(s) => match s.data.values.get(addr) {
                Some(v) => Stored::Value(fmt_param_value(&addr.parameter, v)),
                None => Stored::Missing,
            },
        }
    }

    /// The selected snapshot's stored pre-wait or fade for one timing cell.
    fn stored_timing(&self, ch: &ChannelId, cat: TimingCategory, mode: ScopeEditMode) -> Stored {
        let Some(id) = self.snapshot_id else {
            return Stored::NoSnapshot;
        };
        let Ok(mgr) = self.cue_manager.try_read() else {
            return Stored::NoSnapshot;
        };
        match mgr.get_snapshot(&id) {
            None => Stored::NoSnapshot,
            Some(s) => Stored::Value(fmt_secs(timing_value(&s.scope.timing_for(ch, cat), mode))),
        }
    }
}

/// A parameter value as an operator reads it: dB / Hz / L-C-R for floats
/// (same rules as the sidecar display), on/off for switches.
fn fmt_param_value(path: &ParameterPath, v: &ParameterValue) -> String {
    match v {
        ParameterValue::Float(f) => {
            let s = format_value(path, *f);
            if s.is_empty() { f.to_string() } else { s }
        }
        ParameterValue::Bool(b) => if *b { "on" } else { "off" }.into(),
        ParameterValue::Int(i) => i.to_string(),
        ParameterValue::String(s) => format!("\"{s}\""),
    }
}

fn fmt_secs(secs: f32) -> String {
    format!("{secs:.1} s")
}

fn timing_value(t: &CategoryTiming, mode: ScopeEditMode) -> f32 {
    match mode {
        ScopeEditMode::PreWait => t.pre_wait_secs,
        ScopeEditMode::Fade => t.fade_time_secs,
        ScopeEditMode::Scope => 0.0,
    }
}

/// "Input 12 — Kick", or just "Input 12" when the desk has no name for it.
fn channel_title(ch: &ChannelId, names: &HashMap<ChannelId, String>) -> String {
    match names.get(ch).map(|n| n.trim()).filter(|n| !n.is_empty()) {
        Some(name) => format!("{ch} — {name}"),
        None => ch.to_string(),
    }
}

/// Hover text for one cell: channel, what the cell is, the stored value, and
/// the current value when it differs from the stored one (always when there
/// is nothing stored to compare with).
fn cell_tooltip(channel: &str, what: &str, stored: Stored, current: Option<String>) -> String {
    let mut out = format!("{channel}\n{what}");
    let stored_text = match &stored {
        Stored::NoSnapshot => None,
        Stored::Missing => {
            out.push_str("\nStored: — (not in snapshot)");
            None
        }
        Stored::Value(v) => {
            out.push_str(&format!("\nStored: {v}"));
            Some(v.as_str())
        }
    };
    match (current.as_deref(), stored_text) {
        (Some(cur), Some(st)) if cur == st => {}
        (Some(cur), _) => out.push_str(&format!("\nCurrent: {cur}")),
        (None, Some(_)) => out.push_str("\nCurrent: — (no value from the desk)"),
        (None, None) => {}
    }
    if matches!(stored, Stored::NoSnapshot) {
        out.push_str("\n(no snapshot selected)");
    }
    out
}

/// Per-group data assembled once per frame, before drawing. Constructed by
/// [`super::draw_scope_window`] and consumed by the matrix renderer here.
pub(super) struct GroupRenderData {
    pub group: ChannelGroup,
    pub channels: Vec<ChannelId>,
    pub paths: Vec<ParameterPath>,
    pub available: HashMap<ChannelId, HashSet<ParameterPath>>,
    pub channel_names: HashMap<ChannelId, String>,
    /// Cloned snapshot of the live console config, used by
    /// `ParameterPath::label_with_config` to render bus rows with their
    /// current "Aux N" / "Group N" labels.
    pub config: ConsoleConfig,
    /// Phase C: per-channel dirty path set, sliced from the global dirty
    /// tracker. Empty when the dirty tracker is unavailable. Used by the
    /// matrix cell renderer to draw the golden earmark.
    pub dirty: HashMap<ChannelId, HashSet<ParameterPath>>,
}

/// Draw one channel-type group: collapsible header + (when expanded) matrix.
/// Returns the matrix frame's screen rect when expanded (so the caller can
/// decide whether to overlay a sticky channel header), or `None` when collapsed.
pub(super) fn draw_channel_group_block(
    ui: &mut egui::Ui,
    state: &mut ScopeEditorState,
    data: &GroupRenderData,
    info: &CellInfoSource,
) -> Option<egui::Rect> {
    // Group header row: triangle + label + tristate cell + count.
    let group_expanded = state.expanded_groups.contains(&data.group);
    let group_all = state.is_all_selected(&data.channels, &data.paths, &data.available);
    let group_any = state.is_any_selected(&data.channels, &data.paths, &data.available);

    egui::Frame::new()
        .fill(theme::bg_elevated())
        .corner_radius(4.0)
        .inner_margin(egui::Margin::symmetric(8, 4))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                // Triangle: expand/collapse the group.
                let triangle = if group_expanded { "▼" } else { "▶" };
                let tri_resp = ui.add(
                    egui::Label::new(
                        egui::RichText::new(triangle)
                            .color(theme::label_color())
                            .size(theme::FONT_SIZE_BODY),
                    )
                    .sense(egui::Sense::click()),
                );
                if tri_resp.clicked() {
                    if group_expanded {
                        state.expanded_groups.remove(&data.group);
                    } else {
                        state.expanded_groups.insert(data.group);
                    }
                }
                ui.add_space(4.0);

                // Group label: clicking it bulk-toggles every cell in the group.
                let label_resp = ui.add(
                    egui::Label::new(
                        egui::RichText::new(format!(
                            "{} ({})",
                            data.group.label(),
                            data.channels.len()
                        ))
                        .strong()
                        .color(theme::label_color())
                        .size(theme::FONT_SIZE_SECTION),
                    )
                    .sense(egui::Sense::click()),
                );
                if label_resp.clicked() {
                    state.toggle_all(&data.channels, &data.paths, &data.available);
                }

                ui.add_space(8.0);

                // Group tristate cell.
                let tri_cell = matrix_cell(
                    ui,
                    egui::Vec2::new(28.0, 20.0),
                    group_all,
                    group_any,
                    true,
                    /* dirty */ false,
                    "",
                );
                if tri_cell.clicked() {
                    state.toggle_all(&data.channels, &data.paths, &data.available);
                }
            });
        });

    // Body: matrix only if expanded. Return its frame rect for the sticky
    // header overlay.
    if group_expanded {
        let inner = egui::Frame::new()
            .fill(theme::bg_panel())
            .corner_radius(4.0)
            .inner_margin(egui::Margin::symmetric(6, 6))
            .show(ui, |ui| {
                draw_group_matrix(ui, state, data, info);
            });
        Some(inner.response.rect)
    } else {
        None
    }
}

const CELL_SIZE: egui::Vec2 = egui::Vec2 { x: 22.0, y: 18.0 };
const CELL_SPACING: f32 = 3.0;
const ROW_LABEL_WIDTH: f32 = 170.0;
/// Height of the channel-number header row, used by the sticky-overlay backing.
pub(super) const CHANNEL_HEADER_HEIGHT: f32 = CELL_SIZE.y + 4.0;
/// Inner margin of the matrix frame (see `draw_channel_group_block`); the caller
/// needs it to place the sticky header at the corner's left edge.
pub(super) const MATRIX_INNER_MARGIN: f32 = 6.0;

/// One row of a group's matrix. Built once per frame so the frozen label column
/// and the scrolling body iterate the *same* list — identical row count and
/// order, which is what keeps them vertically aligned as sections expand or
/// collapse and timing rows appear.
enum MatrixRow {
    /// Section header: triangle + section name (label side) and per-channel
    /// section tristate cells (body side).
    SectionHeader {
        section: ParameterSection,
        paths: Vec<ParameterPath>,
        expanded: bool,
    },
    /// Per-category timing row (PreWait / Fade modes only): category label
    /// (label side) and per-channel draggable timing inputs (body side).
    Timing { cat: TimingCategory },
    /// Parameter path row (when its section is expanded): path label (label
    /// side) and per-channel toggle cells (body side).
    Path { path: ParameterPath },
}

/// Build the ordered row list for one group's matrix. Same ordering rules as the
/// legacy inline loop — sections in signal-flow order, timing rows in timing
/// modes (skipping fade-less categories in Fade mode), path rows when the
/// section is expanded.
fn build_matrix_rows(
    state: &ScopeEditorState,
    data: &GroupRenderData,
    paths_by_section: &[(ParameterSection, Vec<ParameterPath>)],
) -> Vec<MatrixRow> {
    let mut rows = Vec::new();
    for (section, section_paths) in paths_by_section {
        let key = (data.group, section.clone());
        let expanded = state.expanded_sections.contains(&key);
        rows.push(MatrixRow::SectionHeader {
            section: section.clone(),
            paths: section_paths.clone(),
            expanded,
        });

        if state.edit_mode != ScopeEditMode::Scope {
            for cat in TimingCategory::for_section(section) {
                // Skip Mute in Fade mode (Mute has no fade).
                if state.edit_mode == ScopeEditMode::Fade && !cat.supports_fade() {
                    continue;
                }
                rows.push(MatrixRow::Timing { cat: *cat });
            }
        }

        if expanded {
            for path in section_paths {
                rows.push(MatrixRow::Path { path: path.clone() });
            }
        }
    }
    rows
}

/// Build the global render-order list of timing-cell keys `(channel, category)`
/// for the given mode, across every group. Mirrors `build_matrix_rows`' timing
/// logic (sections in signal-flow order; Mute skipped in Fade mode) so the
/// scope editor's numeric box can resolve a deterministic "first selected"
/// cell. Returns an empty list in Scope mode. Keys may repeat when a category
/// appears under two sections (InputGain + Delay → Preprocessing); the first
/// occurrence wins for "first selected", so this is harmless.
pub(super) fn timing_keys_in_order(
    groups: &[GroupRenderData],
    mode: ScopeEditMode,
) -> Vec<(ChannelId, TimingCategory)> {
    let mut out = Vec::new();
    if mode == ScopeEditMode::Scope {
        return out;
    }
    for data in groups {
        let paths_by_section = group_paths_by_section(&data.paths);
        for (section, _) in &paths_by_section {
            for cat in TimingCategory::for_section(section) {
                if mode == ScopeEditMode::Fade && !cat.supports_fade() {
                    continue;
                }
                for ch in &data.channels {
                    out.push((ch.clone(), *cat));
                }
            }
        }
    }
    out
}

/// Draw the matrix for one expanded channel-type group as a frozen-pane table.
fn draw_group_matrix(
    ui: &mut egui::Ui,
    state: &mut ScopeEditorState,
    data: &GroupRenderData,
    info: &CellInfoSource,
) {
    if data.paths.is_empty() {
        ui.label(
            egui::RichText::new("(no parameters)")
                .color(theme::label_weak())
                .small(),
        );
        return;
    }

    // Group paths by section, in section enum order. Rely on
    // ParameterPath::applicable_to returning paths in signal-flow order;
    // walking it once and grouping consecutive same-section paths gives a
    // stable ordering.
    let paths_by_section = group_paths_by_section(&data.paths);
    let rows = build_matrix_rows(state, data, &paths_by_section);

    // The group renders at its full content height and pushes the groups below
    // it down; the scope window's outer scroll handles overall vertical
    // navigation. Only the horizontal offset is synced (body → channel header),
    // so the channel numbers track the cell columns; the label column is a
    // plain unscrolled strip beside the body, keeping the parameter names put
    // while the channels scroll horizontally (only needed when the window is too
    // narrow to fit every channel).
    let prev_x = state
        .matrix_scroll_offset
        .get(&data.group)
        .map(|(x, _)| *x)
        .unwrap_or(0.0);

    // ── Top row: corner + channel header (in-flow). When this row scrolls
    // above the viewport, the caller overlays a sticky copy at the top. ──
    draw_channel_header_row(ui, state, data, prev_x, false);

    // ── Body row: frozen label column + full-height grid (horizontal scroll) ──
    // NOTE: a ScrollArea's content UI *inherits the parent layout*, and these
    // panes live inside `ui.horizontal(...)`, so the body re-establishes a
    // vertical layout explicitly — otherwise the rows render left-to-right.
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;

        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            draw_label_column(ui, state, data, &rows);
        });

        ui.add_space(CELL_SPACING);

        let out = egui::ScrollArea::horizontal()
            .id_salt(("scope_body", data.group))
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    draw_body_grid(ui, state, data, &rows, info);
                });
            });

        // Feed the body's horizontal offset to the channel header next frame.
        state
            .matrix_scroll_offset
            .insert(data.group, (out.state.offset.x, 0.0));
    });
}

/// Render the corner "All" cell + the per-channel header strip as one row.
/// Used in-flow at the top of each group's matrix and re-used by the sticky
/// overlay header. `sticky = true` gives it a distinct scroll id so the two
/// copies don't collide. `h_offset` is the body's horizontal scroll offset so
/// the channel numbers track the columns below.
pub(super) fn draw_channel_header_row(
    ui: &mut egui::Ui,
    state: &mut ScopeEditorState,
    data: &GroupRenderData,
    h_offset: f32,
    sticky: bool,
) {
    let salt = if sticky {
        ("scope_header_sticky", data.group)
    } else {
        ("scope_header", data.group)
    };
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        draw_corner(ui, state, data);
        ui.add_space(CELL_SPACING);
        egui::ScrollArea::horizontal()
            .id_salt(salt)
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
            .horizontal_scroll_offset(h_offset)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    draw_header_cells(ui, state, data);
                });
            });
    });
}

/// Top-left corner "All" cell — selects/deselects the whole group.
fn draw_corner(ui: &mut egui::Ui, state: &mut ScopeEditorState, data: &GroupRenderData) {
    let corner_all = state.is_all_selected(&data.channels, &data.paths, &data.available);
    let corner_any = state.is_any_selected(&data.channels, &data.paths, &data.available);
    let corner_resp = matrix_cell(
        ui,
        egui::Vec2::new(ROW_LABEL_WIDTH, CELL_SIZE.y),
        corner_all,
        corner_any,
        true,
        /* dirty */ false,
        "All",
    );
    if corner_resp.clicked() {
        state.toggle_all(&data.channels, &data.paths, &data.available);
    }
}

/// Per-channel column headers (the frozen header strip's contents).
fn draw_header_cells(ui: &mut egui::Ui, state: &mut ScopeEditorState, data: &GroupRenderData) {
    for ch in &data.channels {
        let col_all = state.is_column_all_selected(ch, &data.paths, &data.available);
        let col_any = state.is_column_any_selected(ch, &data.paths, &data.available);
        let label = channel_short_label(ch);
        // Channel header is "dirty" if any cell under it is dirty.
        let col_dirty = data.dirty.get(ch).is_some_and(|s| !s.is_empty());
        let resp = matrix_cell(ui, CELL_SIZE, col_all, col_any, true, col_dirty, &label);
        if resp.clicked() {
            state.toggle_column(ch, &data.paths, &data.available);
        }
        let tooltip = match data.channel_names.get(ch) {
            Some(n) => format!("{ch} — {n}"),
            None => format!("{ch}"),
        };
        let _ = resp.on_hover_text(tooltip);
        ui.add_space(CELL_SPACING);
    }
}

/// Frozen first column — renders the label half of every row in order.
fn draw_label_column(
    ui: &mut egui::Ui,
    state: &mut ScopeEditorState,
    data: &GroupRenderData,
    rows: &[MatrixRow],
) {
    for row in rows {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            match row {
                MatrixRow::SectionHeader {
                    section,
                    paths,
                    expanded,
                } => {
                    let sec_all =
                        state.is_section_all_selected(paths, &data.channels, &data.available);
                    let sec_any =
                        state.is_section_any_selected(paths, &data.channels, &data.available);
                    let click = section_header_row(
                        ui,
                        if *expanded { "▼" } else { "▶" },
                        &section_display_name(section),
                        sec_all,
                        sec_any,
                    );
                    match click {
                        SectionHeaderClick::Triangle => {
                            let key = (data.group, section.clone());
                            if *expanded {
                                state.expanded_sections.remove(&key);
                            } else {
                                state.expanded_sections.insert(key);
                            }
                        }
                        SectionHeaderClick::Label => {
                            state.toggle_section_row(paths, &data.channels, &data.available);
                        }
                        SectionHeaderClick::None => {}
                    }
                }
                MatrixRow::Timing { cat } => {
                    // Indented category label; matches path_row_label alignment.
                    let label_text = match state.edit_mode {
                        ScopeEditMode::PreWait => format!("  {} pre-wait (s)", cat.label()),
                        ScopeEditMode::Fade => format!("  {} fade (s)", cat.label()),
                        ScopeEditMode::Scope => String::new(),
                    };
                    let (rect, _resp) = ui.allocate_exact_size(
                        egui::Vec2::new(ROW_LABEL_WIDTH, CELL_SIZE.y),
                        egui::Sense::hover(),
                    );
                    let galley = ui.painter().layout_no_wrap(
                        label_text,
                        egui::FontId::proportional(theme::FONT_SIZE_BADGE),
                        theme::label_weak(),
                    );
                    let text_pos =
                        egui::pos2(rect.left() + 4.0, rect.center().y - galley.size().y / 2.0);
                    ui.painter().galley(text_pos, galley, theme::label_weak());
                }
                MatrixRow::Path { path } => {
                    let row_all = state.is_row_all_selected(path, &data.channels, &data.available);
                    let row_any = state.is_row_any_selected(path, &data.channels, &data.available);
                    let row_resp =
                        path_row_label(ui, &path.label_with_config(&data.config), row_all, row_any);
                    if row_resp.clicked() {
                        state.toggle_row(path, &data.channels, &data.available);
                    }
                }
            }
        });
    }
}

/// Scrolling body — renders the per-channel cell half of every row in order.
fn draw_body_grid(
    ui: &mut egui::Ui,
    state: &mut ScopeEditorState,
    data: &GroupRenderData,
    rows: &[MatrixRow],
    info: &CellInfoSource,
) {
    // Distinct timing categories in display order — the row axis for
    // shift-click rectangle selection. Deduped so the InputGain + Delay →
    // Preprocessing double-row collapses to one logical row.
    let ordered_cats: Vec<TimingCategory> = {
        let mut v: Vec<TimingCategory> = Vec::new();
        for row in rows {
            if let MatrixRow::Timing { cat } = row {
                if !v.contains(cat) {
                    v.push(*cat);
                }
            }
        }
        v
    };

    // Where each row and column landed on screen this frame, for mapping the
    // pointer to a cell during a drag-to-select.
    let mut geo = GridGeometry {
        rows: vec![None; rows.len()],
        cols: vec![None; data.channels.len()],
    };

    for (ri, row) in rows.iter().enumerate() {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            match row {
                MatrixRow::SectionHeader { section, paths, .. } => {
                    if state.edit_mode == ScopeEditMode::Scope {
                        // Scope mode: tristate toggle cells (existing behavior).
                        for (ci, ch) in data.channels.iter().enumerate() {
                            let mut any_available = false;
                            let mut all_on = true;
                            let mut any_on = false;
                            let mut all_recalled = true;
                            for path in paths {
                                if !cell_available(&data.available, ch, path) {
                                    continue;
                                }
                                any_available = true;
                                if state.is_cell_selected(ch, path) {
                                    any_on = true;
                                } else {
                                    all_on = false;
                                }
                                if !state.console_recall.is_console_recalled(ch, path) {
                                    all_recalled = false;
                                }
                            }
                            let cell_all = any_available && all_on;
                            let cell_any = any_on;
                            let cell_recalled = any_available && all_recalled;
                            let cell_dirty = data
                                .dirty
                                .get(ch)
                                .is_some_and(|set| paths.iter().any(|p| set.contains(p)));
                            // Check if this section+channel has any timing configured.
                            let has_timing =
                                TimingCategory::for_section(section).iter().any(|cat| {
                                    let t = state
                                        .channel_timings
                                        .get(&(ch.clone(), *cat))
                                        .cloned()
                                        .unwrap_or_default();
                                    t.pre_wait_secs != 0.0 || t.fade_time_secs != 0.0
                                });
                            let resp = matrix_cell_ex(
                                ui,
                                CELL_SIZE,
                                cell_all,
                                cell_any,
                                any_available,
                                cell_dirty || has_timing, // show timing indicator via earmark
                                cell_recalled,
                                "",
                                /* draggable */ true,
                            );
                            geo.note(ri, ci, resp.rect);
                            let resp = resp.on_hover_text(format!(
                                "{}\n{}",
                                channel_title(ch, &data.channel_names),
                                section_display_name(section),
                            ));
                            if resp.drag_started() && any_available {
                                // A section cell stands for its whole section:
                                // paint the range to the opposite of "all on".
                                start_grid_drag(state, data.group, (ri, ci), !cell_all);
                            } else if resp.clicked() && any_available {
                                state.toggle_section_column(paths, ch, &data.available);
                            }
                            ui.add_space(CELL_SPACING);
                        }
                    } else {
                        // PreWait / Fade mode: dimmed placeholder cells to keep
                        // column alignment with the timing rows.
                        for (ci, ch) in data.channels.iter().enumerate() {
                            let mut any_available = false;
                            let mut all_on = true;
                            let mut any_on = false;
                            for path in paths {
                                if !cell_available(&data.available, ch, path) {
                                    continue;
                                }
                                any_available = true;
                                if state.is_cell_selected(ch, path) {
                                    any_on = true;
                                } else {
                                    all_on = false;
                                }
                            }
                            let cell_all = any_available && all_on;
                            let cell_any = any_on;
                            let resp = matrix_cell(
                                ui, CELL_SIZE, cell_all, cell_any,
                                false, // not interactive in timing mode
                                false, "",
                            );
                            geo.note(ri, ci, resp.rect);
                            ui.add_space(CELL_SPACING);
                        }
                    }
                }
                MatrixRow::Timing { cat } => {
                    for (ci, ch) in data.channels.iter().enumerate() {
                        let key = (ch.clone(), *cat);
                        // Read value + selection BEFORE allocating the cell, so
                        // we don't hold a `&mut channel_timings` borrow across
                        // the selection reads / click handling below.
                        let cur = state.channel_timings.get(&key).cloned().unwrap_or_default();
                        let val = match state.edit_mode {
                            ScopeEditMode::PreWait => cur.pre_wait_secs,
                            ScopeEditMode::Fade => cur.fade_time_secs,
                            ScopeEditMode::Scope => unreachable!(),
                        };
                        let selected = state.is_timing_selected(ch, *cat);

                        let (rect, resp) =
                            ui.allocate_exact_size(CELL_SIZE, egui::Sense::click_and_drag());
                        geo.note(ri, ci, rect);
                        let mode = state.edit_mode;
                        let resp = resp.on_hover_ui(|ui| {
                            let what = match mode {
                                ScopeEditMode::Fade => format!("{} fade", cat.label()),
                                _ => format!("{} pre-wait", cat.label()),
                            };
                            ui.label(cell_tooltip(
                                &channel_title(ch, &data.channel_names),
                                &what,
                                info.stored_timing(ch, *cat, mode),
                                Some(fmt_secs(val)),
                            ));
                        });

                        // Background.
                        let bg = if val != 0.0 {
                            theme::SCOPE_ACTIVE
                        } else {
                            theme::SCOPE_INACTIVE
                        };
                        let bg = if resp.hovered() {
                            theme::lighten(bg, 25)
                        } else {
                            bg
                        };
                        ui.painter().rect_filled(rect, 3.0, bg);

                        // Selection highlight: accent-blue inner stroke painted
                        // over the fill, so the green/inactive/hover colours are
                        // untouched.
                        if selected {
                            ui.painter().rect_stroke(
                                rect,
                                3.0,
                                egui::Stroke::new(2.0, theme::ACCENT_BLUE),
                                egui::StrokeKind::Inside,
                            );
                        }

                        // Display value.
                        let text = format!("{:.1}", val);
                        let galley = ui.painter().layout_no_wrap(
                            text,
                            egui::FontId::proportional(8.0),
                            theme::TEXT_PRIMARY,
                        );
                        let text_pos = egui::pos2(
                            rect.center().x - galley.size().x / 2.0,
                            rect.center().y - galley.size().y / 2.0,
                        );
                        ui.painter().galley(text_pos, galley, theme::TEXT_PRIMARY);

                        // Interaction: dragging a SELECTED cell nudges the whole
                        // selection by the same relative delta; dragging from an
                        // unselected cell selects the rectangle it sweeps (added
                        // to the selection). To fine-tune one cell, select it,
                        // then drag. A plain click toggles selection,
                        // shift-click extends a rectangle from the anchor. Drag
                        // and click are mutually exclusive.
                        if resp.drag_started() && !selected {
                            start_grid_drag(state, data.group, (ri, ci), true);
                        } else if resp.dragged() && selected && state.grid_drag.is_none() {
                            let delta = resp.drag_delta().x * 0.05;
                            state.nudge_timing_selection(state.edit_mode, delta);
                        } else if resp.clicked() {
                            if ui.input(|i| i.modifiers.shift) {
                                state.select_timing_rect(ch, *cat, &data.channels, &ordered_cats);
                            } else {
                                state.toggle_timing_cell(ch, *cat);
                            }
                        }

                        ui.add_space(CELL_SPACING);
                    }
                }
                MatrixRow::Path { path } => {
                    for (ci, ch) in data.channels.iter().enumerate() {
                        let avail = cell_available(&data.available, ch, path);
                        let sel = state.is_cell_selected(ch, path);
                        let cell_dirty = data.dirty.get(ch).is_some_and(|s| s.contains(path));
                        // Hover bubble: channel, parameter, stored value and
                        // (when it differs) the live desk value. Built only
                        // while hovered.
                        let value_bubble = |ui: &mut egui::Ui, extra: Option<&str>| {
                            let addr = ParameterAddress {
                                channel: ch.clone(),
                                parameter: path.clone(),
                            };
                            let current = info.console.get(&addr).map(|v| fmt_param_value(path, v));
                            let mut text = cell_tooltip(
                                &channel_title(ch, &data.channel_names),
                                &path.label_with_config(&data.config),
                                info.stored_param(&addr),
                                current,
                            );
                            if let Some(extra) = extra {
                                text.push_str("\n\n");
                                text.push_str(extra);
                            }
                            ui.label(text);
                        };
                        if state.edit_mode == ScopeEditMode::Scope {
                            let conflict = state.console_recall.is_console_recalled(ch, path);
                            let resp = matrix_cell_ex(
                                ui, CELL_SIZE, sel, sel, avail, cell_dirty, conflict, "",
                                /* draggable */ true,
                            );
                            geo.note(ri, ci, resp.rect);
                            if resp.drag_started() && avail {
                                start_grid_drag(state, data.group, (ri, ci), !sel);
                            } else if resp.clicked() && avail {
                                state.toggle_cell(ch, path);
                            }
                            if !avail {
                                let _ = resp.on_hover_text(help(HelpKey::ScopeNoLiveParam));
                            } else {
                                let extra = conflict.then(|| help(HelpKey::ScopeConsoleConflict));
                                let _ = resp.on_hover_ui(|ui| value_bubble(ui, extra.as_deref()));
                            }
                        } else {
                            // In timing modes, path cells are dimmed/read-only.
                            let resp = matrix_cell(
                                ui, CELL_SIZE, sel, sel, false, // not available = greyed
                                false, "",
                            );
                            geo.note(ri, ci, resp.rect);
                            if avail {
                                let _ = resp.on_hover_ui(|ui| value_bubble(ui, None));
                            }
                        }
                        ui.add_space(CELL_SPACING);
                    }
                }
            }
        });
    }

    update_grid_drag(ui, state, data, rows, &geo);
}

/// Screen extent of each row (top, bottom) and column (left, right) of one
/// group's body grid, as drawn this frame.
struct GridGeometry {
    rows: Vec<Option<(f32, f32)>>,
    cols: Vec<Option<(f32, f32)>>,
}

impl GridGeometry {
    fn note(&mut self, row: usize, col: usize, rect: egui::Rect) {
        self.rows[row] = Some((rect.top(), rect.bottom()));
        self.cols[col] = Some((rect.left(), rect.right()));
    }

    /// The `(row, column)` under `pos`, or the nearest one when `pos` is in a
    /// gap or outside the grid, so a drag past the edge holds the edge cell.
    fn cell_at(&self, pos: egui::Pos2) -> Option<(usize, usize)> {
        Some((
            nearest_band(&self.rows, pos.y)?,
            nearest_band(&self.cols, pos.x)?,
        ))
    }
}

/// Index of the band (`(lo, hi)` extent) closest to `v`; a band containing
/// `v` is at distance 0.
fn nearest_band(bands: &[Option<(f32, f32)>], v: f32) -> Option<usize> {
    bands
        .iter()
        .enumerate()
        .filter_map(|(i, b)| b.map(|(lo, hi)| (i, (lo - v).max(v - hi).max(0.0))))
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(i, _)| i)
}

/// Begin a drag-to-select range at `start`, remembering the selection it
/// starts from so the range can be re-applied (or undone with Esc).
fn start_grid_drag(
    state: &mut ScopeEditorState,
    group: ChannelGroup,
    start: (usize, usize),
    target: bool,
) {
    state.grid_drag = Some(GridDrag {
        group,
        mode: state.edit_mode,
        start,
        last: None,
        target,
        base_paths: state.channel_paths.clone(),
        base_timing: state.timing_selection.clone(),
    });
}

/// Drive a drag-to-select range on this group's grid: map the pointer to a
/// cell, re-apply the rectangle from the drag's start whenever that cell
/// changes, finish on release, and restore the starting selection on Esc.
fn update_grid_drag(
    ui: &egui::Ui,
    state: &mut ScopeEditorState,
    data: &GroupRenderData,
    rows: &[MatrixRow],
    geo: &GridGeometry,
) {
    let Some((group, mode, start, last)) = state
        .grid_drag
        .as_ref()
        .map(|d| (d.group, d.mode, d.start, d.last))
    else {
        return;
    };
    if group != data.group {
        return;
    }
    if mode != state.edit_mode {
        state.grid_drag = None;
        return;
    }
    if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
        if let Some(drag) = state.grid_drag.take() {
            state.channel_paths = drag.base_paths;
            state.timing_selection = drag.base_timing;
        }
        return;
    }
    let cell = ui
        .input(|i| i.pointer.latest_pos())
        .and_then(|pos| geo.cell_at(pos));
    if let Some(cell) = cell {
        if last != Some(cell) {
            apply_grid_range(state, data, rows, start, cell);
            if let Some(drag) = &mut state.grid_drag {
                drag.last = Some(cell);
            }
        }
    }
    if !ui.input(|i| i.pointer.primary_down()) {
        state.grid_drag = None;
    } else {
        ui.ctx().request_repaint();
    }
}

/// Re-apply the rectangle between `a` and `b` (inclusive `(row, column)`
/// corners) on top of the selection the drag started from.
///
/// Scope mode paints every available cell in the range to the drag's target
/// state; a section-header row in the range stands for its whole section, as
/// a click on that cell does. Timing modes add the range's timing cells to
/// the selection; other rows in the range are skipped.
fn apply_grid_range(
    state: &mut ScopeEditorState,
    data: &GroupRenderData,
    rows: &[MatrixRow],
    a: (usize, usize),
    b: (usize, usize),
) {
    let Some(drag) = &state.grid_drag else {
        return;
    };
    let target = drag.target;
    let mode = drag.mode;
    state.channel_paths = drag.base_paths.clone();
    state.timing_selection = drag.base_timing.clone();

    let last_row = rows.len().saturating_sub(1);
    let last_col = data.channels.len().saturating_sub(1);
    let (r0, r1) = (a.0.min(b.0).min(last_row), a.0.max(b.0).min(last_row));
    let (c0, c1) = (a.1.min(b.1).min(last_col), a.1.max(b.1).min(last_col));
    if rows.is_empty() || data.channels.is_empty() {
        return;
    }
    for row in &rows[r0..=r1] {
        for ch in &data.channels[c0..=c1] {
            match (row, mode) {
                (MatrixRow::Path { path }, ScopeEditMode::Scope) => {
                    if cell_available(&data.available, ch, path) {
                        state.set_cell(ch, path, target);
                    }
                }
                (MatrixRow::SectionHeader { paths, .. }, ScopeEditMode::Scope) => {
                    for path in paths {
                        if cell_available(&data.available, ch, path) {
                            state.set_cell(ch, path, target);
                        }
                    }
                }
                (MatrixRow::Timing { cat }, ScopeEditMode::PreWait | ScopeEditMode::Fade) => {
                    state.timing_selection.insert((ch.clone(), *cat));
                }
                _ => {}
            }
        }
    }
    // Shift-click then extends from where the drag began.
    if mode != ScopeEditMode::Scope {
        if let (MatrixRow::Timing { cat }, Some(ch)) =
            (&rows[a.0.min(last_row)], data.channels.get(a.1))
        {
            state.timing_anchor = Some((ch.clone(), *cat));
        }
    }
}

/// Friendly section name shown in the section header row.
fn section_display_name(s: &ParameterSection) -> String {
    match s {
        ParameterSection::Name => "Identity".into(),
        ParameterSection::FaderMutePan => "Fader / Mute / Pan".into(),
        ParameterSection::InputGain => "Input".into(),
        ParameterSection::Trim => "Trim".into(),
        ParameterSection::Polarity => "Polarity".into(),
        ParameterSection::BalanceWidth => "Balance / Width".into(),
        ParameterSection::Delay => "Delay".into(),
        ParameterSection::Digitube => "DiGiTube".into(),
        ParameterSection::Eq => "EQ".into(),
        ParameterSection::Dyn1 => "Dynamics 1".into(),
        ParameterSection::Dyn2 => "Dynamics 2".into(),
        ParameterSection::Sends => "Aux Sends".into(),
        ParameterSection::GroupRouting => "Group Routing".into(),
        ParameterSection::Inserts => "Inserts".into(),
        ParameterSection::CgMembership => "CG Membership".into(),
        ParameterSection::GraphicEq => "Graphic EQ".into(),
        ParameterSection::MatrixSends => "Matrix Sends".into(),
    }
}

/// Compact channel column-header text. Shows just the index ("1", "2"…).
fn channel_short_label(ch: &ChannelId) -> String {
    match ch {
        ChannelId::Input(n)
        | ChannelId::Aux(n)
        | ChannelId::Group(n)
        | ChannelId::Matrix(n)
        | ChannelId::ControlGroup(n)
        | ChannelId::GraphicEq(n)
        | ChannelId::MatrixInput(n) => n.to_string(),
        // The one master has no number worth showing.
        ChannelId::Master(1) => "M".into(),
        ChannelId::Master(n) => format!("M{n}"),
    }
}

// ── Cell rendering primitives ──────────────────────────────────────

#[derive(Debug, PartialEq, Eq)]
enum SectionHeaderClick {
    None,
    Triangle,
    Label,
}

/// Render a section header row's leading triangle + label as one combined
/// horizontal item. Returns which sub-area was clicked, if any.
fn section_header_row(
    ui: &mut egui::Ui,
    triangle: &str,
    label: &str,
    all_selected: bool,
    any_selected: bool,
) -> SectionHeaderClick {
    let mut click = SectionHeaderClick::None;

    let total_width = ROW_LABEL_WIDTH;
    let triangle_width: f32 = 16.0;
    let label_width = total_width - triangle_width;

    // Triangle area
    let (tri_rect, tri_resp) = ui.allocate_exact_size(
        egui::Vec2::new(triangle_width, CELL_SIZE.y),
        egui::Sense::click(),
    );
    let tri_galley = ui.painter().layout_no_wrap(
        triangle.to_string(),
        egui::FontId::proportional(theme::FONT_SIZE_BODY),
        theme::label_color(),
    );
    let tri_pos = egui::pos2(
        tri_rect.left() + 2.0,
        tri_rect.center().y - tri_galley.size().y / 2.0,
    );
    ui.painter()
        .galley(tri_pos, tri_galley, theme::label_color());
    if tri_resp.clicked() {
        click = SectionHeaderClick::Triangle;
    }

    // Label area (clickable bulk-toggle target).
    let (label_rect, label_resp) = ui.allocate_exact_size(
        egui::Vec2::new(label_width, CELL_SIZE.y),
        egui::Sense::click(),
    );

    // Background tint based on tristate selection.
    let bg = if all_selected {
        theme::SCOPE_ACTIVE
    } else if any_selected {
        theme::SCOPE_PARTIAL
    } else {
        theme::bg_elevated()
    };
    let bg = if label_resp.hovered() {
        theme::lighten(bg, 25)
    } else {
        bg
    };
    ui.painter().rect_filled(label_rect, 3.0, bg);

    let text_color = if all_selected || any_selected {
        theme::TEXT_PRIMARY
    } else {
        theme::label_weak()
    };
    let label_galley = ui.painter().layout_no_wrap(
        label.to_string(),
        egui::FontId::proportional(theme::FONT_SIZE_BADGE),
        text_color,
    );
    let label_pos = egui::pos2(
        label_rect.left() + 6.0,
        label_rect.center().y - label_galley.size().y / 2.0,
    );
    ui.painter().galley(label_pos, label_galley, text_color);

    if label_resp.clicked() {
        click = SectionHeaderClick::Label;
    }

    click
}

/// Render a single ParameterPath row label as a clickable bulk-toggle target.
fn path_row_label(
    ui: &mut egui::Ui,
    label: &str,
    all_selected: bool,
    any_selected: bool,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(
        egui::Vec2::new(ROW_LABEL_WIDTH, CELL_SIZE.y),
        egui::Sense::click(),
    );
    let bg = if all_selected {
        theme::SCOPE_ACTIVE
    } else if any_selected {
        theme::SCOPE_PARTIAL
    } else {
        theme::bg_panel()
    };
    let bg = if response.hovered() {
        theme::lighten(bg, 25)
    } else {
        bg
    };
    ui.painter().rect_filled(rect, 3.0, bg);

    let text_color = if all_selected || any_selected {
        theme::TEXT_PRIMARY
    } else {
        theme::label_weak()
    };
    let galley = ui.painter().layout_no_wrap(
        label.to_string(),
        egui::FontId::proportional(11.0),
        text_color,
    );
    let pos = egui::pos2(rect.left() + 16.0, rect.center().y - galley.size().y / 2.0);
    ui.painter().galley(pos, galley, text_color);
    response
}

/// Render a single matrix cell. Available cells respond to clicks; unavailable
/// cells render dim and ignore interaction.
fn matrix_cell(
    ui: &mut egui::Ui,
    size: egui::Vec2,
    all_selected: bool,
    any_selected: bool,
    available: bool,
    dirty: bool,
    label: &str,
) -> egui::Response {
    matrix_cell_ex(
        ui,
        size,
        all_selected,
        any_selected,
        available,
        dirty,
        false,
        label,
        false,
    )
}

/// [`matrix_cell`] with the console-recall `conflict` tint, and `draggable`
/// for body cells that start a drag-to-select range (they sense drags as
/// well as clicks; egui tells the two apart by how far the pointer moves).
#[allow(clippy::too_many_arguments)]
fn matrix_cell_ex(
    ui: &mut egui::Ui,
    size: egui::Vec2,
    all_selected: bool,
    any_selected: bool,
    available: bool,
    dirty: bool,
    conflict: bool,
    label: &str,
    draggable: bool,
) -> egui::Response {
    let sense = if !available {
        egui::Sense::hover()
    } else if draggable {
        egui::Sense::click_and_drag()
    } else {
        egui::Sense::click()
    };
    let (rect, response) = ui.allocate_exact_size(size, sense);

    let scope_conflict = egui::Color32::from_rgb(50, 100, 200); // blue
    let base = if !available {
        theme::SCOPE_UNAVAILABLE
    } else if all_selected && conflict {
        scope_conflict
    } else if all_selected {
        theme::SCOPE_ACTIVE
    } else if any_selected {
        theme::SCOPE_PARTIAL
    } else if conflict {
        theme::SCOPE_INACTIVE_RECALLED
    } else {
        theme::SCOPE_INACTIVE
    };
    let fill = if available && response.hovered() {
        theme::lighten(base, 25)
    } else {
        base
    };
    ui.painter().rect_filled(rect, 3.0, fill);

    if !available {
        // Outline-only treatment for unavailable cells.
        ui.painter().rect_stroke(
            rect,
            3.0,
            egui::Stroke::new(1.0, theme::TEXT_DISABLED),
            egui::StrokeKind::Inside,
        );
    }

    if !label.is_empty() {
        let color = if !available {
            theme::TEXT_DISABLED
        } else if all_selected || any_selected {
            theme::TEXT_PRIMARY
        } else {
            theme::TEXT_SECONDARY
        };
        let galley =
            ui.painter()
                .layout_no_wrap(label.to_string(), egui::FontId::proportional(9.0), color);
        let pos = rect.center() - galley.size() / 2.0;
        ui.painter().galley(pos, galley, color);
    }

    // Phase C: golden earmark in the top-right corner when dirty.
    // Triangle ~35% of the cell width — visible without obscuring the label.
    if dirty {
        let earmark_size = (size.x.min(size.y) * 0.35).max(4.0);
        let cx = rect.right() - 1.0;
        let cy = rect.top() + 1.0;
        let points = vec![
            egui::pos2(cx - earmark_size, cy),
            egui::pos2(cx, cy),
            egui::pos2(cx, cy + earmark_size),
        ];
        ui.painter().add(egui::Shape::convex_polygon(
            points,
            theme::SCOPE_DIRTY,
            egui::Stroke::NONE,
        ));
    }

    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cell_tooltip_hides_current_when_unchanged() {
        let t = cell_tooltip(
            "Input 1 — Kick",
            "Fader",
            Stored::Value("-5.0dB".into()),
            Some("-5.0dB".into()),
        );
        assert_eq!(t, "Input 1 — Kick\nFader\nStored: -5.0dB");
    }

    #[test]
    fn cell_tooltip_shows_current_when_changed() {
        let t = cell_tooltip(
            "Input 1",
            "Fader",
            Stored::Value("-5.0dB".into()),
            Some("-3.0dB".into()),
        );
        assert_eq!(t, "Input 1\nFader\nStored: -5.0dB\nCurrent: -3.0dB");
    }

    #[test]
    fn cell_tooltip_without_stored_value() {
        let t = cell_tooltip("Input 1", "Mute", Stored::Missing, Some("on".into()));
        assert_eq!(t, "Input 1\nMute\nStored: — (not in snapshot)\nCurrent: on");

        let t = cell_tooltip("Input 1", "Mute", Stored::NoSnapshot, Some("on".into()));
        assert_eq!(t, "Input 1\nMute\nCurrent: on\n(no snapshot selected)");

        let t = cell_tooltip("Input 1", "Mute", Stored::Value("off".into()), None);
        assert_eq!(
            t,
            "Input 1\nMute\nStored: off\nCurrent: — (no value from the desk)"
        );
    }

    #[test]
    fn channel_title_uses_desk_name_when_present() {
        let mut names = HashMap::new();
        names.insert(ChannelId::Input(3), "Snare".to_string());
        names.insert(ChannelId::Input(4), "  ".to_string());
        assert_eq!(
            channel_title(&ChannelId::Input(3), &names),
            "Input 3 — Snare"
        );
        assert_eq!(channel_title(&ChannelId::Input(4), &names), "Input 4");
        assert_eq!(channel_title(&ChannelId::Aux(1), &names), "Aux 1");
    }

    #[test]
    fn fmt_param_value_reads_like_the_desk() {
        assert_eq!(
            fmt_param_value(&ParameterPath::Mute, &ParameterValue::Bool(true)),
            "on"
        );
        assert_eq!(
            fmt_param_value(&ParameterPath::Pan, &ParameterValue::Float(0.0)),
            "C"
        );
        assert_eq!(
            fmt_param_value(&ParameterPath::Fader, &ParameterValue::Float(-150.0)),
            "-inf"
        );
    }

    fn render_data(group: ChannelGroup) -> GroupRenderData {
        GroupRenderData {
            group,
            channels: vec![],
            paths: vec![],
            available: HashMap::new(),
            channel_names: HashMap::new(),
            config: ConsoleConfig::default(),
            dirty: HashMap::new(),
        }
    }

    #[test]
    fn scope_mode_emits_path_rows_only_for_expanded_sections() {
        let mut state = ScopeEditorState::default(); // edit_mode = Scope → no timing rows
        let group = ChannelGroup::Inputs;
        state
            .expanded_sections
            .insert((group, ParameterSection::Eq));

        let pbs = vec![
            (
                ParameterSection::FaderMutePan,
                vec![ParameterPath::Fader, ParameterPath::Mute],
            ),
            (
                ParameterSection::Eq,
                vec![ParameterPath::EqBandGain(1), ParameterPath::EqBandGain(2)],
            ),
        ];

        let rows = build_matrix_rows(&state, &render_data(group), &pbs);

        // Two section headers; only the expanded Eq section contributes path rows.
        assert_eq!(rows.len(), 4);
        assert!(matches!(
            rows[0],
            MatrixRow::SectionHeader {
                expanded: false,
                ..
            }
        ));
        assert!(matches!(
            rows[1],
            MatrixRow::SectionHeader { expanded: true, .. }
        ));
        assert!(matches!(rows[2], MatrixRow::Path { .. }));
        assert!(matches!(rows[3], MatrixRow::Path { .. }));
    }

    #[test]
    fn timing_mode_inserts_timing_rows_after_each_section_header() {
        let mut state = ScopeEditorState::default();
        state.edit_mode = ScopeEditMode::PreWait;
        let group = ChannelGroup::Inputs;

        // FaderMutePan has two timing categories (Fader, Mute); section not
        // expanded, so no path rows follow.
        let pbs = vec![(
            ParameterSection::FaderMutePan,
            vec![ParameterPath::Fader, ParameterPath::Mute],
        )];

        let rows = build_matrix_rows(&state, &render_data(group), &pbs);

        assert_eq!(rows.len(), 3); // header + 2 timing rows
        assert!(matches!(rows[0], MatrixRow::SectionHeader { .. }));
        assert!(
            rows[1..]
                .iter()
                .all(|r| matches!(r, MatrixRow::Timing { .. }))
        );
    }

    #[test]
    fn fade_mode_skips_fadeless_timing_categories() {
        let mut state = ScopeEditorState::default();
        state.edit_mode = ScopeEditMode::Fade;
        let group = ChannelGroup::Inputs;

        let pbs = vec![(
            ParameterSection::FaderMutePan,
            vec![ParameterPath::Fader, ParameterPath::Mute],
        )];

        let rows = build_matrix_rows(&state, &render_data(group), &pbs);

        // Mute has no fade, so only the Fader timing row survives in Fade mode.
        let timing_rows = rows
            .iter()
            .filter(|r| matches!(r, MatrixRow::Timing { .. }))
            .count();
        assert_eq!(timing_rows, 1);
    }

    // ── Drag-to-select ranges ──

    /// Two inputs, Fader + Mute available on both, Eq gain only on input 1;
    /// the Fader/Mute section expanded so its path rows show.
    fn drag_fixture(mode: ScopeEditMode) -> (ScopeEditorState, GroupRenderData, Vec<MatrixRow>) {
        let mut state = ScopeEditorState::default();
        state.edit_mode = mode;
        let group = ChannelGroup::Inputs;
        state
            .expanded_sections
            .insert((group, ParameterSection::FaderMutePan));
        let (i1, i2) = (ChannelId::Input(1), ChannelId::Input(2));
        let mut data = render_data(group);
        data.channels = vec![i1.clone(), i2.clone()];
        data.paths = vec![
            ParameterPath::Fader,
            ParameterPath::Mute,
            ParameterPath::EqBandGain(1),
        ];
        data.available.insert(
            i1,
            HashSet::from([
                ParameterPath::Fader,
                ParameterPath::Mute,
                ParameterPath::EqBandGain(1),
            ]),
        );
        data.available.insert(
            i2,
            HashSet::from([ParameterPath::Fader, ParameterPath::Mute]),
        );
        let pbs = group_paths_by_section(&data.paths);
        let rows = build_matrix_rows(&state, &data, &pbs);
        (state, data, rows)
    }

    fn row_of(rows: &[MatrixRow], want: &ParameterPath) -> usize {
        rows.iter()
            .position(|r| matches!(r, MatrixRow::Path { path } if path == want))
            .expect("path row")
    }

    #[test]
    fn scope_drag_paints_the_range_and_follows_the_pointer_back() {
        let (mut state, data, rows) = drag_fixture(ScopeEditMode::Scope);
        let fader = row_of(&rows, &ParameterPath::Fader);
        let mute = row_of(&rows, &ParameterPath::Mute);
        let (i1, i2) = (ChannelId::Input(1), ChannelId::Input(2));

        start_grid_drag(&mut state, data.group, (fader, 0), true);
        apply_grid_range(&mut state, &data, &rows, (fader, 0), (mute, 1));
        for ch in [&i1, &i2] {
            assert!(state.is_cell_selected(ch, &ParameterPath::Fader));
            assert!(state.is_cell_selected(ch, &ParameterPath::Mute));
        }

        // Pointer comes back to the start cell: the range shrinks with it.
        apply_grid_range(&mut state, &data, &rows, (fader, 0), (fader, 0));
        assert!(state.is_cell_selected(&i1, &ParameterPath::Fader));
        assert!(!state.is_cell_selected(&i1, &ParameterPath::Mute));
        assert!(!state.is_cell_selected(&i2, &ParameterPath::Fader));
    }

    #[test]
    fn scope_drag_can_clear_and_skips_unavailable_cells() {
        let (mut state, data, rows) = drag_fixture(ScopeEditMode::Scope);
        let (i1, i2) = (ChannelId::Input(1), ChannelId::Input(2));
        state.set_cell(&i1, &ParameterPath::Fader, true);
        state.set_cell(&i2, &ParameterPath::Fader, true);

        // Clearing drag over the whole grid: everything goes off.
        let last = rows.len() - 1;
        start_grid_drag(&mut state, data.group, (0, 0), false);
        apply_grid_range(&mut state, &data, &rows, (0, 0), (last, 1));
        assert_eq!(state.selection_count(), 0);
        assert!(state.channel_paths.is_empty(), "empty entries cleaned up");

        // Ticking drag over the whole grid: input 2 never gets the Eq gain it
        // doesn't have.
        start_grid_drag(&mut state, data.group, (0, 0), true);
        apply_grid_range(&mut state, &data, &rows, (0, 0), (last, 1));
        assert!(state.is_cell_selected(&i1, &ParameterPath::EqBandGain(1)));
        assert!(!state.is_cell_selected(&i2, &ParameterPath::EqBandGain(1)));
    }

    #[test]
    fn scope_drag_over_a_section_header_covers_the_whole_section() {
        let (mut state, data, rows) = drag_fixture(ScopeEditMode::Scope);
        // The Eq section is collapsed: only its header row is in the grid.
        let eq_header = rows
            .iter()
            .position(|r| {
                matches!(r, MatrixRow::SectionHeader { section, .. }
                    if *section == ParameterSection::Eq)
            })
            .expect("eq header");
        start_grid_drag(&mut state, data.group, (eq_header, 0), true);
        apply_grid_range(&mut state, &data, &rows, (eq_header, 0), (eq_header, 0));
        assert!(state.is_cell_selected(&ChannelId::Input(1), &ParameterPath::EqBandGain(1)));
        assert_eq!(state.selection_count(), 1);
    }

    #[test]
    fn timing_drag_adds_the_range_to_the_selection() {
        let (mut state, data, rows) = drag_fixture(ScopeEditMode::Fade);
        let timing: Vec<(usize, TimingCategory)> = rows
            .iter()
            .enumerate()
            .filter_map(|(i, r)| match r {
                MatrixRow::Timing { cat } => Some((i, *cat)),
                _ => None,
            })
            .collect();
        assert!(timing.len() >= 2, "fixture needs two timing rows");
        let (r_a, cat_a) = timing[0];
        let (r_b, cat_b) = timing[1];
        let (i1, i2) = (ChannelId::Input(1), ChannelId::Input(2));

        // An earlier selection elsewhere survives the drag.
        let (r_c, cat_c) = *timing.last().unwrap();
        state.toggle_timing_cell(&i2, cat_c);

        start_grid_drag(&mut state, data.group, (r_a, 0), true);
        apply_grid_range(&mut state, &data, &rows, (r_a, 0), (r_b, 1));
        for ch in [&i1, &i2] {
            assert!(state.is_timing_selected(ch, cat_a));
            assert!(state.is_timing_selected(ch, cat_b));
        }
        assert!(
            state.is_timing_selected(&i2, cat_c),
            "base selection kept (row {r_c})"
        );
        // Only timing cells are selected; scope membership is untouched.
        assert_eq!(state.selection_count(), 0);
        // Shift-click extends from where the drag began.
        assert_eq!(state.timing_anchor, Some((i1.clone(), cat_a)));

        // Shrinking back drops the cells that left the range.
        apply_grid_range(&mut state, &data, &rows, (r_a, 0), (r_a, 0));
        assert!(state.is_timing_selected(&i1, cat_a));
        assert!(!state.is_timing_selected(&i2, cat_a));
        assert!(!state.is_timing_selected(&i1, cat_b));
    }

    #[test]
    fn nearest_band_picks_the_containing_or_closest_band() {
        let bands = [Some((0.0, 10.0)), None, Some((20.0, 30.0))];
        assert_eq!(nearest_band(&bands, 5.0), Some(0));
        assert_eq!(nearest_band(&bands, 25.0), Some(2));
        assert_eq!(
            nearest_band(&bands, 16.0),
            Some(2),
            "gap: closer to the 2nd"
        );
        assert_eq!(nearest_band(&bands, -50.0), Some(0), "before the grid");
        assert_eq!(nearest_band(&bands, 500.0), Some(2), "past the grid");
        assert_eq!(nearest_band(&[None, None], 5.0), None);
    }
}
