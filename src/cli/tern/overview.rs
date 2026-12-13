use super::{
    EMPTY, Filters,
    attention::{self, Category},
    dashboard_config, items, layout, lists, model_label, operations,
    resources::{self, Constraints},
    run_tone, status_label, time_cell, timestamp,
    upcoming::{Occurrence, Upcoming},
};
use crate::{cli, paths::Paths, store::Store};
use chrono::{DateTime, TimeDelta, Utc};
use eyre::Result;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use tern_sdk::ui::{self, Column, Icon, StatItem, TableRow, TextCell, Tone};

const OUTCOME_WINDOW: TimeDelta = TimeDelta::days(1);

#[derive(Default)]
pub(super) struct Overview {
    schedule: Vec<Occurrence>,
    schedule_errors: Vec<String>,
    settings: HashMap<String, TaskSettings>,
    observed_at: Option<DateTime<Utc>>,
    enabled: usize,
    total: usize,
    config_error: Option<String>,
    task_config_errors: BTreeMap<String, String>,
    counts: HashMap<String, i64>,
    history_error: Option<String>,
}

struct TaskSettings {
    enabled: bool,
    model: Option<String>,
}

/// A hidden row still counts toward the search total, but builds no controls.
pub(super) struct WatchList {
    shown: usize,
    total: usize,
    pub card: Option<ui::Card<()>>,
}

impl WatchList {
    pub fn new(title: &str, key: &str, rows: impl Iterator<Item = Option<ui::Col<()>>>) -> Self {
        let mut card = None;
        let mut shown = 0;
        let mut total = 0;
        for row in rows {
            total += 1;
            if let Some(row) = row {
                let list = card.unwrap_or_else(|| layout::card(title, Icon::Clock).key(key));
                card = Some(list.child(row));
                shown += 1;
            }
        }
        Self {
            shown,
            total,
            card: card.map(|card| card.meta(format!("{shown} / {total} shown"))),
        }
    }
}

fn recent(paths: &Paths, now: DateTime<Utc>) -> Result<HashMap<String, i64>> {
    if !paths.database.try_exists()? {
        return Ok(HashMap::new());
    }
    Store::open_readonly(&paths.database)?.outcome_counts(now - OUTCOME_WINDOW, now)
}

pub(super) fn live(run: &Value) -> bool {
    run["awaiting_stop"] == true
        || (run["released"] != true
            && matches!(
                run["status"].as_str(),
                Some("working" | "starting" | "queued")
            ))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Group {
    Attention,
    Active,
    Merging,
}

impl Group {
    const ALL: [Self; 3] = [Self::Attention, Self::Active, Self::Merging];

    fn of(run: &Value) -> Option<Self> {
        if live(run) {
            Some(Self::Active)
        } else {
            match Category::of(run)? {
                Category::WaitingForMerge => Some(Self::Merging),
                category if category.needs_action() => Some(Self::Attention),
                _ => None,
            }
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Attention => "Needs action",
            Self::Active => "Running & queued",
            Self::Merging => "Waiting for merge",
        }
    }

    fn card(self) -> ui::Card<()> {
        let (key, icon) = match self {
            Self::Attention => ("overview-attention", Icon::Bell),
            Self::Active => ("overview-active", Icon::Activity),
            Self::Merging => ("overview-merging", Icon::Merge),
        };
        layout::card(self.label(), icon).key(key)
    }

    fn table_key(self) -> &'static str {
        match self {
            Self::Attention => "attention",
            Self::Active => "active",
            Self::Merging => "merging",
        }
    }
}

fn run_matches(status: &Value, run: &Value, f: &Filters) -> bool {
    let constraints = resources::run_constraints(status, run);
    let state = run["status"].as_str().unwrap_or_default();
    constraints.matches(&f.status)
        && (f.matches(
            ["task_id", "id", "branch", "repo", "summary", "status"]
                .into_iter()
                .filter_map(|key| run[key].as_str()),
        ) || (state.contains('_') && f.matches([status_label(state).as_str()]))
            || f.matches(
                std::iter::once(attention::label(run)).chain(run["pr_check"]["reason"].as_str()),
            )
            || constraints.iter().any(|reason| f.matches([reason.label()]))
            || items(&run["waiting"]).iter().any(|wait| {
                f.matches(
                    ["resource", "reason"]
                        .into_iter()
                        .filter_map(|key| wait[key].as_str()),
                )
            })
            || attention::pull_requests(run).any(|pr| f.matches([pr.url, pr.label().as_str()])))
}

