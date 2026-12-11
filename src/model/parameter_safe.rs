//! The app's own safe: a show-wide matrix of parameters that a recall never
//! sends to the console, whatever a snapshot's scope says.
//!
//! This is not the console's Recall Safe (`recall_scope::ConsoleRecallConfig`),
//! which only mirrors the desk's own settings for display. This one filters
//! what the app sends: snapshot recalls, cue GO, triggers and "Recall full"
//! all skip a safed parameter. Saving is not affected, so a capture still
//! stores the parameter.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};

use super::channel::ChannelId;
use super::parameter::{ParameterAddress, ParameterPath};

fn enabled_default() -> bool {
    true
}

/// Parameters held back from every recall, plus the switch that turns the
/// whole matrix on and off without losing it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParameterSafe {
    /// Off keeps the matrix but recalls ignore it, to compare a recall with
    /// and without the safes.
    #[serde(default = "enabled_default")]
    pub enabled: bool,
    /// Stored as a list of entries: a `ChannelId` isn't a valid JSON map key.
    #[serde(default, with = "channel_paths_serde")]
    pub channel_paths: HashMap<ChannelId, HashSet<ParameterPath>>,
}

impl Default for ParameterSafe {
    fn default() -> Self {
        Self {
            enabled: true,
            channel_paths: HashMap::new(),
        }
    }
}

impl ParameterSafe {
    /// True if `(channel, path)` is in the matrix, whether the safe is on or
    /// off.
    pub fn contains(&self, channel: &ChannelId, path: &ParameterPath) -> bool {
        self.channel_paths
            .get(channel)
            .is_some_and(|paths| paths.contains(path))
    }

    /// True if a recall must not send this parameter: the safe is on and the
    /// parameter is in the matrix.
    pub fn blocks(&self, addr: &ParameterAddress) -> bool {
        self.enabled && self.contains(&addr.channel, &addr.parameter)
    }

    /// True if no parameter is safed.
    pub fn is_empty(&self) -> bool {
        self.channel_paths.values().all(|paths| paths.is_empty())
    }

    /// Number of safed `(channel, parameter)` cells.
    pub fn count(&self) -> usize {
        self.channel_paths.values().map(|paths| paths.len()).sum()
    }

    /// True if the safe currently holds anything back: on, and not empty.
    pub fn is_active(&self) -> bool {
        self.enabled && !self.is_empty()
    }
}

/// Custom serde for the matrix: a list of `{channel, paths}` entries, channels
/// in desk order and paths sorted, so an unchanged show serializes the same
/// way twice (the edit fingerprint hashes this). Channels with nothing safed
/// aren't written.
mod channel_paths_serde {
    use super::*;
    use serde::{Deserializer, Serializer};

    #[derive(Serialize, Deserialize)]
    struct Entry {
        channel: ChannelId,
        paths: Vec<ParameterPath>,
    }

    pub fn serialize<S>(
        map: &HashMap<ChannelId, HashSet<ParameterPath>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut entries: Vec<Entry> = map
            .iter()
            .filter(|(_, paths)| !paths.is_empty())
            .map(|(channel, paths)| {
                let mut paths: Vec<ParameterPath> = paths.iter().cloned().collect();
                paths.sort();
                Entry {
                    channel: channel.clone(),
                    paths,
                }
            })
            .collect();
        entries.sort_by_key(|e| e.channel.desk_order());
        entries.serialize(serializer)
    }

    pub fn deserialize<'de, D>(
        deserializer: D,
    ) -> Result<HashMap<ChannelId, HashSet<ParameterPath>>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let entries = Vec::<Entry>::deserialize(deserializer)?;
        let mut map: HashMap<ChannelId, HashSet<ParameterPath>> = HashMap::new();
        for entry in entries {
            if entry.paths.is_empty() {
                continue;
            }
            map.entry(entry.channel).or_default().extend(entry.paths);
        }
        Ok(map)
    }
}

/// The safe as the recall engine reads it. One handle lives as long as the
/// app: the editor publishes each change to it and every engine (a new one is
/// built on each connect) holds a clone.
///
/// The lock is only ever held to swap or clone the inner `Arc`, never across
/// an await.
#[derive(Clone, Debug, Default)]
pub struct SharedParameterSafe(Arc<RwLock<Arc<ParameterSafe>>>);

