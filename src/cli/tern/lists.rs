use super::{
    EMPTY, Filters, field, items, needs_action, relative, run_tone, scalar_text, short_time,
    status_label, time_cell, timestamp,
};
use crate::model::RunStatus;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use tern_sdk::View;
use tern_sdk::ui::{self, Column, SelectOption, StatItem, TableRow, TextCell, Tone};

// Runs of the same task share a prefix. Keep the full ID if suffixes collide.
struct RunIds<'a>(HashMap<&'a str, &'a str>);

impl<'a> RunIds<'a> {
    fn suffix(id: &str) -> &str {
        id.get(id.len().saturating_sub(8)..).unwrap_or(id)
    }

    fn new(ids: impl Iterator<Item = &'a str>) -> Self {
        let mut seen = HashMap::new();
        for id in ids {
            let entry = seen.entry(Self::suffix(id)).or_insert(id);
            if *entry != id {
                *entry = "";
            }
        }
        Self(seen)
    }

    fn label(&self, id: &str) -> String {
        let suffix = Self::suffix(id);
        if id != suffix && self.0.get(suffix) == Some(&id) {
            format!("…{suffix}")
        } else {
            id.to_owned()
        }
    }

    fn cell(&self, id: &str) -> TextCell {
        TextCell::new(self.label(id)).title(id)
    }
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}

pub(super) fn visible_runs<'a>(
    runs: &'a [Value],
    f: &'a Filters,
) -> impl Iterator<Item = &'a Value> + Clone {
    runs.iter().filter(move |run| {
        let status = text(run, "status");
        let eligible = match f.status.as_str() {
            "" => true,
            "needs_action" => needs_action(run),
            state => state == status,
        };
        eligible
            && (f.matches(
                ["task_id", "id", "branch", "repo", "summary", "status"].map(|k| text(run, k)),
            ) || (status.contains('_') && f.matches([status_label(status).as_str()])))
    })
}

pub(super) fn run_table<'a>(
    runs: impl Iterator<Item = &'a Value> + Clone,
    empty: &str,
    active: bool,
    now: DateTime<Utc>,
) -> ui::Table<()> {
    let ids = RunIds::new(runs.clone().map(|r| text(r, "id")));
    let rows = runs.map(|run| {
        let status = text(run, "status");
        let started = timestamp(&run["started_at"]);
        // Resuming resets started_at, so measure only the current segment.
        let end = timestamp(&run["finished_at"])
            .or_else(|| matches!(status, "working" | "starting").then_some(now));
        let duration = started
            .zip(end)
            .and_then(|(from, to)| (to - from).to_std().ok())
            .map(|d| {
                humantime::format_duration(std::time::Duration::from_secs(d.as_secs())).to_string()
            })
            .unwrap_or_else(|| EMPTY.into());
        let id = text(run, "id");
        let date = |at: Option<DateTime<Utc>>| {
            at.map_or_else(|| TextCell::new(EMPTY), |t| time_cell(t, now))
        };
        TableRow::new(id)
            .cell("id", ids.cell(id))
            .cell("task", field(run, "task_id"))
            .cell(
                "status",
                TextCell::new(status_label(status)).dot(run_tone(status)),
            )
            .cell("started", date(started))
            .cell("duration", duration)
            .cell("branch", field(run, "branch"))
            .cell("scheduled", date(timestamp(&run["scheduled_at"])))
            .cell("deadline", date(timestamp(&run["deadline"])))
    });
    ui::table()
        .col(Column::new("task", "Task").priority(8.).grow(1.))
        .col(Column::new("status", "Status").priority(7.))
        .col(Column::new("started", "Started").priority(if active { 5. } else { 6. }))
        .col(Column::new("duration", "Duration").priority(if active { 6. } else { 5. }))
        .col(Column::new("id", "Run ID").priority(4.).mono(true))
        .col(Column::new("branch", "Branch").priority(3.))
        .col(Column::new("scheduled", "Scheduled").priority(2.))
        .col(Column::new("deadline", "Deadline").priority(1.))
        .empty(empty)
        .rows(rows.collect::<Vec<_>>())
}

