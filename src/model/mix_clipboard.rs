//! Copy and paste of an aux mix: the sends of a set of inputs to one aux,
//! taken from the live mirror and put on other auxes later (issue #2).
//!
//! The clipboard holds values, not addresses, so it outlives a change of
//! console snapshot: copy on one song, recall the next on the desk, paste on
//! the same aux.
//!
//! Send numbers are aux numbers (1-based), as the monitor engine writes them.

use std::collections::BTreeMap;

use super::channel::ChannelId;
use super::config::ConsoleConfig;
use super::parameter::{ParameterAddress, ParameterPath, ParameterValue};
use super::state::ConsoleState;

/// One input's send to the copied aux. A part the mirror had no value for
/// is `None`, and is not pasted.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SendCell {
    pub level: Option<ParameterValue>,
    pub pan: Option<ParameterValue>,
    pub on: Option<ParameterValue>,
}

impl SendCell {
    fn is_empty(&self) -> bool {
        self.level.is_none() && self.pan.is_none() && self.on.is_none()
    }
}

/// A copied aux mix.
#[derive(Clone, Debug, PartialEq)]
pub struct MixClipboard {
    /// The aux it was copied from (1-based).
    pub source_aux: u16,
    /// Its name on the desk at that time; empty if it has none.
    pub source_name: String,
    /// Whether the source's pans mean anything: see
    /// [`aux_takes_pan`](super::pan_link::aux_takes_pan).
    pub source_takes_pan: bool,
    /// The console snapshot the desk was on, if known.
    pub console_snapshot: Option<i32>,
    /// By input number (1-based).
    pub cells: BTreeMap<u16, SendCell>,
    /// Inputs asked for that the mirror had nothing for, and that were left
    /// out: the desk has not reported them, which is not the same as "off".
    pub missing: usize,
}

impl MixClipboard {
    /// Copy the sends of `inputs` to `aux` from the mirror.
    pub fn capture(state: &ConsoleState, aux: u16, inputs: &[u16], source_takes_pan: bool) -> Self {
        let mut cells = BTreeMap::new();
        let mut missing = 0;
        for &input in inputs {
            let get = |parameter: ParameterPath| {
                state
                    .get(&ParameterAddress {
                        channel: ChannelId::Input(input),
                        parameter,
                    })
                    .filter(|v| v.is_finite())
                    .cloned()
            };
            let cell = SendCell {
                level: get(ParameterPath::SendLevel(aux)),
                pan: get(ParameterPath::SendPan(aux)),
                on: get(ParameterPath::SendEnabled(aux)),
            };
            if cell.is_empty() {
                missing += 1;
            } else {
                cells.insert(input, cell);
            }
        }
        let source_name = state
            .get(&ParameterAddress {
                channel: ChannelId::Aux(aux),
                parameter: ParameterPath::Name,
            })
            .and_then(|v| match v {
                ParameterValue::String(s) => Some(s.trim().to_string()),
                _ => None,
            })
            .unwrap_or_default();
        Self {
            source_aux: aux,
            source_name,
            source_takes_pan,
            console_snapshot: state.current_console_snapshot,
            cells,
            missing,
        }
    }

    /// Nothing to paste.
    pub fn is_empty(&self) -> bool {
        self.cells.is_empty()
    }
}

/// Which parts of a send a paste writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PasteOptions {
    pub level: bool,
    pub pan: bool,
    pub on: bool,
}

impl Default for PasteOptions {
    fn default() -> Self {
        Self {
            level: true,
            pan: true,
            on: true,
        }
    }
}

/// What a paste will send, in order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PastePlan {
    pub writes: Vec<(ParameterAddress, ParameterValue)>,
    /// Sends whose pan stays as it is on the target, because the source or
    /// the target aux is mono.
    pub pan_left_alone: usize,
    /// Sends left out because the desk no longer has that input or aux.
    pub out_of_range: usize,
}

