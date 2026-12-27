//! The "Copy aux mix" window (issue #2): copy the sends of a set of inputs
//! to one aux, paste them on other auxes, or on the same one after the desk
//! has changed snapshot.
//!
//! The window only decides what to send. The app owns the engine and does
//! the sending: see [`MixCopyAction`].

use std::collections::{BTreeSet, HashMap, HashSet};

use eframe::egui;

use super::channel_tile::{RippleHighlight, draw_tile};
use super::help::{HelpKey, help};
use super::monitor_channel_picker::{collect_aux_names, collect_input_names};
use super::theme;
use crate::console::snapshot_engine::MixPasteResult;
use crate::model::config::{ChannelMode, ConsoleConfig};
use crate::model::mix_clipboard::{MixClipboard, PasteOptions, PastePlan, plan_paste};
use crate::model::pan_link::aux_takes_pan;
use crate::model::parameter::{ParameterAddress, ParameterValue};
use crate::model::state::ConsoleState;

/// Tiles per row, for inputs and auxes alike: one tile width for the window.
const COLS: u16 = 8;

/// What the window shows of the desk, as last read. The state lock is busy
/// during a recall, and the window must not wait for it.
struct Desk {
    config: ConsoleConfig,
    input_names: HashMap<u16, String>,
    aux_names: HashMap<u16, String>,
    console_snapshot: Option<i32>,
    /// Auxes marked mono in the Pan Link tab.
    mono_overrides: HashSet<u16>,
    /// The desk doesn't report bus modes on this connection (GP OSC only).
    assume_all_stereo: bool,
}

impl Desk {
    fn takes_pan(&self, aux: u16) -> bool {
        aux_takes_pan(
            aux,
            &self.config.mix_output_types,
            &self.config.mix_output_modes,
            &self.mono_overrides,
            self.assume_all_stereo,
        )
    }

    fn aux_label(&self, aux: u16) -> String {
        aux_label(aux, self.aux_names.get(&aux).map_or("", String::as_str))
    }
}

fn aux_label(aux: u16, name: &str) -> String {
    if name.is_empty() {
        format!("Aux {aux}")
    } else {
        format!("Aux {aux} \u{201c}{name}\u{201d}")
    }
}

/// A paste waiting for the operator's confirmation.
struct PendingPaste {
    plan: PastePlan,
    targets: String,
    inputs: usize,
}

/// The window's state. Kept by the app, so the clipboard outlives the
/// window, a change of tab, a change of console snapshot and a reconnect. It
/// is not saved with the show.
pub struct MixCopyState {
    pub open: bool,
    source: Option<u16>,
    all_inputs: bool,
    picked: BTreeSet<u16>,
    /// Where a shift-click range starts.
    anchor: Option<u16>,
    /// Copy was pressed: done on the next frame that can read the desk.
    copy_requested: bool,
    clipboard: Option<MixClipboard>,
    targets: BTreeSet<u16>,
    opts: PasteOptions,
    confirm: Option<PendingPaste>,
    /// What the plan of the paste under way left out, for its result line.
    left_out: (usize, usize),
    /// A paste or an undo is on its way to the desk.
    busy: bool,
    status: Option<String>,
    desk: Desk,
}

impl Default for MixCopyState {
    fn default() -> Self {
        Self {
            open: false,
            source: None,
            all_inputs: true,
            picked: BTreeSet::new(),
            anchor: None,
            copy_requested: false,
            clipboard: None,
            targets: BTreeSet::new(),
            opts: PasteOptions::default(),
            confirm: None,
            left_out: (0, 0),
            busy: false,
            status: None,
            desk: Desk {
                config: ConsoleConfig::default(),
                input_names: HashMap::new(),
                aux_names: HashMap::new(),
                console_snapshot: None,
                mono_overrides: HashSet::new(),
                assume_all_stereo: true,
            },
        }
    }
}

impl MixCopyState {
    /// The engine has finished a paste.
    pub fn pasted(&mut self, result: MixPasteResult) {
        self.busy = false;
        let (pan_left_alone, out_of_range) = std::mem::take(&mut self.left_out);
        self.status = Some(describe_paste(result, pan_left_alone, out_of_range));
    }

