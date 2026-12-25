//! Selection / filter / lifecycle state for the scope editor.
//!
//! Pure logic — no `egui` dependency. Unit-testable in isolation. The matrix
//! rendering layer lives in [`super::channel_grid`] and reads / mutates this
//! state through public methods.

use std::collections::{HashMap, HashSet};

use uuid::Uuid;

use crate::model::channel::ChannelId;
use crate::model::config::ConsoleConfig;
use crate::model::parameter::{
    ParameterAddress, ParameterPath, ParameterSection, ParameterValue, TimingCategory,
    parse_finite_f32,
};
use crate::model::parameter_safe::ParameterSafe;
use crate::model::recall_scope::ConsoleRecallConfig;
use crate::model::snapshot::{CategoryTiming, ChannelScope, ScopeTemplate, SnapshotCellEdit};
use crate::model::value_text::{ValueKind, edit_text, parse_value_text};
use crate::ui::recall_scope_popup::RecallScopePopupState;

// ── Channel-type group enum ─────────────────────────────────────────

/// Top-level channel-type grouping for the scope editor matrix layout.
/// Each group has its own matrix in the scope window with its own column count.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChannelGroup {
    Inputs,
    Aux,
    Groups,
    Master,
    Matrix,
    ControlGroups,
    GraphicEq,
    MatrixInputs,
}

impl ChannelGroup {
    pub fn label(&self) -> &'static str {
        match self {
            ChannelGroup::Inputs => "Inputs",
            ChannelGroup::Aux => "Aux",
            ChannelGroup::Groups => "Groups",
            ChannelGroup::Master => "Master",
            ChannelGroup::Matrix => "Matrix",
            ChannelGroup::ControlGroups => "Control Groups",
            ChannelGroup::GraphicEq => "Graphic EQ",
            ChannelGroup::MatrixInputs => "Matrix Inputs",
        }
    }

    /// All channel groups in display order.
    pub fn all() -> &'static [ChannelGroup] {
        &[
            ChannelGroup::Inputs,
            ChannelGroup::Aux,
            ChannelGroup::Groups,
            ChannelGroup::Master,
            ChannelGroup::Matrix,
            ChannelGroup::ControlGroups,
            ChannelGroup::GraphicEq,
            ChannelGroup::MatrixInputs,
        ]
    }

    /// Generate every channel ID in this group given the live console config.
    pub fn channels_from(&self, config: &ConsoleConfig) -> Vec<ChannelId> {
        match self {
            ChannelGroup::Inputs => (1..=config.input_channel_count)
                .map(ChannelId::Input)
                .collect(),
            ChannelGroup::Aux => (1..=config.aux_output_count).map(ChannelId::Aux).collect(),
            ChannelGroup::Groups => (1..=config.group_output_count)
                .map(ChannelId::Group)
                .collect(),
            ChannelGroup::Master => (1..=config.addressable_master_count())
                .map(ChannelId::Master)
                .collect(),
            ChannelGroup::Matrix => (1..=config.matrix_output_count)
                .map(ChannelId::Matrix)
                .collect(),
            ChannelGroup::ControlGroups => (1..=config.control_group_count)
                .map(ChannelId::ControlGroup)
                .collect(),
            ChannelGroup::GraphicEq => (1..=config.graphic_eq_count)
                .map(ChannelId::GraphicEq)
                .collect(),
            ChannelGroup::MatrixInputs => (1..=config.matrix_input_count)
                .map(ChannelId::MatrixInput)
                .collect(),
        }
    }

    /// Representative channel for the group, used by `ParameterPath::applicable_to`
    /// to derive the row catalogue. The actual row count is the same for any
    /// channel within the group.
    pub fn representative_channel(&self) -> ChannelId {
        match self {
            ChannelGroup::Inputs => ChannelId::Input(1),
            ChannelGroup::Aux => ChannelId::Aux(1),
            ChannelGroup::Groups => ChannelId::Group(1),
            ChannelGroup::Master => ChannelId::Master(1),
            ChannelGroup::Matrix => ChannelId::Matrix(1),
            ChannelGroup::ControlGroups => ChannelId::ControlGroup(1),
            ChannelGroup::GraphicEq => ChannelId::GraphicEq(1),
            ChannelGroup::MatrixInputs => ChannelId::MatrixInput(1),
        }
    }
}

// ── ScopeEditorState ────────────────────────────────────────────────

/// Which aspect of the scope the editor is currently editing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ScopeEditMode {
    /// Edit which parameters are in/out of scope (default, current behavior).
    #[default]
    Scope,
    /// Edit per-category pre-wait times (section-level DragValue inputs).
    PreWait,
    /// Edit per-category fade times (section-level DragValue inputs).
    Fade,
    /// Edit the show's safe: the parameters no recall sends, whatever the
    /// scope. Same grid and bulk toggles as `Scope`, on a separate matrix
    /// that belongs to the show, not to the working scope.
    Safe,
}

impl ScopeEditMode {
    /// True for the two modes that edit a time per (channel, category) cell.
    /// `Scope` and `Safe` edit an on/off cell per (channel, parameter).
    pub fn is_timing(self) -> bool {
        matches!(self, ScopeEditMode::PreWait | ScopeEditMode::Fade)
    }
}

/// Per-frame snapshot of the scope being edited, plus window state.
pub struct ScopeEditorState {
    /// Per-channel selected paths. The source of truth for the editor.
    pub channel_paths: HashMap<ChannelId, HashSet<ParameterPath>>,
    /// Per-channel per-category timing. Edited in PreWait/Fade modes.
    pub channel_timings: HashMap<(ChannelId, TimingCategory), CategoryTiming>,
    /// Timing-cell selection (PreWait/Fade modes). Scoped to the CURRENT
    /// `edit_mode` — cleared on mode change and window open/close, so a
    /// selection never leaks between pre-wait and fade. Mode is intentionally
    /// NOT part of the key; `apply_timing_value_to_selection` picks the field.
    pub timing_selection: HashSet<(ChannelId, TimingCategory)>,
    /// Anchor for shift-click rectangle selection: the last plainly-clicked
    /// cell. `None` until the first click of the current selection session.
    pub timing_anchor: Option<(ChannelId, TimingCategory)>,
    /// Draft text for the numeric entry box (seconds). Synced to the
    /// first-selected cell's value when the box is not being edited.
    pub timing_value_draft: String,
    /// True once the operator has typed into the numeric box since it was
    /// last synced/applied — only an edited draft is committed on blur, so
    /// merely clicking into the box and out never rewrites the selection.
    pub timing_draft_edited: bool,
    /// Which aspect of the scope is being edited.
    pub edit_mode: ScopeEditMode,
    /// Which channel-type groups are expanded in the window.
    /// Default: all collapsed.
    pub expanded_groups: HashSet<ChannelGroup>,
    /// Which (group, parameter-section) pairs are expanded inside an open group.
    /// Default: empty (all collapsed).
    pub expanded_sections: HashSet<(ChannelGroup, ParameterSection)>,
    /// Window open state, controlled by snapshots tab.
    pub window_open: bool,
    /// Snapshot of `channel_paths` taken at window-open time. Used by Cancel
    /// to roll back. None when the window is closed.
    backup: Option<HashMap<ChannelId, HashSet<ParameterPath>>>,
    /// Backup of timings for Cancel.
    timing_backup: Option<HashMap<(ChannelId, TimingCategory), CategoryTiming>>,
    /// The snapshot whose timings were last loaded into the working scope or
    /// stored from it, with its backup.
    timings_of: Option<TimingsOf>,
    timings_of_backup: Option<Option<TimingsOf>>,
    /// The snapshot the last "In scope" choice was staged for.
    staged_on: Option<Uuid>,
    /// Phase C: when true, the scope editor automatically replaces its
    /// selections with the dirty tracker's contents on every change.
    pub auto_preselect_modified: bool,
    /// Phase C: cached generation of the dirty tracker, so the editor knows
    /// when the dirty set has changed and it should refresh.
    pub last_dirty_generation: u64,
    /// When true, the modified-parameter auto-selection (`apply_dirty_set` /
    /// `merge_dirty_set`) skips params the console's own recall restores
    /// (`console_recall.is_console_recalled`). Mirrored every frame from the
    /// Advanced Settings preference by the app.
    pub exclude_console_recalled: bool,
    /// Console recall scope & safe config (visual reference).
    pub console_recall: ConsoleRecallConfig,
    /// Popup state for the recall scope/safe editor.
    pub recall_popup: RecallScopePopupState,
    /// In-window template controls — `(select)` placeholder when None.
    /// Cleared on `open(...)`.
    pub selected_template_id: Option<Uuid>,
    /// In-window "Save as" name buffer. Cleared on `open(...)` and after
    /// a successful Save.
    pub template_name_buf: String,
    /// Per-group last-frame body scroll offset (x, y), fed forward to the
    /// frozen header strip (x) and label column (y) so they track the body.
    /// A plain tuple keeps this module egui-free. Keyed by channel group.
    pub matrix_scroll_offset: HashMap<ChannelGroup, (f32, f32)>,
    /// A drag-to-select range in progress on one group's grid, if any.
    pub grid_drag: Option<GridDrag>,
    /// The show's safe: parameters no recall sends, plus its on/off switch.
    /// Edited in `Safe` mode. Not part of the working scope: templates,
    /// captures and "Save scope to snapshot" never see it. Private so every
    /// change goes through a method that bumps `safe_rev`.
    safe: ParameterSafe,
    /// The safe matrix as it was when the window opened, for Cancel. The
    /// on/off switch is not backed up: closing the window never flips it.
    safe_backup: Option<HashMap<ChannelId, HashSet<ParameterPath>>>,
    /// Bumped on every change to `safe`, so the app knows when to hand the
    /// recall engine a new copy.
    safe_rev: u64,
    /// The working scope as the window opened with it (after seeding), with
    /// empty entries dropped: what "changed since open" is measured against.
    open_paths: HashMap<ChannelId, HashSet<ParameterPath>>,
    /// The timings as the window opened with them, 0/0 entries dropped.
    open_timings: HashMap<(ChannelId, TimingCategory), CategoryTiming>,
    /// True while the "discard / save and close / stay" confirmation is up.
    pub close_prompt: bool,
    /// The right-click editor, when it is open on a cell.
    pub cell_editor: Option<CellEditor>,
    editor_serial: u64,
    /// Snapshot cell edits made with the editor, waiting for OK. Kept per
    /// snapshot id: the selected snapshot can change under an open window
    /// ("Select recalled" follows a cue GO), and each edit still belongs to
    /// the snapshot it was made on.
    staged: HashMap<Uuid, StagedCells>,
    live_sends: usize,
    /// The working scope and timings handed over by "Save scope to
    /// snapshot", until the write reports back (`finish_scope_save`).
    pending_scope_save: Option<SavedScope>,
}

/// A working scope and its timings, as handed over for saving.
type SavedScope = (
    HashMap<ChannelId, HashSet<ParameterPath>>,
    HashMap<(ChannelId, TimingCategory), CategoryTiming>,
);

/// A drag-to-select range in progress on one group's grid. Rows index the
/// group's display row list (section headers, timing rows and path rows, in
/// order), columns its channel list. The selection the drag started from is
/// kept so every frame re-applies the rectangle from scratch: the range
/// shrinks as well as grows while the pointer moves, and Esc restores it.
pub struct GridDrag {
    pub group: ChannelGroup,
    pub mode: ScopeEditMode,
    /// `(row, column)` of the cell the drag started on.
    pub start: (usize, usize),
    /// `(row, column)` the rectangle was last applied to; `None` until the
    /// first application.
    pub last: Option<(usize, usize)>,
    /// Scope mode: the state the range is painted to (the opposite of the
    /// start cell's state). Timing modes always add to the selection.
    pub target: bool,
    pub base_paths: HashMap<ChannelId, HashSet<ParameterPath>>,
    pub base_timing: HashSet<(ChannelId, TimingCategory)>,
}

impl Default for ScopeEditorState {
    fn default() -> Self {
        Self {
            channel_paths: HashMap::new(),
            channel_timings: HashMap::new(),
            timing_selection: HashSet::new(),
            timing_anchor: None,
            timing_value_draft: String::new(),
            timing_draft_edited: false,
            edit_mode: ScopeEditMode::Scope,
            expanded_groups: HashSet::new(),
            expanded_sections: HashSet::new(),
            window_open: false,
            backup: None,
            timing_backup: None,
            timings_of: None,
            timings_of_backup: None,
            staged_on: None,
            auto_preselect_modified: false,
            last_dirty_generation: 0,
            exclude_console_recalled: false,
            console_recall: ConsoleRecallConfig::default(),
            recall_popup: RecallScopePopupState::default(),
            selected_template_id: None,
            template_name_buf: String::new(),
            matrix_scroll_offset: HashMap::new(),
            grid_drag: None,
            safe: ParameterSafe::default(),
            safe_backup: None,
            safe_rev: 0,
            open_paths: HashMap::new(),
            open_timings: HashMap::new(),
            close_prompt: false,
            cell_editor: None,
            editor_serial: 0,
            staged: HashMap::new(),
            live_sends: 0,
            pending_scope_save: None,
        }
    }
}

impl ScopeEditorState {
    /// Open the window. Caller passes the current scope template; the editor
    /// loads it (running the v7→v8 migration if necessary), takes a backup
    /// for Cancel, and sets `window_open = true`. Aux/group/matrix counts are
    /// needed by the migration to enumerate the right paths.
    pub fn open(
        &mut self,
        template: &ScopeTemplate,
        aux_count: u16,
        group_count: u16,
        matrix_count: u16,
    ) {
        // Already open: keep the session. Seeding again would turn the edits
        // made so far into the state Cancel restores, and staged value edits
        // would lose the scope they were made against.
        if self.window_open {
            return;
        }
        // Load selections from the template (with migration).
        let mut channel_paths: HashMap<ChannelId, HashSet<ParameterPath>> = HashMap::new();
        for cs in &template.channel_scopes {
            // Clone so we can run the migration without mutating the source.
            let mut migrated = cs.clone();
            migrated.migrate_sections_to_paths(aux_count, group_count, matrix_count);
            if !migrated.paths.is_empty() {
                channel_paths.insert(migrated.channel.clone(), migrated.paths);
            }
        }

        // Load timings from the template.
        let mut channel_timings: HashMap<(ChannelId, TimingCategory), CategoryTiming> =
            HashMap::new();
        for cs in &template.channel_scopes {
            for (cat, timing) in &cs.category_timings {
                channel_timings.insert((cs.channel.clone(), *cat), timing.clone());
            }
        }

        // Back up the working scope as it was BEFORE the seed replaced it, so
        // Cancel truly discards the session. Backing up the seed instead made
        // a mere open-then-Cancel with a snapshot selected silently adopt
        // that snapshot's scope and timings as the working scope — which then
        // leaked into the next capture.
        self.backup = Some(std::mem::take(&mut self.channel_paths));
        self.timing_backup = Some(std::mem::take(&mut self.channel_timings));
        self.timings_of_backup = Some(self.timings_of.clone());
        // The safe is not seeded from anything, so "Edit Scope…" pressed
        // again on an open window must keep the backup from the first open.
        if self.safe_backup.is_none() {
            self.safe_backup = Some(self.safe.channel_paths.clone());
        }
        self.channel_paths = channel_paths;
        self.channel_timings = channel_timings;
        // What "changed since the window opened" is measured against: the
        // seed, not the working scope it replaced.
        self.open_paths = normalised_paths(&self.channel_paths);
        self.open_timings = normalised_timings(&self.channel_timings);
        self.close_prompt = false;
        self.live_sends = 0;
        self.pending_scope_save = None;
        self.drop_staged_edits();
        self.edit_mode = ScopeEditMode::Scope;
        self.window_open = true;
        // Fresh template-picker state per editing session.
        self.selected_template_id = None;
        self.template_name_buf.clear();
        self.clear_timing_selection();
    }

