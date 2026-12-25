use std::collections::{HashMap, HashSet};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::channel::ChannelId;
use super::palette::ChannelPalette;
use super::parameter::{
    PaletteKind, ParameterAddress, ParameterPath, ParameterSection, ParameterValue, TimingCategory,
};

/// Reusable scope template — defines which channels and sections to capture/recall.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScopeTemplate {
    pub id: Uuid,
    pub name: String,
    pub channel_scopes: Vec<ChannelScope>,
}

impl ScopeTemplate {
    /// Take over the pre-waits and fades of `other` for the channels both
    /// have, in place of the ones here.
    pub fn take_timings_from(&mut self, other: &ScopeTemplate) {
        for scope in &mut self.channel_scopes {
            scope.category_timings = other
                .channel_scopes
                .iter()
                .find(|o| o.channel == scope.channel)
                .map(|o| o.category_timings.clone())
                .unwrap_or_default();
        }
    }

    /// Create a new scope template with a generated ID.
    pub fn new(name: String, channel_scopes: Vec<ChannelScope>) -> Self {
        Self {
            id: Uuid::new_v4(),
            name,
            channel_scopes,
        }
    }

    /// Check if a parameter address is within this scope.
    ///
    /// Reads BOTH the new per-path `paths` field (the v8+ source of truth)
    /// AND the legacy per-section `sections` field (kept for v7 back-compat).
    /// New scopes write only `paths`; the migration helper expands legacy
    /// section selections into paths the first time the scope editor opens
    /// a v7 template.
    pub fn contains(&self, addr: &ParameterAddress) -> bool {
        let section = addr.parameter.section();
        self.channel_scopes.iter().any(|cs| {
            cs.channel == addr.channel
                && (cs.paths.contains(&addr.parameter) || cs.sections.contains(&section))
        })
    }

    /// True if any `ChannelScope` has per-category timing configured.
    /// Used to decide whether to use the new timed-recall path or the
    /// legacy single-fade-time path.
    pub fn has_any_category_timing(&self) -> bool {
        self.channel_scopes
            .iter()
            .any(|cs| !cs.category_timings.is_empty())
    }

    /// Look up the timing for a specific channel + category. Returns default
    /// (0/0) if no timing is configured for that combination.
    pub fn timing_for(&self, channel: &ChannelId, cat: TimingCategory) -> CategoryTiming {
        self.channel_scopes
            .iter()
            .find(|cs| cs.channel == *channel)
            .map(|cs| cs.timing_for(cat))
            .unwrap_or_default()
    }

    /// Put one cell in or out of this scope, leaving every other cell as it
    /// is. Returns whether the scope changed.
    ///
    /// Taking a cell out has to reach every entry that keeps it in: a scope
    /// can hold several `ChannelScope`s for one channel, and a legacy
    /// `sections` entry covers the cell without naming it. Such an entry is
    /// expanded into paths first (hence the aux/group/matrix counts), then
    /// the one path is removed.
    pub fn set_cell(
        &mut self,
        addr: &ParameterAddress,
        in_scope: bool,
        aux_count: u16,
        group_count: u16,
        matrix_count: u16,
    ) -> bool {
        if self.contains(addr) == in_scope {
            return false;
        }
        if in_scope {
            match self
                .channel_scopes
                .iter_mut()
                .find(|cs| cs.channel == addr.channel)
            {
                Some(cs) => {
                    cs.paths.insert(addr.parameter.clone());
                }
                None => self.channel_scopes.push(ChannelScope::new(
                    addr.channel.clone(),
                    HashSet::from([addr.parameter.clone()]),
                )),
            }
        } else {
            let section = addr.parameter.section();
            for cs in self
                .channel_scopes
                .iter_mut()
                .filter(|cs| cs.channel == addr.channel)
            {
                if cs.sections.contains(&section) {
                    cs.migrate_sections_to_paths(aux_count, group_count, matrix_count);
                }
                cs.paths.remove(&addr.parameter);
            }
            // An entry left with nothing in it says nothing; one that still
            // carries timings is kept for them.
            self.channel_scopes.retain(|cs| {
                !(cs.paths.is_empty() && cs.sections.is_empty() && cs.category_timings.is_empty())
            });
        }
        true
    }

    /// Enumerate every concrete `ParameterAddress` this scope selects.
    ///
    /// Legacy `sections` entries are expanded on a clone (via
    /// `migrate_sections_to_paths`) so v7 templates enumerate correctly
    /// without mutating the source; aux/group/matrix counts come from the
    /// show config so the path enumeration matches the configured sends.
    /// Returned as a set — two `ChannelScope`s naming the same channel/path
    /// never double-count.
    pub fn enumerate_addresses(
        &self,
        aux_count: u16,
        group_count: u16,
        matrix_count: u16,
    ) -> HashSet<ParameterAddress> {
        let mut out = HashSet::new();
        for cs in &self.channel_scopes {
            let mut migrated = cs.clone();
            migrated.migrate_sections_to_paths(aux_count, group_count, matrix_count);
            for path in migrated.paths {
                out.insert(ParameterAddress {
                    channel: cs.channel.clone(),
                    parameter: path,
                });
            }
        }
        out
    }
}

/// Longest pre-wait or fade the scope editor offers, in seconds.
pub const MAX_TIMING_SECS: f32 = 30.0;

/// Per-category pre-wait and fade timing for snapshot recalls.
/// Stored per-channel per-category on `ChannelScope`.
///
/// Both fields are clamped on load. A show saved with a NaN timing holds
/// `null` there, which a plain `f32` field refuses, so the whole show used to
/// fail to load (audit H3).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CategoryTiming {
    /// Delay before this category starts (seconds). Default 0.0.
    #[serde(default, deserialize_with = "timing_secs")]
    pub pre_wait_secs: f32,
    /// Fade duration for continuous params in this category (seconds).
    /// Ignored for `TimingCategory::Mute` (always instant after pre-wait).
    /// Default 0.0 (instant).
    #[serde(default, deserialize_with = "timing_secs")]
    pub fade_time_secs: f32,
}

impl CategoryTiming {
    /// Clamp a seconds value to `0.0..=MAX_TIMING_SECS`. NaN reads as zero.
    pub fn clamp_secs(secs: f32) -> f32 {
        if secs.is_nan() {
            0.0
        } else {
            secs.clamp(0.0, MAX_TIMING_SECS)
        }
    }

    /// The pre-wait as a `Duration`, zero if the stored value is unusable.
    pub fn pre_wait(&self) -> Duration {
        secs_to_duration(self.pre_wait_secs)
    }

    /// The fade time as a `Duration`, zero if the stored value is unusable.
    pub fn fade_time(&self) -> Duration {
        secs_to_duration(self.fade_time_secs)
    }
}

/// Seconds to `Duration`. `Duration::from_secs_f32` panics on a negative,
/// NaN or out-of-range value, which mid-recall used to leave dirty
/// suppression stuck on (audit H3). Here any of those reads as zero.
pub fn secs_to_duration(secs: f32) -> Duration {
    Duration::try_from_secs_f32(secs).unwrap_or(Duration::ZERO)
}

/// Load a timing field: `null` (a NaN, as serde_json writes it) reads as zero
/// and anything else is clamped by [`CategoryTiming::clamp_secs`].
fn timing_secs<'de, D: serde::Deserializer<'de>>(d: D) -> Result<f32, D::Error> {
    Ok(Option::<f32>::deserialize(d)?.map_or(0.0, CategoryTiming::clamp_secs))
}

