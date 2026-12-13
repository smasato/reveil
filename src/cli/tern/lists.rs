use super::{
    EMPTY, Filters,
    attention::{self, ActionFilter, Category, needs_action},
    calendar_time, field, format_duration, items, layout, local_time, relative, resources,
    run_tone, scalar_text, status_label, time_cell, timestamp,
};
use crate::model::RunStatus;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use tern_sdk::ui::{
    self, BadgeSpec, Cell, Column, Icon, SelectOption, StatItem, TableRow, TextCell, Tone,
};

pub(super) const STATUSES: [(&str, RunStatus); 13] = [
    ("queued", RunStatus::Queued),
    ("starting", RunStatus::Starting),
    ("working", RunStatus::Working),
    ("attention", RunStatus::Attention),
    ("success", RunStatus::Success),
    ("no_changes", RunStatus::NoChanges),
    ("failed", RunStatus::Failed),
    ("timed_out", RunStatus::TimedOut),
    ("interrupted", RunStatus::Interrupted),
    ("unknown", RunStatus::Unknown),
    ("missed", RunStatus::Missed),
    ("skipped", RunStatus::Skipped),
    ("cancelled", RunStatus::Cancelled),
];

/// A cell never wraps, and a report may be a megabyte long.
const SUMMARY_CELL: usize = 72;
/// The tooltip holds the rest of a short report.
const SUMMARY_TITLE: usize = 600;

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

/// `line` cut to `limit` characters, marked where something was cut.
fn clip(line: &str, limit: usize) -> String {
    match line.char_indices().nth(limit) {
        Some((end, _)) => format!("{}…", &line[..end]),
        None => line.to_owned(),
    }
}

/// The first line of the run's result; hovering shows more of it.
fn summary_cell(run: &Value) -> TextCell {
    let summary = text(run, "summary").trim();
    match summary.lines().next() {
        Some(first) => {
            TextCell::new(clip(first.trim_end(), SUMMARY_CELL)).title(clip(summary, SUMMARY_TITLE))
        }
        None => TextCell::new(EMPTY),
    }
}

fn action_cell(run: &Value) -> Cell {
    match Category::of(run) {
        Some(category) => BadgeSpec::new(category.label())
            .tone(category.tone())
            .title(category.hint())
            .into(),
        None => EMPTY.into(),
    }
}

fn pr_cell(run: &Value) -> Cell {
    let links = attention::pull_request_links(run);
    if links.is_empty() {
        EMPTY.into()
    } else {
        links.into()
    }
}

pub(super) fn visible_runs<'a>(
    runs: &'a [Value],
    f: &'a Filters,
) -> impl Iterator<Item = &'a Value> + Clone {
    runs.iter().filter(move |run| {
        let status = text(run, "status");
        (f.status.is_empty() || f.status == status)
            && f.action.matches(run)
            && (f.matches(
                ["task_id", "id", "branch", "repo", "summary", "status"].map(|k| text(run, k)),
            ) || (status.contains('_') && f.matches([status_label(status).as_str()]))
                || f.matches([attention::label(run)])
                || attention::pull_requests(run).any(|pull_request| {
                    f.matches([pull_request.url, pull_request.label().as_str()])
                }))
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
            .map(|d| format_duration(d.as_secs()))
            .unwrap_or_else(|| EMPTY.into());
        let id = text(run, "id");
        let date = |at: Option<DateTime<Utc>>| {
            at.map_or_else(|| TextCell::new(EMPTY), |t| time_cell(t, now))
        };
        let scheduled = timestamp(&run["scheduled_at"]);
        let time = if started.is_some() || active {
            date(started)
        } else {
            timestamp(&run["created_at"])
                .map(|at| (at, "Created"))
                .or(scheduled.map(|at| (at, "Scheduled")))
                .map_or_else(
                    || TextCell::new(EMPTY),
                    |(at, source)| {
                        TextCell::new(format!(
                            "{} · {}",
                            calendar_time(at, now),
                            relative(at, now)
                        ))
                        .title(format!("{source}: {} (not started)", local_time(at)))
                    },
                )
        };
        TableRow::new(id)
            .menu("Open details")
            .cell("id", ids.cell(id))
            .cell("task", field(run, "task_id"))
            .cell(
                "status",
                TextCell::new(status_label(status)).dot(run_tone(status)),
            )
            .cell("action", action_cell(run))
            .cell("pr", pr_cell(run))
            .cell("summary", summary_cell(run))
            .cell("started", time)
            .cell("duration", duration)
            .cell("branch", field(run, "branch"))
            .cell("scheduled", date(scheduled))
            .cell("deadline", date(timestamp(&run["deadline"])))
    });
    ui::table()
        .col(Column::new("task", "Task").priority(8.))
        .col(Column::new("status", "Status").priority(7.))
        .col(Column::new("action", "Action").priority(if active { 6.75 } else { 5.8 }))
        .col(Column::new("pr", "PR").priority(if active { 6.5 } else { 5.6 }))
        .col(
            Column::new("summary", "Summary")
                .priority(if active { 6.1 } else { 5.2 })
                .grow(1.)
                .truncate(ui::Truncate::End),
        )
        .col(
            Column::new("started", if active { "Started" } else { "Time" }).priority(if active {
                5.
            } else {
                6.
            }),
        )
        .col(
            Column::new("duration", "Duration")
                .priority(if active { 6.3 } else { 5.5 })
                .align(ui::TextAlign::End)
                .mono(true),
        )
        .col(Column::new("id", "Run ID").priority(4.).mono(true))
        .col(Column::new("branch", "Branch").priority(3.))
        .col(Column::new("scheduled", "Scheduled").priority(2.))
        .col(Column::new("deadline", "Deadline").priority(1.))
        .empty(empty)
        .rows(rows.collect::<Vec<_>>())
}

