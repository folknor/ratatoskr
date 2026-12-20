#![allow(dead_code)]

use std::path::Path;

use iced::advanced::Widget as _;
use iced::widget::{Space, button, column, container, row, text};
use iced::{Alignment, Element, Length, Theme};

use crate::db::{DateDisplay, Thread, ThreadMessage};
use crate::font;
use crate::icon;
use crate::ui::label_paint::LabelPaint;
use crate::ui::layout::{
    AVATAR_MESSAGE_CARD, AVATAR_THREAD_CARD, ICON_SM, ICON_XS, PAD_BADGE, PAD_BODY, PAD_CARD,
    PAD_ICON_BTN, PAD_THREAD_CARD, SPACE_SM, SPACE_XS, SPACE_XXS, SPACE_XXXS, TEXT_LG, TEXT_MD,
    TEXT_SM, TEXT_XS, THREAD_CARD_HEIGHT,
};
use crate::ui::theme;

use super::avatars::{avatar_circle, label_dot, sender_avatar};
use super::buttons::reply_button;

/// The host-zone wall clock for a Unix second. Card timestamps are labels a
/// user reads against their own clock; the chrono-era UTC rendering (an
/// accidental missing `with_timezone(&Local)`) was off by the UTC offset for
/// every non-UTC user.
fn local_dt(seconds: i64) -> Option<jiff::ZonedDateTime> {
    jiff::Timestamp::from_second(seconds)
        .ok()
        .map(|ts| ts.to_zoned_datetime(jiff::tz::TimeZone::system()))
}
use super::highlighted::highlighted_text_body;

