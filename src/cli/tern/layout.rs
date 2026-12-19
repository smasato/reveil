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

/// Tern uses the slot name as the direct child's key. Keep the action below it.
pub(super) fn card_link(label: &str, key: &str) -> ui::Row<()> {
    toolbar().child(
        ui::button(label)
            .key(key)
            .icon(Icon::ArrowRight)
            .on_click(()),
    )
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

pub(super) fn repo_label(path: &str) -> &str {
    std::path::Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(path)
}

pub(super) fn reset_filters() -> ui::Button<()> {
    ui::button("Reset")
        .key("reset-filters")
        .title("Clear search and filters")
        .on_click(())
}

pub(super) fn chip(key: &str, label: &str) -> ui::Button<()> {
    ui::button(format!("{label} ×"))
        .key(key)
        .title(format!("Remove {label} filter"))
        .aria(format!("Remove {label} filter"))
        .on_click(())
}

/// Tern addresses a stats strip, not the individual figures inside it.
pub(super) fn summary(
    items: impl IntoIterator<Item = (ui::StatItem, &'static str)>,
) -> ui::Row<()> {
    let mut row = toolbar()
        .key("summary")
        .role("summary-strip")
        .align("start");
    for (item, key) in items {
        row = row.child(if key.is_empty() {
            ui::stats([item])
        } else {
            let label = item.label.plain();
            let value = item.value.plain();
            let name = format!("Show {label} ({value})");
            ui::stats([item])
                .key(key)
                .role("summary-link")
                .aria(&name)
                .title(name)
                .on_click(())
        });
    }
    row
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

#[cfg(test)]
mod tests {
    use super::*;
    use tern_sdk::reconcile::Doc;

    #[test]
    fn summary_links_name_their_metric_and_count() {
        let row = summary([
            (ui::StatItem::new("Enabled", "4"), "enabled"),
            (
                ui::StatItem::new("Rescheduled", ui::Text::Spans(vec![ui::Span::new("2")])),
                "rescheduled",
            ),
        ]);
        let doc = Doc::from_view(ui::View::new().main(row)).unwrap();
        let tiles = doc.regions()[0].as_ref().unwrap().children();
        assert_eq!(tiles.len(), 2);
        for (tile, name) in tiles
            .iter()
            .zip(["Show Enabled (4)", "Show Rescheduled (2)"])
        {
            let props = tile.props();
            assert_eq!(props["aria"], name);
            assert_eq!(props["title"], name);
            assert_eq!(props["role"], "summary-link");
            assert_eq!(props["actions"]["click"], "click");
        }
    }

    #[test]
    fn summary_tiles_without_a_key_are_not_links() {
        let row = summary([(ui::StatItem::new("Disabled", "0"), "")]);
        let doc = Doc::from_view(ui::View::new().main(row)).unwrap();
        let props = doc.regions()[0].as_ref().unwrap().children()[0].props();
        assert!(!props.contains_key("role"));
        assert!(!props.contains_key("actions"));
    }
}
