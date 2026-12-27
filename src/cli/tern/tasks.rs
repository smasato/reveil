use super::{
    EMPTY, Filters, calendar_time,
    facets::Repositories,
    format_duration, freshness, layout, local_time, model_label, model_name, relative,
    resources::{self, Constraints},
    run_tone, status_label, time_cell, timestamp,
};
use crate::{
    cli::TaskRow,
    ipc::FreshnessInputs,
    paths::Paths,
    store::{
        LatestRun, Store,
        freshness::{Freshness, snapshot},
    },
    windows::ExecutionWindows,
};
use chrono::{DateTime, Utc};
use eyre::Result;
use serde_json::Value;
use std::{cmp::Ordering, collections::HashMap};
use tern_sdk::{
    View,
    ui::{self, Column, Icon, SelectOption, Sort, StatItem, TableRow, TextCell, Tone},
};

impl TaskRow {
    fn mode(&self) -> &'static str {
        match (self.has_schedule, self.poll_interval_secs) {
            (_, None) => "Scheduled",
            (true, Some(_)) => "Both",
            (false, Some(_)) => "Polling",
        }
    }

    fn status(&self) -> (&'static str, Tone) {
        if self.enabled {
            ("Enabled", Tone::Success)
        } else {
            ("Disabled", Tone::Neutral)
        }
    }

    fn table_row(&self, repos: Option<&Repositories<'_>>) -> TableRow {
        let (status, tone) = self.status();
        let row = TableRow::new(&self.id)
            .cell("task", self.id.as_str())
            .cell("status", TextCell::new(status).dot(tone))
            .cell(
                "description",
                if self.description.is_empty() {
                    EMPTY
                } else {
                    self.description.as_str()
                },
            )
            .cell("timeout", self.timeout.as_str());
        if let Some(repos) = repos {
            row.cell(
                "repo",
                TextCell::new(repos.label(&self.repo)).title(&self.repo),
            )
        } else {
            row.cell("repo", self.repo.as_str())
        }
    }

    fn timing_cells(&self, row: TableRow) -> TableRow {
        let row = row.cell("mode", self.mode());
        match self.poll_interval_secs {
            Some(interval) => row.cell("interval", format_duration(interval)),
            None => row.cell("interval", EMPTY),
        }
    }

    /// The poll windows, while none of them is open. A disabled task waits on
    /// no window.
    fn closed_windows(&self, now: DateTime<Utc>) -> Option<&ExecutionWindows> {
        closed_windows(
            self.poll_windows.as_ref().filter(|_| self.enabled),
            self.tz,
            now,
        )
    }

    fn next_cell(&self, now: DateTime<Utc>, compact: bool) -> TextCell {
        if !self.has_schedule {
            return TextCell::new(EMPTY);
        }
        let Some(at) = self.next else {
            return TextCell::new(if self.enabled {
                self.label.as_str()
            } else {
                EMPTY
            });
        };
        if !compact && !self.rescheduled {
            return time_cell(at, now);
        }
        let mut text = calendar_time(at, now);
        let wait = relative(at, now);
        let title = if compact {
            format!("{} · {wait}", self.label)
        } else {
            text.push_str(" · ");
            text.push_str(&wait);
            self.label.clone()
        };
        if self.rescheduled {
            text.push_str(" · Rescheduled");
            TextCell::new(text).dot(Tone::Warning).title(title)
        } else {
            TextCell::new(text).title(title)
        }
    }
}

pub(super) fn closed_windows(
    windows: Option<&ExecutionWindows>,
    tz: chrono_tz::Tz,
    now: DateTime<Utc>,
) -> Option<&ExecutionWindows> {
    windows.filter(|windows| windows.containing(now, tz).is_none())
}

/// Why a polling task alerts, with the figure that passed its threshold.
pub(super) fn poll_alert(poll: &Value) -> Option<String> {
    Some(match poll["alert_reason"].as_str()? {
        "consecutive_failures" => match poll["consecutive_failures"].as_u64() {
            Some(count) => format!("{count} consecutive failures"),
            None => "Consecutive failures".into(),
        },
        "unchecked" => match poll["unchecked_secs"].as_u64() {
            Some(secs) => format!("No conclusive poll for {}", format_duration(secs)),
            None => "No conclusive poll".into(),
        },
        other => status_label(other),
    })
}

/// The latest automatic detector result and the next attempt are independent:
/// a task can be checking again while its previous attempt still shows an error.
pub(super) struct Poll {
    pub next: Option<DateTime<Utc>>,
    last: Option<DateTime<Utc>>,
    result: &'static str,
    errors: u64,
    error: Option<String>,
    checking: bool,
    waiting: Option<String>,
    /// Empty when the daemon predates poll health.
    health: &'static str,
    failures: u64,
    alert: Option<String>,
}

impl Poll {
    pub(super) fn load(status: &Value, task: &str) -> Option<Self> {
        let data = &status["polling"][task];
        data.is_object().then(|| Self {
            next: timestamp(&data["next_check_at"]),
            last: timestamp(&data["last_checked_at"]),
            result: match data["last_result"].as_str() {
                Some("work") => "Work found",
                Some("empty") => "No work",
                Some("inconclusive") => "Inconclusive",
                Some("error") => "Error",
                _ => EMPTY,
            },
            errors: data["consecutive_errors"].as_u64().unwrap_or_default(),
            error: data["last_error"].as_str().map(str::to_owned),
            checking: data["checking"] == true,
            waiting: data["waiting"].as_str().map(str::to_owned),
            health: match data["health"].as_str() {
                Some("healthy") => "Healthy",
                Some("failing") => "Failing",
                Some("alerting") => "Alerting",
                _ => EMPTY,
            },
            failures: data["consecutive_failures"].as_u64().unwrap_or_default(),
            alert: poll_alert(data),
        })
    }