#[cfg_attr(feature = "hotpath", hotpath::measure)]
pub fn thread_card<'a, M: Clone + 'a>(
    thread: &'a Thread,
    index: usize,
    selected: bool,
    label_paints: &[LabelPaint],
    bimi_logo: Option<&Path>,
    on_select: impl Fn(usize) -> M,
) -> Element<'a, M> {
    let sender = thread
        .from_name
        .as_deref()
        .or(thread.from_address.as_deref())
        .unwrap_or("(unknown)");

    let subject = thread.subject.as_deref().unwrap_or("(no subject)");
    // Phase 7-8: when the search hit's primary match was an attachment,
    // surface that fact in the snippet slot so the user sees "matched in
    // <filename>" rather than an unrelated body snippet. Otherwise show
    // the message snippet as before.
    let attachment_match = thread.match_kind.as_ref().and_then(|mk| match mk {
        rtsk::search::MatchKind::Attachment {
            filename, snippet, ..
        } => Some((filename.as_str(), snippet.as_str())),
        _ => None,
    });
    let snippet = thread.snippet.as_deref().unwrap_or("");

    let date_str = thread
        .last_message_at
        .and_then(|ts| {
            local_dt(ts).map(|dt| {
                let diff = jiff::Timestamp::now().duration_since(dt.timestamp());
                if diff.as_hours() < 24 {
                    dt.strftime("%-I:%M %p").to_string().trim().to_string()
                } else if diff.as_hours() < 24 * 7 {
                    dt.strftime("%a").to_string()
                } else {
                    dt.strftime("%b %d").to_string()
                }
            })
        })
        .unwrap_or_default();

    let sender_font = if thread.is_read {
        font::text()
    } else {
        font::text_semibold()
    };

    let subject_style: fn(&Theme) -> text::Style = if thread.is_read {
        theme::TextClass::Muted.style()
    } else {
        theme::TextClass::Accent.style()
    };

    let mut indicators = row![].spacing(SPACE_XXS).align_y(Alignment::Center);
    if thread.is_local_draft {
        indicators = indicators.push(
            container(
                text("Draft")
                    .size(TEXT_XS)
                    .style(theme::TextClass::Accent.style()),
            )
            .padding(PAD_BADGE)
            .style(theme::ContainerClass::KeyBadge.style())
            ._boxed(),
        );
    }
    for &paint in label_paints {
        indicators = indicators.push(label_dot(paint));
    }
    if thread.is_replied {
        indicators = indicators.push(
            icon::reply()
                .size(ICON_XS)
                .style(theme::TextClass::Tertiary.style())
                ._boxed(),
        );
    }
    if thread.is_forwarded {
        indicators = indicators.push(
            icon::forward()
                .size(ICON_XS)
                .style(theme::TextClass::Tertiary.style())
                ._boxed(),
        );
    }
    if thread.has_attachments {
        indicators = indicators.push(
            icon::paperclip()
                .size(ICON_XS)
                .style(theme::TextClass::Tertiary.style())
                ._boxed(),
        );
    }

    let top_row = row![
        container(
            text(sender)
                .size(TEXT_MD)
                .style(text::base)
                .font(sender_font),
        )
        .width(Length::Fill),
        container(
            text(date_str)
                .size(TEXT_XS)
                .style(theme::TextClass::Tertiary.style())
        ),
    ]
    .align_y(Alignment::Center);

    let subject_row = row![
        container(
            text(subject)
                .size(TEXT_MD)
                .style(subject_style)
                .font(font::text())
                .wrapping(text::Wrapping::None),
        )
        .width(Length::Fill),
    ];

    // Phase 7-8: branch the snippet slot. Attachment matches show
    // "in {filename}: {fragment}" (filename italicised, fragment plain)
    // so the user can connect the search hit to the matching file.
    // Other matches show the message snippet as before.
    let snippet_slot: Element<'_, _> =
        if let Some((filename, attachment_snippet)) = attachment_match {
            container(
                row![
                    text(format!("in {filename}: "))
                        .size(TEXT_SM)
                        .style(text::secondary)
                        .font(font::text_italic())
                        .wrapping(text::Wrapping::None),
                    text(attachment_snippet.to_string())
                        .size(TEXT_SM)
                        .style(text::secondary)
                        .wrapping(text::Wrapping::None),
                ]
                .align_y(Alignment::Center),
            )
            .width(Length::Fill)
            ._boxed()
        } else {
            container(
                text(snippet)
                    .size(TEXT_SM)
                    .style(text::secondary)
                    .wrapping(text::Wrapping::None),
            )
            .width(Length::Fill)
            ._boxed()
        };

    let snippet_row = row![snippet_slot, indicators].align_y(Alignment::Center);

    let text_content = column![top_row, subject_row, snippet_row]
        .spacing(SPACE_XXXS)
        .width(Length::Fill);

    let avatar = sender_avatar(sender, bimi_logo, AVATAR_THREAD_CARD);

    let content = row![avatar, text_content]
        .spacing(SPACE_SM)
        .align_y(Alignment::Center);

    button(
        container(content)
            .padding(PAD_THREAD_CARD)
            .height(THREAD_CARD_HEIGHT)
            .width(Length::Fill),
    )
    .on_press(on_select(index))
    .padding(0)
    .style(
        theme::ButtonClass::ThreadCard {
            selected,
            starred: thread.is_starred,
        }
        .style(),
    )
    .width(Length::Fill)
    ._boxed()
}

