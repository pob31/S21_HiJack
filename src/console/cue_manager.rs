use std::collections::HashMap;
use std::sync::Arc;

use tracing::{info, warn};
use uuid::Uuid;

use crate::console::recall_cache::RecallCache;
use crate::model::cue_trigger::{OscTarget, TriggerTemplate};
use crate::model::snapshot::{Cue, CueList, ScopeTemplate, Snapshot};

/// Manages the cue list, snapshots, and scope templates.
pub struct CueManager {
    pub cue_list: CueList,
    pub snapshots: HashMap<Uuid, Snapshot>,
    pub scope_templates: HashMap<Uuid, ScopeTemplate>,
    /// Reusable OSC trigger destinations (per-show). Referenced by
    /// `TriggerAction::Osc { target_id, .. }` and resolved at fire time by the
    /// trigger dispatcher.
    pub osc_targets: HashMap<Uuid, OscTarget>,
    /// User-created trigger templates (per-show). Built-in templates live in
    /// code ([`TriggerTemplate::builtins`]) and are not stored here.
    pub trigger_templates: HashMap<Uuid, TriggerTemplate>,
    current_cue_index: Option<usize>,
    /// Number of the current cue, if it was deleted. No cue is current then,
    /// and the playhead stands where that number would be: GO fires the first
    /// cue from there on, Prev the last one before.
    deleted_at: Option<f32>,
    /// UUID of the most recently successfully recalled snapshot. Used by
    /// the auto-update-on-recall feature to know which snapshot to merge
    /// the dirty parameters into when the next recall fires.
    last_recalled_snapshot_id: Option<Uuid>,
    /// Bumped on every successful recall, so a watcher can tell a fresh
    /// recall of the same snapshot from no recall at all.
    recall_seq: u64,
    /// Optional look-ahead recall cache handle. Every structural mutation
    /// (cues, snapshots, scope templates) bumps its model generation so
    /// pre-resolved recall data can't go stale. Playhead moves deliberately
    /// do NOT bump — they only re-target the precompute, which self-heals
    /// on its own tick. `None` in tests and before the first connect.
    model_gen: Option<Arc<RecallCache>>,
}

impl CueManager {
    pub fn new(cue_list: CueList) -> Self {
        Self {
            cue_list,
            snapshots: HashMap::new(),
            scope_templates: HashMap::new(),
            osc_targets: HashMap::new(),
            trigger_templates: HashMap::new(),
            current_cue_index: None,
            deleted_at: None,
            last_recalled_snapshot_id: None,
            recall_seq: 0,
            model_gen: None,
        }
    }

    /// Attach the look-ahead recall cache so mutations invalidate it.
    pub fn set_model_gen(&mut self, cache: Arc<RecallCache>) {
        self.model_gen = Some(cache);
    }

    /// Replace the whole cue list (New, Open). The playhead and the
    /// last-recalled snapshot belong to the old list, so both reset. Assigning
    /// `cue_list` directly used to leave the playhead pointing past the end
    /// of a shorter list, and the UI crashed on the next frame (audit H5).
    pub fn replace_cue_list(&mut self, cue_list: CueList) {
        self.cue_list = cue_list;
        self.current_cue_index = None;
        self.deleted_at = None;
        self.last_recalled_snapshot_id = None;
        self.bump_model_gen();
    }

    /// Notify the look-ahead recall cache that cue/snapshot/scope data
    /// changed. Also used by callers that mutate the pub fields directly
    /// (show load, new show, palette link editing). Harmless no-op when no
    /// cache is attached.
    pub fn bump_model_gen(&self) {
        if let Some(cache) = &self.model_gen {
            cache.bump();
        }
    }

    /// Resolve an OSC target by id (for the trigger dispatcher).
    pub fn osc_target(&self, id: &Uuid) -> Option<&OscTarget> {
        self.osc_targets.get(id)
    }

    /// Add (or replace by id) an OSC target.
    pub fn add_osc_target(&mut self, target: OscTarget) {
        self.osc_targets.insert(target.id, target);
    }

    /// Remove an OSC target. Returns whether it existed.
    pub fn remove_osc_target(&mut self, id: Uuid) -> bool {
        self.osc_targets.remove(&id).is_some()
    }

    /// Add (or replace by id) a user trigger template.
    pub fn add_trigger_template(&mut self, template: TriggerTemplate) {
        self.trigger_templates.insert(template.id, template);
    }

    /// Remove a user trigger template. Returns whether it existed.
    pub fn remove_trigger_template(&mut self, id: Uuid) -> bool {
        self.trigger_templates.remove(&id).is_some()
    }

    /// Record that this snapshot was just recalled successfully.
    pub fn set_last_recalled(&mut self, id: Uuid) {
        self.last_recalled_snapshot_id = Some(id);
        self.recall_seq = self.recall_seq.wrapping_add(1);
    }

    /// Put the last-recalled snapshot back to `id`, after an undo or a console
    /// memory with no snapshot of its own (`None`). Not a recall, so
    /// [`Self::recall_seq`] stays.
    pub fn restore_last_recalled(&mut self, id: Option<Uuid>) {
        self.last_recalled_snapshot_id = id;
    }

    /// Count of successful recalls so far (see [`Self::set_last_recalled`]).
    /// The Snapshots tab's "Select recalled" watches it to select each newly
    /// recalled snapshot, including a repeat recall of the same one.
    pub fn recall_seq(&self) -> u64 {
        self.recall_seq
    }

