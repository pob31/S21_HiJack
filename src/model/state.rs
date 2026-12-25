use chrono::{DateTime, Utc};
use std::collections::HashMap;

use super::channel::ChannelId;
use super::config::ConsoleConfig;
use super::parameter::{ParameterAddress, ParameterPath, ParameterSection, ParameterValue};
use super::snapshot::{ScopeTemplate, SnapshotData, SnapshotKind};

/// GP OSC link health, derived from inbound traffic and ping/pong activity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ConnectionHealth {
    /// Socket is up but the console has not replied yet — a bound UDP socket
    /// proves nothing about reachability, so we stay here (yellow) until the
    /// first real inbound message confirms the desk is actually there.
    #[default]
    Connecting,
    /// Recent inbound traffic — link is healthy.
    Connected,
    /// No traffic for a while; ping(s) sent but not yet missed.
    Idle,
    /// At least one ping went unanswered; link is suspect.
    Stale,
    /// Recovery resend was issued and pings still unanswered. Link is presumed lost.
    Lost,
}

impl ConnectionHealth {
    /// Whether the desk is answering.
    pub fn is_live(self) -> bool {
        matches!(self, Self::Connected | Self::Idle)
    }
}

/// Live mirror of the full console state.
pub struct ConsoleState {
    pub config: ConsoleConfig,
    /// All parameter values indexed by address.
    parameters: HashMap<ParameterAddress, ParameterValue>,
    /// Timestamp of last update per parameter.
    last_updated: HashMap<ParameterAddress, DateTime<Utc>>,
    /// GP OSC connection health, updated by the state-mirror loop.
    pub health: ConnectionHealth,
    /// Monotonic counter incremented on every parameter update.
    /// Used by the monitor poll to skip scanning when nothing changed.
    generation: u64,
    /// The console memory row currently active on the desk, as reported
    /// by `/Snapshots/Current_Snapshot` echoes (iPad protocol). `None`
    /// until the first echo is seen. Used by the snapshot engine to skip
    /// re-firing the same row and by follow mode to detect changes.
    pub current_console_snapshot: Option<i32>,
}

impl ConsoleState {
    pub fn new(config: ConsoleConfig) -> Self {
        Self {
            config,
            parameters: HashMap::new(),
            last_updated: HashMap::new(),
            health: ConnectionHealth::Connecting,
            generation: 0,
            current_console_snapshot: None,
        }
    }

    /// Apply a parameter change (from incoming OSC).
    /// Returns the previous value if one existed.
    pub fn update(
        &mut self,
        addr: ParameterAddress,
        value: ParameterValue,
    ) -> Option<ParameterValue> {
        self.last_updated.insert(addr.clone(), Utc::now());
        self.generation += 1;
        self.parameters.insert(addr, value)
    }

    /// Current generation counter. Incremented on every parameter update.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Get current value of a parameter.
    pub fn get(&self, addr: &ParameterAddress) -> Option<&ParameterValue> {
        self.parameters.get(addr)
    }

    /// Get the timestamp of the last update for a parameter.
    pub fn last_updated(&self, addr: &ParameterAddress) -> Option<&DateTime<Utc>> {
        self.last_updated.get(addr)
    }

    /// Total number of tracked parameters.
    pub fn parameter_count(&self) -> usize {
        self.parameters.len()
    }

    /// Capture parameters from the live state mirror (PRD §5.2).
    ///
    /// Behaviour depends on `kind`:
    /// - `SnapshotKind::ApplyOnSave` (default): only in-scope parameters are
    ///   captured. The stored data IS the scope.
    /// - `SnapshotKind::ApplyOnRecall`: every live parameter is captured; the
    ///   scope is stored alongside but only consulted at recall time. This
    ///   is the mode that lets the operator "Recall without scope" later to
    ///   restore the entire saved state in one shot.
    pub fn capture(&self, scope: &ScopeTemplate, kind: SnapshotKind) -> SnapshotData {
        let mut data = SnapshotData::new();
        for (addr, value) in &self.parameters {
            let include = match kind {
                SnapshotKind::ApplyOnSave => scope.contains(addr),
                SnapshotKind::ApplyOnRecall => true,
            };
            if include {
                data.values.insert(addr.clone(), value.clone());
            }
        }
        data
    }

    /// Iterate over all parameters in the state mirror.
    pub fn iter_parameters(&self) -> impl Iterator<Item = (&ParameterAddress, &ParameterValue)> {
        self.parameters.iter()
    }

    /// Capture every parameter in `section` for `channel` from the live mirror.
    /// Returns a map of `ParameterPath → ParameterValue` suitable for
    /// passing to `ChannelPalette::new`.
    ///
    /// Capture all parameters in a given section for a channel, suitable for
    /// passing to `ChannelPalette::new`. Works for any section (EQ, Dyn1, Dyn2, …).
    pub fn capture_section(
        &self,
        channel: &ChannelId,
        section: ParameterSection,
    ) -> HashMap<ParameterPath, ParameterValue> {
        self.parameters
            .iter()
            .filter(|(addr, _)| &addr.channel == channel && addr.parameter.section() == section)
            .map(|(addr, value)| (addr.parameter.clone(), value.clone()))
            .collect()
    }

