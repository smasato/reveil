//! Task constraints, budget accounts and queue capacity reported by the daemon.

use super::{
    EMPTY, attention::Category, calendar_time, format_duration, format_usd, items, local_time,
    local_time_tz, relative, status_label, timestamp,
};
use chrono::{DateTime, Datelike, Days, TimeDelta, TimeZone, Utc};
use chrono_tz::{GapInfo, Tz};
use serde_json::Value;
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap},
};
use tern_sdk::{
    Node,
    ui::{self, Cell, Column, Icon, MeterCell, SelectOption, TableRow, TextCell, Tone},
};

#[derive(Clone, Copy)]
pub(super) enum Constraint {
    BudgetReached,
    Run(Category),
    BudgetChecking,
    Deferred,
    UsageLow,
    Stopping,
    PreflightRunning,
    QueueBlocked,
}

impl Constraint {
    const ALL: [Self; 15] = [
        Self::BudgetReached,
        Self::Run(Category::NeedsRecovery),
        Self::Run(Category::NeedsApproval),
        Self::Run(Category::NeedsReply),
        Self::Run(Category::CheckUnavailable),
        Self::Run(Category::ManualReview),
        Self::Run(Category::PrClosed),
        Self::Run(Category::WaitingForMerge),
        Self::Run(Category::Unclassified),
        Self::BudgetChecking,
        Self::Deferred,
        Self::UsageLow,
        Self::Stopping,
        Self::PreflightRunning,
        Self::QueueBlocked,
    ];

    fn bit(self) -> u16 {
        1 << match self {
            Self::Run(category) => category as usize,
            Self::BudgetReached => Category::ALL.len(),
            Self::BudgetChecking => Category::ALL.len() + 1,
            Self::Deferred => Category::ALL.len() + 2,
            Self::UsageLow => Category::ALL.len() + 3,
            Self::Stopping => Category::ALL.len() + 4,
            Self::QueueBlocked => Category::ALL.len() + 5,
            Self::PreflightRunning => Category::ALL.len() + 6,
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::BudgetReached => "Budget reached",
            Self::BudgetChecking => "Checking budget",
            Self::Deferred => "Usage deferred",
            Self::UsageLow => "Low remaining quota",
            Self::Stopping => "Waiting for stop",
            Self::PreflightRunning => "Preflight running",
            Self::QueueBlocked => "Queued with blockers",
            Self::Run(category) => category.label(),
        }
    }

    fn icon(self) -> Icon {
        match self {
            Self::BudgetReached | Self::BudgetChecking | Self::UsageLow => Icon::Gauge,
            Self::Deferred | Self::Stopping => Icon::Clock,
            Self::PreflightRunning => Icon::Activity,
            Self::Run(Category::NeedsReply) => Icon::Message,
            Self::Run(Category::WaitingForMerge) => Icon::Merge,
            Self::Run(Category::NeedsApproval) | Self::QueueBlocked => Icon::Lock,
            Self::Run(Category::Unclassified) => Icon::Help,
            Self::Run(_) => Icon::Warn,
        }
    }

    fn tone(self) -> Tone {
        match self {
            Self::BudgetReached | Self::UsageLow => Tone::Warning,
            Self::PreflightRunning => Tone::Info,
            Self::BudgetChecking | Self::Deferred | Self::Stopping | Self::QueueBlocked => {
                Tone::Pending
            }
            Self::Run(category) => category.tone(),
        }
    }
}

/// Status cell override for a queued run that is screening or already screened.
pub(super) fn preflight_state_cell(run: &Value) -> Option<TextCell> {
    if run["status"] != "queued" {
        return None;
    }
    match run["preflight"].as_str()? {
        "running" => Some(TextCell::new("Queued · Preflight").dot(Tone::Info)),
        "passed" => Some(TextCell::new("Queued · Screened").dot(Tone::Success)),
        _ => None,
    }
}

/// Badge for a queued run's preflight screening progress.
pub(super) fn preflight_badge(state: Option<&str>) -> Option<ui::Badge<()>> {
    match state? {
        "running" => Some(ui::badge("Preflight running").tone(Tone::Info)),
        "passed" => Some(ui::badge("Preflight passed").tone(Tone::Success)),
        _ => None,
    }
}

/// All observed reasons for a task, without storing the daemon response twice.
#[derive(Clone, Copy, Default)]
pub(super) struct Constraints(u16);

impl Constraints {
    pub(super) fn insert(&mut self, constraint: Constraint) {
        self.0 |= constraint.bit();
    }

    pub(super) fn iter(self) -> impl Iterator<Item = Constraint> {
        Constraint::ALL
            .into_iter()
            .filter(move |constraint| self.0 & constraint.bit() != 0)
    }

    pub(super) fn matches(self, filter: &str) -> bool {
        match filter {
            "" => true,
            "constrained" => self.0 != 0,
            label => self.iter().any(|c| c.label() == label),
        }
    }

    pub(super) fn options(all: &str) -> Vec<SelectOption> {
        [
            SelectOption::new("", all),
            SelectOption::new("constrained", "Any constraint"),
        ]
        .into_iter()
        .chain(Constraint::ALL.map(|c| SelectOption::new(c.label(), c.label())))
        .collect()
    }

    fn headline(self) -> Option<(Constraint, Cow<'static, str>)> {
        let mut constraints = self.iter();
        let first = constraints.next()?;
        let Some(second) = constraints.next() else {
            return Some((first, Cow::Borrowed(first.label())));
        };
        let mut labels = format!("{} · {}", first.label(), second.label());
        for c in constraints {
            labels.push_str(" · ");
            labels.push_str(c.label());
        }
        Some((first, Cow::Owned(labels)))
    }

    pub(super) fn cell(self) -> TextCell {
        let Some((first, labels)) = self.headline() else {
            return TextCell::new(EMPTY);
        };
        match labels {
            Cow::Borrowed(label) => TextCell::new(label),
            Cow::Owned(title) => {
                let extra = self.0.count_ones() - 1;
                TextCell::new(format!("{} +{extra}", first.label())).title(title)
            }
        }
        .icon(first.icon())
        .tone(first.tone())
    }
}