    /// UUID of the most recently recalled snapshot, if any.
    pub fn last_recalled(&self) -> Option<Uuid> {
        self.last_recalled_snapshot_id
    }

    /// Advance to the next cue and return it.
    pub fn go_next(&mut self) -> Option<&Cue> {
        if self.cue_list.cues.is_empty() {
            warn!("No cues in cue list");
            return None;
        }

        let next = self.next_index();
        if next >= self.cue_list.cues.len() {
            warn!("Already at last cue");
            return None;
        }

        self.set_playhead(next);
        let cue = &self.cue_list.cues[next];
        info!(
            cue_number = cue.cue_number,
            cue_name = %cue.name,
            index = next,
            "Advanced to cue"
        );
        Some(cue)
    }

    /// Go back to the previous cue and return it.
    pub fn go_previous(&mut self) -> Option<&Cue> {
        if self.cue_list.cues.is_empty() {
            warn!("No cues in cue list");
            return None;
        }

        let position = match self.deleted_at {
            Some(_) => self.next_index(),
            None => match self.current_cue_index {
                // `min` keeps a playhead left past the end of the list on the
                // last cue instead of indexing out of bounds.
                Some(i) => i.min(self.cue_list.cues.len()),
                None => {
                    warn!("No current cue to go back from");
                    return None;
                }
            },
        };
        let Some(prev) = position.checked_sub(1) else {
            warn!("Already at first cue");
            return None;
        };

        self.set_playhead(prev);
        let cue = &self.cue_list.cues[prev];
        info!(
            cue_number = cue.cue_number,
            cue_name = %cue.name,
            index = prev,
            "Went back to cue"
        );
        Some(cue)
    }

    /// Fire a specific cue by number. Finds the closest matching cue.
    pub fn fire_cue_number(&mut self, number: f32) -> Option<&Cue> {
        let idx = self
            .cue_list
            .cues
            .iter()
            .position(|c| (c.cue_number - number).abs() < 0.001);

        match idx {
            Some(i) => {
                self.set_playhead(i);
                let cue = &self.cue_list.cues[i];
                info!(cue_number = cue.cue_number, cue_name = %cue.name, "Fired cue by number");
                Some(cue)
            }
            None => {
                warn!(number, "No cue found with number");
                None
            }
        }
    }

    /// Fire a specific cue by id, making it the current cue. Returns the cue
    /// (so the caller can recall its snapshot). Used by the cue-list popup's
    /// per-cue Fire buttons, where firing by id is unambiguous.
    pub fn fire_cue_id(&mut self, id: Uuid) -> Option<&Cue> {
        let idx = self.cue_list.cues.iter().position(|c| c.id == id)?;
        self.set_playhead(idx);
        let cue = &self.cue_list.cues[idx];
        info!(cue_number = cue.cue_number, cue_name = %cue.name, "Fired cue by id");
        Some(cue)
    }

    /// Make the cue with this id the current cue WITHOUT recalling anything
    /// (the cue-list popup's row click). Repositions the playhead so the next
    /// GO fires the following cue. Returns the cue number set, if found.
    pub fn set_current_cue_id(&mut self, id: Uuid) -> Option<f32> {
        let idx = self.cue_list.cues.iter().position(|c| c.id == id)?;
        self.set_playhead(idx);
        let cue = &self.cue_list.cues[idx];
        info!(cue_number = cue.cue_number, cue_name = %cue.name, "Set current cue (no recall)");
        Some(cue.cue_number)
    }

    /// Advance the current-cue pointer to the next cue WITHOUT recalling it
    /// (the "skip" transport action). Returns the now-current cue, or None at
    /// the end of the list / when empty.
    pub fn skip_next(&mut self) -> Option<&Cue> {
        self.go_next()
    }

    /// Position of the cue the next GO fires; the length of the list at its end.
    fn next_index(&self) -> usize {
        let cues = &self.cue_list.cues;
        if let Some(number) = self.deleted_at {
            return cues
                .iter()
                .position(|c| c.cue_number >= number)
                .unwrap_or(cues.len());
        }
        self.current_cue_index.map_or(0, |i| i + 1)
    }

    fn set_playhead(&mut self, index: usize) {
        self.current_cue_index = Some(index);
        self.deleted_at = None;
    }

    /// Get the current cue (if any).
    pub fn current_cue(&self) -> Option<&Cue> {
        self.current_cue_index
            .and_then(|i| self.cue_list.cues.get(i))
    }

    /// Get the current cue number (for QLab /cue/current response).
    pub fn current_cue_number(&self) -> Option<f32> {
        self.current_cue().map(|c| c.cue_number)
    }

    /// Look up a snapshot by ID.
    pub fn get_snapshot(&self, id: &Uuid) -> Option<&Snapshot> {
        self.snapshots.get(id)
    }

    /// Phase E: resolve a snapshot identifier to a snapshot reference.
    /// Tries UUID parsing first; if the string doesn't parse as a UUID (or
    /// the UUID isn't found), falls back to a case-insensitive name match.
    /// Used by the `/snapshot/recall` trigger listener so QLab cues can
    /// reference snapshots by either their stable id or their human name.
    pub fn resolve_snapshot(&self, identifier: &str) -> Option<&Snapshot> {
        if let Ok(uuid) = Uuid::parse_str(identifier) {
            if let Some(s) = self.snapshots.get(&uuid) {
                return Some(s);
            }
        }
        self.snapshots
            .values()
            .find(|s| s.name.eq_ignore_ascii_case(identifier))
    }