/// Work out what pasting `clip` on `targets` sends. Each target comes with
/// whether it takes pan. Nothing is read from the mirror: a paste sends its
/// values whatever the target holds.
///
/// Per send, in the order a recall uses: a send that goes off is switched
/// off before its level moves, one that goes on (or keeps its switch) gets
/// level and pan first.
pub fn plan_paste(
    clip: &MixClipboard,
    config: &ConsoleConfig,
    targets: &[(u16, bool)],
    opts: PasteOptions,
) -> PastePlan {
    let profile = config.profile();
    let mut plan = PastePlan::default();
    for &(aux, target_takes_pan) in targets {
        let aux_ok = ChannelId::Aux(aux).is_within_bounds(config);
        for (&input, cell) in &clip.cells {
            let channel = ChannelId::Input(input);
            if !aux_ok || !channel.is_within_bounds(config) {
                plan.out_of_range += 1;
                continue;
            }
            let write = |path: ParameterPath, value: &ParameterValue| {
                let value = path.clamp_value_with_profile(value.clone(), &profile);
                (
                    ParameterAddress {
                        channel: channel.clone(),
                        parameter: path,
                    },
                    value,
                )
            };
            let level = cell
                .level
                .as_ref()
                .filter(|_| opts.level)
                .map(|v| write(ParameterPath::SendLevel(aux), v));
            let pan = match cell.pan.as_ref().filter(|_| opts.pan) {
                Some(v) if clip.source_takes_pan && target_takes_pan => {
                    Some(write(ParameterPath::SendPan(aux), v))
                }
                Some(_) => {
                    plan.pan_left_alone += 1;
                    None
                }
                None => None,
            };
            let on = cell
                .on
                .as_ref()
                .filter(|_| opts.on)
                .map(|v| write(ParameterPath::SendEnabled(aux), v));
            let goes_off = matches!(on, Some((_, ParameterValue::Bool(false))));
            if goes_off {
                plan.writes.extend(on);
                plan.writes.extend(level);
                plan.writes.extend(pan);
            } else {
                plan.writes.extend(level);
                plan.writes.extend(pan);
                plan.writes.extend(on);
            }
        }
    }
    plan
}

#[cfg(test)]
mod tests {
    use super::*;

    fn send(input: u16, parameter: ParameterPath) -> ParameterAddress {
        ParameterAddress {
            channel: ChannelId::Input(input),
            parameter,
        }
    }

    /// A desk with sends to aux 1 on inputs 1 (on) and 2 (off); input 3 has
    /// only a level, input 4 nothing.
    fn desk() -> ConsoleState {
        let mut state = ConsoleState::new(ConsoleConfig::default());
        let mut set = |input, level: f32, pan: Option<f32>, on: Option<bool>| {
            state.update(
                send(input, ParameterPath::SendLevel(1)),
                ParameterValue::Float(level),
            );
            if let Some(pan) = pan {
                state.update(
                    send(input, ParameterPath::SendPan(1)),
                    ParameterValue::Float(pan),
                );
            }
            if let Some(on) = on {
                state.update(
                    send(input, ParameterPath::SendEnabled(1)),
                    ParameterValue::Bool(on),
                );
            }
        };
        set(1, -6.0, Some(-0.5), Some(true));
        set(2, -20.0, Some(0.25), Some(false));
        set(3, -3.0, None, None);
        state.update(
            ParameterAddress {
                channel: ChannelId::Aux(1),
                parameter: ParameterPath::Name,
            },
            ParameterValue::String(" Vox 1 ".into()),
        );
        state.current_console_snapshot = Some(5);
        state
    }

    fn paths(plan: &PastePlan) -> Vec<String> {
        plan.writes
            .iter()
            .map(|(addr, value)| format!("{addr} {value}"))
            .collect()
    }

    #[test]
    fn capture_leaves_out_what_the_desk_has_not_reported() {
        let clip = MixClipboard::capture(&desk(), 1, &[1, 2, 3, 4], true);
        assert_eq!(clip.source_aux, 1);
        assert_eq!(clip.source_name, "Vox 1");
        assert_eq!(clip.console_snapshot, Some(5));
        assert_eq!(clip.cells.keys().copied().collect::<Vec<_>>(), [1, 2, 3]);
        assert_eq!(clip.missing, 1);
        // Input 3: the level is there, pan and switch are not made up.
        assert_eq!(clip.cells[&3].level, Some(ParameterValue::Float(-3.0)));
        assert_eq!(clip.cells[&3].pan, None);
        assert_eq!(clip.cells[&3].on, None);
        assert!(!clip.is_empty());
        assert!(MixClipboard::capture(&desk(), 2, &[1, 2], true).is_empty());
    }

    #[test]
    fn a_send_going_off_is_switched_first_and_one_going_on_last() {
        let clip = MixClipboard::capture(&desk(), 1, &[1, 2], true);
        let plan = plan_paste(
            &clip,
            &ConsoleConfig::default(),
            &[(2, true)],
            PasteOptions::default(),
        );
        let level = |i| send(i, ParameterPath::SendLevel(2));
        let pan = |i| send(i, ParameterPath::SendPan(2));
        let on = |i| send(i, ParameterPath::SendEnabled(2));
        let addrs: Vec<_> = plan.writes.iter().map(|(a, _)| a.clone()).collect();
        assert_eq!(
            addrs,
            [level(1), pan(1), on(1), on(2), level(2), pan(2)],
            "{:?}",
            paths(&plan)
        );
        assert_eq!(plan.writes[0].1, ParameterValue::Float(-6.0));
        assert_eq!(plan.writes[3].1, ParameterValue::Bool(false));
        assert_eq!(plan.pan_left_alone, 0);
        assert_eq!(plan.out_of_range, 0);
    }

