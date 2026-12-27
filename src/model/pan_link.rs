//! Pan Link bindings: per-input-channel "follow main pan" assignments
//! for stereo aux send pans.
//!
//! When the operator moves an input channel's main pan, every active
//! `(input, aux)` binding causes the matching aux send pan to be set to
//! the same absolute value. Manually moving an aux send pan acts as a
//! temporary override — the next input pan move re-asserts the link.
//!
//! Bindings are NOT applied to console memory recalls (snapshot / cue
//! recalls) nor to what a macro writes. The pan link engine consults the
//! snapshot engine's dirty-suppression flag and skips propagation while a
//! recall is in flight.
//!
//! Aux numbering is the unified mix-output bus index (1-based), matching
//! `ParameterPath::SendPan(bus_index)`. Only buses where
//! `ConsoleConfig::mix_output_types[bus-1] == true` AND the bus is stereo
//! are linkable.

use std::collections::{BTreeSet, HashSet};

use serde::{Deserialize, Serialize};

use super::config::ChannelMode;

/// Active pan-link bindings, keyed by `(input_channel, aux_bus_index)`,
/// both 1-based.
///
/// `mono_overrides` is the operator's manual list of aux buses that
/// should be treated as mono for pan-link purposes regardless of the
/// console-reported mode. GP OSC doesn't expose the bus mode at all
/// (so every aux defaults to "stereo, linkable"), and even with the
/// iPad protocol the operator may want to disable pan-link for a
/// specific stereo aux — so the override is one-direction: marking
/// an aux mono blocks linking. Default: empty (every aux linkable
/// according to its discoverable mode).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanLinkBindings {
    #[serde(default)]
    pub active: HashSet<(u16, u16)>,
    #[serde(default)]
    pub mono_overrides: HashSet<u16>,
}

impl PanLinkBindings {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_active(&self, input: u16, aux: u16) -> bool {
        self.active.contains(&(input, aux))
    }

    pub fn set_active(&mut self, input: u16, aux: u16, on: bool) {
        if on {
            self.active.insert((input, aux));
        } else {
            self.active.remove(&(input, aux));
        }
    }

    /// Aux bus indices linked for the given input, sorted ascending.
    pub fn auxes_for(&self, input: u16) -> Vec<u16> {
        let mut v: BTreeSet<u16> = self
            .active
            .iter()
            .filter_map(|(i, a)| (*i == input).then_some(*a))
            .collect();
        std::mem::take(&mut v).into_iter().collect()
    }

    /// Inputs that have at least one active binding, sorted ascending.
    pub fn linked_inputs(&self) -> Vec<u16> {
        let set: BTreeSet<u16> = self.active.iter().map(|(i, _)| *i).collect();
        set.into_iter().collect()
    }

    /// Whether the operator has manually marked this aux as mono. When
    /// true, the engine and UI both refuse to pan-link to this aux
    /// regardless of any console-reported mode.
    pub fn is_aux_mono_override(&self, aux: u16) -> bool {
        self.mono_overrides.contains(&aux)
    }

    /// Toggle the mono override for the given aux. Returns the new
    /// state (true = mono, false = stereo).
    pub fn toggle_mono_override(&mut self, aux: u16) -> bool {
        if !self.mono_overrides.insert(aux) {
            self.mono_overrides.remove(&aux);
            false
        } else {
            true
        }
    }
}

/// Whether send pans to this bus mean anything: it is an aux, stereo as far
/// as is known, and not marked mono by the operator. The one rule for Pan
/// Link and for pasting an aux mix.
///
/// `mix_types` and `mix_modes` are `ConsoleConfig::mix_output_types` and
/// `mix_output_modes`. A bus they say nothing about counts as a stereo aux.
/// `assume_all_stereo`: the desk doesn't report bus modes on this connection
/// (GP OSC only), so what the lists hold is not to be relied on.
pub fn aux_takes_pan(
    aux: u16,
    mix_types: &[bool],
    mix_modes: &[ChannelMode],
    mono_overrides: &HashSet<u16>,
    assume_all_stereo: bool,
) -> bool {
    // Operator's manual mono-mark always wins.
    if mono_overrides.contains(&aux) {
        return false;
    }
    let idx0 = aux.checked_sub(1).map(|i| i as usize);
    let is_aux_bus = idx0.and_then(|i| mix_types.get(i)).copied().unwrap_or(true);
    if !is_aux_bus {
        return false;
    }
    assume_all_stereo
        || idx0
            .and_then(|i| mix_modes.get(i))
            .map(|m| *m == ChannelMode::Stereo)
            .unwrap_or(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aux_takes_pan_follows_marks_then_the_desk() {
        let types = [true, true, false];
        let modes = [ChannelMode::Stereo, ChannelMode::Mono, ChannelMode::Stereo];
        let none = HashSet::new();
        let takes =
            |aux, marks: &HashSet<u16>, assume| aux_takes_pan(aux, &types, &modes, marks, assume);
        // Modes known (iPad connection): the desk decides.
        assert!(takes(1, &none, false));
        assert!(!takes(2, &none, false));
        // Not an aux at all.
        assert!(!takes(3, &none, false));
        assert!(!takes(3, &none, true));
        // Modes not reported (GP OSC only): stereo unless marked.
        assert!(takes(2, &none, true));
        // Beyond what the desk listed: a stereo aux, as before.
        assert!(takes(9, &none, false));
        assert!(aux_takes_pan(1, &[], &[], &none, false));
        // The operator's mark wins either way.
        let marked: HashSet<u16> = [1, 2].into();
        assert!(!takes(1, &marked, false));
        assert!(!takes(2, &marked, true));
    }

    #[test]
    fn set_and_query() {
        let mut b = PanLinkBindings::new();
        b.set_active(3, 5, true);
        b.set_active(3, 7, true);
        b.set_active(12, 5, true);
        assert!(b.is_active(3, 5));
        assert!(!b.is_active(4, 5));
        assert_eq!(b.auxes_for(3), vec![5, 7]);
        assert_eq!(b.linked_inputs(), vec![3, 12]);
    }

    #[test]
    fn unset() {
        let mut b = PanLinkBindings::new();
        b.set_active(1, 1, true);
        b.set_active(1, 1, false);
        assert!(!b.is_active(1, 1));
    }

    #[test]
    fn serde_round_trip() {
        let mut b = PanLinkBindings::new();
        b.set_active(2, 4, true);
        let json = serde_json::to_string(&b).unwrap();
        let loaded: PanLinkBindings = serde_json::from_str(&json).unwrap();
        assert!(loaded.is_active(2, 4));
    }
}
