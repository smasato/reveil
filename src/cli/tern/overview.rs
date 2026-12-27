use super::{
    EMPTY, Filters,
    attention::{self, Category},
    checks, dashboard_config, freshness, items, layout, lists, model_label, operations,
    resources::{self, Constraints},
    run_tone, status_label,
    tasks::poll_alert,
    time_cell, timestamp,
    upcoming::{Occurrence, Upcoming},
    workers,
};
use crate::{cli, paths::Paths, store::Store};
use chrono::{DateTime, TimeDelta, Utc};
use eyre::Result;
use serde_json::Value;
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap},
};
use tern_sdk::ui::{self, Column, Icon, StatItem, TableRow, TextCell, Tone};

const OUTCOME_WINDOW: TimeDelta = TimeDelta::days(1);
pub(super) const FOLLOW_UP_CARD: &str = "pending-follow-ups";
pub(super) const UNCHECKED_CARD: &str = "overview-freshness";
pub(super) const WATCH_HEADING: &str = "heading";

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
    /// The other machines that enabled tasks prefer.
    workers: BTreeSet<String>,
    counts: HashMap<String, i64>,
    history_error: Option<String>,
}

struct TaskSettings {
    enabled: bool,
    model: Option<String>,
}

/// The link target isn't the row identity. Several reservations can point to
/// the same run, and a task may also have a row outside the watch lists.
#[derive(Clone, Copy)]
pub(super) enum WatchRow<'a> {
    FollowUp(&'a str),
    Unchecked(&'a str),
}

impl<'a> WatchRow<'a> {
    // A leading colon cannot occur in a task, occurrence or time-prefixed run ID.
    const FOLLOW_UP_PREFIX: &str = ":follow-up:";
    const UNCHECKED_PREFIX: &str = ":unchecked:";
    const NODE_PREFIX: &str = "row-";

    fn from_selection(key: &'a str) -> Option<Self> {
        if let Some(id) = key.strip_prefix(Self::FOLLOW_UP_PREFIX) {
            Some(Self::FollowUp(id))
        } else {
            key.strip_prefix(Self::UNCHECKED_PREFIX)
                .map(Self::Unchecked)
        }
    }

    fn id(self) -> &'a str {
        match self {
            Self::FollowUp(id) | Self::Unchecked(id) => id,
        }
    }

    fn prefix(self) -> &'static str {
        match self {
            Self::FollowUp(_) => Self::FOLLOW_UP_PREFIX,
            Self::Unchecked(_) => Self::UNCHECKED_PREFIX,
        }
    }

    fn matches(self, key: &str) -> bool {
        key.strip_prefix(self.prefix()) == Some(self.id())
    }

    fn card(self) -> &'static str {
        match self {
            Self::FollowUp(_) => FOLLOW_UP_CARD,
            Self::Unchecked(_) => UNCHECKED_CARD,
        }
    }

    fn push_node_key(self, key: &mut String) {
        key.push_str(Self::NODE_PREFIX);
        // Dots separate Tern node path components, not characters of the task ID.
        key.extend(self.id().chars().map(|c| if c == '.' { ':' } else { c }));
    }

    pub fn node_key(self) -> String {
        let mut key = String::with_capacity(Self::NODE_PREFIX.len() + self.id().len());
        self.push_node_key(&mut key);
        key
    }

    pub fn marker(self, filters: &Filters) -> Option<ui::Badge<()>> {
        self.matches(&filters.selected)
            .then(|| ui::badge("Selected").tone(Tone::Accent))
    }
}

pub(super) fn watch_anchor(key: &str, split: bool) -> Option<String> {
    let row = WatchRow::from_selection(key)?;
    let root = if split {
        "main.browser.list."
    } else {
        "main.body."
    };
    let section = row.card();
    let mut path = String::with_capacity(
        root.len()
            + section.len()
            + WatchRow::NODE_PREFIX.len()
            + row.id().len()
            + WATCH_HEADING.len()
            + 2,
    );
    path.push_str(root);
    path.push_str(section);
    path.push('.');
    row.push_node_key(&mut path);
    // Even if the full row cannot fit in the viewport, show its selection marker.
    path.push('.');
    path.push_str(WATCH_HEADING);
    Some(path)
}