fn schedule_tasks(status: &Value, now: DateTime<Utc>) -> BTreeMap<&str, Constraints> {
    let mut tasks = BTreeMap::<_, Constraints>::new();
    for (id, reason) in resources::schedule_constraints(status, now) {
        tasks.entry(id).or_default().insert(reason);
    }
    tasks
}

impl Overview {
    pub fn load(paths: &Paths, status: &Value, now: DateTime<Utc>) -> Self {
        // A broken task file must not hide runs that still need a reply.
        let mut data = Self {
            observed_at: Some(now),
            ..Self::default()
        };
        match dashboard_config(paths) {
            Ok((config, task_config_errors)) => {
                let overrides = cli::task_overrides(paths, &config);
                data.task_config_errors = task_config_errors;
                data.enabled = config.tasks.values().filter(|t| t.enabled).count();
                data.total = config.tasks.len();
                let schedule = Upcoming::new(&config, &overrides, now);
                data.schedule = schedule.rows;
                data.schedule_errors = schedule.errors;
                let tasks = items(&status["runs"])
                    .iter()
                    .filter(|r| live(r))
                    .filter_map(|r| Some((r["task_id"].as_str()?, true)))
                    .chain(resources::schedule_constraints(status, now).map(|(id, _)| (id, false)));
                for (id, active) in tasks {
                    if !data.settings.contains_key(id)
                        && let Some(task) = config.tasks.get(id)
                    {
                        data.settings.insert(
                            id.to_owned(),
                            TaskSettings {
                                enabled: task.enabled,
                                model: active.then(|| {
                                    model_label(task.model.as_deref(), task.thinking.as_deref())
                                }),
                            },
                        );
                    }
                }
            }
            Err(e) => data.config_error = Some(format!("Schedule unavailable: {e:#}")),
        }
        match recent(paths, now) {
            Ok(counts) => data.counts = counts,
            Err(e) => data.history_error = Some(format!("History unavailable: {e:#}")),
        }
        data
    }