/// Which parameters are in scope for a specific channel.
///
/// Carries both the new per-`ParameterPath` granularity (`paths`, v8+) and the
/// legacy per-`ParameterSection` field (`sections`, v7 and earlier). The two
/// fields are read additively by `ScopeTemplate::contains` so legacy show files
/// keep working without a load-time migration. New scopes write only to
/// `paths`; `migrate_sections_to_paths` expands the legacy field into the new
/// one when the scope editor first touches a legacy template.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChannelScope {
    pub channel: ChannelId,
    /// Per-path scope (new in v8). Maximum granularity — every distinct
    /// `ParameterPath` is independently selectable.
    #[serde(default)]
    pub paths: HashSet<ParameterPath>,
    /// Legacy per-section scope (v7 and earlier). Empty for new scopes; kept
    /// populated only for legacy templates that haven't yet been edited.
    #[serde(default)]
    pub sections: HashSet<ParameterSection>,
    /// Per-category recall timing (pre-wait + fade). Empty = all instant.
    #[serde(default)]
    pub category_timings: HashMap<TimingCategory, CategoryTiming>,
}

impl ChannelScope {
    /// Build a new path-granularity ChannelScope (v8+ style).
    pub fn new(channel: ChannelId, paths: HashSet<ParameterPath>) -> Self {
        Self {
            channel,
            paths,
            sections: HashSet::new(),
            category_timings: HashMap::new(),
        }
    }

    /// Build a legacy section-granularity ChannelScope. Used by tests and the
    /// section→path migration helper.
    pub fn from_sections(channel: ChannelId, sections: HashSet<ParameterSection>) -> Self {
        Self {
            channel,
            paths: HashSet::new(),
            sections,
            category_timings: HashMap::new(),
        }
    }

    /// Look up the recall timing for a category on this channel.
    /// Returns default (0/0) if no timing is configured.
    pub fn timing_for(&self, cat: TimingCategory) -> CategoryTiming {
        self.category_timings.get(&cat).cloned().unwrap_or_default()
    }

    /// Expand the legacy `sections` field into `paths` (every applicable path
    /// whose section is in `sections` is added). Called by the scope editor
    /// when it loads a legacy template so subsequent edits operate on paths.
    /// Idempotent — safe to call repeatedly. The aux/group/matrix counts come
    /// from the show config so the path enumeration respects the actual
    /// number of sends configured.
    pub fn migrate_sections_to_paths(
        &mut self,
        aux_count: u16,
        group_count: u16,
        matrix_count: u16,
    ) {
        if self.sections.is_empty() {
            return;
        }
        for path in
            ParameterPath::applicable_to(&self.channel, aux_count, group_count, matrix_count)
        {
            if self.sections.contains(&path.section()) {
                self.paths.insert(path);
            }
        }
        self.sections.clear();
    }
}

/// One hand edit of a snapshot cell, made in the scope editor and written
/// when the editor's OK is pressed.
#[derive(Clone, Debug, PartialEq)]
pub struct SnapshotCellEdit {
    pub addr: ParameterAddress,
    /// The value to store. `None` leaves the stored value, or its absence,
    /// as it is.
    pub value: Option<ParameterValue>,
    /// Put the cell in (`true`) or out of (`false`) the snapshot's own
    /// scope. `None` leaves the scope as it is.
    pub in_scope: Option<bool>,
}

/// What [`Snapshot::apply_cell_edits`] changed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CellEditsApplied {
    /// Stored values written (a value equal to the stored one is not one).
    pub values: usize,
    /// Cells put in or out of the scope.
    pub scope: usize,
}

impl CellEditsApplied {
    pub fn any(&self) -> bool {
        self.values > 0 || self.scope > 0
    }
}

/// How the scope interacts with capture and recall.
///
/// Two modes mirroring the WFS-DIY snapshot system:
///
/// - **`ApplyOnSave`** (default, current behaviour): the scope filters at
///   CAPTURE time. Only in-scope parameters are stored in `SnapshotData`. The
///   stored data IS the scope — there's nothing outside it to recall later, so
///   "recall without scope" is a no-op.
///
/// - **`ApplyOnRecall`**: every live parameter is captured (the scope is
///   ignored at capture time). At RECALL time the scope is used as an
///   exclusion filter. The operator can also "Recall without scope" to
///   restore the entire saved state in one shot — useful for jumping into a
///   cue list mid-show without dragging accumulated partial changes along.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SnapshotKind {
    /// Scope is applied when capturing — only in-scope parameters are stored.
    /// (Current S21_HiJack behaviour, kept as the default for v7 back-compat.)
    #[default]
    ApplyOnSave,
    /// Every live parameter is captured; scope filters at recall time only.
    ApplyOnRecall,
}

/// A captured snapshot of console parameters.
///
/// `Deserialize` is implemented manually so v8 show files (which have a
/// `eq_palette_refs: HashMap<ChannelId, Uuid>` field) load into the new
/// `palette_refs: HashMap<(ChannelId, PaletteKind), Uuid>` map by remapping
/// each entry to `(channel, PaletteKind::Eq) → uuid`. New v9 files only
/// write the `palette_refs` field; legacy `eq_palette_refs` is ignored on
/// the way out.
#[derive(Clone, Debug, Serialize)]
pub struct Snapshot {
    pub id: Uuid,
    pub name: String,
    /// The scope used when this snapshot was captured.
    pub scope: ScopeTemplate,
    /// How the scope interacts with capture and recall. New in v8 — old v7
    /// snapshots load with the default `ApplyOnSave`, which preserves their
    /// captured-data semantics exactly.
    pub kind: SnapshotKind,
    /// The stored parameter values.
    pub data: SnapshotData,
    /// Per-section palette references: `(channel, kind) → palette UUID`.
    /// When set, recall uses palette values instead of the snapshot's stored
    /// values for that section on that channel. New in v9 — replaces the v8
    /// `eq_palette_refs` field. Lookup is done at recall time so changes to
    /// a palette ripple to every linked snapshot automatically.
    #[serde(with = "palette_refs_serde")]
    pub palette_refs: HashMap<(ChannelId, PaletteKind), Uuid>,
    pub created_at: DateTime<Utc>,
    pub modified_at: DateTime<Utc>,
    /// The identifier of this snapshot's cue in Go.dot (8 characters of
    /// Crockford base32), drawn by the first capture into Go.dot and sent
    /// again by every later one, which then updates that cue instead of
    /// making another. Also what the "Go.dot: fire this snapshot's cue"
    /// triggers fire. `None` until captured. New in v20.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub godot_cue_id: Option<String>,
}

impl Snapshot {
    /// Create a new snapshot with generated ID and current timestamps.
    pub fn new(name: String, scope: ScopeTemplate, data: SnapshotData, kind: SnapshotKind) -> Self {
        let now = Utc::now();
        Self {
            id: Uuid::new_v4(),
            name,
            scope,
            kind,
            data,
            palette_refs: HashMap::new(),
            created_at: now,
            modified_at: now,
            godot_cue_id: None,
        }
    }

    /// Look up the palette UUID (if any) for the parameter at `addr`.
    /// Returns None when the parameter's section has no `PaletteKind`, or
    /// when no palette is linked for that `(channel, kind)`. Used by the
    /// snapshot engine to substitute palette values during recall.
    pub fn palette_ref_for(&self, addr: &ParameterAddress) -> Option<Uuid> {
        let kind = addr.parameter.section().palette_kind()?;
        self.palette_refs
            .get(&(addr.channel.clone(), kind))
            .copied()
    }

    /// Apply hand edits of single cells: a new stored value, a place in or
    /// out of the snapshot's own scope, or both. Everything else in the
    /// snapshot is left alone, so this merges with whatever else changed it
    /// meanwhile. Returns what actually changed; the caller stamps
    /// `modified_at` (see `CueManager::apply_snapshot_edits`).
    pub fn apply_cell_edits(
        &mut self,
        edits: &[SnapshotCellEdit],
        aux_count: u16,
        group_count: u16,
        matrix_count: u16,
    ) -> CellEditsApplied {
        let mut applied = CellEditsApplied::default();
        for edit in edits {
            if let Some(value) = &edit.value
                && self.data.values.get(&edit.addr) != Some(value)
            {
                self.data.values.insert(edit.addr.clone(), value.clone());
                applied.values += 1;
            }
            if let Some(in_scope) = edit.in_scope
                && self
                    .scope
                    .set_cell(&edit.addr, in_scope, aux_count, group_count, matrix_count)
            {
                applied.scope += 1;
            }
        }
        applied
    }

