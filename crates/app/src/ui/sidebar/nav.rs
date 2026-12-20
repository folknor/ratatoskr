use iced::Element;
use iced::advanced::Widget as _;
use iced::widget::{column, mouse_area};

use crate::ui::layout::*;
use crate::ui::widgets;
use rtsk::db::queries_extra::navigation::{FolderKind, NavigationFolder};
use types::SidebarSelection;

use super::search_here::build_search_here_folder_prefix;
use super::{Sidebar, SidebarMessage, universal_folder_selection};

// ── Nav items ───────────────────────────────────────────

pub(super) fn nav_items(sidebar: &Sidebar) -> Element<'_, SidebarMessage> {
    let folders = sidebar
        .nav_state
        .as_ref()
        .map(|ns| &ns.folders[..])
        .unwrap_or(&[]);

    let universal: Vec<&NavigationFolder> = folders
        .iter()
        .filter(|f| matches!(f.folder_kind, FolderKind::Universal))
        .filter(|f| {
            // All Mail is the per-account "literally everything" view -
            // doesn't aggregate meaningfully, so single-account only.
            // Inbox, Spam, Archive all stay visible in both scopes.
            if sidebar.is_all_accounts() {
                f.id.as_str() != "all-mail"
            } else {
                true
            }
        })
        .collect();

    // User-created folders for the scoped account sit directly below
    // Inbox in the universal section, per glossary - all folders, system
    // or user, are containers and share one section. `Option::take()` on
    // the first INBOX iteration drains them in once.
    let mut account_folder_rows = Some(super::folders::render_account_folders(sidebar));

    let mut col = column![].spacing(SPACE_XXS);
    for f in &universal {
        let sel = universal_folder_selection(&f.id);
        let is_active = sidebar_nav_selection_is_active(sidebar, &sel);
        let nav_btn = widgets::nav_button(
            None,
            &f.name,
            is_active,
            widgets::NavSize::Compact,
            f.universal_unread_count().map(widgets::NavBadge::Universal),
            SidebarMessage::Select(sel),
        );
        let query_prefix = build_search_here_folder_prefix(&f.name, sidebar);
        col = col.push(
            mouse_area(nav_btn)
                .on_right_press(SidebarMessage::SearchHere(query_prefix))
                ._boxed(),
        );

        if f.id == "INBOX"
            && let Some(rows) = account_folder_rows.take()
        {
            for row_el in rows {
                col = col.push(row_el);
            }
        }
    }
    col._boxed()
}

pub(super) fn sidebar_nav_selection_is_active(
    sidebar: &Sidebar,
    selection: &SidebarSelection,
) -> bool {
    sidebar.active_pinned_search.is_none() && sidebar.selection == *selection
}
