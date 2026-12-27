use super::{
    EMPTY, Filters, calendar_time, layout, local_time, local_time_tz,
    overview::{UNCHECKED_CARD, WATCH_HEADING, WatchList, WatchRow},
    relative, time_cell,
};
use crate::{ipc::FreshnessInputs, paths::Paths, store::freshness::Freshness};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Map, Value};
use std::path::Path;
use tern_sdk::ui::{self, StatItem, TextCell, Tone};

/// Borrowed only while loading the page that requested this status.
#[derive(Clone, Copy)]
pub(super) struct Reported<'a> {
    inputs: &'a Map<String, Value>,
    values: &'a Map<String, Value>,
    errors: &'a Map<String, Value>,
}

impl<'a> Reported<'a> {
    pub(super) fn from_status(paths: &Paths, status: &'a Value) -> Option<Self> {
        if Path::new(status["config"].as_str()?) != paths.config
            || Path::new(status["state_dir"].as_str()?) != paths.state_dir
            || !status.get("config_error")?.is_null()
        {
            return None;
        }
        Some(Self {
            inputs: status["freshness_inputs"].as_object()?,
            values: status["freshness"].as_object()?,
            errors: status["task_config_errors"].as_object()?,
        })
    }

    pub(super) fn get(self, id: &str, local: &FreshnessInputs) -> Option<Freshness> {
        if self.errors.contains_key(id)
            || FreshnessInputs::deserialize(self.inputs.get(id)?).ok()? != *local
        {
            return None;
        }
        Freshness::deserialize(self.values.get(id)?).ok()
    }
}

fn state(data: &Freshness, now: DateTime<Utc>) -> Option<&'static str> {
    if data.overdue_at.is_some_and(|due| now >= due) {
        Some("Overdue")
    } else if data.unfulfilled {
        Some("Unfulfilled")
    } else {
        None
    }
}

pub(crate) fn label(data: &Freshness, now: DateTime<Utc>) -> String {
    let age = data
        .last_checked_at
        .map_or_else(|| "Never checked".to_owned(), |at| relative(at, now));
    match state(data, now) {
        Some(state) => format!("{state} · {age}"),
        None => age,
    }
}

pub(super) fn checked_cell(
    data: Option<&Freshness>,
    now: DateTime<Utc>,
    compact: bool,
) -> TextCell {
    let Some(data) = data else {
        return TextCell::new(EMPTY);
    };
    let label = label(data, now);
    let mut cell = if let Some(at) = data.last_checked_at {
        let text = if compact {
            label
        } else {
            format!("{} · {label}", calendar_time(at, now))
        };
        TextCell::new(text).title(local_time_tz(at))
    } else {
        TextCell::new(label)
    };
    if state(data, now).is_some() {
        cell = cell.dot(Tone::Warning);
    }
    cell
}

pub(super) fn reasons_cell(data: Option<&Freshness>) -> TextCell {
    let Some((first, more)) = data.and_then(|data| data.not_checked.split_first()) else {
        return TextCell::new(EMPTY);
    };
    if more.is_empty() {
        return TextCell::new(first.explanation()).title(first.explanation());
    }
    let reasons = std::iter::once(first)
        .chain(more)
        .map(|issue| issue.explanation())
        .collect::<Vec<_>>()
        .join(" · ");
    TextCell::new(format!("{} +{}", first.explanation(), more.len())).title(reasons)
}

pub(super) fn time(at: Option<DateTime<Utc>>, now: DateTime<Utc>, compact: bool) -> TextCell {
    match at {
        Some(at) if compact => TextCell::new(calendar_time(at, now)).title(format!(
            "{} · {}",
            local_time_tz(at),
            relative(at, now)
        )),
        Some(at) => time_cell(at, now),
        None => TextCell::new(EMPTY),
    }
}

fn full_time(at: Option<DateTime<Utc>>, now: DateTime<Utc>) -> String {
    at.map_or_else(
        || EMPTY.to_owned(),
        |at| format!("{} · {}", local_time_tz(at), relative(at, now)),
    )
}

pub(crate) fn lines(value: &Value, now: DateTime<Utc>) -> Vec<(String, String)> {
    let Ok(data) = Freshness::deserialize(value) else {
        return Vec::new();
    };
    [
        ("Freshness".to_owned(), label(&data, now)),
        (
            "Last scheduled due".to_owned(),
            full_time(data.last_due_at, now),
        ),
        (
            "Last successful check".to_owned(),
            full_time(data.last_checked_at, now),
        ),
        (
            "Last omp launch".to_owned(),
            full_time(data.last_omp_at, now),
        ),
        (
            "Last success".to_owned(),
            full_time(data.last_success_at, now),
        ),
    ]
    .into_iter()
    .chain(
        data.not_checked
            .iter()
            .map(|issue| ("Not checked".to_owned(), issue.explanation().to_owned())),
    )
    .collect()
}