    /// The created-at bounds of the outcome counts, inclusive then exclusive.
    pub(super) fn outcome_window(&self) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
        self.observed_at.map(|at| (at - OUTCOME_WINDOW, at))
    }

    pub fn upcoming(&self, f: &Filters) -> impl Iterator<Item = &Occurrence> {
        // The constraint filter focuses the overview on live state, not plans.
        self.schedule
            .iter()
            .filter(move |row| row.matches(f))
            .take(if f.status.is_empty() { 3 } else { 0 })
    }

    fn config_label(&self, task: &str) -> &'static str {
        match self.settings.get(task) {
            Some(settings) if settings.enabled => "Enabled",
            Some(_) => "Disabled",
            None => EMPTY,
        }
    }

    fn task_matches(&self, task: &str, constraints: Constraints, f: &Filters) -> bool {
        constraints.matches(&f.status)
            && f.matches(
                [task, self.config_label(task)]
                    .into_iter()
                    .chain(constraints.iter().map(|reason| reason.label())),
            )
    }

    pub(super) fn constrained_task(&self, status: &Value, f: &Filters, id: &str) -> bool {
        let now = self.observed_at.unwrap_or_else(Utc::now);
        if !self.settings.contains_key(id) {
            return false;
        }
        let mut constraints = Constraints::default();
        for (_, reason) in
            resources::schedule_constraints(status, now).filter(|(task, _)| *task == id)
        {
            constraints.insert(reason);
        }
        constraints.matches("constrained") && self.task_matches(id, constraints, f)
    }

    pub fn ids<'a>(&'a self, status: &'a Value, f: &'a Filters) -> impl Iterator<Item = &'a str> {
        let now = self.observed_at.unwrap_or_else(Utc::now);
        let runs = items(&status["runs"]);
        Group::ALL
            .into_iter()
            .flat_map(move |group| {
                runs.iter()
                    .filter(move |run| Group::of(run) == Some(group) && run_matches(status, run, f))
                    .filter_map(|run| run["id"].as_str())
            })
            .chain(
                schedule_tasks(status, now)
                    .into_iter()
                    .filter_map(move |(id, constraints)| {
                        (self.settings.contains_key(id) && self.task_matches(id, constraints, f))
                            .then_some(id)
                    }),
            )
            .chain(self.upcoming(f).map(|r| r.id.as_str()))
    }

    fn active_row(&self, status: &Value, run: &Value, now: DateTime<Utc>) -> TableRow {
        let task = run["task_id"].as_str().unwrap_or(EMPTY);
        let state = run["status"].as_str().unwrap_or(EMPTY);
        let constraints = if state == "queued" {
            resources::run_constraints(status, run).cell()
        } else {
            TextCell::new(EMPTY)
        };
        let state = if run["awaiting_stop"] == true {
            TextCell::new("Stopping")
                .icon(Icon::Clock)
                .tone(Tone::Warning)
        } else {
            TextCell::new(status_label(state)).dot(run_tone(state))
        };
        let since = timestamp(&run["started_at"]).or_else(|| timestamp(&run["created_at"]));
        TableRow::new(run["id"].as_str().unwrap_or_default())
            .menu("Open details")
            .cell("task", task)
            .cell("state", state)
            .cell("constraint", constraints)
            .cell(
                "since",
                since.map_or_else(|| TextCell::new(EMPTY), |at| time_cell(at, now)),
            )
            .cell(
                "model",
                self.settings
                    .get(task)
                    .and_then(|s| s.model.as_deref())
                    .unwrap_or(EMPTY),
            )
    }

    fn live_group(
        &self,
        group: Group,
        status: &Value,
        runs: &[&Value],
        total: usize,
        f: &Filters,
        now: DateTime<Utc>,
    ) -> ui::Card<()> {
        let mut card = group.card().meta(format!("{} / {total} shown", runs.len()));
        if group == Group::Attention {
            card = card.end(layout::card_link("View in Runs", "all-attention"));
        }
        let table = if group == Group::Active {
            ui::table()
                .col(
                    Column::new("task", "Task")
                        .grow(1.)
                        .priority(5.)
                        .truncate(ui::Truncate::End),
                )
                .col(Column::new("state", "Status").priority(4.))
                .col(
                    Column::new("constraint", "Current constraints")
                        .priority(3.)
                        .truncate(ui::Truncate::End),
                )
                .col(Column::new("since", "Started / queued").priority(3.5))
                .col(Column::new("model", "Configured model").priority(1.))
                .rows(
                    runs.iter()
                        .map(|run| self.active_row(status, run, now))
                        .collect::<Vec<_>>(),
                )
        } else {
            lists::run_table(runs.iter().copied(), "No matching runs", true, now)
        };
        card.child(
            f.table(
                table
                    .key(group.table_key())
                    .selectable(true)
                    .selected(&f.selected),
            ),
        )
    }

    fn outcomes(&self) -> ui::Card<()> {
        let card = layout::card("Recent outcomes", Icon::Chart)
            .key("overview-outcomes")
            .meta("All runs created in the last 24 hours");
        if let Some(error) = &self.history_error {
            return card
                .child(layout::empty("History unavailable", Icon::Warn, error).tone(Tone::Error));
        }
        if self.counts.is_empty() {
            return card.child(layout::empty(
                "No runs created in the last 24 hours",
                Icon::History,
                "",
            ));
        }
        let count = |key: &str| self.counts.get(key).copied().unwrap_or_default();
        let failed = count("failed") + count("timed_out");
        let stat = |label, count: i64, tone, key: &'static str| {
            (
                StatItem::new(label, count.to_string()).tone(tone),
                if count > 0 { key } else { "" },
            )
        };
        let (failure, failure_key) = stat(
            "Failed",
            failed,
            if failed > 0 {
                Tone::Error
            } else {
                Tone::Neutral
            },
            "summary-overview-failed",
        );
        card.child(layout::summary([
            stat(
                "Success",
                count("success"),
                Tone::Success,
                "summary-overview-success",
            ),
            stat(
                "No changes",
                count("no_changes"),
                Tone::Neutral,
                "summary-overview-no-changes",
            ),
            (failure.sub("Includes timeouts"), failure_key),
            stat(
                "Skipped",
                count("skipped"),
                Tone::Neutral,
                "summary-overview-skipped",
            ),
            stat(
                "Missed",
                count("missed"),
                Tone::Neutral,
                "summary-overview-missed",
            ),
        ]))
    }

    pub fn view(
        &self,
        mut page: ui::Col<()>,
        status: &Value,
        f: &Filters,
        now: DateTime<Utc>,
        online: bool,
    ) -> ui::Col<()> {
        let mut totals = [0; Group::ALL.len()];
        let mut groups = [const { Vec::new() }; Group::ALL.len()];
        for run in items(&status["runs"]) {
            if let Some(group) = Group::of(run) {
                totals[group as usize] += 1;
                if run_matches(status, run, f) {
                    groups[group as usize].push(run);
                }
            }
        }
        let scheduled_constraints = schedule_tasks(status, self.observed_at.unwrap_or(now));
        let constraint_rows = scheduled_constraints
            .iter()
            .filter(|(task, constraints)| self.task_matches(task, **constraints, f))
            .map(|(task, constraints)| {
                let row = TableRow::new(*task)
                    .cell("task", *task)
                    .cell("configuration", self.config_label(task))
                    .cell("constraint", constraints.cell());
                if self.settings.contains_key(*task) {
                    row.menu("Open details")
                } else {
                    row.disabled("Task configuration unavailable")
                }
            })
            .collect::<Vec<_>>();
        let plans = self.upcoming(f).collect::<Vec<_>>();
        let focused = !f.status.is_empty();
        let cached = !online && !status.is_null();
        let checks = super::checks::panel(status, now, f, online);
        let freshness = super::freshness::panel(status, now, f);
        let total = totals.iter().sum::<usize>()
            + scheduled_constraints.len()
            + self.schedule.len()
            + checks.total
            + freshness.total;
        let shown = groups.iter().map(Vec::len).sum::<usize>()
            + constraint_rows.len()
            + plans.len()
            + checks.shown
            + freshness.shown;
        let controls = (online || focused).then(|| {
            layout::toolbar().child(
                ui::select()
                    .key("status")
                    .label("Constraints")
                    .value(&f.status)
                    .options(Constraints::options("All")),
            )
        });
        let chips = focused
            .then(|| {
                let label = match f.status.as_str() {
                    "constrained" => "Any constraint",
                    label => label,
                };
                layout::chip("clear-status", label)
            })
            .into_iter()
            .collect();
        let summary = Group::ALL.into_iter().map(|group| {
            let count = totals[group as usize];
            let value = if online || cached {
                count.to_string()
            } else {
                EMPTY.to_owned()
            };
            let scope = if online {
                "All tracked runs"
            } else if cached {
                "Last known runs"
            } else {
                "Daemon offline"
            };
            let mut stat = StatItem::new(group.label(), value);
            match group {
                Group::Attention => {
                    stat = stat.sub(scope);
                    if online && count > 0 {
                        stat = stat.tone(Tone::Warning);
                    }
                }
                Group::Active => {
                    stat = stat.title(format!("{scope} · Includes runs still stopping"))
                }
                Group::Merging => stat = stat.title(scope),
            }
            let key = if online && count > 0 {
                match group {
                    Group::Attention => "summary-overview-attention",
                    Group::Active => "summary-overview-active",
                    Group::Merging => "summary-overview-merging",
                }
            } else {
                ""
            };
            (stat, key)
        });
        let enabled = self.config_error.is_none().then(|| {
            (
                StatItem::new(
                    "Enabled tasks",
                    format!("{} / {}", self.enabled, self.total),
                )
                .sub("All configured tasks"),
                if self.enabled > 0 {
                    "summary-overview-enabled"
                } else {
                    ""
                },
            )
        });
        page = f.toolbar(
            page.child(layout::summary(summary.chain(enabled))),
            "Search runs, tasks and constraints",
            shown,
            total,
            controls,
            chips,
        );
        if !online {
            page = page.child(layout::empty(
                if cached {
                    "Showing last known runs and constraints"
                } else {
                    "Live runs and constraints unavailable while offline"
                },
                Icon::Server,
                if cached {
                    "Refresh when the daemon reconnects. Wait reasons and task checks may have changed."
                } else if focused {
                    "Choose All under Constraints to see scheduled runs."
                } else {
                    "Start the daemon, then refresh to load live data."
                },
            ));
        }
        page = page
            .children(operations::observation(status, now))
            .children(checks.card)
            .children(freshness.card)
            .children(operations::dispatch_suspensions(status, now, online))
            .children(if online {
                operations::task_config_errors(status)
            } else {
                operations::task_config_error_card(
                    self.task_config_errors
                        .iter()
                        .map(|(task, reason)| (task.as_str(), reason.as_str())),
                )
            })
            .children(operations::notifications(status, now, online));
        let searching = !f.text().trim().is_empty();
        if (online || !focused) && shown == 0 && (focused || searching) {
            page = page.child(layout::no_matches("No matching runs or tasks").frame(true));
        }
        for group in Group::ALL {
            let rows = &groups[group as usize];
            if !rows.is_empty() {
                page = page.child(self.live_group(
                    group,
                    status,
                    rows,
                    totals[group as usize],
                    f,
                    now,
                ));
            }
        }
        if !constraint_rows.is_empty() {
            page = page.child(
                layout::card("Task schedule constraints", Icon::Gauge)
                    .key("overview-schedule-constraints")
                    .meta(format!(
                        "{} / {} shown",
                        constraint_rows.len(),
                        scheduled_constraints.len()
                    ))
                    .child(
                        f.table(
                            ui::table()
                                .key("overview-tasks")
                                .selectable(true)
                                .selected(&f.selected)
                                .col(Column::new("task", "Task").grow(1.).priority(5.))
                                .col(Column::new("configuration", "Configuration").priority(3.))
                                .col(Column::new("constraint", "Current constraints").priority(4.))
                                .rows(constraint_rows),
                        ),
                    ),
            );
        }
        for error in self.config_error.iter().chain(&self.schedule_errors) {
            page = page.child(ui::text(error).tone(Tone::Error));
        }
        if self.config_error.is_none() && !focused && (!searching || !plans.is_empty()) {
            let card = layout::card("Upcoming", Icon::Clock)
                .key("overview-upcoming")
                .meta(if plans.is_empty() {
                    "Local time".to_owned()
                } else {
                    format!(
                        "{} / {} shown · Local time",
                        plans.len(),
                        self.schedule.len()
                    )
                })
                .end(layout::card_link("View in Schedule", "all-schedule"));
            page = page.child(if plans.is_empty() {
                card.child(layout::empty("No upcoming runs", Icon::Clock, ""))
            } else {
                card.child(
                    f.table(
                        ui::table()
                            .key("overview-upcoming-rows")
                            .selectable(true)
                            .selected(&f.selected)
                            .col(Column::new("task", "Task").grow(1.).priority(3.))
                            .col(Column::new("at", "Scheduled").priority(2.))
                            .col(Column::new("model", "Model · effort").priority(1.))
                            .rows(
                                plans
                                    .into_iter()
                                    .map(|r| {
                                        TableRow::new(&r.id)
                                            .menu("Open details")
                                            .cell("task", r.task.as_str())
                                            .cell("at", time_cell(r.at, now))
                                            .cell("model", r.model.as_str())
                                    })
                                    .collect::<Vec<_>>(),
                            ),
                    ),
                )
            });
        }
        page.child(self.outcomes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tern_sdk::{Key, View};

    #[test]
    fn section_headers_count_the_rows_shown() {
        let now = "2026-12-13T12:00:00Z".parse().unwrap();
        let config = crate::config::parse(
            r#"
[defaults]
repo = "/tmp"
base_branch = "main"
timezone = "UTC"

[tasks.show_plan]
enabled = true
prompt = "Check"
dtstart = "2026-12-13T13:00:00"
rrule = "FREQ=DAILY;COUNT=1"
"#,
        )
        .unwrap();
        let overview = Overview {
            schedule: Upcoming::new(&config, &BTreeMap::new(), now).rows,
            ..Overview::default()
        };
        let status = json!({
            "runs": [
                {"id": "reply", "task_id": "show_reply", "status": "attention"},
                {"id": "running", "task_id": "show_running", "status": "working"},
                {"id": "hidden", "task_id": "other", "status": "queued"},
                {"id": "merge", "task_id": "show_merge", "status": "attention", "auto_clear_candidate": true}
            ],
            "budgets": {"show_budget": {"state": "exceeded"}}
        });
        let mut filters = Filters::default();
        filters.key(&Key {
            text: Some("show".into()),
            ..Key::named("paste")
        });
        let page = ui::Node::from(overview.view(ui::col(), &status, &filters, now, true));

        for (key, meta) in [
            ("overview-attention", "1 / 1 shown"),
            ("overview-active", "1 / 2 shown"),
            ("overview-merging", "1 / 1 shown"),
            ("overview-schedule-constraints", "1 / 1 shown"),
            ("overview-upcoming", "1 / 1 shown · Local time"),
        ] {
            let card = page
                .child_nodes()
                .iter()
                .find(|node| node.props().get("key").and_then(Value::as_str) == Some(key))
                .unwrap_or_else(|| panic!("missing section {key}"));
            assert_eq!(card.props()["meta"], meta, "{key}");
        }
    }

    #[test]
    fn idle_budget_and_deferral_states_can_be_filtered_and_selected_by_task() {
        let now = "2026-12-13T12:00:00Z".parse().unwrap();
        let overview = Overview {
            observed_at: Some(now),
            settings: ["report", "deploy", "expired", "manual"]
                .into_iter()
                .map(|id| {
                    (
                        id.to_owned(),
                        TaskSettings {
                            enabled: id != "report",
                            model: None,
                        },
                    )
                })
                .collect(),
            ..Overview::default()
        };
        let status = json!({
            "budgets": {"report": {"state": "exceeded"}},
            "overrides": [
                {"task_id": "deploy", "usage_deferred": true, "due_at": "2026-12-13T13:00:00Z"},
                {"task_id": "expired", "usage_deferred": true, "due_at": "2026-12-13T11:00:00Z"},
                {"task_id": "manual", "usage_deferred": false, "due_at": "2026-12-13T13:00:00Z"}
            ]
        });
        let mut f = Filters::default();
        f.status = "Budget reached".into();
        assert_eq!(overview.ids(&status, &f).collect::<Vec<_>>(), ["report"]);
        let text = View::new()
            .main(overview.view(ui::col(), &status, &f, now, true))
            .plain(160);
        assert!(
            text.lines().any(|row| {
                row.contains("report") && row.contains("Disabled") && row.contains("Budget reached")
            }),
            "{text}"
        );

        f.status = "Usage deferred".into();
        assert_eq!(overview.ids(&status, &f).collect::<Vec<_>>(), ["deploy"]);
        assert!(overview.constrained_task(&status, &f, "deploy"));
        assert!(!overview.constrained_task(&status, &f, "expired"));
        assert!(!overview.constrained_task(&Value::Null, &f, "deploy"));
    }

    #[test]
    fn notification_delivery_reports_last_attempts_without_rendering_raw_errors() {
        let now = "2026-12-13T12:00:00Z".parse().unwrap();
        let overview = Overview::default();
        let render = |status: &Value| {
            View::new()
                .main(overview.view(
                    ui::col(),
                    status,
                    &Filters::default(),
                    now,
                    !status.is_null(),
                ))
                .plain(160)
        };
        assert!(!render(&Value::Null).contains("Test notification"));
        let idle = render(&json!({"outbox": {"pending": 0, "retrying": 0, "failed": 0}}));
        assert!(idle.contains("Test notification"));
        assert!(!idle.contains("0 failed"));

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
        let text = render(&status);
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
    }

    #[test]
    fn pr_checks_that_need_a_human_are_not_counted_as_waiting_for_merge() {
        let now = "2026-12-13T12:00:00Z".parse().unwrap();
        let overview = Overview::default();
        let runs = ["waiting", "unavailable", "manual"].map(|state| {
            json!({
                "id": state,
                "task_id": state,
                "status": "attention",
                "finished_at": "2026-12-13T11:00:00Z",
                "auto_clear_candidate": true,
                "artifacts": ["https://github.com/acme/app/pull/7"],
                "pr_check": {"state": state, "checked_at": "2026-12-13T11:59:00Z"}
            })
        });
        let status = json!({"runs": runs});
        let f = Filters::default();
        let page = ui::Node::from(overview.view(ui::col(), &status, &f, now, true));
        let count = |key: &str| {
            &page
                .child_nodes()
                .iter()
                .find(|node| node.props().get("key").and_then(Value::as_str) == Some(key))
                .unwrap()
                .props()["meta"]
        };
        assert_eq!(count("overview-attention"), "2 / 2 shown");
        assert_eq!(count("overview-merging"), "1 / 1 shown");
    }

    #[test]
    fn recent_success_excludes_no_changes() {
        let overview = Overview {
            counts: HashMap::from([("success".into(), 1), ("no_changes".into(), 2)]),
            ..Overview::default()
        };
        let text = View::new().main(overview.outcomes()).plain(160);
        assert!(
            text.contains("Success: 1") && text.contains("No changes: 2"),
            "{text}"
        );
    }
}