fn filtered_runs(
    page: ui::Col<()>,
    runs: &[Value],
    f: &Filters,
    active: bool,
    now: DateTime<Utc>,
) -> ui::Col<()> {
    let visible = visible_runs(runs, f);
    let mut statuses: BTreeSet<_> = runs.iter().map(|r| text(r, "status")).collect();
    if !f.status.is_empty() && f.status != "needs_action" {
        statuses.insert(&f.status);
    }
    let options = [
        SelectOption::new("", "All statuses"),
        SelectOption::new("needs_action", "Needs action"),
    ]
    .into_iter()
    .chain(
        statuses
            .into_iter()
            .map(|s| SelectOption::new(s, status_label(s))),
    )
    .collect::<Vec<_>>();
    let bar = f
        .bar(
            "Search tasks, run IDs, branches, repos, results",
            visible.clone().count(),
            runs.len(),
        )
        .child(ui::select().key("status").value(&f.status).options(options));
    let empty = if !runs.is_empty() {
        "No matching runs"
    } else if active {
        "No tracked runs"
    } else {
        "No runs recorded"
    };
    page.child(bar).child(
        run_table(visible, empty, active, now)
            .key("runs")
            .selectable(true)
            .selected(&f.selected),
    )
}

pub(super) fn history(
    page: ui::Col<()>,
    runs: &[Value],
    f: &Filters,
    task: Option<&str>,
    limit: usize,
    now: DateTime<Utc>,
) -> View {
    let mut success = 0;
    let mut failed = 0;
    let mut attention = 0;
    for run in runs {
        match text(run, "status") {
            "success" | "no_changes" => success += 1,
            "failed" | "timed_out" => failed += 1,
            "attention" => attention += 1,
            _ => (),
        }
    }
    let mut scope = format!("Latest {limit} run{}", crate::cli::plural(limit));
    if let Some(task) = task {
        scope.push_str(" · ");
        scope.push_str(task);
    }
    let page = page.child(ui::stats([
        StatItem::new("Loaded", runs.len().to_string()).sub(scope),
        StatItem::new("Success", success.to_string())
            .sub("Includes no changes")
            .tone(Tone::Success),
        StatItem::new("Failed", failed.to_string())
            .sub("Includes timeouts")
            .tone(if failed > 0 {
                Tone::Error
            } else {
                Tone::Neutral
            }),
        StatItem::new("Attention", attention.to_string()).tone(if attention > 0 {
            Tone::Warning
        } else {
            Tone::Neutral
        }),
    ]));
    View::new().main(filtered_runs(page, runs, f, false, now))
}

pub(super) fn runs(
    page: ui::Col<()>,
    value: &Value,
    filters: Option<&Filters>,
    now: DateTime<Utc>,
) -> View {
    let runs = items(&value["runs"]);
    let mut blocked = BTreeSet::new();
    let mut working = 0;
    let mut queued = 0;
    for run in runs {
        let status = RunStatus::deserialize(&run["status"]).ok();
        working += usize::from(status == Some(RunStatus::Working));
        queued += usize::from(status == Some(RunStatus::Queued));
        if run["awaiting_stop"] == true
            || (run["released"] != true && status.is_some_and(RunStatus::blocks_task))
        {
            blocked.insert(text(run, "task_id"));
        }
    }
    let stats = ui::stats([
        StatItem::new(
            "Occupied slots",
            format!("{} / {}", value["occupied_slots"], value["max_concurrent"]),
        ),
        StatItem::new("Working", working.to_string()),
        StatItem::new("Queued", queued.to_string()),
        StatItem::new("Blocked tasks", blocked.len().to_string()).sub("Includes active and queued"),
    ]);
    let paused = !value["dispatch_suspended"].is_null() || !value["config_error"].is_null();
    let mut badges = ui::row()
        .wrap(true)
        .child(ui::badge(format!("Daemon · PID {}", value["pid"])).tone(Tone::Success))
        .child(if paused {
            ui::badge("Dispatch paused").tone(Tone::Warning)
        } else {
            ui::badge("Dispatch enabled").tone(Tone::Success)
        });
    if value["backend_uncertain"] == true {
        badges = badges.child(ui::badge("Backend uncertain").tone(Tone::Warning));
    }
    let mut page = page.child(stats).child(badges);
    for (label, reason) in [
        ("Config error", &value["config_error"]),
        ("Dispatch suspended", &value["dispatch_suspended"]),
        ("Usage error", &value["usage"]["error"]),
    ] {
        if let Some(message) = reason.as_str() {
            page = page.child(ui::text(format!("{label}: {message}")).tone(Tone::Error));
        }
    }
    page = match filters {
        Some(f) => filtered_runs(page, runs, f, true, now),
        None => page.child(run_table(runs.iter(), "No tracked runs", true, now)),
    };
    let mut details = ui::kv()
        .item("Config", field(value, "config"))
        .item("State", field(value, "state_dir"));
    if !value["usage"].is_null() {
        details = details.item("Usage", field(value, "usage"));
    }
    for entry in items(&value["overrides"]) {
        details = details.item("Override", scalar_text(entry));
    }
    View::new().main(
        page.child(
            ui::card()
                .head("Scheduler details")
                .collapsible(true)
                .collapsed(true)
                .child(details),
        ),
    )
}