    /// Add a snapshot.
    pub fn add_snapshot(&mut self, snapshot: Snapshot) {
        info!(name = %snapshot.name, id = %snapshot.id, "Added snapshot");
        self.snapshots.insert(snapshot.id, snapshot);
        self.bump_model_gen();
    }

    /// Change the cue list and keep the playhead on its cue. The playhead is
    /// a position, so inserting, deleting or renumbering a cue above it used
    /// to leave it on another cue, and the next GO skipped or repeated one
    /// (audit 2026-12-25, ui-main-1).
    ///
    /// If the current cue itself is gone, the playhead stands between its
    /// neighbours (see [`Self::deleted_at`]).
    fn edit_cues(&mut self, edit: impl FnOnce(&mut Vec<Cue>)) {
        let current = self.current_cue().map(|c| (c.id, c.cue_number));
        edit(&mut self.cue_list.cues);
        // Keep cues sorted by cue number
        self.cue_list
            .cues
            .sort_by(|a, b| a.cue_number.total_cmp(&b.cue_number));
        if let Some((id, number)) = current {
            self.current_cue_index = self.cue_list.cues.iter().position(|c| c.id == id);
            if self.current_cue_index.is_none() {
                self.deleted_at = Some(number);
            }
        }
        // An emptied list starts over.
        if self.cue_list.cues.is_empty() {
            self.current_cue_index = None;
            self.deleted_at = None;
        }
        self.bump_model_gen();
    }

    /// Add a cue to the cue list.
    pub fn add_cue(&mut self, cue: Cue) {
        info!(cue_number = cue.cue_number, name = %cue.name, "Added cue");
        self.edit_cues(|cues| cues.push(cue));
    }

    /// Remove a cue by ID.
    pub fn remove_cue(&mut self, cue_id: Uuid) -> bool {
        let exists = self.cue_list.cues.iter().any(|c| c.id == cue_id);
        if exists {
            self.edit_cues(|cues| cues.retain(|c| c.id != cue_id));
        }
        exists
    }

    /// Peek at the next cue (without advancing).
    pub fn next_cue(&self) -> Option<&Cue> {
        self.cue_list.cues.get(self.next_index())
    }

    /// Peek at the next `n` cues after the playhead (without advancing).
    /// When no cue is current yet the list starts at the first cue,
    /// matching `next_cue()`. Used by the look-ahead recall precompute.
    pub fn upcoming_cues(&self, n: usize) -> Vec<&Cue> {
        let start = self.next_index();
        self.cue_list.cues.iter().skip(start).take(n).collect()
    }

    /// Remove a snapshot by ID.
    pub fn remove_snapshot(&mut self, id: Uuid) -> bool {
        let removed = self.snapshots.remove(&id).is_some();
        if removed {
            info!(%id, "Removed snapshot");
            self.bump_model_gen();
        }
        removed
    }

    /// Rename a snapshot in place, preserving its data / scope / palette refs.
    /// Trims the new name and ignores empty / unchanged names. Bumps
    /// `modified_at` and invalidates the look-ahead cache. Returns `false` when
    /// no snapshot with that id exists or the name was empty / unchanged.
    pub fn rename_snapshot(&mut self, id: Uuid, name: String) -> bool {
        let trimmed = name.trim();
        if let Some(snapshot) = self.snapshots.get_mut(&id) {
            if trimmed.is_empty() || snapshot.name == trimmed {
                return false;
            }
            snapshot.name = trimmed.to_string();
            snapshot.modified_at = chrono::Utc::now();
            info!(name = %snapshot.name, %id, "Renamed snapshot");
            self.bump_model_gen();
            true
        } else {
            false
        }
    }

    /// Keep `cue_id` as the identifier of this snapshot's cue in Go.dot, so
    /// the next capture updates it. Changes no recall data, so the
    /// look-ahead cache stays valid. Returns `false` when no snapshot with
    /// that id exists (it was deleted while the capture was in flight).
    pub fn set_godot_cue_id(&mut self, id: Uuid, cue_id: String) -> bool {
        match self.snapshots.get_mut(&id) {
            Some(snapshot) => {
                if snapshot.godot_cue_id.as_deref() != Some(cue_id.as_str()) {
                    info!(name = %snapshot.name, %id, cue_id, "Go.dot cue id kept on the snapshot");
                    snapshot.godot_cue_id = Some(cue_id);
                }
                true
            }
            None => false,
        }
    }

    /// Update a snapshot's data (re-capture with fresh values).
    pub fn update_snapshot(&mut self, id: Uuid, data: crate::model::snapshot::SnapshotData) {
        if let Some(snapshot) = self.snapshots.get_mut(&id) {
            snapshot.data = data;
            snapshot.modified_at = chrono::Utc::now();
            info!(name = %snapshot.name, %id, "Updated snapshot data");
            self.bump_model_gen();
        }
    }

    /// Replace a snapshot's scope (parameter paths + per-category pre-wait/fade
    /// timings) in place, preserving the captured `data`, `kind`, palette refs,
    /// and `id`. Bumps `modified_at`. Returns `false` when no snapshot with that
    /// id exists (e.g. it was deleted while the scope editor was open).
    pub fn update_snapshot_scope(&mut self, id: Uuid, scope: ScopeTemplate) -> bool {
        if let Some(snapshot) = self.snapshots.get_mut(&id) {
            snapshot.scope = scope;
            snapshot.modified_at = chrono::Utc::now();
            info!(name = %snapshot.name, %id, "Updated snapshot scope");
            self.bump_model_gen();
            true
        } else {
            warn!(%id, "Snapshot not found for scope update");
            false
        }
    }