    /// Cancel: restore the backup and close the window. Returns true if that
    /// discarded changes to the safe matrix, which had been acting on recalls
    /// since they were made, so the caller can say so.
    pub fn cancel(&mut self) -> bool {
        if let Some(backup) = self.backup.take() {
            self.channel_paths = backup;
        }
        if let Some(backup) = self.timing_backup.take() {
            self.channel_timings = backup;
        }
        if let Some(backup) = self.timings_of_backup.take() {
            self.timings_of = backup;
        }
        let mut safe_reverted = false;
        if let Some(backup) = self.safe_backup.take()
            && backup != self.safe.channel_paths
        {
            self.safe.channel_paths = backup;
            self.bump_safe_rev();
            safe_reverted = true;
        }
        self.drop_staged_edits();
        self.close_prompt = false;
        self.clear_timing_selection();
        self.window_open = false;
        if self.auto_preselect_modified {
            // The backup is from before the window opened. Bring in what has
            // changed on the desk since.
            self.last_dirty_generation = u64::MAX;
        }
        safe_reverted
    }

    /// Commit (OK, or "Save and close"): drop the backups and close the
    /// window. The working scope stays as edited; the caller reads
    /// `to_scope_template()` afterward. Returns the snapshot cell edits made
    /// with the right-click editor, one batch per snapshot, for the caller
    /// to write. An entry still open must be settled first
    /// (`resolve_cell_editor`); one left open is dropped.
    pub fn commit(&mut self) -> Vec<(Uuid, Vec<SnapshotCellEdit>)> {
        self.backup = None;
        self.timing_backup = None;
        self.timings_of_backup = None;
        self.safe_backup = None;
        self.cell_editor = None;
        self.close_prompt = false;
        self.clear_timing_selection();
        self.window_open = false;
        self.take_staged_batches()
    }

    // ─── The show's safe ─────────────────────────────────────────────

    /// The safe as edited: what the recall engine must be given.
    pub fn safe(&self) -> &ParameterSafe {
        &self.safe
    }

    /// Changes on every edit of the safe (matrix or switch).
    pub fn safe_rev(&self) -> u64 {
        self.safe_rev
    }

    fn bump_safe_rev(&mut self) {
        self.safe_rev = self.safe_rev.wrapping_add(1);
    }

    /// Number of safed (channel, parameter) cells.
    pub fn safe_count(&self) -> usize {
        self.safe.count()
    }

    /// Switch the whole safe on or off, keeping the matrix.
    pub fn set_safe_enabled(&mut self, enabled: bool) {
        if self.safe.enabled != enabled {
            self.safe.enabled = enabled;
            self.bump_safe_rev();
        }
    }

    /// Un-safe every parameter. The on/off switch is left as it is.
    pub fn clear_safes(&mut self) {
        if !self.safe.channel_paths.is_empty() {
            self.safe.channel_paths.clear();
            self.bump_safe_rev();
        }
    }

    /// Replace the safe with the one of the show just opened (or the empty
    /// one of a new show). If the window is open, Cancel now goes back to
    /// this show's safe, not to the previous show's.
    pub fn set_safe_from_show(&mut self, safe: ParameterSafe) {
        self.safe = safe;
        self.bump_safe_rev();
        if self.safe_backup.is_some() {
            self.safe_backup = Some(self.safe.channel_paths.clone());
        }
    }

    /// The matrix the grid is showing: the safe in `Safe` mode, the working
    /// scope otherwise.
    pub(super) fn active_paths(&self) -> &HashMap<ChannelId, HashSet<ParameterPath>> {
        match self.edit_mode {
            ScopeEditMode::Safe => &self.safe.channel_paths,
            _ => &self.channel_paths,
        }
    }

    /// The matrix the grid is editing, for writing. Taking the safe counts
    /// as a change to it.
    pub(super) fn active_paths_mut(&mut self) -> &mut HashMap<ChannelId, HashSet<ParameterPath>> {
        match self.edit_mode {
            ScopeEditMode::Safe => {
                self.bump_safe_rev();
                &mut self.safe.channel_paths
            }
            _ => &mut self.channel_paths,
        }
    }

    /// Build a new path-granularity ScopeTemplate from the current selections,
    /// including per-category timings.
    pub fn to_scope_template(&self, name: String) -> ScopeTemplate {
        // Collect all channels that have either paths or timings.
        let mut all_channels: HashSet<ChannelId> = HashSet::new();
        for (ch, paths) in &self.channel_paths {
            if !paths.is_empty() {
                all_channels.insert(ch.clone());
            }
        }
        for (ch, _) in self.channel_timings.keys() {
            all_channels.insert(ch.clone());
        }

        let channel_scopes: Vec<ChannelScope> = all_channels
            .into_iter()
            .map(|ch| {
                let paths = self.channel_paths.get(&ch).cloned().unwrap_or_default();
                let mut timings: HashMap<TimingCategory, CategoryTiming> = HashMap::new();
                for cat in TimingCategory::all_variants() {
                    if let Some(t) = self.channel_timings.get(&(ch.clone(), *cat)) {
                        // Only store non-default timings
                        if t.pre_wait_secs != 0.0 || t.fade_time_secs != 0.0 {
                            timings.insert(*cat, t.clone());
                        }
                    }
                }
                let mut cs = ChannelScope::new(ch, paths);
                cs.category_timings = timings;
                cs
            })
            .filter(|cs| !cs.paths.is_empty() || !cs.category_timings.is_empty())
            .collect();
        ScopeTemplate::new(name, channel_scopes)
    }

    /// Load directly from a template, without opening the window. Used by
    /// snapshots tab when the user clicks a saved scope template — refreshes
    /// the editor's selections so that opening the window picks them up.
    pub fn load_template(
        &mut self,
        template: &ScopeTemplate,
        aux_count: u16,
        group_count: u16,
        matrix_count: u16,
    ) {
        let mut channel_paths: HashMap<ChannelId, HashSet<ParameterPath>> = HashMap::new();
        for cs in &template.channel_scopes {
            let mut migrated = cs.clone();
            migrated.migrate_sections_to_paths(aux_count, group_count, matrix_count);
            if !migrated.paths.is_empty() {
                channel_paths.insert(migrated.channel.clone(), migrated.paths);
            }
        }
        self.channel_paths = channel_paths;
        self.restage_in_scope();

        // Also load timings.
        let mut channel_timings: HashMap<(ChannelId, TimingCategory), CategoryTiming> =
            HashMap::new();
        for cs in &template.channel_scopes {
            for (cat, timing) in &cs.category_timings {
                channel_timings.insert((cs.channel.clone(), *cat), timing.clone());
            }
        }
        self.channel_timings = channel_timings;
        self.set_timings_own();
    }

    /// Clear all selections.
    pub fn clear(&mut self) {
        self.channel_paths.clear();
        self.restage_in_scope();
    }

    /// Zero every pre-wait (`PreWait`) or every fade (`Fade`) in the working
    /// scope, dropping entries left at 0/0. `Scope` mode is a no-op.
    pub fn clear_all_timing(&mut self, mode: ScopeEditMode) {
        for t in self.channel_timings.values_mut() {
            match mode {
                ScopeEditMode::PreWait => t.pre_wait_secs = 0.0,
                ScopeEditMode::Fade => t.fade_time_secs = 0.0,
                ScopeEditMode::Scope | ScopeEditMode::Safe => return,
            }
        }
        self.channel_timings
            .retain(|_, t| t.pre_wait_secs != 0.0 || t.fade_time_secs != 0.0);
    }

    /// True if any working-scope cell has a non-zero value for `mode`'s field.
    pub fn has_any_timing(&self, mode: ScopeEditMode) -> bool {
        self.channel_timings.values().any(|t| match mode {
            ScopeEditMode::PreWait => t.pre_wait_secs != 0.0,
            ScopeEditMode::Fade => t.fade_time_secs != 0.0,
            ScopeEditMode::Scope | ScopeEditMode::Safe => false,
        })
    }

    /// Drop every pre-wait and fade from the working scope. Called after a
    /// capture / re-capture has stored them on the snapshot, so the timings
    /// belong to that snapshot and don't silently carry into the next one.
    /// The parameter selection (the reusable part of the scope) is kept.
    pub fn reset_timings(&mut self) {
        self.channel_timings.clear();
        // The app's doing, not an edit in the window: closing it must not
        // ask about timings the capture has just taken.
        self.open_timings.clear();
        self.timings_of = None;
    }

    /// The working timings are those of `snapshot`: just loaded from it, or
    /// just `stored` on it.
    pub fn set_timings_of(&mut self, snapshot: Uuid, stored: bool) {
        self.timings_of = Some(TimingsOf {
            snapshot,
            stored,
            timings: normalised_timings(&self.channel_timings),
        });
        if stored && self.window_open {
            // Saved from the open window: no longer an edit of it.
            self.open_timings = normalised_timings(&self.channel_timings);
            self.timing_backup = Some(self.channel_timings.clone());
            self.timings_of_backup = Some(self.timings_of.clone());
        }
    }

    /// The working timings are what the operator wants for whatever is stored
    /// next: picked with a template, or taken into the window as they are.
    pub fn set_timings_own(&mut self) {
        self.timings_of = None;
    }

    /// Whether the working timings are untouched since [`Self::set_timings_of`].
    fn timings_as_loaded(&self) -> Option<&TimingsOf> {
        self.timings_of
            .as_ref()
            .filter(|of| of.timings == normalised_timings(&self.channel_timings))
    }

    /// Whether the working timings say nothing about `snapshot`: they are
    /// another one's, or there are none and none were loaded. Otherwise they
    /// are its own, or the operator's for whatever is stored next.
    pub fn timings_are_not_for(&self, snapshot: Uuid) -> bool {
        match self.timings_as_loaded() {
            Some(of) => of.snapshot != snapshot,
            None => self.timings_of.is_none() && self.channel_timings.is_empty(),
        }
    }

    /// Whether the working timings have been stored on a snapshot and not been
    /// touched since, so that a new one must not take them along.
    pub fn timings_are_stored(&self) -> bool {
        self.timings_as_loaded().is_some_and(|of| of.stored)
    }

    /// Whether the auto-selection should take `(ch, path)` — false when the
    /// console-scope exclusion is on and the console's recall restores it.
    fn auto_select_keeps(&self, ch: &ChannelId, path: &ParameterPath) -> bool {
        !(self.exclude_console_recalled && self.console_recall.is_console_recalled(ch, path))
    }

    /// Phase C: replace the editor's selections with the dirty tracker's
    /// contents. Called by the scope window when the user clicks "Select
    /// modified" (one-shot) or while "Auto-preselect modified" is enabled
    /// (every frame the dirty generation changes).
    pub fn apply_dirty_set(&mut self, dirty: &HashMap<ChannelId, HashSet<ParameterPath>>) {
        self.channel_paths.clear();
        for (ch, paths) in dirty {
            let kept: HashSet<ParameterPath> = paths
                .iter()
                .filter(|p| self.auto_select_keeps(ch, p))
                .cloned()
                .collect();
            if !kept.is_empty() {
                self.channel_paths.insert(ch.clone(), kept);
            }
        }
        self.restage_in_scope();
    }

    /// Phase C: additive variant — merge the dirty tracker's contents into
    /// the editor's existing selections without clearing first. Useful when
    /// the operator wants "select what I've changed plus the channels I had
    /// already picked manually".
    pub fn merge_dirty_set(&mut self, dirty: &HashMap<ChannelId, HashSet<ParameterPath>>) {
        for (ch, paths) in dirty {
            let kept: Vec<ParameterPath> = paths
                .iter()
                .filter(|p| self.auto_select_keeps(ch, p))
                .cloned()
                .collect();
            if kept.is_empty() {
                continue;
            }
            self.channel_paths
                .entry(ch.clone())
                .or_default()
                .extend(kept);
        }
    }

    /// Total number of selected (channel, path) pairs.
    pub fn selection_count(&self) -> usize {
        self.channel_paths.values().map(|s| s.len()).sum()
    }

    // ─── Cell-level toggles ──────────────────────────────────────────
    //
    // These, and the row / column / section / whole-group toggles below, act
    // on the matrix the grid is showing (`active_paths`): the safe in `Safe`
    // mode, the working scope in every other mode. Everything else in this
    // file that names `channel_paths` means the working scope whatever the
    // mode: it is called from outside the grid (capture, templates, the
    // modified-parameter auto-selection) while the window may sit on `Safe`.

    /// Toggle a single (channel, path) cell. Cleans up empty entries.
    pub fn toggle_cell(&mut self, ch: &ChannelId, path: &ParameterPath) {
        let cells = self.active_paths_mut();
        let entry = cells.entry(ch.clone()).or_default();
        if entry.contains(path) {
            entry.remove(path);
            if entry.is_empty() {
                cells.remove(ch);
            }
        } else {
            entry.insert(path.clone());
        }
        self.restage_in_scope();
    }

    /// What the grid shows also decides the "In scope" choices staged for the
    /// snapshot in the right-click editor, or OK would write the earlier ones.
    fn restage_in_scope(&mut self) {
        if self.edit_mode == ScopeEditMode::Safe {
            return;
        }
        let Some(cells) = self.staged_on.and_then(|id| self.staged.get_mut(&id)) else {
            return;
        };
        for (ch, by_path) in cells {
            let selected = self.channel_paths.get(ch);
            for (path, cell) in by_path {
                if cell.in_scope.is_some() {
                    cell.in_scope = Some(selected.is_some_and(|set| set.contains(path)));
                }
            }
        }
    }

    /// Set a single (channel, path) cell on or off. Cleans up empty entries.
    pub fn set_cell(&mut self, ch: &ChannelId, path: &ParameterPath, on: bool) {
        let cells = self.active_paths_mut();
        if on {
            cells.entry(ch.clone()).or_default().insert(path.clone());
        } else if let Some(entry) = cells.get_mut(ch) {
            entry.remove(path);
            if entry.is_empty() {
                cells.remove(ch);
            }
        }
        self.restage_in_scope();
    }

    pub fn is_cell_selected(&self, ch: &ChannelId, path: &ParameterPath) -> bool {
        self.active_paths()
            .get(ch)
            .is_some_and(|s| s.contains(path))
    }

    // ─── Timing-cell selection (PreWait / Fade modes) ────────────────

    /// Clear the timing selection, anchor, draft text and any drag-to-select
    /// in progress. Called on mode change and window open/close so a
    /// selection never leaks across modes or editing sessions.
    pub fn clear_timing_selection(&mut self) {
        self.timing_selection.clear();
        self.timing_anchor = None;
        self.timing_value_draft.clear();
        self.timing_draft_edited = false;
        self.grid_drag = None;
    }

    /// Set the edit mode. Switching to a different mode clears the timing
    /// selection (each mode is "one set of timings"); a no-op same-mode call
    /// leaves the selection alone.
    pub fn set_edit_mode(&mut self, mode: ScopeEditMode) {
        if self.edit_mode != mode {
            // The editor belongs to the tab it was opened on. Settle it
            // while that tab's mode still says which timing field it edits.
            if self.resolve_cell_editor().is_err() {
                self.cell_editor = None;
            }
            self.edit_mode = mode;
            self.clear_timing_selection();
        }
    }

    /// Toggle a single timing cell in/out of the selection (plain click).
    /// Re-clicking a selected cell removes it. The clicked cell becomes the
    /// anchor for a subsequent shift-click rectangle.
    pub fn toggle_timing_cell(&mut self, ch: &ChannelId, cat: TimingCategory) {
        let key = (ch.clone(), cat);
        if !self.timing_selection.insert(key.clone()) {
            self.timing_selection.remove(&key);
        }
        self.timing_anchor = Some((ch.clone(), cat));
    }

    pub fn is_timing_selected(&self, ch: &ChannelId, cat: TimingCategory) -> bool {
        self.timing_selection.contains(&(ch.clone(), cat))
    }