fn budget_constraint(account: &Value) -> Option<Constraint> {
    match text(account, "state") {
        "exceeded" => Some(Constraint::BudgetReached),
        "checking" => Some(Constraint::BudgetChecking),
        _ => None,
    }
}

fn usage_deferrals(
    status: &Value,
    now: DateTime<Utc>,
) -> impl Iterator<Item = (&str, DateTime<Utc>, &str)> {
    items(&status["overrides"]).iter().filter_map(move |entry| {
        if entry["usage_deferred"] != true {
            return None;
        }
        let due = timestamp(&entry["due_at"])?;
        (due > now).then(|| (text(entry, "task_id"), due, text(entry, "reason")))
    })
}

pub(super) fn schedule_constraints(
    status: &Value,
    now: DateTime<Utc>,
) -> impl Iterator<Item = (&str, Constraint)> {
    status["budgets"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(id, account)| Some((id.as_str(), budget_constraint(account)?)))
        .chain(usage_deferrals(status, now).map(|(id, ..)| (id, Constraint::Deferred)))
}

fn wait_constraint(status: &Value, task: &str, wait: &Value) -> Constraint {
    match text(wait, "kind") {
        "usage" => Constraint::UsageLow,
        "budget" => budget_constraint(&status["budgets"][task]).unwrap_or(Constraint::QueueBlocked),
        _ => Constraint::QueueBlocked,
    }
}

pub(super) fn check_constraint(status: &Value, check: &Value) -> Option<Constraint> {
    let wait = &check["wait"];
    match text(wait, "kind") {
        "" | "scheduled" | "ready" | "observing" => None,
        _ => Some(wait_constraint(status, text(check, "task_id"), wait)),
    }
}

pub(super) fn run_constraints(status: &Value, run: &Value) -> Constraints {
    let mut constraints = Constraints::default();
    if run["awaiting_stop"] == true {
        constraints.insert(Constraint::Stopping);
    }
    if let Some(category) = Category::of(run).filter(|c| *c != Category::Released) {
        constraints.insert(Constraint::Run(category));
    }
    let screening_running = run["preflight"] == "running";
    if screening_running && run["released"] != true {
        constraints.insert(Constraint::PreflightRunning);
    }
    if run["released"] != true {
        for wait in items(&run["waiting"]) {
            if screening_running && text(wait, "kind") == "preflight" {
                continue;
            }
            constraints.insert(wait_constraint(status, text(run, "task_id"), wait));
        }
    }
    constraints
}

pub(super) fn task_constraints(
    status: &Value,
    now: DateTime<Utc>,
) -> impl Iterator<Item = (&str, Constraint)> {
    schedule_constraints(status, now)
        .chain(items(&status["runs"]).iter().flat_map(move |run| {
            let task = text(run, "task_id");
            run_constraints(status, run).iter().map(move |c| (task, c))
        }))
        .chain(
            items(&status["follow_ups"])
                .iter()
                .filter_map(move |check| {
                    Some((text(check, "task_id"), check_constraint(status, check)?))
                }),
        )
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}

fn short_id(id: &str) -> TextCell {
    let cut = id.len().saturating_sub(8);
    match id.get(cut..) {
        Some(suffix) if cut > 0 => TextCell::new(format!("…{suffix}")).title(id),
        _ => TextCell::new(id),
    }
}

/// The tasks of `runs`, given as (run ID, task), with the run IDs as the
/// tooltip. A task with several runs is named once.
fn tasks_cell<'a>(runs: impl Iterator<Item = (&'a str, &'a str)>) -> TextCell {
    let mut tasks: Vec<&str> = Vec::new();
    let mut ids: Vec<&str> = Vec::new();
    for (id, task) in runs {
        if !tasks.contains(&task) {
            tasks.push(task);
        }
        ids.push(id);
    }
    if ids.is_empty() {
        TextCell::new(EMPTY)
    } else {
        TextCell::new(tasks.join(", ")).title(ids.join(", "))
    }
}

/// The run and task of each entry of a resource's `holders` or `waiting`.
fn refs(list: &Value) -> impl Iterator<Item = (&str, &str)> {
    items(list)
        .iter()
        .map(|entry| (text(entry, "run"), text(entry, "task")))
}

fn capacity_row(
    id: &str,
    name: &str,
    held: u64,
    limit: u64,
    holders: TextCell,
    waiting: TextCell,
) -> TableRow {
    // Work a human resumed in its tab can exceed a limit.
    let tone = match held.cmp(&limit) {
        std::cmp::Ordering::Less => Tone::Success,
        std::cmp::Ordering::Equal => Tone::Warning,
        std::cmp::Ordering::Greater => Tone::Error,
    };
    let fill = if held >= limit {
        1.
    } else {
        held as f64 / limit as f64
    };
    TableRow::new(id)
        .cell("name", name)
        .cell(
            "held",
            TextCell::new(format!("{held} / {limit}")).dot(tone.clone()),
        )
        .cell(
            "use",
            MeterCell {
                value: Some(fill),
                tone: Some(tone),
                title: Some(format!("{held} of {limit} in use")),
                ..MeterCell::default()
            },
        )
        .cell("holders", holders)
        .cell("waiting", waiting)
}

/// The ID and task of a run of `status`.
fn run_ref(run: &Value) -> (&str, &str) {
    (text(run, "id"), text(run, "task_id"))
}

