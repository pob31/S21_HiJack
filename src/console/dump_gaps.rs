//! What a full state dump left out.
//!
//! `/console/resend` is how the mirror is filled on GP OSC, and it doesn't
//! always deliver everything. On the operator's S21+ every dump of one
//! session left out Control Group 1's name, fader and solo, while every other
//! channel came through whole (OSC field note 16). A value the dump skipped
//! used to stay unknown until someone moved that control on the desk.
//!
//! The desk answers a parameter's address sent without a value with that
//! value (its own OSC help screen, field note 17), so the state-mirror loop
//! asks for what [`missing_after_dump`] finds, one address at a time.

use std::collections::{HashMap, HashSet};

use crate::model::channel::ChannelId;
use crate::model::config::ConsoleConfig;
use crate::model::parameter::{ParameterAddress, ParameterPath};
use crate::model::state::ConsoleState;

/// The GP OSC parameters the mirror has no value for, although the dump
/// should have brought one. Names come first, then faders, mutes and solos,
/// then the rest, so the values an operator notices are asked for first.
///
/// What a channel should have is read off the desk, not off our parameter
/// table, which doesn't match what a desk reports (an S21+ sends 16 sends per
/// channel, on buses too, where the table has one per bus on inputs only):
/// - its name, fader, mute and solo, which every GP OSC channel has;
/// - whatever any other channel of its type did receive, which is what
///   catches a lone channel the dump skipped;
/// - for a master nothing arrived for, what the groups received, sends
///   apart. It has no sibling to compare with, and is modelled on a group.
///
/// `arrived` says whether the dump brought a value. The mirror alone can't: on
/// a reconnect it still holds the last session's values, which hid what the
/// new dump had skipped.
pub fn missing_after_dump(
    state: &ConsoleState,
    arrived: impl Fn(&ParameterAddress) -> bool,
) -> Vec<ParameterAddress> {
    const BASICS: [ParameterPath; 4] = [
        ParameterPath::Name,
        ParameterPath::Fader,
        ParameterPath::Mute,
        ParameterPath::Solo,
    ];
    let config = &state.config;

    let mut received: HashMap<&ChannelId, HashSet<&ParameterPath>> = HashMap::new();
    for (addr, _) in state.iter_parameters() {
        if is_dumped(&addr.parameter) && arrived(addr) {
            received
                .entry(&addr.channel)
                .or_default()
                .insert(&addr.parameter);
        }
    }
    // What the channels of one type received between them, the basics
    // apart, in a stable order.
    let received_by = |channels: &[ChannelId]| -> Vec<ParameterPath> {
        let mut seen: Vec<&ParameterPath> = channels
            .iter()
            .filter_map(|ch| received.get(ch))
            .flatten()
            .copied()
            .filter(|p| !BASICS.contains(*p))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        seen.sort_by_cached_key(|p| p.to_gp_osc_suffix());
        seen.into_iter().cloned().collect()
    };

    let types = gp_channels_by_type(config);
    let mut missing = Vec::new();
    for channels in &types {
        let Some(first) = channels.first() else {
            continue;
        };
        let mut expected = BASICS.to_vec();
        expected.extend(received_by(channels));
        if matches!(first, ChannelId::Master(_))
            && channels.iter().all(|ch| !received.contains_key(ch))
        {
            let groups: Vec<ChannelId> = types
                .iter()
                .flatten()
                .filter(|ch| matches!(ch, ChannelId::Group(_)))
                .cloned()
                .collect();
            expected.extend(
                received_by(&groups)
                    .into_iter()
                    .filter(|p| !is_send(p) && p.available_for_channel(first)),
            );
        }

        for channel in channels {
            let have = received.get(channel);
            for parameter in &expected {
                if have.is_none_or(|set| !set.contains(parameter)) {
                    missing.push(ParameterAddress {
                        channel: channel.clone(),
                        parameter: parameter.clone(),
                    });
                }
            }
        }
    }

    // Stable, so each rank keeps the channel order built above.
    missing.sort_by_key(|addr| match addr.parameter {
        ParameterPath::Name => 0,
        ParameterPath::Fader => 1,
        ParameterPath::Mute | ParameterPath::Solo => 2,
        _ => 3,
    });
    missing
}

/// A parameter the desk reports in a dump and the mirror keeps: one with a
/// GP OSC address, other than the derived `total/gain`, which is dropped on
/// receipt.
fn is_dumped(parameter: &ParameterPath) -> bool {
    !matches!(parameter, ParameterPath::TotalGain) && parameter.to_gp_osc_suffix().is_some()
}

fn is_send(parameter: &ParameterPath) -> bool {
    matches!(
        parameter,
        ParameterPath::SendEnabled(_) | ParameterPath::SendLevel(_) | ParameterPath::SendPan(_)
    )
}

