//! Cue-list popup — a floating window opened from the top-bar transport that
//! lists every cue and lets the operator jump straight to any of them (instead
//! of stepping PREV/GO one at a time). Each row has a Fire button that makes
//! that cue current and recalls it via [`super::cue_transport::fire_cue_by_id`].

use std::sync::Arc;

use eframe::egui;
use tokio::sync::RwLock;
use uuid::Uuid;

use super::UiEvent;
use super::help::{HelpHover, HelpKey, help};
use super::theme;
use crate::console::cue_manager::CueManager;
use crate::console::palette_manager::PaletteManager;
use crate::console::snapshot_engine::SnapshotEngine;
use crate::persistence::show_file::WindowPlacement;

/// Where the Cue List window goes: as the show has it, until the operator
/// moves or resizes the window.
#[derive(Default)]
pub struct CueListWindow {
    placement: Option<WindowPlacement>,
    /// Part of the window's egui id. egui reads a window's default place only
    /// the first time it sees the id, so a new show needs a new one.
    generation: u64,
    /// The window as last drawn; `None` while it is closed.
    seen: Option<WindowPlacement>,
    /// The operator is moving or resizing the window.
    moving: bool,
}

impl CueListWindow {
    /// What a save writes.
    pub fn placement(&self) -> Option<WindowPlacement> {
        self.placement
    }

    /// Take the place a show was saved with (`None`: the default place).
    pub fn set_from_show(&mut self, placement: Option<WindowPlacement>) {
        *self = Self {
            placement,
            generation: self.generation + 1,
            ..Self::default()
        };
    }

    fn closed(&mut self) {
        self.seen = None;
        self.moving = false;
    }

    /// Follow the window as drawn this frame. Its place is taken once the
    /// pointer is up after a move or resize. A change with the pointer up is
    /// egui fitting the window to the screen: not the operator's choice, so
    /// a smaller display doesn't overwrite the place in the show.
    fn track(&mut self, now: WindowPlacement, pointer_busy: bool) {
        let changed = self.seen.is_some_and(|seen| seen != now);
        self.seen = Some(now);
        if pointer_busy {
            self.moving |= changed;
        } else if self.moving {
            self.moving = false;
            self.placement = Some(now);
        }
    }
}

/// One cue's display data, snapshotted out from under the cue-manager lock so
/// we don't hold the guard across the render closure. Last frame's rows are
/// kept in egui temp data as a fallback for frames where the lock is busy.
struct CueRow {
    id: Uuid,
    number: f32,
    name: String,
    console_snapshot: Option<i32>,
    snapshot_name: Option<String>,
    is_current: bool,
    /// The cue after the current one — its notes are shown alongside the
    /// current cue's so the operator can read ahead in the script.
    is_next: bool,
    /// Operator script notes; shown inline under the current and next rows.
    notes: String,
}