fn capacity(status: &Value, resources: &[Value], runs: &[Value], queue: &[&Value]) -> ui::Card<()> {
    let slots = capacity_row(
        "",
        "Execution slots",
        status["occupied_slots"].as_u64().unwrap_or(0),
        status["max_concurrent"].as_u64().unwrap_or(0),
        tasks_cell(
            runs.iter()
                .filter(|run| run["holds_slot"] == true)
                .map(run_ref),
        ),
        tasks_cell(
            queue
                .iter()
                .copied()
                .filter(|run| {
                    items(&run["waiting"])
                        .iter()
                        .any(|wait| wait["kind"] == "global")
                })
                .map(run_ref),
        ),
    );
    let preflight = status["max_preflight_concurrent"]
        .as_u64()
        .filter(|&limit| limit > 0)
        .map(|limit| {
            capacity_row(
                "__preflight__",
                "Preflight slots",
                status["occupied_preflight_slots"].as_u64().unwrap_or(0),
                limit,
                tasks_cell(
                    runs.iter()
                        .filter(|run| run["preflight"] == "running")
                        .map(run_ref),
                ),
                tasks_cell(
                    queue
                        .iter()
                        .copied()
                        .filter(|run| {
                            run["preflight"] != "running"
                                && items(&run["waiting"])
                                    .iter()
                                    .any(|wait| wait["kind"] == "preflight")
                        })
                        .map(run_ref),
                ),
            )
        });
    let rows = std::iter::once(slots)
        .chain(preflight)
        .chain(resources.iter().map(|resource| {
            let name = text(resource, "name");
            capacity_row(
                // No resource has an empty name, which is the slots' row.
                name,
                name,
                resource["held"].as_u64().unwrap_or(0),
                resource["limit"].as_u64().unwrap_or(0),
                tasks_cell(refs(&resource["holders"])),
                tasks_cell(refs(&resource["waiting"])),
            )
        }))
        .collect::<Vec<_>>();
    ui::card()
        .key("resource-capacity")
        .head("Resources")
        .icon(Icon::Gauge)
        .collapsible(true)
        .child(
            ui::table()
                .col(Column::new("name", "Resource").priority(6.).grow(1.))
                .col(
                    Column::new("held", "In use")
                        .priority(5.)
                        .align(ui::TextAlign::End)
                        .mono(true),
                )
                .col(Column::new("use", "Use").priority(1.))
                .col(Column::new("holders", "Held by").priority(4.).grow(1.))
                .col(Column::new("waiting", "Waiting").priority(3.).grow(1.))
                .rows(rows),
        )
}

/// A queued run's latest permitted start, distinct from its execution timeout.
pub(super) fn start_deadline(run: &Value) -> Option<DateTime<Utc>> {
    if run["status"] != "queued" {
        return None;
    }
    timestamp(&run["start_deadline"])
}

pub(super) fn countdown(at: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let left = at - now;
    if left > TimeDelta::zero() {
        let remaining = left.as_seconds_f64().ceil() as u64;
        format!("{} remaining", format_duration(remaining))
    } else if left < TimeDelta::zero() {
        let elapsed = (-left).num_seconds() as u64;
        if elapsed == 0 {
            "Overdue by less than 1s".into()
        } else {
            format!("Overdue by {}", format_duration(elapsed))
        }
    } else {
        "Deadline reached".into()
    }
}

pub(super) fn start_deadline_cell(at: DateTime<Utc>, now: DateTime<Utc>) -> TextCell {
    TextCell::new(format!(
        "{} · {}",
        countdown(at, now),
        calendar_time(at, now)
    ))
    .title(local_time_tz(at))
    .tone(if at <= now {
        Tone::Warning
    } else {
        Tone::Neutral
    })
}

/// What a wait is called in the queue, and how serious it is.
fn wait_label(wait: &Value, preflight_running: bool) -> (String, Tone) {
    let (label, tone) = match text(wait, "kind") {
        "config" => ("Config error", Tone::Error),
        "paused" => ("Dispatch paused", Tone::Warning),
        "tern" => ("Tern unreachable", Tone::Warning),
        "preflight" if preflight_running => ("Running preflight", Tone::Info),
        "preflight" => ("Preflight slot", Tone::Pending),
        "global" => ("Execution slot", Tone::Pending),
        "resource" => {
            return (
                format!("Resource {}", text(wait, "resource")),
                Tone::Pending,
            );
        }
        "task_lock" => ("Task lock", Tone::Warning),
        "task" => ("Task unavailable", Tone::Error),
        "usage" => (Constraint::UsageLow.label(), Constraint::UsageLow.tone()),
        "budget" => ("Task budget", Tone::Warning),
        "start_deadline_exceeded" => ("Start deadline exceeded", Tone::Warning),
        // A newer daemon may know more kinds.
        other => return (status_label(other), Tone::Neutral),
    };
    (label.to_owned(), tone)
}

