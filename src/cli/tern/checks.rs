//! Live pending reservations and shared wait details for Overview, task
//! details, and the Timeline.

use chrono::{DateTime, TimeDelta, Utc};
use serde_json::Value;
use tern_sdk::ui::{self, Icon, Tone};

use super::{
    Filters, format_duration, items, layout, local_time_tz,
    overview::{FOLLOW_UP_CARD, WATCH_HEADING, WatchList, WatchRow},
    resources, timestamp,
};

pub(super) const REQUESTED_BECAUSE: &str = "Requested because";

pub(super) struct CheckRow<'a> {
    pub reservation: &'a str,
    source: &'a str,
    task: &'a str,
    key: &'a str,
    expires: DateTime<Utc>,
    reason: Option<&'a str>,
    wait: &'a Value,
}

fn matching_row<'a>(check: &'a Value, status: &Value, filters: &Filters) -> Option<CheckRow<'a>> {
    let row = CheckRow {
        reservation: check["reservation"].as_str()?,
        source: check["source_run"].as_str()?,
        task: check["task_id"].as_str()?,
        key: check["key"].as_str()?,
        expires: timestamp(&check["expires_at"])?,
        reason: check["reason"].as_str(),
        wait: &check["wait"],
    };
    let mut constraints = resources::Constraints::default();
    if let Some(reason) = resources::check_constraint(status, check) {
        constraints.insert(reason);
    }
    let fields = [row.task, row.key, row.source]
        .into_iter()
        .chain(row.reason)
        .chain(row.wait["reason"].as_str())
        .chain(row.wait["resource"].as_str())
        .chain(row.wait["ahead_source"].as_str())
        .chain(
            items(&row.wait["blockers"])
                .iter()
                .filter_map(Value::as_str),
        )
        .chain(constraints.iter().map(|reason| reason.label()));
    (constraints.matches(&filters.status) && filters.matches(fields)).then_some(row)
}

pub(super) fn rows<'a>(
    status: &'a Value,
    filters: &Filters,
) -> impl Iterator<Item = Option<CheckRow<'a>>> {
    items(&status["follow_ups"])
        .iter()
        .map(move |check| matching_row(check, status, filters))
}

pub(super) fn panel(
    status: &Value,
    now: DateTime<Utc>,
    filters: &Filters,
    online: bool,
) -> WatchList {
    WatchList::new(
        "Pending follow-ups",
        FOLLOW_UP_CARD,
        rows(status, filters).map(|row| row.map(|row| row.view(now, filters, online))),
    )
}

impl CheckRow<'_> {
    fn view(self, now: DateTime<Utc>, filters: &Filters, online: bool) -> ui::Col<()> {
        let watch = WatchRow::FollowUp(self.reservation);
        let mut info = ui::kv();
        if let Some(reason) = self.reason {
            info = info.item(REQUESTED_BECAUSE, reason);
        }
        ui::col()
            .key(watch.node_key())
            .gap("xs")
            .child(
                layout::toolbar()
                    .key(WATCH_HEADING)
                    .child(ui::text(format!("{} · {}", self.task, self.key)))
                    .child(ui::badge(remaining(self.expires, now)).tone(urgency(self.expires, now)))
                    .children(watch.marker(filters)),
            )
            .child(wait_details(info, self.wait, online))
            .child(links(Some(self.task), self.source, self.wait, None))
    }
}

pub(super) fn wait_details(mut info: ui::Kv<()>, wait: &Value, online: bool) -> ui::Kv<()> {
    if let Some(reason) = wait["reason"].as_str() {
        info = info.item(
            if online {
                "Current wait"
            } else {
                "Last known wait"
            },
            reason,
        );
    }
    if let Some(until) = wait_until(wait) {
        info = info.item("Waiting until", until);
    }
    info
}

pub(super) fn remaining(expires: DateTime<Utc>, now: DateTime<Utc>) -> String {
    if expires <= now {
        return "Expired".into();
    }
    format!(
        "{} left",
        format_duration((expires - now).num_seconds().max(1) as u64)
    )
}

fn urgency(expires: DateTime<Utc>, now: DateTime<Utc>) -> Tone {
    if expires - now <= TimeDelta::hours(24) {
        Tone::Warning
    } else {
        Tone::Neutral
    }
}

