use super::{
    EMPTY, Filters,
    attention::{self, ActionFilter, Category, needs_action},
    calendar_time,
    facets::{Repositories, Status, StatusCounts, StatusScope, run_status},
    field, format_duration, items, layout, local_time, local_time_tz, operations, relative,
    resources, run_tone, scalar_text, status_label, time_cell, timestamp,
    workers::{self, Workers},
};
use crate::model::RunStatus;
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use tern_sdk::{
    Event,
    ui::{self, BadgeSpec, Cell, Column, Icon, SelectOption, StatItem, TableRow, TextCell, Tone},
};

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

// List snapshots lack queue events. Only details can distinguish a regular
// occurrence from a follow-up or a run pulled forward for usage.
fn trigger(run: &Value) -> &'static str {
    if run["loop_state"]["iteration"]
        .as_u64()
        .is_some_and(|i| i > 1)
    {
        "Loop"
    } else if run["polled"] == true {
        "Polling"
    } else if run["manual"] == true {
        "Manual"
    } else if run["rescheduled"] == true {
        "Rescheduled"
    } else {
        "Automatic"
    }
}

/// A later run of a chain says where it stands in it.
fn trigger_cell(run: &Value) -> TextCell {
    let label = trigger(run);
    let state = &run["loop_state"];
    match state["iteration"].as_u64() {
        Some(iteration) if label == "Loop" => TextCell::new(if state["limit"].is_null() {
            format!("Loop {iteration}")
        } else {
            format!("Loop {iteration} / {}", field(state, "limit"))
        }),
        _ => TextCell::new(label),
    }
}

/// A queued loop run that its interval or windows still hold back.
fn held_loop_cell(run: &Value, status: &str, now: DateTime<Utc>) -> Option<TextCell> {
    let state = &run["loop_state"];
    let at = timestamp(&state["not_before"]).filter(|&at| status == "queued" && at > now)?;
    let mut title = format!("Earliest start: {}", local_time(at));
    if let Some(end) = timestamp(&state["window_end"]) {
        title.push_str(" · Loop window closes: ");
        title.push_str(&local_time(end));
    }
    Some(
        TextCell::new(format!(
            "Not before {} · {}",
            calendar_time(at, now),
            relative(at, now)
        ))
        .title(title),
    )
}

pub(super) fn matches_trigger(run: &Value, filter: &str) -> bool {
    filter.is_empty() || filter == trigger(run)
}

fn matches_run_scope(run: &Value, f: &Filters, status: &str) -> bool {
    (f.repo.is_empty() || f.repo == text(run, "repo"))
        && workers::matches(run, &f.worker)
        && f.action.matches(run)
        && matches_trigger(run, &f.trigger)
        && (f.matches(
            ["task_id", "id", "branch", "repo", "summary", "status"].map(|k| text(run, k)),
        ) || (status.contains('_') && f.matches([status_label(status).as_str()]))
            || f.matches([trigger(run)])
            || f.matches(workers::names(run))
            || f.matches(
                std::iter::once(attention::label(run)).chain(run["pr_check"]["reason"].as_str()),
            )
            || attention::pull_requests(run)
                .any(|pull_request| f.matches([pull_request.url, pull_request.label().as_str()])))
}

pub(super) fn visible_runs<'a>(
    runs: &'a [Value],
    f: &'a Filters,
) -> impl Iterator<Item = &'a Value> + Clone {
    runs.iter().filter(move |run| {
        let status = text(run, "status");
        (!f.statuses.is_active() || f.statuses.matches_run(run, run_status(status)))
            && matches_run_scope(run, f, status)
    })
}

pub(in crate::cli::tern) fn run_filter_event(f: &mut Filters, event: &Event) -> bool {
    f.statuses.event(StatusScope::Runs, event)
}

pub(super) fn run_table<'a>(
    runs: impl Iterator<Item = &'a Value> + Clone,
    empty: &str,
    active: bool,
    now: DateTime<Utc>,
) -> ui::Table<()> {
    build_run_table(runs, empty, active, None, now)
}