fn queue_row(
    run: &Value,
    tasks: &HashMap<&str, &str>,
    blockers: &[&str],
    start_by: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> TableRow {
    let waits = items(&run["waiting"]);
    let preflight_running = run["preflight"] == "running";
    let mut labels = Vec::with_capacity(waits.len());
    let mut reasons = Vec::with_capacity(waits.len());
    // The waits come in the order dispatch meets them.
    let mut tone = None;
    for wait in waits {
        let (label, wait_tone) = wait_label(wait, preflight_running);
        labels.push(label);
        tone.get_or_insert(wait_tone);
        reasons.push(text(wait, "reason"));
    }
    let (waiting, details) = if waits.is_empty() {
        if start_by.is_some_and(|at| at <= now) {
            (
                TextCell::new("Start deadline exceeded").dot(Tone::Warning),
                "If still queued, this run will be skipped before execution".to_owned(),
            )
        } else {
            (
                TextCell::new("Ready to dispatch")
                    .icon(Icon::Play)
                    .tone(Tone::Success),
                "No blocker reported at this refresh".to_owned(),
            )
        }
    } else {
        let details = reasons.join("; ");
        (
            TextCell::new(labels.join(" · "))
                .dot(tone.unwrap_or(Tone::Neutral))
                .title(details.as_str()),
            details,
        )
    };
    let id = text(run, "id");
    let preflight_cell = match run["preflight"].as_str() {
        Some("running") => Some(TextCell::new("Running").dot(Tone::Info)),
        Some("passed") => Some(TextCell::new("Passed").dot(Tone::Success)),
        _ => None,
    };
    let mut row = TableRow::new(id)
        .cell("task", text(run, "task_id"))
        .cell("waiting", waiting)
        .cell(
            "blockers",
            tasks_cell(
                blockers
                    .iter()
                    .copied()
                    .map(|id| (id, tasks.get(id).copied().unwrap_or(id))),
            ),
        )
        .cell("details", details)
        .cell("id", short_id(id));
    if let Some(cell) = preflight_cell {
        row = row.cell("preflight", cell);
    }
    match start_by {
        Some(at) => row.cell("start_deadline", start_deadline_cell(at, now)),
        None => row,
    }
}

fn jump_run(label: &str, id: &str) -> ui::Button<()> {
    ui::button(label)
        .key(format!("jump-run-{id}"))
        .icon(Icon::ArrowRight)
        .title(id)
        .on_click(())
}

fn queue(page: ui::Col<()>, runs: &[Value], queue: &[&Value], now: DateTime<Utc>) -> ui::Col<()> {
    let tasks: HashMap<&str, &str> = runs.iter().map(run_ref).collect();
    let mut by_blocker: BTreeMap<&str, Vec<(&str, &str)>> = BTreeMap::new();
    let mut has_start_deadline = false;
    let mut has_preflight = false;
    let rows = queue
        .iter()
        .map(|run| {
            let mut blockers = Vec::new();
            for wait in items(&run["waiting"]) {
                for id in items(&wait["blockers"]).iter().filter_map(Value::as_str) {
                    if !blockers.contains(&id) {
                        blockers.push(id);
                        if tasks.contains_key(id) {
                            by_blocker.entry(id).or_default().push(run_ref(run));
                        }
                    }
                }
            }
            let start_by = start_deadline(run);
            has_start_deadline |= start_by.is_some();
            has_preflight |= run["preflight"].as_str().is_some();
            queue_row(run, &tasks, &blockers, start_by, now)
        })
        .collect::<Vec<_>>();
    let mut table = ui::table()
        .key("queue-runs")
        .selectable(true)
        .col(Column::new("task", "Task").priority(6.).grow(1.))
        .col(Column::new("waiting", "Waiting for").priority(5.));
    if has_preflight {
        table = table.col(Column::new("preflight", "Preflight").priority(4.5));
    }
    if has_start_deadline {
        table = table.col(Column::new("start_deadline", "Start deadline").priority(4.));
    }
    let mut card = ui::card()
        .key("resource-queue")
        .head(format!("Queue · {}", rows.len()))
        .icon(Icon::ListChecks)
        .collapsible(true)
        .child(
            table
                .col(Column::new("blockers", "Held by").priority(3.))
                .col(Column::new("details", "Details").priority(2.).grow(2.))
                .col(Column::new("id", "Run ID").priority(1.).mono(true))
                .rows(rows),
        );
    if let [run] = queue {
        card = card.end(jump_run("Open queued run", text(run, "id")));
    }
    let page = page.child(card);
    if by_blocker.is_empty() {
        return page;
    }
    let mut card = ui::card()
        .key("queue-blockers")
        .head(format!("Blocking runs · {}", by_blocker.len()))
        .icon(Icon::Lock)
        .collapsible(true)
        .child(
            ui::table()
                .key("queue-runs")
                .selectable(true)
                .col(Column::new("task", "Blocking task").priority(3.).grow(1.))
                .col(Column::new("waiting", "Holding up").priority(2.).grow(1.))
                .col(Column::new("id", "Run ID").priority(1.).mono(true))
                .rows(
                    by_blocker
                        .iter()
                        .map(|(id, waiting)| {
                            TableRow::new(*id)
                                .cell("task", tasks[id])
                                .cell("waiting", tasks_cell(waiting.iter().copied()))
                                .cell("id", short_id(id))
                        })
                        .collect::<Vec<_>>(),
                ),
        );
    if let Some((id, _)) = by_blocker
        .first_key_value()
        .filter(|_| by_blocker.len() == 1)
    {
        card = card.end(jump_run("Open blocking run", id));
    }
    page.child(card)
}

fn reset(tz: Tz, now: DateTime<Utc>, weekly: bool) -> Option<DateTime<Tz>> {
    let day = now.with_timezone(&tz).date_naive();
    let days = if weekly {
        7 - u64::from(day.weekday().num_days_from_monday())
    } else {
        1
    };
    let midnight = day
        .checked_add_days(Days::new(days))?
        .and_hms_opt(0, 0, 0)?;
    match tz.from_local_datetime(&midnight) {
        chrono::LocalResult::Single(at) => Some(at),
        chrono::LocalResult::Ambiguous(first, second) => {
            Some(if first.to_utc() > now { first } else { second })
        }
        chrono::LocalResult::None => GapInfo::new(&midnight, &tz)?.end,
    }
}

fn budget_state(account: &Value) -> (&'static str, Icon, Tone) {
    if let Some(state) = budget_constraint(account) {
        return (state.label(), state.icon(), state.tone());
    }
    match text(account, "state") {
        "available" if account["spent"]["incomplete"] == true => {
            ("Within known spend", Icon::Info, Tone::Info)
        }
        "available" => ("Within budget", Icon::Check, Tone::Success),
        _ => ("Status unavailable", Icon::Info, Tone::Muted),
    }
}

struct BudgetPeriod {
    name: &'static str,
    limit: f64,
    spent: Option<f64>,
    partial: bool,
    reset: Option<DateTime<Tz>>,
}

/// Round a bound outward at the precision used to display it.
fn round_budget_bound(amount: f64, round: impl FnOnce(f64) -> f64) -> f64 {
    let scale = if amount > 0.0 && amount < 1.0 {
        10_000.0
    } else {
        100.0
    };
    let scaled = amount * scale;
    if scaled.is_finite() {
        round(scaled) / scale
    } else {
        amount
    }
}

impl BudgetPeriod {
    fn cost(&self) -> String {
        match self.spent {
            Some(spent) => {
                let (marker, spend) = if self.partial {
                    ("≥", round_budget_bound(spent, f64::floor))
                } else {
                    ("", spent)
                };
                format!("{marker}{} / ${}", format_usd(spend), self.limit)
            }
            None => format!("{EMPTY} / ${}", self.limit),
        }
    }

    fn remaining(&self) -> String {
        self.spent.map_or_else(
            || EMPTY.to_owned(),
            |spent| {
                let remaining = (self.limit - spent).max(0.);
                if self.partial && remaining > 0. {
                    format!("≤{}", format_usd(round_budget_bound(remaining, f64::ceil)))
                } else {
                    format_usd(remaining)
                }
            },
        )
    }

    fn meter(&self) -> Option<(f64, Tone)> {
        let spent = self.spent?;
        let tone = if spent >= self.limit {
            Tone::Warning
        } else {
            Tone::Info
        };
        Some(((spent / self.limit).min(1.), tone))
    }
}

fn budget_periods(account: &Value, now: DateTime<Utc>) -> impl Iterator<Item = BudgetPeriod> {
    let tz = text(account, "timezone").parse::<Tz>().ok();
    // The daemon can retain yesterday's scan as it checks a new period.
    let spent =
        matches!(text(account, "state"), "available" | "exceeded").then_some(&account["spent"]);
    let partial = spent.is_some_and(|spent| spent["incomplete"] == true);
    [("Daily", "daily_usd"), ("Weekly", "weekly_usd")]
        .into_iter()
        .filter_map(move |(name, key)| {
            Some(BudgetPeriod {
                name,
                limit: account["limits"][key].as_f64()?,
                spent: spent.and_then(|s| s[key].as_f64()),
                partial,
                reset: tz.and_then(|tz| reset(tz, now, name == "Weekly")),
            })
        })
}

fn budget_rows<'a>(
    task: &'a str,
    account: &'a Value,
    now: DateTime<Utc>,
) -> impl Iterator<Item = TableRow> + use<'a> {
    let timezone = text(account, "timezone");
    budget_periods(account, now).map(move |period| {
        let cost = period.cost();
        let meter = period.meter().map_or_else(
            || Cell::from(EMPTY),
            |(value, tone)| {
                MeterCell {
                    value: Some(value),
                    tone: Some(tone),
                    title: Some(cost.clone()),
                    ..MeterCell::default()
                }
                .into()
            },
        );
        let reset = period.reset.as_ref().map_or_else(
            || TextCell::new(EMPTY),
            |at| {
                TextCell::new(at.format("%a %m/%d %H:%M").to_string()).title(format!(
                    "{} · {timezone}",
                    at.format("%Y-%m-%d %H:%M:%S %:z")
                ))
            },
        );
        let (label, icon, tone) = budget_state(account);
        TableRow::new(format!("{task}:{}", period.name))
            .cell("task", task)
            .cell("state", TextCell::new(label).icon(icon).tone(tone))
            .cell("period", period.name)
            .cell("cost", cost)
            .cell("remaining", period.remaining())
            .cell("reset", reset)
            .cell("timezone", timezone)
            .cell("use", meter)
            .cell(
                "note",
                if period.partial {
                    "Known costs only"
                } else {
                    ""
                },
            )
    })
}