pub(super) fn details(value: &Value, error: Option<&str>, now: DateTime<Utc>) -> ui::Col<()> {
    let body = ui::col().gap("sm");
    if let Some(error) = error {
        return body.child(ui::text(format!("Freshness unavailable: {error}")).tone(Tone::Warning));
    }
    let Ok(data) = Freshness::deserialize(value) else {
        return body;
    };
    let stat = |name, at: Option<DateTime<Utc>>, title: &str| match at {
        Some(at) => StatItem::new(name, relative(at, now))
            .sub(local_time(at))
            .title(format!("{title} · {}", local_time_tz(at))),
        None => StatItem::new(name, EMPTY).title(title),
    };
    let mut checked = match data.last_checked_at {
        Some(at) => StatItem::new("Last successful check", label(&data, now)).sub(local_time(at)),
        None => {
            let mut item = StatItem::new(
                "Last successful check",
                state(&data, now).unwrap_or("Never checked"),
            );
            if let Some(at) = data.unchecked_since {
                item = item.sub(format!("Never · first due {}", relative(at, now)));
            }
            item
        }
    }
    .title("Completed full check with success or no changes, including checks without omp");
    if state(&data, now).is_some() {
        checked = checked.tone(Tone::Warning);
    }
    let mut body = body.child(ui::stats([
        stat(
            "Last scheduled due",
            data.last_due_at,
            "Most recent regular or rescheduled occurrence",
        ),
        checked,
        stat(
            "Last omp launch",
            data.last_omp_at,
            "Most recent confirmed omp startup or resumed activity",
        ),
        stat(
            "Last success",
            data.last_success_at,
            "Most recent success report, including follow-up checks",
        ),
    ]));
    if !data.not_checked.is_empty() {
        let mut reasons = ui::kv();
        for issue in &data.not_checked {
            reasons = reasons.item("Not checked", issue.explanation());
        }
        body = body.child(reasons);
    }
    body
}

fn needs_check(value: &Value) -> bool {
    value["overdue"] == true || value["unfulfilled"] == true
}

fn matching_task(
    value: &Value,
    now: DateTime<Utc>,
    filters: &Filters,
    id: &str,
) -> Option<Freshness> {
    if !filters.status.is_empty() {
        return None;
    }
    let data = Freshness::deserialize(value).ok()?;
    let fields = [id, state(&data, now)?]
        .into_iter()
        .chain(data.not_checked.iter().map(|issue| issue.explanation()));
    filters.matches(fields).then_some(data)
}

pub(super) fn matches_task(
    status: &Value,
    now: DateTime<Utc>,
    filters: &Filters,
    id: &str,
) -> bool {
    let value = &status["freshness"][id];
    needs_check(value) && matching_task(value, now, filters, id).is_some()
}

pub(super) fn rows<'a>(
    status: &'a Value,
    now: DateTime<Utc>,
    filters: &'a Filters,
) -> impl Iterator<Item = Option<(&'a str, Freshness)>> {
    status["freshness"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, value)| needs_check(value))
        .map(move |(id, value)| {
            matching_task(value, now, filters, id).map(|data| (id.as_str(), data))
        })
}

pub(super) fn panel(status: &Value, now: DateTime<Utc>, filters: &Filters) -> WatchList {
    let rows = rows(status, now, filters).map(|item| {
        let (id, data) = item?;
        let watch = WatchRow::Unchecked(id);
        let detail = match (data.last_checked_at, data.unchecked_since) {
            (None, Some(since)) => {
                format!("{} · first due {}", label(&data, now), relative(since, now))
            }
            _ => label(&data, now),
        };
        let row = layout::toolbar()
            .key(WATCH_HEADING)
            .child(
                ui::button(id)
                    .key(format!("watch-task-{id}"))
                    .title(format!("Open task {id}"))
                    .on_click(()),
            )
            .child(ui::badge(detail).tone(Tone::Warning))
            .children(watch.marker(filters));
        let mut entry = ui::col().key(watch.node_key()).gap("xs").child(row);
        if let Some(issue) = data.not_checked.first() {
            entry = entry.child(ui::text(issue.explanation()).tone(Tone::Muted));
        }
        Some(entry)
    });
    WatchList::new("Tasks needing a check", UNCHECKED_CARD, rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{model::RunStatus, store::freshness::NotChecked};
    use chrono::TimeDelta;
    use serde_json::json;
    use tern_sdk::View;

    #[test]
    fn overview_links_the_missed_task_but_not_a_future_never_checked_task() {
        let now = "2026-12-01T12:00:00Z".parse::<DateTime<Utc>>().unwrap();
        let status = json!({"freshness": {
            "future": Freshness::default(),
            "one-off": Freshness {
                unfulfilled: true,
                last_due_at: Some(now - TimeDelta::hours(3)),
                unchecked_since: Some(now - TimeDelta::hours(3)),
                not_checked: vec![NotChecked { run_id: "missed".into(), status: RunStatus::Missed, reason: Some("Scheduler slept".into()) }],
                ..Freshness::default()
            }
        }});
        let mut filters = Filters::default();
        filters.set_text("slept");
        let view = View::new().main(panel(&status, now, &filters).card.unwrap());
        filters.set_text("future");
        assert!(panel(&status, now, &filters).card.is_none());
        let plain = view.plain(120);
        assert!(
            plain.contains("one-off")
                && plain.contains("Never checked")
                && plain.contains("Scheduler slept"),
            "{plain}"
        );
        assert!(!plain.contains("future"), "{plain}");
        let nodes = view.regions()[0].unwrap().to_json().to_string();
        assert!(nodes.contains("watch-task-one-off"));
    }
}