fn build_run_table<'a>(
    runs: impl Iterator<Item = &'a Value> + Clone,
    empty: &str,
    active: bool,
    repos: Option<&Repositories<'_>>,
    now: DateTime<Utc>,
) -> ui::Table<()> {
    let ids = RunIds::new(runs.clone().map(|r| text(r, "id")));
    let mut has_start_deadline = false;
    let mut has_worker = false;
    let mut has_loop_outcome = false;
    let rows = runs
        .map(|run| {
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
            let time = if let Some(held) = held_loop_cell(run, status, now) {
                held
            } else if started.is_some() || active {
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
            let mut row = TableRow::new(id)
                .menu("Open details")
                .cell("id", ids.cell(id))
                .cell("task", field(run, "task_id"))
                .cell(
                    "status",
                    resources::preflight_state_cell(run).unwrap_or_else(|| {
                        TextCell::new(status_label(status)).dot(run_tone(status))
                    }),
                )
                .cell("trigger", trigger_cell(run))
                .cell("action", action_cell(run))
                .cell("pr", pr_cell(run))
                .cell("summary", summary_cell(run))
                .cell("started", time)
                .cell("duration", duration)
                .cell("branch", field(run, "branch"))
                .cell("scheduled", date(scheduled))
                .cell("deadline", date(timestamp(&run["deadline"])));
            if let Some(outcome) = run["loop_outcome"].as_str() {
                has_loop_outcome = true;
                row = row.cell(
                    "loop_outcome",
                    TextCell::new(clip(outcome, SUMMARY_CELL)).title(outcome),
                );
            }
            if let Some(worker) = workers::cell(run) {
                has_worker = true;
                row = row.cell("worker", worker);
            }
            if let Some(at) = resources::start_deadline(run) {
                has_start_deadline = true;
                row = row.cell("start_deadline", resources::start_deadline_cell(at, now));
            }
            if let Some(repos) = repos {
                let path = text(run, "repo");
                let repo = if path.is_empty() {
                    TextCell::new(EMPTY)
                } else {
                    TextCell::new(repos.label(path)).title(path)
                };
                row.cell("repo", repo)
            } else {
                row
            }
        })
        .collect::<Vec<_>>();
    let table =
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
            .col(Column::new("trigger", "Trigger").priority(5.7))
            .col(
                Column::new("started", if active { "Started" } else { "Time" })
                    .priority(if active { 5. } else { 6. }),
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
            .col(Column::new("deadline", "Execution deadline").priority(1.));
    let table = if has_loop_outcome {
        table.col(
            Column::new("loop_outcome", "Loop outcome")
                .priority(5.9)
                .truncate(ui::Truncate::End),
        )
    } else {
        table
    };
    // Without a worker_id there is only one machine to speak of.
    let table = if has_worker {
        table.col(Column::new("worker", "Machine").priority(6.7))
    } else {
        table
    };
    let table = if has_start_deadline {
        table.col(Column::new("start_deadline", "Start deadline").priority(6.9))
    } else {
        table
    };
    let table = if repos.is_some() {
        table.col(Column::new("repo", "Repo").priority(3.5))
    } else {
        table
    };
    table.empty(empty).rows(rows)
}

/// A live choice stays available when the last matching run leaves. History
/// queries the whole store, so the loaded page must not limit its choices.
fn action_options(live: Option<&[Value]>, action: ActionFilter) -> Vec<SelectOption> {
    let mut actions = vec![
        SelectOption::new("", "Any"),
        SelectOption::new(ActionFilter::NeedsAction.key(), "Needs action"),
    ];
    let mut present = [false; Category::ALL.len()];
    if let Some(runs) = live {
        for category in runs.iter().filter_map(Category::of) {
            present[category as usize] = true;
        }
    }
    for category in Category::ALL {
        if live.is_none()
            || present[category as usize]
            || action == ActionFilter::Category(category)
        {
            actions.push(SelectOption::new(category.filter(), category.label()));
        }
    }
    actions
}

/// What the repo and worker filters of a run list offer.
pub(super) struct RunFacets<'a> {
    repos: Repositories<'a>,
    workers: Workers<'a>,
}

impl<'a> RunFacets<'a> {
    /// `repos` and `workers` stay selectable without a loaded run.
    pub(super) fn new(
        runs: &'a [Value],
        f: &'a Filters,
        repos: impl IntoIterator<Item = &'a str>,
        workers: impl IntoIterator<Item = &'a str>,
    ) -> Self {
        Self {
            repos: Repositories::new(
                repos
                    .into_iter()
                    .chain(runs.iter().map(|run| text(run, "repo"))),
                &f.repo,
            ),
            workers: Workers::new(
                workers
                    .into_iter()
                    .chain(runs.iter().flat_map(workers::names)),
                &f.worker,
            ),
        }
    }
}

fn filtered_runs(
    page: ui::Col<()>,
    RunFacets { repos, workers }: RunFacets<'_>,
    mut chips: Vec<ui::Button<()>>,
    runs: &[Value],
    f: &Filters,
    history: Option<ui::Row<()>>,
    now: DateTime<Utc>,
) -> ui::Col<()> {
    let active = history.is_none();
    let scope = if active {
        StatusScope::Runs
    } else {
        StatusScope::History
    };
    let mut counts = StatusCounts::default();
    let mut visible = Vec::new();
    for run in runs {
        let status = text(run, "status");
        if !matches_run_scope(run, f, status) {
            continue;
        }
        let status = run_status(status);
        if let Some(status) = status {
            counts[Status::Run(status).index()] += 1;
        }
        if f.statuses.matches_run(run, status) {
            visible.push(run);
        }
    }
    let shown = visible.len();
    let placeholder = if active {
        "Search tasks, run IDs, branches, repos, machines, results, PRs"
    } else {
        "Search loaded tasks, run IDs, branches, repos, machines, results, PRs"
    };
    let unrecorded = if active {
        "Not assigned"
    } else {
        "Not recorded"
    };
    let controls = layout::toolbar()
        .child(f.statuses.selector(scope, &counts))
        .child(repos.selector("repo", &f.repo))
        .children(workers.selector(&f.worker, unrecorded))
        .child(
            ui::select()
                .key("action")
                .label("Action")
                .size(ui::Size::Sm)
                .value(f.action.key())
                .options(action_options(active.then_some(runs), f.action)),
        )
        .child(
            ui::select()
                .key("trigger")
                .label("Trigger")
                .size(ui::Size::Sm)
                .value(&f.trigger)
                .options(
                    ["", "Polling", "Manual", "Rescheduled", "Loop", "Automatic"].map(|key| {
                        SelectOption::new(key, if key.is_empty() { "All" } else { key })
                    }),
                ),
        )
        .children(history);
    chips.extend(f.statuses.chips(scope));
    if !f.trigger.is_empty() {
        chips.push(layout::chip(
            "clear-trigger",
            &format!("Trigger: {}", f.trigger),
        ));
    }
    if !f.repo.is_empty() {
        chips.push(repos.chip("clear-repo", &f.repo));
    }
    chips.extend(workers::chip(&f.worker, unrecorded));
    let action = match f.action {
        ActionFilter::All => None,
        ActionFilter::NeedsAction => Some("Needs action"),
        ActionFilter::Category(category) => Some(category.label()),
    };
    if let Some(action) = action {
        chips.push(layout::chip("clear-action", action));
    }

    let page = f.toolbar(page, placeholder, shown, runs.len(), Some(controls), chips);
    let empty = if active {
        "No tracked runs"
    } else {
        "No runs match this history"
    };
    let table = f.table(
        build_run_table(visible.into_iter(), empty, active, Some(&repos), now)
            .key("runs")
            .selectable(true)
            .selected(&f.selected),
    );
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
        .title("Loaded runs with Attention status, including released runs")
        .tone(if blocking {
            Tone::Warning
        } else {
            Tone::Neutral
        });
    let breakdown = Category::ALL
        .into_iter()
        .map(Category::label)
        .zip(categories)
        .filter(|(_, count)| *count > 0)
        .map(|(label, count)| format!("{label} {count}"))
        .collect::<Vec<_>>()
        .join(" · ");
    if breakdown.is_empty() {
        stat
    } else {
        stat.sub(breakdown)
    }
}

pub(super) fn history<'a>(
    page: ui::Col<()>,
    scope: ui::Row<()>,
    chips: Vec<ui::Button<()>>,
    facets: RunFacets<'a>,
    runs: &'a [Value],
    f: &'a Filters,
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
    let summary = layout::summary([
        (
            StatItem::new("Loaded", runs.len().to_string()).sub("Search & stats cover loaded runs"),
            "summary-history-loaded",
        ),
        (
            StatItem::new("Success", success.to_string())
                .title("Successful runs among loaded history")
                .tone(Tone::Success),
            "summary-history-success",
        ),
        (
            StatItem::new("No changes", no_changes.to_string())
                .title("Runs with no changes among loaded history"),
            "summary-history-no_changes",
        ),
        (
            StatItem::new("Failed", failed.to_string())
                .sub("Includes timeouts")
                .title("Failed or timed out runs among loaded history")
                .tone(if failed > 0 {
                    Tone::Error
                } else {
                    Tone::Neutral
                }),
            "summary-history-failures",
        ),
        (attention_stat(runs), "summary-history-attention"),
    ]);
    filtered_runs(
        page.child(summary),
        facets,
        chips,
        runs,
        f,
        Some(scope),
        now,
    )
}