    fn matches(&self, filter: &str) -> bool {
        match filter {
            "Checking" => self.checking,
            "Waiting" => self.waiting.is_some(),
            "Not yet checked" => self.last.is_none(),
            "Failing" | "Alerting" => filter == self.health,
            result => result == self.result,
        }
    }

    /// `closed` holds the task's poll windows while none of them is open. The
    /// daemon already moved the next check into the next window.
    pub(super) fn cells(
        row: TableRow,
        poll: Option<&Self>,
        closed: Option<&ExecutionWindows>,
        now: DateTime<Utc>,
        compact: bool,
    ) -> TableRow {
        let Some(poll) = poll else {
            return row
                .cell("next_poll", EMPTY)
                .cell("last_poll", EMPTY)
                .cell("poll_result", EMPTY)
                .cell("poll_health", EMPTY);
        };
        let next = if poll.checking {
            TextCell::new("Checking").icon(Icon::Clock)
        } else if let Some(reason) = &poll.waiting
            && reason != crate::store::poll::OUTSIDE_WINDOW
        {
            TextCell::new("Waiting").title(reason)
        } else if let Some(windows) = closed {
            match poll.next {
                Some(next) => {
                    let when = if compact {
                        relative(next, now)
                    } else {
                        calendar_time(next, now)
                    };
                    TextCell::new(format!("Closed · {when}")).title(format!(
                        "Next allowed check: {} · Poll windows: {windows}",
                        local_time(next)
                    ))
                }
                None => TextCell::new("Window closed").title(format!("Poll windows: {windows}")),
            }
        } else if compact && let Some(next) = poll.next {
            TextCell::new(relative(next, now)).title(local_time(next))
        } else {
            freshness::time(poll.next, now, false)
        };
        let mut result = match poll.result {
            "Error" => TextCell::new(format!("Error × {}", poll.errors)).dot(Tone::Error),
            "Work found" => TextCell::new(poll.result).dot(Tone::Success),
            "Inconclusive" => TextCell::new(poll.result).dot(Tone::Warning),
            _ => TextCell::new(poll.result),
        };
        if let Some(message) = &poll.error {
            result = result.title(message);
        }
        let mut health = match poll.health {
            "Healthy" => TextCell::new(poll.health).dot(Tone::Success),
            "Failing" => TextCell::new(format!("Failing × {}", poll.failures)).dot(Tone::Warning),
            "Alerting" => TextCell::new(poll.health).dot(Tone::Error),
            _ => TextCell::new(poll.health),
        };
        if let Some(reason) = &poll.alert {
            health = health.title(reason);
        }
        row.cell("next_poll", next)
            .cell("last_poll", freshness::time(poll.last, now, compact))
            .cell("poll_result", result)
            .cell("poll_health", health)
    }
}

fn table(interactive: bool, polling: bool) -> ui::Table<()> {
    let columns = [
        ("task", "Task", 11.),
        (
            "status",
            if interactive {
                "Configuration"
            } else {
                "Status"
            },
            if polling { 8.625 } else { 10. },
        ),
        ("mode", "Mode", 10.5),
        ("next", layout::NEXT_RUN, if interactive { 9. } else { 8. }),
        ("next_poll", "Next poll", 9.25),
        ("poll_health", "Poll health", 9.),
        ("poll_result", "Last poll result", 8.75),
        ("last_poll", "Last poll", 7.75),
        ("interval", "Poll interval", 7.5),
        ("checked", "Last check", if interactive { 8.5 } else { 9. }),
        ("constraint", "Current constraints", 8.),
        ("last", "Last run", 6.),
        ("model", "Model · effort", 5.),
        ("due", "Last due", 4.75),
        ("omp", "Last omp launch", 4.5),
        ("success", "Last success", 4.25),
        ("unchecked", "Not checked", 4.125),
        ("advisor", "Advisor · effort", 4.),
        (
            "description",
            "Description",
            if interactive { 3. } else { 7. },
        ),
        ("repo", "Repo", 2.),
        ("timeout", "Timeout", 1.),
    ];
    ui::table().key("tasks").selectable(interactive).cols(
        columns
            .into_iter()
            .filter(|(id, _, _)| match *id {
                "mode" | "interval" => polling,
                "next_poll" | "last_poll" | "poll_result" | "poll_health" => interactive && polling,
                "constraint" | "last" | "model" | "advisor" => interactive,
                _ => true,
            })
            .map(|(id, name, priority)| {
                let col = Column::new(id, name)
                    .priority(priority)
                    .sortable(interactive);
                match id {
                    "task" | "description" => col.grow(1.).truncate(ui::Truncate::End),
                    "constraint" | "unchecked" => col.truncate(ui::Truncate::End),
                    _ => col,
                }
            })
            .collect::<Vec<_>>(),
    )
}

fn last_run_time(run: &LatestRun) -> DateTime<Utc> {
    run.started_at.unwrap_or(run.created_at)
}