    /// Shift-click rectangle selection. Selects every timing cell in the block
    /// spanning the rows (categories) and channels between the anchor and the
    /// clicked cell, within one channel group. Additive — adds to the existing
    /// selection without clearing — and leaves the anchor unchanged so repeated
    /// shift-clicks grow from the same start.
    ///
    /// `ordered_channels` / `ordered_cats` give the group's display order (the
    /// only source of ordering, since `ChannelId` is not `Ord`). Falls back to
    /// a plain toggle when there is no anchor or either endpoint is outside the
    /// supplied lists (e.g. the anchor lives in another group).
    pub fn select_timing_rect(
        &mut self,
        ch: &ChannelId,
        cat: TimingCategory,
        ordered_channels: &[ChannelId],
        ordered_cats: &[TimingCategory],
    ) {
        let Some((anchor_ch, anchor_cat)) = self.timing_anchor.clone() else {
            self.toggle_timing_cell(ch, cat);
            return;
        };
        let ch_a = ordered_channels.iter().position(|c| *c == anchor_ch);
        let ch_b = ordered_channels.iter().position(|c| c == ch);
        let cat_a = ordered_cats.iter().position(|c| *c == anchor_cat);
        let cat_b = ordered_cats.iter().position(|c| *c == cat);
        let (Some(ch_a), Some(ch_b), Some(cat_a), Some(cat_b)) = (ch_a, ch_b, cat_a, cat_b) else {
            // Anchor (or target) not in this group's lists — treat as a plain
            // toggle so the click is never silently ignored.
            self.toggle_timing_cell(ch, cat);
            return;
        };
        let (ch_lo, ch_hi) = (ch_a.min(ch_b), ch_a.max(ch_b));
        let (cat_lo, cat_hi) = (cat_a.min(cat_b), cat_a.max(cat_b));
        for c in &ordered_channels[ch_lo..=ch_hi] {
            for k in &ordered_cats[cat_lo..=cat_hi] {
                self.timing_selection.insert((c.clone(), *k));
            }
        }
        // Anchor intentionally left unchanged.
    }

    /// Number of selected timing cells.
    pub fn timing_selection_count(&self) -> usize {
        self.timing_selection.len()
    }

    /// Value of the first selected cell in render order (top-left-most), for
    /// the given mode — what the numeric box displays. `ordered_keys` is the
    /// caller's render-order key list (the `HashSet` itself has no order).
    /// `None` when the selection is empty.
    pub fn first_timing_value(
        &self,
        mode: ScopeEditMode,
        ordered_keys: &[(ChannelId, TimingCategory)],
    ) -> Option<f32> {
        let (ch, cat) = ordered_keys
            .iter()
            .find(|k| self.timing_selection.contains(k))?;
        let t = self
            .channel_timings
            .get(&(ch.clone(), *cat))
            .cloned()
            .unwrap_or_default();
        Some(match mode {
            ScopeEditMode::PreWait => t.pre_wait_secs,
            ScopeEditMode::Fade => t.fade_time_secs,
            ScopeEditMode::Scope | ScopeEditMode::Safe => return None,
        })
    }

    /// Apply an already-parsed/clamped seconds value to every selected cell's
    /// per-mode field. `Scope` mode is a no-op.
    pub fn apply_timing_value_to_selection(&mut self, mode: ScopeEditMode, secs: f32) {
        if !mode.is_timing() {
            return;
        }
        let sel = &self.timing_selection;
        let timings = &mut self.channel_timings;
        for (ch, cat) in sel {
            let t = timings.entry((ch.clone(), *cat)).or_default();
            match mode {
                ScopeEditMode::PreWait => t.pre_wait_secs = secs,
                ScopeEditMode::Fade => t.fade_time_secs = secs,
                ScopeEditMode::Scope | ScopeEditMode::Safe => {}
            }
        }
    }

    /// Nudge every selected cell's per-mode field by a relative `delta` seconds
    /// (clamped to `0.0..=30.0`). Used by the arrow keys (±0.1 / Alt ±1.0) and
    /// by dragging a selected cell. `Scope` mode is a no-op.
    pub fn nudge_timing_selection(&mut self, mode: ScopeEditMode, delta: f32) {
        if !mode.is_timing() {
            return;
        }
        let sel = &self.timing_selection;
        let timings = &mut self.channel_timings;
        for (ch, cat) in sel {
            let t = timings.entry((ch.clone(), *cat)).or_default();
            match mode {
                ScopeEditMode::PreWait => {
                    t.pre_wait_secs = CategoryTiming::clamp_secs(t.pre_wait_secs + delta)
                }
                ScopeEditMode::Fade => {
                    t.fade_time_secs = CategoryTiming::clamp_secs(t.fade_time_secs + delta)
                }
                ScopeEditMode::Scope | ScopeEditMode::Safe => {}
            }
        }
    }

    /// Parse a seconds value from the numeric box: `.`-decimal, clamped to the
    /// cell range `0.0..=30.0`. `None` on unparseable input.
    pub fn parse_timing_secs(s: &str) -> Option<f32> {
        parse_finite_f32(s).map(CategoryTiming::clamp_secs)
    }

    // ─── Row toggles (one path across many channels) ────────────────

    /// Toggle a row: select that one path across every channel where it is
    /// available. If every available cell is already selected, clears them
    /// instead. Unavailable cells are skipped.
    pub fn toggle_row(
        &mut self,
        path: &ParameterPath,
        channels: &[ChannelId],
        available: &HashMap<ChannelId, HashSet<ParameterPath>>,
    ) {
        let all_on = self.is_row_all_selected(path, channels, available);
        let cells = self.active_paths_mut();
        for ch in channels {
            if !cell_available(available, ch, path) {
                continue;
            }
            let entry = cells.entry(ch.clone()).or_default();
            if all_on {
                entry.remove(path);
                if entry.is_empty() {
                    cells.remove(ch);
                }
            } else {
                entry.insert(path.clone());
            }
        }
        self.restage_in_scope();
    }

    pub fn is_row_all_selected(
        &self,
        path: &ParameterPath,
        channels: &[ChannelId],
        available: &HashMap<ChannelId, HashSet<ParameterPath>>,
    ) -> bool {
        let mut any_available = false;
        for ch in channels {
            if !cell_available(available, ch, path) {
                continue;
            }
            any_available = true;
            if !self.is_cell_selected(ch, path) {
                return false;
            }
        }
        any_available
    }

    pub fn is_row_any_selected(
        &self,
        path: &ParameterPath,
        channels: &[ChannelId],
        available: &HashMap<ChannelId, HashSet<ParameterPath>>,
    ) -> bool {
        channels
            .iter()
            .any(|ch| cell_available(available, ch, path) && self.is_cell_selected(ch, path))
    }

    // ─── Column toggles (one channel across many paths) ─────────────

    /// Toggle a column: select every applicable path for one channel. If
    /// every available cell is already selected, clears them instead.
    pub fn toggle_column(
        &mut self,
        ch: &ChannelId,
        paths: &[ParameterPath],
        available: &HashMap<ChannelId, HashSet<ParameterPath>>,
    ) {
        let all_on = self.is_column_all_selected(ch, paths, available);
        let cells = self.active_paths_mut();
        for path in paths {
            if !cell_available(available, ch, path) {
                continue;
            }
            let entry = cells.entry(ch.clone()).or_default();
            if all_on {
                entry.remove(path);
            } else {
                entry.insert(path.clone());
            }
        }
        if let Some(entry) = cells.get(ch) {
            if entry.is_empty() {
                cells.remove(ch);
            }
        }
        self.restage_in_scope();
    }

    pub fn is_column_all_selected(
        &self,
        ch: &ChannelId,
        paths: &[ParameterPath],
        available: &HashMap<ChannelId, HashSet<ParameterPath>>,
    ) -> bool {
        let mut any_available = false;
        for path in paths {
            if !cell_available(available, ch, path) {
                continue;
            }
            any_available = true;
            if !self.is_cell_selected(ch, path) {
                return false;
            }
        }
        any_available
    }

    pub fn is_column_any_selected(
        &self,
        ch: &ChannelId,
        paths: &[ParameterPath],
        available: &HashMap<ChannelId, HashSet<ParameterPath>>,
    ) -> bool {
        paths
            .iter()
            .any(|path| cell_available(available, ch, path) && self.is_cell_selected(ch, path))
    }

    // ─── Section row toggles (every path in a section, every channel) ─

    /// Toggle every (channel, path) cell where the path is in
    /// `section_paths`. The headline interaction: click "EQ" → all of EQ
    /// across every channel in the group flips on or off in one click.
    pub fn toggle_section_row(
        &mut self,
        section_paths: &[ParameterPath],
        channels: &[ChannelId],
        available: &HashMap<ChannelId, HashSet<ParameterPath>>,
    ) {
        let all_on = self.is_section_all_selected(section_paths, channels, available);
        let cells = self.active_paths_mut();
        for ch in channels {
            for path in section_paths {
                if !cell_available(available, ch, path) {
                    continue;
                }
                let entry = cells.entry(ch.clone()).or_default();
                if all_on {
                    entry.remove(path);
                } else {
                    entry.insert(path.clone());
                }
            }
        }
        // Clean up emptied channel entries.
        cells.retain(|_, v| !v.is_empty());
        self.restage_in_scope();
    }

    pub fn is_section_all_selected(
        &self,
        section_paths: &[ParameterPath],
        channels: &[ChannelId],
        available: &HashMap<ChannelId, HashSet<ParameterPath>>,
    ) -> bool {
        let mut any_available = false;
        for ch in channels {
            for path in section_paths {
                if !cell_available(available, ch, path) {
                    continue;
                }
                any_available = true;
                if !self.is_cell_selected(ch, path) {
                    return false;
                }
            }
        }
        any_available
    }

    pub fn is_section_any_selected(
        &self,
        section_paths: &[ParameterPath],
        channels: &[ChannelId],
        available: &HashMap<ChannelId, HashSet<ParameterPath>>,
    ) -> bool {
        for ch in channels {
            for path in section_paths {
                if cell_available(available, ch, path) && self.is_cell_selected(ch, path) {
                    return true;
                }
            }
        }
        false
    }

    /// Toggle the cells of one section row for ONE channel — the section
    /// header's per-channel cell. Selects every applicable path in
    /// `section_paths` for `ch`, or clears them if all already selected.
    pub fn toggle_section_column(
        &mut self,
        section_paths: &[ParameterPath],
        ch: &ChannelId,
        available: &HashMap<ChannelId, HashSet<ParameterPath>>,
    ) {
        let all_on = section_paths
            .iter()
            .all(|path| !cell_available(available, ch, path) || self.is_cell_selected(ch, path))
            && section_paths
                .iter()
                .any(|path| cell_available(available, ch, path));
        let cells = self.active_paths_mut();
        for path in section_paths {
            if !cell_available(available, ch, path) {
                continue;
            }
            let entry = cells.entry(ch.clone()).or_default();
            if all_on {
                entry.remove(path);
            } else {
                entry.insert(path.clone());
            }
        }
        if let Some(entry) = cells.get(ch) {
            if entry.is_empty() {
                cells.remove(ch);
            }
        }
        self.restage_in_scope();
    }

    // ─── Whole-group toggle (corner [All] button) ────────────────────

    /// Toggle every (channel, path) cell in the group. Skips unavailable cells.
    pub fn toggle_all(
        &mut self,
        channels: &[ChannelId],
        paths: &[ParameterPath],
        available: &HashMap<ChannelId, HashSet<ParameterPath>>,
    ) {
        let all_on = self.is_all_selected(channels, paths, available);
        let cells = self.active_paths_mut();
        for ch in channels {
            for path in paths {
                if !cell_available(available, ch, path) {
                    continue;
                }
                let entry = cells.entry(ch.clone()).or_default();
                if all_on {
                    entry.remove(path);
                } else {
                    entry.insert(path.clone());
                }
            }
        }
        cells.retain(|_, v| !v.is_empty());
        self.restage_in_scope();
    }

    pub fn is_all_selected(
        &self,
        channels: &[ChannelId],
        paths: &[ParameterPath],
        available: &HashMap<ChannelId, HashSet<ParameterPath>>,
    ) -> bool {
        let mut any_available = false;
        for ch in channels {
            for path in paths {
                if !cell_available(available, ch, path) {
                    continue;
                }
                any_available = true;
                if !self.is_cell_selected(ch, path) {
                    return false;
                }
            }
        }
        any_available
    }

    pub fn is_any_selected(
        &self,
        channels: &[ChannelId],
        paths: &[ParameterPath],
        available: &HashMap<ChannelId, HashSet<ParameterPath>>,
    ) -> bool {
        for ch in channels {
            for path in paths {
                if cell_available(available, ch, path) && self.is_cell_selected(ch, path) {
                    return true;
                }
            }
        }
        false
    }
}

// ── Right-click cell editor and staged snapshot edits ────────────────

/// Which cell the right-click editor is on.
#[derive(Clone, Debug, PartialEq)]
pub enum CellTarget {
    /// A parameter cell on the Scope tab: the value stored in the selected
    /// snapshot, or the console's live value when no snapshot is selected.
    Param { ch: ChannelId, path: ParameterPath },
    /// A timing cell on the Pre-wait or Fade tab: that cell's seconds.
    Timing { ch: ChannelId, cat: TimingCategory },
}

/// What the grid knows about a parameter cell when the editor opens on it.
#[derive(Clone, Debug, Default)]
pub struct ParamCellInfo {
    /// The snapshot whose stored value is edited. `None`: no snapshot is
    /// selected, so the editor works on the console's live value.
    pub snapshot: Option<Uuid>,
    /// The value that snapshot stores for the cell, if any.
    pub stored: Option<ParameterValue>,
    /// Whether the cell is in that snapshot's own scope.
    pub snapshot_in_scope: Option<bool>,
    /// The console's current value for the cell, if the mirror has one.
    pub live: Option<ParameterValue>,
    /// The range a typed number is kept within.
    pub range: Option<(f32, f32)>,
}

/// The right-click editor, open on one cell.
#[derive(Clone, Debug)]
pub struct CellEditor {
    pub target: CellTarget,
    /// `Param` only: the snapshot being edited, `None` for the live value.
    pub snapshot: Option<Uuid>,
    /// The variant a typed value must keep.
    pub kind: ValueKind,
    pub range: Option<(f32, f32)>,
    /// The entry's text.
    pub draft: String,
    /// True once the operator changed the entry. An untouched entry is never
    /// written or sent: its text may be rounder than the value behind it.
    pub edited: bool,
    /// Why the entry could not be read, shown under it.
    pub error: Option<String>,
    /// The value the cell has outside this editing session: stored in the
    /// snapshot, or live on the console.
    pub original: Option<ParameterValue>,
    /// The console's value when the editor opened, shown beside the entry.
    pub live: Option<ParameterValue>,
    /// Whether the cell is in the snapshot's own scope (`None` when live).
    pub snapshot_in_scope: Option<bool>,
    /// Distinguishes this opening from the previous one, so the popup for a
    /// newly right-clicked cell is a new popup, not the old one moved.
    pub serial: u64,
    /// Screen rect of the cell `[min x, min y, max x, max y]`, noted by the
    /// grid each frame it draws the cell. Plain floats keep this file free
    /// of egui.
    pub anchor: Option<[f32; 4]>,
    /// Whether the grid drew the cell this frame. A cell scrolled or
    /// collapsed out of view closes the editor.
    pub seen: bool,
    /// The entry takes keyboard focus on the editor's first frame.
    pub focus_pending: bool,
}

impl CellEditor {
    /// True when the editor changes the console's live value: confirming
    /// sends at once, nothing is staged.
    pub fn is_live(&self) -> bool {
        matches!(self.target, CellTarget::Param { .. }) && self.snapshot.is_none()
    }
}

/// A snapshot cell edited in this session, waiting for OK.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StagedCell {
    /// The new stored value, if the value was edited.
    pub value: Option<ParameterValue>,
    /// The cell's new place in the snapshot's own scope, if it was changed.
    pub in_scope: Option<bool>,
    /// What the snapshot stored when the edit was staged, for "old → new".
    pub stored: Option<ParameterValue>,
}

/// One snapshot's staged edits, by channel then parameter: the grid looks a
/// cell up as cheaply as it does the dirty earmark.
pub type StagedCells = HashMap<ChannelId, HashMap<ParameterPath, StagedCell>>;

/// Drop empty sets, so a cell switched on and off again compares equal to
/// never having been touched.
fn normalised_paths(
    paths: &HashMap<ChannelId, HashSet<ParameterPath>>,
) -> HashMap<ChannelId, HashSet<ParameterPath>> {
    paths
        .iter()
        .filter(|(_, set)| !set.is_empty())
        .map(|(ch, set)| (ch.clone(), set.clone()))
        .collect()
}