    /// Write hand edits of single cells into a snapshot: stored values and,
    /// per cell, its place in or out of the snapshot's own scope (see
    /// `Snapshot::apply_cell_edits`). A merge, done under this manager's
    /// lock, so an auto-save or re-capture that ran while the scope editor
    /// was open is kept. `modified_at` moves only if something changed, so
    /// confirming edits that change nothing does not make the show unsaved.
    ///
    /// Returns the snapshot's name and what changed, or `None` when no
    /// snapshot with that id exists (deleted while the editor was open).
    pub fn apply_snapshot_edits(
        &mut self,
        id: Uuid,
        edits: &[crate::model::snapshot::SnapshotCellEdit],
        aux_count: u16,
        group_count: u16,
        matrix_count: u16,
    ) -> Option<(String, crate::model::snapshot::CellEditsApplied)> {
        let Some(snapshot) = self.snapshots.get_mut(&id) else {
            warn!(%id, "Snapshot not found for cell edits");
            return None;
        };
        let applied = snapshot.apply_cell_edits(edits, aux_count, group_count, matrix_count);
        let name = snapshot.name.clone();
        if applied.any() {
            snapshot.modified_at = chrono::Utc::now();
            info!(%name, %id, values = applied.values, scope = applied.scope, "Applied cell edits");
            self.bump_model_gen();
        }
        Some((name, applied))
    }

    /// Switch a snapshot between `ApplyOnSave` and `ApplyOnRecall`. Only
    /// meaningful together with fresh data captured under the new kind (see
    /// re-capture): an `ApplyOnSave` snapshot holds only its scoped
    /// parameters, so flipping the flag alone would not give it the full
    /// desk state. Returns `false` when no snapshot with that id exists.
    pub fn set_snapshot_kind(
        &mut self,
        id: Uuid,
        kind: crate::model::snapshot::SnapshotKind,
    ) -> bool {
        if let Some(snapshot) = self.snapshots.get_mut(&id) {
            if snapshot.kind != kind {
                snapshot.kind = kind;
                snapshot.modified_at = chrono::Utc::now();
                info!(name = %snapshot.name, %id, ?kind, "Changed snapshot kind");
                self.bump_model_gen();
            }
            true
        } else {
            warn!(%id, "Snapshot not found for kind change");
            false
        }
    }

    /// Cues that recall `snapshot_id` with a `scope_override` set.
    ///
    /// Those cues use the override, not the snapshot's own scope, at recall
    /// (see the recall paths in `snapshot_engine`), so editing the snapshot's
    /// scope does NOT change what they recall. Callers surface this so an
    /// operator can see why a scope edit appears to have no effect. Linear scan
    /// — cue lists are small and callers run this inside their per-frame
    /// `try_read` guards.
    pub fn cues_with_scope_override_for(&self, snapshot_id: Uuid) -> Vec<&Cue> {
        self.cue_list
            .cues
            .iter()
            .filter(|c| c.snapshot_id == Some(snapshot_id) && c.scope_override.is_some())
            .collect()
    }

    /// Add a scope template.
    pub fn add_scope_template(&mut self, template: ScopeTemplate) {
        info!(name = %template.name, id = %template.id, "Added scope template");
        self.scope_templates.insert(template.id, template);
        self.bump_model_gen();
    }

    /// Replace the scope template with the given id. Returns `false` when
    /// no template with that id exists. The replacement keeps the id so
    /// any references (cue `scope_override`) stay valid.
    pub fn update_scope_template(&mut self, id: Uuid, mut template: ScopeTemplate) -> bool {
        if !self.scope_templates.contains_key(&id) {
            warn!(%id, "Scope template not found for update");
            return false;
        }
        template.id = id;
        info!(name = %template.name, %id, "Updated scope template");
        self.scope_templates.insert(id, template);
        self.bump_model_gen();
        true
    }

    /// Remove a scope template. Returns whether the template existed.
    pub fn remove_scope_template(&mut self, id: Uuid) -> bool {
        let removed = self.scope_templates.remove(&id).is_some();
        if removed {
            info!(%id, "Removed scope template");
            self.bump_model_gen();
        }
        removed
    }