    /// Number of captured values inside the snapshot's own scope: what a
    /// scoped recall sends from the stored data (linked palettes can add
    /// more). Same test as [`ScopeTemplate::contains`], but with the scope
    /// indexed by channel first, since an "On recall" snapshot can hold
    /// tens of thousands of values.
    pub fn in_scope_value_count(&self) -> usize {
        let mut by_channel: HashMap<&ChannelId, Vec<&ChannelScope>> = HashMap::new();
        for cs in &self.scope.channel_scopes {
            by_channel.entry(&cs.channel).or_default().push(cs);
        }
        self.data
            .values
            .keys()
            .filter(|addr| {
                by_channel.get(&addr.channel).is_some_and(|scopes| {
                    let section = addr.parameter.section();
                    scopes.iter().any(|cs| {
                        cs.paths.contains(&addr.parameter) || cs.sections.contains(&section)
                    })
                })
            })
            .count()
    }

    /// Number of parameter addresses in `scope` that a recall would NOT send —
    /// neither the captured data nor a linked palette supplies them.
    ///
    /// Meaningful for `ApplyOnSave` snapshots: their data was filtered at
    /// capture, so a scope widened past the captured set names addresses that
    /// are silently skipped at recall until a re-capture fills them. Palette-
    /// linked sections are NOT counted: `resolve_recall_values` emits linked-
    /// palette params regardless of scope (its phase 2), so widening into a
    /// linked section does not actually drop them. The caller gates by `kind` —
    /// for `ApplyOnRecall` snapshots (which captured everything) the count is
    /// not a recall risk. Aux/group/matrix counts feed legacy-section expansion
    /// in `enumerate_addresses`.
    pub fn missing_scope_value_count(
        &self,
        scope: &ScopeTemplate,
        palettes: &HashMap<Uuid, ChannelPalette>,
        aux_count: u16,
        group_count: u16,
        matrix_count: u16,
    ) -> usize {
        scope
            .enumerate_addresses(aux_count, group_count, matrix_count)
            .iter()
            .filter(|addr| !self.recall_supplies_value(addr, palettes))
            .count()
    }

    /// Whether a recall would actually send a value for `addr` — either the
    /// captured data holds it, or a linked palette supplies it. Mirrors the two
    /// value sources in `resolve_recall_values` (stored data, plus linked-
    /// palette params which apply regardless of scope).
    fn recall_supplies_value(
        &self,
        addr: &ParameterAddress,
        palettes: &HashMap<Uuid, ChannelPalette>,
    ) -> bool {
        if self.data.values.contains_key(addr) {
            return true;
        }
        match self.palette_ref_for(addr) {
            Some(palette_id) => palettes
                .get(&palette_id)
                .and_then(|p| p.effective_value(&addr.parameter))
                .is_some(),
            None => false,
        }
    }
}

/// Resolve the effective parameter values for a snapshot recall, applying
/// palette overrides where linked. Returns all `(address, value)` pairs that
/// should be sent — both snapshot-stored values (with palette substitution)
/// and palette-only values not present in the snapshot data.
///
/// When `ignore_scope` is true, every stored/palette parameter is included;
/// otherwise only those within `scope` are returned.
pub fn resolve_recall_values<'a>(
    snapshot: &'a Snapshot,
    scope: &ScopeTemplate,
    palettes: &'a HashMap<Uuid, ChannelPalette>,
    ignore_scope: bool,
) -> Vec<(ParameterAddress, &'a ParameterValue)> {
    use std::collections::HashSet;

    let mut out = Vec::new();
    let mut palette_params_seen: HashSet<(Uuid, ParameterAddress)> = HashSet::new();

    // 1. Walk snapshot data, substituting palette values where linked.
    for (addr, snap_value) in &snapshot.data.values {
        if !ignore_scope && !scope.contains(addr) {
            continue;
        }
        let effective_value = if let Some(palette_id) = snapshot.palette_ref_for(addr) {
            if let Some(palette) = palettes.get(&palette_id) {
                palette_params_seen.insert((palette_id, addr.clone()));
                // `effective_value` returns the live in-session overlay value
                // when present, else the permanent stored value — so adjustments
                // ripple to every linked snapshot without re-capture.
                palette
                    .effective_value(&addr.parameter)
                    .unwrap_or(snap_value)
            } else {
                snap_value
            }
        } else {
            snap_value
        };
        out.push((addr.clone(), effective_value));
    }

    // 2. Palette-only values: parameters supplied by a linked palette that
    //    aren't already in the snapshot data. A palette link is an explicit
    //    per-snapshot instruction, so these are applied REGARDLESS of scope
    //    (otherwise a Fader/Pan-scoped snapshot would silently drop a linked
    //    EQ/Dyn palette). Only the params matching the linked kind's section
    //    are emitted, and each (palette, address) is emitted once — deduped
    //    against phase 1 and across multiple kind-links via `palette_params_seen`.
    for ((channel, kind), palette_id) in &snapshot.palette_refs {
        let Some(palette) = palettes.get(palette_id) else {
            continue;
        };
        let section = kind.section();
        // Iterate effective values (in-session overlay wins) so palette-only
        // params also ripple their live adjustments.
        for (param_path, value) in palette.iter_effective() {
            if param_path.section() != section {
                continue;
            }
            let addr = ParameterAddress {
                channel: channel.clone(),
                parameter: param_path.clone(),
            };
            if !palette_params_seen.insert((*palette_id, addr.clone())) {
                continue;
            }
            out.push((addr, value));
        }
    }

    out
}

// Manual Deserialize impl: accepts both v8 (`eq_palette_refs: HashMap<ChannelId, Uuid>`)
// and v9 (`palette_refs: HashMap<(ChannelId, PaletteKind), Uuid>`) shapes, and merges
// any legacy entries into the new map keyed by `(channel, PaletteKind::Eq)`.
impl<'de> serde::Deserialize<'de> for Snapshot {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct LegacyEqRefEntry {
            channel: ChannelId,
            palette_id: Uuid,
        }

        #[derive(Deserialize)]
        struct ShadowSnapshot {
            id: Uuid,
            name: String,
            scope: ScopeTemplate,
            #[serde(default)]
            kind: SnapshotKind,
            data: SnapshotData,
            /// v9 field — new shape.
            #[serde(default, with = "palette_refs_serde")]
            palette_refs: HashMap<(ChannelId, PaletteKind), Uuid>,
            /// v8 legacy field — present on older show files.
            #[serde(default)]
            eq_palette_refs: Vec<LegacyEqRefEntry>,
            created_at: DateTime<Utc>,
            modified_at: DateTime<Utc>,
            /// v20 field — absent from older show files.
            #[serde(default)]
            godot_cue_id: Option<String>,
        }

        let mut shadow = ShadowSnapshot::deserialize(deserializer)?;
        // Merge legacy v8 entries into the new map keyed by Eq kind.
        for entry in shadow.eq_palette_refs.drain(..) {
            shadow
                .palette_refs
                .insert((entry.channel, PaletteKind::Eq), entry.palette_id);
        }
        Ok(Snapshot {
            id: shadow.id,
            name: shadow.name,
            scope: shadow.scope,
            kind: shadow.kind,
            data: shadow.data,
            palette_refs: shadow.palette_refs,
            created_at: shadow.created_at,
            modified_at: shadow.modified_at,
            godot_cue_id: shadow.godot_cue_id,
        })
    }
}

/// Parameter values captured within a scope.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SnapshotData {
    /// Serialized as a Vec of entries since ParameterAddress isn't a valid JSON key.
    #[serde(with = "parameter_map")]
    pub values: HashMap<ParameterAddress, ParameterValue>,
}