/// See [`ScopeEditorState::set_timings_of`].
#[derive(Clone, Debug)]
struct TimingsOf {
    snapshot: Uuid,
    stored: bool,
    timings: HashMap<(ChannelId, TimingCategory), CategoryTiming>,
}

/// Drop timings left at 0/0, which a cleared cell leaves behind and a saved
/// scope never holds.
fn normalised_timings(
    timings: &HashMap<(ChannelId, TimingCategory), CategoryTiming>,
) -> HashMap<(ChannelId, TimingCategory), CategoryTiming> {
    timings
        .iter()
        .filter(|(_, t)| t.pre_wait_secs != 0.0 || t.fade_time_secs != 0.0)
        .map(|(key, t)| (key.clone(), t.clone()))
        .collect()
}

impl ScopeEditorState {
    // ─── Unsaved changes ────────────────────────────────────────────

    /// True if closing the window now would lose something: a scope cell,
    /// pre-wait, fade or safe changed since the window opened, a value edit
    /// waiting for OK, or an entry typed but not applied. Changes the
    /// editor makes by itself ("Auto-preselect modified") do not count.
    pub fn has_unsaved_changes(&self) -> bool {
        if !self.window_open {
            return false;
        }
        normalised_paths(&self.channel_paths) != self.open_paths
            || normalised_timings(&self.channel_timings) != self.open_timings
            || self
                .safe_backup
                .as_ref()
                .is_some_and(|backup| *backup != self.safe.channel_paths)
            || !self.staged.is_empty()
            || self.timing_draft_edited
            || self
                .cell_editor
                .as_ref()
                .is_some_and(|ed| ed.edited && !ed.is_live())
    }

    /// What [`Self::has_unsaved_changes`] found, in words, for the close
    /// confirmation.
    pub fn unsaved_summary(&self) -> Vec<String> {
        let mut out = Vec::new();
        if normalised_paths(&self.channel_paths) != self.open_paths {
            out.push("scope changes".to_string());
        }
        if normalised_timings(&self.channel_timings) != self.open_timings
            || self.timing_draft_edited
        {
            out.push("pre-wait / fade changes".to_string());
        }
        if self
            .safe_backup
            .as_ref()
            .is_some_and(|backup| *backup != self.safe.channel_paths)
        {
            out.push("safe changes".to_string());
        }
        let staged = self.staged_count()
            + usize::from(
                self.cell_editor
                    .as_ref()
                    .is_some_and(|ed| ed.edited && !ed.is_live()),
            );
        if staged > 0 {
            out.push(format!(
                "{staged} cell edit{} for a snapshot",
                if staged == 1 { "" } else { "s" }
            ));
        }
        out
    }

    /// "Save scope to snapshot" was clicked: the scope to write into the
    /// snapshot, named `name`. What is handed over is remembered until the
    /// write reports back through [`Self::finish_scope_save`].
    pub fn begin_scope_save(&mut self, name: String) -> ScopeTemplate {
        self.pending_scope_save = Some((self.channel_paths.clone(), self.channel_timings.clone()));
        self.to_scope_template(name)
    }

    /// The write asked for by [`Self::begin_scope_save`] ended. If it went
    /// into the snapshot (`saved`), that scope is the saved state from here
    /// on: closing no longer asks about it, and Cancel goes back to it, not
    /// to the working scope from before the window opened. Otherwise the
    /// working scope would differ from the snapshot it was just saved into,
    /// and a Re-capture would write the old one back. Scope cells and
    /// timings changed after the click still count as unsaved.
    pub fn finish_scope_save(&mut self, saved: bool) {
        let Some((paths, timings)) = self.pending_scope_save.take() else {
            return;
        };
        if !saved || !self.window_open {
            return;
        }
        self.open_paths = normalised_paths(&paths);
        self.open_timings = normalised_timings(&timings);
        self.backup = Some(paths);
        if let Some(snapshot) = self.timings_of.as_ref().map(|of| of.snapshot) {
            let saved = Some(TimingsOf {
                snapshot,
                stored: true,
                timings: normalised_timings(&timings),
            });
            self.timings_of_backup = Some(saved.clone());
            self.timings_of = saved;
        }
        self.timing_backup = Some(timings);
    }

    /// The working scope was just rewritten by the editor itself, not by the
    /// operator: from here on, "changed" is measured against it.
    pub fn note_auto_scope_rewrite(&mut self) {
        self.open_paths = normalised_paths(&self.channel_paths);
    }

    /// Cancel or the window's X. Closes at once when nothing would be lost
    /// and returns `Some(safe changes were discarded)`, as [`Self::cancel`]
    /// does. Otherwise returns `None` and asks first: either the open entry
    /// could not be read (it stays open with the reason) or the close
    /// confirmation is raised.
    pub fn request_close(&mut self) -> Option<bool> {
        if self.resolve_cell_editor().is_err() {
            return None;
        }
        if self.has_unsaved_changes() {
            self.close_prompt = true;
            None
        } else {
            Some(self.cancel())
        }
    }

    /// Live values sent to the console from the editor since the window
    /// opened. They are not undone by discarding.
    pub fn live_sends(&self) -> usize {
        self.live_sends
    }

    pub fn note_live_send(&mut self) {
        self.live_sends += 1;
    }

    // ─── Right-click cell editor ────────────────────────────────────

    fn next_editor_serial(&mut self) -> u64 {
        self.editor_serial = self.editor_serial.wrapping_add(1);
        self.editor_serial
    }

    /// Open the editor on a parameter cell. An entry left open on another
    /// cell is settled first (staged if it reads, dropped if not).
    pub fn open_param_editor(&mut self, ch: &ChannelId, path: &ParameterPath, info: ParamCellInfo) {
        if self.resolve_cell_editor().is_err() {
            self.cell_editor = None;
        }
        // What the entry shows: an edit already staged for this cell, else
        // the stored value; in live mode, the console's value.
        let staged = info
            .snapshot
            .and_then(|id| self.staged_cell(id, ch, path))
            .and_then(|cell| cell.value.clone());
        let original = match info.snapshot {
            Some(_) => info.stored.clone(),
            None => info.live.clone(),
        };
        let shown = staged.or_else(|| original.clone());
        let kind = shown
            .as_ref()
            .or(info.live.as_ref())
            .map(ValueKind::of)
            .unwrap_or_else(|| path.value_kind());
        let serial = self.next_editor_serial();
        self.cell_editor = Some(CellEditor {
            target: CellTarget::Param {
                ch: ch.clone(),
                path: path.clone(),
            },
            snapshot: info.snapshot,
            kind,
            range: info.range,
            draft: shown
                .as_ref()
                .map(|v| edit_text(path, v))
                .unwrap_or_default(),
            edited: false,
            error: None,
            original,
            live: info.live,
            snapshot_in_scope: info.snapshot_in_scope,
            serial,
            anchor: None,
            seen: true,
            focus_pending: true,
        });
    }

    /// Open the editor on a timing cell (Pre-wait or Fade mode).
    pub fn open_timing_editor(&mut self, ch: &ChannelId, cat: TimingCategory) {
        if !self.edit_mode.is_timing() {
            return;
        }
        if self.resolve_cell_editor().is_err() {
            self.cell_editor = None;
        }
        let t = self
            .channel_timings
            .get(&(ch.clone(), cat))
            .cloned()
            .unwrap_or_default();
        let secs = match self.edit_mode {
            ScopeEditMode::Fade => t.fade_time_secs,
            _ => t.pre_wait_secs,
        };
        let serial = self.next_editor_serial();
        self.cell_editor = Some(CellEditor {
            target: CellTarget::Timing {
                ch: ch.clone(),
                cat,
            },
            snapshot: None,
            kind: ValueKind::Float,
            range: Some((0.0, crate::model::snapshot::MAX_TIMING_SECS)),
            draft: if secs == 0.0 {
                "0".into()
            } else {
                secs.to_string()
            },
            edited: false,
            error: None,
            original: Some(ParameterValue::Float(secs)),
            live: None,
            snapshot_in_scope: None,
            serial,
            anchor: None,
            seen: true,
            focus_pending: true,
        });
    }

    /// Close the editor, dropping whatever is typed in it.
    pub fn close_cell_editor(&mut self) {
        self.cell_editor = None;
    }

    /// Write the entry's text where it belongs, leaving the editor open:
    ///
    /// - A snapshot cell: the value is staged for OK.
    /// - A timing cell: the seconds go into the working timings.
    /// - A live cell: nothing is written here; the address and value to send
    ///   are returned for the caller, which owns the console link.
    ///
    /// An untouched entry writes and sends nothing. `Err` means the text
    /// could not be read: the editor shows why.
    pub fn commit_cell_draft(&mut self) -> Result<Option<(ParameterAddress, ParameterValue)>, ()> {
        let Some(ed) = self.cell_editor.as_mut() else {
            return Ok(None);
        };
        if !ed.edited {
            return Ok(None);
        }
        match ed.target.clone() {
            CellTarget::Timing { ch, cat } => {
                let Some(secs) = Self::parse_timing_secs(&ed.draft) else {
                    ed.error = Some("Type seconds, 0 to 30".into());
                    return Err(());
                };
                ed.edited = false;
                ed.error = None;
                ed.draft = if secs == 0.0 {
                    "0".into()
                } else {
                    secs.to_string()
                };
                self.set_timing_cell(&ch, cat, secs);
                Ok(None)
            }
            CellTarget::Param { ch, path } => {
                let value = match parse_value_text(&path, &ed.draft, ed.kind, ed.range) {
                    Ok(value) => value,
                    Err(why) => {
                        ed.error = Some(why);
                        return Err(());
                    }
                };
                ed.edited = false;
                ed.error = None;
                ed.draft = edit_text(&path, &value);
                let snapshot = ed.snapshot;
                let stored = ed.original.clone();
                match snapshot {
                    Some(id) => {
                        self.stage_cell(id, &ch, &path, Some(value), None, stored, None);
                        Ok(None)
                    }
                    None => Ok(Some((
                        ParameterAddress {
                            channel: ch,
                            parameter: path,
                        },
                        value,
                    ))),
                }
            }
        }
    }

    /// Confirm the entry (Enter, or the editor's button):
    /// [`Self::commit_cell_draft`], then close the editor. On `Err` it stays
    /// open.
    pub fn apply_cell_draft(&mut self) -> Result<Option<(ParameterAddress, ParameterValue)>, ()> {
        let send = self.commit_cell_draft()?;
        self.cell_editor = None;
        Ok(send)
    }

    /// Settle the editor and close it, because something else is happening:
    /// a click away, OK, Cancel, another cell. A snapshot or timing entry is
    /// applied as [`Self::apply_cell_draft`] does; a live entry is dropped, so a
    /// half-typed value never reaches the console by accident. `Err` means
    /// the entry could not be read and is still open.
    pub fn resolve_cell_editor(&mut self) -> Result<(), ()> {
        match &self.cell_editor {
            None => Ok(()),
            Some(ed) if ed.is_live() => {
                self.cell_editor = None;
                Ok(())
            }
            Some(_) => self.apply_cell_draft().map(|_| ()),
        }
    }

    /// The editor's on/off switch for a Bool cell: the entry becomes that
    /// state. In a snapshot cell it is staged at once and the editor stays
    /// open; a live cell waits for Send.
    pub fn set_editor_bool(&mut self, on: bool) {
        let Some(ed) = self.cell_editor.as_mut() else {
            return;
        };
        ed.draft = if on { "on" } else { "off" }.into();
        ed.edited = true;
        ed.error = None;
        if let (CellTarget::Param { ch, path }, Some(id)) = (ed.target.clone(), ed.snapshot) {
            let stored = ed.original.clone();
            ed.edited = false;
            self.stage_cell(
                id,
                &ch,
                &path,
                Some(ParameterValue::Bool(on)),
                None,
                stored,
                None,
            );
        }
    }

    /// The editor's "In scope" switch: puts the cell in or out of the
    /// working scope, as a click on the cell does, and for a snapshot cell
    /// stages the same choice for the snapshot's own scope.
    pub fn set_editor_in_scope(&mut self, in_scope: bool) {
        let Some(ed) = self.cell_editor.as_ref() else {
            return;
        };
        let CellTarget::Param { ch, path } = ed.target.clone() else {
            return;
        };
        let (snapshot, stored, was) = (ed.snapshot, ed.original.clone(), ed.snapshot_in_scope);
        // The working scope, whatever tab is showing.
        if in_scope {
            self.channel_paths
                .entry(ch.clone())
                .or_default()
                .insert(path.clone());
        } else if let Some(set) = self.channel_paths.get_mut(&ch) {
            set.remove(&path);
            if set.is_empty() {
                self.channel_paths.remove(&ch);
            }
        }
        if let Some(id) = snapshot {
            self.staged_on = Some(id);
            self.stage_cell(id, &ch, &path, None, Some(in_scope), stored, was);
        }
    }

    /// Whether the editor's cell is in the working scope.
    pub fn editor_cell_in_scope(&self) -> bool {
        match self.cell_editor.as_ref().map(|ed| &ed.target) {
            Some(CellTarget::Param { ch, path }) => self
                .channel_paths
                .get(ch)
                .is_some_and(|set| set.contains(path)),
            _ => false,
        }
    }

    /// Write one timing cell's seconds for the current mode's field.
    fn set_timing_cell(&mut self, ch: &ChannelId, cat: TimingCategory, secs: f32) {
        let key = (ch.clone(), cat);
        let t = self.channel_timings.entry(key.clone()).or_default();
        match self.edit_mode {
            ScopeEditMode::PreWait => t.pre_wait_secs = secs,
            ScopeEditMode::Fade => t.fade_time_secs = secs,
            ScopeEditMode::Scope | ScopeEditMode::Safe => {}
        }
        if t.pre_wait_secs == 0.0 && t.fade_time_secs == 0.0 {
            self.channel_timings.remove(&key);
        }
    }

    // ─── Staged snapshot edits ──────────────────────────────────────

    /// Record an edit of one snapshot cell: a new value, a new place in the
    /// snapshot's scope, or both (`None` leaves that half as staged before).
    /// An edit that puts the cell back as the snapshot has it is removed, so
    /// typing the old value again is the same as never having edited.
    #[allow(clippy::too_many_arguments)]
    fn stage_cell(
        &mut self,
        snapshot: Uuid,
        ch: &ChannelId,
        path: &ParameterPath,
        value: Option<ParameterValue>,
        in_scope: Option<bool>,
        stored: Option<ParameterValue>,
        snapshot_in_scope: Option<bool>,
    ) {
        let cells = self.staged.entry(snapshot).or_default();
        let cell = cells
            .entry(ch.clone())
            .or_default()
            .entry(path.clone())
            .or_insert_with(|| StagedCell {
                stored: stored.clone(),
                ..StagedCell::default()
            });
        if let Some(value) = value {
            cell.value = (Some(&value) != stored.as_ref()).then_some(value);
        }
        if let Some(in_scope) = in_scope {
            cell.in_scope = (Some(in_scope) != snapshot_in_scope).then_some(in_scope);
        }
        if cell.value.is_none() && cell.in_scope.is_none() {
            if let Some(by_path) = cells.get_mut(ch) {
                by_path.remove(path);
                if by_path.is_empty() {
                    cells.remove(ch);
                }
            }
            if cells.is_empty() {
                self.staged.remove(&snapshot);
            }
        }
    }

    /// The edit staged for one cell of `snapshot`, if any.
    pub fn staged_cell(
        &self,
        snapshot: Uuid,
        ch: &ChannelId,
        path: &ParameterPath,
    ) -> Option<&StagedCell> {
        self.staged.get(&snapshot)?.get(ch)?.get(path)
    }

    /// Every edit staged for `snapshot`.
    pub fn staged_for(&self, snapshot: Uuid) -> Option<&StagedCells> {
        self.staged.get(&snapshot)
    }

    /// Number of cells with a staged edit, over every snapshot.
    pub fn staged_count(&self) -> usize {
        self.staged
            .values()
            .flat_map(|cells| cells.values())
            .map(|by_path| by_path.len())
            .sum()
    }

    /// Forget every staged edit and close the editor. For Cancel, and for a
    /// show being opened or created under the window.
    pub fn drop_staged_edits(&mut self) {
        self.staged.clear();
        self.cell_editor = None;
    }