fn last_cell(run: Option<&LatestRun>, now: DateTime<Utc>, compact: bool) -> TextCell {
    let Some(run) = run else {
        return TextCell::new(EMPTY);
    };
    let status = status_label(&run.status);
    let at = last_run_time(run);
    let cell = if compact {
        TextCell::new(status).title(format!("{} · {}", local_time(at), relative(at, now)))
    } else {
        TextCell::new(format!("{status} · {}", relative(at, now))).title(local_time(at))
    };
    cell.dot(run_tone(&run.status))
}

fn freshness_cells(
    row: TableRow,
    data: Option<&Freshness>,
    now: DateTime<Utc>,
    compact: bool,
) -> TableRow {
    row.cell("checked", freshness::checked_cell(data, now, compact))
        .cell(
            "due",
            freshness::time(data.and_then(|data| data.last_due_at), now, compact),
        )
        .cell(
            "omp",
            freshness::time(data.and_then(|data| data.last_omp_at), now, compact),
        )
        .cell(
            "success",
            freshness::time(data.and_then(|data| data.last_success_at), now, compact),
        )
        .cell("unchecked", freshness::reasons_cell(data))
}

pub(crate) fn load_freshness(
    rows: &[TaskRow],
    store: Option<&Store>,
    now: DateTime<Utc>,
) -> Result<HashMap<String, Freshness>> {
    collect_freshness(rows, None, |row| row.local_freshness(store, now))
}

impl TaskRow {
    fn local_freshness(&self, store: Option<&Store>, now: DateTime<Utc>) -> Result<Freshness> {
        snapshot(
            store,
            &self.id,
            self.enabled,
            self.max_unchecked_secs,
            self.next,
            now,
        )
    }
}

fn collect_freshness(
    rows: &[TaskRow],
    reported: Option<freshness::Reported<'_>>,
    mut local: impl FnMut(&TaskRow) -> Result<Freshness>,
) -> Result<HashMap<String, Freshness>> {
    rows.iter()
        .map(|row| {
            let data = reported
                .and_then(|report| {
                    report.get(
                        &row.id,
                        &FreshnessInputs {
                            enabled: row.enabled,
                            max_unchecked_secs: row.max_unchecked_secs,
                            next: row.next,
                        },
                    )
                })
                .map_or_else(|| local(row), Ok)?;
            Ok((row.id.clone(), data))
        })
        .collect()
}

pub(crate) fn tasks_view(
    rows: &[TaskRow],
    freshness: &HashMap<String, Freshness>,
    now: DateTime<Utc>,
) -> View {
    let polling = rows.iter().any(|r| r.poll_interval_secs.is_some());
    let table = table(false, polling).empty("No matching tasks").rows(
        rows.iter()
            .map(|row| {
                let cells = row.table_row(None);
                let cells = if polling {
                    row.timing_cells(cells)
                } else {
                    cells
                };
                freshness_cells(
                    cells.cell(
                        "next",
                        if row.has_schedule {
                            row.label.as_str()
                        } else {
                            EMPTY
                        },
                    ),
                    freshness.get(&row.id),
                    now,
                    false,
                )
            })
            .collect::<Vec<_>>(),
    );
    let next = rows
        .first()
        .and_then(|r| r.next)
        .map_or_else(|| EMPTY.to_owned(), local_time);
    let enabled = rows.iter().filter(|r| r.enabled).count();
    let summary = ui::stats([
        StatItem::new("Tasks", rows.len().to_string()),
        StatItem::new("Enabled", enabled.to_string()).tone(Tone::Success),
        StatItem::new("Disabled", (rows.len() - enabled).to_string()),
        StatItem::new(layout::NEXT_RUN, next),
    ]);
    View::new().main(tern_sdk::nodes![summary, table])
}

#[derive(Default)]
pub(super) struct Tasks {
    pub rows: Vec<TaskRow>,
    pub column: String,
    pub descending: bool,
    last_runs: HashMap<String, LatestRun>,
    freshness: HashMap<String, Freshness>,
    live_status: bool,
    constraint_filter: String,
    constraints: HashMap<String, Constraints>,
    polls: HashMap<String, Poll>,
}

impl Tasks {
    pub(super) fn update_status(&mut self, status: &Value) {
        self.live_status = status.is_object();
        self.constraints.clear();
        self.polls.clear();
        for row in &self.rows {
            if row.poll_interval_secs.is_some()
                && let Some(mut poll) = Poll::load(status, &row.id)
            {
                if !row.enabled {
                    poll.waiting = None;
                    poll.next = None;
                }
                self.polls.insert(row.id.clone(), poll);
            }
        }
        for (task, constraint) in resources::task_constraints(status, Utc::now()) {
            if let Some(current) = self.constraints.get_mut(task) {
                current.insert(constraint);
            } else {
                let mut current = Constraints::default();
                current.insert(constraint);
                self.constraints.insert(task.to_owned(), current);
            }
        }
    }

    pub(super) fn set_constraint_filter(&mut self, value: &str) {
        value.clone_into(&mut self.constraint_filter);
    }

    pub(super) fn constraint_filter(&self) -> &str {
        &self.constraint_filter
    }

    fn constraints(&self, task: &str) -> Constraints {
        self.constraints.get(task).copied().unwrap_or_default()
    }

