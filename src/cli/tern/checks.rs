//! Live pending reservations on Overview; the Timeline uses the same wait
//! details and navigation alongside its durable history.

use chrono::{DateTime, TimeDelta, Utc};
use serde_json::Value;
use tern_sdk::ui::{self, Icon, Tone};

use super::{
    Filters, format_duration, items, local_time_tz, overview::WatchList, resources, timestamp,
};

pub(super) fn panel(
    status: &Value,
    now: DateTime<Utc>,
    filters: &Filters,
    online: bool,
) -> WatchList {
    let rows = items(&status["follow_ups"]).iter().map(|check| {
        let wait = &check["wait"];
        let mut constraints = resources::Constraints::default();
        if let Some(reason) = resources::check_constraint(status, check) {
            constraints.insert(reason);
        }
        let fields = ["task_id", "key", "source_run", "reason"]
            .into_iter()
            .filter_map(|key| check[key].as_str())
            .chain(wait["reason"].as_str())
            .chain(wait["resource"].as_str())
            .chain(items(&wait["blockers"]).iter().filter_map(Value::as_str))
            .chain(constraints.iter().map(|reason| reason.label()));
        if constraints.matches(&filters.status) && filters.matches(fields) {
            row(check, now, online)
        } else {
            None
        }
    });
    WatchList::new("Pending follow-ups", "pending-follow-ups", rows)
}

fn row(check: &Value, now: DateTime<Utc>, online: bool) -> Option<ui::Col<()>> {
    let task = check["task_id"].as_str()?;
    let key = check["key"].as_str()?;
    let source = check["source_run"].as_str()?;
    let reservation = check["reservation"].as_str()?;
    let expires = timestamp(&check["expires_at"])?;
    let wait = &check["wait"];
    let mut info = ui::kv();
    if let Some(reason) = check["reason"].as_str() {
        info = info.item("Requested because", reason);
    }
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
        info = info.item("Until", until);
    }
    Some(
        ui::col()
            .key(format!("check-{reservation}"))
            .gap("xs")
            .child(
                ui::row()
                    .gap("sm")
                    .wrap(true)
                    .child(ui::text(format!("{task} · {key}")))
                    .child(ui::badge(remaining(expires, now)).tone(urgency(expires, now))),
            )
            .child(info)
            .child(links(Some(task), source, wait, None)),
    )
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

/// A live row can race the SQLite history refresh. Only an exact current
/// reservation can supply its wait, even when a new check reuses its key.
pub(super) fn live_wait<'a>(status: &'a Value, reservation: Option<&str>) -> &'a Value {
    reservation
        .and_then(|reservation| {
            items(&status["follow_ups"])
                .iter()
                .find(|check| check["reservation"].as_str() == Some(reservation))
        })
        .map_or(&Value::Null, |check| &check["wait"])
}

pub(super) fn links(
    task: Option<&str>,
    source: &str,
    wait: &Value,
    selected: Option<&str>,
) -> ui::Row<()> {
    let prefix = if selected.is_some() { "jump" } else { "watch" };
    let mut row = ui::row().gap("sm").wrap(true);
    if let Some(task) = task {
        row = row.child(
            ui::button("Open task")
                .key(format!("{prefix}-task-{task}"))
                .icon(Icon::ListChecks)
                .title(task)
                .on_click(()),
        );
    }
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