/// Every channel with a GP OSC number, one list per channel type.
fn gp_channels_by_type(config: &ConsoleConfig) -> Vec<Vec<ChannelId>> {
    let of = |count: u16, make: fn(u16) -> ChannelId| (1..=count).map(make).collect::<Vec<_>>();
    vec![
        of(config.input_channel_count, ChannelId::Input),
        of(config.aux_output_count, ChannelId::Aux),
        of(config.group_output_count, ChannelId::Group),
        of(config.addressable_master_count(), ChannelId::Master),
        of(config.matrix_output_count, ChannelId::Matrix),
        of(config.control_group_count, ChannelId::ControlGroup),
    ]
}

/// "CG 1: Name, Fader, Solo; Master: 86 values", for the log.
pub fn summarize(addresses: &[ParameterAddress]) -> String {
    const CHANNELS_SHOWN: usize = 8;
    const PARAMETERS_NAMED: usize = 4;

    let mut order: Vec<&ChannelId> = Vec::new();
    let mut by_channel: HashMap<&ChannelId, Vec<&ParameterPath>> = HashMap::new();
    for addr in addresses {
        by_channel
            .entry(&addr.channel)
            .or_insert_with(|| {
                order.push(&addr.channel);
                Vec::new()
            })
            .push(&addr.parameter);
    }

    let mut parts: Vec<String> = order
        .iter()
        .take(CHANNELS_SHOWN)
        .map(|channel| {
            let parameters = &by_channel[channel];
            if parameters.len() <= PARAMETERS_NAMED {
                let labels: Vec<String> = parameters.iter().map(|p| p.label()).collect();
                format!("{channel}: {}", labels.join(", "))
            } else {
                format!("{channel}: {} values", parameters.len())
            }
        })
        .collect();
    if order.len() > CHANNELS_SHOWN {
        parts.push(format!(
            "and {} more channels",
            order.len() - CHANNELS_SHOWN
        ));
    }
    parts.join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::parameter::ParameterValue;

    /// Two inputs, a group, two control groups, a master, and nothing else.
    fn small_desk() -> ConsoleConfig {
        ConsoleConfig {
            input_channel_count: 2,
            aux_output_count: 0,
            group_output_count: 1,
            matrix_output_count: 0,
            control_group_count: 2,
            master_output_count: 1,
            ..ConsoleConfig::default()
        }
    }

    fn all_channels() -> Vec<ChannelId> {
        vec![
            ChannelId::Input(1),
            ChannelId::Input(2),
            ChannelId::Group(1),
            ChannelId::Master(1),
            ChannelId::ControlGroup(1),
            ChannelId::ControlGroup(2),
        ]
    }

    fn all_but(left_out: &ChannelId) -> Vec<ChannelId> {
        all_channels()
            .into_iter()
            .filter(|ch| ch != left_out)
            .collect()
    }

    fn addr(channel: ChannelId, parameter: ParameterPath) -> ParameterAddress {
        ParameterAddress { channel, parameter }
    }

    fn value_for(parameter: &ParameterPath) -> ParameterValue {
        match parameter {
            ParameterPath::Name => ParameterValue::String("x".into()),
            _ => ParameterValue::Float(0.0),
        }
    }

    /// A mirror holding, for each of `channels`, every GP OSC value our
    /// table lists for its type (sends apart: no buses are passed).
    fn dumped(config: &ConsoleConfig, channels: &[ChannelId]) -> ConsoleState {
        let mut state = ConsoleState::new(config.clone());
        for channel in channels {
            for parameter in ParameterPath::applicable_to(channel, 0, 0, 0) {
                if is_dumped(&parameter) {
                    let value = value_for(&parameter);
                    state.update(addr(channel.clone(), parameter), value);
                }
            }
        }
        state
    }

    #[test]
    fn a_complete_dump_has_nothing_missing() {
        let state = dumped(&small_desk(), &all_channels());
        assert_eq!(missing_after_dump(&state, |_| true), vec![]);
    }

    /// What the operator's S21+ does: Control Group 1 arrives with its mute
    /// alone (OSC field note 16).
    #[test]
    fn a_channel_the_dump_skipped_is_found() {
        let cg1 = ChannelId::ControlGroup(1);
        let mut state = dumped(&small_desk(), &all_but(&cg1));
        state.update(
            addr(cg1.clone(), ParameterPath::Mute),
            ParameterValue::Bool(false),
        );

        assert_eq!(
            missing_after_dump(&state, |_| true),
            vec![
                addr(cg1.clone(), ParameterPath::Name),
                addr(cg1.clone(), ParameterPath::Fader),
                addr(cg1, ParameterPath::Solo),
            ]
        );
    }

    /// A desk (or the mock console) that reports less than our table lists
    /// isn't asked for the difference: only what a sibling received is owed.
    #[test]
    fn what_no_channel_received_is_not_expected() {
        let mut state = ConsoleState::new(small_desk());
        for channel in all_channels() {
            for parameter in [
                ParameterPath::Name,
                ParameterPath::Fader,
                ParameterPath::Mute,
                ParameterPath::Solo,
            ] {
                let value = value_for(&parameter);
                state.update(addr(channel.clone(), parameter), value);
            }
        }
        assert_eq!(missing_after_dump(&state, |_| true), vec![]);

        // One input reports its EQ switch: the other input owes it too, and
        // no other channel type does.
        state.update(
            addr(ChannelId::Input(1), ParameterPath::EqEnabled),
            ParameterValue::Bool(true),
        );
        assert_eq!(
            missing_after_dump(&state, |_| true),
            vec![addr(ChannelId::Input(2), ParameterPath::EqEnabled)]
        );
    }

    /// Every channel owes its name, fader, mute and solo, even when none of
    /// its type arrived.
    #[test]
    fn the_basics_are_expected_of_every_channel() {
        let state = ConsoleState::new(small_desk());
        let missing = missing_after_dump(&state, |_| true);
        assert_eq!(missing.len(), 4 * all_channels().len());
        // Names lead, across all channels.
        assert!(
            missing[..all_channels().len()]
                .iter()
                .all(|a| a.parameter == ParameterPath::Name)
        );
    }

    /// The master has no sibling: when nothing arrived for it, it is asked
    /// for what the groups received, sends apart.
    #[test]
    fn a_master_that_never_arrived_is_asked_for_what_groups_have() {
        let master = ChannelId::Master(1);
        let mut state = dumped(&small_desk(), &all_but(&master));
        state.update(
            addr(ChannelId::Group(1), ParameterPath::SendLevel(2)),
            ParameterValue::Float(-5.0),
        );
        let missing = missing_after_dump(&state, |_| true);

        assert_eq!(
            missing.first(),
            Some(&addr(master.clone(), ParameterPath::Name))
        );
        assert!(missing.iter().all(|a| a.channel == master));
        assert!(missing.contains(&addr(master.clone(), ParameterPath::EqEnabled)));
        assert!(missing.iter().all(|a| !is_send(&a.parameter)));
    }

    /// Once the desk has reported the master at all, what it sent is taken
    /// as what it has: only the basics are topped up.
    #[test]
    fn a_master_that_arrived_is_not_measured_against_groups() {
        let master = ChannelId::Master(1);
        let mut state = dumped(&small_desk(), &all_but(&master));
        state.update(
            addr(master.clone(), ParameterPath::Fader),
            ParameterValue::Float(0.0),
        );
        assert_eq!(
            missing_after_dump(&state, |_| true),
            vec![
                addr(master.clone(), ParameterPath::Name),
                addr(master.clone(), ParameterPath::Mute),
                addr(master, ParameterPath::Solo),
            ]
        );
    }

    /// One channel's send is missing on its sibling.
    #[test]
    fn a_send_one_channel_has_is_expected_of_its_siblings() {
        let mut state = dumped(&small_desk(), &all_channels());
        state.update(
            addr(ChannelId::Input(1), ParameterPath::SendLevel(3)),
            ParameterValue::Float(-10.0),
        );
        assert_eq!(
            missing_after_dump(&state, |_| true),
            vec![addr(ChannelId::Input(2), ParameterPath::SendLevel(3))]
        );
    }

    /// A value only the iPad link carries isn't something a GP dump owes.
    #[test]
    fn parameters_without_a_gp_address_are_not_expected() {
        let mut state = dumped(&small_desk(), &all_channels());
        state.update(
            addr(ChannelId::Input(1), ParameterPath::Phantom),
            ParameterValue::Bool(true),
        );
        assert_eq!(missing_after_dump(&state, |_| true), vec![]);
    }

    /// A console without the GP surface has no master the app can reach.
    #[test]
    fn no_master_is_expected_without_gp_osc() {
        let mut config = small_desk();
        config.family = crate::model::family::ConsoleFamily::Quantum;
        let channels = gp_channels_by_type(&config);
        assert!(
            channels
                .iter()
                .flatten()
                .all(|ch| !matches!(ch, ChannelId::Master(_)))
        );
    }

    #[test]
    fn summary_names_a_few_values_and_counts_the_rest() {
        let mut addresses = vec![
            addr(ChannelId::ControlGroup(1), ParameterPath::Name),
            addr(ChannelId::ControlGroup(1), ParameterPath::Fader),
            addr(ChannelId::ControlGroup(1), ParameterPath::Solo),
        ];
        for band in 1..=4 {
            addresses.push(addr(ChannelId::Master(1), ParameterPath::EqBandGain(band)));
            addresses.push(addr(ChannelId::Master(1), ParameterPath::EqBandQ(band)));
        }
        assert_eq!(
            summarize(&addresses),
            "CG 1: Name, Fader, Solo; Master: 8 values"
        );

        let many: Vec<ParameterAddress> = (1..=10)
            .map(|n| addr(ChannelId::Input(n), ParameterPath::Name))
            .collect();
        assert!(summarize(&many).ends_with("Input 8: Name; and 2 more channels"));
    }
}