/// A live choice stays available when the last matching run leaves. History
/// queries the whole store, so the loaded page must not limit its choices.
fn run_options(live: Option<&[Value]>, f: &Filters) -> (Vec<SelectOption>, Vec<SelectOption>) {
    let mut statuses = vec![SelectOption::new("", "All")];
    let mut actions = vec![
        SelectOption::new("", "Any"),
        SelectOption::new(ActionFilter::NeedsAction.key(), "Needs action"),
    ];
    let mut present = 0u8;
    let mut states = BTreeSet::new();
    if let Some(runs) = live {
        for run in runs {
            states.insert(text(run, "status"));
            if let Some(category) = Category::of(run) {
                present |= 1 << category as u8;
            }
        }
    }
    for (key, _) in STATUSES {
        if live.is_none() || states.contains(key) || f.status == key {
            statuses.push(SelectOption::new(key, status_label(key)));
        }
    }
    for category in Category::ALL {
        if live.is_none()
            || present & (1 << category as u8) != 0
            || f.action == ActionFilter::Category(category)
        {
            actions.push(SelectOption::new(category.filter(), category.label()));
        }
    }
    (statuses, actions)
}

fn filtered_runs(
    page: ui::Col<()>,
    summary: ui::Stats<()>,
    runs: &[Value],
    f: &Filters,
    scope: Option<ui::Row<()>>,
    now: DateTime<Utc>,
) -> ui::Col<()> {
    let active = scope.is_none();
    let visible = visible_runs(runs, f);
    let shown = visible.clone().count();
    let placeholder = if active {
        "Search tasks, run IDs, branches, repos, results, PRs"
    } else {
        "Search loaded tasks, run IDs, branches, repos, results, PRs"
    };
    let (statuses, actions) = run_options(active.then_some(runs), f);
    let selectors = layout::toolbar()
        .child(
            ui::select()
                .key("status")
                .label("Status")
                .value(&f.status)
                .options(statuses),
        )
        .child(
            ui::select()
                .key("action")
                .label("Action")
                .value(f.action.key())
                .options(actions),
        );
    let bar = f.bar(placeholder, shown, runs.len()).child(selectors);
    let page = layout::list(page, summary, bar);
    let page = match scope {
        Some(scope) => page.child(scope),
        None => page,
    };
    let empty = if active {
        "No tracked runs"
    } else {
        "No runs match this history"
    };
    let table = run_table(visible, empty, active, now)
        .key("runs")
        .selectable(true)
        .selected(&f.selected);
    layout::results(
        page,
        table,
        shown,
        runs.len(),
        empty,
        "No matching runs",
        if active {
            Icon::Activity
        } else {
            Icon::History
        },
    )
}