/// Custom serde for HashMap<ParameterAddress, ParameterValue> — serializes as a Vec of entries.
mod parameter_map {
    use super::*;
    use serde::{Deserializer, Serializer};

    #[derive(Serialize, Deserialize)]
    struct Entry {
        address: ParameterAddress,
        value: ParameterValue,
    }

    pub fn serialize<S>(
        map: &HashMap<ParameterAddress, ParameterValue>,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let entries: Vec<Entry> = map
            .iter()
            .map(|(k, v)| Entry {
                address: k.clone(),
                value: v.clone(),
            })
            .collect();
        entries.serialize(serializer)
    }

    pub fn deserialize<'de, D>(
        deserializer: D,
    ) -> Result<HashMap<ParameterAddress, ParameterValue>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let entries: Vec<Entry> = Vec::deserialize(deserializer)?;
        Ok(entries.into_iter().map(|e| (e.address, e.value)).collect())
    }
}

/// Custom serde for `HashMap<(ChannelId, PaletteKind), Uuid>` — serialized as
/// a Vec of entries since neither `ChannelId` (tagged enum) nor a tuple key
/// is a valid JSON map key. New in v9; v8 used a simpler `(ChannelId, Uuid)`
/// shape under the field name `eq_palette_refs` — handled by `Snapshot`'s
/// custom `Deserialize` impl above.
mod palette_refs_serde {
    use super::*;
    use serde::{Deserializer, Serializer};

    #[derive(Serialize, Deserialize)]
    struct Entry {
        channel: ChannelId,
        kind: PaletteKind,
        palette_id: Uuid,
    }

    pub fn serialize<S>(
        map: &HashMap<(ChannelId, PaletteKind), Uuid>,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let entries: Vec<Entry> = map
            .iter()
            .map(|((ch, kind), v)| Entry {
                channel: ch.clone(),
                kind: *kind,
                palette_id: *v,
            })
            .collect();
        entries.serialize(serializer)
    }

    pub fn deserialize<'de, D>(
        deserializer: D,
    ) -> Result<HashMap<(ChannelId, PaletteKind), Uuid>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let entries: Vec<Entry> = Vec::deserialize(deserializer)?;
        Ok(entries
            .into_iter()
            .map(|e| ((e.channel, e.kind), e.palette_id))
            .collect())
    }
}

impl SnapshotData {
    pub fn new() -> Self {
        Self {
            values: HashMap::new(),
        }
    }

    pub fn parameter_count(&self) -> usize {
        self.values.len()
    }
}

impl Default for SnapshotData {
    fn default() -> Self {
        Self::new()
    }
}

/// Ordered list of cues for a show.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CueList {
    pub id: Uuid,
    pub name: String,
    pub cues: Vec<Cue>,
}

impl CueList {
    pub fn new(name: String) -> Self {
        Self {
            id: Uuid::new_v4(),
            name,
            cues: Vec::new(),
        }
    }
}

impl Default for CueList {
    fn default() -> Self {
        Self::new("Main".to_string())
    }
}

/// A single cue in the cue list.
///
/// A cue targets either a console memory row (fires
/// `/Snapshots/Current_Snapshot <n>`), an S21HiJack snapshot overlay
/// (parameter + palette substitution), or both. At least one must be set
/// for the cue to do anything on recall; the UI enforces this.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Cue {
    pub id: Uuid,
    /// Supports decimal cue numbers (e.g., 1.0, 1.5, 2.0).
    pub cue_number: f32,
    pub name: String,
    /// 1-based row in the desk's snapshot memory. When set, recall fires
    /// `/Snapshots/Current_Snapshot <n>` before any parameter overlay.
    /// Multiple cues can target the same row.
    #[serde(default)]
    pub console_snapshot: Option<i32>,
    /// Optional S21HiJack snapshot whose parameter overlay + palette refs
    /// apply on recall. When `None`, the cue is row-only (no overlay).
    #[serde(default)]
    pub snapshot_id: Option<Uuid>,
    /// If set, overrides the snapshot's built-in scope for this cue.
    pub scope_override: Option<ScopeTemplate>,
    /// QLab cue identifier for trigger mapping.
    ///
    /// **Deprecated (v0.1.2):** never read or written by any code — superseded
    /// by `triggers`. Kept (skip-serialized when `None`) so older builds can
    /// still load show files written by this one. Slated for removal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qlab_cue_id: Option<String>,
    /// External triggers fired when this cue is recalled, in addition to the
    /// console memory row + snapshot overlay: OSC (QLab / LiveProfessor /
    /// custom) and MIDI (CC / Note / Program Change). New in v0.1.2; older show
    /// files load with an empty list.
    #[serde(default)]
    pub triggers: Vec<crate::model::cue_trigger::CueTrigger>,
    /// Notes for the operator.
    pub notes: String,
}

impl Cue {
    pub fn new(cue_number: f32, name: String) -> Self {
        Self {
            id: Uuid::new_v4(),
            cue_number,
            name,
            console_snapshot: None,
            snapshot_id: None,
            scope_override: None,
            qlab_cue_id: None,
            triggers: Vec::new(),
            notes: String::new(),
        }
    }

    pub fn with_snapshot_id(mut self, snapshot_id: Uuid) -> Self {
        self.snapshot_id = Some(snapshot_id);
        self
    }

    pub fn with_console_snapshot(mut self, row: i32) -> Self {
        self.console_snapshot = Some(row);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::parameter::ParameterPath;

    #[test]
    fn unusable_timings_load_clamped() {
        // `null` is how serde_json writes a NaN; a plain f32 field refused it
        // and the whole show failed to load (audit H3). `1e39` reads as an
        // infinite f32.
        let t: CategoryTiming =
            serde_json::from_str(r#"{"pre_wait_secs": null, "fade_time_secs": 1e39}"#).unwrap();
        assert_eq!(t.pre_wait_secs, 0.0);
        assert_eq!(t.fade_time_secs, MAX_TIMING_SECS);
        let t: CategoryTiming =
            serde_json::from_str(r#"{"pre_wait_secs": -2.5, "fade_time_secs": 1.25}"#).unwrap();
        assert_eq!(
            t,
            CategoryTiming {
                pre_wait_secs: 0.0,
                fade_time_secs: 1.25
            }
        );
        let t: CategoryTiming = serde_json::from_str("{}").unwrap();
        assert_eq!(t, CategoryTiming::default());
    }

    /// The Go.dot cue id survives a save and a load (through the
    /// hand-written Deserialize), is left out while there is none, and a
    /// snapshot from before it loads without one.
    #[test]
    fn godot_cue_id_round_trips_and_is_optional() {
        let mut snap = Snapshot::new(
            "Verse 1".into(),
            ScopeTemplate::new("S".into(), vec![]),
            SnapshotData::new(),
            SnapshotKind::ApplyOnSave,
        );
        assert_eq!(snap.godot_cue_id, None);
        let json = serde_json::to_string(&snap).unwrap();
        assert!(!json.contains("godot_cue_id"), "{json}");
        let back: Snapshot = serde_json::from_str(&json).unwrap();
        assert_eq!(back.godot_cue_id, None);

        snap.godot_cue_id = Some("0123ABCD".into());
        let json = serde_json::to_string(&snap).unwrap();
        let back: Snapshot = serde_json::from_str(&json).unwrap();
        assert_eq!(back.godot_cue_id.as_deref(), Some("0123ABCD"));
    }

    #[test]
    fn unusable_seconds_read_as_a_zero_duration() {
        for secs in [f32::NAN, f32::INFINITY, -1.0, 1e30] {
            assert_eq!(secs_to_duration(secs), Duration::ZERO, "{secs}");
        }
        assert_eq!(secs_to_duration(1.5), Duration::from_millis(1500));
    }

    #[test]
    fn resolve_recall_uses_working_overlay() {
        use crate::model::palette::ChannelPalette;
        use crate::model::parameter::{PaletteKind, ParameterValue};
        use std::collections::HashMap;

        let scope = ScopeTemplate::new(
            "Eq".into(),
            vec![ChannelScope::from_sections(
                ChannelId::Input(1),
                HashSet::from([ParameterSection::Eq]),
            )],
        );

        // Snapshot stores band-1 gain = 2.0 for the linked channel.
        let mut data_values = HashMap::new();
        data_values.insert(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::EqBandGain(1),
            },
            ParameterValue::Float(2.0),
        );
        let mut snapshot = Snapshot::new(
            "Snap".into(),
            scope.clone(),
            SnapshotData {
                values: data_values,
            },
            SnapshotKind::ApplyOnSave,
        );

        // Palette stores 5.0, with a live in-session overlay adjustment of 9.0.
        let mut eq_vals = HashMap::new();
        eq_vals.insert(ParameterPath::EqBandGain(1), ParameterValue::Float(5.0));
        let mut palette = ChannelPalette::new(
            "Vocal EQ".into(),
            ChannelId::Input(1),
            &[PaletteKind::Eq],
            eq_vals,
        );
        palette.set_working(ParameterPath::EqBandGain(1), ParameterValue::Float(9.0));
        let pid = palette.id;
        snapshot
            .palette_refs
            .insert((ChannelId::Input(1), PaletteKind::Eq), pid);
        let mut palettes = HashMap::new();
        palettes.insert(pid, palette);

        let resolved = resolve_recall_values(&snapshot, &scope, &palettes, false);
        let gain = resolved
            .iter()
            .find(|(a, _)| a.parameter == ParameterPath::EqBandGain(1))
            .map(|(_, v)| *v);
        assert_eq!(
            gain,
            Some(&ParameterValue::Float(9.0)),
            "recall must ripple the live overlay (9.0), not stored (5.0) or snapshot (2.0)"
        );
    }

    #[test]
    fn scope_contains_matching_parameter() {
        let scope = ScopeTemplate::new(
            "Test".into(),
            vec![ChannelScope::from_sections(
                ChannelId::Input(1),
                HashSet::from([ParameterSection::FaderMutePan, ParameterSection::Eq]),
            )],
        );

        let fader_addr = ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::Fader,
        };
        assert!(scope.contains(&fader_addr));

        let eq_addr = ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::EqBandGain(1),
        };
        assert!(scope.contains(&eq_addr));
    }