    /// The engine has finished an undo: how many values it put back, or
    /// `None` when there was nothing of a paste to undo any more.
    pub fn undone(&mut self, restored: Option<usize>) {
        self.busy = false;
        self.status = Some(match restored {
            Some(n) => format!("Paste undone: {} put back", plural(n, "value")),
            None => "Nothing to undo: a recall has come since, or the desk can't be reached".into(),
        });
    }

    /// A paste or undo could not be started.
    pub fn refused(&mut self, why: &str) {
        self.busy = false;
        self.status = Some(why.to_string());
    }

    /// The window's status line, when it has something to say.
    pub fn status(&self) -> Option<&str> {
        self.status.as_deref()
    }

    fn refresh(&mut self, console: &ConsoleState) {
        let cfg = &console.config;
        self.desk.config = cfg.clone();
        self.desk.input_names = collect_input_names(console, cfg.input_channel_count);
        self.desk.aux_names = collect_aux_names(console, cfg.aux_output_count);
        self.desk.console_snapshot = console.current_console_snapshot;

        // The desk may have fewer channels than when these were picked.
        let (inputs, auxes) = (cfg.input_channel_count, cfg.aux_output_count);
        self.source = self.source.filter(|a| *a <= auxes);
        self.targets.retain(|a| *a <= auxes);
        self.picked.retain(|i| *i <= inputs);

        if std::mem::take(&mut self.copy_requested)
            && let Some(aux) = self.source
        {
            let inputs: Vec<u16> = if self.all_inputs {
                (1..=inputs).collect()
            } else {
                self.picked.iter().copied().collect()
            };
            let clip = MixClipboard::capture(console, aux, &inputs, self.desk.takes_pan(aux));
            self.status = Some(if clip.is_empty() {
                format!(
                    "{} has no send values in the app yet: nothing copied",
                    self.desk.aux_label(aux)
                )
            } else {
                format!(
                    "Copied {} of {}",
                    plural(clip.cells.len(), "send"),
                    self.desk.aux_label(aux)
                )
            });
            if !clip.is_empty() {
                self.clipboard = Some(clip);
            }
        }
    }
}

/// What the window knows only from the app.
pub struct MixCopyEnv {
    /// Pan Link's mono marks, when its lock was free this frame.
    pub mono_overrides: Option<HashSet<u16>>,
    /// The desk doesn't report bus modes on this connection.
    pub assume_all_stereo: bool,
    /// Why nothing can be copied or pasted right now, if so.
    pub blocked: Option<&'static str>,
    /// The engine's undo is a paste's: its label.
    pub undo_label: Option<String>,
}

/// What the operator asked for, for the app to carry out.
pub enum MixCopyAction {
    Paste {
        writes: Vec<(ParameterAddress, ParameterValue)>,
        /// The label of the undo this paste will offer.
        label: String,
    },
    Undo,
}