    /// Look up the live channel name (the `Name` parameter value) for each
    /// channel in the input slice. Channels with no recorded name are absent.
    /// Used by the scope editor to display channel names in column tooltips.
    pub fn channel_names_for(&self, channels: &[ChannelId]) -> HashMap<ChannelId, String> {
        let mut out = HashMap::new();
        for ch in channels {
            let addr = ParameterAddress {
                channel: ch.clone(),
                parameter: ParameterPath::Name,
            };
            if let Some(ParameterValue::String(name)) = self.parameters.get(&addr) {
                if !name.is_empty() {
                    out.insert(ch.clone(), name.clone());
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::channel::ChannelId;
    use crate::model::parameter::{ParameterPath, ParameterSection};
    use crate::model::snapshot::{ChannelScope, ScopeTemplate, SnapshotKind};
    use std::collections::HashSet;

    #[test]
    fn update_and_get() {
        let mut state = ConsoleState::new(ConsoleConfig::default());
        let addr = ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::Fader,
        };

        assert!(state.get(&addr).is_none());

        state.update(addr.clone(), ParameterValue::Float(-10.0));
        assert_eq!(state.get(&addr), Some(&ParameterValue::Float(-10.0)));
        assert!(state.last_updated(&addr).is_some());
        assert_eq!(state.parameter_count(), 1);

        // Update overwrites
        state.update(addr.clone(), ParameterValue::Float(0.0));
        assert_eq!(state.get(&addr), Some(&ParameterValue::Float(0.0)));
    }

    #[test]
    fn capture_eq_for_channel() {
        let mut state = ConsoleState::new(ConsoleConfig::default());

        // Add EQ and non-EQ params for Input 1
        state.update(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::EqEnabled,
            },
            ParameterValue::Bool(true),
        );
        state.update(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::EqBandFrequency(1),
            },
            ParameterValue::Float(1000.0),
        );
        state.update(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::EqBandGain(1),
            },
            ParameterValue::Float(3.0),
        );
        state.update(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::Fader,
            },
            ParameterValue::Float(-10.0),
        );
        // EQ for Input 2 — should not appear
        state.update(
            ParameterAddress {
                channel: ChannelId::Input(2),
                parameter: ParameterPath::EqEnabled,
            },
            ParameterValue::Bool(false),
        );

