use iced::advanced::Widget as _;
use iced::widget::{Space, button, column, container, scrollable, text};
use iced::{Element, Length, Padding};
use jiff::civil::Date as NaiveDate;
use jiff::tz::TimeZone;
use jiff::{Timestamp, ZonedDateTime};

use crate::Message;
use crate::db::Thread;
use crate::ui::calendar::{CalendarMessage, CalendarState};
use crate::ui::calendar_month;
use crate::ui::layout::*;
use crate::ui::theme;
use crate::ui::widgets;

/// Maximum number of starred threads to display in the sidebar.
const MAX_STARRED_ITEMS: usize = 5;

/// Data required by the right sidebar, gathered by the caller.
pub struct RightSidebarData<'a> {
    pub calendar: &'a CalendarState,
    pub threads: &'a [Thread],
}

pub fn view<'a>(open: bool, data: &RightSidebarData<'a>) -> Element<'a, Message> {
    if !open {
        return Space::new().width(0).height(0)._boxed();
    }

    let content = column![
        calendar_section(data.calendar),
        widgets::divider(),
        agenda_section(data.calendar),
        widgets::divider(),
        pinned_section(data.threads),
    ]
    .spacing(0)
    .width(Length::Fill);

    container(
        scrollable(content)
            .spacing(SCROLLBAR_SPACING)
            .height(Length::Fill),
    )
    .width(RIGHT_SIDEBAR_WIDTH)
    .height(Length::Fill)
    .style(theme::ContainerClass::Sidebar.style())
    ._boxed()
}

fn calendar_section(cal: &CalendarState) -> impl iced::Widget<Message> + '_ {
    let today = ZonedDateTime::now().date();

    let mini = calendar_month::mini_month(
        cal.mini_month_year,
        cal.mini_month_month,
        Some(cal.selected_date),
        today,
        cal.week_start,
        &cal.dates_with_events,
        |date| Message::Calendar(Box::new(CalendarMessage::SelectDate(date))),
        Message::Calendar(Box::new(CalendarMessage::PrevMonth)),
        Message::Calendar(Box::new(CalendarMessage::NextMonth)),
    );

    container(column![widgets::section_header("CALENDAR"), mini].spacing(SPACE_XXS))
        .padding(PAD_RIGHT_SIDEBAR)
}

/// Show today's calendar events as a compact time + title list.
fn agenda_section(cal: &CalendarState) -> impl iced::Widget<Message> + '_ {
    let today = ZonedDateTime::now().date();
    let today_events = events_for_date(&cal.events, today);

    let body: Element<'_, Message> = if today_events.is_empty() {
        container(
            text("No events today")
                .size(TEXT_SM)
                .style(theme::TextClass::Tertiary.style()),
        )
        .padding(PAD_ICON_BTN)
        ._boxed()
    } else {
        let mut items = column![].spacing(SPACE_XXXS);
        for ev in &today_events {
            items = items.push(agenda_item(ev)._boxed());
        }
        container(items).padding(PAD_ICON_BTN)._boxed()
    };

    container(column![widgets::section_header("TODAY'S AGENDA"), body].spacing(SPACE_XXS))
        .padding(PAD_RIGHT_SIDEBAR)
}

/// A single agenda row: time range + title. Clicking opens the event detail.
fn agenda_item(
    event: &crate::ui::calendar_time_grid::TimeGridEvent,
) -> impl iced::Widget<Message> + '_ {
    let time_label = if event.all_day {
        "All day".to_string()
    } else {
        format_time_range(event.start_time, event.end_time)
    };

    let time_text = text(time_label)
        .size(TEXT_XS)
        .style(theme::TextClass::Tertiary.style());

    let title_text = text(&event.title)
        .size(TEXT_SM)
        .style(text::base)
        .wrapping(text::Wrapping::None);

    let event_id = event.id.clone();
    button(column![time_text, title_text].spacing(SPACE_XXXS))
        .on_press(Message::Calendar(Box::new(CalendarMessage::EventClicked(
            event_id,
        ))))
        .padding(Padding::from([SPACE_XXXS, 0.0]))
        .width(Length::Fill)
        .style(theme::ButtonClass::Ghost.style())
}

fn pinned_section(threads: &[Thread]) -> impl iced::Widget<Message> + '_ {
    let starred: Vec<&Thread> = threads
        .iter()
        .filter(|t| t.is_starred)
        .take(MAX_STARRED_ITEMS)
        .collect();

    let body: Element<'_, Message> = if starred.is_empty() {
        container(
            text("No pinned items")
                .size(TEXT_SM)
                .style(theme::TextClass::Tertiary.style()),
        )
        .padding(PAD_ICON_BTN)
        ._boxed()
    } else {
        let mut items = column![].spacing(SPACE_XS);
        for thread in &starred {
            items = items.push(starred_item(thread)._boxed());
        }
        container(items).padding(PAD_ICON_BTN)._boxed()
    };

    container(column![widgets::section_header("PINNED ITEMS"), body].spacing(SPACE_XXS))
        .padding(PAD_RIGHT_SIDEBAR)
}

/// A compact starred thread row: sender on line 1, subject on line 2.
fn starred_item(thread: &Thread) -> impl iced::Widget<Message> + '_ {
    let sender = thread
        .from_name
        .as_deref()
        .or(thread.from_address.as_deref())
        .unwrap_or("Unknown");

    let subject = thread.subject.as_deref().unwrap_or("(no subject)");

    let sender_text = text(sender)
        .size(TEXT_XS)
        .style(theme::TextClass::Tertiary.style())
        .wrapping(text::Wrapping::None);

    let subject_text = text(subject)
        .size(TEXT_SM)
        .style(text::base)
        .wrapping(text::Wrapping::None);

    column![sender_text, subject_text].spacing(SPACE_XXXS)
}

// ── Helpers ─────────────────────────────────────────────

/// Filter calendar events to those occurring on a specific date.
fn events_for_date(
    events: &[crate::ui::calendar_time_grid::TimeGridEvent],
    date: NaiveDate,
) -> Vec<&crate::ui::calendar_time_grid::TimeGridEvent> {
    events
        .iter()
        .filter(|ev| {
            let Ok(start_dt) = Timestamp::from_second(ev.start_time) else {
                return false;
            };
            let Ok(end_dt) = Timestamp::from_second(ev.end_time) else {
                return false;
            };
            // Host zone: the grid day an event lands on must agree with
            // `CalendarState::rebuild_view_data`, which derives the same span
            // locally. The chrono-era UTC read put a late-evening event on
            // the wrong day for any non-UTC user.
            let start_date = start_dt.to_zoned_datetime(TimeZone::system()).date();
            let end_date = end_dt.to_zoned_datetime(TimeZone::system()).date();
            date >= start_date && date <= end_date
        })
        .collect()
}

/// Format a Unix timestamp range as "HH:MM -- HH:MM".
fn format_time_range(start: i64, end: i64) -> String {
    let local = |seconds: i64| {
        Timestamp::from_second(seconds)
            .ok()
            .map(|ts| ts.to_zoned_datetime(TimeZone::system()))
    };
    match (local(start), local(end)) {
        (Some(s), Some(e)) => format!("{} \u{2013} {}", s.strftime("%H:%M"), e.strftime("%H:%M")),
        (Some(s), None) => s.strftime("%H:%M").to_string(),
        _ => String::new(),
    }
}