/// Draw the window for one frame. `console` is the desk's state when its
/// lock is free; without it the window shows what it read last.
pub fn draw_mix_copy_window(
    ctx: &egui::Context,
    st: &mut MixCopyState,
    console: Option<&ConsoleState>,
    mut env: MixCopyEnv,
) -> Option<MixCopyAction> {
    if let Some(marks) = env.mono_overrides.take() {
        st.desk.mono_overrides = marks;
    }
    st.desk.assume_all_stereo = env.assume_all_stereo;
    if let Some(console) = console {
        st.refresh(console);
    } else if st.copy_requested {
        ctx.request_repaint();
    }

    let mut action = None;
    let mut open = st.open;
    let avail = ctx.content_rect().size();
    let max_w = (avail.x - 16.0).max(360.0);
    let max_h = (avail.y - 16.0).max(320.0);
    let min_w = (theme::panel_width(theme::TILE_W_MIN, COLS) + 28.0).min(max_w);
    let default_w = (theme::panel_width(84.0, COLS) + 28.0).clamp(min_w, max_w);
    egui::Window::new("Copy aux mix")
        .collapsible(false)
        .resizable(true)
        .default_width(default_w)
        .min_width(min_w)
        .max_width(max_w)
        .max_height(max_h)
        .open(&mut open)
        .show(ctx, |ui| {
            theme::hold_window_still(ui);
            egui::ScrollArea::vertical()
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    if let Some(why) = env.blocked {
                        ui.colored_label(theme::TEXT_WARNING, why);
                        ui.add_space(4.0);
                    }
                    let avail = (ui.available_width() - 4.0).max(theme::TILE_W_MIN);
                    let tile_w = ((avail - theme::TILE_GAP * f32::from(COLS - 1))
                        / f32::from(COLS))
                    .clamp(theme::TILE_W_MIN, theme::TILE_W_MAX);

                    draw_copy_half(ui, st, tile_w, env.blocked.is_some());
                    ui.add_space(6.0);
                    ui.separator();
                    ui.add_space(2.0);
                    if draw_paste_half(ui, st, tile_w, &env) {
                        action = Some(MixCopyAction::Undo);
                    }

                    ui.add_space(6.0);
                    ui.separator();
                    ui.colored_label(
                        if st.busy {
                            theme::ACCENT_ORANGE
                        } else {
                            theme::label_color()
                        },
                        if st.busy {
                            "Sending to the console\u{2026}"
                        } else {
                            st.status.as_deref().unwrap_or(" ")
                        },
                    );
                    ui.label(
                        egui::RichText::new(
                            "To keep a pasted mix in a snapshot of the console, press Update on \
                             the console: the app can't store the console's snapshots.",
                        )
                        .color(theme::label_weak())
                        .small(),
                    );
                });
        });
    st.open = open;
    if !open {
        // Not to come back unasked when the window is opened again.
        st.confirm = None;
    }

    if let Some(paste) = draw_confirm(ctx, st) {
        action = Some(paste);
    }
    action
}

/// Source aux, inputs, Copy.
fn draw_copy_half(ui: &mut egui::Ui, st: &mut MixCopyState, tile_w: f32, blocked: bool) {
    let auxes = st.desk.config.aux_output_count;
    heading(ui, "Copy from");
    if auxes == 0 {
        ui.colored_label(
            theme::label_weak(),
            "No auxes: connect to the console or load a show file.",
        );
    }
    let source = st.source;
    if let Some(aux) = aux_grid(ui, &st.desk, tile_w, |aux| source == Some(aux)) {
        st.source = (st.source != Some(aux)).then_some(aux);
    }

    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Inputs:").color(theme::label_color()));
        ui.radio_value(&mut st.all_inputs, true, "All");
        ui.radio_value(&mut st.all_inputs, false, "Only these")
            .on_hover_text(help(HelpKey::MixCopyPickInputs));
        if !st.all_inputs {
            ui.label(
                egui::RichText::new(format!("({} picked)", st.picked.len()))
                    .color(theme::label_weak())
                    .small(),
            );
            if ui.small_button("All").clicked() {
                st.picked = (1..=st.desk.config.input_channel_count).collect();
            }
            if ui.small_button("None").clicked() {
                st.picked.clear();
            }
        }
    });
    if !st.all_inputs {
        let shift = ui.input(|i| i.modifiers.shift);
        let picked = &st.picked;
        let names = &st.desk.input_names;
        let clicked = tile_grid(
            ui,
            st.desk.config.input_channel_count,
            tile_w,
            |ui, ch, size| {
                draw_tile(
                    ui,
                    size,
                    &format!("Input {ch}"),
                    names.get(&ch).map_or("", String::as_str),
                    theme::CH_INPUT,
                    picked.contains(&ch).then_some(0),
                    false,
                    RippleHighlight::None,
                    true,
                )
                .clicked()
            },
        );
        if let Some(ch) = clicked {
            click_input(&mut st.picked, &mut st.anchor, ch, shift);
        }
    }

    ui.add_space(6.0);
    ui.horizontal(|ui| {
        let ready = st.source.is_some() && (st.all_inputs || !st.picked.is_empty()) && !blocked;
        if theme::row_action_button(
            ui,
            "Copy",
            theme::ACCENT_BLUE,
            90.0,
            ready,
            help(HelpKey::MixCopyCopy),
        ) {
            st.copy_requested = true;
            ui.ctx().request_repaint();
        }
        match &st.clipboard {
            Some(clip) => {
                let mut text = format!(
                    "Holding {} of {}",
                    plural(clip.cells.len(), "send"),
                    aux_label(clip.source_aux, &clip.source_name)
                );
                if let Some(row) = clip.console_snapshot {
                    text += &format!(", copied on console snapshot {row}");
                }
                if clip.missing > 0 {
                    text += &format!(
                        ". Left out: {} the console has not reported",
                        plural(clip.missing, "input")
                    );
                }
                ui.label(egui::RichText::new(text).color(theme::label_color()));
            }
            None => {
                ui.label(egui::RichText::new("Nothing copied yet").color(theme::label_weak()));
            }
        }
    });
}