impl SharedParameterSafe {
    pub fn new(safe: ParameterSafe) -> Self {
        Self(Arc::new(RwLock::new(Arc::new(safe))))
    }

    /// The safe as it is now. Cheap: clones an `Arc`.
    pub fn get(&self) -> Arc<ParameterSafe> {
        self.0.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Replace the safe. Recalls that start after this see the new one.
    pub fn set(&self, safe: ParameterSafe) {
        *self.0.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(safe);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(channel: ChannelId, parameter: ParameterPath) -> ParameterAddress {
        ParameterAddress { channel, parameter }
    }

    fn safe_with(cells: &[(ChannelId, ParameterPath)]) -> ParameterSafe {
        let mut safe = ParameterSafe::default();
        for (channel, path) in cells {
            safe.channel_paths
                .entry(channel.clone())
                .or_default()
                .insert(path.clone());
        }
        safe
    }

    #[test]
    fn blocks_only_listed_parameters_and_only_while_on() {
        let mut safe = safe_with(&[(ChannelId::Input(3), ParameterPath::SendLevel(2))]);
        let safed = addr(ChannelId::Input(3), ParameterPath::SendLevel(2));

        assert!(safe.blocks(&safed));
        assert!(!safe.blocks(&addr(ChannelId::Input(3), ParameterPath::Fader)));
        assert!(!safe.blocks(&addr(ChannelId::Input(4), ParameterPath::SendLevel(2))));
        assert!(safe.is_active());
        assert_eq!(safe.count(), 1);

        // Off: the matrix is kept, nothing is blocked.
        safe.enabled = false;
        assert!(!safe.blocks(&safed));
        assert!(safe.contains(&ChannelId::Input(3), &ParameterPath::SendLevel(2)));
        assert!(!safe.is_active());
        assert!(!safe.is_empty());
    }

    #[test]
    fn default_is_on_and_empty() {
        let safe = ParameterSafe::default();
        assert!(safe.enabled);
        assert!(safe.is_empty());
        assert!(!safe.is_active());
    }

    /// The edit fingerprint hashes the serialized show, so the text must not
    /// depend on the order the cells were added in.
    #[test]
    fn same_content_serializes_the_same_whatever_the_insertion_order() {
        let cells = [
            (ChannelId::Group(2), ParameterPath::Fader),
            (ChannelId::Input(12), ParameterPath::SendLevel(4)),
            (ChannelId::Input(12), ParameterPath::Mute),
            (ChannelId::Input(1), ParameterPath::SendLevel(1)),
            (ChannelId::Aux(5), ParameterPath::Pan),
        ];
        let forward = safe_with(&cells);
        let mut reversed_cells = cells.to_vec();
        reversed_cells.reverse();
        let reversed = safe_with(&reversed_cells);

        let json = serde_json::to_string(&forward).expect("the safe must serialize");
        assert_eq!(json, serde_json::to_string(&reversed).unwrap());

        let back: ParameterSafe = serde_json::from_str(&json).unwrap();
        assert_eq!(back, forward);
        assert_eq!(json, serde_json::to_string(&back).unwrap());
    }

    #[test]
    fn channels_with_nothing_safed_are_not_written() {
        let mut safe = ParameterSafe::default();
        safe.channel_paths.entry(ChannelId::Aux(3)).or_default();
        let json = serde_json::to_string(&safe).unwrap();
        assert!(json.contains(r#""channel_paths":[]"#), "{json}");
        assert!(safe.is_empty());
    }

    /// A show written before the safe existed, and one with only the switch.
    #[test]
    fn missing_fields_load_as_on_and_empty() {
        let safe: ParameterSafe = serde_json::from_str("{}").unwrap();
        assert_eq!(safe, ParameterSafe::default());

        let safe: ParameterSafe = serde_json::from_str(r#"{"enabled": false}"#).unwrap();
        assert!(!safe.enabled);
        assert!(safe.is_empty());
    }

    #[test]
    fn shared_handle_hands_out_the_latest_safe() {
        let shared = SharedParameterSafe::default();
        let clone = shared.clone();
        assert!(clone.get().is_empty());

        shared.set(safe_with(&[(ChannelId::Input(1), ParameterPath::Fader)]));
        assert!(
            clone
                .get()
                .blocks(&addr(ChannelId::Input(1), ParameterPath::Fader))
        );
    }
}