    /// Hand the staged edits over for writing, one batch per snapshot, in a
    /// fixed order within each batch.
    fn take_staged_batches(&mut self) -> Vec<(Uuid, Vec<SnapshotCellEdit>)> {
        std::mem::take(&mut self.staged)
            .into_iter()
            .map(|(snapshot, cells)| {
                let mut edits: Vec<SnapshotCellEdit> = cells
                    .into_iter()
                    .flat_map(|(ch, by_path)| {
                        by_path
                            .into_iter()
                            .map(move |(path, cell)| SnapshotCellEdit {
                                addr: ParameterAddress {
                                    channel: ch.clone(),
                                    parameter: path,
                                },
                                value: cell.value,
                                in_scope: cell.in_scope,
                            })
                    })
                    .collect();
                edits.sort_by(|a, b| {
                    (a.addr.channel.desk_order(), &a.addr.parameter)
                        .cmp(&(b.addr.channel.desk_order(), &b.addr.parameter))
                });
                (snapshot, edits)
            })
            .collect()
    }
}

/// True if the (channel, path) cell has live data on the console (i.e. the
/// availability map has the path under the channel). Centralised so the bulk
/// toggles all share one definition. Visible to sibling submodules so
/// `channel_grid` can reuse the same predicate for cell rendering.
pub(super) fn cell_available(
    available: &HashMap<ChannelId, HashSet<ParameterPath>>,
    ch: &ChannelId,
    path: &ParameterPath,
) -> bool {
    available.get(ch).is_some_and(|s| s.contains(path))
}