/// Target auxes, what to paste, Paste and Undo. True when Undo was pressed.
fn draw_paste_half(
    ui: &mut egui::Ui,
    st: &mut MixCopyState,
    tile_w: f32,
    env: &MixCopyEnv,
) -> bool {
    ui.horizontal(|ui| {
        heading(ui, "Paste to");
        if let Some(row) = st.desk.console_snapshot {
            ui.label(
                egui::RichText::new(format!("(console snapshot {row})"))
                    .color(theme::label_weak())
                    .small(),
            );
        }
    });
    let targets = &st.targets;
    if let Some(aux) = aux_grid(ui, &st.desk, tile_w, |aux| targets.contains(&aux))
        && !st.targets.remove(&aux)
    {
        st.targets.insert(aux);
    }

    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.checkbox(&mut st.opts.level, "Level");
        ui.checkbox(&mut st.opts.on, "On / off");
        ui.checkbox(&mut st.opts.pan, "Pan")
            .on_hover_text(help(HelpKey::MixCopyPan));
        if st.opts.pan
            && let Some(note) = pan_note(st)
        {
            ui.label(egui::RichText::new(note).color(theme::TEXT_WARNING).small());
        }
    });

    ui.add_space(6.0);
    let mut undo = false;
    ui.horizontal(|ui| {
        let has_mix = st.clipboard.as_ref().is_some_and(|c| !c.is_empty());
        let any_part = st.opts.level || st.opts.pan || st.opts.on;
        let idle = !st.busy && env.blocked.is_none();
        if theme::row_action_button(
            ui,
            "Paste\u{2026}",
            theme::ACCENT_ORANGE,
            90.0,
            has_mix && any_part && !st.targets.is_empty() && idle,
            help(HelpKey::MixCopyPaste),
        ) && let Some(clip) = &st.clipboard
        {
            let targets: Vec<(u16, bool)> = st
                .targets
                .iter()
                .map(|&aux| (aux, st.desk.takes_pan(aux)))
                .collect();
            let plan = plan_paste(clip, &st.desk.config, &targets, st.opts);
            if plan.writes.is_empty() {
                st.status = Some("Nothing to paste there".into());
            } else {
                st.confirm = Some(PendingPaste {
                    plan,
                    targets: list_auxes(&st.targets, &st.desk),
                    inputs: clip.cells.len(),
                });
            }
        }
        let hover = env
            .undo_label
            .clone()
            .unwrap_or_else(|| help(HelpKey::MixCopyUndo).into_owned());
        if theme::row_action_button(
            ui,
            "Undo paste",
            theme::ACCENT_AMBER,
            110.0,
            env.undo_label.is_some() && idle,
            hover,
        ) {
            st.busy = true;
            undo = true;
        }
    });
    undo
}

/// Why the Pan tick won't do all it says, if so.
fn pan_note(st: &MixCopyState) -> Option<String> {
    let clip = st.clipboard.as_ref()?;
    if !clip.source_takes_pan {
        return Some(format!(
            "Pan stays as it is: Aux {} is mono",
            clip.source_aux
        ));
    }
    let mono: Vec<String> = st
        .targets
        .iter()
        .filter(|aux| !st.desk.takes_pan(**aux))
        .map(|aux| format!("Aux {aux}"))
        .collect();
    (!mono.is_empty()).then(|| format!("Pan stays as it is on {} (mono)", mono.join(", ")))
}