    pub(super) fn load(
        &mut self,
        rows: Vec<TaskRow>,
        paths: &Paths,
        reported: Option<freshness::Reported<'_>>,
    ) -> Result<()> {
        self.rows = rows;
        let store = if !self.rows.is_empty() && paths.database.try_exists()? {
            Some(Store::open_readonly(&paths.database)?)
        } else {
            None
        };
        self.last_runs = match &store {
            Some(store) => store.latest_runs(self.rows.iter().map(|row| row.id.as_str()))?,
            None => HashMap::new(),
        };
        let now = Utc::now();
        self.freshness = collect_freshness(&self.rows, reported, |row| {
            row.local_freshness(store.as_ref(), now)
        })?;
        Ok(())
    }

    pub fn visible(&self, f: &Filters) -> Vec<&TaskRow> {
        let mut rows: Vec<_> = self
            .rows
            .iter()
            .filter(|r| {
                let constraints = self.constraints(&r.id);
                (f.repo.is_empty() || f.repo == r.repo)
                    && (!self.live_status || constraints.matches(&self.constraint_filter))
                    && (f.mode.is_empty() || f.mode == r.mode())
                    && (f.polling.is_empty()
                        || self
                            .polls
                            .get(&r.id)
                            .is_some_and(|poll| poll.matches(&f.polling)))
                    && match f.status.as_str() {
                        "Enabled" => r.enabled,
                        "Disabled" => !r.enabled,
                        "Rescheduled" => r.rescheduled,
                        _ => true,
                    }
                    && f.matches(
                        [
                            Some(r.id.as_str()),
                            Some(r.description.as_str()),
                            Some(r.repo.as_str()),
                            Some(model_name(r.model.as_deref())),
                            r.thinking.as_deref(),
                            Some(model_name(r.advisor.as_deref())),
                            Some(r.status().0),
                            Some(r.mode()),
                            self.polls.get(&r.id).map(|poll| poll.result),
                            r.rescheduled.then_some("Rescheduled"),
                        ]
                        .into_iter()
                        .flatten()
                        .chain(constraints.iter().map(|c| c.label())),
                    )
            })
            .collect();
        // The CLI projection is already in ascending next-run order.
        let column = self.sort_column();
        if self.descending || column != "next" {
            let direction = |order: Ordering| {
                if self.descending {
                    order.reverse()
                } else {
                    order
                }
            };
            let by_date = |a: Option<DateTime<Utc>>, b: Option<DateTime<Utc>>| {
                a.is_none()
                    .cmp(&b.is_none())
                    .then_with(|| direction(a.cmp(&b)))
            };
            let last_at = |row: &TaskRow| self.last_runs.get(&row.id).map(last_run_time);
            let fresh = |row: &TaskRow| self.freshness.get(&row.id);
            let poll = |row: &TaskRow| self.polls.get(&row.id);
            rows.sort_by(|a, b| {
                direction(match column {
                    "task" => a.id.cmp(&b.id),
                    "description" => a.description.cmp(&b.description),
                    "model" => model_name(a.model.as_deref())
                        .cmp(model_name(b.model.as_deref()))
                        .then_with(|| a.thinking.cmp(&b.thinking)),
                    "advisor" => {
                        model_name(a.advisor.as_deref()).cmp(model_name(b.advisor.as_deref()))
                    }
                    "repo" => a.repo.cmp(&b.repo),
                    "timeout" => a.timeout_secs.cmp(&b.timeout_secs),
                    "status" => a.status().0.cmp(b.status().0),
                    "mode" => a.mode().cmp(b.mode()),
                    "next_poll" => {
                        return by_date(poll(a).and_then(|p| p.next), poll(b).and_then(|p| p.next));
                    }
                    "last_poll" => {
                        return by_date(poll(a).and_then(|p| p.last), poll(b).and_then(|p| p.last));
                    }
                    "poll_result" => poll(a).map(|p| p.result).cmp(&poll(b).map(|p| p.result)),
                    "poll_health" => poll(a)
                        .map(|p| (p.health, p.failures))
                        .cmp(&poll(b).map(|p| (p.health, p.failures))),
                    "interval" => a.poll_interval_secs.cmp(&b.poll_interval_secs),
                    "constraint" => {
                        let first = |row: &TaskRow| {
                            self.constraints(&row.id).iter().next().map(|c| c.label())
                        };
                        first(a).cmp(&first(b))
                    }
                    "last" => return by_date(last_at(a), last_at(b)),
                    "checked" => {
                        return by_date(
                            fresh(a).and_then(|d| d.last_checked_at),
                            fresh(b).and_then(|d| d.last_checked_at),
                        );
                    }
                    "due" => {
                        return by_date(
                            fresh(a).and_then(|d| d.last_due_at),
                            fresh(b).and_then(|d| d.last_due_at),
                        );
                    }
                    "omp" => {
                        return by_date(
                            fresh(a).and_then(|d| d.last_omp_at),
                            fresh(b).and_then(|d| d.last_omp_at),
                        );
                    }
                    "success" => {
                        return by_date(
                            fresh(a).and_then(|d| d.last_success_at),
                            fresh(b).and_then(|d| d.last_success_at),
                        );
                    }
                    "unchecked" => {
                        let reason = |row| {
                            fresh(row)
                                .and_then(|data| data.not_checked.first())
                                .map(|issue| issue.explanation())
                        };
                        reason(a).cmp(&reason(b))
                    }
                    _ => return by_date(a.next, b.next),
                })
            });
        }
        rows
    }