    /// Update cue properties. `cue_number`, when provided, replaces the
    /// existing order key and the cue list is re-sorted so the display
    /// reflects the new position. `name`, when provided, renames the cue.
    /// `snapshot_id` and `console_snapshot` are passed through unchanged
    /// (Option == None clears the link).
    #[allow(clippy::too_many_arguments)]
    pub fn update_cue(
        &mut self,
        cue_id: Uuid,
        cue_number: Option<f32>,
        name: Option<String>,
        snapshot_id: Option<Uuid>,
        console_snapshot: Option<i32>,
        scope_override: Option<ScopeTemplate>,
        triggers: Vec<crate::model::cue_trigger::CueTrigger>,
        notes: String,
    ) -> bool {
        if !self.cue_list.cues.iter().any(|c| c.id == cue_id) {
            warn!(%cue_id, "Cue not found for update");
            return false;
        }
        self.edit_cues(|cues| {
            let Some(cue) = cues.iter_mut().find(|c| c.id == cue_id) else {
                return;
            };
            if let Some(n) = cue_number {
                cue.cue_number = n;
            }
            if let Some(name) = name {
                cue.name = name;
            }
            cue.snapshot_id = snapshot_id;
            cue.console_snapshot = console_snapshot;
            cue.scope_override = scope_override;
            cue.triggers = triggers;
            cue.notes = notes;
            info!(cue_number = cue.cue_number, name = %cue.name, "Updated cue");
        });
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::snapshot::{Cue, CueList};

    fn make_cue(number: f32, name: &str) -> Cue {
        Cue::new(number, name.into()).with_snapshot_id(Uuid::new_v4())
    }

    #[test]
    fn the_godot_cue_id_is_kept_on_the_snapshot() {
        use crate::model::snapshot::{ScopeTemplate, Snapshot, SnapshotData, SnapshotKind};
        let mut mgr = CueManager::new(CueList::default());
        let snap = Snapshot::new(
            "Verse 1".into(),
            ScopeTemplate::new("S".into(), vec![]),
            SnapshotData::new(),
            SnapshotKind::ApplyOnSave,
        );
        let id = snap.id;
        mgr.snapshots.insert(id, snap);
        assert!(mgr.set_godot_cue_id(id, "0123ABCD".into()));
        assert_eq!(
            mgr.get_snapshot(&id).unwrap().godot_cue_id.as_deref(),
            Some("0123ABCD")
        );
        // A snapshot deleted while the capture was in flight.
        assert!(!mgr.set_godot_cue_id(Uuid::new_v4(), "0123ABCD".into()));
    }

    #[test]
    fn go_next_advances() {
        let mut mgr = CueManager::new(CueList::default());
        mgr.add_cue(make_cue(1.0, "Cue 1"));
        mgr.add_cue(make_cue(2.0, "Cue 2"));
        mgr.add_cue(make_cue(3.0, "Cue 3"));

        assert!(mgr.current_cue().is_none());

        let cue = mgr.go_next().unwrap();
        assert!((cue.cue_number - 1.0).abs() < 0.001);

        let cue = mgr.go_next().unwrap();
        assert!((cue.cue_number - 2.0).abs() < 0.001);

        let cue = mgr.go_next().unwrap();
        assert!((cue.cue_number - 3.0).abs() < 0.001);

        // At the end
        assert!(mgr.go_next().is_none());
    }

    /// The operator is on cue 3 and chooses New or opens a shorter show.
    /// The UI reads `current_cue()` every frame; a stale index used to crash
    /// it (audit H5).
    #[test]
    fn replacing_the_cue_list_resets_the_playhead() {
        let mut mgr = CueManager::new(CueList::default());
        for n in 1..=3 {
            mgr.add_cue(make_cue(n as f32, "Cue"));
        }
        mgr.go_next();
        mgr.go_next();
        mgr.go_next();
        mgr.set_last_recalled(Uuid::new_v4());

        let mut shorter = CueList::default();
        shorter.cues.push(make_cue(10.0, "Only"));
        mgr.replace_cue_list(shorter);

        assert!(mgr.current_cue().is_none());
        assert!(mgr.last_recalled().is_none());
        assert!((mgr.go_next().unwrap().cue_number - 10.0).abs() < 0.001);
    }

    /// Even with the list swapped behind the manager's back (the field is
    /// public), reading or stepping the playhead must not index past the end.
    #[test]
    fn a_stale_playhead_never_panics() {
        let mut mgr = CueManager::new(CueList::default());
        for n in 1..=3 {
            mgr.add_cue(make_cue(n as f32, "Cue"));
        }
        mgr.go_next();
        mgr.go_next();
        mgr.go_next();
        mgr.cue_list.cues.truncate(1);

        assert!(mgr.current_cue().is_none());
        assert!(mgr.current_cue_number().is_none());
        assert!(mgr.next_cue().is_none());
        assert!(mgr.go_next().is_none());
        assert!((mgr.go_previous().unwrap().cue_number - 1.0).abs() < 0.001);
    }

    #[test]
    fn go_previous_goes_back() {
        let mut mgr = CueManager::new(CueList::default());
        mgr.add_cue(make_cue(1.0, "Cue 1"));
        mgr.add_cue(make_cue(2.0, "Cue 2"));

        // Advance to cue 2
        mgr.go_next();
        mgr.go_next();

        let cue = mgr.go_previous().unwrap();
        assert!((cue.cue_number - 1.0).abs() < 0.001);

        // At the beginning
        assert!(mgr.go_previous().is_none());
    }

    #[test]
    fn fire_cue_number_finds_cue() {
        let mut mgr = CueManager::new(CueList::default());
        mgr.add_cue(make_cue(1.0, "Cue 1"));
        mgr.add_cue(make_cue(1.5, "Cue 1.5"));
        mgr.add_cue(make_cue(2.0, "Cue 2"));

        let cue = mgr.fire_cue_number(1.5).unwrap();
        assert_eq!(cue.name, "Cue 1.5");
        assert_eq!(mgr.current_cue_number(), Some(1.5));

        // Non-existent
        assert!(mgr.fire_cue_number(99.0).is_none());
    }

    #[test]
    fn cues_stay_sorted() {
        let mut mgr = CueManager::new(CueList::default());
        mgr.add_cue(make_cue(3.0, "Cue 3"));
        mgr.add_cue(make_cue(1.0, "Cue 1"));
        mgr.add_cue(make_cue(2.0, "Cue 2"));

        let numbers: Vec<f32> = mgr.cue_list.cues.iter().map(|c| c.cue_number).collect();
        assert_eq!(numbers, vec![1.0, 2.0, 3.0]);
    }

    #[test]
    fn empty_cue_list() {
        let mut mgr = CueManager::new(CueList::default());
        assert!(mgr.go_next().is_none());
        assert!(mgr.go_previous().is_none());
        assert!(mgr.fire_cue_number(1.0).is_none());
        assert!(mgr.current_cue().is_none());
    }

    #[test]
    fn update_cue_modifies_fields() {
        let mut mgr = CueManager::new(CueList::default());
        let cue = make_cue(1.0, "Cue 1");
        let cue_id = cue.id;
        mgr.add_cue(cue);

        assert!(mgr.update_cue(
            cue_id,
            None,
            Some("Renamed cue".into()),
            mgr.cue_list.cues[0].snapshot_id,
            None,
            None,
            Vec::new(),
            "Scene change".into(),
        ));

        let updated = mgr.cue_list.cues.iter().find(|c| c.id == cue_id).unwrap();
        assert!(updated.scope_override.is_none());
        assert_eq!(updated.notes, "Scene change");
        assert_eq!(updated.name, "Renamed cue");
    }

    #[test]
    fn update_cue_renumber_resorts_list() {
        let mut mgr = CueManager::new(CueList::default());
        mgr.add_cue(make_cue(1.0, "A"));
        mgr.add_cue(make_cue(2.0, "B"));
        mgr.add_cue(make_cue(3.0, "C"));
        let b_id = mgr.cue_list.cues[1].id;

        // Renumber B from 2.0 → 0.5; it should now be first.
        assert!(mgr.update_cue(
            b_id,
            Some(0.5),
            None,
            mgr.cue_list.cues[1].snapshot_id,
            None,
            None,
            Vec::new(),
            String::new(),
        ));
        assert_eq!(mgr.cue_list.cues[0].id, b_id);
        assert!((mgr.cue_list.cues[0].cue_number - 0.5).abs() < 0.001);
    }

    #[test]
    fn update_cue_nonexistent_returns_false() {
        let mut mgr = CueManager::new(CueList::default());
        assert!(!mgr.update_cue(
            Uuid::new_v4(),
            None,
            None,
            None,
            None,
            None,
            Vec::new(),
            String::new(),
        ));
    }

    // ─── Phase E: resolve_snapshot ──────────────────────────────────

    fn make_snapshot(name: &str) -> Snapshot {
        use crate::model::snapshot::{ScopeTemplate, SnapshotData, SnapshotKind};
        Snapshot::new(
            name.into(),
            ScopeTemplate::new("S".into(), vec![]),
            SnapshotData::new(),
            SnapshotKind::ApplyOnSave,
        )
    }

    #[test]
    fn rename_snapshot_sets_name_and_rejects_empty_or_unchanged() {
        let mut mgr = CueManager::new(CueList::default());
        let snap = make_snapshot("Verse 1");
        let id = snap.id;
        mgr.add_snapshot(snap);

        // Rename succeeds, trimming whitespace.
        assert!(mgr.rename_snapshot(id, "  Chorus  ".into()));
        assert_eq!(mgr.get_snapshot(&id).unwrap().name, "Chorus");

        // Empty / whitespace-only names are rejected.
        assert!(!mgr.rename_snapshot(id, "   ".into()));
        assert_eq!(mgr.get_snapshot(&id).unwrap().name, "Chorus");

        // No-op when the name is unchanged.
        assert!(!mgr.rename_snapshot(id, "Chorus".into()));

        // Unknown id is a no-op.
        assert!(!mgr.rename_snapshot(Uuid::new_v4(), "X".into()));
    }

    #[test]
    fn update_snapshot_scope_replaces_scope_and_preserves_data() {
        use crate::model::channel::ChannelId;
        use crate::model::parameter::{ParameterPath, TimingCategory};
        use crate::model::snapshot::{CategoryTiming, ChannelScope, ScopeTemplate};
        use std::collections::{HashMap, HashSet};

        let mut mgr = CueManager::new(CueList::default());
        let snap = make_snapshot("Verse 1");
        let id = snap.id;
        let original_kind = snap.kind;
        let created_at = snap.created_at;
        mgr.add_snapshot(snap);

        // Sanity: the seed scope carries no category timing → instant recall.
        assert!(
            !mgr.get_snapshot(&id)
                .unwrap()
                .scope
                .has_any_category_timing()
        );

        // Build a replacement scope with a 3 s Fader fade on Input 1.
        let mut cs = ChannelScope::new(ChannelId::Input(1), HashSet::from([ParameterPath::Fader]));
        cs.category_timings = HashMap::from([(
            TimingCategory::Fader,
            CategoryTiming {
                pre_wait_secs: 0.0,
                fade_time_secs: 3.0,
            },
        )]);
        let new_scope = ScopeTemplate::new("Edited".into(), vec![cs]);

        assert!(mgr.update_snapshot_scope(id, new_scope));

        let snap = mgr.get_snapshot(&id).unwrap();
        // Scope (and its per-category timing) is now live for recall.
        assert!(snap.scope.has_any_category_timing());
        assert_eq!(
            snap.scope
                .timing_for(&ChannelId::Input(1), TimingCategory::Fader)
                .fade_time_secs,
            3.0
        );
        // Identity / kind / created_at preserved; modified_at bumped forward.
        assert_eq!(snap.id, id);
        assert_eq!(snap.kind, original_kind);
        assert_eq!(snap.created_at, created_at);
        assert!(snap.modified_at >= created_at);

        // Unknown id is a no-op that reports failure.
        assert!(!mgr.update_snapshot_scope(Uuid::new_v4(), ScopeTemplate::new("X".into(), vec![])));
    }

    #[test]
    fn set_snapshot_kind_switches_both_ways() {
        use crate::model::snapshot::SnapshotKind;

        let mut mgr = CueManager::new(CueList::default());
        let snap = make_snapshot("Verse 1");
        let id = snap.id;
        let name = snap.name.clone();
        mgr.add_snapshot(snap);

        assert!(mgr.set_snapshot_kind(id, SnapshotKind::ApplyOnRecall));
        let s = mgr.get_snapshot(&id).unwrap();
        assert_eq!(s.kind, SnapshotKind::ApplyOnRecall);
        assert_eq!(s.id, id);
        assert_eq!(s.name, name);

        assert!(mgr.set_snapshot_kind(id, SnapshotKind::ApplyOnSave));
        assert_eq!(
            mgr.get_snapshot(&id).unwrap().kind,
            SnapshotKind::ApplyOnSave
        );

        // Unknown id is a no-op that reports failure.
        assert!(!mgr.set_snapshot_kind(Uuid::new_v4(), SnapshotKind::ApplyOnRecall));
    }

    #[test]
    fn cues_with_scope_override_for_filters_by_snapshot_and_override() {
        use crate::model::snapshot::ScopeTemplate;

        let mut mgr = CueManager::new(CueList::default());
        let snap_a = make_snapshot("A");
        let snap_b = make_snapshot("B");
        let a = snap_a.id;
        let b = snap_b.id;
        mgr.add_snapshot(snap_a);
        mgr.add_snapshot(snap_b);

        // (a) snapshot A with an override — should match.
        let mut cue_a_override = Cue::new(1.0, "A+override".into()).with_snapshot_id(a);
        cue_a_override.scope_override = Some(ScopeTemplate::new("ov".into(), vec![]));
        let cue_a_override_id = cue_a_override.id;
        mgr.add_cue(cue_a_override);
        // (b) snapshot A without an override — should NOT match.
        mgr.add_cue(Cue::new(2.0, "A".into()).with_snapshot_id(a));
        // (c) snapshot B with an override — should NOT match a query for A.
        let mut cue_b_override = Cue::new(3.0, "B+override".into()).with_snapshot_id(b);
        cue_b_override.scope_override = Some(ScopeTemplate::new("ov".into(), vec![]));
        mgr.add_cue(cue_b_override);

        let matches = mgr.cues_with_scope_override_for(a);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].id, cue_a_override_id);