#[derive(Clone, Copy)]
enum Selectable<'a> {
    Watch(WatchRow<'a>),
    Table(&'a str),
}

impl<'a> Selectable<'a> {
    fn matches(self, key: &str) -> bool {
        match self {
            Self::Watch(row) => row.matches(key),
            Self::Table(id) => id == key,
        }
    }

    fn key(self) -> Cow<'a, str> {
        match self {
            Self::Watch(row) => Cow::Owned(format!("{}{}", row.prefix(), row.id())),
            Self::Table(id) => Cow::Borrowed(id),
        }
    }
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

pub(super) fn run_matches(status: &Value, run: &Value, f: &Filters) -> bool {
    let constraints = resources::run_constraints(status, run);
    let state = run["status"].as_str().unwrap_or_default();
    constraints.matches(&f.status)
        && (f.matches(
            [
                "task_id",
                "id",
                "branch",
                "repo",
                "summary",
                "status",
                "preflight",
            ]
            .into_iter()
            .filter_map(|key| run[key].as_str()),
        ) || (state.contains('_') && f.matches([status_label(state).as_str()]))
            || f.matches(workers::names(run))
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

fn polling_summary(status: &Value, now: DateTime<Utc>) -> Option<ui::Row<()>> {
    let polls = status["polling"]
        .as_object()
        .filter(|map| !map.is_empty())?;
    let mut checking = 0;
    let mut errors = 0;
    let mut alerts = 0;
    let mut failing = 0;
    let mut next = None;
    for (id, poll) in polls {
        errors += usize::from(poll["last_result"] == "error");
        alerts += usize::from(poll["health"] == "alerting");
        failing += usize::from(poll["health"] == "failing");
        if poll["checking"] == true {
            checking += 1;
        } else if (poll["waiting"].is_null()
            || poll["waiting"] == crate::store::poll::OUTSIDE_WINDOW)
            && let Some(at) = timestamp(&poll["next_check_at"])
            && next.is_none_or(|(time, _)| at < time)
        {
            next = Some((at, id));
        }
    }
    let next = match next {
        Some((at, task)) => StatItem::new("Next poll", super::relative(at, now))
            .sub(task.as_str())
            .title(super::local_time_tz(at)),
        None => StatItem::new("Next poll", EMPTY),
    };
    let mut alerting = StatItem::new("Poll alerts", alerts.to_string())
        .title("Polling tasks past a failure or unchecked threshold")
        .tone(if alerts > 0 {
            Tone::Error
        } else {
            Tone::Neutral
        });
    if failing > 0 {
        alerting = alerting.sub(format!("{failing} failing"));
    }
    let items = [
        StatItem::new("Polling tasks", polls.len().to_string())
            .title("All configured polling tasks"),
        StatItem::new("Checking", checking.to_string()),
        StatItem::new("Poll errors", errors.to_string()).tone(if errors > 0 {
            Tone::Error
        } else {
            Tone::Neutral
        }),
        alerting,
        next,
    ];
    Some(layout::summary(items.map(|item| (item, ""))).key("overview-polling"))
}

/// Tasks whose polling passed a notification threshold, with the daemon's reason.
fn polling_alerts(status: &Value) -> Option<ui::Card<()>> {
    let mut alerts = status["polling"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, poll)| poll["health"] == "alerting")
        .peekable();
    alerts.peek()?;
    let mut details = ui::kv();
    for (task, poll) in alerts {
        details = details.item(
            task.as_str(),
            poll_alert(poll).unwrap_or_else(|| "Alerting".into()),
        );
    }
    Some(
        layout::card("Polling alerts", Icon::Warn)
            .key("overview-polling-alerts")
            .child(details),
    )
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
                data.workers = config
                    .tasks
                    .values()
                    .filter(|task| task.enabled)
                    .flat_map(|task| &task.workers)
                    .filter(|id| Some(*id) != config.settings.worker_id.as_ref())
                    .cloned()
                    .collect();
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

    fn constrained_task(&self, status: &Value, f: &Filters, now: DateTime<Utc>, id: &str) -> bool {
        let now = self.observed_at.unwrap_or(now);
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

    fn selectable<'a>(
        &'a self,
        status: &'a Value,
        f: &'a Filters,
        now: DateTime<Utc>,
    ) -> impl Iterator<Item = Selectable<'a>> {
        let runs = items(&status["runs"]);
        let run_ids = Group::ALL.into_iter().flat_map(move |group| {
            runs.iter()
                .filter(move |run| Group::of(run) == Some(group) && run_matches(status, run, f))
                .filter_map(|run| run["id"].as_str())
        });
        let constrained =
            std::iter::once_with(move || schedule_tasks(status, self.observed_at.unwrap_or(now)))
                .flatten()
                .filter_map(move |(id, constraints)| {
                    (self.settings.contains_key(id) && self.task_matches(id, constraints, f))
                        .then_some(id)
                });
        checks::rows(status, f)
            .flatten()
            .map(|check| Selectable::Watch(WatchRow::FollowUp(check.reservation)))
            .chain(
                freshness::rows(status, now, f)
                    .flatten()
                    .map(|(id, _)| Selectable::Watch(WatchRow::Unchecked(id))),
            )
            .chain(
                run_ids
                    .chain(constrained)
                    .chain(self.upcoming(f).map(|r| r.id.as_str()))
                    .map(Selectable::Table),
            )
    }

    pub(super) fn move_selection<'a>(
        &'a self,
        status: &'a Value,
        f: &'a Filters,
        now: DateTime<Utc>,
        step: isize,
    ) -> Cow<'a, str> {
        let mut rows = self.selectable(status, f, now);
        let Some(first) = rows.next() else {
            return Cow::Borrowed("");
        };
        if f.selected.is_empty() {
            return first.key();
        }
        let mut current = first;
        let mut previous = first;
        while !current.matches(&f.selected) {
            previous = current;
            let Some(next) = rows.next() else {
                return first.key();
            };
            current = next;
        }
        let next = match step {
            -1 => previous,
            1 => rows.next().unwrap_or(current),
            _ => current,
        };
        if next.matches(&f.selected) {
            Cow::Borrowed(&f.selected)
        } else {
            next.key()
        }
    }

    pub(super) fn task_row<'a>(
        &'a self,
        status: &Value,
        f: &Filters,
        now: DateTime<Utc>,
        id: &'a str,
    ) -> Option<(&'a str, Option<DateTime<Utc>>)> {
        match WatchRow::from_selection(id) {
            Some(WatchRow::Unchecked(task)) => {
                freshness::matches_task(status, now, f, task).then_some((task, None))
            }
            Some(WatchRow::FollowUp(_)) => None,
            None if self.constrained_task(status, f, now, id) => Some((id, None)),
            None => self
                .upcoming(f)
                .find(|row| row.id == id)
                .map(|row| (row.task.as_str(), Some(row.at))),
        }
    }

    pub(super) fn run_row<'a>(
        &self,
        status: &'a Value,
        f: &Filters,
        now: DateTime<Utc>,
        id: &str,
    ) -> Option<&'a str> {
        match WatchRow::from_selection(id) {
            Some(WatchRow::FollowUp(reservation)) => {
                checks::matching_source(status, f, reservation)
            }
            Some(WatchRow::Unchecked(_)) => None,
            None => {
                if self.task_row(status, f, now, id).is_some() {
                    return None;
                }
                items(&status["runs"])
                    .iter()
                    .find(|run| {
                        run["id"] == id && Group::of(run).is_some() && run_matches(status, run, f)
                    })
                    .and_then(|run| run["id"].as_str())
            }
        }
    }

    pub(super) fn selected_check<'a>(&self, status: &'a Value, id: &str) -> Option<&'a Value> {
        let WatchRow::FollowUp(reservation) = WatchRow::from_selection(id)? else {
            return None;
        };
        checks::reservation(status, reservation)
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
        } else if let Some(cell) = resources::preflight_state_cell(run) {
            cell
        } else {
            TextCell::new(status_label(state)).dot(run_tone(state))
        };
        let since = timestamp(&run["started_at"]).or_else(|| timestamp(&run["created_at"]));
        let row = TableRow::new(run["id"].as_str().unwrap_or_default())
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
            );
        match workers::cell(run) {
            Some(worker) => row.cell("worker", worker),
            None => row,
        }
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
            let table = ui::table()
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
                );
            if runs.iter().any(|run| workers::names(run).next().is_some()) {
                table.col(Column::new("worker", "Machine").priority(3.7))
            } else {
                table
            }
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
        let checks = checks::panel(status, now, f, online);
        let freshness = freshness::panel(status, now, f);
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
                    if !online {
                        stat = stat.sub(scope);
                    } else if count > 0 {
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
                ),
                if self.enabled > 0 {
                    "summary-overview-enabled"
                } else {
                    ""
                },
            )
        });
        let metrics = ui::col()
            .role("overview-metrics")
            .child(layout::summary(summary.chain(enabled)))
            .children(online.then(|| polling_summary(status, now)).flatten());
        page = f.toolbar(
            page.child(metrics),
            "Search runs, tasks, machines and constraints",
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
            .children(online.then(|| polling_alerts(status)).flatten())
            .children(operations::dispatch_suspensions(status, now, online))
            .children(if online {
                operations::task_config_errors(status)
            } else {
                operations::task_config_error_card(
                    self.task_config_errors
                        .iter()
                        .map(|(task, reason)| (task.as_str(), reason.as_str())),
                )
            });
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
        // Cached reports would pass off old connections as current.
        if online {
            page = page.children(workers::card(status, &self.workers, now));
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
                .end(layout::card_link("View in Schedule", "all-schedule"));
            page = page.child(if plans.is_empty() {
                card.child(layout::empty("No upcoming runs", Icon::Clock, ""))
            } else {
                card.meta(format!("{} / {} shown", plans.len(), self.schedule.len()))
                    .child(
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
    fn next_poll_omits_attempts_in_progress_or_blocked() {
        let now = "2026-12-13T12:00:00Z".parse().unwrap();
        let status = json!({"polling":{
            "busy": {"checking":true,"next_check_at":"2026-12-13T11:00:00Z"},
            "paused": {"waiting":"Task locked","next_check_at":"2026-12-13T11:30:00Z"},
            "later": {"next_check_at":"2026-12-13T12:03:00Z"},
            "retry": {"waiting":"Outside poll window","next_check_at":"2026-12-13T12:02:00Z","last_result":"error"}
        }});
        let text = View::new()
            .main(polling_summary(&status, now).unwrap())
            .plain(200);
        for label in [
            "Polling tasks: 4",
            "Checking: 1",
            "Poll errors: 1",
            "Poll alerts: 0",
            "retry",
        ] {
            assert!(text.contains(label), "{text}");
        }
        assert!(polling_summary(&json!({}), now).is_none());
    }

    #[test]
    fn poll_alerts_count_and_name_only_the_tasks_past_a_threshold() {
        let now = "2026-12-13T12:00:00Z".parse().unwrap();
        let status = json!({"polling":{
            "stuck": {"health":"alerting","alert_reason":"consecutive_failures",
                "consecutive_failures":5},
            "stale": {"health":"alerting","alert_reason":"unchecked","unchecked_secs":7200},
            "flaky": {"health":"failing","consecutive_failures":2},
            "fine": {"health":"healthy"}
        }});
        let text = View::new()
            .main(
                ui::col()
                    .child(polling_summary(&status, now).unwrap())
                    .children(polling_alerts(&status)),
            )
            .plain(200);
        for expected in ["Poll alerts: 2", "1 failing", "Polling alerts"] {
            assert!(text.contains(expected), "{expected}: {text}");
        }
        for (task, reason) in [
            ("stuck", "5 consecutive failures"),
            ("stale", "No conclusive poll for 2h"),
        ] {
            assert!(
                text.lines()
                    .any(|line| line.contains(task) && line.contains(reason)),
                "{task}: {text}"
            );
        }
        assert!(!text.contains("flaky") && !text.contains("fine"), "{text}");
        assert!(polling_alerts(&json!({"polling":{"fine":{"health":"healthy"}}})).is_none());
    }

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
            ("overview-upcoming", "1 / 1 shown"),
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
        assert_eq!(overview.move_selection(&status, &f, now, 0), "report");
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
        assert_eq!(overview.move_selection(&status, &f, now, 0), "deploy");
        assert_eq!(
            overview.task_row(&status, &f, now, "deploy"),
            Some(("deploy", None))
        );
        assert_eq!(overview.task_row(&status, &f, now, "expired"), None);
        assert_eq!(overview.task_row(&Value::Null, &f, now, "deploy"), None);
    }

    #[test]
    fn watch_selection_tracks_reservations_and_follows_visible_section_order() {
        let now = DateTime::UNIX_EPOCH;
        let expires = now + TimeDelta::hours(2);
        let task = "review.watch-run-docs";
        let mut status = json!({
            "follow_ups": [
                {"task_id": task, "key": "ci", "source_run": "build.1", "reservation": "a", "expires_at": expires},
                {"task_id": task, "key": "docs", "source_run": "build.2", "reservation": "b", "expires_at": expires,
                 "wait": {"kind": "task_lock", "reason": "Blocked by docs", "blockers": ["build.1"]}},
            ],
            "freshness": {
                (task): crate::store::freshness::Freshness {
                    unfulfilled: true, unchecked_since: Some(now), ..Default::default()
                }
            },
            "runs": [{"id": "build.1", "task_id": task, "status": "working"}]
        });
        let overview = Overview::default();
        let mut f = Filters::default();
        let step = |f: &mut Filters, status: &Value, delta| {
            f.selected = overview.move_selection(status, f, now, delta).into_owned();
        };

        step(&mut f, &status, 0);
        assert_eq!(
            overview.run_row(&status, &f, now, &f.selected),
            Some("build.1")
        );
        assert_eq!(overview.task_row(&status, &f, now, &f.selected), None);
        step(&mut f, &status, 1);
        assert_eq!(
            overview.run_row(&status, &f, now, &f.selected),
            Some("build.2")
        );
        let docs_selection = f.selected.clone();
        let text = View::new()
            .main(overview.view(ui::col(), &status, &f, now, true))
            .plain(160);
        assert!(
            text.lines()
                .any(|line| line.contains(" · docs") && line.contains("Selected")),
            "{text}"
        );

        step(&mut f, &status, 1);
        assert_eq!(
            overview.task_row(&status, &f, now, &f.selected),
            Some((task, None))
        );
        let doc = tern_sdk::reconcile::Doc::from_view(layout::screen(
            ui::col(),
            overview.view(ui::col(), &status, &f, now, true),
        ))
        .unwrap();
        let target = watch_anchor(&f.selected, false).unwrap();
        let watch = doc.regions()[0].as_ref().unwrap().children()[0]
            .children()
            .iter()
            .find(|node| node.props().get("key").and_then(Value::as_str) == Some(UNCHECKED_CARD))
            .unwrap();
        let heading = watch
            .children()
            .iter()
            .flat_map(|row| row.children())
            .find(|heading| heading.id() == target)
            .unwrap();
        assert!(
            heading
                .children()
                .iter()
                .any(|node| { node.kind() == "badge" && node.props()["text"] == "Selected" })
        );
        step(&mut f, &status, 1);
        assert_eq!(f.selected, "build.1");
        step(&mut f, &status, -1);
        assert_eq!(
            overview.task_row(&status, &f, now, &f.selected),
            Some((task, None))
        );

        f.selected = docs_selection;
        status["follow_ups"].as_array_mut().unwrap().swap(0, 1);
        step(&mut f, &status, 0);
        assert_eq!(
            overview.run_row(&status, &f, now, &f.selected),
            Some("build.2")
        );
        f.set_text("Blocked by docs");
        f.status = "constrained".into();
        step(&mut f, &status, 1);
        assert_eq!(
            overview.run_row(&status, &f, now, &f.selected),
            Some("build.2")
        );
        assert_eq!(overview.run_row(&status, &f, now, "build.1"), None);

        // A refresh can replace a reservation while reusing both its task and check key.
        status["follow_ups"][0]["reservation"] = json!("replacement");
        status["follow_ups"][0]["source_run"] = json!("build.3");
        assert_eq!(overview.run_row(&status, &f, now, &f.selected), None);
        assert!(overview.selected_check(&status, &f.selected).is_none());
        step(&mut f, &status, 0);
        assert_eq!(
            overview.run_row(&status, &f, now, &f.selected),
            Some("build.3")
        );
        f.set_text("Unfulfilled");
        step(&mut f, &status, 0);
        assert!(f.selected.is_empty());
        f.status.clear();
        step(&mut f, &status, 0);
        assert_eq!(
            overview.task_row(&status, &f, now, &f.selected),
            Some((task, None))
        );
    }

    #[test]
    fn running_and_queued_names_each_worker_when_known() {
        let now = "2026-12-13T12:00:00Z".parse().unwrap();
        let overview = Overview::default();
        let render = |runs: Value| {
            View::new()
                .main(overview.view(
                    ui::col(),
                    &json!({"runs": runs}),
                    &Filters::default(),
                    now,
                    true,
                ))
                .plain(160)
        };
        let text = render(json!([
            {"id": "a", "task_id": "lent", "status": "working", "worker_id": "studio"},
            {"id": "b", "task_id": "local", "status": "working", "worker_id": "mini"},
            {"id": "c", "task_id": "pinned", "status": "queued", "requested_worker": "studio"},
            {"id": "d", "task_id": "open", "status": "queued"},
        ]));
        let row = |task: &str| text.lines().find(|line| line.contains(task)).unwrap();
        assert!(text.contains("Machine"), "{text}");
        assert!(row("lent").contains("studio"), "{text}");
        assert!(row("local").contains("mini"), "{text}");
        assert!(row("pinned").contains("studio (requested)"), "{text}");
        let mut f = Filters::default();
        f.set_text("studio");
        assert!(run_matches(
            &Value::Null,
            &json!({"worker_id": "studio"}),
            &f
        ));
        assert!(!run_matches(
            &Value::Null,
            &json!({"worker_id": "mini"}),
            &f
        ));
        assert!(
            !row("open").contains("studio") && !row("open").contains("mini"),
            "{text}"
        );

        let single = render(json!([{"id": "a", "task_id": "local", "status": "working"}]));
        assert!(
            single.contains("local") && !single.contains("Machine"),
            "{single}"
        );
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
