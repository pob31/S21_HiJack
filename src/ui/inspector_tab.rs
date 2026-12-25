use std::sync::Arc;

use eframe::egui;
use tokio::sync::RwLock;

use super::help::{HelpKey, help};
use super::theme;
use crate::model::channel::ChannelId;
use crate::model::state::ConsoleState;

/// State for the Inspector tab.
pub struct InspectorTabState {
    /// Text filter applied to any column.
    pub filter: String,
    /// Filter by channel type (None = show all).
    pub channel_type_filter: Option<ChannelTypeFilter>,
    /// Column to sort by.
    pub sort_column: SortColumn,
    /// Sort ascending.
    pub sort_ascending: bool,
    /// The table as last built, and what it was built from.
    rows: Vec<InspectorRow>,
    built_from: Option<RowsKey>,
}

/// What the rows depend on: the mirror's generation, the filters and the sort.
type RowsKey = (u64, String, Option<ChannelTypeFilter>, SortColumn, bool);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelTypeFilter {
    Input,
    Aux,
    Group,
    Master,
    Matrix,
    ControlGroup,
    GraphicEq,
    MatrixInput,
}

impl ChannelTypeFilter {
    fn label(&self) -> &str {
        match self {
            Self::Input => "Input",
            Self::Aux => "Aux",
            Self::Group => "Group",
            Self::Master => "Master",
            Self::Matrix => "Matrix",
            Self::ControlGroup => "CG",
            Self::GraphicEq => "GEQ",
            Self::MatrixInput => "MtxIn",
        }
    }

    fn matches(&self, ch: &ChannelId) -> bool {
        matches!(
            (self, ch),
            (Self::Input, ChannelId::Input(_))
                | (Self::Aux, ChannelId::Aux(_))
                | (Self::Group, ChannelId::Group(_))
                | (Self::Master, ChannelId::Master(_))
                | (Self::Matrix, ChannelId::Matrix(_))
                | (Self::ControlGroup, ChannelId::ControlGroup(_))
                | (Self::GraphicEq, ChannelId::GraphicEq(_))
                | (Self::MatrixInput, ChannelId::MatrixInput(_))
        )
    }