pub(super) fn wait_until(wait: &Value) -> Option<String> {
    timestamp(&wait["until"]).map(local_time_tz)
}

pub(super) fn reservation<'a>(status: &'a Value, id: &str) -> Option<&'a Value> {
    items(&status["follow_ups"])
        .iter()
        .find(|check| check["reservation"].as_str() == Some(id))
}

pub(super) fn matching_source<'a>(
    status: &'a Value,
    filters: &Filters,
    id: &str,
) -> Option<&'a str> {
    matching_row(reservation(status, id)?, status, filters).map(|check| check.source)
}

/// A live row can race the SQLite history refresh. Only an exact current
/// reservation can supply its wait, even when a new check reuses its key.
pub(super) fn live_wait<'a>(status: &'a Value, id: Option<&str>) -> &'a Value {
    id.and_then(|id| reservation(status, id))
        .map_or(&Value::Null, |check| &check["wait"])
}

pub(super) fn links(
    task: Option<&str>,
    source: &str,
    wait: &Value,
    selected: Option<&str>,
) -> ui::Row<()> {
    let prefix = if selected.is_some() { "jump" } else { "watch" };
    let mut row = layout::toolbar();
    if let Some(task) = task {
        row = row.child(
            ui::button("Open task")
                .key(format!("{prefix}-task-{task}"))
                .icon(Icon::ListChecks)
                .title(task)
                .on_click(()),
        );
    }
    run_links(row, prefix, source, wait, selected)
}

pub(super) fn jump_links(source: &str, wait: &Value) -> ui::Row<()> {
    run_links(layout::toolbar(), "jump", source, wait, None)
}

fn run_links(
    mut row: ui::Row<()>,
    prefix: &str,
    source: &str,
    wait: &Value,
    selected: Option<&str>,
) -> ui::Row<()> {
    let remains = |id: &str| Some(id) != selected;
    let blockers = items(&wait["blockers"]);
    let blocks = |id| blockers.iter().any(|value| value.as_str() == Some(id));
    let run = |label: &str, id: &str| {
        ui::button(label)
            .key(format!("{prefix}-run-{id}"))
            .icon(Icon::Link)
            .title(id)
            .on_click(())
    };
    if remains(source) {
        row = row.child(run(
            if blocks(source) {
                "Open blocking source run"
            } else {
                "Open source run"
            },
            source,
        ));
    }
    for (index, id) in blockers
        .iter()
        .filter_map(Value::as_str)
        .filter(|id| *id != source && remains(id))
        .enumerate()
    {
        let label = if blockers.len() > 1 {
            format!("Open blocking run {}", index + 1)
        } else {
            "Open blocking run".into()
        };
        row = row.child(run(&label, id));
    }
    if let Some(id) = wait["ahead_source"]
        .as_str()
        .filter(|id| *id != source && remains(id) && !blocks(id))
    {
        row = row.child(run("Open earlier check's source run", id));
    }
    row
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tern_sdk::View;

    #[test]
    fn overview_distinguishes_the_request_from_its_wait_and_links_the_blocker() {
        let now = DateTime::UNIX_EPOCH;
        let status = json!({"follow_ups": [{
            "task_id": "read.daily", "key": "ci", "source_run": "requested", "reservation": "saved",
            "expires_at": now + TimeDelta::hours(2), "reason": "Confirm release",
            "wait": {"kind":"task_lock", "reason":"Another run holds the task lock", "blockers":["blocking"]}
        }]});
        let mut filters = Filters::default();
        filters.set_text("blocking");
        let view = View::new().main(panel(&status, now, &filters, true).card.unwrap());
        let cached = View::new()
            .main(panel(&status, now, &filters, false).card.unwrap())
            .plain(120);
        assert!(cached.contains("Last known wait") && !cached.contains("Current wait"));
        filters.set_text("unrelated");
        assert!(panel(&status, now, &filters, true).card.is_none());
        let display = view.plain(120);
        assert!(
            display.contains("Confirm release")
                && display.contains("Another run holds the task lock")
                && display.contains("2h left"),
            "{display}"
        );
        let controls = view.regions()[0].unwrap().to_json().to_string();
        for key in [
            "watch-run-requested",
            "watch-run-blocking",
            "watch-task-read.daily",
        ] {
            assert!(controls.contains(key), "{controls}");
        }
    }
}