/// How many runs asked for a human, and what became of the requests. A
/// released one is history: only a request that still holds its task warns.
fn attention_stat(runs: &[Value]) -> StatItem {
    let mut total = 0;
    let mut categories = [0usize; Category::ALL.len()];
    let mut blocking = false;
    for run in runs {
        if text(run, "status") != "attention" {
            continue;
        }
        total += 1;
        let category = Category::of(run);
        // Without a category the run is still stopping, and holds its task.
        blocking |= category != Some(Category::Released);
        if let Some(category) = category {
            categories[category as usize] += 1;
        }
    }
    let stat = StatItem::new("Attention", total.to_string())
        .title("Runs with Attention status, including released runs")
        .tone(if blocking {
            Tone::Warning
        } else {
            Tone::Neutral
        });
    let breakdown = Category::ALL
        .into_iter()
        .zip(categories)
        .filter(|(_, count)| *count > 0)
        .map(|(category, count)| format!("{} {count}", category.label()))
        .collect::<Vec<_>>()
        .join(" · ");
    if breakdown.is_empty() {
        stat
    } else {
        stat.sub(breakdown)
    }
}

pub(super) fn history(
    page: ui::Col<()>,
    scope: ui::Row<()>,
    runs: &[Value],
    f: &Filters,
    now: DateTime<Utc>,
) -> ui::Col<()> {
    let mut success = 0;
    let mut no_changes = 0;
    let mut failed = 0;
    for run in runs {
        match text(run, "status") {
            "success" => success += 1,
            "no_changes" => no_changes += 1,
            "failed" | "timed_out" => failed += 1,
            _ => (),
        }
    }
    let summary = ui::stats([
        StatItem::new("Loaded", runs.len().to_string()).sub("Search & stats cover loaded runs"),
        StatItem::new("Success", success.to_string()).tone(Tone::Success),
        StatItem::new("No changes", no_changes.to_string()),
        StatItem::new("Failed", failed.to_string())
            .sub("Includes timeouts")
            .tone(if failed > 0 {
                Tone::Error
            } else {
                Tone::Neutral
            }),
        attention_stat(runs),
    ]);
    filtered_runs(page, summary, runs, f, Some(scope), now)
}

pub(super) fn runs(
    mut page: ui::Col<()>,
    value: &Value,
    filters: Option<&Filters>,
    now: DateTime<Utc>,
) -> ui::Col<()> {
    let runs = items(&value["runs"]);
    let standalone = filters.is_none();
    let mut blocked = BTreeSet::new();
    let mut working = 0;
    let mut queued = 0;
    let mut action = 0;
    for run in runs {
        let status = RunStatus::deserialize(&run["status"]).ok();
        if standalone {
            working += usize::from(status == Some(RunStatus::Working));
            queued += usize::from(status == Some(RunStatus::Queued));
        } else {
            action += usize::from(needs_action(run));
        }
        if run["awaiting_stop"] == true
            || (run["released"] != true && status.is_some_and(RunStatus::blocks_task))
        {
            blocked.insert(text(run, "task_id"));
        }
    }
    let paused = !value["dispatch_suspended"].is_null() || !value["config_error"].is_null();
    let blocked = || {
        StatItem::new("Blocked tasks", blocked.len().to_string()).sub("Includes active and queued")
    };
    if standalone {
        page = page
            .child(ui::stats([
                StatItem::new(
                    "Occupied slots",
                    format!("{} / {}", value["occupied_slots"], value["max_concurrent"]),
                ),
                StatItem::new("Working", working.to_string()),
                StatItem::new("Queued", queued.to_string()),
                blocked(),
            ]))
            .child(
                layout::toolbar()
                    .child(ui::badge(format!("Daemon · PID {}", value["pid"])).tone(Tone::Success))
                    .child(if paused {
                        ui::badge("Dispatch paused").tone(Tone::Warning)
                    } else {
                        ui::badge("Dispatch enabled").tone(Tone::Success)
                    }),
            );
    }
    if value["backend_uncertain"] == true {
        page = page.child(ui::badge("Backend uncertain").tone(Tone::Warning));
    }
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
        Some(f) => {
            let summary = ui::stats([
                StatItem::new("Tracked runs", runs.len().to_string()),
                blocked(),
                StatItem::new("Needs action", action.to_string()).tone(if action > 0 {
                    Tone::Warning
                } else {
                    Tone::Neutral
                }),
                if paused {
                    StatItem::new("Dispatch", "Paused").tone(Tone::Warning)
                } else {
                    StatItem::new("Dispatch", "Enabled").tone(Tone::Success)
                },
            ]);
            let page = filtered_runs(page, summary, runs, f, None, now);
            resources::panel(page, value)
        }
        None => page.child(run_table(runs.iter(), "No tracked runs", true, now)),
    };
    let mut details = ui::kv()
        .item("Config", field(value, "config"))
        .item("State", field(value, "state_dir"));
    if !standalone {
        details = details.item("Daemon PID", field(value, "pid"));
    }
    if !value["usage"].is_null() {
        details = details.item("Usage", field(value, "usage"));
    }
    for entry in items(&value["overrides"]) {
        details = details.item("Override", scalar_text(entry));
    }
    page.child(
        layout::card("Scheduler details", Icon::Gear)
            .collapsible(true)
            .collapsed(true)
            .child(details),
    )
}