pub fn message_card<'a, M: 'a>(thread: &'a Thread) -> Element<'a, M> {
    let sender = thread
        .from_name
        .as_deref()
        .or(thread.from_address.as_deref())
        .unwrap_or("(unknown)");

    let avatar = avatar_circle(sender, AVATAR_MESSAGE_CARD);
    let date_str = thread
        .last_message_at
        .and_then(|ts| local_dt(ts).map(|dt| dt.strftime("%a, %b %d, %Y, %-I:%M %p").to_string()))
        .unwrap_or_default();

    let header = row![
        avatar,
        column![
            row![
                text(sender).size(TEXT_LG).style(text::base),
                Space::new().width(Length::Fill),
                text(date_str)
                    .size(TEXT_SM)
                    .style(theme::TextClass::Tertiary.style()),
            ],
            text(thread.from_address.as_deref().unwrap_or(""))
                .size(TEXT_SM)
                .style(theme::TextClass::Tertiary.style()),
        ]
        .spacing(SPACE_XXXS)
        .width(Length::Fill),
    ]
    .spacing(SPACE_SM)
    .align_y(Alignment::Start);

    let body_text = thread
        .snippet
        .as_deref()
        .unwrap_or("(no preview available)");
    let body = container(text(body_text).size(TEXT_LG).style(text::secondary)).padding(PAD_BODY);

    container(column![header, body].spacing(SPACE_XS))
        .padding(PAD_CARD)
        .width(Length::Fill)
        .style(theme::ContainerClass::MessageCard.style())
        ._boxed()
}

#[cfg_attr(feature = "hotpath", hotpath::measure)]
#[allow(clippy::too_many_arguments)]
pub fn expanded_message_card<'a, M: Clone + 'a>(
    msg: &'a ThreadMessage,
    index: usize,
    date_display: DateDisplay,
    first_message_date: Option<i64>,
    search_highlight_terms: &'a [String],
    cached_html: Option<&'a crate::ui::html_render::CachedHtmlBody>,
    inline_images: &'a std::collections::HashMap<String, iced::widget::image::Handle>,
    on_toggle: impl Fn(usize) -> M,
    on_pop_out: impl Fn(usize) -> M,
    on_reply: impl Fn(usize) -> M,
    on_reply_all: impl Fn(usize) -> M,
    on_forward: impl Fn(usize) -> M,
    on_edit_contact: impl Fn(String) -> M + 'a,
    on_create_event: impl Fn(usize) -> M,
    on_rsvp: impl Fn(usize, service_api::RsvpResponse) -> M,
    on_link_click: impl Fn(String) -> M + 'a,
) -> Element<'a, M> {
    let sender_name = msg
        .from_name
        .as_deref()
        .or(msg.from_address.as_deref())
        .unwrap_or("(unknown)");
    let sender_email_str = msg.from_address.as_deref().unwrap_or("");

    let avatar = avatar_circle(sender_name, AVATAR_MESSAGE_CARD);
    let date_str = format_message_date(msg.date, first_message_date, date_display);

    let recipients = msg.to_addresses.as_deref().unwrap_or("");

    let pop_out_btn = button(icon::external_link().size(ICON_SM).style(text::secondary))
        .on_press(on_pop_out(index))
        .padding(PAD_ICON_BTN)
        .style(theme::ButtonClass::Ghost.style());

    let sender_email_owned = msg.from_address.clone().unwrap_or_default();
    let sender_element: Element<'a, M> = button(
        text(sender_name)
            .size(TEXT_LG)
            .font(font::text_semibold())
            .style(text::base),
    )
    .on_press(on_edit_contact(sender_email_owned))
    .padding(0)
    .style(theme::ButtonClass::BareTransparent.style())
    ._boxed();

    let collapse_btn = button(icon::chevron_up().size(ICON_SM).style(text::secondary))
        .on_press(on_toggle(index))
        .padding(PAD_ICON_BTN)
        .style(theme::ButtonClass::Ghost.style());

    let mut state_indicators = row![].spacing(SPACE_XXS).align_y(Alignment::Center);
    if msg.is_replied {
        state_indicators = state_indicators.push(
            icon::reply()
                .size(ICON_XS)
                .style(theme::TextClass::Tertiary.style())
                ._boxed(),
        );
    }
    if msg.is_forwarded {
        state_indicators = state_indicators.push(
            icon::forward()
                .size(ICON_XS)
                .style(theme::TextClass::Tertiary.style())
                ._boxed(),
        );
    }

    let avatar_rows = row![
        avatar,
        column![
            row![
                container(sender_element).align_y(Alignment::Center),
                state_indicators,
                Space::new().width(Length::Fill),
                container(
                    text(date_str)
                        .size(TEXT_SM)
                        .style(theme::TextClass::Tertiary.style()),
                )
                .align_y(Alignment::Center),
                collapse_btn,
                pop_out_btn,
            ]
            .align_y(Alignment::Center)
            .spacing(SPACE_XS),
            text(sender_email_str)
                .size(TEXT_SM)
                .style(theme::TextClass::Tertiary.style()),
        ]
        .spacing(SPACE_XXXS)
        .width(Length::Fill),
    ]
    .spacing(SPACE_SM)
    .align_y(Alignment::Start);

    let to_row = row![
        container(
            text("To")
                .size(TEXT_SM)
                .style(theme::TextClass::Tertiary.style()),
        )
        .width(AVATAR_MESSAGE_CARD + SPACE_SM)
        .padding(iced::Padding {
            top: 0.0,
            right: SPACE_XS,
            bottom: 0.0,
            left: 0.0
        })
        .align_x(Alignment::End),
        text(recipients).size(TEXT_SM).style(text::base),
    ]
    .spacing(0)
    .align_y(Alignment::Start);

    let header = column![avatar_rows, to_row].spacing(SPACE_XXS);

    let on_link = std::rc::Rc::new(on_link_click);
    let body_inner: Element<'_, M> = if msg.body_html.is_some() {
        let link_cb = std::rc::Rc::clone(&on_link);
        let rendered = if let Some(cached) = cached_html {
            crate::ui::html_render::render_cached_html(
                cached,
                msg.body_text.as_deref(),
                move |url| link_cb(url),
                inline_images,
            )
        } else if let Some(html) = msg.body_html.as_deref() {
            let link_cb2 = std::rc::Rc::clone(&on_link);
            crate::ui::html_render::render_html(
                html,
                msg.body_text.as_deref(),
                move |url| link_cb2(url),
                inline_images,
            )
        } else {
            unreachable!()
        };
        container(rendered).padding(PAD_BODY)._boxed()
    } else {
        let display = msg
            .body_text
            .as_deref()
            .or(msg.snippet.as_deref())
            .unwrap_or("(no preview available)");
        if search_highlight_terms.is_empty() {
            container(text(display).size(TEXT_LG))
                .padding(PAD_BODY)
                ._boxed()
        } else {
            container(highlighted_text_body::<M>(display, search_highlight_terms))
                .padding(PAD_BODY)
                ._boxed()
        }
    };

    let body: Element<'_, M> = container(body_inner)
        .width(Length::Fill)
        .style(theme::ContainerClass::EmailBody.style())
        ._boxed();

    let cal_btn = button(
        row![
            icon::calendar().size(ICON_SM).style(text::secondary),
            text("Event").size(TEXT_SM).style(text::secondary),
        ]
        .spacing(SPACE_XXS)
        .align_y(Alignment::Center),
    )
    .on_press(on_create_event(index))
    .padding(PAD_ICON_BTN)
    .style(theme::ButtonClass::Ghost.style());

    let rsvp_actions: Option<Element<'_, M>> = msg.has_meeting_invite.then(|| {
        let respond = |label, response| {
            let button = button(text(label).size(TEXT_SM).style(text::secondary))
                .padding(PAD_ICON_BTN)
                .style(theme::ButtonClass::Ghost.style());
            if msg.meeting_invite_uid.is_some() {
                button.on_press(on_rsvp(index, response))
            } else {
                button
            }
        };
        let controls = row![
            text("Meeting invite").size(TEXT_SM).style(text::secondary),
            respond("Accept", service_api::RsvpResponse::Accepted),
            respond("Decline", service_api::RsvpResponse::Declined),
            respond("Tentative", service_api::RsvpResponse::Tentative),
        ]
        .spacing(SPACE_XS)
        .align_y(Alignment::Center);
        if msg.meeting_invite_uid.is_some() {
            controls._boxed()
        } else {
            column![
                controls,
                text("Sync this calendar to respond")
                    .size(TEXT_SM)
                    .style(theme::TextClass::Muted.style())
            ]
            .spacing(SPACE_XXXS)
            ._boxed()
        }
    });

    let actions = row![
        reply_button(icon::reply(), "Reply", on_reply(index)),
        reply_button(icon::reply_all(), "Reply All", on_reply_all(index)),
        reply_button(icon::forward(), "Forward", on_forward(index)),
        cal_btn,
    ]
    .spacing(SPACE_XS);

    let mut card_content = column![header, body, actions].spacing(SPACE_XS);
    if let Some(rsvp_actions) = rsvp_actions {
        card_content = card_content.push(rsvp_actions);
    }

    container(card_content)
        .padding(PAD_CARD)
        .width(Length::Fill)
        .style(theme::ContainerClass::MessageCard.style())
        ._boxed()
}