        let eq = state.capture_section(&ChannelId::Input(1), ParameterSection::Eq);
        assert_eq!(eq.len(), 3);
        assert_eq!(
            eq.get(&ParameterPath::EqEnabled),
            Some(&ParameterValue::Bool(true))
        );
        assert_eq!(
            eq.get(&ParameterPath::EqBandFrequency(1)),
            Some(&ParameterValue::Float(1000.0))
        );
        assert!(!eq.contains_key(&ParameterPath::Fader));
    }

    #[test]
    fn capture_eq_empty_for_no_data() {
        let state = ConsoleState::new(ConsoleConfig::default());
        let eq = state.capture_section(&ChannelId::Input(99), ParameterSection::Eq);
        assert!(eq.is_empty());
    }

    #[test]
    fn capture_section_dyn1_filters_to_dyn1_only() {
        let mut state = ConsoleState::new(ConsoleConfig::default());
        // Mix of EQ, Dyn1, Dyn2, Fader on Input 1.
        state.update(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::EqEnabled,
            },
            ParameterValue::Bool(true),
        );
        state.update(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::Dyn1Enabled,
            },
            ParameterValue::Bool(true),
        );
        state.update(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::Dyn1Threshold(1),
            },
            ParameterValue::Float(-12.0),
        );
        state.update(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::Dyn2Threshold,
            },
            ParameterValue::Float(-30.0),
        );
        state.update(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::Fader,
            },
            ParameterValue::Float(-10.0),
        );

        let dyn1 = state.capture_section(&ChannelId::Input(1), ParameterSection::Dyn1);
        assert_eq!(dyn1.len(), 2);
        assert!(dyn1.contains_key(&ParameterPath::Dyn1Enabled));
        assert!(dyn1.contains_key(&ParameterPath::Dyn1Threshold(1)));
        assert!(!dyn1.contains_key(&ParameterPath::Dyn2Threshold));
        assert!(!dyn1.contains_key(&ParameterPath::EqEnabled));
        assert!(!dyn1.contains_key(&ParameterPath::Fader));
    }

    #[test]
    fn capture_section_dyn2_filters_to_dyn2_only() {
        let mut state = ConsoleState::new(ConsoleConfig::default());
        state.update(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::Dyn1Enabled,
            },
            ParameterValue::Bool(true),
        );
        state.update(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::Dyn2Enabled,
            },
            ParameterValue::Bool(true),
        );
        state.update(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::Dyn2Threshold,
            },
            ParameterValue::Float(-30.0),
        );
        state.update(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::Dyn2Range,
            },
            ParameterValue::Float(-40.0),
        );

        let dyn2 = state.capture_section(&ChannelId::Input(1), ParameterSection::Dyn2);
        assert_eq!(dyn2.len(), 3);
        assert!(dyn2.contains_key(&ParameterPath::Dyn2Enabled));
        assert!(!dyn2.contains_key(&ParameterPath::Dyn1Enabled));
    }

    #[test]
    fn capture_within_scope() {
        let mut state = ConsoleState::new(ConsoleConfig::default());

        // Add some parameters
        state.update(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::Fader,
            },
            ParameterValue::Float(-10.0),
        );
        state.update(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::Mute,
            },
            ParameterValue::Bool(false),
        );
        state.update(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::EqEnabled,
            },
            ParameterValue::Bool(true),
        );
        state.update(
            ParameterAddress {
                channel: ChannelId::Input(2),
                parameter: ParameterPath::Fader,
            },
            ParameterValue::Float(-5.0),
        );

        // Scope: only FaderMutePan for Input 1
        let scope = ScopeTemplate::new(
            "Test".into(),
            vec![ChannelScope::from_sections(
                ChannelId::Input(1),
                HashSet::from([ParameterSection::FaderMutePan]),
            )],
        );

        let captured = state.capture(&scope, SnapshotKind::ApplyOnSave);

        // Should capture fader and mute for Input 1, but not EQ or Input 2
        assert_eq!(captured.parameter_count(), 2);
        assert!(captured.values.contains_key(&ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::Fader,
        }));
        assert!(captured.values.contains_key(&ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::Mute,
        }));
        // EQ not in scope
        assert!(!captured.values.contains_key(&ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::EqEnabled,
        }));
        // Input 2 not in scope
        assert!(!captured.values.contains_key(&ParameterAddress {
            channel: ChannelId::Input(2),
            parameter: ParameterPath::Fader,
        }));
    }

    #[test]
    fn capture_apply_on_recall_includes_out_of_scope_params() {
        // Same fixture as capture_within_scope, but with ApplyOnRecall — every
        // live parameter should be captured regardless of scope.
        let mut state = ConsoleState::new(ConsoleConfig::default());
        state.update(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::Fader,
            },
            ParameterValue::Float(-10.0),
        );
        state.update(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::EqEnabled,
            },
            ParameterValue::Bool(true),
        );
        state.update(
            ParameterAddress {
                channel: ChannelId::Input(2),
                parameter: ParameterPath::Fader,
            },
            ParameterValue::Float(-5.0),
        );

        // Narrow scope: only FaderMutePan for Input 1.
        let scope = ScopeTemplate::new(
            "Test".into(),
            vec![ChannelScope::from_sections(
                ChannelId::Input(1),
                HashSet::from([ParameterSection::FaderMutePan]),
            )],
        );

        let captured = state.capture(&scope, SnapshotKind::ApplyOnRecall);

        // ApplyOnRecall captures everything — all 3 live params should be present.
        assert_eq!(captured.parameter_count(), 3);
        assert!(captured.values.contains_key(&ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::EqEnabled,
        }));
        assert!(captured.values.contains_key(&ParameterAddress {
            channel: ChannelId::Input(2),
            parameter: ParameterPath::Fader,
        }));
    }

    #[test]
    fn capture_apply_on_save_filters_by_scope() {
        // Same as capture_within_scope but spelled out as the explicit
        // ApplyOnSave behaviour, for symmetry with the ApplyOnRecall test.
        let mut state = ConsoleState::new(ConsoleConfig::default());
        state.update(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::Fader,
            },
            ParameterValue::Float(-10.0),
        );
        state.update(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::EqEnabled,
            },
            ParameterValue::Bool(true),
        );

        let scope = ScopeTemplate::new(
            "Test".into(),
            vec![ChannelScope::from_sections(
                ChannelId::Input(1),
                HashSet::from([ParameterSection::FaderMutePan]),
            )],
        );

        let captured = state.capture(&scope, SnapshotKind::ApplyOnSave);
        assert_eq!(captured.parameter_count(), 1);
        assert!(captured.values.contains_key(&ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::Fader,
        }));
    }

    #[test]
    fn update_returns_old_value() {
        let mut state = ConsoleState::new(ConsoleConfig::default());
        let addr = ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::Fader,
        };

        // First insert — no previous value
        let old = state.update(addr.clone(), ParameterValue::Float(-10.0));
        assert!(old.is_none());

        // Second insert — returns previous value
        let old = state.update(addr.clone(), ParameterValue::Float(-5.0));
        assert_eq!(old, Some(ParameterValue::Float(-10.0)));

        // Third insert — returns the value we just set
        let old = state.update(addr.clone(), ParameterValue::Float(0.0));
        assert_eq!(old, Some(ParameterValue::Float(-5.0)));
    }
}