pub(super) fn visible_locks<'a>(
    locks: &'a [Value],
    f: &'a Filters,
) -> impl Iterator<Item = &'a Value> {
    locks.iter().filter(move |lock| {
        let id = text(lock, "run_id");
        (f.status.is_empty() || id == f.status) && f.matches([text(lock, "name"), id])
    })
}

pub(super) fn locks(page: ui::Col<()>, locks: &[Value], f: &Filters, now: DateTime<Utc>) -> View {
    let mut holders: BTreeSet<_> = locks.iter().map(|lock| text(lock, "run_id")).collect();
    let oldest = locks
        .iter()
        .filter_map(|lock| timestamp(&lock["acquired_at"]))
        .min();
    let stats = ui::stats([
        StatItem::new("Held locks", locks.len().to_string()),
        StatItem::new("Holders", holders.len().to_string()),
        match oldest {
            Some(at) => StatItem::new("Oldest lock", short_time(at)).sub(relative(at, now)),
            None => StatItem::new("Oldest lock", EMPTY),
        },
    ]);
    if !f.status.is_empty() {
        holders.insert(&f.status);
    }
    let ids = RunIds::new(holders.iter().copied());
    let options = std::iter::once(SelectOption::new("", "All holders"))
        .chain(
            holders
                .into_iter()
                .map(|id| SelectOption::new(id, ids.label(id))),
        )
        .collect::<Vec<_>>();
    let rows = visible_locks(locks, f)
        .map(|lock| {
            let at = timestamp(&lock["acquired_at"]);
            let name = text(lock, "name");
            TableRow::new(name)
                .cell("name", name)
                .cell("run", ids.cell(text(lock, "run_id")))
                .cell(
                    "at",
                    at.map_or_else(|| TextCell::new(EMPTY), |t| time_cell(t, now)),
                )
        })
        .collect::<Vec<_>>();
    let bar = f
        .bar("Search locks, run IDs", rows.len(), locks.len())
        .child(ui::select().key("status").value(&f.status).options(options));
    View::new().main(
        page.child(stats).child(bar).child(
            ui::table()
                .key("locks")
                .selectable(true)
                .selected(&f.selected)
                .col(Column::new("name", "Lock").priority(3.).grow(1.))
                .col(Column::new("run", "Run ID").priority(2.).mono(true))
                .col(Column::new("at", "Acquired").priority(1.))
                .rows(rows)
                .empty(if locks.is_empty() {
                    "No locks held"
                } else {
                    "No matching locks"
                }),
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn short_ids_do_not_conflate_distinct_holders_or_expand_repeated_ones() {
        let ids = RunIds::new(["a12345678", "b12345678", "c00000000", "c00000000"].into_iter());
        assert_eq!(ids.label("a12345678"), "a12345678");
        assert_eq!(ids.label("b12345678"), "b12345678");
        assert_eq!(ids.label("c00000000"), "…00000000");
    }

    #[test]
    fn recovery_is_not_the_same_as_tracking_or_holding_a_slot() {
        let rows = json!([
            {"status":"attention", "released":true},
            {"status":"timed_out", "awaiting_stop":true},
            {"status":"working"}, {"status":"queued"},
            {"status":"failed"}, {"status":"attention"}, {"status":"unknown"}
        ]);
        let mut filters = Filters::default();
        filters.status = "needs_action".into();
        let visible = visible_runs(items(&rows), &filters)
            .map(|run| text(run, "status"))
            .collect::<Vec<_>>();
        assert_eq!(visible, ["failed", "attention", "unknown"]);
    }
}