#[cfg_attr(feature = "hotpath", hotpath::measure)]
pub fn collapsed_message_row<'a, M: Clone + 'a>(
    msg: &'a ThreadMessage,
    index: usize,
    on_toggle: impl Fn(usize) -> M,
) -> Element<'a, M> {
    let sender = msg
        .from_name
        .as_deref()
        .or(msg.from_address.as_deref())
        .unwrap_or("(unknown)");

    let short_date = msg
        .date
        .and_then(|ts| local_dt(ts).map(|dt| dt.strftime("%b %d").to_string()))
        .unwrap_or_default();

    let snippet = truncate_snippet(msg.snippet.as_deref(), 60);

    let mut state_indicators = row![].spacing(SPACE_XXS).align_y(Alignment::Center);
    if msg.is_replied {
        state_indicators = state_indicators.push(
            icon::reply()
                .size(ICON_XS)
                .style(theme::TextClass::Tertiary.style())
                ._boxed(),
        );
    }
    if msg.is_forwarded {
        state_indicators = state_indicators.push(
            icon::forward()
                .size(ICON_XS)
                .style(theme::TextClass::Tertiary.style())
                ._boxed(),
        );
    }

    let content = row![
        container(
            icon::chevron_right()
                .size(ICON_XS)
                .style(theme::TextClass::Tertiary.style())
        )
        .align_y(Alignment::Center),
        container(
            text(sender)
                .size(TEXT_SM)
                .font(font::text_semibold())
                .style(text::base),
        )
        .align_y(Alignment::Center),
        container(
            text("\u{00B7}")
                .size(TEXT_SM)
                .style(theme::TextClass::Tertiary.style())
        )
        .align_y(Alignment::Center),
        container(
            text(short_date)
                .size(TEXT_SM)
                .style(theme::TextClass::Tertiary.style())
        )
        .align_y(Alignment::Center),
        state_indicators,
        container(
            text("\u{00B7}")
                .size(TEXT_SM)
                .style(theme::TextClass::Tertiary.style())
        )
        .align_y(Alignment::Center),
        container(
            text(snippet)
                .size(TEXT_SM)
                .style(theme::TextClass::Tertiary.style())
                .wrapping(text::Wrapping::None),
        )
        .width(Length::Fill)
        .align_y(Alignment::Center),
    ]
    .spacing(SPACE_XS)
    .align_y(Alignment::Center);

    button(container(content).width(Length::Fill))
        .on_press(on_toggle(index))
        .padding(0)
        .style(theme::ButtonClass::CollapsedMessage.style())
        .width(Length::Fill)
        ._boxed()
}

