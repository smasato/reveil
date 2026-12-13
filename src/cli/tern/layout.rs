//! Shared layout for the interactive dashboard. Keep controls on the page so
//! search focus and keyboard navigation do not depend on the content above it.
use tern_sdk::ui::{self, Icon};

pub(super) const NEXT_RUN: &str = "Next run";

pub(super) fn screen(header: ui::Col<()>, page: ui::Col<()>) -> ui::View {
    let body = page.key("body").role("dashboard-body").grow(1.).shrink(1.);
    ui::View::new().main(header.child(body))
}

pub(super) fn toolbar() -> ui::Row<()> {
    ui::row().gap("sm").wrap(true).align("center")
}

/// A menu of the two-digit numbers below `count`.
pub(super) fn clock(
    key: &str,
    placeholder: &str,
    value: Option<u32>,
    count: u32,
) -> ui::Select<()> {
    let select = ui::select()
        .key(key)
        .placeholder(placeholder)
        .aria(placeholder)
        .options(
            (0..count)
                .map(|number| ui::SelectOption::from(format!("{number:02}")))
                .collect::<Vec<_>>(),
        );
    match value {
        Some(value) => select.value(format!("{value:02}")),
        None => select,
    }
}

/// Keep the view switch aligned with the content in both full and split pages.
pub(super) fn modes(
    key: &str,
    label: &str,
    active: &str,
    choices: impl IntoIterator<Item = (&'static str, &'static str)>,
) -> ui::Row<()> {
    toolbar()
        .key("views")
        .child(segments(key, active, choices).aria(label))
}

pub(super) fn segments<I: Into<String>, L: Into<ui::Text>>(
    key: &str,
    active: &str,
    choices: impl IntoIterator<Item = (I, L)>,
) -> ui::Tabs<()> {
    let mut tabs = ui::tabs().key(key).variant("segmented").active(active);
    for (id, label) in choices {
        tabs = tabs.tab(id, label);
    }
    tabs
}

pub(super) fn card(title: &str, icon: Icon) -> ui::Card<()> {
    ui::card().head(title).icon(icon)
}

pub(super) fn empty(title: &str, icon: Icon, hint: &str) -> ui::Empty<()> {
    let state = ui::empty(title).icon(icon).variant("inline");
    if hint.is_empty() {
        state
    } else {
        state.text(hint)
    }
}

pub(super) fn no_matches(title: &str) -> ui::Empty<()> {
    empty(
        title,
        Icon::Search,
        "Try another search or change the filters.",
    )
}

/// A summary always describes the source, not just the matching rows.
pub(super) fn list(page: ui::Col<()>, summary: ui::Stats<()>, filters: ui::Row<()>) -> ui::Col<()> {
    page.child(summary).child(filters)
}

pub(super) fn results(
    page: ui::Col<()>,
    table: ui::Table<()>,
    shown: usize,
    total: usize,
    empty_title: &str,
    no_match: &str,
    icon: Icon,
) -> ui::Col<()> {
    if shown > 0 {
        page.child(table)
    } else if total > 0 {
        page.child(no_matches(no_match).frame(true))
    } else {
        page.child(empty(empty_title, icon, "").frame(true))
    }
}