/// The confirmation before anything is overwritten. Returns the paste once
/// the operator has agreed to it.
fn draw_confirm(ctx: &egui::Context, st: &mut MixCopyState) -> Option<MixCopyAction> {
    let pending = st.confirm.as_ref()?;
    let mut go = false;
    let mut cancel = ctx.input(|i| i.key_pressed(egui::Key::Escape));
    egui::Modal::new(egui::Id::new("mix_paste_confirm_modal")).show(ctx, |ui| {
        ui.set_min_width(380.0);
        ui.label(
            egui::RichText::new(format!("Paste on {}?", pending.targets))
                .strong()
                .size(theme::FONT_SIZE_SECTION)
                .color(theme::ACCENT_BLUE),
        );
        ui.add_space(6.0);
        ui.label(format!(
            "This overwrites {} of {} on the console. \u{201c}Undo paste\u{201d} puts them back, \
             until the next recall.",
            plural(pending.plan.writes.len(), "send value"),
            plural(pending.inputs, "input"),
        ));
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            if ui
                .add(theme::action_button(
                    "Paste",
                    theme::ACCENT_ORANGE,
                    egui::Vec2::new(120.0, 28.0),
                ))
                .clicked()
            {
                go = true;
            }
            if ui
                .add(theme::action_button(
                    "Cancel",
                    theme::btn_neutral(),
                    egui::Vec2::new(120.0, 28.0),
                ))
                .clicked()
            {
                cancel = true;
            }
        });
    });
    if go {
        let pending = st.confirm.take()?;
        st.busy = true;
        st.left_out = (pending.plan.pan_left_alone, pending.plan.out_of_range);
        return Some(MixCopyAction::Paste {
            writes: pending.plan.writes,
            label: format!("Undo paste to {}", pending.targets),
        });
    }
    if cancel {
        st.confirm = None;
    }
    None
}

fn heading(ui: &mut egui::Ui, text: &str) {
    ui.label(
        egui::RichText::new(text)
            .strong()
            .color(theme::label_color()),
    );
}

/// Rows of `COLS` tiles numbered from 1. `tile` draws one and says whether
/// it was clicked. Returns the tile clicked this frame.
fn tile_grid(
    ui: &mut egui::Ui,
    count: u16,
    tile_w: f32,
    mut tile: impl FnMut(&mut egui::Ui, u16, egui::Vec2) -> bool,
) -> Option<u16> {
    let size = egui::vec2(tile_w, theme::TILE_H);
    let mut clicked = None;
    for row_start in (1..=count).step_by(usize::from(COLS)) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = theme::TILE_GAP;
            for ch in row_start..=row_start.saturating_add(COLS - 1).min(count) {
                if tile(ui, ch, size) {
                    clicked = Some(ch);
                }
            }
        });
    }
    clicked
}

/// The desk's auxes as tiles, with the stereo bar on those it reports stereo.
fn aux_grid(
    ui: &mut egui::Ui,
    desk: &Desk,
    tile_w: f32,
    selected: impl Fn(u16) -> bool,
) -> Option<u16> {
    tile_grid(ui, desk.config.aux_output_count, tile_w, |ui, aux, size| {
        draw_tile(
            ui,
            size,
            &format!("Aux {aux}"),
            desk.aux_names.get(&aux).map_or("", String::as_str),
            theme::CH_AUX,
            selected(aux).then_some(0),
            desk.config.aux_mode(aux) == Some(ChannelMode::Stereo) && desk.takes_pan(aux),
            RippleHighlight::None,
            true,
        )
        .clicked()
    })
}

/// A click on an input tile: toggle it, or with shift take in every input
/// from the last one clicked.
fn click_input(picked: &mut BTreeSet<u16>, anchor: &mut Option<u16>, ch: u16, shift: bool) {
    match *anchor {
        Some(from) if shift => picked.extend(from.min(ch)..=from.max(ch)),
        _ => {
            if !picked.remove(&ch) {
                picked.insert(ch);
            }
        }
    }
    *anchor = Some(ch);
}

