use iced::advanced::Widget as _;
use iced::widget::column;
use iced::{Element, Length};

use crate::ui::layout::*;
use crate::ui::settings::row_widgets::*;
use crate::ui::settings::types::*;

pub(super) fn filters_tab(state: &Settings) -> Element<'_, SettingsMessage> {
    let mut col = column![]
        .spacing(SPACE_LG)
        .width(Length::Fill.max(SETTINGS_CONTENT_MAX_WIDTH));

    if !state.demo_filters.is_empty() {
        col = col.push(section(
            "Filters",
            vec![editable_list(
                "filters",
                &state.demo_filters,
                "Add Filter",
                &state.drag_state,
            )],
        ));
    }
    col._boxed()
}