        // Unknown snapshot id → no matches.
        assert!(mgr.cues_with_scope_override_for(Uuid::new_v4()).is_empty());
    }

    #[test]
    fn resolve_snapshot_by_uuid_first() {
        let mut mgr = CueManager::new(CueList::default());
        let snap = make_snapshot("Verse 1");
        let id = snap.id;
        mgr.add_snapshot(snap);

        let resolved = mgr.resolve_snapshot(&id.to_string());
        assert!(resolved.is_some());
        assert_eq!(resolved.unwrap().id, id);
    }

    #[test]
    fn resolve_snapshot_by_name_case_insensitive() {
        let mut mgr = CueManager::new(CueList::default());
        mgr.add_snapshot(make_snapshot("Verse 1"));

        // Exact match.
        assert!(mgr.resolve_snapshot("Verse 1").is_some());
        // Case-insensitive match.
        assert!(mgr.resolve_snapshot("verse 1").is_some());
        assert!(mgr.resolve_snapshot("VERSE 1").is_some());
    }

    #[test]
    fn resolve_snapshot_returns_none_for_unknown_identifier() {
        let mut mgr = CueManager::new(CueList::default());
        mgr.add_snapshot(make_snapshot("Verse 1"));
        assert!(mgr.resolve_snapshot("Chorus").is_none());
        // Random UUID that doesn't exist.
        assert!(mgr.resolve_snapshot(&Uuid::new_v4().to_string()).is_none());
    }

    #[test]
    fn resolve_snapshot_uuid_takes_precedence_over_name() {
        // If a snapshot's name happens to look like a UUID and ANOTHER
        // snapshot's id matches that UUID, the UUID lookup should win.
        let mut mgr = CueManager::new(CueList::default());
        let target = make_snapshot("Real");
        let target_id = target.id;
        let mut decoy = make_snapshot(&target_id.to_string());
        decoy.name = target_id.to_string();
        mgr.add_snapshot(target);
        mgr.add_snapshot(decoy);

        // Looking up by the UUID string should hit the target by id, not
        // the decoy by name.
        let resolved = mgr.resolve_snapshot(&target_id.to_string()).unwrap();
        assert_eq!(resolved.id, target_id);
        assert_eq!(resolved.name, "Real");
    }

    #[test]
    fn apply_snapshot_edits_merges_and_stamps_only_real_changes() {
        use crate::model::channel::ChannelId;
        use crate::model::parameter::{ParameterAddress, ParameterPath, ParameterValue};
        use crate::model::snapshot::SnapshotCellEdit;

        let mut mgr = CueManager::new(CueList::default());
        let cache = Arc::new(RecallCache::new());
        mgr.set_model_gen(cache.clone());
        let snap = make_snapshot("Verse 1");
        let id = snap.id;
        mgr.add_snapshot(snap);
        let stamp = mgr.get_snapshot(&id).unwrap().modified_at;
        let generation = cache.generation();

        let addr = ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::Fader,
        };
        let edits = [SnapshotCellEdit {
            addr: addr.clone(),
            value: Some(ParameterValue::Float(-6.0)),
            in_scope: Some(true),
        }];

        std::thread::sleep(std::time::Duration::from_millis(5));
        let (name, applied) = mgr.apply_snapshot_edits(id, &edits, 8, 16, 8).unwrap();
        assert_eq!(name, "Verse 1");
        assert_eq!((applied.values, applied.scope), (1, 1));
        let snap = mgr.get_snapshot(&id).unwrap();
        assert_eq!(snap.data.values[&addr], ParameterValue::Float(-6.0));
        assert!(snap.scope.contains(&addr));
        assert!(snap.modified_at > stamp, "an edit is a modification");
        assert!(
            cache.generation() > generation,
            "pre-resolved recalls are stale"
        );

        // The same edits again: nothing changes, so nothing is stamped.
        let stamp = snap.modified_at;
        let generation = cache.generation();
        let (_, applied) = mgr.apply_snapshot_edits(id, &edits, 8, 16, 8).unwrap();
        assert!(!applied.any());
        assert_eq!(mgr.get_snapshot(&id).unwrap().modified_at, stamp);
        assert_eq!(cache.generation(), generation);

        // A snapshot deleted while the editor was open.
        assert!(
            mgr.apply_snapshot_edits(Uuid::new_v4(), &edits, 8, 16, 8)
                .is_none()
        );
    }

    /// Repro recall-5: an edit to another cue must not move the playhead.
    #[test]
    fn cue_edits_keep_the_playhead_on_its_cue() {
        // On cue 5 of 1..=8; returns the manager and the cue ids.
        let on_cue_5 = || {
            let mut mgr = CueManager::new(CueList::default());
            let mut ids = Vec::new();
            for n in 1..=8 {
                let cue = make_cue(n as f32, &format!("Cue {n}"));
                ids.push(cue.id);
                mgr.add_cue(cue);
            }
            for _ in 0..5 {
                mgr.go_next();
            }
            assert_eq!(mgr.current_cue().unwrap().cue_number, 5.0);
            (mgr, ids)
        };
        let mut wrong = Vec::new();
        let mut check = |what: &str, mut mgr: CueManager| {
            let current = mgr.current_cue().map(|c| c.cue_number);
            let go = mgr.go_next().map(|c| c.cue_number);
            if (current, go) != (Some(5.0), Some(6.0)) {
                wrong.push(format!("{what}: current {current:?}, GO fires {go:?}"));
            }
        };

        // Controls: edits after the current cue, and an edit that keeps order.
        let (mut mgr, ids) = on_cue_5();
        assert!(mgr.remove_cue(ids[7]));
        mgr.add_cue(make_cue(7.5, "Late"));
        check("control: edits below the playhead", mgr);
        let (mgr, _) = on_cue_5();
        check("control: no edit", mgr);

        let (mut mgr, ids) = on_cue_5();
        assert!(mgr.remove_cue(ids[1]));
        check("delete cue 2", mgr);

        let (mut mgr, _) = on_cue_5();
        mgr.add_cue(make_cue(2.5, "Inserted"));
        check("add cue 2.5", mgr);

        let (mut mgr, ids) = on_cue_5();
        assert!(mgr.update_cue(
            ids[1],
            Some(7.5),
            None,
            None,
            None,
            None,
            vec![],
            String::new()
        ));
        check("renumber cue 2 to 7.5", mgr);

        assert!(wrong.is_empty(), "expected current 5, GO 6; got {wrong:#?}");
    }

    /// With the current cue deleted, GO and Prev go to its neighbours, and no
    /// other cue passes for current.
    #[test]
    fn deleting_the_current_cue_leaves_the_playhead_between_its_neighbours() {
        let on_cue = |n: usize| {
            let mut mgr = CueManager::new(CueList::default());
            for i in 1..=4 {
                mgr.add_cue(make_cue(i as f32, "C"));
            }
            for _ in 0..n {
                mgr.go_next();
            }
            let id = mgr.current_cue().unwrap().id;
            mgr.remove_cue(id);
            assert!(mgr.current_cue().is_none());
            mgr
        };
        let go = |mut mgr: CueManager| mgr.go_next().map(|c| c.cue_number);
        let prev = |mut mgr: CueManager| mgr.go_previous().map(|c| c.cue_number);
        assert_eq!((go(on_cue(1)), prev(on_cue(1))), (Some(2.0), None));
        assert_eq!((go(on_cue(3)), prev(on_cue(3))), (Some(4.0), Some(2.0)));
        assert_eq!((go(on_cue(4)), prev(on_cue(4))), (None, Some(3.0)));

        // Edits around the gap keep it in place; deleting the next one too.
        let mut mgr = on_cue(3);
        mgr.add_cue(make_cue(1.5, "Above"));
        assert_eq!(mgr.next_cue().unwrap().cue_number, 4.0);
        let last = mgr.next_cue().unwrap().id;
        mgr.remove_cue(last);
        assert_eq!(mgr.next_cue().map(|c| c.cue_number), None);
        // What is added there, or after the end, is reached.
        mgr.add_cue(make_cue(3.0, "Again"));
        assert_eq!((go(mgr), prev(on_cue(3))), (Some(3.0), Some(2.0)));
        let mut mgr = on_cue(1);
        while let Some(id) = mgr.cue_list.cues.first().map(|c| c.id) {
            mgr.remove_cue(id);
        }
        mgr.add_cue(make_cue(0.5, "New list"));
        assert_eq!(go(mgr), Some(0.5));
    }
}