    const ALL: &[Self] = &[
        Self::Input,
        Self::Aux,
        Self::Group,
        Self::Master,
        Self::Matrix,
        Self::ControlGroup,
        Self::GraphicEq,
        Self::MatrixInput,
    ];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortColumn {
    Channel,
    Parameter,
    Value,
}

impl Default for InspectorTabState {
    fn default() -> Self {
        Self {
            filter: String::new(),
            channel_type_filter: None,
            sort_column: SortColumn::Channel,
            sort_ascending: true,
            rows: Vec::new(),
            built_from: None,
        }
    }
}

/// A single row in the inspector table.
struct InspectorRow {
    id: ChannelId,
    channel: String,
    parameter: String,
    value: String,
}

/// Rebuild the rows if the mirror, the filters or the sort changed. While the
/// mirror's lock is busy the previous rows stay.
fn refresh_rows(tab: &mut InspectorTabState, state: &Arc<RwLock<ConsoleState>>) {
    // Only copy under the lock: the desk's updates wait for it.
    let (entries, key) = {
        let Ok(st) = state.try_read() else { return };
        let key = (
            st.generation(),
            tab.filter.to_lowercase(),
            tab.channel_type_filter,
            tab.sort_column,
            tab.sort_ascending,
        );
        if tab.built_from.as_ref() == Some(&key) {
            return;
        }
        let entries: Vec<_> = st
            .iter_parameters()
            .filter(|(addr, _)| {
                tab.channel_type_filter
                    .is_none_or(|ct| ct.matches(&addr.channel))
            })
            .map(|(addr, value)| (addr.clone(), value.clone()))
            .collect();
        (entries, key)
    };

    let filter = &key.1;
    let mut rows: Vec<InspectorRow> = entries
        .into_iter()
        .map(|(addr, value)| InspectorRow {
            channel: format!("{}", addr.channel),
            parameter: format!("{:?}", addr.parameter),
            value: format!("{}", value),
            id: addr.channel,
        })
        .filter(|row| {
            filter.is_empty()
                || row.channel.to_lowercase().contains(filter)
                || row.parameter.to_lowercase().contains(filter)
                || row.value.to_lowercase().contains(filter)
        })
        .collect();
    rows.sort_by(|a, b| {
        let cmp = match tab.sort_column {
            SortColumn::Channel => a.channel.cmp(&b.channel),
            SortColumn::Parameter => a.parameter.cmp(&b.parameter),
            SortColumn::Value => a.value.cmp(&b.value),
        };
        if tab.sort_ascending {
            cmp
        } else {
            cmp.reverse()
        }
    });
    tab.rows = rows;
    tab.built_from = Some(key);
}

/// Draw the Inspector tab.
pub fn draw_inspector_tab(
    ui: &mut egui::Ui,
    tab: &mut InspectorTabState,
    state: &Arc<RwLock<ConsoleState>>,
) {
    // ── Toolbar ──
    theme::card_frame().show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label("Filter:");
            ui.add(
                egui::TextEdit::singleline(&mut tab.filter)
                    .desired_width(200.0)
                    .hint_text("channel, param, or value..."),
            )
            .on_hover_text(help(HelpKey::InspectorFilter));

            ui.add_space(12.0);
            ui.label("Type:");

            // "All" button
            let all_active = tab.channel_type_filter.is_none();
            let fill = if all_active {
                theme::ACCENT_BLUE
            } else {
                theme::btn_neutral()
            };
            let text_color = if all_active {
                theme::TEXT_PRIMARY
            } else {
                theme::neutral_inactive_text()
            };
            if ui
                .add(
                    egui::Button::new(egui::RichText::new("All").color(text_color))
                        .fill(fill)
                        .corner_radius(4.0),
                )
                .on_hover_text(help(HelpKey::InspectorTypeAll))
                .clicked()
            {
                tab.channel_type_filter = None;
            }

            for ct in ChannelTypeFilter::ALL {
                let is_active = tab.channel_type_filter == Some(*ct);
                let fill = if is_active {
                    theme::ACCENT_BLUE
                } else {
                    theme::btn_neutral()
                };
                let text_color = if is_active {
                    theme::TEXT_PRIMARY
                } else {
                    theme::neutral_inactive_text()
                };
                if ui
                    .add(
                        egui::Button::new(egui::RichText::new(ct.label()).color(text_color))
                            .fill(fill)
                            .corner_radius(4.0),
                    )
                    .on_hover_text(help(HelpKey::InspectorTypeFilter))
                    .clicked()
                {
                    tab.channel_type_filter = Some(*ct);
                }
            }
        });

        // Param count
        if let Ok(st) = state.try_read() {
            ui.add_space(2.0);
            ui.label(
                egui::RichText::new(format!(
                    "{} parameters in state mirror",
                    st.parameter_count()
                ))
                .color(theme::label_weak())
                .small(),
            );
        }
    });

    ui.add_space(4.0);

    refresh_rows(tab, state);
    let rows = &tab.rows;

    // ── Table ──
    let text_height = ui.text_style_height(&egui::TextStyle::Body);
    let row_height = text_height + 4.0;

    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            use egui_extras::{Column, TableBuilder};

            TableBuilder::new(ui)
                .striped(true)
                .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
                .column(Column::initial(150.0).at_least(100.0)) // Channel
                .column(Column::initial(250.0).at_least(150.0)) // Parameter
                .column(Column::remainder()) // Value
                .header(row_height, |mut header| {
                    header.col(|ui| {
                        if ui
                            .selectable_label(tab.sort_column == SortColumn::Channel, "Channel")
                            .on_hover_text(help(HelpKey::InspectorSortHeader))
                            .clicked()
                        {
                            if tab.sort_column == SortColumn::Channel {
                                tab.sort_ascending = !tab.sort_ascending;
                            } else {
                                tab.sort_column = SortColumn::Channel;
                                tab.sort_ascending = true;
                            }
                        }
                    });
                    header.col(|ui| {
                        if ui
                            .selectable_label(tab.sort_column == SortColumn::Parameter, "Parameter")
                            .on_hover_text(help(HelpKey::InspectorSortHeader))
                            .clicked()
                        {
                            if tab.sort_column == SortColumn::Parameter {
                                tab.sort_ascending = !tab.sort_ascending;
                            } else {
                                tab.sort_column = SortColumn::Parameter;
                                tab.sort_ascending = true;
                            }
                        }
                    });
                    header.col(|ui| {
                        if ui
                            .selectable_label(tab.sort_column == SortColumn::Value, "Value")
                            .on_hover_text(help(HelpKey::InspectorSortHeader))
                            .clicked()
                        {
                            if tab.sort_column == SortColumn::Value {
                                tab.sort_ascending = !tab.sort_ascending;
                            } else {
                                tab.sort_column = SortColumn::Value;
                                tab.sort_ascending = true;
                            }
                        }
                    });
                })
                .body(|body| {
                    body.rows(row_height, rows.len(), |mut row| {
                        let entry = &rows[row.index()];
                        row.col(|ui| {
                            ui.colored_label(theme::channel_color(&entry.id), &entry.channel);
                        });
                        row.col(|ui| {
                            ui.label(&entry.parameter);
                        });
                        row.col(|ui| {
                            ui.label(egui::RichText::new(&entry.value).color(theme::label_color()));
                        });
                    });
                });
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::parameter::{ParameterAddress, ParameterPath, ParameterValue};

    /// Audit ui-editors-21: the rows are kept between frames, but follow the
    /// desk, the filters and the sort at once.
    #[test]
    fn rows_follow_the_desk_and_are_kept_otherwise() {
        let state = Arc::new(RwLock::new(ConsoleState::new(Default::default())));
        let set = |ch: ChannelId, v: f32| {
            let addr = ParameterAddress {
                channel: ch,
                parameter: ParameterPath::Fader,
            };
            state
                .blocking_write()
                .update(addr, ParameterValue::Float(v));
        };
        let mut tab = InspectorTabState::default();
        let show = |tab: &mut InspectorTabState| {
            refresh_rows(tab, &state);
            tab.rows
                .iter()
                .map(|r| r.channel.clone())
                .collect::<Vec<_>>()
        };
        set(ChannelId::Input(1), -10.0);
        set(ChannelId::Aux(2), -20.0);
        assert_eq!(show(&mut tab), ["Aux 2", "Input 1"]);

        // Nothing changed: not built again.
        tab.rows[0].value = "kept".into();
        show(&mut tab);
        assert_eq!(tab.rows[0].value, "kept");

        set(ChannelId::Aux(2), -5.0);
        show(&mut tab);
        assert_eq!(
            tab.rows[0].value,
            ParameterValue::Float(-5.0).to_string(),
            "the desk's new value"
        );

        // A busy lock doesn't empty the table.
        let busy = state.blocking_write();
        assert_eq!(show(&mut tab).len(), 2);
        drop(busy);

        tab.sort_ascending = false;
        assert_eq!(show(&mut tab), ["Input 1", "Aux 2"]);
        tab.channel_type_filter = Some(ChannelTypeFilter::Input);
        assert_eq!(show(&mut tab), ["Input 1"]);
        tab.channel_type_filter = None;
        tab.filter = "AUX".into();
        assert_eq!(show(&mut tab), ["Aux 2"]);
    }
}