fn holder_tasks(runs: &[Value]) -> HashMap<&str, &str> {
    runs.iter()
        .filter_map(|run| {
            let id = run["id"].as_str()?;
            let task = text(run, "task_id");
            (!task.is_empty()).then_some((id, task))
        })
        .collect()
}

fn matching_locks<'a>(
    locks: &'a [Value],
    f: &'a Filters,
    task_for: impl Fn(&str) -> Option<&'a str> + 'a,
) -> impl Iterator<Item = (&'a Value, &'a str, Option<&'a str>)> {
    locks.iter().filter_map(move |lock| {
        let id = text(lock, "run_id");
        if !f.status.is_empty() && id != f.status {
            return None;
        }
        let task = task_for(id);
        f.matches([text(lock, "name"), id, task.unwrap_or_default()])
            .then_some((lock, id, task))
    })
}

pub(super) fn visible_locks<'a>(
    locks: &'a [Value],
    runs: &'a [Value],
    f: &'a Filters,
) -> impl Iterator<Item = &'a Value> {
    let tasks = holder_tasks(runs);
    matching_locks(locks, f, move |id| tasks.get(id).copied()).map(|(lock, _, _)| lock)
}

pub(super) fn locks(
    page: ui::Col<()>,
    locks: &[Value],
    runs: &[Value],
    f: &Filters,
    now: DateTime<Utc>,
) -> ui::Col<()> {
    let tasks = holder_tasks(runs);
    let mut holders: BTreeSet<_> = locks.iter().map(|lock| text(lock, "run_id")).collect();
    let oldest = locks
        .iter()
        .filter_map(|lock| timestamp(&lock["acquired_at"]))
        .min();
    let stats = ui::stats([
        StatItem::new("Held locks", locks.len().to_string()),
        StatItem::new("Holders", holders.len().to_string()),
        match oldest {
            Some(at) => StatItem::new("Oldest lock", calendar_time(at, now)).sub(relative(at, now)),
            None => StatItem::new("Oldest lock", EMPTY),
        },
    ]);
    if !f.status.is_empty() {
        holders.insert(&f.status);
    }
    let ids = RunIds::new(holders.iter().copied());
    let options = std::iter::once(SelectOption::new("", "All"))
        .chain(holders.into_iter().map(|id| {
            let short_id = ids.label(id);
            let label = match tasks.get(id) {
                Some(task) => format!("{task} ({short_id})"),
                None => short_id,
            };
            SelectOption::new(id, label)
        }))
        .collect::<Vec<_>>();
    let rows = matching_locks(locks, f, |id| tasks.get(id).copied())
        .map(|(lock, id, task)| {
            let at = timestamp(&lock["acquired_at"]);
            let name = text(lock, "name");
            TableRow::new(name)
                .menu("Open details")
                .cell("name", name)
                .cell("task", task.unwrap_or(EMPTY))
                .cell("run", ids.cell(id))
                .cell(
                    "at",
                    at.map_or_else(|| TextCell::new(EMPTY), |t| time_cell(t, now)),
                )
        })
        .collect::<Vec<_>>();
    let shown = rows.len();
    let bar = f
        .bar("Search locks, tasks, run IDs", shown, locks.len())
        .child(
            ui::select()
                .key("status")
                .label("Holder")
                .value(&f.status)
                .options(options),
        );
    let page = layout::list(page, stats, bar);
    let table = ui::table()
        .key("locks")
        .selectable(true)
        .selected(&f.selected)
        .col(Column::new("name", "Lock").priority(4.).grow(1.))
        .col(Column::new("task", "Task").priority(3.))
        .col(Column::new("run", "Run ID").priority(2.).mono(true))
        .col(Column::new("at", "Acquired").priority(1.))
        .rows(rows);
    layout::results(
        page,
        table,
        shown,
        locks.len(),
        "No locks held",
        "No matching locks",
        Icon::Lock,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tern_sdk::{Key, View};

    const PR: &str = "https://github.com/acme/app/pull/12";
    const REPORTED: &str = "2030-04-07T09:03:12Z";

    fn searching(query: &str) -> Filters {
        let mut filters = Filters::default();
        filters.key(&Key {
            text: Some(query.into()),
            ..Key::named("paste")
        });
        filters
    }

    fn ids<'a>(runs: &'a Value, filters: &'a Filters) -> Vec<&'a str> {
        visible_runs(items(runs), filters)
            .map(|run| text(run, "id"))
            .collect()
    }

    /// The cells of a plain table row; none of them holds two spaces in a row.
    fn cells(row: &str) -> Vec<&str> {
        row.split("  ")
            .map(str::trim)
            .filter(|cell| !cell.is_empty())
            .collect()
    }

    #[test]
    fn a_category_filter_follows_what_the_run_waits_for_not_its_status() {
        let runs = json!([
            {"id": "merge", "status": "attention", "finished_at": REPORTED,
                "artifacts": [PR], "auto_clear_candidate": true},
            {"id": "reply", "status": "attention", "auto_clear_candidate": false},
            {"id": "closed", "status": "attention", "finished_at": REPORTED,
                "artifacts": [PR], "auto_clear_candidate": false, "pr_closed_unmerged": true},
            {"id": "unsure", "status": "attention", "finished_at": REPORTED, "artifacts": [PR]},
            {"id": "broken", "status": "failed"},
            {"id": "cleared", "status": "failed", "released": true},
            {"id": "done", "status": "success", "released": true},
        ]);
        let cases: [(&str, &[&str]); 9] = [
            ("needs_action", &["reply", "closed", "unsure", "broken"]),
            ("waiting_for_merge", &["merge"]),
            ("pr_closed", &["closed"]),
            ("needs_reply", &["reply"]),
            ("unclassified", &["unsure"]),
            ("needs_recovery", &["broken"]),
            // A clean finish is stored released too, without ever having blocked.
            ("released", &["cleared"]),
            // A status still selects by status alone.
            ("failed", &["broken", "cleared"]),
            ("attention", &["merge", "reply", "closed", "unsure"]),
        ];
        let mut filters = Filters::default();
        for (key, expected) in cases {
            filters.status.clear();
            filters.action = ActionFilter::from_key(key).unwrap_or_else(|| {
                filters.status = key.into();
                ActionFilter::All
            });
            assert_eq!(ids(&runs, &filters), expected, "{key}");
        }
        filters.status = "failed".into();
        filters.action = ActionFilter::NeedsAction;
        assert_eq!(ids(&runs, &filters), ["broken"]);
    }

    #[test]
    fn what_a_row_shows_for_its_wait_can_be_searched() {
        let runs = json!([
            {"id": "merge", "status": "attention", "finished_at": REPORTED,
                "artifacts": [PR], "auto_clear_candidate": true},
            {"id": "other", "status": "attention",
                "artifacts": ["https://github.com/acme/app/pull/3"]},
            {"id": "plain", "status": "failed",
                "artifacts": ["https://ci.example/acme/app/runs/12"]},
        ]);
        let cases: [(&str, &[&str]); 6] = [
            ("#12", &["merge"]),
            ("#1", &["merge"]),
            ("APP/pull/12", &["merge"]),
            ("waiting for MERGE", &["merge"]),
            ("needs re", &["other", "plain"]),
            // An artifact the list does not show is not searched.
            ("runs/12", &[]),
        ];
        for (query, expected) in cases {
            assert_eq!(ids(&runs, &searching(query)), expected, "{query}");
        }
    }

    #[test]
    fn the_filter_offers_the_waits_that_exist_and_keeps_the_selected_one() {
        let runs = json!([
            {"status": "attention", "finished_at": REPORTED,
                "artifacts": [PR], "auto_clear_candidate": true},
            {"status": "failed"},
        ]);
        let mut filters = Filters::default();
        filters.action = ActionFilter::Category(Category::Released);
        filters.status = "queued".into();
        let (statuses, actions) = run_options(Some(items(&runs)), &filters);
        let values = |options: Vec<SelectOption>| {
            options
                .into_iter()
                .map(|option| option.value)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            values(actions),
            [
                "",
                "needs_action",
                "waiting_for_merge",
                "needs_recovery",
                "released"
            ]
        );
        assert_eq!(values(statuses), ["", "queued", "attention", "failed"]);
    }

    #[test]
    fn a_row_says_what_the_run_waits_for_before_it_is_opened() {
        let long = "x".repeat(SUMMARY_CELL + 1);
        let runs = json!([
            {"id": "r1", "task_id": "deps", "status": "attention", "finished_at": REPORTED,
                "auto_clear_candidate": true,
                "artifacts": [PR, "https://ci.example/runs/7"],
                "summary": "\n  Opened the upgrade PR  \nCI is green; review needed\n"},
            {"id": "r2", "task_id": "tidy", "status": "working", "summary": "   "},
            {"id": "r3", "task_id": "flaky", "status": "timed_out", "summary": long},
        ]);
        let table = run_table(items(&runs).iter(), "none", true, Utc::now());
        let text = View::new().main(ui::col().child(table)).plain(400);
        let rows = text.lines().map(cells).collect::<Vec<_>>();
        assert_eq!(rows[0][..5], ["Task", "Status", "Action", "PR", "Summary"]);
        assert_eq!(
            rows[1][..5],
            [
                "deps",
                "Attention",
                "[Waiting for merge]",
                "#12",
                "Opened the upgrade PR"
            ]
        );
        // No category, no pull request, no result.
        assert_eq!(rows[2][..5], ["tidy", "Working", "—", "—", "—"]);
        assert_eq!(rows[3][2], "[Needs recovery]");
        assert_eq!(rows[3][4], format!("{}…", "x".repeat(SUMMARY_CELL)));

        // Hovering gives the rest of a report the row had to cut.
        let hover = summary_cell(&runs[0]).title.unwrap();
        assert_eq!(hover, "Opened the upgrade PR  \nCI is green; review needed");
        let cell = summary_cell(&json!({"summary": "é".repeat(SUMMARY_TITLE + 1)}));
        assert_eq!(cell.text.plain(), format!("{}…", "é".repeat(72)));
        assert_eq!(
            cell.title.unwrap(),
            format!("{}…", "é".repeat(SUMMARY_TITLE))
        );
        assert_eq!(summary_cell(&runs[1]).title, None);
    }

    #[test]
    fn history_shows_when_an_unstarted_run_was_created_or_scheduled() {
        let scheduled = "2030-04-07T09:00:00Z";
        let runs = json!([
            {"id": "skipped", "status": "skipped", "created_at": REPORTED, "scheduled_at": scheduled},
            {"id": "queued", "status": "queued", "scheduled_at": scheduled},
        ]);
        let now = "2030-04-07T09:10:00Z".parse().unwrap();
        let table = run_table(items(&runs).iter(), "none", false, now);
        let view = View::new().main(table);
        let text = view.plain(400);
        let rows = text.lines().map(cells).collect::<Vec<_>>();
        let time = rows[0].iter().position(|cell| *cell == "Time").unwrap();
        let wire = view.regions()[0].unwrap().to_json();
        for (i, (at, source)) in [(REPORTED, "Created"), (scheduled, "Scheduled")]
            .into_iter()
            .enumerate()
        {
            let at = at.parse().unwrap();
            assert_eq!(
                rows[i + 1][time],
                format!("{} · {}", calendar_time(at, now), relative(at, now))
            );
            assert_eq!(
                wire["p"]["rows"][i]["cells"]["started"]["title"],
                format!("{source}: {} (not started)", local_time(at))
            );
        }
    }

    #[test]
    fn history_keeps_duration_before_dropping_the_summary() {
        let view = View::new().main(run_table(std::iter::empty(), "none", false, Utc::now()));
        let json = view.regions()[0].unwrap().to_json();
        let columns = json["p"]["cols"].as_array().unwrap();
        let priority = |id: &str| {
            columns.iter().find(|col| col["id"] == id).unwrap()["priority"]
                .as_f64()
                .unwrap()
        };
        assert!(priority("duration") > priority("summary"));
    }

    #[test]
    fn released_attention_is_history_and_only_an_open_request_warns() {
        let mut runs = json!([
            {"status": "attention", "released": true},
            {"status": "attention", "released": true},
            {"status": "failed"},
        ]);
        let stat = attention_stat(items(&runs));
        assert_eq!(stat.value.plain(), "2");
        assert_eq!(stat.sub.unwrap().plain(), "Released 2");
        assert_eq!(stat.tone, Some(Tone::Neutral));

        runs[0]["released"] = json!(false);
        runs[0]["auto_clear_candidate"] = json!(true);
        let stat = attention_stat(items(&runs));
        assert_eq!(
            stat.sub.unwrap().plain(),
            "Waiting for merge 1 · Released 1"
        );
        assert_eq!(stat.tone, Some(Tone::Warning));

        // Still stopping: no category yet, but the task is held.
        runs[0]["awaiting_stop"] = json!(true);
        let stat = attention_stat(items(&runs));
        assert_eq!(stat.value.plain(), "2");
        assert_eq!(stat.sub.unwrap().plain(), "Released 1");
        assert_eq!(stat.tone, Some(Tone::Warning));

        let none = attention_stat(items(&json!([{"status": "success", "released": true}])));
        assert_eq!(none.value.plain(), "0");
        assert_eq!(none.sub, None);
        assert_eq!(none.tone, Some(Tone::Neutral));
    }

    #[test]
    fn history_counts_success_and_no_changes_separately() {
        let runs = json!([
            {"id": "changed", "status": "success"},
            {"id": "unchanged", "status": "no_changes"},
            {"id": "preflight", "status": "no_changes"},
        ]);
        let text = View::new()
            .main(history(
                ui::col(),
                ui::row(),
                items(&runs),
                &Filters::default(),
                Utc::now(),
            ))
            .plain(160);
        assert!(text.contains("Success: 1"));
        assert!(text.contains("No changes: 2"));
    }

    #[test]
    fn locks_show_and_search_the_holders_task() {
        let lock_values = json!([
            {"name": "database", "run_id": "run-12345678"},
            {"name": "filesystem", "run_id": "unlisted"},
        ]);
        let runs = json!([{"id": "run-12345678", "task_id": "nightly-backup"}]);
        let locks_data = items(&lock_values);
        let runs = items(&runs);
        let mut filters = searching("NIGHTLY");

        assert_eq!(
            visible_locks(locks_data, runs, &filters)
                .map(|lock| text(lock, "name"))
                .collect::<Vec<_>>(),
            ["database"],
        );

        filters.status = "run-12345678".into();
        let now = REPORTED.parse().unwrap();
        let view = View::new().main(locks(ui::col(), locks_data, runs, &filters, now));
        let text = view.plain(200);
        assert!(
            text.lines()
                .map(cells)
                .any(|row| row == ["Lock", "Task", "Run ID", "Acquired"]),
            "{text}"
        );
        assert!(
            text.lines()
                .map(cells)
                .any(|row| row == ["database", "nightly-backup", "…12345678", EMPTY]),
            "{text}"
        );
        assert!(text.contains("nightly-backup (…12345678)"), "{text}");
    }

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
        filters.action = ActionFilter::NeedsAction;
        let visible = visible_runs(items(&rows), &filters)
            .map(|run| text(run, "status"))
            .collect::<Vec<_>>();
        assert_eq!(visible, ["failed", "attention", "unknown"]);
    }
}