const BUDGET_NOTE: &str = "Budgets apply to automatic launches only. Run now bypasses the budget. \
    With incomplete costs, spend is a lower bound and remaining is an upper bound.";

fn budgets(rows: impl Iterator<Item = TableRow>) -> ui::Card<()> {
    ui::card()
        .key("task-budgets")
        .head("Task budgets")
        .icon(Icon::Gauge)
        .collapsible(true)
        .child(
            ui::table()
                .col(Column::new("task", "Task").priority(9.))
                .col(Column::new("state", "Automatic runs").priority(8.))
                .col(Column::new("period", "Period").priority(7.))
                .col(
                    Column::new("cost", "Spend / Limit")
                        .priority(6.)
                        .align(ui::TextAlign::End)
                        .mono(true),
                )
                .col(
                    Column::new("remaining", "Remaining")
                        .priority(5.)
                        .align(ui::TextAlign::End)
                        .mono(true),
                )
                .col(Column::new("reset", "Next reset").priority(4.))
                .col(Column::new("timezone", "Task timezone").priority(2.))
                .col(Column::new("use", "Use").priority(3.))
                .col(Column::new("note", "Note").priority(1.))
                .rows(rows.collect::<Vec<_>>()),
        )
        .child(ui::text(BUDGET_NOTE).tone(Tone::Muted))
}

fn budget_details(account: &Value, now: DateTime<Utc>) -> ui::Card<()> {
    let (state, icon, tone) = budget_state(account);
    let mut card = ui::card()
        .key("task-budget")
        .head("Task budget")
        .icon(Icon::Gauge)
        .meta(text(account, "timezone"))
        .child(
            ui::row()
                .gap("sm")
                .child(ui::icon(icon).tone(tone))
                .child(ui::text(state)),
        );
    for period in budget_periods(account, now) {
        let mut details = ui::col().key(period.name).child(ui::text(format!(
            "{} spend / limit: {}",
            period.name,
            period.cost()
        )));
        details = if let Some((value, tone)) = period.meter() {
            details.child(
                ui::meter()
                    .value(value)
                    .tone(tone)
                    .label(format!("{} remaining", period.remaining())),
            )
        } else {
            details.child(ui::text("Remaining unavailable").tone(Tone::Muted))
        };
        if let Some(at) = period.reset {
            details = details.child(
                ui::text(format!("Next reset: {}", at.format("%a %Y-%m-%d %H:%M %Z")))
                    .title(at.to_rfc3339())
                    .tone(Tone::Muted),
            );
        }
        card = card.child(details);
    }
    card.child(ui::text(BUDGET_NOTE).tone(Tone::Muted))
}