fn list_auxes(auxes: &BTreeSet<u16>, desk: &Desk) -> String {
    auxes
        .iter()
        .map(|aux| desk.aux_label(*aux))
        .collect::<Vec<_>>()
        .join(", ")
}

fn plural(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

/// The result line of a paste: what went, and everything that did not.
fn describe_paste(result: MixPasteResult, pan_left_alone: usize, out_of_range: usize) -> String {
    if result.offline {
        return "Offline mode: nothing was sent".into();
    }
    let mut parts = vec![format!("Pasted {}", plural(result.sent, "value"))];
    if result.safed > 0 {
        parts.push(format!("{} held back by the safe", result.safed));
    }
    if result.failed > 0 {
        parts.push(format!("{} could not be sent", result.failed));
    }
    if pan_left_alone > 0 {
        parts.push(format!(
            "pan left as it was on {} (mono aux)",
            plural(pan_left_alone, "send")
        ));
    }
    if out_of_range > 0 {
        parts.push(format!(
            "{} the console no longer has left out",
            plural(out_of_range, "send")
        ));
    }
    if result.not_undoable > 0 {
        parts.push(format!(
            "{} can't be undone (no earlier value known)",
            result.not_undoable
        ));
    }
    parts.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::channel::ChannelId;
    use crate::model::parameter::ParameterPath;

    #[test]
    fn a_click_toggles_and_a_shift_click_takes_the_range() {
        let mut picked = BTreeSet::new();
        let mut anchor = None;
        // Shift with nothing clicked before is a plain click.
        click_input(&mut picked, &mut anchor, 3, true);
        assert_eq!(picked, BTreeSet::from([3]));
        click_input(&mut picked, &mut anchor, 6, true);
        assert_eq!(picked, BTreeSet::from([3, 4, 5, 6]));
        // Backwards, from the last one clicked.
        click_input(&mut picked, &mut anchor, 1, true);
        assert_eq!(picked, BTreeSet::from([1, 2, 3, 4, 5, 6]));
        click_input(&mut picked, &mut anchor, 4, false);
        assert_eq!(picked, BTreeSet::from([1, 2, 3, 5, 6]));
    }

    #[test]
    fn the_result_line_names_what_did_not_go() {
        let sent = MixPasteResult {
            sent: 1,
            ..Default::default()
        };
        assert_eq!(describe_paste(sent, 0, 0), "Pasted 1 value");
        let mixed = MixPasteResult {
            sent: 40,
            safed: 2,
            failed: 1,
            not_undoable: 3,
            offline: false,
        };
        assert_eq!(
            describe_paste(mixed, 4, 1),
            "Pasted 40 values, 2 held back by the safe, 1 could not be sent, pan left as it was \
             on 4 sends (mono aux), 1 send the console no longer has left out, 3 can't be undone \
             (no earlier value known)"
        );
        let offline = MixPasteResult {
            offline: true,
            ..Default::default()
        };
        assert_eq!(
            describe_paste(offline, 0, 0),
            "Offline mode: nothing was sent"
        );
    }

    /// Copy is carried out on the frame that can read the desk, with the
    /// source's pan rule as it is then; the pan note follows the targets.
    #[test]
    fn copy_reads_the_desk_and_the_pan_note_names_mono_targets() {
        let mut config = ConsoleConfig::default();
        config.aux_output_count = 3;
        config.mix_output_types = vec![true; 3];
        config.mix_output_modes = vec![ChannelMode::Stereo, ChannelMode::Mono, ChannelMode::Stereo];
        let mut console = ConsoleState::new(config);
        console.update(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::SendLevel(1),
            },
            ParameterValue::Float(-6.0),
        );
        let mut st = MixCopyState::default();
        st.desk.assume_all_stereo = false;
        st.source = Some(1);
        st.targets = BTreeSet::from([2, 3, 9]);
        st.copy_requested = true;
        st.refresh(&console);

        assert!(!st.copy_requested);
        let clip = st.clipboard.as_ref().expect("copied");
        assert!(clip.source_takes_pan);
        assert_eq!(clip.cells.len(), 1);
        assert_eq!(st.status.as_deref(), Some("Copied 1 send of Aux 1"));
        // Aux 9 is no longer on the desk.
        assert_eq!(st.targets, BTreeSet::from([2, 3]));
        assert_eq!(
            pan_note(&st).as_deref(),
            Some("Pan stays as it is on Aux 2 (mono)")
        );

        // The operator marks aux 1 mono in the Pan Link tab: the next copy
        // of it carries no pan, whatever the target.
        st.desk.mono_overrides = HashSet::from([1]);
        st.copy_requested = true;
        st.refresh(&console);
        assert_eq!(
            pan_note(&st).as_deref(),
            Some("Pan stays as it is: Aux 1 is mono")
        );

        // An aux with nothing in the mirror leaves the clipboard as it was.
        st.source = Some(3);
        st.copy_requested = true;
        st.refresh(&console);
        assert_eq!(st.clipboard.as_ref().map(|c| c.source_aux), Some(1));
        assert_eq!(
            st.status.as_deref(),
            Some("Aux 3 has no send values in the app yet: nothing copied")
        );
    }

    // ── The window itself, clicked through ──────────────────────────────────

    const SCREEN: egui::Vec2 = egui::vec2(1200.0, 900.0);

    /// The window on a desk with sends to aux 1 on inputs 1 to 3.
    struct Rig {
        ctx: egui::Context,
        st: MixCopyState,
        console: ConsoleState,
        blocked: Option<&'static str>,
    }

    impl Rig {
        fn new() -> Self {
            let mut console = ConsoleState::new(ConsoleConfig::default());
            for input in 1..=3 {
                let mut set = |parameter, value| {
                    console.update(
                        ParameterAddress {
                            channel: ChannelId::Input(input),
                            parameter,
                        },
                        value,
                    );
                };
                set(ParameterPath::SendLevel(1), ParameterValue::Float(-6.0));
                set(ParameterPath::SendPan(1), ParameterValue::Float(0.5));
                set(ParameterPath::SendEnabled(1), ParameterValue::Bool(true));
            }
            let mut rig = Rig {
                ctx: egui::Context::default(),
                st: MixCopyState {
                    open: true,
                    ..Default::default()
                },
                console,
                blocked: None,
            };
            for _ in 0..4 {
                rig.frame(vec![]);
            }
            rig
        }

        fn frame(&mut self, events: Vec<egui::Event>) -> Option<MixCopyAction> {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, SCREEN)),
                events,
                ..Default::default()
            };
            let mut action = None;
            let _ = self.ctx.run(input, |ctx| {
                let env = MixCopyEnv {
                    mono_overrides: None,
                    assume_all_stereo: true,
                    blocked: self.blocked,
                    undo_label: None,
                };
                action = draw_mix_copy_window(ctx, &mut self.st, Some(&self.console), env);
            });
            action
        }

        /// Move there, press and release, one event per frame.
        fn click(&mut self, pos: egui::Pos2) -> Option<MixCopyAction> {
            let mut action = self.frame(vec![egui::Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                let event = egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                };
                action = action.or(self.frame(vec![event]));
            }
            action.or(self.frame(vec![]))
        }

        fn area(&self, id: &str) -> egui::Rect {
            self.ctx
                .memory(|m| m.area_rect(egui::Id::new(id)))
                .unwrap_or_else(|| panic!("{id} is not on screen"))
        }

        /// What a click can change in the window.
        fn seen(&self) -> (Option<u16>, bool, Vec<u16>, PasteOptions, bool, bool) {
            (
                self.st.source,
                self.st.clipboard.is_some(),
                self.st.targets.iter().copied().collect(),
                self.st.opts,
                self.st.confirm.is_some(),
                self.st.all_inputs,
            )
        }
    }

    /// Down the window's left edge, in the order an operator works: the first
    /// aux tile as the source, Copy, the first aux tile as the target, Paste,
    /// and the confirmation. Nothing is sent before the confirmation.
    #[test]
    fn clicking_through_the_window_asks_for_the_paste_only_once_confirmed() {
        let mut rig = Rig::new();
        let window = rig.area("Copy aux mix");
        let x = window.left() + 30.0;
        let start = rig.seen();
        assert_eq!(
            start,
            (None, false, vec![], PasteOptions::default(), false, true)
        );

        let mut y = window.top() + 24.0;
        let mut paste_button = None;
        while y < window.bottom() && paste_button.is_none() {
            let pos = egui::pos2(x, y);
            let before = rig.seen();
            let action = rig.click(pos);
            assert!(action.is_none(), "nothing is sent without a confirmation");
            let after = rig.seen();
            y += 4.0;
            if after == before {
                continue;
            }
            let (source, copied, targets, opts, confirm, all_inputs) = after.clone();
            assert!(all_inputs, "at y {}", pos.y);
            if confirm {
                paste_button = Some(pos);
            } else if opts != before.3 {
                // The Level tick, on the way to the Paste button: put it back.
                rig.click(pos);
                assert_eq!(rig.seen(), before, "at y {}", pos.y);
                y += 20.0;
            } else if copied != before.1 {
                assert_eq!((source, targets.as_slice()), (Some(1), &[][..]));
                assert_eq!(rig.st.status.as_deref(), Some("Copied 3 sends of Aux 1"));
            } else {
                // A tile: the source first, the target once the mix is held.
                let expected = match copied {
                    false => (Some(1), vec![]),
                    true => (Some(1), vec![1]),
                };
                assert_eq!((source, targets), expected, "at y {}", pos.y);
                // Past the tile, and past the few points by which egui widens
                // what a click on it takes in.
                y += theme::TILE_H + 8.0;
            }
        }
        let paste_button = paste_button.expect("the Paste button was found");
        assert_eq!(
            rig.seen(),
            (Some(1), true, vec![1], PasteOptions::default(), true, true)
        );

        // Escape takes the confirmation away, and nothing was asked for.
        let escape = |pressed| egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        assert!(rig.frame(vec![escape(true)]).is_none());
        assert!(rig.frame(vec![escape(false)]).is_none());
        assert!(rig.st.confirm.is_none() && !rig.st.busy);

        // Again, and this time agreed to: the first button of the modal.
        assert!(rig.click(paste_button).is_none());
        assert!(rig.st.confirm.is_some());
        let modal = rig.area("mix_paste_confirm_modal");
        let mut asked = None;
        let mut y = modal.top() + 4.0;
        while y < modal.bottom() && asked.is_none() {
            asked = rig.click(egui::pos2(modal.left() + 40.0, y));
            y += 4.0;
        }
        let Some(MixCopyAction::Paste { writes, label }) = asked else {
            panic!("the confirmation's Paste button asks for the paste");
        };
        assert_eq!(label, "Undo paste to Aux 1");
        // Level, pan and switch of three inputs: every aux counts as stereo
        // on a connection that doesn't report bus modes.
        assert_eq!(writes.len(), 9);
        assert!(rig.st.confirm.is_none() && rig.st.busy);

        rig.st.pasted(MixPasteResult {
            sent: 9,
            ..Default::default()
        });
        rig.frame(vec![]);
        assert_eq!(rig.st.status(), Some("Pasted 9 values"));
        assert!(!rig.st.busy);
    }

    /// With the desk out of reach, the window says why and its buttons do
    /// nothing; picking inputs draws the input grid.
    #[test]
    fn a_blocked_window_copies_nothing() {
        let mut rig = Rig::new();
        rig.blocked = Some("The desk isn't answering");
        rig.st.all_inputs = false;
        rig.st.source = Some(1);
        rig.st.picked = BTreeSet::from([1, 2]);
        for _ in 0..3 {
            rig.frame(vec![]);
        }
        let window = rig.area("Copy aux mix");
        let mut y = window.top() + 24.0;
        while y < window.bottom() {
            // Tiles still answer (which inputs are picked may change here);
            // Copy and Paste don't.
            assert!(rig.click(egui::pos2(window.left() + 30.0, y)).is_none());
            y += 6.0;
        }
        assert!(rig.st.clipboard.is_none() && rig.st.confirm.is_none());
        assert!(!rig.st.copy_requested);
    }
}