    #[test]
    fn pan_is_pasted_only_between_auxes_that_take_it() {
        let state = desk();
        let pans = |source_takes_pan, target_takes_pan| {
            let clip = MixClipboard::capture(&state, 1, &[1, 2, 3], source_takes_pan);
            let plan = plan_paste(
                &clip,
                &ConsoleConfig::default(),
                &[(2, target_takes_pan)],
                PasteOptions::default(),
            );
            let pans = plan
                .writes
                .iter()
                .filter(|(a, _)| matches!(a.parameter, ParameterPath::SendPan(_)))
                .count();
            // Level and switch go whatever the auxes are.
            assert_eq!(plan.writes.len() - pans, 5);
            (pans, plan.pan_left_alone)
        };
        // Input 3 has no pan to paste, so two at most.
        assert_eq!(pans(true, true), (2, 0));
        assert_eq!(pans(true, false), (0, 2));
        assert_eq!(pans(false, true), (0, 2));
        assert_eq!(pans(false, false), (0, 2));
    }

    #[test]
    fn options_leave_parts_out() {
        let clip = MixClipboard::capture(&desk(), 1, &[1, 2], true);
        let config = ConsoleConfig::default();
        let only = |opts| {
            plan_paste(&clip, &config, &[(2, true)], opts)
                .writes
                .into_iter()
                .map(|(a, _)| a.parameter)
                .collect::<Vec<_>>()
        };
        let none = PasteOptions {
            level: false,
            pan: false,
            on: false,
        };
        assert!(only(none).is_empty());
        assert_eq!(
            only(PasteOptions {
                level: true,
                ..none
            }),
            [ParameterPath::SendLevel(2), ParameterPath::SendLevel(2)]
        );
        // Without the switch, nothing counts as "going off": level before pan.
        assert_eq!(
            only(PasteOptions {
                on: false,
                ..PasteOptions::default()
            }),
            [
                ParameterPath::SendLevel(2),
                ParameterPath::SendPan(2),
                ParameterPath::SendLevel(2),
                ParameterPath::SendPan(2),
            ]
        );
        // Pan unticked is not "left alone because of a mono aux".
        let plan = plan_paste(
            &clip,
            &config,
            &[(2, false)],
            PasteOptions {
                pan: false,
                ..PasteOptions::default()
            },
        );
        assert_eq!(plan.pan_left_alone, 0);
    }

    #[test]
    fn several_targets_the_source_among_them() {
        let clip = MixClipboard::capture(&desk(), 1, &[1], true);
        let plan = plan_paste(
            &clip,
            &ConsoleConfig::default(),
            &[(1, true), (3, true)],
            PasteOptions::default(),
        );
        let auxes: Vec<u16> = plan
            .writes
            .iter()
            .filter_map(|(a, _)| match a.parameter {
                ParameterPath::SendLevel(n) => Some(n),
                _ => None,
            })
            .collect();
        assert_eq!(auxes, [1, 3]);
        assert_eq!(plan.writes.len(), 6);
    }

    #[test]
    fn inputs_and_auxes_the_desk_no_longer_has_are_left_out() {
        let mut state = desk();
        state.update(
            send(60, ParameterPath::SendLevel(1)),
            ParameterValue::Float(0.0),
        );
        let clip = MixClipboard::capture(&state, 1, &[1, 60], true);
        let config = ConsoleConfig::default();
        assert!(config.input_channel_count < 60 && config.aux_output_count < 20);
        let plan = plan_paste(
            &clip,
            &config,
            &[(2, true), (20, true), (0, true)],
            PasteOptions::default(),
        );
        // Input 60 on aux 2, and both inputs on auxes 20 and 0.
        assert_eq!(plan.out_of_range, 5);
        assert!(
            plan.writes
                .iter()
                .all(|(a, _)| a.channel == ChannelId::Input(1))
        );
        assert_eq!(plan.writes.len(), 3);
    }

    #[test]
    fn a_pan_out_of_range_is_clamped() {
        let mut state = desk();
        state.update(
            send(1, ParameterPath::SendPan(1)),
            ParameterValue::Float(1.7),
        );
        let clip = MixClipboard::capture(&state, 1, &[1], true);
        let plan = plan_paste(
            &clip,
            &ConsoleConfig::default(),
            &[(2, true)],
            PasteOptions::default(),
        );
        assert_eq!(plan.writes[1].1, ParameterValue::Float(1.0));
    }
}