/// Only show task-specific reasons the daemon actually reported.
pub(super) fn task_state(status: &Value, task: &str) -> Option<Node<()>> {
    let account = status["budgets"]
        .get(task)
        .filter(|account| account.is_object());
    let now = Utc::now();
    let deferral = usage_deferrals(status, now).find(|(id, ..)| *id == task);
    let mut runs = items(&status["runs"])
        .iter()
        .filter(|run| run["task_id"] == task)
        .filter_map(|run| Some((run, run_constraints(status, run).headline()?)))
        .peekable();
    let has_constraints = deferral.is_some() || runs.peek().is_some();
    if !has_constraints && account.is_none() {
        return None;
    }
    let mut page = ui::col().key("task-state");
    if has_constraints {
        let mut card = ui::card().head("Current constraints").icon(Icon::Lock);
        if let Some((_, at, reason)) = deferral {
            card = card.child(
                ui::row()
                    .gap("sm")
                    .wrap(true)
                    .child(ui::icon(Icon::Clock))
                    .child(ui::text("Usage deferred"))
                    .child(
                        ui::text(format!(
                            "Planned for {} · {}",
                            calendar_time(at, now),
                            relative(at, now)
                        ))
                        .title(local_time(at)),
                    ),
            );
            if !reason.is_empty() {
                card = card.child(ui::text(reason).tone(Tone::Muted));
            }
        }
        for (run, (first, labels)) in runs {
            let id = text(run, "id");
            card = card.child(
                ui::row()
                    .gap("sm")
                    .wrap(true)
                    .child(ui::icon(first.icon()).tone(first.tone()))
                    .child(ui::text(labels.into_owned()))
                    .child(ui::text(short_id(id).text).title(id).tone(Tone::Muted)),
            );
            if let Constraint::Run(category) = first {
                card = card.child(ui::text(category.hint()).tone(Tone::Muted));
            }
            for wait in items(&run["waiting"]) {
                if let Some(reason) = wait["reason"].as_str() {
                    card = card.child(ui::text(reason).tone(Tone::Muted));
                }
            }
        }
        page = page.child(card);
    }
    if let Some(account) = account {
        page = page.child(budget_details(account, now));
    }
    Some(page.into())
}