    #[test]
    fn scope_rejects_out_of_scope() {
        let scope = ScopeTemplate::new(
            "Test".into(),
            vec![ChannelScope::from_sections(
                ChannelId::Input(1),
                HashSet::from([ParameterSection::FaderMutePan]),
            )],
        );

        // Wrong section
        let gain_addr = ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::AnalogGain,
        };
        assert!(!scope.contains(&gain_addr));

        // Wrong channel
        let fader_addr = ParameterAddress {
            channel: ChannelId::Input(2),
            parameter: ParameterPath::Fader,
        };
        assert!(!scope.contains(&fader_addr));
    }

    #[test]
    fn snapshot_data_serialization_round_trip() {
        let mut data = SnapshotData::new();
        data.values.insert(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::Fader,
            },
            ParameterValue::Float(-10.0),
        );
        data.values.insert(
            ParameterAddress {
                channel: ChannelId::Aux(1),
                parameter: ParameterPath::Mute,
            },
            ParameterValue::Bool(true),
        );

        let json = serde_json::to_string(&data).unwrap();
        let loaded: SnapshotData = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.parameter_count(), 2);
        assert_eq!(
            loaded.values.get(&ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::Fader,
            }),
            Some(&ParameterValue::Float(-10.0))
        );
    }

    #[test]
    fn snapshot_palette_refs_serde_round_trip() {
        let scope = ScopeTemplate::new("Test".into(), vec![]);
        let mut snapshot = Snapshot::new(
            "Test Snap".into(),
            scope,
            SnapshotData::new(),
            SnapshotKind::ApplyOnSave,
        );

        let eq_palette_id = Uuid::new_v4();
        let dyn1_palette_id = Uuid::new_v4();
        let dyn2_palette_id = Uuid::new_v4();
        snapshot
            .palette_refs
            .insert((ChannelId::Input(1), PaletteKind::Eq), eq_palette_id);
        snapshot
            .palette_refs
            .insert((ChannelId::Input(1), PaletteKind::Dyn1), dyn1_palette_id);
        snapshot
            .palette_refs
            .insert((ChannelId::Aux(3), PaletteKind::Dyn2), dyn2_palette_id);

        let json = serde_json::to_string(&snapshot).unwrap();
        let loaded: Snapshot = serde_json::from_str(&json).unwrap();

        assert_eq!(loaded.palette_refs.len(), 3);
        assert_eq!(
            loaded
                .palette_refs
                .get(&(ChannelId::Input(1), PaletteKind::Eq)),
            Some(&eq_palette_id),
        );
        assert_eq!(
            loaded
                .palette_refs
                .get(&(ChannelId::Input(1), PaletteKind::Dyn1)),
            Some(&dyn1_palette_id),
        );
        assert_eq!(
            loaded
                .palette_refs
                .get(&(ChannelId::Aux(3), PaletteKind::Dyn2)),
            Some(&dyn2_palette_id),
        );
    }

    #[test]
    fn snapshot_backward_compat_no_palette_refs() {
        // Simulate an early-version snapshot JSON without any palette refs field.
        let json = r#"{
            "id": "00000000-0000-0000-0000-000000000001",
            "name": "Old Snap",
            "scope": {"id": "00000000-0000-0000-0000-000000000002", "name": "S", "channel_scopes": []},
            "data": {"values": []},
            "created_at": "2025-01-01T00:00:00Z",
            "modified_at": "2025-01-01T00:00:00Z"
        }"#;

        let loaded: Snapshot = serde_json::from_str(json).unwrap();
        assert!(loaded.palette_refs.is_empty());
    }

    #[test]
    fn v8_snapshot_eq_palette_refs_loads_into_palette_refs() {
        // V8 shape: snapshots had `eq_palette_refs: HashMap<ChannelId, Uuid>`
        // serialized as a Vec of {channel, palette_id}. The new `Snapshot`
        // Deserialize impl should remap legacy entries to the new
        // `(channel, PaletteKind::Eq) -> uuid` shape.
        let json = r#"{
            "id": "00000000-0000-0000-0000-000000000001",
            "name": "Legacy Snap",
            "scope": {"id": "00000000-0000-0000-0000-000000000002", "name": "S", "channel_scopes": []},
            "kind": "ApplyOnSave",
            "data": {"values": []},
            "eq_palette_refs": [
                {"channel": {"Input": 1}, "palette_id": "11111111-1111-1111-1111-111111111111"},
                {"channel": {"Aux": 2}, "palette_id": "22222222-2222-2222-2222-222222222222"}
            ],
            "created_at": "2025-01-01T00:00:00Z",
            "modified_at": "2025-01-01T00:00:00Z"
        }"#;

        let loaded: Snapshot = serde_json::from_str(json).unwrap();
        // Both legacy entries should be in palette_refs keyed by Eq.
        assert_eq!(loaded.palette_refs.len(), 2);
        let input1 = loaded
            .palette_refs
            .get(&(ChannelId::Input(1), PaletteKind::Eq))
            .copied();
        let aux2 = loaded
            .palette_refs
            .get(&(ChannelId::Aux(2), PaletteKind::Eq))
            .copied();
        assert_eq!(
            input1,
            Some(Uuid::parse_str("11111111-1111-1111-1111-111111111111").unwrap()),
        );
        assert_eq!(
            aux2,
            Some(Uuid::parse_str("22222222-2222-2222-2222-222222222222").unwrap()),
        );
    }

    #[test]
    fn v8_snapshot_with_both_legacy_and_new_palette_refs_merges() {
        // Edge case: a snapshot file written by some version that has both
        // legacy and new fields populated. Both should end up in the
        // unified map; legacy entries fill in the Eq slot for any channels
        // not already covered by the new map.
        let json = r#"{
            "id": "00000000-0000-0000-0000-000000000001",
            "name": "Mixed Snap",
            "scope": {"id": "00000000-0000-0000-0000-000000000002", "name": "S", "channel_scopes": []},
            "kind": "ApplyOnSave",
            "data": {"values": []},
            "palette_refs": [
                {"channel": {"Input": 1}, "kind": "Dyn1", "palette_id": "33333333-3333-3333-3333-333333333333"}
            ],
            "eq_palette_refs": [
                {"channel": {"Input": 1}, "palette_id": "11111111-1111-1111-1111-111111111111"}
            ],
            "created_at": "2025-01-01T00:00:00Z",
            "modified_at": "2025-01-01T00:00:00Z"
        }"#;

        let loaded: Snapshot = serde_json::from_str(json).unwrap();
        // Two entries: the new Dyn1 + the migrated Eq.
        assert_eq!(loaded.palette_refs.len(), 2);
        assert!(
            loaded
                .palette_refs
                .contains_key(&(ChannelId::Input(1), PaletteKind::Eq))
        );
        assert!(
            loaded
                .palette_refs
                .contains_key(&(ChannelId::Input(1), PaletteKind::Dyn1))
        );
    }

    #[test]
    fn palette_ref_for_returns_correct_uuid() {
        let scope = ScopeTemplate::new("Test".into(), vec![]);
        let mut snapshot = Snapshot::new(
            "Test".into(),
            scope,
            SnapshotData::new(),
            SnapshotKind::ApplyOnSave,
        );
        let eq_id = Uuid::new_v4();
        let dyn1_id = Uuid::new_v4();
        snapshot
            .palette_refs
            .insert((ChannelId::Input(1), PaletteKind::Eq), eq_id);
        snapshot
            .palette_refs
            .insert((ChannelId::Input(1), PaletteKind::Dyn1), dyn1_id);

        // EQ-section parameter on Input(1) → eq palette.
        let eq_addr = ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::EqBandFrequency(1),
        };
        assert_eq!(snapshot.palette_ref_for(&eq_addr), Some(eq_id));

        // Dyn1-section parameter on Input(1) → dyn1 palette.
        let dyn1_addr = ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::Dyn1Threshold(1),
        };
        assert_eq!(snapshot.palette_ref_for(&dyn1_addr), Some(dyn1_id));

        // Fader on Input(1) → no palette kind for FaderMutePan section.
        let fader_addr = ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::Fader,
        };
        assert_eq!(snapshot.palette_ref_for(&fader_addr), None);

        // EQ on Input(2) → no link for that channel.
        let other_eq = ParameterAddress {
            channel: ChannelId::Input(2),
            parameter: ParameterPath::EqBandFrequency(1),
        };
        assert_eq!(snapshot.palette_ref_for(&other_eq), None);
    }

    #[test]
    fn cue_list_default() {
        let list = CueList::default();
        assert_eq!(list.name, "Main");
        assert!(list.cues.is_empty());
    }

    // ─── Phase 0: per-path scope granularity ────────────────────────────

    #[test]
    fn legacy_section_scope_still_contains_in_section_param() {
        // Legacy v7 ChannelScope: only `sections` is populated, no `paths`.
        let scope = ScopeTemplate::new(
            "Legacy".into(),
            vec![ChannelScope::from_sections(
                ChannelId::Input(1),
                HashSet::from([ParameterSection::Eq]),
            )],
        );

        // EqBandFrequency(2) belongs to ParameterSection::Eq → still in scope.
        let addr = ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::EqBandFrequency(2),
        };
        assert!(scope.contains(&addr));

        // FaderMutePan is NOT in {Eq} → out of scope.
        let fader_addr = ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::Fader,
        };
        assert!(!scope.contains(&fader_addr));
    }

    #[test]
    fn new_path_scope_contains_only_listed_paths() {
        let scope = ScopeTemplate::new(
            "New".into(),
            vec![ChannelScope::new(
                ChannelId::Input(1),
                HashSet::from([ParameterPath::EqBandGain(1)]),
            )],
        );

        // Exact match.
        let addr = ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::EqBandGain(1),
        };
        assert!(scope.contains(&addr));

        // Same section but different path → out of scope (per-path granularity).
        let addr2 = ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::EqBandGain(2),
        };
        assert!(!scope.contains(&addr2));
    }

    #[test]
    fn migrate_sections_to_paths_expands_correctly() {
        let mut cs =
            ChannelScope::from_sections(ChannelId::Input(1), HashSet::from([ParameterSection::Eq]));
        assert!(cs.paths.is_empty());
        assert!(!cs.sections.is_empty());

        cs.migrate_sections_to_paths(8, 8, 8);

        assert!(cs.sections.is_empty(), "sections should be drained");
        // Every applicable EQ-section path should now be present.
        assert!(cs.paths.contains(&ParameterPath::EqEnabled));
        assert!(cs.paths.contains(&ParameterPath::EqBandFrequency(1)));
        assert!(cs.paths.contains(&ParameterPath::EqBandFrequency(4)));
        assert!(cs.paths.contains(&ParameterPath::EqBandDynRelease(2)));
        // Non-EQ paths must NOT be present.
        assert!(!cs.paths.contains(&ParameterPath::Fader));
        assert!(!cs.paths.contains(&ParameterPath::Dyn1Threshold(1)));
    }

    #[test]
    fn migrate_sections_to_paths_input_gain_excludes_total_gain() {
        // The InputGain section still expands to its real controls, but the
        // read-only TotalGain monitor value must never be re-added.
        let mut cs = ChannelScope::from_sections(
            ChannelId::Input(1),
            HashSet::from([ParameterSection::InputGain]),
        );
        cs.migrate_sections_to_paths(8, 8, 8);
        assert!(!cs.paths.contains(&ParameterPath::TotalGain));
        assert!(cs.paths.contains(&ParameterPath::AnalogGain));
    }

    #[test]
    fn migrate_sections_to_paths_is_idempotent() {
        let mut cs = ChannelScope::from_sections(
            ChannelId::Input(1),
            HashSet::from([ParameterSection::FaderMutePan]),
        );
        cs.migrate_sections_to_paths(8, 8, 8);
        let snapshot = cs.paths.clone();
        // Second call is a no-op (sections already drained).
        cs.migrate_sections_to_paths(8, 8, 8);
        assert_eq!(cs.paths, snapshot);
    }

    #[test]
    fn migrate_sections_to_paths_skips_paths_not_applicable_to_channel() {
        // Aux channel has no Pan / no Send paths even if `Sends` is in scope.
        let mut cs = ChannelScope::from_sections(
            ChannelId::Aux(1),
            HashSet::from([ParameterSection::Sends, ParameterSection::FaderMutePan]),
        );
        cs.migrate_sections_to_paths(8, 8, 8);
        // Sends section produced 0 paths for Aux (sends are input-only).
        assert!(
            !cs.paths
                .iter()
                .any(|p| matches!(p, ParameterPath::SendLevel(_)))
        );
        // FaderMutePan paths are present, but not Pan (input-only on S21 GP OSC).
        assert!(cs.paths.contains(&ParameterPath::Fader));
        assert!(cs.paths.contains(&ParameterPath::Mute));
        assert!(cs.paths.contains(&ParameterPath::Solo));
        assert!(!cs.paths.contains(&ParameterPath::Pan));
    }

    #[test]
    fn channel_scope_deserializes_v7_shape_with_only_sections_field() {
        // v7-shaped JSON: ChannelScope had only the `sections` field.
        let json = r#"{
            "channel": {"Input": 1},
            "sections": ["Eq", "FaderMutePan"]
        }"#;
        let cs: ChannelScope = serde_json::from_str(json).unwrap();
        assert!(cs.paths.is_empty());
        assert_eq!(cs.sections.len(), 2);
        assert!(cs.sections.contains(&ParameterSection::Eq));
        assert!(cs.sections.contains(&ParameterSection::FaderMutePan));
    }

    // ─── Phase B: snapshot kinds ───────────────────────────────────────

    #[test]
    fn snapshot_kind_default_is_apply_on_save() {
        // Mirrors v7 behaviour: capture is scope-filtered.
        assert_eq!(SnapshotKind::default(), SnapshotKind::ApplyOnSave);
    }

    #[test]
    fn snapshot_new_carries_kind() {
        let scope = ScopeTemplate::new("S".into(), vec![]);
        let snap = Snapshot::new(
            "Test".into(),
            scope,
            SnapshotData::new(),
            SnapshotKind::ApplyOnRecall,
        );
        assert_eq!(snap.kind, SnapshotKind::ApplyOnRecall);
    }

    #[test]
    fn v7_snapshot_loads_as_apply_on_save() {
        // v7 JSON had no `kind` field. Loading it must default to ApplyOnSave
        // so existing show files keep their captured-data semantics intact.
        let json = r#"{
            "id": "00000000-0000-0000-0000-000000000001",
            "name": "Old Snap",
            "scope": {"id": "00000000-0000-0000-0000-000000000002", "name": "S", "channel_scopes": []},
            "data": {"values": []},
            "created_at": "2025-01-01T00:00:00Z",
            "modified_at": "2025-01-01T00:00:00Z"
        }"#;
        let loaded: Snapshot = serde_json::from_str(json).unwrap();
        assert_eq!(loaded.kind, SnapshotKind::ApplyOnSave);
    }

    #[test]
    fn snapshot_kind_round_trips_through_serde() {
        let scope = ScopeTemplate::new("S".into(), vec![]);
        let snap = Snapshot::new(
            "Round trip".into(),
            scope,
            SnapshotData::new(),
            SnapshotKind::ApplyOnRecall,
        );
        let json = serde_json::to_string(&snap).unwrap();
        let loaded: Snapshot = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.kind, SnapshotKind::ApplyOnRecall);
    }

    #[test]
    fn channel_scope_deserializes_v8_shape_with_paths_only() {
        // v8 shape: only `paths`, no `sections`.
        let json = r#"{
            "channel": {"Input": 1},
            "paths": [{"EqBandGain": 2}]
        }"#;
        let cs: ChannelScope = serde_json::from_str(json).unwrap();
        assert!(cs.sections.is_empty());
        assert_eq!(cs.paths.len(), 1);
        assert!(cs.paths.contains(&ParameterPath::EqBandGain(2)));
    }

    // ─── Scope enumeration + widen-check ───────────────────────────────

    #[test]
    fn enumerate_addresses_paths_only_scope() {
        let scope = ScopeTemplate::new(
            "S".into(),
            vec![ChannelScope::new(
                ChannelId::Input(1),
                HashSet::from([ParameterPath::Fader, ParameterPath::Mute]),
            )],
        );
        let addrs = scope.enumerate_addresses(0, 0, 0);
        assert_eq!(addrs.len(), 2);
        assert!(addrs.contains(&ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::Fader,
        }));
        assert!(addrs.contains(&ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::Mute,
        }));
    }

    #[test]
    fn enumerate_addresses_migrates_legacy_sections() {
        let scope = ScopeTemplate::new(
            "S".into(),
            vec![ChannelScope::from_sections(
                ChannelId::Input(1),
                HashSet::from([ParameterSection::FaderMutePan]),
            )],
        );
        let addrs = scope.enumerate_addresses(0, 0, 0);
        // The legacy FaderMutePan section expands to at least Fader and Mute.
        assert!(addrs.contains(&ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::Fader,
        }));
        assert!(addrs.contains(&ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::Mute,
        }));
        // Enumeration must not mutate the source scope.
        assert!(scope.channel_scopes[0].paths.is_empty());
        assert_eq!(scope.channel_scopes[0].sections.len(), 1);
    }

    #[test]
    fn enumerate_addresses_dedups_duplicate_channel_scopes() {
        let scope = ScopeTemplate::new(
            "S".into(),
            vec![
                ChannelScope::new(ChannelId::Input(1), HashSet::from([ParameterPath::Fader])),
                ChannelScope::new(ChannelId::Input(1), HashSet::from([ParameterPath::Fader])),
            ],
        );
        assert_eq!(scope.enumerate_addresses(0, 0, 0).len(), 1);
    }

    #[test]
    fn missing_scope_value_count_zero_when_data_covers_scope() {
        let scope = ScopeTemplate::new(
            "S".into(),
            vec![ChannelScope::new(
                ChannelId::Input(1),
                HashSet::from([ParameterPath::Fader, ParameterPath::Mute]),
            )],
        );
        let mut values = HashMap::new();
        values.insert(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::Fader,
            },
            ParameterValue::Float(0.0),
        );
        values.insert(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::Mute,
            },
            ParameterValue::Bool(false),
        );
        let snap = Snapshot::new(
            "Snap".into(),
            scope.clone(),
            SnapshotData { values },
            SnapshotKind::ApplyOnSave,
        );
        assert_eq!(
            snap.missing_scope_value_count(&scope, &HashMap::new(), 0, 0, 0),
            0
        );
    }

    #[test]
    fn in_scope_value_count_matches_scope_contains() {
        // Input 1: Fader by path. Input 2: the whole EQ section the legacy
        // way. Input 3: not in scope at all.
        let mut eq_by_section = ChannelScope::new(ChannelId::Input(2), HashSet::new());
        eq_by_section
            .sections
            .insert(ParameterPath::EqBandGain(1).section());
        let scope = ScopeTemplate::new(
            "S".into(),
            vec![
                ChannelScope::new(ChannelId::Input(1), HashSet::from([ParameterPath::Fader])),
                eq_by_section,
            ],
        );
        let mut values = HashMap::new();
        for ch in [
            ChannelId::Input(1),
            ChannelId::Input(2),
            ChannelId::Input(3),
        ] {
            for p in [
                ParameterPath::Fader,
                ParameterPath::Mute,
                ParameterPath::EqBandGain(1),
                ParameterPath::EqBandGain(2),
            ] {
                values.insert(
                    ParameterAddress {
                        channel: ch.clone(),
                        parameter: p,
                    },
                    ParameterValue::Float(0.0),
                );
            }
        }
        let snap = Snapshot::new(
            "Everything".into(),
            scope.clone(),
            SnapshotData { values },
            SnapshotKind::ApplyOnRecall,
        );
        let expected = snap
            .data
            .values
            .keys()
            .filter(|a| scope.contains(a))
            .count();
        // Input 1 Fader + Input 2's two EQ gains.
        assert_eq!(expected, 3);
        assert_eq!(snap.in_scope_value_count(), expected);
    }

    #[test]
    fn missing_scope_value_count_counts_widened_paths() {
        // Scope names three addresses; data holds only one → two missing.
        let scope = ScopeTemplate::new(
            "S".into(),
            vec![ChannelScope::new(
                ChannelId::Input(1),
                HashSet::from([
                    ParameterPath::Fader,
                    ParameterPath::Mute,
                    ParameterPath::Solo,
                ]),
            )],
        );
        let mut values = HashMap::new();
        values.insert(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::Fader,
            },
            ParameterValue::Float(0.0),
        );
        let snap = Snapshot::new(
            "Snap".into(),
            scope.clone(),
            SnapshotData { values },
            SnapshotKind::ApplyOnSave,
        );
        assert_eq!(
            snap.missing_scope_value_count(&scope, &HashMap::new(), 0, 0, 0),
            2
        );
    }

    #[test]
    fn missing_scope_value_count_excludes_palette_supplied_paths() {
        use crate::model::palette::ChannelPalette;
        use crate::model::parameter::PaletteKind;

        // ApplyOnSave snapshot captured Fader-only on Input 1, but the scope is
        // widened to also name two EQ band-gain paths.
        let scope = ScopeTemplate::new(
            "S".into(),
            vec![ChannelScope::new(
                ChannelId::Input(1),
                HashSet::from([
                    ParameterPath::Fader,
                    ParameterPath::EqBandGain(1),
                    ParameterPath::EqBandGain(2),
                ]),
            )],
        );
        let mut values = HashMap::new();
        values.insert(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::Fader,
            },
            ParameterValue::Float(0.0),
        );
        let mut snap = Snapshot::new(
            "Snap".into(),
            scope.clone(),
            SnapshotData { values },
            SnapshotKind::ApplyOnSave,
        );

        // Link an EQ palette that holds band-1 gain but NOT band-2 gain.
        let mut eq_vals = HashMap::new();
        eq_vals.insert(ParameterPath::EqBandGain(1), ParameterValue::Float(3.0));
        let palette = ChannelPalette::new(
            "Vocal EQ".into(),
            ChannelId::Input(1),
            &[PaletteKind::Eq],
            eq_vals,
        );
        let pid = palette.id;
        snap.palette_refs
            .insert((ChannelId::Input(1), PaletteKind::Eq), pid);
        let mut palettes = HashMap::new();
        palettes.insert(pid, palette);

        // Fader is captured; EqBandGain(1) is palette-supplied; only
        // EqBandGain(2) is genuinely skipped at recall.
        assert_eq!(
            snap.missing_scope_value_count(&scope, &palettes, 0, 0, 0),
            1
        );

        // With no palettes available, both EQ paths count as missing.
        assert_eq!(
            snap.missing_scope_value_count(&scope, &HashMap::new(), 0, 0, 0),
            2
        );
    }

    // ── Hand edits of single cells ──────────────────────────────────

    fn cell(ch: u16, parameter: ParameterPath) -> ParameterAddress {
        ParameterAddress {
            channel: ChannelId::Input(ch),
            parameter,
        }
    }

    #[test]
    fn set_cell_adds_to_an_existing_or_a_new_channel_scope() {
        let mut scope = ScopeTemplate::new(
            "s".into(),
            vec![ChannelScope::new(
                ChannelId::Input(1),
                HashSet::from([ParameterPath::Fader]),
            )],
        );
        let id = scope.id;

        assert!(scope.set_cell(&cell(1, ParameterPath::Mute), true, 8, 16, 8));
        assert!(scope.set_cell(&cell(2, ParameterPath::Pan), true, 8, 16, 8));
        // Already in: nothing to do.
        assert!(!scope.set_cell(&cell(1, ParameterPath::Fader), true, 8, 16, 8));
        // Already out: nothing to do.
        assert!(!scope.set_cell(&cell(3, ParameterPath::Fader), false, 8, 16, 8));

        assert_eq!(scope.channel_scopes.len(), 2);
        assert!(scope.contains(&cell(1, ParameterPath::Fader)));
        assert!(scope.contains(&cell(1, ParameterPath::Mute)));
        assert!(scope.contains(&cell(2, ParameterPath::Pan)));
        assert!(!scope.contains(&cell(2, ParameterPath::Fader)));
        assert_eq!(scope.id, id, "the scope keeps its identity");
    }

    /// A legacy section entry covers a cell without naming it, and a scope
    /// can list a channel twice: taking the cell out must beat both, and
    /// leave the section's other parameters in.
    #[test]
    fn set_cell_removes_through_a_legacy_section_and_duplicate_entries() {
        let mut timed =
            ChannelScope::new(ChannelId::Input(1), HashSet::from([ParameterPath::Mute]));
        timed.category_timings.insert(
            TimingCategory::Fader,
            CategoryTiming {
                pre_wait_secs: 0.0,
                fade_time_secs: 2.0,
            },
        );
        let mut scope = ScopeTemplate::new(
            "s".into(),
            vec![
                ChannelScope::from_sections(
                    ChannelId::Input(1),
                    HashSet::from([ParameterSection::FaderMutePan]),
                ),
                timed,
                ChannelScope::new(ChannelId::Input(2), HashSet::from([ParameterPath::Mute])),
            ],
        );

        assert!(scope.set_cell(&cell(1, ParameterPath::Mute), false, 8, 16, 8));

        assert!(!scope.contains(&cell(1, ParameterPath::Mute)));
        assert!(
            scope.contains(&cell(1, ParameterPath::Fader)),
            "rest of the section stays"
        );
        assert!(scope.contains(&cell(1, ParameterPath::Pan)));
        assert!(
            scope.contains(&cell(2, ParameterPath::Mute)),
            "other channels untouched"
        );
        // The entry emptied of paths is kept for its fade.
        assert_eq!(
            scope
                .timing_for(&ChannelId::Input(1), TimingCategory::Fader)
                .fade_time_secs,
            0.0,
            "timing lookup reads the first entry for the channel"
        );
        assert!(scope.has_any_category_timing());

        // Removing the last cell of an entry with nothing else drops it.
        assert!(scope.set_cell(&cell(2, ParameterPath::Mute), false, 8, 16, 8));
        assert!(
            scope
                .channel_scopes
                .iter()
                .all(|cs| cs.channel != ChannelId::Input(2))
        );
    }

    #[test]
    fn apply_cell_edits_writes_values_and_scope_and_counts_real_changes() {
        let scope = ScopeTemplate::new(
            "s".into(),
            vec![ChannelScope::new(
                ChannelId::Input(1),
                HashSet::from([ParameterPath::Fader, ParameterPath::Mute]),
            )],
        );
        let mut data = SnapshotData::new();
        data.values
            .insert(cell(1, ParameterPath::Fader), ParameterValue::Float(-5.0));
        data.values
            .insert(cell(1, ParameterPath::Mute), ParameterValue::Bool(false));
        let mut snap = Snapshot::new("Snap".into(), scope, data, SnapshotKind::ApplyOnSave);

        let edits = [
            // New value for a stored cell.
            SnapshotCellEdit {
                addr: cell(1, ParameterPath::Fader),
                value: Some(ParameterValue::Float(-12.0)),
                in_scope: None,
            },
            // A cell the snapshot never held: value and scope together.
            SnapshotCellEdit {
                addr: cell(1, ParameterPath::SendLevel(3)),
                value: Some(ParameterValue::Float(-20.0)),
                in_scope: Some(true),
            },
            // Scope only: out, the stored value stays.
            SnapshotCellEdit {
                addr: cell(1, ParameterPath::Mute),
                value: None,
                in_scope: Some(false),
            },
        ];
        let applied = snap.apply_cell_edits(&edits, 8, 16, 8);
        assert_eq!(
            applied,
            CellEditsApplied {
                values: 2,
                scope: 2
            }
        );

        assert_eq!(
            snap.data.values[&cell(1, ParameterPath::Fader)],
            ParameterValue::Float(-12.0)
        );
        assert_eq!(
            snap.data.values[&cell(1, ParameterPath::SendLevel(3))],
            ParameterValue::Float(-20.0)
        );
        assert!(snap.scope.contains(&cell(1, ParameterPath::SendLevel(3))));
        assert!(!snap.scope.contains(&cell(1, ParameterPath::Mute)));
        assert_eq!(
            snap.data.values[&cell(1, ParameterPath::Mute)],
            ParameterValue::Bool(false),
            "taking a cell out of scope keeps its stored value"
        );
        // What a scoped recall now sends: the fader and the new send.
        let palettes = HashMap::new();
        let sent = resolve_recall_values(&snap, &snap.scope, &palettes, false);
        assert_eq!(sent.len(), 2);

        // The same edits again change nothing.
        let again = snap.apply_cell_edits(&edits, 8, 16, 8);
        assert!(!again.any());
    }
}