/// Draw the cue-list popup if `open`. `open` is the standard egui pattern: the
/// window's title-bar `×` clears it.
#[allow(clippy::too_many_arguments)]
pub fn draw_cue_list_popup(
    ctx: &egui::Context,
    open: &mut bool,
    window: &mut CueListWindow,
    cue_manager: &Arc<RwLock<CueManager>>,
    palette_manager: &Arc<RwLock<PaletteManager>>,
    snapshot_engine: &Option<Arc<SnapshotEngine>>,
    is_connected: bool,
    runtime: &tokio::runtime::Handle,
    ui_tx: &std::sync::mpsc::Sender<UiEvent>,
) {
    // The current cue the list last scrolled to. Cleared while the popup is
    // closed so reopening it scrolls to the current cue again.
    let follow_id = egui::Id::new("cue_list_popup_followed");
    if !*open {
        ctx.data_mut(|d| d.remove::<Option<Uuid>>(follow_id));
        window.closed();
        return;
    }

    // Snapshot the cue rows (cheap clone) so the render closure holds no lock.
    // While a writer holds the lock (e.g. a cue edit being saved), draw last
    // frame's rows instead of skipping the window: an empty frame would make
    // the window flicker and let its scroll position snap back to the top.
    let cache_id = egui::Id::new("cue_list_popup_rows");
    let rows: Arc<Vec<CueRow>> = match cue_manager.try_read() {
        Ok(mgr) => {
            let current_id = mgr.current_cue().map(|c| c.id);
            let next_id = mgr.next_cue().map(|c| c.id);
            let rows: Arc<Vec<CueRow>> = Arc::new(
                mgr.cue_list
                    .cues
                    .iter()
                    .map(|c| CueRow {
                        id: c.id,
                        number: c.cue_number,
                        name: c.name.clone(),
                        console_snapshot: c.console_snapshot,
                        snapshot_name: c
                            .snapshot_id
                            .and_then(|sid| mgr.get_snapshot(&sid))
                            .map(|s| s.name.clone()),
                        is_current: Some(c.id) == current_id,
                        is_next: Some(c.id) == next_id,
                        notes: c.notes.clone(),
                    })
                    .collect(),
            );
            drop(mgr);
            ctx.data_mut(|d| d.insert_temp(cache_id, rows.clone()));
            rows
        }
        Err(_) => {
            ctx.request_repaint();
            match ctx.data(|d| d.get_temp::<Arc<Vec<CueRow>>>(cache_id)) {
                Some(rows) => rows,
                None => return, // nothing drawn yet; try again next frame
            }
        }
    };

    let mut fire_id: Option<Uuid> = None;
    let mut select_id: Option<Uuid> = None;

    let mut egui_window = egui::Window::new("Cue List")
        .id(egui::Id::new(("cue_list_popup", window.generation)))
        .open(open)
        .collapsible(false)
        .resizable(true)
        .default_size([460.0, 420.0]);
    if let Some(p) = window.placement {
        // egui keeps the window on screen if the display is now smaller.
        egui_window = egui_window.default_pos(p.pos).default_size(p.size);
    }
    let mut content_size = egui::Vec2::ZERO;
    let shown = egui_window.show(ctx, |ui| {
        content_size = ui.max_rect().size();
        theme::hold_window_still(ui);
        if rows.is_empty() {
            ui.label(egui::RichText::new("No cues yet.").color(theme::label_weak()))
                .on_hover_help_inline(HelpKey::CueInfoEmpty);
            return;
        }
        if !is_connected {
            ui.label(
                egui::RichText::new("Connect to the console to fire cues.")
                    .color(theme::label_weak())
                    .small(),
            )
            .on_hover_help_inline(HelpKey::CueInfoConnectToFire);
            ui.add_space(4.0);
        }
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                // Screen-space top of the current cue's row, for the
                // follow-scroll after the loop.
                let mut current_top: Option<f32> = None;
                for row in rows.iter() {
                    let bg = if row.is_current {
                        theme::cue_current_bg()
                    } else {
                        theme::bg_panel()
                    };
                    let stroke = if row.is_current {
                        egui::Stroke::new(1.0, theme::cue_current_border())
                    } else {
                        egui::Stroke::NONE
                    };
                    let mut row_clicked = false;
                    let row_frame = egui::Frame::new()
                        .fill(bg)
                        .stroke(stroke)
                        .corner_radius(4.0)
                        .inner_margin(egui::Margin::symmetric(8, 4))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                let fire = egui::Button::new(
                                    egui::RichText::new("Fire")
                                        .color(theme::TEXT_PRIMARY)
                                        .strong(),
                                )
                                .fill(theme::ACCENT_GREEN)
                                .corner_radius(4.0)
                                .min_size(egui::vec2(54.0, 22.0));
                                if ui
                                    .add_enabled(is_connected, fire)
                                    .on_hover_text(help(HelpKey::CueListJump))
                                    .clicked()
                                {
                                    fire_id = Some(row.id);
                                }

                                // "current" marker so the highlighted row
                                // reads clearly even at a glance.
                                let marker = if row.is_current { "▶ " } else { "   " };
                                ui.add_space(8.0);
                                let num = ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(format!(
                                            "{marker}Cue {:.1}",
                                            row.number
                                        ))
                                        .strong()
                                        .color(
                                            if row.is_current {
                                                theme::ACCENT_BLUE
                                            } else {
                                                theme::label_color()
                                            },
                                        ),
                                    )
                                    .sense(egui::Sense::click()),
                                );
                                let nm = if row.name.is_empty() {
                                    None
                                } else {
                                    Some(
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(&row.name)
                                                    .color(theme::label_color()),
                                            )
                                            .sense(egui::Sense::click()),
                                        ),
                                    )
                                };

                                // Right-aligned meta + a click-sensing fill
                                // strip so the whole row selects (set current
                                // without firing).
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let mut meta = String::new();
                                        if let Some(r) = row.console_snapshot {
                                            meta.push_str(&format!("row {r}"));
                                        }
                                        if let Some(n) = &row.snapshot_name {
                                            if !meta.is_empty() {
                                                meta.push_str("  ·  ");
                                            }
                                            meta.push_str(n);
                                        }
                                        if !meta.is_empty() {
                                            ui.label(
                                                egui::RichText::new(meta)
                                                    .color(theme::label_weak())
                                                    .small(),
                                            );
                                        }
                                        let fill_w = ui.available_width().max(1.0);
                                        let (_, r_fill) = ui.allocate_exact_size(
                                            egui::vec2(fill_w, 20.0),
                                            egui::Sense::click(),
                                        );
                                        if r_fill.clicked() {
                                            row_clicked = true;
                                        }
                                    },
                                );

                                if num.clicked() || nm.map(|r| r.clicked()).unwrap_or(false) {
                                    row_clicked = true;
                                }
                            });

                            // Script notes for the current + next cues,
                            // shown inline so the operator can follow along.
                            if (row.is_current || row.is_next) && !row.notes.trim().is_empty() {
                                // Block indent: a non-wrapping row with a
                                // 62px spacer, then a wrapping label. Every
                                // wrapped line then starts at the same 62px
                                // left edge as the first (horizontal_wrapped
                                // + add_space only indented the first line).
                                //
                                // The notes are what the operator reads
                                // during the show, so they get full-contrast
                                // body text a notch above the row's own
                                // size, plus a bar down their left edge
                                // (amber on the current cue) so the block
                                // stands out from the row.
                                ui.add_space(2.0);
                                ui.horizontal_top(|ui| {
                                    ui.add_space(56.0);
                                    let (bar, _) = ui.allocate_exact_size(
                                        egui::vec2(3.0, 0.0),
                                        egui::Sense::hover(),
                                    );
                                    ui.add_space(6.0);
                                    let notes = ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(row.notes.trim())
                                                .size(theme::FONT_SIZE_BODY + 2.0)
                                                .color(theme::label_color()),
                                        )
                                        .wrap(),
                                    );
                                    let bar = egui::Rect::from_x_y_ranges(
                                        bar.x_range(),
                                        notes.rect.y_range(),
                                    );
                                    ui.painter().rect_filled(
                                        bar,
                                        1.5,
                                        if row.is_current {
                                            theme::ACCENT_AMBER
                                        } else {
                                            theme::label_weak()
                                        },
                                    );
                                });
                                ui.add_space(2.0);
                            }
                        });
                    if row.is_current {
                        current_top = Some(row_frame.response.rect.top());
                    }
                    if row_clicked {
                        select_id = Some(row.id);
                    }
                    ui.add_space(2.0);
                }

                // Follow the current cue: when it changes (or the popup
                // opens), scroll so its row sits a third of the way down
                // the list, clamped at either end. Only on a change, so
                // the operator can still scroll freely between cues.
                let current_id = rows.iter().find(|r| r.is_current).map(|r| r.id);
                let followed = ctx.data(|d| d.get_temp::<Option<Uuid>>(follow_id));
                if let Some(top) = current_top
                    && followed != Some(current_id)
                    && !ui.is_sizing_pass()
                {
                    let content = ui.min_rect();
                    let view_h = ui.clip_rect().height();
                    let max_offset = (content.height() - view_h).max(0.0);
                    let offset = (top - content.top() - view_h / 3.0).clamp(0.0, max_offset);
                    // Align::Min puts the rect's top at the viewport's top,
                    // less one item spacing, which the rect adds back.
                    let y = content.top() + offset + ui.spacing().item_spacing.y;
                    let target = egui::Rect::from_x_y_ranges(content.x_range(), y..=y + view_h);
                    // Jump straight there on open; glide on a cue change.
                    let animation = if followed.is_none() {
                        egui::style::ScrollAnimation::none()
                    } else {
                        ui.style().scroll_animation
                    };
                    ui.scroll_to_rect_animation(target, Some(egui::Align::Min), animation);
                    ctx.data_mut(|d| d.insert_temp(follow_id, current_id));
                }
            });
    });

    if let Some(shown) = shown {
        let pos = shown.response.rect.min.round();
        let size = content_size.round();
        let pointer_busy = ctx.input(|i| i.pointer.any_down() || i.pointer.any_released());
        window.track(
            WindowPlacement {
                pos: pos.into(),
                size: size.into(),
            },
            pointer_busy,
        );
        if window.moving {
            // The place is taken on the first frame with the pointer up.
            ctx.request_repaint();
        }
    }

    if let Some(id) = fire_id {
        super::cue_transport::fire_cue_by_id(
            id,
            cue_manager,
            palette_manager,
            snapshot_engine,
            runtime,
            ui_tx,
        );
    } else if let Some(id) = select_id {
        // Row click (not the Fire button): make it current without recalling.
        super::cue_transport::set_current_cue(id, cue_manager, runtime);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::snapshot::{Cue, CueList};

    struct Rig {
        ctx: egui::Context,
        window: CueListWindow,
        cues: Arc<RwLock<CueManager>>,
        palettes: Arc<RwLock<PaletteManager>>,
        runtime: tokio::runtime::Runtime,
        screen: egui::Vec2,
    }

    impl Rig {
        fn new(placement: Option<WindowPlacement>) -> Self {
            let mut list = CueList::default();
            list.cues.push(Cue::new(1.0, "One".into()));
            let mut window = CueListWindow::default();
            window.set_from_show(placement);
            Self {
                ctx: egui::Context::default(),
                window,
                cues: Arc::new(RwLock::new(CueManager::new(list))),
                palettes: Arc::new(RwLock::new(PaletteManager::new())),
                runtime: tokio::runtime::Runtime::new().unwrap(),
                screen: egui::vec2(1600.0, 1000.0),
            }
        }

        fn frame(&mut self, events: Vec<egui::Event>) {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, self.screen)),
                events,
                ..Default::default()
            };
            let (tx, _rx) = std::sync::mpsc::channel();
            let ctx = self.ctx.clone();
            let _ = ctx.run(input, |ctx| {
                draw_cue_list_popup(
                    ctx,
                    &mut true,
                    &mut self.window,
                    &self.cues,
                    &self.palettes,
                    &None,
                    false,
                    self.runtime.handle(),
                    &tx,
                );
            });
        }

        fn settle(&mut self) -> WindowPlacement {
            for _ in 0..4 {
                self.frame(vec![]);
            }
            self.window.seen.unwrap()
        }

        fn drag(&mut self, from: egui::Pos2, by: egui::Vec2) {
            let button = |pos, pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            };
            self.frame(vec![egui::Event::PointerMoved(from)]);
            self.frame(vec![button(from, true)]);
            self.frame(vec![egui::Event::PointerMoved(from + by * 0.5)]);
            self.frame(vec![egui::Event::PointerMoved(from + by)]);
            self.frame(vec![button(from + by, false)]);
        }
    }

    const PLACED: WindowPlacement = WindowPlacement {
        pos: [200.0, 150.0],
        size: [600.0, 500.0],
    };

    #[test]
    fn opens_where_the_show_says() {
        let mut rig = Rig::new(Some(PLACED));
        assert_eq!(rig.settle(), PLACED);
        assert_eq!(rig.window.placement(), Some(PLACED));

        // Another show opened while the window is up moves it.
        let other = WindowPlacement {
            pos: [30.0, 40.0],
            size: [480.0, 700.0],
        };
        rig.window.set_from_show(Some(other));
        assert_eq!(rig.settle(), other);
    }

    #[test]
    fn a_move_or_resize_is_kept_and_reopens_the_same() {
        let mut rig = Rig::new(None);
        let start = rig.settle();
        assert_eq!(rig.window.placement(), None, "opening it is not a move");

        let title = egui::pos2(start.pos[0] + 60.0, start.pos[1] + 12.0);
        rig.drag(title, egui::vec2(120.0, 80.0));
        rig.settle();
        let moved = rig.window.placement().expect("the move is kept");
        assert_eq!(moved.pos, [start.pos[0] + 120.0, start.pos[1] + 80.0]);
        assert_eq!(moved.size, start.size);

        let id = egui::Id::new(("cue_list_popup", rig.window.generation));
        let rect = rig.ctx.memory(|m| m.area_rect(id)).unwrap();
        rig.drag(rect.max - egui::vec2(1.0, 1.0), egui::vec2(90.0, 70.0));
        rig.settle();
        let resized = rig.window.placement().unwrap();
        assert_eq!(resized.pos, moved.pos);
        assert!(resized.size[0] > moved.size[0] + 80.0, "{resized:?}");
        assert!(resized.size[1] > moved.size[1] + 60.0, "{resized:?}");

        assert_eq!(Rig::new(Some(resized)).settle(), resized);
    }

    #[test]
    fn a_smaller_screen_does_not_overwrite_the_place() {
        let mut rig = Rig::new(Some(PLACED));
        rig.settle();
        rig.screen = egui::vec2(700.0, 450.0);
        let fitted = rig.settle();
        assert_ne!(fitted, PLACED);
        assert_eq!(rig.window.placement(), Some(PLACED));
    }
}