pub(super) fn runs(
    mut page: ui::Col<()>,
    value: &Value,
    filters: Option<&Filters>,
    now: DateTime<Utc>,
    interactive: bool,
) -> ui::Col<()> {
    let runs = items(&value["runs"]);
    let standalone = filters.is_none();
    let interactive = interactive && !standalone;
    let mut blocked = BTreeSet::new();
    let mut working = 0;
    let mut queued = 0;
    let mut action = 0;
    for run in runs {
        let status = run_status(text(run, "status"));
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
    let (dispatch, dispatch_tone) = operations::dispatch_state(value, now);
    let blocked = || {
        StatItem::new("Blocked tasks", blocked.len().to_string()).sub("Includes active and queued")
    };
    if standalone {
        let mut stats = vec![StatItem::new(
            "Occupied slots",
            format!("{} / {}", value["occupied_slots"], value["max_concurrent"]),
        )];
        if let Some(max_preflight) = value["max_preflight_concurrent"]
            .as_u64()
            .filter(|&limit| limit > 0)
        {
            stats.push(StatItem::new(
                "Preflight slots",
                format!(
                    "{} / {max_preflight}",
                    value["occupied_preflight_slots"].as_u64().unwrap_or(0)
                ),
            ));
        }
        stats.push(StatItem::new("Working", working.to_string()));
        stats.push(StatItem::new("Queued", queued.to_string()));
        stats.push(blocked());
        page = page.child(ui::stats(stats)).child(
            layout::toolbar()
                .child(ui::badge(format!("Daemon · PID {}", value["pid"])).tone(Tone::Success))
                .child(ui::badge(format!("Dispatch: {dispatch}")).tone(dispatch_tone.clone())),
        );
    }
    if value["backend_uncertain"] == true {
        page = page.child(ui::badge("Backend uncertain").tone(Tone::Warning));
    }
    for (label, reason) in [
        ("Config error", &value["config_error"]),
        ("Usage error", &value["usage"]["error"]),
    ] {
        if let Some(message) = reason.as_str() {
            page = page.child(ui::text(format!("{label}: {message}")).tone(Tone::Error));
        }
    }
    page = page
        .children(operations::observation(value, now))
        .children(operations::dispatch_suspensions(value, now, interactive))
        .children(operations::task_config_errors(value));
    if standalone {
        page = page.children(operations::notifications(value, now));
    }
    page = match filters {
        Some(f) => {
            let summary = layout::summary([
                (
                    StatItem::new("Tracked runs", runs.len().to_string()).title("All tracked runs"),
                    "summary-run-all",
                ),
                // The rows are runs, not distinct tasks.
                (blocked(), ""),
                (
                    StatItem::new("Needs action", action.to_string())
                        .title("Runs needing action among all tracked runs")
                        .tone(if action > 0 {
                            Tone::Warning
                        } else {
                            Tone::Neutral
                        }),
                    "summary-run-needs",
                ),
                (StatItem::new("Dispatch", dispatch).tone(dispatch_tone), ""),
            ]);
            let facets = RunFacets::new(runs, f, [], workers::known(value));
            let page = filtered_runs(page.child(summary), facets, Vec::new(), runs, f, None, now);
            resources::panel(page, value, now)
        }
        None => page.child(run_table(runs.iter(), "No tracked runs", true, now)),
    };
    let mut details = ui::kv()
        .item("Config", field(value, "config"))
        .item("State", field(value, "state_dir"));
    if let Some(at) = timestamp(&value["last_observed_at"]) {
        details = details.item("Last Tern observation", local_time_tz(at));
    }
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
    let stats = layout::summary([
        (
            StatItem::new("Held locks", locks.len().to_string()).title("All currently held locks"),
            "summary-locks-all",
        ),
        (StatItem::new("Holders", holders.len().to_string()), ""),
        (
            match oldest {
                Some(at) => {
                    StatItem::new("Oldest lock", calendar_time(at, now)).sub(relative(at, now))
                }
                None => StatItem::new("Oldest lock", EMPTY),
            },
            "",
        ),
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
    let mut chips = Vec::new();
    if !f.status.is_empty() {
        let label = options
            .iter()
            .find(|option| option.value == f.status)
            .and_then(|option| option.label.as_deref())
            .unwrap_or(&f.status);
        chips.push(layout::chip("clear-status", label));
    }
    let controls = layout::toolbar().child(
        ui::select()
            .key("status")
            .label("Holder")
            .size(ui::Size::Sm)
            .value(&f.status)
            .options(options),
    );
    let page = f.toolbar(
        page.child(stats),
        "Search locks, tasks, run IDs",
        shown,
        locks.len(),
        Some(controls),
        chips,
    );
    let table = f.table(
        ui::table()
            .key("locks")
            .selectable(true)
            .selected(&f.selected)
            .col(Column::new("name", "Lock").priority(4.).grow(1.))
            .col(Column::new("task", "Task").priority(3.))
            .col(Column::new("run", "Run ID").priority(2.).mono(true))
            .col(Column::new("at", "Acquired").priority(1.))
            .rows(rows),
    );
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
    use crate::cli::tern::facets::StatusFilter;
    use serde_json::json;
    use tern_sdk::{
        Key, View,
        wire::{Action, Change},
    };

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
    fn only_the_first_loop_iteration_has_a_polling_trigger() {
        let records = json!([
            {"id":"first", "polled":true, "loop_state":{"iteration":1}},
            {"id":"next", "polled":false, "loop_state":{"iteration":2},
             "loop_outcome":"Loop stopped by result"},
            {"id":"old"}
        ]);
        let mut filters = Filters::default();
        filters.trigger = "Polling".into();
        assert_eq!(ids(&records, &filters), ["first"]);
        filters.trigger = "Loop".into();
        assert_eq!(ids(&records, &filters), ["next"]);
        let text = View::new()
            .main(run_table(items(&records).iter(), "none", false, Utc::now()))
            .plain(300);
        assert!(text.contains("Loop stopped by result"), "{text}");
        assert!(
            text.lines()
                .any(|line| line.contains("Polling") && line.contains("first")),
            "{text}"
        );
    }

    #[test]
    fn a_held_loop_run_shows_its_iteration_and_earliest_start() {
        let now: DateTime<Utc> = "2030-04-07T09:00:00Z".parse().unwrap();
        let records = json!([
            {"id":"held", "status":"queued", "loop_state":{"iteration":3, "limit":5,
                "not_before":"2030-04-07T09:30:00Z", "window_end":"2030-04-07T12:00:00Z"}},
            {"id":"ready", "status":"queued", "loop_state":{"iteration":2, "limit":"unlimited",
                "not_before":"2030-04-07T08:30:00Z"}},
            {"id":"origin", "status":"queued", "loop_state":{"iteration":1, "limit":5}}
        ]);
        let text = View::new()
            .main(run_table(items(&records).iter(), "none", true, now))
            .plain(300);
        let line = |id: &str| text.lines().find(|line| line.contains(id)).unwrap();
        assert!(
            line("held").contains("Loop 3 / 5") && line("held").contains("Not before"),
            "{text}"
        );
        assert!(line("held").contains("in 30m"), "{text}");
        assert!(
            line("ready").contains("Loop 2 / unlimited") && !line("ready").contains("Not before"),
            "{text}"
        );
        assert!(!line("origin").contains("Loop"), "{text}");
    }

    #[test]
    fn an_offline_status_snapshot_keeps_health_details_without_daemon_controls() {
        let now = REPORTED.parse().unwrap();
        let status = json!({
            "dispatch_suspended": "Tern did not answer",
        });
        let filters = Filters::default();
        let render = |interactive| {
            View::new()
                .main(runs(ui::col(), &status, Some(&filters), now, interactive))
                .plain(200)
        };
        let live = render(true);
        assert!(live.contains("[Resume dispatch]"));
        let offline = render(false);
        assert!(offline.contains("Tern did not answer"));
        assert!(!offline.contains("[Resume dispatch]"));
    }

    #[test]
    fn notification_delivery_appears_only_in_cli_status_without_raw_errors() {
        let now = "2026-12-13T12:00:00Z".parse().unwrap();
        let status = json!({
            "outbox": {
                "pending": 2, "retrying": 3, "failed": 1,
                "next_retry_at": "2026-12-13T12:05:00Z",
                "last_success_at": "2026-12-13T11:59:00Z",
                "last_failure_at": "2026-12-13T11:58:00Z",
                "last_failure_kind": "permission_denied",
                "last_error": "private delivery options"
            }
        });
        let render = |filters: Option<&Filters>| {
            View::new()
                .main(runs(ui::col(), &status, filters, now, true))
                .plain(160)
        };
        let text = render(None);
        for expected in [
            "Notification delivery",
            "2 pending",
            "3 retrying",
            "1 failed (last 24h)",
            "Next retry:",
            "in 5m",
            "Last success:",
            "Last failure · Permission denied:",
            "2m ago",
        ] {
            assert!(text.contains(expected), "{expected}: {text}");
        }
        assert!(!text.contains("private delivery options"));
        assert!(!render(Some(&Filters::default())).contains("Notification delivery"));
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
            filters.statuses = StatusFilter::from_key(key).unwrap_or_default();
            filters.action = ActionFilter::from_key(key).unwrap_or_default();
            assert_eq!(ids(&runs, &filters), expected, "{key}");
        }
        filters.statuses = StatusFilter::from_key("failed").unwrap();
        filters.action = ActionFilter::NeedsAction;
        assert_eq!(ids(&runs, &filters), ["broken"]);
    }

    #[test]
    fn approval_rows_keep_the_reply_filter_but_name_the_approval() {
        let runs = json!([
            {"id": "approve", "task_id": "publish", "status": "attention",
                "approval": {"tool": "bash", "target": "git push",
                    "requested_at": REPORTED, "pending": 1},
                "summary": "Tool approval required: bash · git push"},
            {"id": "reply", "task_id": "review", "status": "attention", "finished_at": REPORTED,
                "summary": "Please decide whether to ship the report."},
        ]);
        let mut filters = Filters::default();
        filters.action = ActionFilter::from_key("needs_reply").unwrap();
        assert_eq!(ids(&runs, &filters), ["approve", "reply"]);
        filters.action = ActionFilter::from_key("needs_approval").unwrap();
        assert_eq!(ids(&runs, &filters), ["approve"]);
        assert_eq!(ids(&runs, &searching("needs approval")), ["approve"]);

        let text = View::new()
            .main(run_table(items(&runs).iter(), "none", true, Utc::now()))
            .plain(260);
        assert!(text.lines().any(|line| {
            line.contains("publish")
                && line.contains("[Needs approval]")
                && line.contains("git push")
        }));
        assert!(text.lines().any(|line| {
            line.contains("review")
                && line.contains("[Needs reply]")
                && !line.contains("Needs approval")
        }));
    }

    #[test]
    fn run_status_chips_remove_only_their_pick_and_preserve_exact_repo_scope() {
        let runs = json!([
            {"id": "failed", "status": "failed", "repo": "/a/check"},
            {"id": "timed-out", "status": "timed_out", "repo": "/a/check"},
            {"id": "routine", "status": "no_changes", "repo": "/a/check"},
            {"id": "other", "status": "failed", "repo": "/b/check"},
            {"id": "similar", "status": "timed_out", "repo": "/a/check-extra"},
        ]);
        let mut filters = Filters::default();
        filters.repo = "/a/check".into();
        for status in ["toggle:failed", "toggle:timed_out"] {
            assert!(run_filter_event(
                &mut filters,
                &Event::Change(Change {
                    id: "main.filters.status".into(),
                    value: json!(status),
                    ..Change::default()
                })
            ));
        }
        assert_eq!(ids(&runs, &filters), ["failed", "timed-out"]);

        assert!(run_filter_event(
            &mut filters,
            &Event::Action(Action {
                act: "click".into(),
                id: "main.filters.clear-run-status-failed".into(),
                ..Action::default()
            })
        ));
        assert_eq!(ids(&runs, &filters), ["timed-out"]);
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
        let actions = action_options(
            Some(items(&runs)),
            ActionFilter::Category(Category::Released),
        );
        assert_eq!(
            actions
                .into_iter()
                .map(|option| option.value)
                .collect::<Vec<_>>(),
            [
                "",
                "needs_action",
                "waiting_for_merge",
                "needs_recovery",
                "released"
            ]
        );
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
    fn run_rows_show_a_start_deadline_countdown_only_for_queued_runs() {
        let starts_by = "2030-04-07T09:10:00Z";
        let now = "2030-04-07T09:09:14.300Z".parse().unwrap();
        let runs = json!([
            {"id": "r1", "task_id": "queued-task", "status": "queued", "start_deadline": starts_by},
            {"id": "r2", "task_id": "working-task", "status": "working", "start_deadline": starts_by,
                "deadline": REPORTED},
            {"id": "r3", "task_id": "unlimited-task", "status": "queued"},
        ]);
        let table = run_table(items(&runs).iter(), "none", true, now);
        let text = View::new().main(table).plain(400);
        assert!(text.contains("Start deadline") && text.contains("Execution deadline"));
        let row = |task| {
            text.lines()
                .find(|line| line.trim_start().starts_with(task))
                .unwrap()
        };
        assert!(row("queued-task").contains("46s remaining"), "{text}");
        assert!(!row("working-task").contains("remaining"), "{text}");
        assert!(!row("unlimited-task").contains("remaining"), "{text}");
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
    fn rows_name_the_worker_that_executed_or_must_execute_the_run() {
        let now = Utc::now();
        let row = |fields: Value| {
            let mut run = json!({"id":"run", "task_id":"nightly", "status":"queued"});
            for (key, value) in fields.as_object().unwrap() {
                run[key] = value.clone();
            }
            View::new()
                .main(run_table([run].iter(), "none", false, now))
                .plain(240)
        };
        let checking = row(json!({"worker_id":"studio", "requested_worker":"studio"}));
        assert!(checking.contains("studio (requested)"));
        let executed =
            row(json!({"status":"working", "worker_id":"studio", "requested_worker":"studio"}));
        assert!(executed.contains("Machine") && executed.contains("studio"));
        assert!(!executed.contains("requested"));
        let waiting = row(json!({"worker_id":null, "requested_worker":"studio"}));
        assert!(waiting.contains("studio (requested)"));
        assert!(!row(json!({"worker_id":null})).contains("Machine"));
    }

    #[test]
    fn runs_are_found_by_worker_through_search_and_the_filter() {
        let status = json!({"worker_id": "mini", "workers": [{"id": "studio"}], "runs": [
            {"id": "here", "status": "working", "worker_id": "mini"},
            {"id": "lent", "status": "working", "worker_id": "studio"},
            {"id": "pinned", "status": "queued", "requested_worker": "studio"},
            {"id": "open", "status": "queued"},
        ]});
        let ids = |f: &Filters| {
            visible_runs(items(&status["runs"]), f)
                .map(|run| text(run, "id").to_owned())
                .collect::<Vec<_>>()
        };
        let mut f = Filters::default();
        f.set_text("STUDIO");
        assert_eq!(ids(&f), ["lent", "pinned"]);
        f.set_text("");
        f.worker = "studio".into();
        assert_eq!(ids(&f), ["lent", "pinned"]);
        f.worker = workers::UNRECORDED.into();
        assert_eq!(ids(&f), ["open"]);

        let render = |status: &Value, f: &Filters| {
            View::new()
                .main(runs(ui::col(), status, Some(f), Utc::now(), true))
                .plain(200)
        };
        assert!(render(&status, &f).contains("Machine: Not assigned"));
        let single = json!({"worker_id": "mini", "workers": [], "runs": []});
        assert!(!render(&single, &Filters::default()).contains("Machine"));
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
        let filters = Filters::default();
        let text = View::new()
            .main(history(
                ui::col(),
                ui::row(),
                Vec::new(),
                RunFacets::new(items(&runs), &filters, [], []),
                items(&runs),
                &filters,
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