/// Group an `applicable_to` slice into one block per section. Each section
/// appears exactly once — paths belonging to the same section are merged even
/// when they aren't contiguous in `paths` (e.g. the `InputGain` paths are
/// split by Trim / Balance / Polarity in signal-flow order, which would
/// otherwise render as two separate "Input" headers). Section order is fixed
/// by first appearance; path order within a section is preserved. Pure helper
/// — lives here so the test module can access it without pulling egui in.
pub(super) fn group_paths_by_section(
    paths: &[ParameterPath],
) -> Vec<(ParameterSection, Vec<ParameterPath>)> {
    let mut out: Vec<(ParameterSection, Vec<ParameterPath>)> = Vec::new();
    for path in paths {
        let s = path.section();
        if let Some((_, existing)) = out.iter_mut().find(|(sec, _)| *sec == s) {
            existing.push(path.clone());
        } else {
            out.push((s, vec![path.clone()]));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_available(
        channels: &[ChannelId],
        paths: &[ParameterPath],
    ) -> HashMap<ChannelId, HashSet<ParameterPath>> {
        let mut map: HashMap<ChannelId, HashSet<ParameterPath>> = HashMap::new();
        for ch in channels {
            map.insert(ch.clone(), paths.iter().cloned().collect());
        }
        map
    }

    #[test]
    fn default_state_has_all_groups_collapsed() {
        let s = ScopeEditorState::default();
        assert!(s.expanded_groups.is_empty());
        assert!(s.expanded_sections.is_empty());
        assert!(!s.window_open);
    }

    #[test]
    fn toggle_cell_adds_then_removes_and_cleans_up() {
        let mut s = ScopeEditorState::default();
        let ch = ChannelId::Input(1);
        let p = ParameterPath::Fader;
        s.toggle_cell(&ch, &p);
        assert!(s.is_cell_selected(&ch, &p));
        s.toggle_cell(&ch, &p);
        assert!(!s.is_cell_selected(&ch, &p));
        // Empty set cleaned up.
        assert!(!s.channel_paths.contains_key(&ch));
    }

    #[test]
    fn toggle_row_skips_unavailable_cells() {
        let mut s = ScopeEditorState::default();
        let channels = vec![ChannelId::Input(1), ChannelId::Input(2)];
        // Only Input(1) has the path.
        let mut available = HashMap::new();
        available.insert(ChannelId::Input(1), HashSet::from([ParameterPath::Fader]));
        available.insert(ChannelId::Input(2), HashSet::new());

        s.toggle_row(&ParameterPath::Fader, &channels, &available);
        assert!(s.is_cell_selected(&ChannelId::Input(1), &ParameterPath::Fader));
        assert!(!s.is_cell_selected(&ChannelId::Input(2), &ParameterPath::Fader));
    }

    #[test]
    fn toggle_column_skips_unavailable_cells() {
        let mut s = ScopeEditorState::default();
        let ch = ChannelId::Input(1);
        let paths = vec![ParameterPath::Fader, ParameterPath::Mute];
        // Only Fader is available.
        let mut available = HashMap::new();
        available.insert(ch.clone(), HashSet::from([ParameterPath::Fader]));

        s.toggle_column(&ch, &paths, &available);
        assert!(s.is_cell_selected(&ch, &ParameterPath::Fader));
        assert!(!s.is_cell_selected(&ch, &ParameterPath::Mute));
    }

    #[test]
    fn toggle_section_row_selects_every_path_in_section_for_every_channel() {
        let mut s = ScopeEditorState::default();
        let channels = vec![
            ChannelId::Input(1),
            ChannelId::Input(2),
            ChannelId::Input(3),
        ];
        let section_paths = vec![
            ParameterPath::EqEnabled,
            ParameterPath::EqBandFrequency(1),
            ParameterPath::EqBandGain(1),
        ];
        let available = make_available(&channels, &section_paths);

        s.toggle_section_row(&section_paths, &channels, &available);

        for ch in &channels {
            for path in &section_paths {
                assert!(
                    s.is_cell_selected(ch, path),
                    "{ch} — {path:?} should be selected",
                );
            }
        }
    }

    #[test]
    fn toggle_section_row_clears_when_already_full() {
        let mut s = ScopeEditorState::default();
        let channels = vec![ChannelId::Input(1), ChannelId::Input(2)];
        let section_paths = vec![ParameterPath::EqEnabled, ParameterPath::EqBandFrequency(1)];
        let available = make_available(&channels, &section_paths);

        // Fill.
        s.toggle_section_row(&section_paths, &channels, &available);
        assert!(s.is_section_all_selected(&section_paths, &channels, &available));

        // Clear.
        s.toggle_section_row(&section_paths, &channels, &available);
        assert!(!s.is_section_any_selected(&section_paths, &channels, &available));
        assert_eq!(s.selection_count(), 0);
    }

    #[test]
    fn toggle_all_respects_availability() {
        let mut s = ScopeEditorState::default();
        let channels = vec![ChannelId::Input(1), ChannelId::Input(2)];
        let paths = vec![ParameterPath::Fader, ParameterPath::Mute];
        let mut available = HashMap::new();
        // Input(1) has both, Input(2) has only Fader.
        available.insert(
            ChannelId::Input(1),
            HashSet::from([ParameterPath::Fader, ParameterPath::Mute]),
        );
        available.insert(ChannelId::Input(2), HashSet::from([ParameterPath::Fader]));

        s.toggle_all(&channels, &paths, &available);
        assert!(s.is_cell_selected(&ChannelId::Input(1), &ParameterPath::Fader));
        assert!(s.is_cell_selected(&ChannelId::Input(1), &ParameterPath::Mute));
        assert!(s.is_cell_selected(&ChannelId::Input(2), &ParameterPath::Fader));
        // Unavailable cell stays off.
        assert!(!s.is_cell_selected(&ChannelId::Input(2), &ParameterPath::Mute));
    }

    #[test]
    fn is_row_all_selected_ignores_unavailable_cells() {
        let mut s = ScopeEditorState::default();
        let channels = vec![ChannelId::Input(1), ChannelId::Input(2)];
        // Only Input(1) has the path.
        let mut available = HashMap::new();
        available.insert(ChannelId::Input(1), HashSet::from([ParameterPath::Fader]));
        available.insert(ChannelId::Input(2), HashSet::new());

        s.toggle_cell(&ChannelId::Input(1), &ParameterPath::Fader);
        // Even though Input(2) doesn't have it, the row is "all selected"
        // because every AVAILABLE cell is selected.
        assert!(s.is_row_all_selected(&ParameterPath::Fader, &channels, &available));
    }

    #[test]
    fn cancel_restores_backup() {
        let mut s = ScopeEditorState::default();
        // Pre-populate with {Input(1) → {Fader}}.
        s.channel_paths
            .insert(ChannelId::Input(1), HashSet::from([ParameterPath::Fader]));
        // Open with the current selections.
        let template = s.to_scope_template("test".into());
        s.open(&template, 8, 8, 10);
        assert!(s.window_open);

        // Modify: add Mute.
        s.toggle_cell(&ChannelId::Input(1), &ParameterPath::Mute);
        assert!(s.is_cell_selected(&ChannelId::Input(1), &ParameterPath::Mute));

        // Cancel: should drop the Mute change.
        s.cancel();
        assert!(!s.window_open);
        assert!(s.is_cell_selected(&ChannelId::Input(1), &ParameterPath::Fader));
        assert!(!s.is_cell_selected(&ChannelId::Input(1), &ParameterPath::Mute));
    }

    #[test]
    fn commit_clears_backup_and_keeps_changes() {
        let mut s = ScopeEditorState::default();
        let template = ScopeTemplate::new("empty".into(), vec![]);
        s.open(&template, 8, 8, 10);
        s.toggle_cell(&ChannelId::Input(1), &ParameterPath::Fader);
        s.commit();
        assert!(!s.window_open);
        assert!(s.is_cell_selected(&ChannelId::Input(1), &ParameterPath::Fader));
    }

    #[test]
    fn open_migrates_legacy_section_scope_into_paths() {
        use crate::model::parameter::ParameterSection;
        let mut s = ScopeEditorState::default();
        // v7-style legacy template: only sections, no paths.
        let template = ScopeTemplate::new(
            "Legacy".into(),
            vec![ChannelScope::from_sections(
                ChannelId::Input(1),
                HashSet::from([ParameterSection::FaderMutePan]),
            )],
        );
        s.open(&template, 8, 8, 10);

        // After open, the Input(1) entry should contain every applicable
        // FaderMutePan-section path (Fader, Mute, Solo, Pan).
        let entry = s
            .channel_paths
            .get(&ChannelId::Input(1))
            .expect("Input(1) should have selections after migration");
        assert!(entry.contains(&ParameterPath::Fader));
        assert!(entry.contains(&ParameterPath::Mute));
        assert!(entry.contains(&ParameterPath::Solo));
        assert!(entry.contains(&ParameterPath::Pan));
    }

    #[test]
    fn to_scope_template_writes_paths_only() {
        let mut s = ScopeEditorState::default();
        s.toggle_cell(&ChannelId::Input(1), &ParameterPath::Fader);
        let template = s.to_scope_template("Test".into());
        assert_eq!(template.channel_scopes.len(), 1);
        let cs = &template.channel_scopes[0];
        assert_eq!(cs.channel, ChannelId::Input(1));
        assert!(cs.sections.is_empty());
        assert_eq!(cs.paths.len(), 1);
        assert!(cs.paths.contains(&ParameterPath::Fader));
    }

    #[test]
    fn group_paths_by_section_preserves_order_and_groups_runs() {
        let paths = vec![
            ParameterPath::Name,
            ParameterPath::Fader,
            ParameterPath::Mute,
            ParameterPath::Pan,
            ParameterPath::EqEnabled,
            ParameterPath::EqBandFrequency(1),
        ];
        let grouped = group_paths_by_section(&paths);
        // Three sections expected: Name, FaderMutePan, Eq.
        assert_eq!(grouped.len(), 3);
        assert_eq!(grouped[0].0, ParameterSection::Name);
        assert_eq!(grouped[0].1.len(), 1);
        assert_eq!(grouped[1].0, ParameterSection::FaderMutePan);
        assert_eq!(grouped[1].1.len(), 3);
        assert_eq!(grouped[2].0, ParameterSection::Eq);
        assert_eq!(grouped[2].1.len(), 2);
    }

    #[test]
    fn group_paths_by_section_merges_non_contiguous_runs() {
        // InputGain paths are split by Trim/Polarity in signal-flow order;
        // they must still collapse into a single "Input" block (one header),
        // positioned by first appearance, with path order preserved.
        let paths = vec![
            ParameterPath::AnalogGain, // InputGain
            ParameterPath::Trim,       // Trim
            ParameterPath::Polarity,   // Polarity
            ParameterPath::Phantom,    // InputGain again
            ParameterPath::StereoMode, // InputGain again
        ];
        let grouped = group_paths_by_section(&paths);
        assert_eq!(grouped.len(), 3, "InputGain must not appear twice");
        assert_eq!(grouped[0].0, ParameterSection::InputGain);
        assert_eq!(
            grouped[0].1,
            vec![
                ParameterPath::AnalogGain,
                ParameterPath::Phantom,
                ParameterPath::StereoMode
            ]
        );
        assert_eq!(grouped[1].0, ParameterSection::Trim);
        assert_eq!(grouped[2].0, ParameterSection::Polarity);
    }

    #[test]
    fn channel_groups_from_config_match_counts() {
        let config = ConsoleConfig::default();
        assert_eq!(
            ChannelGroup::Inputs.channels_from(&config).len(),
            config.input_channel_count as usize,
        );
        assert_eq!(
            ChannelGroup::Aux.channels_from(&config).len(),
            config.aux_output_count as usize,
        );
        assert_eq!(
            ChannelGroup::ControlGroups.channels_from(&config).len(),
            config.control_group_count as usize,
        );
    }

    // ─── Phase C: dirty-set apply / merge ────────────────────────────

    fn dirty_map(
        entries: &[(ChannelId, &[ParameterPath])],
    ) -> HashMap<ChannelId, HashSet<ParameterPath>> {
        entries
            .iter()
            .map(|(ch, paths)| (ch.clone(), paths.iter().cloned().collect()))
            .collect()
    }

    #[test]
    fn apply_dirty_set_replaces_selections() {
        let mut s = ScopeEditorState::default();
        // Pre-populate with something OTHER than what the dirty set has.
        s.toggle_cell(&ChannelId::Input(99), &ParameterPath::Mute);

        let dirty = dirty_map(&[(ChannelId::Input(1), &[ParameterPath::Fader])]);
        s.apply_dirty_set(&dirty);

        // The pre-existing Input(99) selection is gone.
        assert!(!s.is_cell_selected(&ChannelId::Input(99), &ParameterPath::Mute));
        // The dirty cell is now selected.
        assert!(s.is_cell_selected(&ChannelId::Input(1), &ParameterPath::Fader));
        assert_eq!(s.selection_count(), 1);
    }

    #[test]
    fn apply_dirty_set_drops_empty_channel_entries() {
        let mut s = ScopeEditorState::default();
        let mut dirty: HashMap<ChannelId, HashSet<ParameterPath>> = HashMap::new();
        // Channel with empty path set should NOT show up in selections.
        dirty.insert(ChannelId::Input(1), HashSet::new());
        dirty.insert(ChannelId::Input(2), HashSet::from([ParameterPath::Fader]));

        s.apply_dirty_set(&dirty);
        assert!(!s.channel_paths.contains_key(&ChannelId::Input(1)));
        assert!(s.is_cell_selected(&ChannelId::Input(2), &ParameterPath::Fader));
    }

    #[test]
    fn merge_dirty_set_adds_to_existing_selections() {
        let mut s = ScopeEditorState::default();
        s.toggle_cell(&ChannelId::Input(1), &ParameterPath::Fader);

        let dirty = dirty_map(&[
            (ChannelId::Input(1), &[ParameterPath::Mute]),
            (ChannelId::Input(2), &[ParameterPath::EqEnabled]),
        ]);
        s.merge_dirty_set(&dirty);

        // Both the original Fader AND the merged-in Mute are present.
        assert!(s.is_cell_selected(&ChannelId::Input(1), &ParameterPath::Fader));
        assert!(s.is_cell_selected(&ChannelId::Input(1), &ParameterPath::Mute));
        // The new Input(2) selection appeared.
        assert!(s.is_cell_selected(&ChannelId::Input(2), &ParameterPath::EqEnabled));
    }

    #[test]
    fn auto_preselect_modified_default_is_false() {
        let s = ScopeEditorState::default();
        assert!(!s.auto_preselect_modified);
        assert_eq!(s.last_dirty_generation, 0);
    }

    // ─── Timing-cell selection ───────────────────────────────────────

    #[test]
    fn toggle_timing_cell_adds_then_removes_and_sets_anchor() {
        let mut s = ScopeEditorState::default();
        let ch = ChannelId::Input(1);
        s.toggle_timing_cell(&ch, TimingCategory::Fader);
        assert!(s.is_timing_selected(&ch, TimingCategory::Fader));
        assert_eq!(s.timing_anchor, Some((ch.clone(), TimingCategory::Fader)));
        s.toggle_timing_cell(&ch, TimingCategory::Fader);
        assert!(!s.is_timing_selected(&ch, TimingCategory::Fader));
        // Anchor still points at the last clicked cell.
        assert_eq!(s.timing_anchor, Some((ch, TimingCategory::Fader)));
    }

    #[test]
    fn toggle_timing_cell_is_additive_across_cells() {
        let mut s = ScopeEditorState::default();
        s.toggle_timing_cell(&ChannelId::Input(1), TimingCategory::Fader);
        s.toggle_timing_cell(&ChannelId::Input(2), TimingCategory::Eq);
        assert_eq!(s.timing_selection_count(), 2);
    }

    #[test]
    fn select_timing_rect_selects_inclusive_block() {
        let mut s = ScopeEditorState::default();
        let channels: Vec<ChannelId> = (1..=8).map(ChannelId::Input).collect();
        let cats = [
            TimingCategory::Fader,
            TimingCategory::Eq,
            TimingCategory::Dyn1,
        ];
        // Anchor at (ch2, Fader), rectangle to (ch5, Eq) → 4 channels × 2 cats.
        s.toggle_timing_cell(&ChannelId::Input(2), TimingCategory::Fader);
        s.select_timing_rect(&ChannelId::Input(5), TimingCategory::Eq, &channels, &cats);
        assert_eq!(s.timing_selection_count(), 8);
        for n in 2..=5 {
            assert!(s.is_timing_selected(&ChannelId::Input(n), TimingCategory::Fader));
            assert!(s.is_timing_selected(&ChannelId::Input(n), TimingCategory::Eq));
            assert!(!s.is_timing_selected(&ChannelId::Input(n), TimingCategory::Dyn1));
        }
        assert!(!s.is_timing_selected(&ChannelId::Input(1), TimingCategory::Fader));
        assert!(!s.is_timing_selected(&ChannelId::Input(6), TimingCategory::Fader));
    }

    #[test]
    fn select_timing_rect_handles_reversed_endpoints() {
        let mut s = ScopeEditorState::default();
        let channels: Vec<ChannelId> = (1..=8).map(ChannelId::Input).collect();
        let cats = [TimingCategory::Fader, TimingCategory::Eq];
        s.toggle_timing_cell(&ChannelId::Input(5), TimingCategory::Eq);
        // Click "before" the anchor on both axes.
        s.select_timing_rect(
            &ChannelId::Input(2),
            TimingCategory::Fader,
            &channels,
            &cats,
        );
        assert_eq!(s.timing_selection_count(), 8); // ch2..=5 × Fader,Eq
        assert!(s.is_timing_selected(&ChannelId::Input(2), TimingCategory::Fader));
        assert!(s.is_timing_selected(&ChannelId::Input(5), TimingCategory::Eq));
    }

    #[test]
    fn select_timing_rect_keeps_anchor_for_repeated_shift_clicks() {
        let mut s = ScopeEditorState::default();
        let channels: Vec<ChannelId> = (1..=8).map(ChannelId::Input).collect();
        let cats = [TimingCategory::Fader];
        s.toggle_timing_cell(&ChannelId::Input(2), TimingCategory::Fader);
        s.select_timing_rect(
            &ChannelId::Input(4),
            TimingCategory::Fader,
            &channels,
            &cats,
        );
        // A second shift-click should grow from the ORIGINAL anchor (ch2).
        s.select_timing_rect(
            &ChannelId::Input(6),
            TimingCategory::Fader,
            &channels,
            &cats,
        );
        for n in 2..=6 {
            assert!(s.is_timing_selected(&ChannelId::Input(n), TimingCategory::Fader));
        }
        assert_eq!(
            s.timing_anchor,
            Some((ChannelId::Input(2), TimingCategory::Fader))
        );
    }

    #[test]
    fn select_timing_rect_falls_back_without_anchor() {
        let mut s = ScopeEditorState::default();
        let channels: Vec<ChannelId> = (1..=8).map(ChannelId::Input).collect();
        let cats = [TimingCategory::Fader];
        s.select_timing_rect(
            &ChannelId::Input(3),
            TimingCategory::Fader,
            &channels,
            &cats,
        );
        // No anchor → behaves as a single-cell toggle.
        assert_eq!(s.timing_selection_count(), 1);
        assert!(s.is_timing_selected(&ChannelId::Input(3), TimingCategory::Fader));
    }

    #[test]
    fn select_timing_rect_cross_group_falls_back_to_single_cell() {
        let mut s = ScopeEditorState::default();
        // Anchor in the Aux group.
        s.toggle_timing_cell(&ChannelId::Aux(1), TimingCategory::Fader);
        // Shift-click in the Inputs group: anchor channel isn't in this list.
        let channels: Vec<ChannelId> = (1..=8).map(ChannelId::Input).collect();
        let cats = [TimingCategory::Fader];
        s.select_timing_rect(
            &ChannelId::Input(4),
            TimingCategory::Fader,
            &channels,
            &cats,
        );
        // Only the new single cell got added (plus the original anchor).
        assert!(s.is_timing_selected(&ChannelId::Input(4), TimingCategory::Fader));
        assert!(s.is_timing_selected(&ChannelId::Aux(1), TimingCategory::Fader));
        assert_eq!(s.timing_selection_count(), 2);
    }

    #[test]
    fn first_timing_value_returns_render_order_first() {
        let mut s = ScopeEditorState::default();
        // Seed distinct pre-wait values.
        s.channel_timings.insert(
            (ChannelId::Input(1), TimingCategory::Fader),
            CategoryTiming {
                pre_wait_secs: 1.0,
                fade_time_secs: 0.0,
            },
        );
        s.channel_timings.insert(
            (ChannelId::Input(3), TimingCategory::Fader),
            CategoryTiming {
                pre_wait_secs: 3.0,
                fade_time_secs: 0.0,
            },
        );
        // Select ch3 first, ch1 second — insertion order must not matter.
        s.toggle_timing_cell(&ChannelId::Input(3), TimingCategory::Fader);
        s.toggle_timing_cell(&ChannelId::Input(1), TimingCategory::Fader);
        let order = vec![
            (ChannelId::Input(1), TimingCategory::Fader),
            (ChannelId::Input(2), TimingCategory::Fader),
            (ChannelId::Input(3), TimingCategory::Fader),
        ];
        assert_eq!(
            s.first_timing_value(ScopeEditMode::PreWait, &order),
            Some(1.0)
        );
    }

    #[test]
    fn first_timing_value_empty_selection_is_none() {
        let s = ScopeEditorState::default();
        let order = vec![(ChannelId::Input(1), TimingCategory::Fader)];
        assert_eq!(s.first_timing_value(ScopeEditMode::PreWait, &order), None);
    }

    #[test]
    fn apply_timing_value_writes_correct_field_per_mode() {
        let mut s = ScopeEditorState::default();
        s.toggle_timing_cell(&ChannelId::Input(1), TimingCategory::Fader);
        s.toggle_timing_cell(&ChannelId::Input(2), TimingCategory::Fader);

        s.apply_timing_value_to_selection(ScopeEditMode::PreWait, 1.5);
        for n in 1..=2 {
            let t = &s.channel_timings[&(ChannelId::Input(n), TimingCategory::Fader)];
            assert_eq!(t.pre_wait_secs, 1.5);
            assert_eq!(t.fade_time_secs, 0.0); // untouched
        }

        s.apply_timing_value_to_selection(ScopeEditMode::Fade, 2.0);
        for n in 1..=2 {
            let t = &s.channel_timings[&(ChannelId::Input(n), TimingCategory::Fader)];
            assert_eq!(t.pre_wait_secs, 1.5); // untouched
            assert_eq!(t.fade_time_secs, 2.0);
        }
    }

    #[test]
    fn nudge_timing_selection_applies_relative_delta_and_clamps() {
        let mut s = ScopeEditorState::default();
        s.channel_timings.insert(
            (ChannelId::Input(1), TimingCategory::Fader),
            CategoryTiming {
                pre_wait_secs: 1.0,
                fade_time_secs: 0.0,
            },
        );
        s.toggle_timing_cell(&ChannelId::Input(1), TimingCategory::Fader);
        s.toggle_timing_cell(&ChannelId::Input(2), TimingCategory::Fader); // starts at 0.0

        s.nudge_timing_selection(ScopeEditMode::PreWait, 0.1);
        assert!(
            (s.channel_timings[&(ChannelId::Input(1), TimingCategory::Fader)].pre_wait_secs - 1.1)
                .abs()
                < 1e-6
        );
        assert!(
            (s.channel_timings[&(ChannelId::Input(2), TimingCategory::Fader)].pre_wait_secs - 0.1)
                .abs()
                < 1e-6
        );

        // Clamp at the low end: a -1.0 nudge floors at 0.0, not negative.
        s.nudge_timing_selection(ScopeEditMode::PreWait, -1.0);
        assert_eq!(
            s.channel_timings[&(ChannelId::Input(2), TimingCategory::Fader)].pre_wait_secs,
            0.0
        );

        // Nudging in Fade mode leaves pre_wait untouched.
        s.nudge_timing_selection(ScopeEditMode::Fade, 0.5);
        assert!(
            (s.channel_timings[&(ChannelId::Input(1), TimingCategory::Fader)].fade_time_secs - 0.5)
                .abs()
                < 1e-6
        );
    }

    #[test]
    fn parse_timing_secs_parses_and_clamps() {
        assert_eq!(ScopeEditorState::parse_timing_secs("1.5"), Some(1.5));
        assert_eq!(ScopeEditorState::parse_timing_secs("  .5 "), Some(0.5));
        assert_eq!(ScopeEditorState::parse_timing_secs("99"), Some(30.0));
        assert_eq!(ScopeEditorState::parse_timing_secs("-4"), Some(0.0));
        assert_eq!(ScopeEditorState::parse_timing_secs("abc"), None);
        assert_eq!(ScopeEditorState::parse_timing_secs(""), None);
        // Rust's float parser accepts these; `clamp` used to pass NaN through.
        for bad in ["nan", "NaN", "inf", "-inf", "infinity", "1e39"] {
            assert_eq!(ScopeEditorState::parse_timing_secs(bad), None, "{bad}");
        }
    }

    #[test]
    fn clear_timing_selection_resets_all_three() {
        let mut s = ScopeEditorState::default();
        s.toggle_timing_cell(&ChannelId::Input(1), TimingCategory::Fader);
        s.timing_value_draft = "1.5".into();
        s.clear_timing_selection();
        assert_eq!(s.timing_selection_count(), 0);
        assert!(s.timing_anchor.is_none());
        assert!(s.timing_value_draft.is_empty());
    }

    #[test]
    fn set_edit_mode_clears_selection_only_on_change() {
        let mut s = ScopeEditorState::default();
        s.set_edit_mode(ScopeEditMode::PreWait);
        s.toggle_timing_cell(&ChannelId::Input(1), TimingCategory::Fader);
        // Same-mode call leaves selection alone.
        s.set_edit_mode(ScopeEditMode::PreWait);
        assert_eq!(s.timing_selection_count(), 1);
        // Switching to Fade clears it.
        s.set_edit_mode(ScopeEditMode::Fade);
        assert_eq!(s.timing_selection_count(), 0);
    }

    #[test]
    fn cancel_restores_pre_open_working_scope_not_the_seed() {
        let mut s = ScopeEditorState::default();
        // Working scope before opening: Input 2 fader, no timings.
        s.toggle_cell(&ChannelId::Input(2), &ParameterPath::Fader);
        // Seed (e.g. the selected snapshot's scope) carries a 3 s fade.
        let mut cs = ChannelScope::new(ChannelId::Input(1), HashSet::from([ParameterPath::Fader]));
        cs.category_timings.insert(
            TimingCategory::Fader,
            CategoryTiming {
                pre_wait_secs: 0.0,
                fade_time_secs: 3.0,
            },
        );
        let seed = ScopeTemplate::new("Snap".into(), vec![cs]);
        s.open(&seed, 8, 8, 10);
        assert!(s.is_cell_selected(&ChannelId::Input(1), &ParameterPath::Fader));
        s.cancel();
        // Cancel drops the seed entirely — its timings must not leak.
        assert!(s.is_cell_selected(&ChannelId::Input(2), &ParameterPath::Fader));
        assert!(!s.is_cell_selected(&ChannelId::Input(1), &ParameterPath::Fader));
        assert!(s.channel_timings.is_empty());
    }

    #[test]
    fn clear_all_timing_zeroes_only_the_mode_field() {
        let mut s = ScopeEditorState::default();
        s.channel_timings.insert(
            (ChannelId::Input(1), TimingCategory::Fader),
            CategoryTiming {
                pre_wait_secs: 1.0,
                fade_time_secs: 2.0,
            },
        );
        s.channel_timings.insert(
            (ChannelId::Input(2), TimingCategory::Eq),
            CategoryTiming {
                pre_wait_secs: 1.5,
                fade_time_secs: 0.0,
            },
        );
        assert!(s.has_any_timing(ScopeEditMode::PreWait));
        s.clear_all_timing(ScopeEditMode::PreWait);
        assert!(!s.has_any_timing(ScopeEditMode::PreWait));
        // Input 1 keeps its fade; Input 2 had only a pre-wait → entry dropped.
        let t = &s.channel_timings[&(ChannelId::Input(1), TimingCategory::Fader)];
        assert_eq!((t.pre_wait_secs, t.fade_time_secs), (0.0, 2.0));
        assert_eq!(s.channel_timings.len(), 1);
        s.clear_all_timing(ScopeEditMode::Fade);
        assert!(s.channel_timings.is_empty());
    }

    #[test]
    fn auto_select_skips_console_recalled_params_when_excluded() {
        use crate::model::recall_scope::RecallBlock;
        let mut s = ScopeEditorState::default();
        let block = RecallBlock::from_parameter_path(&ParameterPath::Fader)
            .expect("fader maps to a console recall block");
        s.console_recall.session_scope.active_blocks.insert(block);
        let dirty = dirty_map(&[(
            ChannelId::Input(1),
            &[ParameterPath::Fader, ParameterPath::EqEnabled],
        )]);

        // Off: everything modified is selected.
        s.apply_dirty_set(&dirty);
        assert!(s.is_cell_selected(&ChannelId::Input(1), &ParameterPath::Fader));

        // On: the console-recalled fader is left out (EQ stays unless it is
        // in the console's scope too).
        s.exclude_console_recalled = true;
        s.apply_dirty_set(&dirty);
        assert!(!s.is_cell_selected(&ChannelId::Input(1), &ParameterPath::Fader));
        let eq_recalled = s
            .console_recall
            .is_console_recalled(&ChannelId::Input(1), &ParameterPath::EqEnabled);
        assert_eq!(
            s.is_cell_selected(&ChannelId::Input(1), &ParameterPath::EqEnabled),
            !eq_recalled
        );
    }

    #[test]
    fn cancel_clears_timing_selection() {
        let mut s = ScopeEditorState::default();
        let template = ScopeTemplate::new("empty".into(), vec![]);
        s.open(&template, 8, 8, 10);
        s.set_edit_mode(ScopeEditMode::PreWait);
        s.toggle_timing_cell(&ChannelId::Input(1), TimingCategory::Fader);
        s.cancel();
        assert_eq!(s.timing_selection_count(), 0);
    }

    // ── The show's safe ─────────────────────────────────────────────

    fn safe_of(cells: &[(ChannelId, ParameterPath)]) -> ParameterSafe {
        let mut safe = ParameterSafe::default();
        for (ch, path) in cells {
            safe.channel_paths
                .entry(ch.clone())
                .or_default()
                .insert(path.clone());
        }
        safe
    }

    /// In Safe mode every grid toggle edits the safe matrix; in every other
    /// mode it edits the working scope. Neither leaks into the other.
    #[test]
    fn safe_mode_toggles_edit_the_safe_not_the_scope() {
        let mut s = ScopeEditorState::default();
        let channels = vec![ChannelId::Input(1), ChannelId::Input(2)];
        let paths = vec![ParameterPath::Fader, ParameterPath::Mute];
        let available = make_available(&channels, &paths);

        // A working scope first.
        s.toggle_cell(&channels[0], &ParameterPath::Fader);
        assert_eq!(s.selection_count(), 1);
        assert_eq!(s.safe_count(), 0);
        assert_eq!(s.safe_rev(), 0, "scope edits are not safe edits");

        s.set_edit_mode(ScopeEditMode::Safe);
        assert!(
            !s.is_cell_selected(&channels[0], &ParameterPath::Fader),
            "the grid now shows the safe, which is empty"
        );
        s.toggle_cell(&channels[1], &ParameterPath::Mute);
        s.toggle_row(&ParameterPath::Fader, &channels, &available);
        assert_eq!(s.safe_count(), 3);
        assert!(s.safe().contains(&channels[1], &ParameterPath::Mute));
        assert!(s.is_row_all_selected(&ParameterPath::Fader, &channels, &available));
        assert_ne!(s.safe_rev(), 0);
        s.toggle_column(&channels[0], &paths, &available);
        assert_eq!(s.safe_count(), 4, "every cell safed");
        // Everything on: the section toggle clears, the group toggle refills.
        s.toggle_section_row(&paths, &channels, &available);
        assert_eq!(s.safe_count(), 0);
        s.toggle_all(&channels, &paths, &available);
        assert_eq!(s.safe_count(), 4);
        s.toggle_all(&channels, &paths, &available);
        assert_eq!(s.safe_count(), 0);
        assert!(
            s.safe().channel_paths.is_empty(),
            "empty entries cleaned up"
        );
        s.toggle_section_column(&paths, &channels[1], &available);
        assert_eq!(s.safe_count(), 2);

        // The working scope did not move, and is what the other modes show.
        assert_eq!(s.selection_count(), 1);
        for mode in [
            ScopeEditMode::Scope,
            ScopeEditMode::PreWait,
            ScopeEditMode::Fade,
        ] {
            s.set_edit_mode(mode);
            assert!(s.is_cell_selected(&channels[0], &ParameterPath::Fader));
            assert!(!s.is_cell_selected(&channels[1], &ParameterPath::Mute));
        }
    }

    /// The scope-side operations mean the working scope whatever the mode:
    /// they run from outside the grid while the window may sit on Safe.
    #[test]
    fn scope_operations_ignore_the_safe_even_in_safe_mode() {
        let mut s = ScopeEditorState::default();
        let ch = ChannelId::Input(1);
        s.toggle_cell(&ch, &ParameterPath::Fader);
        s.set_safe_from_show(safe_of(&[(ChannelId::Input(2), ParameterPath::Mute)]));
        s.set_edit_mode(ScopeEditMode::Safe);

        assert_eq!(s.selection_count(), 1);
        let template = s.to_scope_template("t".into());
        assert_eq!(template.channel_scopes.len(), 1);
        assert_eq!(template.channel_scopes[0].channel, ch);

        // The modified-parameter auto-selection replaces the scope only.
        let dirty = HashMap::from([(ChannelId::Input(3), HashSet::from([ParameterPath::Pan]))]);
        s.apply_dirty_set(&dirty);
        assert_eq!(s.selection_count(), 1);
        assert!(s.channel_paths.contains_key(&ChannelId::Input(3)));
        assert_eq!(s.safe_count(), 1);
        assert!(
            s.safe()
                .contains(&ChannelId::Input(2), &ParameterPath::Mute)
        );

        // "Clear All" on the Scope tab clears the scope, not the safe.
        s.clear();
        assert_eq!(s.selection_count(), 0);
        assert_eq!(s.safe_count(), 1);
    }

    /// Cancel puts the safe matrix back as it was when the window opened and
    /// says so; it leaves the on/off switch alone. OK keeps the edits.
    #[test]
    fn cancel_restores_the_safe_matrix_but_not_the_switch() {
        let mut s = ScopeEditorState::default();
        let kept = (ChannelId::Input(1), ParameterPath::Fader);
        s.set_safe_from_show(safe_of(std::slice::from_ref(&kept)));
        let template = ScopeTemplate::new("empty".into(), vec![]);

        s.open(&template, 8, 8, 10);
        s.set_edit_mode(ScopeEditMode::Safe);
        s.toggle_cell(&ChannelId::Input(2), &ParameterPath::Mute);
        s.set_safe_enabled(false);
        let rev = s.safe_rev();
        assert!(s.cancel(), "safe edits were discarded");
        assert_eq!(s.safe_count(), 1);
        assert!(s.safe().contains(&kept.0, &kept.1));
        assert!(
            !s.safe().enabled,
            "the switch stays where the operator put it"
        );
        assert_ne!(s.safe_rev(), rev, "the engine must get the restored safe");

        // Nothing to discard: Cancel says nothing.
        s.open(&template, 8, 8, 10);
        assert!(!s.cancel());

        // OK keeps the edits; a later Cancel does not undo them.
        s.open(&template, 8, 8, 10);
        s.set_edit_mode(ScopeEditMode::Safe);
        s.toggle_cell(&ChannelId::Input(2), &ParameterPath::Mute);
        s.commit();
        assert_eq!(s.safe_count(), 2);
        s.open(&template, 8, 8, 10);
        assert!(!s.cancel());
        assert_eq!(s.safe_count(), 2);
    }

    /// "Edit Scope…" pressed again on an open window must not turn the edits
    /// made so far into the state Cancel goes back to.
    #[test]
    fn reopening_an_open_window_keeps_the_first_safe_backup() {
        let mut s = ScopeEditorState::default();
        let template = ScopeTemplate::new("empty".into(), vec![]);
        s.open(&template, 8, 8, 10);
        s.set_edit_mode(ScopeEditMode::Safe);
        s.toggle_cell(&ChannelId::Input(1), &ParameterPath::Fader);

        s.open(&template, 8, 8, 10);
        assert_eq!(s.safe_count(), 1, "re-opening does not touch the safe");
        assert!(s.cancel());
        assert_eq!(s.safe_count(), 0);
    }

    /// Opening another show while the window is open: Cancel must go back to
    /// the new show's safe, not bring the previous show's safes into it.
    #[test]
    fn a_show_load_replaces_the_safe_and_its_backup() {
        let mut s = ScopeEditorState::default();
        s.set_safe_from_show(safe_of(&[(ChannelId::Input(1), ParameterPath::Fader)]));
        let template = ScopeTemplate::new("empty".into(), vec![]);
        s.open(&template, 8, 8, 10);

        let loaded = safe_of(&[(ChannelId::Group(2), ParameterPath::Mute)]);
        s.set_safe_from_show(loaded.clone());
        assert_eq!(s.safe(), &loaded);
        assert!(!s.cancel(), "nothing of this show was edited");
        assert_eq!(s.safe(), &loaded);
    }

    #[test]
    fn the_safe_switch_and_clear_bump_the_revision_only_on_a_change() {
        let mut s = ScopeEditorState::default();
        s.set_safe_enabled(true); // already on
        s.clear_safes(); // already empty
        assert_eq!(s.safe_rev(), 0);

        s.set_safe_from_show(safe_of(&[(ChannelId::Input(1), ParameterPath::Fader)]));
        let rev = s.safe_rev();
        s.set_safe_enabled(false);
        assert!(!s.safe().enabled);
        assert_ne!(s.safe_rev(), rev);
        let rev = s.safe_rev();
        s.clear_safes();
        assert_eq!(s.safe_count(), 0);
        assert!(!s.safe().enabled, "clearing keeps the switch");
        assert_ne!(s.safe_rev(), rev);
    }

    // ── Unsaved changes, the right-click editor, staged edits ───────

    fn open_empty(s: &mut ScopeEditorState) {
        s.open(&ScopeTemplate::new("empty".into(), vec![]), 8, 8, 10);
    }

    fn fader(ch: u16) -> (ChannelId, ParameterPath) {
        (ChannelId::Input(ch), ParameterPath::Fader)
    }

    /// A cell of snapshot `id` storing −5 dB, in the snapshot's scope, with
    /// the console at −3 dB.
    fn stored_fader_info(id: Uuid) -> ParamCellInfo {
        ParamCellInfo {
            snapshot: Some(id),
            stored: Some(ParameterValue::Float(-5.0)),
            snapshot_in_scope: Some(true),
            live: Some(ParameterValue::Float(-3.0)),
            range: ParameterPath::Fader.value_range(),
        }
    }

    fn type_in_editor(s: &mut ScopeEditorState, text: &str) {
        let ed = s.cell_editor.as_mut().expect("the editor is open");
        ed.draft = text.into();
        ed.edited = true;
    }

    #[test]
    fn unsaved_changes_are_measured_from_the_seed_and_ignore_no_ops() {
        let mut s = ScopeEditorState::default();
        // A working scope from before, and a seed that differs from it.
        s.toggle_cell(&ChannelId::Input(9), &ParameterPath::Mute);
        assert!(!s.has_unsaved_changes(), "the window is closed");
        let seed = ScopeTemplate::new(
            "seed".into(),
            vec![ChannelScope::new(
                ChannelId::Input(1),
                HashSet::from([ParameterPath::Fader]),
            )],
        );
        s.open(&seed, 8, 8, 10);
        assert!(
            !s.has_unsaved_changes(),
            "just opened on a snapshot's scope"
        );

        // A cell on and off again is not a change.
        s.toggle_cell(&ChannelId::Input(2), &ParameterPath::Fader);
        assert!(s.has_unsaved_changes());
        assert_eq!(s.unsaved_summary(), vec!["scope changes".to_string()]);
        s.toggle_cell(&ChannelId::Input(2), &ParameterPath::Fader);
        assert!(!s.has_unsaved_changes());

        // A timing set to zero is not a change; a real one is.
        s.set_edit_mode(ScopeEditMode::PreWait);
        s.toggle_timing_cell(&ChannelId::Input(1), TimingCategory::Fader);
        s.apply_timing_value_to_selection(ScopeEditMode::PreWait, 0.0);
        assert!(!s.has_unsaved_changes());
        s.apply_timing_value_to_selection(ScopeEditMode::PreWait, 1.5);
        assert!(s.has_unsaved_changes());
        s.apply_timing_value_to_selection(ScopeEditMode::PreWait, 0.0);
        assert!(!s.has_unsaved_changes());

        // A safe.
        s.set_edit_mode(ScopeEditMode::Safe);
        s.toggle_cell(&ChannelId::Input(3), &ParameterPath::Fader);
        assert!(s.has_unsaved_changes());
        assert_eq!(s.unsaved_summary(), vec!["safe changes".to_string()]);
        s.toggle_cell(&ChannelId::Input(3), &ParameterPath::Fader);
        assert!(!s.has_unsaved_changes());
    }

    /// "Auto-preselect modified" rewrites the scope by itself; closing the
    /// window must not ask about that.
    /// Saving the scope into a snapshot makes it the saved state: closing
    /// does not ask about it, and Cancel goes back to it. A save that did
    /// not go through changes nothing.
    #[test]
    fn a_scope_saved_into_a_snapshot_is_no_longer_unsaved() {
        let mut s = ScopeEditorState::default();
        let (ch, path) = fader(1);
        let (ch2, _) = fader(2);
        // The working scope from before the window opened.
        s.toggle_cell(&ch2, &path);
        open_empty(&mut s);
        s.toggle_cell(&ch, &path);
        s.set_edit_mode(ScopeEditMode::Fade);
        s.toggle_timing_cell(&ch, TimingCategory::Fader);
        s.apply_timing_value_to_selection(ScopeEditMode::Fade, 2.0);
        s.clear_timing_selection();
        assert_eq!(s.unsaved_summary().len(), 2);

        // Refused (the snapshot is gone, or the operator said no).
        let scope = s.begin_scope_save("Verse".into());
        assert_eq!(scope.channel_scopes.len(), 1);
        s.finish_scope_save(false);
        assert!(s.has_unsaved_changes());

        // Saved.
        s.begin_scope_save("Verse".into());
        // A cell changed between the click and the write reporting back is
        // not part of what was saved.
        s.toggle_cell(&ch2, &path);
        s.finish_scope_save(true);
        assert_eq!(s.unsaved_summary(), vec!["scope changes".to_string()]);
        s.toggle_cell(&ch2, &path);
        assert!(!s.has_unsaved_changes());

        // Cancel closes without asking and keeps the saved scope as the
        // working scope, with its timing.
        assert_eq!(s.request_close(), Some(false));
        assert!(!s.window_open);
        assert!(s.is_cell_selected(&ch, &path));
        assert!(!s.is_cell_selected(&ch2, &path));
        assert_eq!(
            s.channel_timings[&(ch.clone(), TimingCategory::Fader)].fade_time_secs,
            2.0
        );

        // A report that arrives after the window closed is dropped.
        open_empty(&mut s);
        s.begin_scope_save("Verse".into());
        s.cancel();
        s.finish_scope_save(true);
        assert!(s.is_cell_selected(&ch, &path), "Cancel's restore stands");
    }

    #[test]
    fn the_editors_own_scope_rewrite_is_not_an_unsaved_change() {
        let mut s = ScopeEditorState::default();
        open_empty(&mut s);
        let dirty = HashMap::from([(ChannelId::Input(4), HashSet::from([ParameterPath::Pan]))]);
        s.apply_dirty_set(&dirty);
        assert!(
            s.has_unsaved_changes(),
            "an operator's Select modified counts"
        );
        s.note_auto_scope_rewrite();
        assert!(!s.has_unsaved_changes());
        // A hand edit on top of it does count.
        s.toggle_cell(&ChannelId::Input(4), &ParameterPath::Mute);
        assert!(s.has_unsaved_changes());
    }

    #[test]
    fn request_close_closes_when_clean_and_asks_when_not() {
        let mut s = ScopeEditorState::default();
        open_empty(&mut s);
        assert_eq!(s.request_close(), Some(false));
        assert!(!s.window_open);

        open_empty(&mut s);
        s.toggle_cell(&ChannelId::Input(1), &ParameterPath::Fader);
        assert_eq!(s.request_close(), None);
        assert!(s.window_open && s.close_prompt);
        // Discard: the scope goes back and the question is gone.
        assert!(!s.cancel());
        assert!(!s.close_prompt && !s.window_open);
        assert_eq!(s.selection_count(), 0);
    }

    /// "Edit Scope…" on a window that is already open keeps the session:
    /// the edits stay, and Cancel still goes back to before the first open.
    #[test]
    fn opening_an_open_window_keeps_the_session() {
        let mut s = ScopeEditorState::default();
        s.toggle_cell(&ChannelId::Input(9), &ParameterPath::Mute); // working scope before
        open_empty(&mut s);
        s.toggle_cell(&ChannelId::Input(1), &ParameterPath::Fader);

        let seed = ScopeTemplate::new(
            "other".into(),
            vec![ChannelScope::new(
                ChannelId::Input(5),
                HashSet::from([ParameterPath::Pan]),
            )],
        );
        s.open(&seed, 8, 8, 10);
        assert!(s.is_cell_selected(&ChannelId::Input(1), &ParameterPath::Fader));
        assert!(!s.is_cell_selected(&ChannelId::Input(5), &ParameterPath::Pan));

        s.cancel();
        assert!(s.is_cell_selected(&ChannelId::Input(9), &ParameterPath::Mute));
        assert_eq!(s.selection_count(), 1);
    }

    #[test]
    fn a_value_typed_for_a_snapshot_cell_is_staged_until_ok() {
        let mut s = ScopeEditorState::default();
        open_empty(&mut s);
        let id = Uuid::new_v4();
        let (ch, path) = fader(1);

        s.open_param_editor(&ch, &path, stored_fader_info(id));
        let ed = s.cell_editor.as_ref().unwrap();
        assert_eq!(ed.draft, "-5 dB");
        assert!(!ed.is_live());
        assert!(
            !s.has_unsaved_changes(),
            "opening the editor changes nothing"
        );

        // Confirming it untouched stages nothing.
        assert_eq!(s.apply_cell_draft(), Ok(None));
        assert!(s.cell_editor.is_none());
        assert_eq!(s.staged_count(), 0);

        // A typed value is staged; "12" on a float cell stays a float.
        s.open_param_editor(&ch, &path, stored_fader_info(id));
        type_in_editor(&mut s, "-12");
        assert!(
            s.has_unsaved_changes(),
            "a typed entry is something to lose"
        );
        assert_eq!(s.apply_cell_draft(), Ok(None));
        let cell = s.staged_cell(id, &ch, &path).expect("staged");
        assert_eq!(cell.value, Some(ParameterValue::Float(-12.0)));
        assert_eq!(cell.stored, Some(ParameterValue::Float(-5.0)));
        assert_eq!(cell.in_scope, None);
        assert_eq!(s.staged_count(), 1);
        assert!(s.has_unsaved_changes());
        assert_eq!(
            s.unsaved_summary(),
            vec!["1 cell edit for a snapshot".to_string()]
        );

        // Reopened, the entry shows the staged value; typing the stored one
        // back is the same as never having edited.
        s.open_param_editor(&ch, &path, stored_fader_info(id));
        assert_eq!(s.cell_editor.as_ref().unwrap().draft, "-12 dB");
        type_in_editor(&mut s, "-5");
        assert_eq!(s.apply_cell_draft(), Ok(None));
        assert_eq!(s.staged_count(), 0);
        assert!(!s.has_unsaved_changes());

        // Text that cannot be read keeps the editor open and says why.
        s.open_param_editor(&ch, &path, stored_fader_info(id));
        type_in_editor(&mut s, "loud");
        assert_eq!(s.apply_cell_draft(), Err(()));
        assert!(s.cell_editor.as_ref().unwrap().error.is_some());
        assert_eq!(s.request_close(), None, "Cancel does not close over it");
        assert!(s.window_open && !s.close_prompt);
        s.close_cell_editor();

        // OK hands the staged edits over, per snapshot; Cancel drops them.
        s.open_param_editor(&ch, &path, stored_fader_info(id));
        type_in_editor(&mut s, "-20 dB");
        assert_eq!(s.resolve_cell_editor(), Ok(()));
        let batches = s.commit();
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].0, id);
        assert_eq!(
            batches[0].1,
            vec![SnapshotCellEdit {
                addr: ParameterAddress {
                    channel: ch.clone(),
                    parameter: path.clone(),
                },
                value: Some(ParameterValue::Float(-20.0)),
                in_scope: None,
            }]
        );
        assert_eq!(s.staged_count(), 0);

        open_empty(&mut s);
        s.open_param_editor(&ch, &path, stored_fader_info(id));
        type_in_editor(&mut s, "-20");
        s.apply_cell_draft().unwrap();
        s.cancel();
        assert_eq!(s.staged_count(), 0);
        open_empty(&mut s);
        assert!(s.commit().is_empty());
    }

    /// The editor's scope switch flips the working-scope cell and, for a
    /// snapshot cell, stages the same choice for the snapshot's own scope,
    /// even with no value change.
    #[test]
    fn the_editors_scope_switch_stages_the_choice_for_the_snapshot() {
        let mut s = ScopeEditorState::default();
        let (ch, path) = fader(1);
        let seed = ScopeTemplate::new(
            "seed".into(),
            vec![ChannelScope::new(ch.clone(), HashSet::from([path.clone()]))],
        );
        s.open(&seed, 8, 8, 10);
        let id = Uuid::new_v4();

        s.open_param_editor(&ch, &path, stored_fader_info(id));
        assert!(s.editor_cell_in_scope());
        s.set_editor_in_scope(false);
        assert!(!s.editor_cell_in_scope());
        assert!(!s.is_cell_selected(&ch, &path), "the working scope follows");
        let cell = s.staged_cell(id, &ch, &path).expect("staged");
        assert_eq!((cell.value.clone(), cell.in_scope), (None, Some(false)));

        // Back in: the snapshot already has it in scope, nothing is staged.
        s.set_editor_in_scope(true);
        assert!(s.is_cell_selected(&ch, &path));
        assert_eq!(s.staged_count(), 0);

        // Out again, plus a value: one edit carrying both.
        s.set_editor_in_scope(false);
        type_in_editor(&mut s, "-9");
        s.apply_cell_draft().unwrap();
        let batches = s.commit();
        assert_eq!(batches[0].1.len(), 1);
        assert_eq!(batches[0].1[0].value, Some(ParameterValue::Float(-9.0)));
        assert_eq!(batches[0].1[0].in_scope, Some(false));
    }

    /// The selected snapshot can change under an open window ("Select
    /// recalled" after a cue GO). Each edit stays with the snapshot it was
    /// made on.
    #[test]
    fn staged_edits_stay_with_their_snapshot() {
        let mut s = ScopeEditorState::default();
        open_empty(&mut s);
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        for (id, ch, text) in [(a, 1, "-10"), (b, 1, "-20"), (a, 2, "-30")] {
            let (ch, path) = fader(ch);
            s.open_param_editor(&ch, &path, stored_fader_info(id));
            type_in_editor(&mut s, text);
            s.apply_cell_draft().unwrap();
        }
        assert_eq!(s.staged_count(), 3);
        assert_eq!(s.staged_for(a).map(|cells| cells.len()), Some(2));
        let (ch, path) = fader(1);
        assert_eq!(
            s.staged_cell(b, &ch, &path).unwrap().value,
            Some(ParameterValue::Float(-20.0))
        );

        let mut batches = s.commit();
        batches.sort_by_key(|(_, edits)| edits.len());
        assert_eq!(batches[0].0, b);
        assert_eq!(batches[1].0, a);
        // Within a batch, desk order.
        assert_eq!(batches[1].1[0].addr.channel, ChannelId::Input(1));
        assert_eq!(batches[1].1[1].addr.channel, ChannelId::Input(2));

        // A show opened under the window drops them all.
        open_empty(&mut s);
        s.open_param_editor(&ch, &path, stored_fader_info(a));
        type_in_editor(&mut s, "-1");
        s.apply_cell_draft().unwrap();
        s.drop_staged_edits();
        assert_eq!(s.staged_count(), 0);
        assert!(s.cell_editor.is_none());
    }

    /// With no snapshot selected the editor works on the console's value:
    /// nothing is staged, a click away drops the entry, and confirming hands
    /// the value back to be sent.
    #[test]
    fn a_live_entry_is_sent_on_purpose_or_not_at_all() {
        let mut s = ScopeEditorState::default();
        open_empty(&mut s);
        let (ch, path) = fader(1);
        let live_info = || ParamCellInfo {
            snapshot: None,
            stored: None,
            snapshot_in_scope: None,
            live: Some(ParameterValue::Float(-3.0)),
            range: ParameterPath::Fader.value_range(),
        };

        s.open_param_editor(&ch, &path, live_info());
        assert!(s.cell_editor.as_ref().unwrap().is_live());
        assert_eq!(s.cell_editor.as_ref().unwrap().draft, "-3 dB");
        type_in_editor(&mut s, "-6");
        assert!(
            !s.has_unsaved_changes(),
            "a live entry is not a pending save"
        );
        // A click away, OK or Cancel: dropped, nothing to send.
        assert_eq!(s.resolve_cell_editor(), Ok(()));
        assert!(s.cell_editor.is_none());
        assert_eq!(s.staged_count(), 0);

        // Enter or Send.
        s.open_param_editor(&ch, &path, live_info());
        type_in_editor(&mut s, "-6");
        assert_eq!(
            s.apply_cell_draft(),
            Ok(Some((
                ParameterAddress {
                    channel: ch.clone(),
                    parameter: path.clone(),
                },
                ParameterValue::Float(-6.0),
            )))
        );
        assert!(s.cell_editor.is_none());
        assert_eq!(s.staged_count(), 0);

        // An untouched live entry sends nothing.
        s.open_param_editor(&ch, &path, live_info());
        assert_eq!(s.apply_cell_draft(), Ok(None));

        // The scope switch still works on the working scope, staging nothing.
        s.open_param_editor(&ch, &path, live_info());
        s.set_editor_in_scope(true);
        assert!(s.is_cell_selected(&ch, &path));
        assert_eq!(s.staged_count(), 0);

        s.note_live_send();
        assert_eq!(s.live_sends(), 1);
        s.cancel();
        open_empty(&mut s);
        assert_eq!(s.live_sends(), 0, "counted per session");
    }

    #[test]
    fn a_cell_with_no_value_takes_the_kind_of_its_parameter() {
        let mut s = ScopeEditorState::default();
        open_empty(&mut s);
        let id = Uuid::new_v4();
        let info = || ParamCellInfo {
            snapshot: Some(id),
            stored: None,
            snapshot_in_scope: Some(false),
            live: None,
            range: None,
        };

        let ch = ChannelId::Input(1);
        s.open_param_editor(&ch, &ParameterPath::Mute, info());
        assert_eq!(s.cell_editor.as_ref().unwrap().kind, ValueKind::Bool);
        assert_eq!(s.cell_editor.as_ref().unwrap().draft, "");
        // The on/off switch stages at once and leaves the editor open.
        s.set_editor_bool(true);
        assert!(s.cell_editor.is_some());
        assert_eq!(
            s.staged_cell(id, &ch, &ParameterPath::Mute).unwrap().value,
            Some(ParameterValue::Bool(true))
        );

        s.open_param_editor(&ch, &ParameterPath::Fader, info());
        assert_eq!(s.cell_editor.as_ref().unwrap().kind, ValueKind::Float);
        type_in_editor(&mut s, "1");
        s.apply_cell_draft().unwrap();
        assert_eq!(
            s.staged_cell(id, &ch, &ParameterPath::Fader).unwrap().value,
            Some(ParameterValue::Float(1.0)),
            "a whole number typed for a float cell stays a float"
        );
    }

    #[test]
    fn a_timing_entry_writes_that_cells_seconds() {
        let mut s = ScopeEditorState::default();
        open_empty(&mut s);
        let ch = ChannelId::Input(1);

        // Only on the timing tabs.
        s.open_timing_editor(&ch, TimingCategory::Fader);
        assert!(s.cell_editor.is_none());

        s.set_edit_mode(ScopeEditMode::Fade);
        s.open_timing_editor(&ch, TimingCategory::Fader);
        assert_eq!(s.cell_editor.as_ref().unwrap().draft, "0");
        type_in_editor(&mut s, "2.5");
        assert_eq!(s.apply_cell_draft(), Ok(None));
        let key = (ch.clone(), TimingCategory::Fader);
        assert_eq!(s.channel_timings[&key].fade_time_secs, 2.5);
        assert_eq!(s.channel_timings[&key].pre_wait_secs, 0.0);
        assert!(s.has_unsaved_changes());

        // Out of range is clamped; nonsense is refused.
        s.open_timing_editor(&ch, TimingCategory::Fader);
        assert_eq!(s.cell_editor.as_ref().unwrap().draft, "2.5");
        type_in_editor(&mut s, "99");
        s.apply_cell_draft().unwrap();
        assert_eq!(s.channel_timings[&key].fade_time_secs, 30.0);
        s.open_timing_editor(&ch, TimingCategory::Fader);
        type_in_editor(&mut s, "soon");
        assert_eq!(s.apply_cell_draft(), Err(()));
        s.close_cell_editor();

        // Zero clears the cell.
        s.open_timing_editor(&ch, TimingCategory::Fader);
        type_in_editor(&mut s, "0");
        s.apply_cell_draft().unwrap();
        assert!(!s.channel_timings.contains_key(&key));
        assert!(!s.has_unsaved_changes());

        // Changing tab settles the entry on the tab it was typed on.
        s.open_timing_editor(&ch, TimingCategory::Fader);
        type_in_editor(&mut s, "4");
        s.set_edit_mode(ScopeEditMode::PreWait);
        assert!(s.cell_editor.is_none());
        assert_eq!(s.channel_timings[&key].fade_time_secs, 4.0);
        assert_eq!(s.channel_timings[&key].pre_wait_secs, 0.0);
    }

    /// Audit model-persistence-1: a bare number typed over "5 ms" is ms.
    #[test]
    fn a_bare_time_is_in_the_unit_shown() {
        let ch = ChannelId::Input(1);
        let path = ParameterPath::DelayTime;
        // Type `text` over a live 5 ms delay and press Enter.
        let send = |text: &str| {
            let mut s = ScopeEditorState::default();
            open_empty(&mut s);
            s.open_param_editor(
                &ch,
                &path,
                ParamCellInfo {
                    snapshot: None,
                    stored: None,
                    snapshot_in_scope: None,
                    live: Some(ParameterValue::Float(0.005)),
                    range: path.value_range(),
                },
            );
            assert_eq!(s.cell_editor.as_ref().unwrap().draft, "5 ms");
            type_in_editor(&mut s, text);
            s.apply_cell_draft()
        };
        let secs = |r: Result<Option<(ParameterAddress, ParameterValue)>, ()>| match r {
            Ok(Some((_, ParameterValue::Float(v)))) => Some(v),
            Err(()) => None, // refused: also acceptable
            other => panic!("unexpected {other:?}"),
        };
        assert_eq!(path.entry_hint(ValueKind::Float), "ms, or 1.5 s");
        // Control: with the unit, 20 ms goes out.
        let with_unit = secs(send("20 ms")).unwrap();
        assert!((with_unit - 0.020).abs() < 1e-6);

        if let Some(v) = secs(send("20")) {
            assert!(
                (v - 0.020).abs() < 1e-6,
                "typed 20 over \"5 ms\" (hint \"ms, or 1.5 s\"): {v} s is sent to the desk"
            );
        }
    }

    /// Whose the working timings are, through everything the operator can do
    /// between two Re-captures.
    #[test]
    fn working_timings_know_whose_they_are() {
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let key = (ChannelId::Input(1), TimingCategory::Fader);
        let fade = |secs| CategoryTiming {
            fade_time_secs: secs,
            ..Default::default()
        };
        let mut s = ScopeEditorState::default();
        assert!(s.timings_are_not_for(a), "none, and none loaded");

        // Loaded from A: they are A's, not B's.
        s.channel_timings.insert(key.clone(), fade(5.0));
        s.set_timings_of(a, false);
        assert!(!s.timings_are_not_for(a));
        assert!(s.timings_are_not_for(b));

        // B's window opened and cancelled: still A's.
        open_empty(&mut s);
        s.set_timings_of(b, false);
        assert!(!s.timings_are_not_for(b));
        s.cancel();
        assert!(s.timings_are_not_for(b));

        // Edited: the operator's, for whatever comes next.
        s.channel_timings.insert(key.clone(), fade(3.0));
        assert!(!s.timings_are_not_for(b));

        // Stored: a new snapshot doesn't take them, unless edited since.
        s.set_timings_of(a, true);
        assert!(s.timings_are_stored());
        s.channel_timings.insert(key, fade(8.0));
        assert!(!s.timings_are_stored());
    }

    /// The grid has the last word on a cell staged as "In scope", also after
    /// a click on a header or Clear All, for the snapshot it was staged on.
    #[test]
    fn the_grid_restages_in_scope() {
        let (ch, path) = (ChannelId::Input(1), ParameterPath::Fader);
        let id = Uuid::new_v4();
        let mut s = ScopeEditorState::default();
        open_empty(&mut s);
        s.open_param_editor(
            &ch,
            &path,
            ParamCellInfo {
                snapshot: Some(id),
                stored: Some(ParameterValue::Float(0.0)),
                snapshot_in_scope: Some(false),
                live: None,
                range: None,
            },
        );
        s.set_editor_in_scope(true);
        let staged = |s: &ScopeEditorState| s.staged_cell(id, &ch, &path).unwrap().in_scope;
        assert_eq!(staged(&s), Some(true));
        s.toggle_cell(&ch, &path);
        assert_eq!(staged(&s), Some(false));
        let all = HashMap::from([(ch.clone(), HashSet::from([path.clone()]))]);
        s.toggle_row(&path, std::slice::from_ref(&ch), &all);
        assert_eq!(staged(&s), Some(true));
        s.clear();
        assert_eq!(staged(&s), Some(false));
    }
}