    fn sort_column(&self) -> &str {
        if self.column.is_empty() {
            "next"
        } else {
            &self.column
        }
    }

    fn summary(&self) -> ui::Row<()> {
        let mut enabled = 0;
        let mut rescheduled = 0;
        let mut constrained = 0;
        for row in &self.rows {
            enabled += usize::from(row.enabled);
            rescheduled += usize::from(row.rescheduled);
            constrained += usize::from(self.constraints.contains_key(&row.id));
        }
        let stat = |label, title, count: usize, tone, key: &'static str| {
            (
                StatItem::new(label, count.to_string())
                    .title(title)
                    .tone(tone),
                if count > 0 { key } else { "" },
            )
        };
        let warning = |count| {
            if count > 0 {
                Tone::Warning
            } else {
                Tone::Neutral
            }
        };
        layout::summary(
            [
                stat(
                    "All configured tasks",
                    "All configured tasks",
                    self.rows.len(),
                    Tone::Neutral,
                    "summary-tasks-all",
                ),
                stat(
                    "Enabled",
                    "Enabled tasks",
                    enabled,
                    Tone::Success,
                    "summary-tasks-enabled",
                ),
                stat(
                    "Disabled",
                    "Disabled tasks",
                    self.rows.len() - enabled,
                    Tone::Neutral,
                    "summary-tasks-disabled",
                ),
                stat(
                    "Rescheduled",
                    "Tasks with a rescheduled next run",
                    rescheduled,
                    warning(rescheduled),
                    "summary-tasks-rescheduled",
                ),
            ]
            .into_iter()
            .chain(self.live_status.then(|| {
                stat(
                    "Constrained",
                    "Tasks with a live constraint",
                    constrained,
                    warning(constrained),
                    "summary-tasks-constrained",
                )
            })),
        )
    }

    pub fn view(
        &self,
        page: ui::Col<()>,
        f: &Filters,
        now: DateTime<Utc>,
        cols: u32,
    ) -> ui::Col<()> {
        let polling = self.rows.iter().any(|r| r.poll_interval_secs.is_some());
        let compact = (1..100).contains(&cols);
        let rows = self.visible(f);
        let shown = rows.len();
        let total = self.rows.len();
        let repos = Repositories::new(self.rows.iter().map(|r| r.repo.as_str()), &f.repo);
        let mut chips = Vec::new();
        if !f.status.is_empty() {
            chips.push(layout::chip("clear-status", &f.status));
        }
        if !f.repo.is_empty() {
            chips.push(repos.chip("clear-repo", &f.repo));
        }
        let mut selectors = layout::toolbar()
            .child(
                ui::select()
                    .key("status")
                    .label("Configuration")
                    .size(ui::Size::Sm)
                    .value(&f.status)
                    .options(vec![
                        SelectOption::new("", "All"),
                        SelectOption::new("Enabled", "Enabled").group("Configuration"),
                        SelectOption::new("Disabled", "Disabled").group("Configuration"),
                        SelectOption::new("Rescheduled", "Rescheduled").group("Plan"),
                    ]),
            )
            .child(repos.selector("repo", &f.repo));
        if polling || !f.mode.is_empty() || !f.polling.is_empty() {
            selectors = selectors
                .child(
                    ui::select()
                        .key("mode")
                        .label("Mode")
                        .size(ui::Size::Sm)
                        .value(&f.mode)
                        .options(["", "Scheduled", "Polling", "Both"].map(|mode| {
                            SelectOption::new(mode, if mode.is_empty() { "All" } else { mode })
                        })),
                )
                .child(
                    ui::select()
                        .key("polling")
                        .label("Polling")
                        .size(ui::Size::Sm)
                        .value(&f.polling)
                        .options(
                            [
                                "",
                                "Checking",
                                "Waiting",
                                "Not yet checked",
                                "No work",
                                "Work found",
                                "Inconclusive",
                                "Error",
                                "Failing",
                                "Alerting",
                            ]
                            .map(|state| {
                                SelectOption::new(
                                    state,
                                    if state.is_empty() { "All" } else { state },
                                )
                            }),
                        ),
                );
            if !f.mode.is_empty() {
                chips.push(layout::chip("clear-mode", &format!("Mode: {}", f.mode)));
            }
            if !f.polling.is_empty() {
                chips.push(layout::chip(
                    "clear-polling",
                    &format!("Polling: {}", f.polling),
                ));
            }
        }
        if self.live_status {
            selectors = selectors.child(
                ui::select()
                    .key("constraint")
                    .label("Constraints")
                    .size(ui::Size::Sm)
                    .value(&self.constraint_filter)
                    .options(Constraints::options("All")),
            );
            if !self.constraint_filter.is_empty() {
                let label = match self.constraint_filter.as_str() {
                    "constrained" => "Any constraint",
                    label => label,
                };
                chips.push(layout::chip("clear-constraint", label));
            }
        }
        let page = f.toolbar(
            page.child(self.summary()),
            "Search tasks, repos, models and constraints",
            shown,
            total,
            Some(selectors),
            chips,
        );
        let sort = if self.descending {
            Sort::desc(self.sort_column())
        } else {
            Sort::asc(self.sort_column())
        };
        let table = table(true, polling).sort(sort).selected(&f.selected).rows(
            rows.into_iter()
                .map(|row| {
                    let mut cells = row.table_row(Some(&repos));
                    if polling {
                        cells = Poll::cells(
                            row.timing_cells(cells),
                            self.polls.get(&row.id),
                            row.closed_windows(now),
                            now,
                            compact,
                        );
                    }
                    freshness_cells(
                        cells
                            .menu("Open details")
                            .menu("Run now…")
                            .cell("constraint", self.constraints(&row.id).cell())
                            .cell("next", row.next_cell(now, compact))
                            .cell("last", last_cell(self.last_runs.get(&row.id), now, compact))
                            .cell(
                                "model",
                                model_label(row.model.as_deref(), row.thinking.as_deref()),
                            )
                            .cell("advisor", model_name(row.advisor.as_deref())),
                        self.freshness.get(&row.id),
                        now,
                        compact,
                    )
                })
                .collect::<Vec<_>>(),
        );
        let mut page = layout::results(
            page,
            f.table(table),
            shown,
            total,
            "No tasks configured",
            "No matching tasks",
            Icon::ListChecks,
        );
        if !self.live_status && shown > 0 {
            page = page.child(layout::empty(
                "Current constraints unavailable while offline",
                Icon::Info,
                "",
            ));
        }
        page
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeDelta;

    fn row(id: &str) -> TaskRow {
        TaskRow {
            id: id.into(),
            description: String::new(),
            enabled: true,
            timeout_secs: 60,
            max_unchecked_secs: None,
            has_schedule: true,
            poll_interval_secs: None,
            poll_windows: None,
            tz: chrono_tz::UTC,
            next: None,
            label: "never".into(),
            rescheduled: false,
            model: None,
            thinking: None,
            advisor: None,
            repo: "/repo".into(),
            timeout: "1m".into(),
        }
    }

    #[test]
    fn freshness_reuse_reads_only_the_rows_whose_inputs_changed() {
        use crate::store::timeline::testing::launched;
        use serde_json::json;

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(
            Some(dir.path().join("config.toml")),
            Some(dir.path().into()),
        )
        .unwrap();
        let mut store = Store::open(&paths.database).unwrap();
        let now = "2026-12-01T12:00:00Z".parse::<DateTime<Utc>>().unwrap();
        let next = now + TimeDelta::hours(1);
        let mut rows = [row("rescheduled"), row("one-off"), row("poll")];
        rows[0].next = Some(next);
        rows[0].rescheduled = true;
        rows[0].max_unchecked_secs = Some(3600);
        rows[2].has_schedule = false;
        rows[2].poll_interval_secs = Some(300);
        let checked = now - TimeDelta::hours(2);
        let mut status = json!({
            "config": paths.config, "state_dir": paths.state_dir, "config_error": null,
            "task_config_errors": {}, "freshness": {}, "freshness_inputs": {}
        });
        for (index, task) in rows.iter().enumerate() {
            let at = checked + TimeDelta::minutes(index as i64);
            store
                .save(&launched(&task.id, &task.id, at, 10), "finished")
                .unwrap();
            status["freshness_inputs"][&task.id] = json!({
                "enabled": true, "max_unchecked_secs": task.max_unchecked_secs, "next": task.next
            });
            status["freshness"][&task.id] = json!(Freshness {
                last_checked_at: Some(at - TimeDelta::days(1)),
                overdue_at: (index == 0).then_some(now),
                unfulfilled: index == 1,
                ..Default::default()
            });
        }
        let read = |status: &Value, expected: &[&str]| {
            let mut reads = Vec::new();
            let data = collect_freshness(
                &rows,
                freshness::Reported::from_status(&paths, status),
                |row| {
                    reads.push(row.id.clone());
                    row.local_freshness(Some(&store), now)
                },
            )
            .unwrap();
            assert_eq!(reads, expected);
            for (index, task) in rows.iter().enumerate() {
                let at = checked + TimeDelta::minutes(index as i64);
                let expected_at = if expected.contains(&task.id.as_str()) {
                    at + TimeDelta::seconds(10)
                } else {
                    at - TimeDelta::days(1)
                };
                assert_eq!(data[&task.id].last_checked_at, Some(expected_at));
            }
            data
        };

        let matched = read(&status, &[]);
        let rescheduled = &matched["rescheduled"];
        assert!(!freshness::label(rescheduled, now - TimeDelta::seconds(1)).contains("Overdue"));
        assert!(freshness::label(rescheduled, now).contains("Overdue"));
        assert!(matched["one-off"].unfulfilled);
        assert!(!matched["poll"].unfulfilled);

        for (field, changed) in [
            ("enabled", json!(false)),
            ("max_unchecked_secs", json!(60)),
            ("next", json!(null)),
            ("next", json!(next + TimeDelta::minutes(5))),
        ] {
            let mut different = status.clone();
            different["freshness_inputs"]["rescheduled"][field] = changed;
            read(&different, &["rescheduled"]);
        }
        for field in ["next", "max_unchecked_secs"] {
            let mut missing = status.clone();
            missing["freshness_inputs"]["poll"]
                .as_object_mut()
                .unwrap()
                .remove(field);
            read(&missing, &["poll"]);
        }
        let mut changed = status.clone();
        changed["freshness_inputs"]["one-off"]["next"] = json!(next);
        read(&changed, &["one-off"]);
        changed["freshness_inputs"]
            .as_object_mut()
            .unwrap()
            .remove("one-off");
        read(&changed, &["one-off"]);
        let mut mixed = status.clone();
        mixed["task_config_errors"]["poll"] = json!("invalid task");
        read(&mixed, &["poll"]);
        mixed["freshness"]["one-off"]["last_checked_at"] = json!("not a date");
        read(&mixed, &["one-off", "poll"]);
        let mut missing = status.clone();
        missing["freshness"]
            .as_object_mut()
            .unwrap()
            .remove("one-off");
        read(&missing, &["one-off"]);
        let all = ["rescheduled", "one-off", "poll"];
        for field in ["config", "state_dir", "config_error"] {
            let mut unrelated = status.clone();
            unrelated[field] = json!("different");
            read(&unrelated, &all);
        }
        status.as_object_mut().unwrap().remove("freshness_inputs");
        read(&status, &all);
        read(&Value::Null, &all);
    }

    #[test]
    fn tasks_are_available_before_the_database_has_been_created() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths {
            config: dir.path().join("config.toml"),
            state_dir: dir.path().to_owned(),
            socket: dir.path().join("daemon.sock"),
            database: dir.path().join("state.sqlite3"),
            runs_dir: dir.path().join("runs"),
        };
        let mut tasks = Tasks::default();
        tasks
            .load(vec![row("before-first-run")], &paths, None)
            .unwrap();

        assert!(!paths.database.exists());
        assert_eq!(tasks.visible(&Filters::default())[0].id, "before-first-run");
    }

    #[test]
    fn a_rescheduled_task_is_still_enabled_and_can_be_filtered_separately() {
        let now = "2026-12-01T00:00:00Z".parse::<DateTime<Utc>>().unwrap();
        let mut retry = row("retry-task");
        retry.next = Some(now + TimeDelta::minutes(30));
        retry.rescheduled = true;
        retry.label = "2026-12-01T00:30:00Z (rescheduled)".into();
        let tasks = Tasks {
            rows: vec![retry, row("regular-task")],
            ..Tasks::default()
        };
        let mut f = Filters::default();

        f.status = "Enabled".into();
        assert!(tasks.visible(&f).iter().any(|r| r.id == "retry-task"));

        f.status = "Rescheduled".into();
        let visible = tasks.visible(&f);
        assert_eq!(
            visible.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            ["retry-task"]
        );
        let text = View::new()
            .main(tasks.view(ui::col(), &f, now, 180))
            .plain(180);
        assert!(text.lines().any(|line| {
            line.contains("retry-task") && line.contains("Enabled") && line.contains("Rescheduled")
        }));
    }

    #[test]
    fn the_interactive_table_keeps_next_run_at_least_as_long_as_constraints() {
        let view = View::new().main(table(true, true));
        let json = view.regions()[0].unwrap().to_json();
        let columns = json["p"]["cols"].as_array().unwrap();
        let priority = |id: &str| {
            columns.iter().find(|col| col["id"] == id).unwrap()["priority"]
                .as_f64()
                .unwrap()
        };
        assert!(priority("next") >= priority("constraint"));
        assert!(priority("next_poll") > priority("constraint"));
        assert!(priority("poll_result") > priority("model"));
    }

    #[test]
    fn polling_is_separate_from_runs_and_last_check() {
        let mut only = row("only");
        only.poll_interval_secs = Some(60);
        only.has_schedule = false;
        let mut both = row("both");
        both.poll_interval_secs = Some(120);
        let mut tasks = Tasks {
            rows: vec![row("scheduled"), only, both],
            column: "next_poll".into(),
            ..Default::default()
        };
        tasks.update_status(&serde_json::json!({"polling": {
            "only": {"next_check_at":"2026-12-01T11:01:00Z", "last_result":"error", "consecutive_errors":3, "last_checked_at":"2026-12-01T10:58:00Z"},
            "both": {"next_check_at":"2026-12-01T11:02:00Z", "checking":true, "last_result":"work", "last_checked_at":"2026-12-01T11:00:00Z"}
        }}));
        let mut f = Filters::default();
        for (descending, expected) in [
            (false, ["only", "both", "scheduled"]),
            (true, ["both", "only", "scheduled"]),
        ] {
            tasks.descending = descending;
            assert_eq!(
                tasks
                    .visible(&f)
                    .into_iter()
                    .map(|r| r.id.as_str())
                    .collect::<Vec<_>>(),
                expected
            );
        }
        f.mode = "Polling".into();
        f.polling = "Checking".into();
        assert!(tasks.visible(&f).is_empty());
        f.polling = "Error".into();
        assert_eq!(tasks.visible(&f)[0].id, "only");
        let now = "2026-12-01T11:00:00Z".parse().unwrap();
        let text = View::new()
            .main(tasks.view(ui::col(), &f, now, 400))
            .plain(400);
        assert!(
            text.contains("Error × 3")
                && text.contains("Last poll result")
                && text.contains("Last check"),
            "{text}"
        );
        f.mode = "Both".into();
        f.polling = "Checking".into();
        let text = View::new()
            .main(tasks.view(ui::col(), &f, now, 400))
            .plain(400);
        assert!(
            text.contains("Checking") && text.contains("Work found"),
            "{text}"
        );
    }

    #[test]
    fn poll_health_and_a_closed_window_show_beside_the_next_allowed_check() {
        let now: DateTime<Utc> = "2026-12-05T11:00:00Z".parse().unwrap();
        let mut windowed = row("windowed");
        windowed.poll_interval_secs = Some(60);
        // 2026-12-05 is a Saturday.
        windowed.poll_windows = Some(
            serde_json::from_value(
                serde_json::json!([{"days":["MO"], "start":"09:00", "end":"18:00"}]),
            )
            .unwrap(),
        );
        let mut failing = row("failing");
        failing.poll_interval_secs = Some(60);
        let mut tasks = Tasks {
            rows: vec![windowed, failing],
            ..Default::default()
        };
        tasks.update_status(&serde_json::json!({"polling": {
            "windowed": {"next_check_at":"2026-12-07T09:00:00Z", "health":"alerting",
                "waiting":"Outside poll window",
                "consecutive_failures":4, "alert_reason":"consecutive_failures"},
            "failing": {"next_check_at":"2026-12-05T11:01:00Z", "health":"failing",
                "consecutive_failures":2}
        }}));
        let mut f = Filters::default();
        let text = View::new()
            .main(tasks.view(ui::col(), &f, now, 400))
            .plain(400);
        for expected in ["Poll health", "Closed · ", "Failing × 2"] {
            assert!(text.contains(expected), "{expected}: {text}");
        }
        let line = |id: &str| text.lines().find(|line| line.contains(id)).unwrap();
        assert!(line("windowed").contains("Alerting"), "{text}");
        assert!(!line("failing").contains("Closed"), "{text}");
        let next = "2026-12-07T09:00:00Z".parse().unwrap();
        assert!(
            line("windowed").contains(&calendar_time(next, now)),
            "{text}"
        );
        let narrow = View::new()
            .main(tasks.view(ui::col(), &f, now, 90))
            .plain(90);
        assert!(narrow.contains("Closed · in 1d"), "{narrow}");
        f.polling = "Alerting".into();
        assert_eq!(tasks.visible(&f)[0].id, "windowed");
        assert_eq!(tasks.visible(&f).len(), 1);
    }

    #[test]
    fn live_constraints_combine_with_config_filters_and_are_cleared_offline() {
        let mut off = row("disabled-task");
        off.enabled = false;
        let mut tasks = Tasks {
            rows: vec![row("reply-task"), row("other-task"), off],
            ..Tasks::default()
        };
        tasks.update_status(&serde_json::json!({
            "budgets": {"reply-task": {"state": "checking"}, "disabled-task": {"state": "checking"}},
            "runs": [
                {"task_id": "reply-task", "status": "attention", "auto_clear_candidate": false},
                {"task_id": "other-task", "status": "attention", "released": true}
            ]
        }));
        let mut f = Filters::default();
        f.status = "Enabled".into();
        for reason in ["Checking budget", "Needs reply"] {
            tasks.set_constraint_filter(reason);
            let visible = tasks.visible(&f);
            assert_eq!(
                visible.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
                ["reply-task"]
            );
        }
        let now = "2026-12-01T00:00:00Z".parse().unwrap();
        let view = |tasks: &Tasks| View::new().main(tasks.view(ui::col(), &f, now, 180));
        let online_view = view(&tasks);
        let online = online_view.plain(180);
        assert!(
            online.lines().any(|line| {
                line.contains("reply-task")
                    && line.contains("Enabled")
                    && line.contains("Needs reply +1")
                    && !line.contains("Checking budget")
            }),
            "{online}"
        );
        let json = online_view.regions()[0].unwrap().to_json();
        let table = json["c"]
            .as_array()
            .unwrap()
            .iter()
            .find(|child| child["k"] == "table")
            .unwrap();
        let reply = table["p"]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == "reply-task")
            .unwrap();
        assert_eq!(
            reply["cells"]["constraint"]["title"],
            "Needs reply · Checking budget"
        );

        tasks.update_status(&Value::Null);
        let offline = view(&tasks).plain(180);
        assert!(
            offline.contains("other-task") && offline.contains("unavailable while offline"),
            "{offline}"
        );
        assert!(
            !offline.contains("Checking budget") && !offline.contains("Needs reply"),
            "{offline}"
        );
    }

    #[test]
    fn last_run_sort_follows_displayed_segment_time_and_keeps_missing_runs_last() {
        let at = "2026-12-01T00:00:00Z".parse::<DateTime<Utc>>().unwrap();
        let mut tasks = Tasks {
            rows: vec![row("unrun"), row("newer"), row("resumed")],
            column: "last".into(),
            last_runs: HashMap::from([
                (
                    "resumed".into(),
                    LatestRun {
                        created_at: at,
                        started_at: Some(at + TimeDelta::hours(2)),
                        status: "working".into(),
                    },
                ),
                (
                    "newer".into(),
                    LatestRun {
                        created_at: at + TimeDelta::hours(1),
                        started_at: None,
                        status: "queued".into(),
                    },
                ),
            ]),
            ..Tasks::default()
        };
        let f = Filters::default();

        for (descending, expected) in [
            (false, ["newer", "resumed", "unrun"]),
            (true, ["resumed", "newer", "unrun"]),
        ] {
            tasks.descending = descending;
            let ids: Vec<_> = tasks
                .visible(&f)
                .into_iter()
                .map(|row| row.id.as_str())
                .collect();
            assert_eq!(ids, expected);
        }
    }
}