fn format_message_date(
    timestamp: Option<i64>,
    first_message_timestamp: Option<i64>,
    display: DateDisplay,
) -> String {
    let Some(ts) = timestamp else {
        return String::new();
    };
    let Some(dt) = local_dt(ts) else {
        return String::new();
    };

    match display {
        DateDisplay::RelativeOffset => {
            let abs = dt.strftime("%b %d, %Y, %-I:%M %p").to_string();
            match first_message_timestamp.and_then(local_dt) {
                Some(first_dt) => {
                    let days = dt
                        .timestamp()
                        .duration_since(first_dt.timestamp())
                        .as_hours()
                        / 24;
                    if days == 0 {
                        abs.trim().to_string()
                    } else {
                        format!("{} (+{}d)", abs.trim(), days)
                    }
                }
                None => abs.trim().to_string(),
            }
        }
        DateDisplay::Absolute => dt
            .strftime("%b %d, %Y, %-I:%M %p")
            .to_string()
            .trim()
            .to_string(),
    }
}

fn truncate_snippet(snippet: Option<&str>, max_chars: usize) -> String {
    let s = snippet.unwrap_or("");
    if s.len() <= max_chars {
        s.to_string()
    } else {
        format!("{}...", &s[..s.floor_char_boundary(max_chars)])
    }
}