/// Show the configured limits even if no run is currently queued.
pub(super) fn panel(page: ui::Col<()>, status: &Value, now: DateTime<Utc>) -> ui::Col<()> {
    let runs = items(&status["runs"]);
    // The daemon lists the queue in dispatch order.
    let queued: Vec<&Value> = runs
        .iter()
        .filter(|run| run["waiting"].is_array())
        .collect();
    let mut page = page;
    let resources = items(&status["resources"]);
    let show_preflight = status["occupied_preflight_slots"].as_u64().unwrap_or(0) > 0
        || (!queued.is_empty() && status["max_preflight_concurrent"].as_u64().unwrap_or(0) > 0);
    if !resources.is_empty() || show_preflight {
        page = page.child(capacity(status, resources, runs, &queued));
    }
    if !queued.is_empty() {
        page = queue(page, runs, &queued, now);
    }
    if let Some(accounts) = status["budgets"].as_object().filter(|map| !map.is_empty()) {
        page = page.child(budgets(
            accounts
                .iter()
                .flat_map(|(id, account)| budget_rows(id, account, now)),
        ));
    }
    page
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tern_sdk::View;

    fn plain(status: &Value) -> String {
        View::new()
            .main(panel(ui::col(), status, Utc::now()))
            .plain(200)
    }

    fn line<'a>(text: &'a str, start: &str) -> &'a str {
        text.lines()
            .find(|line| line.trim_start().starts_with(start))
            .unwrap_or_else(|| panic!("no line starts with {start:?} in:\n{text}"))
    }

    #[test]
    fn constraint_cells_show_the_first_label_and_keep_all_labels_on_hover() {
        let mut constraints = Constraints::default();
        assert_eq!(constraints.cell(), TextCell::new(EMPTY));

        constraints.insert(Constraint::QueueBlocked);
        let cell = constraints.cell();
        assert_eq!(cell.text.plain(), "Queued with blockers");
        assert_eq!(cell.title, None);

        constraints.insert(Constraint::Run(Category::NeedsRecovery));
        constraints.insert(Constraint::BudgetReached);
        let cell = constraints.cell();
        assert_eq!(cell.text.plain(), "Budget reached +2");
        assert_eq!(
            cell.title.as_deref(),
            Some("Budget reached · Needs recovery · Queued with blockers")
        );
        assert_eq!(cell.icon, Some(Icon::Gauge));
        assert_eq!(cell.tone, Some(Tone::Warning));
    }

    #[test]
    fn task_constraints_distinguish_live_approvals_from_reported_requests() {
        let status = json!({"runs": [
            {"task_id":"publish", "id":"approval", "status":"attention",
                "approval":{"tool":"bash","target":"Git push","pending":1}},
            {"task_id":"review", "id":"report", "status":"attention", "finished_at":"2026-12-01T10:00:00Z"}
        ]});
        let render = |task| {
            View::new()
                .main(task_state(&status, task).unwrap())
                .plain(180)
        };
        let approval = render("publish");
        assert!(
            approval.contains("Needs approval") && !approval.contains("Needs reply"),
            "{approval}"
        );
        assert!(render("review").contains("Needs reply"));
    }

    #[test]
    fn an_unhealthy_pr_watch_is_an_actionable_constraint() {
        for (state, label) in [
            ("unavailable", "Check unavailable"),
            ("manual", "Manual review required"),
        ] {
            let run = json!({
                "task_id": "build", "status": "attention", "auto_clear_candidate": true,
                "pr_check": {"state": state}
            });
            let constraints = run_constraints(&Value::Null, &run);
            assert!(constraints.matches(label));
            assert!(!constraints.matches("Waiting for merge"));
            assert_eq!(constraints.cell().text.plain(), label);
        }
    }

    #[test]
    fn a_daemon_that_reports_no_resources_adds_nothing() {
        let empty = View::<()>::new().main(ui::col()).plain(200);
        // Offline, and a daemon from before the report existed.
        assert_eq!(plain(&Value::Null), empty);
        assert_eq!(
            plain(&json!({"runs": [{"id": "r1", "task_id": "a", "status": "queued"}]})),
            empty
        );
        // Nothing is limited and nothing waits.
        assert_eq!(
            plain(&json!({
                "resources": [], "occupied_slots": 1, "max_concurrent": 2,
                "runs": [{"id": "r1", "task_id": "a", "status": "working", "holds_slot": true}],
            })),
            empty
        );
    }

    #[test]
    fn an_idle_task_still_shows_why_automatic_runs_are_paused() {
        let text = plain(&json!({
            "resources": [], "runs": [],
            "budgets": {"report": {"state": "exceeded", "timezone": "Asia/Tokyo",
                "limits": {"daily_usd": 5.0}, "spent": {"daily_usd": 5.25, "incomplete": true}}}
        }));
        let task = line(&text, "report");
        assert!(
            task.contains("Budget reached") && task.contains("≥$5.25 / $5"),
            "{text}"
        );
        assert!(task.contains("Known costs only"), "{text}");
    }

    #[test]
    fn the_task_budget_shows_a_daily_lower_bound_and_weekly_headroom() {
        let status = json!({
            "budgets": {
                "build": {"state": "exceeded", "timezone": "Asia/Tokyo",
                    "limits": {"daily_usd": 5.0, "weekly_usd": 30.0},
                    "spent": {"daily_usd": 6.0, "weekly_usd": 20.00006, "incomplete": true}},
                "other": {"state": "checking", "timezone": "UTC", "limits": {"daily_usd": 100.0}}
            },
            "runs": [
                {"id": "pr-run", "task_id": "build", "status": "attention", "auto_clear_candidate": true},
                {"id": "old-run", "task_id": "build", "status": "failed", "released": true}
            ]
        });
        let text = View::new()
            .main(task_state(&status, "build").unwrap())
            .plain(200);
        assert!(
            text.contains("Waiting for merge") && !text.contains("Needs recovery"),
            "{text}"
        );
        assert!(text.contains("Daily spend / limit: ≥$6.00 / $5"), "{text}");
        assert!(
            text.contains("Weekly spend / limit: ≥$20.00 / $30"),
            "{text}"
        );
        assert!(
            text.contains("≤$10.00 remaining") && !text.contains("$100"),
            "{text}"
        );
        assert!(text.contains("Run now bypasses the budget"), "{text}");
        assert!(task_state(&status, "unknown").is_none());
        assert!(task_state(&Value::Null, "build").is_none());
    }

    #[test]
    fn sub_dollar_spend_and_headroom_keep_four_decimals() {
        let mut budget = BudgetPeriod {
            name: "Daily",
            limit: 0.9,
            spent: Some(0.25006),
            partial: true,
            reset: None,
        };
        assert_eq!(budget.cost(), "≥$0.2500 / $0.9");
        assert_eq!(budget.remaining(), "≤$0.6500");

        budget.partial = false;
        assert_eq!(budget.cost(), "$0.2501 / $0.9");
        assert_eq!(budget.remaining(), "$0.6499");

        budget.spent = Some(0.0);
        assert_eq!(budget.cost(), "$0.00 / $0.9");
    }

    #[test]
    fn checking_budget_does_not_display_the_previous_periods_spend() {
        let now = "2026-12-13T23:00:00Z".parse().unwrap();
        let account = json!({
            "state": "checking", "timezone": "Asia/Tokyo",
            "limits": {"daily_usd": 5.0, "weekly_usd": 30.0},
            "spent": {"daily_usd": 6.0, "weekly_usd": 20.0}
        });
        let text = View::new().main(budget_details(&account, now)).plain(200);
        assert!(
            text.contains("Checking budget") && text.contains("Daily spend / limit: — / $5"),
            "{text}"
        );
        assert!(
            !text.contains("$6.00") && !text.contains("$20.00"),
            "{text}"
        );
        assert!(
            text.contains("Tue 2026-12-15 00:00") && text.contains("Mon 2026-12-21 00:00"),
            "{text}"
        );
    }

    #[test]
    fn a_reset_at_a_skipped_midnight_uses_the_first_valid_time() {
        let now = "2018-11-03T15:00:00Z".parse().unwrap();
        let tz = chrono_tz::America::Sao_Paulo;
        assert_eq!(
            reset(tz, now, false).unwrap().to_rfc3339(),
            "2018-11-04T01:00:00-02:00"
        );
        assert_eq!(
            reset(tz, now, true).unwrap().to_rfc3339(),
            "2018-11-05T00:00:00-02:00"
        );
    }

    #[test]
    fn use_names_the_holders_and_the_runs_each_limit_keeps_waiting() {
        let text = plain(&json!({
            "occupied_slots": 2, "max_concurrent": 2,
            "resources": [
                {"name": "browser", "limit": 1, "held": 2,
                 "holders": [{"run": "r1", "task": "first"}, {"run": "r2", "task": "second"}],
                 "waiting": [{"run": "r3", "task": "third"}]},
                {"name": "db", "limit": 3, "held": 0, "holders": [], "waiting": []},
            ],
            "runs": [
                {"id": "r1", "task_id": "first", "status": "working", "holds_slot": true},
                {"id": "r2", "task_id": "second", "status": "interrupted", "holds_slot": true},
                {"id": "r0", "task_id": "asking", "status": "attention", "holds_slot": false},
                {"id": "r3", "task_id": "third", "status": "queued", "holds_slot": false,
                 "waiting": [
                    {"kind": "global", "reason": "all 2 execution slots are in use",
                     "blockers": ["r1", "r2"]},
                    {"kind": "resource", "resource": "browser",
                     "reason": "resource 'browser' is at its limit of 1",
                     "blockers": ["r1", "r2"]},
                 ]},
            ],
        }));
        let slots = line(&text, "Execution slots");
        assert!(slots.contains("2 / 2"), "{text}");
        assert!(slots.contains("first, second"), "{text}");
        assert!(slots.contains("third"), "{text}");
        assert!(!slots.contains("asking"), "a run that asks holds no slot");
        // Over its limit: a human resumed work in a tab.
        let browser = line(&text, "browser");
        assert!(browser.contains("2 / 1"), "{text}");
        assert!(browser.contains("first, second"), "{text}");
        assert!(browser.contains("third"), "{text}");
        let db = line(&text, "db");
        assert!(db.contains("0 / 3"), "{text}");
        assert!(!db.contains("third"), "{text}");
        // Both limits stand in the way; their holders are named once.
        let queued = line(&text, "third");
        assert!(
            queued.contains("Execution slot · Resource browser"),
            "{text}"
        );
        assert_eq!(queued.matches("first, second").count(), 1, "{text}");
        assert!(
            queued.contains(
                "all 2 execution slots are in use; resource 'browser' is at its limit of 1"
            ),
            "{text}"
        );
    }

    #[test]
    fn a_queue_row_at_its_start_deadline_is_not_ready_to_dispatch() {
        let now: DateTime<Utc> = "2030-04-07T09:03:12Z".parse().unwrap();
        let mut status = json!({
            "runs": [
                {
                    "id": "expired", "task_id": "expired-task", "status": "queued",
                    "start_deadline": now, "waiting": [{
                        "kind": "start_deadline_exceeded",
                        "reason": "Will be skipped before execution",
                    }],
                },
            ],
        });
        let render = |status: &Value| View::new().main(panel(ui::col(), status, now)).plain(240);
        let page = render(&status);
        assert!(page.contains("Start deadline"), "{page}");
        let row = line(&page, "expired-task");
        assert!(row.contains("Start deadline exceeded"), "{page}");
        assert!(row.contains("Deadline reached"), "{page}");

        // The UI clock can reach the deadline before the next status poll.
        status["runs"][0]["waiting"] = json!([]);
        let stale = render(&status);
        let row = line(&stale, "expired-task");
        assert!(row.contains("Start deadline exceeded"), "{stale}");
        assert!(!row.contains("Ready to dispatch"), "{stale}");
    }

    #[test]
    fn the_queue_distinguishes_reported_blockers_from_ready_runs() {
        let text = plain(&json!({
            "occupied_slots": 0, "max_concurrent": 1, "resources": [],
            "runs": [
                {"id": "01jabcdefgh00000001", "task_id": "next", "status": "queued",
                 "waiting": []},
                {"id": "01jabcdefgh00000002", "task_id": "behind", "status": "queued",
                 "waiting": [{"kind": "global", "reason": "runs ahead take the slots",
                              "blockers": ["01jabcdefgh00000001"]}]},
                {"id": "01jabcdefgh00000003", "task_id": "paused", "status": "queued",
                 "waiting": [
                    {"kind": "paused", "reason": "dispatch suspended (3 failed starts)"},
                    {"kind": "tern", "reason": "Tern does not answer"},
                    {"kind": "quota_gate", "reason": "something newer", "blockers": ["gone"]},
                 ]},
            ],
        }));
        assert!(
            !text.contains("Execution slots"),
            "no limits to show: {text}"
        );
        assert!(text.contains("Queue · 3"), "{text}");
        let next = line(&text, "next");
        assert!(next.contains("Ready to dispatch"), "{text}");
        assert!(next.contains("…00000001"), "{text}");
        // The run ahead is named by its task and is available in the blocker list.
        let behind = line(&text, "behind");
        assert!(behind.contains("Execution slot"), "{text}");
        assert!(behind.contains("next"), "{text}");
        let (_, blockers) = text.split_once("Blocking runs · 1").unwrap();
        assert!(blockers.contains("Open blocking run"), "{text}");
        let blocker = line(blockers, "next");
        assert!(
            blocker.contains("behind") && blocker.contains("…00000001"),
            "{text}"
        );
        // An unknown kind and a blocker that is no longer tracked still show.
        let paused = line(&text, "paused");
        assert!(
            paused.contains("Dispatch paused · Tern unreachable · Quota gate"),
            "{text}"
        );
        assert!(paused.contains("gone"), "{text}");
        assert!(
            text.find("next").unwrap() < text.find("behind").unwrap(),
            "dispatch order is kept: {text}"
        );
    }

    #[test]
    fn preflight_slots_and_queue_screening_states_are_visible_and_distinguished() {
        let status = json!({
            "occupied_slots": 1, "max_concurrent": 1,
            "occupied_preflight_slots": 1, "max_preflight_concurrent": 1,
            "resources": [],
            "runs": [
                {"id": "r-work", "task_id": "busy", "status": "working", "holds_slot": true},
                {"id": "r-run", "task_id": "screening", "status": "queued", "holds_slot": false,
                 "preflight": "running",
                 "waiting": [{"kind": "preflight", "reason": "running preflight screening checks"}]},
                {"id": "r-wait", "task_id": "waiting-pre", "status": "queued", "holds_slot": false,
                 "waiting": [{"kind": "preflight", "reason": "all 1 preflight slots are in use",
                              "blockers": ["r-run"]}]},
                {"id": "r-pass", "task_id": "screened", "status": "queued", "holds_slot": false,
                 "preflight": "passed",
                 "waiting": [{"kind": "global", "reason": "all 1 execution slots are in use",
                              "blockers": ["r-work"]}]},
            ],
        });
        let text = plain(&status);
        let preflight_row = line(&text, "Preflight slots");
        assert!(preflight_row.contains("1 / 1"), "{text}");
        assert!(preflight_row.contains("screening"), "{text}");
        assert!(preflight_row.contains("waiting-pre"), "{text}");

        let running = line(&text, "screening");
        assert!(running.contains("Running preflight"), "{text}");
        assert!(running.contains("Running"), "{text}");
        let waiting = line(&text, "waiting-pre");
        assert!(waiting.contains("Preflight slot"), "{text}");
        let passed = line(&text, "screened");
        assert!(
            passed.contains("Execution slot") && passed.contains("Passed"),
            "{text}"
        );

        // Running preflight is reported as its own constraint, not QueueBlocked.
        let running_constraints = run_constraints(&status, &status["runs"][1]);
        assert!(running_constraints.matches("Preflight running"));
        assert!(!running_constraints.matches("Queued with blockers"));
        let waiting_constraints = run_constraints(&status, &status["runs"][2]);
        assert!(waiting_constraints.matches("Queued with blockers"));
        assert!(!waiting_constraints.matches("Preflight running"));
    }
}
