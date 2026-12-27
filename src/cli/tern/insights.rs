//! What the scheduled work amounted to over the last days, and what omp
//! spent on it.
//!
//! Runs come from the store and belong to the period they were recorded in.
//! What a run spent comes from its omp transcripts, which another thread
//! reads: a figure that depends on usage not read yet, or on a transcript
//! that is gone, is shown as missing or as a lower bound, never as zero.
//!
//! `reveil insights` gives the same figures once, as JSON, without Tern or
//! the daemon: it reads the transcripts itself before it answers.

mod ledger;
mod metrics;

use super::{EMPTY, Filters, format_duration, format_usd as money, layout};
use crate::cli::{plural, task_store};
use crate::costs::{Role, Spend};
use crate::model::{CommandError, ErrorCode, RunStatus};
use crate::paths::Paths;
use crate::store::{
    insights::{OutcomeReason, RunFacts, WaitKind},
    poll::PollStats,
};
use chrono::{DateTime, NaiveDate, TimeDelta, Utc};
use eyre::Result;
use ledger::{Ledger, Reading, Want};
use metrics::{Fate, NoChangeSpend, Report, Tally, fate_of};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use tern_sdk::View;
use tern_sdk::ui::{
    self, Column, SelectOption, Sort, StatItem, TableRow, TextAlign, TextCell, Tone,
};

/// The periods offered, in days.
const PERIODS: [u32; 3] = [7, 14, 30];

const TASK_FIGURES: [(&str, &str, f64); 8] = [
    ("executions", "Executions", 8.),
    ("changes", "Changes", 6.),
    ("duration", "Avg duration", 4.),
    ("cost", "Cost", 7.),
    ("per_change", "Cost / change", 5.),
    ("avoided", "Preflight avoided", 1.),
    ("failed", "Failure rate", 3.),
    ("attention", "Attention rate", 2.),
];

pub(super) const PERIOD_HISTORY: &str = "insight-period-history";
pub(super) const REASON_HISTORY_PREFIX: &str = "insight-reason-";
pub(super) const COUNT_HISTORY_PREFIX: &str = "insight-count-";

pub(super) fn reason_label(reason: OutcomeReason) -> &'static str {
    match reason {
        OutcomeReason::PreflightEmpty => "Preflight found nothing",
        OutcomeReason::PreflightUnchanged => "Preflight key unchanged",
        OutcomeReason::SourcesUnchanged => "Sources unchanged",
        OutcomeReason::UsageDeferred => "Low remaining quota",
        OutcomeReason::EarlyCovered => "Covered by an early run",
        OutcomeReason::TaskLocked => "Skipped because the task was locked",
        OutcomeReason::BudgetExceeded => "Task budget reached",
        OutcomeReason::StartDeadlineExceeded => "Start deadline exceeded",
        OutcomeReason::AgentNoChanges => "Agent reported no changes",
        OutcomeReason::UnclassifiedNoChanges => "Unclassified no changes",
    }
}

/// The most days `reveil insights` reports on.
const MAX_DAYS: u32 = 365;

/// The file in the state directory that keeps what finished runs spent.
const CACHE: &str = "insights-usage.json";

pub(super) struct Insights {
    /// The column the tasks are sorted by; none sorts the costliest first.
    pub column: String,
    pub descending: bool,
    days: u32,
    /// The runs of the longest period and of the one before it, so that
    /// another period needs no new reading.
    runs: Vec<RunFacts>,
    /// When `runs` was read.
    read_at: Option<DateTime<Utc>>,
    report: Report,
    polls: BTreeMap<u32, PollReport>,
    usage: Option<Ledger>,
}

impl Default for Insights {
    fn default() -> Self {
        Self {
            column: String::new(),
            descending: false,
            days: PERIODS[0],
            runs: Vec::new(),
            read_at: None,
            report: Report::default(),
            polls: BTreeMap::new(),
            usage: None,
        }
    }
}

#[derive(Deserialize)]
struct ViewSettings {
    days: u32,
    column: String,
    descending: bool,
}

/// `text` as a lower bound, when part of what it counts is unknown.
fn at_least(text: String, bound: bool) -> String {
    if bound { format!("≥ {text}") } else { text }
}

/// A share as a percentage, to a decimal below ten percent.
fn percent(share: f64) -> String {
    let percent = share * 100.0;
    if percent > 0.0 && percent < 0.05 {
        "<0.1%".into()
    } else if percent == 0.0 || percent >= 9.95 {
        format!("{percent:.0}%")
    } else {
        format!("{percent:.1}%")
    }
}

/// A length of time, to the minute once it reaches one.
fn span(secs: f64) -> String {
    let secs = secs.round() as u64;
    let shown = if secs < 60 {
        secs
    } else {
        (secs + 30) / 60 * 60
    };
    format_duration(shown)
}

fn whole(count: f64) -> String {
    format!("{count:.0}")
}

/// `12 prev · +50%`: the earlier amount and how far the current one is from
/// it. Nothing without an earlier amount.
fn grew(
    current: Option<f64>,
    earlier: Option<f64>,
    show: impl Fn(f64) -> String,
) -> Option<String> {
    let earlier = earlier?;
    let shown = format!("{} prev", show(earlier));
    Some(match current {
        Some(current) if earlier > 0.0 => {
            let change = ((current / earlier - 1.0) * 100.0).round();
            if change == 0.0 {
                format!("{shown} · ±0%")
            } else {
                format!("{shown} · {change:+.0}%")
            }
        }
        _ => shown,
    })
}

/// `8% prev · +1.5 pt`: the earlier share and the percentage points since.
fn moved(current: Option<f64>, earlier: Option<f64>) -> Option<String> {
    let earlier = earlier?;
    let shown = format!("{} prev", percent(earlier));
    Some(match current {
        Some(current) => {
            let change = ((current - earlier) * 1000.0).round() / 10.0;
            if change == 0.0 {
                format!("{shown} · ±0 pt")
            } else {
                format!("{shown} · {change:+.1} pt")
            }
        }
        None => shown,
    })
}

/// The earlier amount of dollars, with the change since only when neither
/// amount is a lower bound. `bounds` are the current one's and the earlier.
fn spent_before(current: Option<f64>, earlier: Option<f64>, bounds: [bool; 2]) -> Option<String> {
    if bounds == [false; 2] {
        return grew(current, earlier, money);
    }
    Some(format!("{} prev", at_least(money(earlier?), bounds[1])))
}

/// A tile whose note joins what there is to say.
fn tile(label: &str, value: String, notes: impl IntoIterator<Item = Option<String>>) -> StatItem {
    let note = notes.into_iter().flatten().collect::<Vec<_>>().join(" · ");
    let tile = StatItem::new(label, value);
    if note.is_empty() {
        tile
    } else {
        tile.sub(note)
    }
}

/// What `spend` cost, as far as its requests have a price.
pub(super) fn cost_text(spend: &Spend) -> String {
    if spend.unpriced == 0 {
        money(spend.cost)
    } else if spend.cost > 0.0 {
        at_least(money(spend.cost), true)
    } else {
        "Unpriced".into()
    }
}

fn spend_cell(spend: &Spend) -> TextCell {
    if spend.requests == 0 {
        return TextCell::new(EMPTY);
    }
    let requests = format!(
        "{} request{}",
        spend.requests,
        plural(spend.requests as usize)
    );
    TextCell::new(cost_text(spend)).title(if spend.unpriced == 0 {
        requests
    } else {
        format!("{requests}, {} without a price", spend.unpriced)
    })
}

/// A share of `whole`, marked in `alarm` when there is a `part`.
fn share_cell(share: Option<f64>, part: u32, whole: u32, alarm: Option<Tone>) -> TextCell {
    let Some(share) = share else {
        return TextCell::new(EMPTY);
    };
    let cell = TextCell::new(percent(share)).title(format!("{part} of {whole}"));
    match alarm {
        Some(tone) if part > 0 => cell.dot(tone),
        _ => cell,
    }
}

fn cost_cell(tally: &Tally) -> TextCell {
    let Some(cost) = tally.cost() else {
        return TextCell::new(EMPTY).title("No usage is read");
    };
    let cell = TextCell::new(at_least(money(cost), tally.partial()));
    if tally.partial() {
        cell.title(format!(
            "Usage of {} of {} sessions, {} of its requests without a price",
            tally.read, tally.sessions, tally.spend.unpriced
        ))
    } else {
        cell
    }
}

fn task_row(task: &str, tally: &Tally) -> TableRow {
    TableRow::new(task)
        .cell("task", task)
        .cell("executions", tally.executions.to_string())
        .cell("changes", tally.changes.to_string())
        .cell(
            "duration",
            tally.mean_secs().map_or_else(|| EMPTY.to_owned(), span),
        )
        .cell("cost", cost_cell(tally))
        .cell(
            "per_change",
            tally.cost_per_change().map_or_else(
                || EMPTY.to_owned(),
                |cost| at_least(money(cost), tally.unpriced()),
            ),
        )
        .cell(
            "avoided",
            share_cell(
                tally.avoidance(),
                tally.avoided,
                tally.avoided + tally.executions,
                None,
            ),
        )
        .cell(
            "failed",
            share_cell(
                tally.failure_rate(),
                tally.failed,
                tally.executions,
                Some(Tone::Error),
            ),
        )
        .cell(
            "attention",
            share_cell(
                tally.attention_rate(),
                tally.asked,
                tally.executions,
                Some(Tone::Warning),
            ),
        )
}

fn no_change_cost(spend: &NoChangeSpend) -> Option<String> {
    spend
        .cost()
        .map(|cost| at_least(money(cost), spend.partial()))
}

fn wait_cell(tally: &Tally, kind: WaitKind) -> TextCell {
    let wait = tally.wait(kind);
    let unclassified = tally.wait(WaitKind::Unclassified).present();
    let text = if wait.present() {
        at_least(span(wait.seconds), unclassified)
    } else {
        EMPTY.to_owned()
    };
    let note = if unclassified {
        "; some PR wait time is unclassified"
    } else {
        ""
    };
    TextCell::new(text).title(format!(
        "Total in the selected period, including {} open wait{}{note}",
        wait.open,
        plural(wait.open as usize),
    ))
}

fn diagnostics(rows: &[(&str, &Tally)], f: &Filters) -> ui::Card<()> {
    let figure = |id: &str, head: &str, priority: f64| {
        Column::new(id, head)
            .priority(priority)
            .align(TextAlign::End)
    };
    let mut card = layout::card("Task outcomes and waits", ui::Icon::Clock)
        .key("task-outcomes")
        .meta("Matching tasks")
        .collapsible(true);
    if rows
        .iter()
        .any(|(_, tally)| tally.wait(WaitKind::Unclassified).present())
    {
        card = card.child(
            ui::text("Some older PR waits cannot be classified as human or merge waits.")
                .tone(Tone::Muted),
        );
    }
    card.child(
        f.table(ui::table()
            .key("task-diagnostics")
            .col(Column::new("task", "Task").priority(7.).grow(1.))
            .col(figure("streak", "Agent no-change streak", 6.))
            .col(figure("cost", "No-change cost", 5.))
            .col(figure("human_wait", "Human wait", 4.))
            .col(figure("merge_wait", "Merge wait", 3.))
            .col(figure("lock_skips", "Lock skips", 2.))
            .col(figure("resolved", "Follow-up resolved", 1.))
            .rows(rows.iter().map(|&(task, tally)| {
                let cost = &tally.no_change_spend;
                TableRow::new(task)
                    .cell("task", task)
                    .cell("streak", tally.no_change_streak.to_string())
                    .cell(
                        "cost",
                        TextCell::new(no_change_cost(cost).unwrap_or_else(|| EMPTY.to_owned()))
                            .title(format!(
                                "Usage read for {} of {} agent no-change runs; {} requests without a price",
                                cost.read, cost.runs, cost.spend.unpriced,
                            )),
                    )
                    .cell("human_wait", wait_cell(tally, WaitKind::Human))
                    .cell("merge_wait", wait_cell(tally, WaitKind::Merge))
                    .cell("lock_skips", tally.lock_skips.to_string())
                    .cell("resolved", share_cell(tally.follow_up_rate(), tally.resolved, tally.followed_up, None))
            }).collect::<Vec<_>>())),
    )
}

fn source_run(label: impl Into<String>, id: &str) -> ui::Button<()> {
    ui::button(label)
        .key(format!("jump-run-{id}"))
        .icon(ui::Icon::History)
        .title(id)
        .on_click(())
}

fn recommendations<'a>(
    rows: &[(&str, &Tally)],
    recent: impl DoubleEndedIterator<Item = &'a RunFacts>,
    now: DateTime<Utc>,
) -> Option<ui::Card<()>> {
    let mut latest_no_change = HashMap::new();
    if rows.iter().any(|(_, tally)| tally.no_change_streak >= 3) {
        for run in recent
            .rev()
            .filter(|r| r.reason == Some(OutcomeReason::AgentNoChanges))
        {
            latest_no_change
                .entry(run.task_id.as_str())
                .or_insert(run.id.as_str());
        }
    }
    let mut card = None;
    for &(task, tally) in rows {
        let mut suggest = |row: ui::Row<()>| {
            let current = card.take().unwrap_or_else(|| {
                layout::card("Recommendations", ui::Icon::Info)
                    .key("recommendations")
                    .meta("Matching tasks")
            });
            card = Some(current.child(row));
        };
        if tally.no_change_streak >= 3 {
            let spending = no_change_cost(&tally.no_change_spend).map_or_else(
                || "cost unavailable for agent no-change runs this period".to_owned(),
                |cost| format!("{cost} spent on agent no-change runs this period"),
            );
            let mut recommendation = layout::toolbar().child(ui::text(format!(
                "{task}: {} consecutive agent no-change runs; {spending}. Consider adding a preflight check.",
                tally.no_change_streak,
            )));
            if let Some(id) = latest_no_change.get(task) {
                recommendation = recommendation.child(source_run("Open latest run", id));
            }
            suggest(recommendation);
        }
        if let Some(block) = &tally.review_block
            && now - block.since >= TimeDelta::hours(24)
            && tally.last_lock_skip.is_some_and(|skip| skip >= block.since)
        {
            suggest(
                layout::toolbar()
                    .child(ui::text(format!(
                        "{task}: blocked for {}; {} same-task lock skip{} this period.",
                        span((now - block.since).as_seconds_f64()),
                        tally.lock_skips,
                        plural(tally.lock_skips as usize),
                    )))
                    .child(source_run(
                        format!("Review run {}.", block.run_id),
                        &block.run_id,
                    )),
            );
        }
    }
    card
}

/// What a column sorts the tasks by.
fn sort_key(column: &str, tally: &Tally) -> Option<f64> {
    match column {
        "executions" => Some(f64::from(tally.executions)),
        "changes" => Some(f64::from(tally.changes)),
        "duration" => tally.mean_secs(),
        "per_change" => tally.cost_per_change(),
        "avoided" => tally.avoidance(),
        "failed" => tally.failure_rate(),
        "attention" => tally.attention_rate(),
        _ => tally.cost(),
    }
}

#[derive(Clone, Copy)]
enum CountMetric {
    Runs,
    Executions,
    Changes,
    Failed,
    Skipped,
    NoChanges,
}

impl CountMetric {
    const ALL: [Self; 6] = [
        Self::Runs,
        Self::Executions,
        Self::Changes,
        Self::Failed,
        Self::Skipped,
        Self::NoChanges,
    ];

    fn key(self) -> &'static str {
        match self {
            Self::Runs => "insight-count-runs",
            Self::Executions => "insight-count-executions",
            Self::Changes => "insight-count-changes",
            Self::Failed => "insight-count-failed",
            Self::Skipped => "insight-count-skipped",
            Self::NoChanges => "insight-count-no-changes",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Runs => "Recorded runs",
            Self::Executions => "Executions",
            Self::Changes => "Changes",
            Self::Failed => "Failed executions",
            Self::Skipped => "Skipped",
            Self::NoChanges => "No changes",
        }
    }

    fn count(self, tally: &Tally) -> u32 {
        match self {
            Self::Runs => tally.occurrences,
            Self::Executions => tally.executions,
            Self::Changes => tally.changes,
            Self::Failed => tally.failed,
            Self::Skipped => tally.skipped,
            Self::NoChanges => tally.no_changes,
        }
    }

    fn includes(self, run: &RunFacts) -> bool {
        match self {
            Self::Runs => true,
            Self::Executions => fate_of(run) == Fate::Executed,
            Self::Changes => run.status == RunStatus::Success && fate_of(run) == Fate::Executed,
            Self::Failed => {
                matches!(run.status, RunStatus::Failed | RunStatus::TimedOut)
                    && fate_of(run) == Fate::Executed
            }
            Self::Skipped => run.status == RunStatus::Skipped,
            Self::NoChanges => run.status == RunStatus::NoChanges,
        }
    }

    fn tile(
        self,
        now: &Tally,
        earlier: Option<&Tally>,
        note: Option<String>,
        title: impl Into<String>,
    ) -> (StatItem, &'static str) {
        let count = self.count(now);
        let item = tile(
            self.label(),
            count.to_string(),
            [
                note,
                grew(
                    Some(f64::from(count)),
                    earlier.map(|tally| f64::from(self.count(tally))),
                    whole,
                ),
            ],
        )
        .title(title);
        let item = if matches!(self, Self::Failed) && count > 0 {
            item.tone(Tone::Error)
        } else {
            item
        };
        (item, if count > 0 { self.key() } else { "" })
    }
}

/// The recorded runs, including outcomes that never reached execution.
fn outcomes(now: &Tally, earlier: Option<&Tally>) -> ui::Row<()> {
    layout::summary([
        CountMetric::Runs.tile(now, earlier, None, "All runs recorded in this period"),
        CountMetric::Failed.tile(now, earlier, None, "Executions that failed or timed out"),
        CountMetric::Skipped.tile(now, earlier, None, "Runs recorded as skipped"),
        CountMetric::NoChanges.tile(now, earlier, None, "Runs that ended with no changes"),
    ])
    .key("period-outcomes")
}

/// How much ran, and how much of it pre-run checks spared.
fn activity(now: &Tally, earlier: Option<&Tally>) -> ui::Row<()> {
    let starts = now.avoided + now.executions;
    layout::summary([
        CountMetric::Executions.tile(
            now,
            earlier,
            None,
            format!(
                "Runs that started omp, or failed on their way there, of {} recorded",
                now.occurrences
            ),
        ),
        CountMetric::Changes.tile(
            now,
            earlier,
            metrics::ratio(now.changes, now.executions)
                .map(|share| format!("{} of executions", percent(share))),
            "Executions that ended with outcome success",
        ),
        (
            tile(
                "Avg duration",
                now.mean_secs().map_or_else(|| EMPTY.to_owned(), span),
                [grew(
                    now.mean_secs(),
                    earlier.and_then(Tally::mean_secs),
                    span,
                )],
            )
            .title(
                "Mean length of an execution's last segment, without the wait for a human before it",
            ),
            "",
        ),
        (
            tile(
                "Preflight avoided",
                now.avoidance().map_or_else(|| EMPTY.to_owned(), percent),
                [
                    (starts > 0).then(|| format!("{} of {starts} starts", now.avoided)),
                    moved(now.avoidance(), earlier.and_then(Tally::avoidance)),
                ],
            )
            .title(format!(
                "Runs pre-run checks ended as no changes before omp started; failing preflight checks skipped {}",
                now.check_failures
            )),
            "",
        ),
    ])
    .key("activity-summary")
}

/// What the executions cost, and how often they went wrong.
fn spending(now: &Tally, earlier: Option<&Tally>) -> ui::Stats<()> {
    let rate =
        |label: &str, about: &str, count: u32, tone: Tone, share: fn(&Tally) -> Option<f64>| {
            let item = tile(
                label,
                share(now).map_or_else(|| EMPTY.to_owned(), percent),
                [
                    (now.executions > 0).then(|| format!("{count} of {}", now.executions)),
                    moved(share(now), earlier.and_then(share)),
                ],
            )
            .title(about);
            if count > 0 { item.tone(tone) } else { item }
        };
    ui::stats([
        tile(
            "Cost",
            now.cost().map_or_else(
                || EMPTY.to_owned(),
                |cost| at_least(money(cost), now.partial()),
            ),
            [
                (now.read < now.sessions)
                    .then(|| format!("{} of {} sessions", now.read, now.sessions)),
                spent_before(
                    now.cost(),
                    earlier.and_then(Tally::cost),
                    [now.partial(), earlier.is_some_and(Tally::partial)],
                ),
            ],
        )
        .title("What omp priced the requests of the executions at, in US dollars"),
        tile(
            "Cost / change",
            now.cost_per_change().map_or_else(
                || EMPTY.to_owned(),
                |cost| at_least(money(cost), now.unpriced()),
            ),
            [spent_before(
                now.cost_per_change(),
                earlier.and_then(Tally::cost_per_change),
                [now.unpriced(), earlier.is_some_and(Tally::unpriced)],
            )],
        )
        .title("Cost of the executions whose usage is read, for each change among them"),
        rate(
            "Failure rate",
            "Executions that ended failed or timed out",
            now.failed,
            Tone::Error,
            Tally::failure_rate,
        ),
        rate(
            "Attention rate",
            "Executions that waited for a human at least once",
            now.asked,
            Tone::Warning,
            Tally::attention_rate,
        ),
    ])
}

// Polling totals are daily, not an exact rolling window like run history.
fn poll_start(now: DateTime<Utc>, days: u32) -> NaiveDate {
    now.date_naive() - TimeDelta::days(i64::from(days) - 1)
}

struct PollReport {
    total: PollStats,
    tasks: BTreeMap<String, PollStats>,
}

impl PollReport {
    fn new(tasks: BTreeMap<String, PollStats>) -> Self {
        let mut total = PollStats::default();
        for stats in tasks.values() {
            total.checks += stats.checks;
            total.work += stats.work;
            total.launches += stats.launches;
        }
        Self { total, tasks }
    }

    fn rate(stats: &PollStats) -> Option<f64> {
        (stats.checks > 0).then(|| stats.work as f64 / stats.checks as f64)
    }

    fn card(&self, f: &Filters, days: u32) -> ui::Card<()> {
        let rate = |stats: &PollStats| Self::rate(stats).map_or_else(|| EMPTY.to_owned(), percent);
        let rows = self
            .tasks
            .iter()
            .filter(|(id, _)| f.matches([id.as_str()]))
            .map(|(id, stats)| {
                TableRow::new(id)
                    .cell("task", id.as_str())
                    .cell("checks", stats.checks.to_string())
                    .cell("work", stats.work.to_string())
                    .cell("rate", rate(stats))
                    .cell("launches", stats.launches.to_string())
            })
            .collect::<Vec<_>>();
        let total = self.total;
        let summary = ui::stats([
            StatItem::new("Poll checks", total.checks.to_string()),
            StatItem::new("Work detection rate", rate(&total))
                .sub(format!("{} of {} checks", total.work, total.checks)),
            StatItem::new("omp starts", total.launches.to_string())
                .title("Polling runs that started omp, excluding loop continuations"),
        ]);
        let table = ui::table()
            .key("poll-tasks")
            .col(Column::new("task", "Task").priority(5.).grow(1.))
            .col(
                Column::new("checks", "Checks")
                    .priority(4.)
                    .align(TextAlign::End),
            )
            .col(
                Column::new("work", "Work found")
                    .priority(1.)
                    .align(TextAlign::End),
            )
            .col(
                Column::new("rate", "Detection rate")
                    .priority(3.)
                    .align(TextAlign::End),
            )
            .col(
                Column::new("launches", "omp starts")
                    .priority(2.)
                    .align(TextAlign::End),
            )
            .empty("No matching polling tasks")
            .rows(rows);
        layout::card("Polling", ui::Icon::Chart)
            .key("insights-polling")
            .meta(format!("All tasks · Last {days} UTC days including today"))
            .collapsible(true)
            .child(summary)
            .child(f.table(table))
    }

    fn json(&self, since: NaiveDate, group: Option<Group>) -> Value {
        let figures = |s: &PollStats| {
            json!({
                "checks": s.checks, "work": s.work, "work_rate": Self::rate(s), "launches": s.launches
            })
        };
        let mut value = figures(&self.total);
        value["since_utc"] = json!(since);
        if group != Some(Group::Model) {
            value["tasks"] = self
                .tasks
                .iter()
                .map(|(task, stats)| (task.clone(), figures(stats)))
                .collect();
        }
        value
    }
}

/// Older runs can contribute wait time without spending in the report window.
fn wants(runs: &[RunFacts], since: DateTime<Utc>) -> Vec<Want> {
    runs.iter()
        .filter(|run| run.created_at >= since)
        .filter_map(|run| {
            Some(Want {
                transcript: run.transcript.clone()?,
                live: run.finished_at.is_none(),
            })
        })
        .collect()
}

impl Insights {
    /// Read the runs again and ask for their usage without waiting for it:
    /// a later refresh shows what was read meanwhile.
    pub fn refresh(&mut self, paths: &Paths, now: DateTime<Utc>) -> Result<()> {
        let [_, since] = metrics::starts(PERIODS[2], now);
        let asked = match task_store(paths)? {
            Some(store) => {
                let runs = store.run_facts(since)?;
                let mut polls = BTreeMap::new();
                for days in PERIODS.into_iter().rev() {
                    let stats = store.poll_stats(poll_start(now, days))?;
                    if stats.is_empty() {
                        break;
                    }
                    polls.insert(days, PollReport::new(stats));
                }
                self.polls = polls;
                self.runs = runs;
                self.ask(paths, since)
            }
            // Nothing ran yet: there is nothing to read, and nothing is written.
            None => {
                self.runs.clear();
                self.polls.clear();
                Ok(())
            }
        };
        self.read_at = Some(now);
        self.summarize(now);
        // The runs are shown even when their usage cannot be asked for.
        asked
    }

    /// Reflect transcripts read by the worker without rereading history or
    /// moving the report window.
    pub(super) fn refresh_usage(&mut self) {
        if let Some(at) = self.read_at
            && self.usage.is_some()
        {
            self.summarize(at);
        }
    }

    /// Ask for the usage of the runs' conversations, starting the reader
    /// with the first of them.
    fn ask(&mut self, paths: &Paths, since: DateTime<Utc>) -> Result<()> {
        let wanted = wants(&self.runs, since);
        if self.usage.is_none() && !wanted.is_empty() {
            self.usage = Some(Ledger::open(paths.state_dir.join(CACHE))?);
        }
        match &self.usage {
            Some(usage) => usage.request(wanted),
            None => Ok(()),
        }
    }

    /// Apply a control of the tab: only the period has one.
    pub fn change(&mut self, key: &str, value: &str) {
        if key == "period"
            && let Ok(days) = value.parse::<u32>()
            && PERIODS.contains(&days)
        {
            self.set_days(days);
        }
    }

    pub(super) fn view_settings(&self) -> Value {
        let (column, descending) = self.order();
        json!({ "days": self.days, "column": column, "descending": descending })
    }

    pub(super) fn apply_view_settings(&mut self, state: &Value) -> Result<()> {
        let ViewSettings {
            days,
            column,
            descending,
        } = ViewSettings::deserialize(state)?;
        eyre::ensure!(
            PERIODS.contains(&days),
            "Invalid Insights period: {days} days"
        );
        eyre::ensure!(
            column == "task" || TASK_FIGURES.iter().any(|&(key, _, _)| key == column),
            "Unknown Insights sort column: {column}"
        );
        self.set_days(days);
        self.column = column;
        self.descending = descending;
        Ok(())
    }

    fn set_days(&mut self, days: u32) {
        if self.days != days {
            self.days = days;
            if let Some(at) = self.read_at {
                self.summarize(at);
            }
        }
    }

    /// The period the visible figures were calculated for, not a sliding
    /// window recalculated when someone opens or pages through its history.
    pub(super) fn history_period(&self) -> Option<(u32, [DateTime<Utc>; 2])> {
        let end = self.read_at?;
        let [start, _] = metrics::starts(self.days, end);
        Some((self.days, [start, end]))
    }

    fn period_runs(&self) -> impl DoubleEndedIterator<Item = &RunFacts> {
        let period = self.history_period();
        self.runs.iter().filter(move |run| {
            period.is_some_and(|(_, [start, end])| (start..=end).contains(&run.created_at))
        })
    }

    pub(super) fn history_reason(&self, key: &str) -> Option<OutcomeReason> {
        OutcomeReason::ALL
            .into_iter()
            .find(|&reason| reason.key() == key && self.report.reasons[0][reason as usize] > 0)
    }

    pub(super) fn reason_ids(&self, reason: OutcomeReason) -> impl Iterator<Item = &str> {
        self.period_runs()
            .filter(move |run| run.reason == Some(reason))
            .map(|run| run.id.as_str())
    }

    /// The all-task population behind a summary count, from the displayed snapshot.
    pub(super) fn count_runs(&self, metric: &str) -> Option<(&'static str, HashSet<String>)> {
        self.read_at?;
        let metric = CountMetric::ALL
            .into_iter()
            .find(|entry| entry.key().strip_prefix(COUNT_HISTORY_PREFIX) == Some(metric))?;
        let ids = self
            .period_runs()
            .filter(|run| metric.includes(run))
            .map(|run| run.id.clone())
            .collect();
        Some((metric.label(), ids))
    }

    /// The tasks shown, in the order shown.
    pub fn visible(&self, f: &Filters) -> impl Iterator<Item = &str> {
        self.rows(f).into_iter().map(|(task, _)| task)
    }

    pub fn view(&self, header: ui::Col<()>, f: &Filters, _now: DateTime<Utc>) -> View {
        let page = ui::col().gap("md");
        let summary = layout::card("Summary", ui::Icon::Chart)
            .key("summary")
            .meta("All tasks");
        let controls = Some(self.controls());
        // Figures of a history that could not be read would all read as zero.
        let Some(read_at) = self.read_at else {
            let summary = summary
                .child(self.period_context(false))
                .child(layout::empty(
                    "Run history not loaded",
                    ui::Icon::History,
                    "Use Refresh to read recorded runs.",
                ));
            return layout::screen(
                header,
                f.toolbar(
                    page.child(summary),
                    "Search tasks",
                    0,
                    0,
                    controls,
                    Vec::new(),
                ),
            );
        };
        let [current, previous] = &self.report.periods;
        // An earlier period without a run is nothing to compare with.
        let earlier = (previous.occurrences > 0).then_some(previous);
        let rows = self.rows(f);
        let total = self.report.tasks[0].len();
        let summary = summary
            .child(self.period_context(earlier.is_some()))
            .child(outcomes(current, earlier))
            .child(activity(current, earlier))
            .child(spending(current, earlier));
        let page = f.toolbar(
            page.child(summary),
            "Search tasks",
            rows.len(),
            total,
            controls,
            Vec::new(),
        );
        let page = page.children(
            self.polls
                .get(&self.days)
                .map(|polls| polls.card(f, self.days)),
        );
        let mut page = if rows.is_empty() {
            let empty = if total == 0 {
                layout::empty(
                    &format!("No runs in the last {} days", self.days),
                    ui::Icon::History,
                    "Choose a longer period or run a task, then use Refresh.",
                )
            } else {
                layout::empty(
                    "No matching tasks",
                    ui::Icon::Search,
                    "Clear the task search or try another term.",
                )
            };
            page.child(empty.frame(true))
        } else {
            page.child(f.table(self.table(&rows, f)))
                .child(diagnostics(&rows, f))
        };
        if let Some(recommendations) = recommendations(&rows, self.period_runs(), read_at) {
            page = page.child(recommendations);
        }
        if let Some(reasons) = self.outcome_reasons() {
            page = page.child(reasons);
        }
        if let Some(costs) = self.costs(f) {
            page = page.child(costs);
        }
        layout::screen(header, page)
    }

    fn summarize(&mut self, now: DateTime<Utc>) {
        let (runs, days) = (&self.runs, self.days);
        self.report = match &self.usage {
            Some(usage) => usage.read(|sessions| {
                Report::new(runs, |transcript| sessions.reading(transcript), days, now)
            }),
            None => Report::new(runs, |_| Reading::Pending, days, now),
        };
    }

    /// The column and direction the tasks are sorted by.
    fn order(&self) -> (&str, bool) {
        if self.column.is_empty() {
            ("cost", true)
        } else {
            (self.column.as_str(), self.descending)
        }
    }

    /// The tasks `f` lets through, sorted.
    fn rows(&self, f: &Filters) -> Vec<(&str, &Tally)> {
        let (column, descending) = self.order();
        let mut rows: Vec<_> = self.report.tasks[0]
            .iter()
            .filter(|(task, _)| f.matches([task.as_str()]))
            .map(|(task, tally)| (task.as_str(), tally))
            .collect();
        rows.sort_by(|(a_task, a), (b_task, b)| {
            let by_name = a_task.cmp(b_task);
            if column == "task" {
                return if descending {
                    by_name.reverse()
                } else {
                    by_name
                };
            }
            let (a, b) = (sort_key(column, a), sort_key(column, b));
            // Whatever the direction, what is unknown comes last.
            a.is_none()
                .cmp(&b.is_none())
                .then_with(|| {
                    let order = match (a, b) {
                        (Some(a), Some(b)) => a.total_cmp(&b),
                        _ => Ordering::Equal,
                    };
                    if descending { order.reverse() } else { order }
                })
                .then(by_name)
        });
        rows
    }

    fn period_context(&self, compared: bool) -> ui::TextNode<()> {
        let days = self.days;
        let basis = "runs counted by record time";
        let text = match (self.read_at.is_some(), compared) {
            (false, _) => format!("Last {days} days · {basis}"),
            (true, true) => format!("Last {days} days · {basis} · prev is the {days} days before"),
            (true, false) => {
                format!("Last {days} days · {basis} · no runs in the {days} days before")
            }
        };
        ui::text(text).tone(Tone::Muted)
    }

    fn controls(&self) -> ui::Row<()> {
        let history = ui::button("Open period history")
            .key(PERIOD_HISTORY)
            .icon(ui::Icon::History)
            .on_click(());
        let history = if self.read_at.is_some() {
            history
        } else {
            history.disabled("Run history is not loaded.")
        };
        layout::toolbar()
            .key("scope")
            .child(
                ui::select()
                    .key("period")
                    .label("Period")
                    .value(self.days.to_string())
                    .options(PERIODS.map(|days| {
                        SelectOption::new(days.to_string(), format!("Last {days} days"))
                    })),
            )
            .child(history)
    }

    fn outcome_reasons(&self) -> Option<ui::Card<()>> {
        let mut counts = OutcomeReason::ALL
            .into_iter()
            .zip(&self.report.reasons[0])
            .filter(|&(_, count)| *count > 0)
            .peekable();
        counts.peek()?;
        let row = counts.fold(layout::toolbar(), |row, (reason, count)| {
            let label = reason_label(reason);
            let figure = if reason == OutcomeReason::AgentNoChanges {
                let spend = &self.report.periods[0].no_change_spend;
                let cost = no_change_cost(spend).unwrap_or_else(|| "cost unavailable".to_owned());
                format!("{label}: {count} ({cost})")
            } else {
                format!("{label}: {count}")
            };
            row.child(
                ui::button(figure)
                    .key(format!("{REASON_HISTORY_PREFIX}{}", reason.key()))
                    .icon(ui::Icon::History)
                    .title("Open the runs behind this count")
                    .on_click(()),
            )
        });
        Some(
            layout::card("No-change and skip reasons", ui::Icon::History)
                .key("outcome-reasons")
                .meta("All tasks")
                .collapsible(true)
                .child(row),
        )
    }

    /// Why the cost of the period is not the whole cost.
    fn caveats(&self) -> Vec<String> {
        let [current, previous] = &self.report.periods;
        let mut caveats = Vec::new();
        let pending = (current.pending + previous.pending) as usize;
        if pending > 0 {
            caveats.push(format!(
                "Reading the usage of {pending} session{}…",
                plural(pending)
            ));
        }
        let unread = current.unavailable() as usize;
        if unread > 0 {
            caveats.push(format!(
                "{unread} session{} left no readable omp transcript, so what {} spent is unknown",
                plural(unread),
                if unread == 1 { "it" } else { "they" }
            ));
        }
        let unpriced = current.spend.unpriced as usize;
        if unpriced > 0 {
            let models: Vec<&str> = self
                .report
                .models
                .iter()
                .filter(|(_, periods)| periods[0].iter().any(|spend| spend.unpriced > 0))
                .map(|(model, _)| model.as_str())
                .collect();
            caveats.push(format!(
                "omp has no price for {unpriced} request{} to {}, so the cost leaves {} out",
                plural(unpriced),
                models.join(", "),
                if unpriced == 1 { "it" } else { "them" }
            ));
        }
        caveats
    }

    /// Who was paid, and why some of the cost may be missing.
    fn costs(&self, f: &Filters) -> Option<ui::Card<()>> {
        let models = &self.report.models;
        let caveats = self.caveats();
        if models.is_empty() && caveats.is_empty() {
            return None;
        }
        let title = if models.is_empty() {
            "Cost coverage"
        } else {
            "Cost by role and model"
        };
        let card = layout::card(title, ui::Icon::Chart)
            .key("insights-cost")
            .meta("All tasks")
            .collapsible(true)
            .children(
                caveats
                    .into_iter()
                    .map(|note| ui::text(note).tone(Tone::Muted)),
            );
        if models.is_empty() {
            return Some(card);
        }
        let paid = |period: usize, role: Role| self.report.paid(period, role);
        let priced: f64 = Role::ALL.iter().map(|&role| paid(0, role).cost).sum();
        let roles = Role::ALL.map(|role| {
            let (now, before) = (paid(0, role), paid(1, role));
            tile(
                role.label(),
                cost_text(&now),
                [
                    (priced > 0.0).then(|| format!("{} of the cost", percent(now.cost / priced))),
                    (before.requests > 0).then(|| format!("{} prev", cost_text(&before))),
                ],
            )
            .title(role.about())
        });
        let mut rows: Vec<(&str, Spend, Spend, &[Spend; 4])> = models
            .iter()
            .map(|(model, periods)| {
                let total = |period: usize| periods[period].iter().copied().sum::<Spend>();
                (model.as_str(), total(0), total(1), &periods[0])
            })
            .collect();
        rows.sort_by(|a, b| {
            b.1.cost
                .total_cmp(&a.1.cost)
                .then_with(|| b.2.cost.total_cmp(&a.2.cost))
                .then_with(|| a.0.cmp(b.0))
        });
        let rows = rows
            .into_iter()
            .map(|(model, now, before, by_role)| {
                let share = if priced > 0.0 && now.requests > 0 {
                    percent(now.cost / priced)
                } else {
                    EMPTY.to_owned()
                };
                let row = TableRow::new(model)
                    .cell("model", model)
                    .cell("total", spend_cell(&now))
                    .cell("share", share)
                    .cell("requests", now.requests.to_string())
                    .cell("before", spend_cell(&before));
                Role::ALL.iter().fold(row, |row, &role| {
                    row.cell(role.key(), spend_cell(&by_role[role.index()]))
                })
            })
            .collect::<Vec<_>>();
        let figure = |id: &str, head: &str, priority: f64| {
            Column::new(id, head)
                .priority(priority)
                .align(TextAlign::End)
        };
        Some(
            card.child(ui::stats(roles)).child(
                f.table(
                    ui::table()
                        .key("models")
                        .col(Column::new("model", "Model").priority(9.).grow(1.))
                        .col(figure("total", "Cost", 8.))
                        .col(figure("share", "Share", 5.))
                        .col(figure(Role::Main.key(), Role::Main.label(), 7.))
                        .col(figure(Role::Advisor.key(), Role::Advisor.label(), 6.))
                        .col(figure(Role::Subagent.key(), Role::Subagent.label(), 3.))
                        .col(figure(Role::Utility.key(), Role::Utility.label(), 2.))
                        .col(figure("requests", "Requests", 1.))
                        .col(figure("before", "Prev", 4.))
                        .rows(rows),
                ),
            ),
        )
    }

    fn table(&self, rows: &[(&str, &Tally)], f: &Filters) -> ui::Table<()> {
        let (column, descending) = self.order();
        let table = ui::table()
            .key("insights")
            .selectable(true)
            .selected(&f.selected)
            .sort(if descending {
                Sort::desc(column)
            } else {
                Sort::asc(column)
            })
            .col(
                Column::new("task", "Task")
                    .priority(9.)
                    .grow(1.)
                    .sortable(true),
            );
        TASK_FIGURES
            .into_iter()
            .fold(table, |table, (id, label, priority)| {
                table.col(
                    Column::new(id, label)
                        .priority(priority)
                        .align(TextAlign::End)
                        .sortable(true),
                )
            })
            .rows(
                rows.iter()
                    .map(|&(task, tally)| task_row(task, tally))
                    .collect::<Vec<_>>(),
            )
    }
}

/// What a report breaks a period down by.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Group {
    Task,
    Model,
}

/// The last `days` in figures for `reveil insights`: the whole of them, then
/// by task and by model unless `group_by` keeps one of the two, with the
/// `days` before them under `previous` when `compare` is set.
///
/// The runs are read from the store and their usage from the transcripts
/// before this returns; neither the daemon nor Tern takes part. A figure
/// that is not known is null, never zero, and `partial` marks a cost that
/// leaves something out.
pub(in crate::cli) fn report_json(
    paths: &Paths,
    days: u32,
    group_by: Option<&str>,
    compare: bool,
) -> Result<Value> {
    report_at(paths, days, group_by, compare, Utc::now())
}

fn report_at(
    paths: &Paths,
    days: u32,
    group_by: Option<&str>,
    compare: bool,
    now: DateTime<Utc>,
) -> Result<Value> {
    if !(1..=MAX_DAYS).contains(&days) {
        return Err(invalid(format!(
            "--days must be between 1 and {MAX_DAYS}, got {days}"
        )));
    }
    let group = match group_by {
        None => None,
        Some("task") => Some(Group::Task),
        Some("model") => Some(Group::Model),
        Some(other) => {
            return Err(invalid(format!(
                "--group-by must be task or model, got {other}"
            )));
        }
    };
    let [start, before] = metrics::starts(days, now);
    let needed = if compare { before } else { start };
    let store = task_store(paths)?;
    let runs = store
        .as_ref()
        .map(|s| s.run_facts(needed))
        .transpose()?
        .unwrap_or_default();
    let poll_since = poll_start(now, days);
    let polls = |since: NaiveDate, until: Option<NaiveDate>| -> Result<Option<Value>> {
        let Some(store) = &store else {
            return Ok(None);
        };
        let stats = if until.is_some() {
            store.poll_stats_until(since, until)?
        } else {
            store.poll_stats(since)?
        };
        Ok((!stats.is_empty()).then(|| PollReport::new(stats).json(since, group)))
    };
    let current_polls = polls(poll_since, None)?;
    let earlier_polls = if compare {
        polls(
            poll_since - TimeDelta::days(i64::from(days)),
            Some(poll_since),
        )?
    } else {
        None
    };
    drop(store);
    let [_, shown] = metrics::starts(PERIODS[2], now);
    let sessions = ledger::read_now(&paths.state_dir.join(CACHE), &wants(&runs, needed), shown);
    let report = Report::new(&runs, |transcript| sessions.reading(transcript), days, now);
    let mut json = Map::new();
    json.insert("days".into(), days.into());
    json.extend(period_json(&report, 0, group, [start, now]));
    if let Some(polls) = current_polls {
        json.insert("polling".into(), polls);
    }
    if compare {
        let mut previous = period_json(&report, 1, group, [before, start]);
        if let Some(polls) = earlier_polls {
            previous.insert("polling".into(), polls);
        }
        json.insert("previous".into(), previous.into());
    }
    Ok(json.into())
}

fn invalid(message: String) -> eyre::Report {
    CommandError::new(ErrorCode::InvalidArguments, message).into()
}

/// One period of `report` in figures, from its start to its end, by task and
/// by model as far as `group` keeps them.
fn period_json(
    report: &Report,
    period: usize,
    group: Option<Group>,
    [from, to]: [DateTime<Utc>; 2],
) -> Map<String, Value> {
    let all = &report.periods[period];
    let mut json = Map::new();
    json.insert("from".into(), json!(from));
    json.insert("to".into(), json!(to));
    // Runs count by creation time; a task can also have a wait carried over.
    json.insert("runs".into(), all.occurrences.into());
    json.insert("overall".into(), tally_json(all));
    json.insert(
        "reasons".into(),
        OutcomeReason::ALL
            .into_iter()
            .zip(report.reasons[period])
            .map(|(reason, count)| (reason.key(), count))
            .collect(),
    );
    if group != Some(Group::Model) {
        json.insert(
            "tasks".into(),
            report.tasks[period]
                .iter()
                .map(|(task, tally)| (task.clone(), task_tally_json(tally)))
                .collect(),
        );
    }
    if group != Some(Group::Task) {
        // A session that is not read may have paid any model in any role.
        let unread = all.read < all.sessions;
        json.insert(
            "roles".into(),
            Role::ALL
                .into_iter()
                .map(|role| (role.key(), spend_json(report.paid(period, role), unread)))
                .collect(),
        );
        json.insert(
            "models".into(),
            report
                .models
                .iter()
                .filter_map(|(model, periods)| {
                    let by_role = &periods[period];
                    let total: Spend = by_role.iter().copied().sum();
                    // A model without a request was paid in the other period.
                    (total.requests > 0).then(|| {
                        let mut paid = spend_json(total, unread);
                        paid["roles"] = Role::ALL
                            .into_iter()
                            .filter(|&role| by_role[role.index()].requests > 0)
                            .map(|role| (role.key(), spend_json(by_role[role.index()], unread)))
                            .collect();
                        (model.clone(), paid)
                    })
                })
                .collect(),
        );
    }
    json
}

/// The figures of `tally`: a rate of nothing and a cost nobody read are
/// null. The cost per change counts the read sessions only.
fn tally_json(tally: &Tally) -> Value {
    json!({
        "executions": tally.executions,
        "changes": tally.changes,
        "failed": tally.failed,
        "attention": tally.asked,
        "preflight_avoided": tally.avoided,
        "preflight_failed": tally.check_failures,
        "success_rate": metrics::ratio(tally.changes, tally.executions),
        "failure_rate": tally.failure_rate(),
        "attention_rate": tally.attention_rate(),
        "preflight_avoidance_rate": tally.avoidance(),
        "mean_duration_secs": tally.mean_secs(),
        "sessions": tally.sessions,
        "sessions_read": tally.read,
        "requests": tally.spend.requests,
        "unpriced_requests": tally.spend.unpriced,
        "cost_usd": dollars(tally.cost(), tally.partial()),
        "cost_per_change_usd": dollars(tally.cost_per_change(), tally.unpriced()),
        "partial": tally.partial(),
    })
}

/// The same task diagnostics as the dashboard, for one comparison period.
fn task_tally_json(tally: &Tally) -> Value {
    let mut task = tally_json(tally);
    task["no_change_streak"] = tally.no_change_streak.into();
    task["no_change_cost_usd"] = tally.no_change_spend.cost().into();
    task["no_change_cost_partial"] = tally.no_change_spend.partial().into();
    task["human_wait_secs"] = tally.wait(WaitKind::Human).seconds.into();
    task["merge_wait_secs"] = tally.wait(WaitKind::Merge).seconds.into();
    task["unclassified_wait_secs"] = tally.wait(WaitKind::Unclassified).seconds.into();
    task["lock_skips"] = tally.lock_skips.into();
    task["follow_ups"] = tally.followed_up.into();
    task["follow_ups_resolved"] = tally.resolved.into();
    task["follow_up_resolution_rate"] = tally.follow_up_rate().into();
    task
}

/// What `spend` is known to have cost. `unread` says that sessions of its
/// period are not read, which leaves every amount of the period a lower
/// bound.
fn spend_json(spend: Spend, unread: bool) -> Value {
    let partial = unread || spend.unpriced > 0;
    json!({
        "requests": spend.requests,
        "unpriced_requests": spend.unpriced,
        "cost_usd": dollars(Some(spend.cost), partial),
        "partial": partial,
    })
}

/// Dollars as far as they are known. A lower `bound` of nothing says
/// nothing, so it is unknown rather than zero.
fn dollars(amount: Option<f64>, bound: bool) -> Option<f64> {
    amount.filter(|&amount| amount > 0.0 || !bound)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::costs::fixtures::{reply, side_request};
    use crate::model::{FollowUp, NativeSession, RunRecord};
    use crate::store::{RunEvent, Store};
    use std::path::{Path, PathBuf};
    use std::time::Duration;
    use tern_sdk::Key;

    fn at() -> DateTime<Utc> {
        "2026-12-01T00:00:00Z".parse().unwrap()
    }

    fn paths(dir: &Path) -> Paths {
        Paths {
            config: dir.join("config.toml"),
            state_dir: dir.to_owned(),
            socket: dir.join("daemon.sock"),
            database: dir.join("state.sqlite3"),
            runs_dir: dir.join("runs"),
        }
    }

    /// A run of `task` recorded `days` before `at` that never started.
    fn record(id: &str, task: &str, days: i64, status: RunStatus) -> RunRecord {
        let created = at() - TimeDelta::days(days);
        RunRecord {
            id: id.into(),
            task_id: task.into(),
            scheduled_at: created,
            created_at: created,
            updated_at: created,
            started_at: None,
            first_started_at: None,
            finished_at: None,
            status,
            repo: PathBuf::from("/repo"),
            timeout_secs: 3600,
            branch: String::new(),
            worktree: None,
            cleanup: None,
            result_path: PathBuf::from("/tmp/result.json"),
            target: None,
            native_session: None,
            deadline: None,
            summary: None,
            approval: None,
            artifacts: Vec::new(),
            released: true,
            prompt_submitted: false,
            saw_activity: false,
            tab_closed: false,
            segment: 0,
            report_stamp: None,
            awaiting_stop: false,
            interrupt_sent: false,
            manual: false,
            rescheduled: false,
            polled: false,
            preflight_key: None,
            worker_id: None,
            requested_worker: None,
            loop_state: None,
        }
    }

    /// The same run after it held a slot for `minutes`.
    fn started(mut run: RunRecord, minutes: i64) -> RunRecord {
        run.started_at = Some(run.created_at);
        run.first_started_at = run.started_at;
        run.finished_at = Some(run.created_at + TimeDelta::minutes(minutes));
        run
    }

    /// The same run with an omp conversation, saved in `sessions` under the
    /// run's ID.
    fn executed(mut run: RunRecord, sessions: &Path) -> RunRecord {
        let transcript = sessions.join(format!("{}.jsonl", run.id));
        run.native_session = Some(NativeSession {
            source: "reveil:omp".into(),
            agent: "omp".into(),
            kind: "path".into(),
            value: transcript.to_string_lossy().into_owned(),
        });
        run
    }

    /// A state directory whose store holds `runs`.
    fn state(dir: &Path, runs: &[RunRecord]) -> Paths {
        let paths = paths(dir);
        let mut store = Store::open(&paths.database).unwrap();
        for run in runs {
            store.save(run, "recorded").unwrap();
        }
        paths
    }

    /// Refresh history once, then reflect the background ledger as it fills.
    fn settle(insights: &mut Insights, paths: &Paths) {
        insights.refresh(paths, at()).unwrap();
        for _ in 0..2000 {
            insights.refresh_usage();
            if insights
                .report
                .periods
                .iter()
                .all(|tally| tally.pending == 0)
            {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("the usage was never read");
    }

    fn shown(insights: &Insights, f: &Filters) -> String {
        insights.view(ui::col(), f, at()).plain(200)
    }

    /// The cells of the table row of `task`.
    fn row<'a>(text: &'a str, task: &str) -> Vec<&'a str> {
        text.lines()
            .find(|line| line.split_whitespace().next() == Some(task))
            .unwrap_or_else(|| panic!("no row of {task} in:\n{text}"))
            .split_whitespace()
            .collect()
    }

    #[test]
    fn checks_without_runs_are_counted_by_utc_day_and_not_as_executions() {
        let dir = tempfile::tempdir().unwrap();
        let paths = state(dir.path(), &[]);
        let db = Store::open(&paths.database).unwrap();
        db.record_poll("idle", at(), false).unwrap();
        db.record_poll("idle", at() - TimeDelta::days(6), false)
            .unwrap();
        db.record_poll("job", at(), true).unwrap();
        db.record_poll("job", at() - TimeDelta::days(7), true)
            .unwrap();
        let mut insights = Insights::default();
        insights.refresh(&paths, at()).unwrap();
        let text = shown(&insights, &Filters::default());
        for figure in [
            "Poll checks: 3",
            "Work detection rate: 33%",
            "omp starts: 0",
            "idle",
        ] {
            assert!(text.contains(figure), "{text}");
        }
        assert_eq!(insights.report.periods[0].occurrences, 0);
        insights.change("period", "14");
        let text = shown(&insights, &Filters::default());
        assert!(
            text.contains("Poll checks: 4") && text.contains("Work detection rate: 50%"),
            "{text}"
        );
        let report = reported(&paths, 7, None, true);
        assert_eq!(report["runs"], 0);
        assert_eq!(report["polling"]["checks"], 3);
        assert_eq!(report["polling"]["tasks"]["idle"]["work_rate"], 0.0);
        assert_eq!(report["previous"]["polling"]["checks"], 1);
        assert_eq!(report["previous"]["polling"]["work_rate"], 1.0);
    }

    #[test]
    fn a_period_is_summed_and_set_against_the_one_before() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        std::fs::create_dir(&sessions).unwrap();
        let paths = state(
            dir.path(),
            &[
                executed(
                    started(record("r1", "deps", 1, RunStatus::Success), 10),
                    &sessions,
                ),
                executed(
                    started(record("r2", "deps", 2, RunStatus::NoChanges), 20),
                    &sessions,
                ),
                // Preflight had nothing to do, twice.
                started(record("r3", "deps", 3, RunStatus::NoChanges), 0),
                started(record("r4", "deps", 3, RunStatus::NoChanges), 0),
                // The worktree could not be prepared.
                started(record("r5", "docs", 1, RunStatus::Failed), 0),
                executed(
                    started(record("r6", "deps", 10, RunStatus::Success), 30),
                    &sessions,
                ),
            ],
        );
        std::fs::write(
            sessions.join("r1.jsonl"),
            reply("anthropic/main", 100, 6.0) + &side_request("anthropic/small", 0.5),
        )
        .unwrap();
        // The advisor's transcript lies beside the run's own.
        std::fs::create_dir(sessions.join("r1")).unwrap();
        std::fs::write(
            sessions.join("r1").join("__advisor.jsonl"),
            reply("openai/advisor", 100, 2.0),
        )
        .unwrap();
        std::fs::write(sessions.join("r2.jsonl"), reply("anthropic/main", 100, 1.5)).unwrap();
        std::fs::write(sessions.join("r6.jsonl"), reply("anthropic/main", 100, 4.0)).unwrap();

        let mut insights = Insights::default();
        settle(&mut insights, &paths);
        let f = Filters::default();
        let text = shown(&insights, &f);
        for figure in [
            "Executions: 3 (1 prev · +200%)",
            "Changes: 1 (33% of executions · 1 prev · ±0%)",
            "Avg duration: 10m (30m prev · -67%)",
            "Preflight avoided: 40% (2 of 5 starts · 0% prev · +40.0 pt)",
            "Cost: $10.00 ($4.00 prev · +150%)",
            "Cost / change: $10.00 ($4.00 prev · +150%)",
            "Failure rate: 33% (1 of 3 · 0% prev · +33.3 pt)",
            "Attention rate: 0% (0 of 3 · 0% prev · ±0 pt)",
            "Main: $7.50 (75% of the cost · $4.00 prev)",
            "Advisor: $2.00 (20% of the cost)",
            "Subagents: $0.00 (0% of the cost)",
            "Utility: $0.5000 (5.0% of the cost)",
            "prev is the 7 days before",
        ] {
            assert!(text.contains(figure), "{figure:?} is missing from:\n{text}");
        }
        assert_eq!(
            row(&text, "anthropic/main"),
            [
                "anthropic/main",
                "$7.50",
                "75%",
                "$7.50",
                "—",
                "—",
                "—",
                "2",
                "$4.00"
            ]
        );
        assert_eq!(
            row(&text, "deps"),
            [
                "deps", "2", "1", "15m", "$10.00", "$10.00", "50%", "0%", "0%"
            ]
        );
        assert_eq!(
            row(&text, "docs"),
            ["docs", "1", "0", "0s", "$0.00", "—", "0%", "100%", "0%"]
        );

        // The costliest task comes first until a header is clicked.
        assert_eq!(insights.visible(&f).collect::<Vec<_>>(), ["deps", "docs"]);
        insights.column = "failed".into();
        insights.descending = true;
        assert_eq!(insights.visible(&f).collect::<Vec<_>>(), ["docs", "deps"]);
        insights.descending = false;
        assert_eq!(insights.visible(&f).collect::<Vec<_>>(), ["deps", "docs"]);

        // A longer period takes in the earlier run and has nothing before it.
        insights.change("period", "8");
        insights.change("days", "14");
        assert!(shown(&insights, &f).contains("Executions: 3 (1 prev · +200%)"));
        insights.change("period", "14");
        let text = shown(&insights, &f);
        for figure in [
            "Executions: 4",
            "Changes: 2 (50% of executions)",
            "Avg duration: 15m",
            "Cost: $14.00  ·  Cost / change: $7.00  ·",
            "no runs in the 14 days before",
        ] {
            assert!(text.contains(figure), "{figure:?} is missing from:\n{text}");
        }
    }

    #[test]
    fn count_links_keep_the_all_tasks_snapshot_during_search() {
        let dir = tempfile::tempdir().unwrap();
        let paths = state(
            dir.path(),
            &[
                started(record("change", "deps", 0, RunStatus::Success), 0),
                started(record("check", "docs", 7, RunStatus::NoChanges), 0),
                started(record("failure", "deps", 2, RunStatus::Failed), 1),
                started(record("timeout", "docs", 3, RunStatus::TimedOut), 1),
                record("skipped", "docs", 4, RunStatus::Skipped),
                started(record("preflight-failed", "deps", 5, RunStatus::Skipped), 1),
                record("queued", "docs", 6, RunStatus::Queued),
                started(record("older", "deps", 8, RunStatus::NoChanges), 0),
                started(record("future", "docs", -1, RunStatus::Success), 1),
            ],
        );
        let mut store = Store::open(&paths.database).unwrap();
        store
            .save_event(
                &started(record("agent", "docs", 1, RunStatus::NoChanges), 1),
                "agent report",
                RunEvent::AgentNoChanges,
            )
            .unwrap();

        let mut insights = Insights::default();
        insights.refresh(&paths, at()).unwrap();
        store
            .save(
                &record("after-refresh", "docs", 0, RunStatus::Skipped),
                "recorded",
            )
            .unwrap();
        let mut f = Filters::default();
        f.key(&Key {
            text: Some("deps".into()),
            ..Key::named("paste")
        });
        assert_eq!(insights.visible(&f).collect::<Vec<_>>(), ["deps"]);
        let text = shown(&insights, &f);
        for (metric, ids) in [
            (
                "runs",
                &[
                    "change",
                    "check",
                    "failure",
                    "timeout",
                    "skipped",
                    "preflight-failed",
                    "queued",
                    "agent",
                ][..],
            ),
            ("executions", &["change", "failure", "timeout", "agent"]),
            ("changes", &["change"]),
            ("failed", &["failure", "timeout"]),
            ("skipped", &["skipped", "preflight-failed"]),
            ("no-changes", &["check", "agent"]),
        ] {
            let (label, actual) = insights.count_runs(metric).unwrap();
            let figure = format!("{label}: {}", ids.len());
            assert!(
                text.contains(&figure),
                "{figure:?} is missing from:\n{text}"
            );
            assert_eq!(actual, ids.iter().map(|&id| id.to_owned()).collect());
        }
    }

    #[test]
    fn restoring_a_saved_view_reuses_the_snapshot_for_the_restored_period_and_sort() {
        let dir = tempfile::tempdir().unwrap();
        let paths = state(
            dir.path(),
            &[
                record("recent", "alpha", 1, RunStatus::Queued),
                record("older", "zeta", 10, RunStatus::Skipped),
            ],
        );
        let mut saved = Insights::default();
        saved.change("period", "14");
        saved.column = "task".into();
        saved.descending = true;
        let mut insights = Insights::default();
        insights.refresh(&paths, at()).unwrap();
        let f = Filters::default();
        assert_eq!(insights.visible(&f).collect::<Vec<_>>(), ["alpha"]);

        insights
            .apply_view_settings(&saved.view_settings())
            .unwrap();
        let period = Some((14, [at() - TimeDelta::days(14), at()]));
        assert_eq!(insights.history_period(), period);
        assert_eq!(insights.visible(&f).collect::<Vec<_>>(), ["zeta", "alpha"]);

        let bad = json!({ "days": 7, "column": "not-a-column", "descending": false });
        assert!(insights.apply_view_settings(&bad).is_err());
        assert_eq!(insights.history_period(), period);
        assert_eq!(insights.visible(&f).collect::<Vec<_>>(), ["zeta", "alpha"]);
    }

    #[test]
    fn outcome_reasons_follow_the_period_without_counting_skips_as_executions() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let mut store = Store::open(&paths.database).unwrap();
        for (id, age, event) in [
            ("empty", 1, RunEvent::PreflightEmpty),
            ("unchanged", 1, RunEvent::PreflightUnchanged),
            ("sources", 1, RunEvent::SourcesUnchanged),
            ("deferred", 1, RunEvent::UsageDeferred { due_at: at() }),
            (
                "covered",
                1,
                RunEvent::EarlyCovered {
                    source_run: "agent".into(),
                },
            ),
            ("agent", 1, RunEvent::AgentNoChanges),
            ("older", 10, RunEvent::UsageDeferred { due_at: at() }),
        ] {
            let skip = matches!(
                &event,
                RunEvent::UsageDeferred { .. } | RunEvent::EarlyCovered { .. }
            );
            let mut run = if skip {
                let mut run = record(id, "deps", age, RunStatus::Skipped);
                run.finished_at = Some(run.created_at);
                run
            } else {
                started(record(id, "deps", age, RunStatus::NoChanges), 1)
            };
            if matches!(&event, RunEvent::AgentNoChanges) {
                run.native_session = Some(NativeSession {
                    source: "reveil:omp".into(),
                    agent: "omp".into(),
                    kind: "session".into(),
                    value: "ses_123".into(),
                });
            }
            store.save_event(&run, "outcome recorded", event).unwrap();
        }

        let mut insights = Insights::default();
        insights.refresh(&paths, at()).unwrap();
        let f = Filters::default();
        let text = shown(&insights, &f);
        for figure in [
            "Executions: 1",
            "Preflight avoided: 75% (3 of 4 starts",
            "Preflight found nothing: 1",
            "Preflight key unchanged: 1",
            "Sources unchanged: 1",
            "Low remaining quota: 1",
            "Covered by an early run: 1",
            "Agent reported no changes: 1",
        ] {
            assert!(text.contains(figure), "{figure:?} is missing from:\n{text}");
        }

        insights.change("period", "14");
        let text = shown(&insights, &f);
        assert!(text.contains("Low remaining quota: 2"), "{text}");
    }

    #[test]
    fn no_change_streak_and_cost_distinguish_agent_reports_from_preflight() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let mut store = Store::open(&paths.database).unwrap();
        let sessions = dir.path().join("sessions");
        std::fs::create_dir(&sessions).unwrap();
        // Save out of order: the streak follows when runs were recorded.
        for (id, task, age, text) in [
            ("last", "deps", 1, Some(reply("anthropic/main", 100, 2.0))),
            ("older", "deps", 9, Some(reply("anthropic/main", 100, 4.0))),
            ("missing", "deps", 4, None),
            ("middle", "deps", 3, Some(reply("anthropic/main", 100, 1.0))),
            ("unknown", "docs", 1, Some(reply("openai/new", 4000, 0.0))),
        ] {
            let run = executed(
                started(record(id, task, age, RunStatus::NoChanges), 1),
                &sessions,
            );
            store
                .save_event(&run, "agent report", RunEvent::AgentNoChanges)
                .unwrap();
            if let Some(text) = text {
                std::fs::write(sessions.join(format!("{id}.jsonl")), text).unwrap();
            }
        }
        store
            .save_event(
                &started(record("preflight", "deps", 5, RunStatus::NoChanges), 0),
                "unchanged input",
                RunEvent::PreflightUnchanged,
            )
            .unwrap();

        let mut insights = Insights::default();
        settle(&mut insights, &paths);
        let text = shown(&insights, &Filters::default());
        assert!(
            text.contains("3 consecutive agent no-change runs; ≥ $3.00 spent"),
            "{text}"
        );
        assert_eq!(
            insights.report.tasks[0]["docs"].no_change_spend.cost(),
            None
        );
        let cli = reported(&paths, 7, Some("task"), true);
        assert_eq!(cli["tasks"]["deps"]["no_change_streak"], 3);
        assert_eq!(cli["tasks"]["deps"]["no_change_cost_usd"], 3.0);
        assert_eq!(cli["tasks"]["deps"]["no_change_cost_partial"], true);
        assert_eq!(cli["tasks"]["docs"]["no_change_cost_usd"], Value::Null);
        assert_eq!(cli["previous"]["tasks"]["deps"]["no_change_cost_usd"], 4.0);
        insights.change("period", "14");
        let text = shown(&insights, &Filters::default());
        assert!(
            text.contains("3 consecutive agent no-change runs; ≥ $7.00 spent"),
            "{text}"
        );
        assert_eq!(insights.report.periods[0].no_change_spend.cost(), Some(7.0));

        store
            .save_event(
                &started(record("change", "deps", 0, RunStatus::Success), 0),
                "changed something",
                RunEvent::AgentResult,
            )
            .unwrap();
        insights.refresh(&paths, at()).unwrap();
        assert_eq!(insights.report.tasks[0]["deps"].no_change_streak, 0);
        assert!(
            !shown(&insights, &Filters::default()).contains("Consider adding a preflight check")
        );
    }

    #[test]
    fn a_start_deadline_skip_keeps_its_reason_and_does_not_count_as_execution() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let mut store = Store::open(&paths.database).unwrap();
        let mut run = record("expired", "review", 1, RunStatus::Queued);
        run.released = false;
        store.save(&run, "queued").unwrap();

        run.status = RunStatus::Skipped;
        run.released = true;
        run.updated_at = run.created_at + TimeDelta::minutes(10);
        run.finished_at = Some(run.updated_at);
        store
            .save_event(
                &run,
                "start deadline exceeded",
                RunEvent::StartDeadlineExceeded,
            )
            .unwrap();
        store.save(&run, "later state update").unwrap();
        store
            .save_event(
                &record("budget", "review", 2, RunStatus::Skipped),
                "task budget reached",
                RunEvent::BudgetExceeded,
            )
            .unwrap();

        let mut insights = Insights::default();
        insights.refresh(&paths, at()).unwrap();
        assert!(shown(&insights, &Filters::default()).contains("Start deadline exceeded: 1"));
        assert_eq!(
            insights
                .reason_ids(OutcomeReason::StartDeadlineExceeded)
                .collect::<Vec<_>>(),
            ["expired"]
        );
        let cli = reported(&paths, 7, None, false);
        assert_eq!(cli["reasons"]["start_deadline_exceeded"], 1);
        assert_eq!(cli["reasons"]["budget_exceeded"], 1);
        assert_eq!(cli["overall"]["executions"], 0);
        assert_eq!(cli["overall"]["sessions"], 0);
        assert_eq!(cli["overall"]["preflight_failed"], 0);
    }

    #[test]
    fn old_open_waits_are_clipped_and_only_current_blocks_prompt_review() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let mut store = Store::open(&paths.database).unwrap();
        let mut pull = started(record("pull", "review", 70, RunStatus::Attention), 0);
        pull.released = false;
        pull.report_stamp = Some("report".into());
        pull.artifacts = vec!["https://github.com/example/repo/pull/1".into()];
        store
            .save_event(&pull, "eligible for merge release", RunEvent::MergeWait)
            .unwrap();
        for (id, age, reason, kind) in [
            ("overlap", 1, "same-task overlap skipped", RunEvent::State),
            (
                "resumed",
                2,
                "queued occurrence skipped after native resume acquired task lock",
                RunEvent::State,
            ),
            (
                "typed",
                3,
                "another run holds the task",
                RunEvent::TaskLocked,
            ),
            (
                "suspended",
                4,
                "occurrence skipped while dispatch is suspended",
                RunEvent::State,
            ),
        ] {
            let mut skipped = record(id, "review", age, RunStatus::Skipped);
            skipped.finished_at = Some(skipped.created_at);
            store.save_event(&skipped, reason, kind).unwrap();
        }

        let mut insights = Insights::default();
        insights.refresh(&paths, at()).unwrap();
        let task = &insights.report.tasks[0]["review"];
        assert_eq!(task.lock_skips, 3);
        assert_eq!(
            (
                task.wait(WaitKind::Merge).seconds,
                task.wait(WaitKind::Merge).open
            ),
            (604800.0, 1)
        );
        assert!(!task.wait(WaitKind::Human).present());
        assert!(shown(&insights, &Filters::default()).contains("Review run pull."));
        let cli = reported(&paths, 7, Some("task"), true);
        assert_eq!(cli["reasons"]["task_locked"], 3);
        assert_eq!(cli["tasks"]["review"]["lock_skips"], 3);
        assert_eq!(cli["tasks"]["review"]["merge_wait_secs"], 604800.0);
        assert_eq!(
            cli["previous"]["tasks"]["review"]["merge_wait_secs"],
            604800.0
        );
        assert_eq!(cli["previous"]["runs"], 0);

        insights.change("period", "14");
        pull.released = true;
        pull.updated_at = at() - TimeDelta::hours(1);
        store
            .save(&pull, "verified merge released the task")
            .unwrap();
        insights.refresh(&paths, at()).unwrap();
        let task = &insights.report.tasks[0]["review"];
        assert_eq!(
            (
                task.wait(WaitKind::Merge).seconds,
                task.wait(WaitKind::Merge).open
            ),
            (1206000.0, 0)
        );
        assert!(!shown(&insights, &Filters::default()).contains("Review run pull."));
    }

    #[test]
    fn only_a_finished_follow_up_with_a_resolution_for_its_latest_result_is_resolved() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let mut store = Store::open(&paths.database).unwrap();
        let follow_up = FollowUp {
            task_id: "review".into(),
            key: "ci".into(),
            reason: "Check CI".into(),
            reference: None,
            due_at: at() - TimeDelta::days(2),
            expires_at: at() + TimeDelta::days(4),
            source_run: "source".into(),
            attempt: 1,
        };
        for (id, status, resolve) in [
            ("resolved", RunStatus::Success, true),
            ("re-requested", RunStatus::NoChanges, false),
            ("failed", RunStatus::Failed, true),
            ("cancelled", RunStatus::Cancelled, false),
            ("pending", RunStatus::Queued, false),
            ("resumed", RunStatus::NoChanges, true),
        ] {
            let mut run = record(id, "review", 1, RunStatus::Queued);
            store
                .save_event(
                    &run,
                    "follow-up queued",
                    RunEvent::FollowUpQueued {
                        follow_up: &follow_up,
                    },
                )
                .unwrap();
            if status == RunStatus::Queued {
                continue;
            }
            run.status = status;
            run.finished_at = Some(run.created_at + TimeDelta::minutes(1));
            run.updated_at = run.finished_at.unwrap();
            let event = match status {
                RunStatus::Success => RunEvent::AgentResult,
                RunStatus::NoChanges => RunEvent::AgentNoChanges,
                _ => RunEvent::State,
            };
            store.save_event(&run, "done", event).unwrap();
            if resolve {
                store
                    .note(
                        &run.id,
                        run.updated_at,
                        "resolved",
                        serde_json::json!({"follow_up_resolved": true}),
                    )
                    .unwrap();
            }
            if id == "resumed" {
                run.segment += 1;
                run.status = RunStatus::Success;
                run.updated_at += TimeDelta::minutes(1);
                run.finished_at = Some(run.updated_at);
                store
                    .save_event(&run, "new report", RunEvent::AgentResult)
                    .unwrap();
            }
        }
        // A note alone cannot count a regular run as a resolved follow-up.
        let regular = started(record("regular", "review", 1, RunStatus::Success), 1);
        store
            .save_event(&regular, "done", RunEvent::AgentResult)
            .unwrap();
        store
            .note(
                &regular.id,
                regular.finished_at.unwrap(),
                "resolved",
                serde_json::json!({"follow_up_resolved": true}),
            )
            .unwrap();

        let mut insights = Insights::default();
        insights.refresh(&paths, at()).unwrap();
        let task = &insights.report.tasks[0]["review"];
        assert_eq!((task.resolved, task.followed_up), (1, 4));
        let cli = reported(&paths, 7, Some("task"), false);
        assert_eq!(cli["tasks"]["review"]["follow_up_resolution_rate"], 0.25);
        let text = shown(&insights, &Filters::default());
        let (_, diagnostics) = text.split_once("Task outcomes and waits").unwrap();
        assert_eq!(row(diagnostics, "review").last(), Some(&"25%"));
    }

    #[test]
    fn usage_that_cannot_be_read_or_priced_is_missing_not_zero() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        std::fs::create_dir(&sessions).unwrap();
        let paths = state(
            dir.path(),
            &[
                executed(
                    started(record("r1", "deps", 1, RunStatus::Success), 10),
                    &sessions,
                ),
                // The transcripts of these two are gone.
                executed(
                    started(record("r2", "deps", 1, RunStatus::Success), 10),
                    &sessions,
                ),
                executed(
                    started(record("r3", "docs", 1, RunStatus::NoChanges), 10),
                    &sessions,
                ),
            ],
        );
        std::fs::write(
            sessions.join("r1.jsonl"),
            reply("anthropic/main", 100, 2.0) + &reply("openai/new", 4000, 0.0),
        )
        .unwrap();

        let mut insights = Insights::default();
        settle(&mut insights, &paths);
        let mut f = Filters::default();
        let text = shown(&insights, &f);
        for figure in [
            "Cost: ≥ $2.00 (1 of 3 sessions)",
            "Cost / change: ≥ $2.00",
            "2 sessions left no readable omp transcript, so what they spent is unknown",
            "omp has no price for 1 request to openai/new, so the cost leaves it out",
            "Main: ≥ $2.00 (100% of the cost)",
        ] {
            assert!(text.contains(figure), "{figure:?} is missing from:\n{text}");
        }
        assert_eq!(row(&text, "openai/new")[1], "Unpriced");
        // `≥ $2.00` is two words.
        assert_eq!(
            row(&text, "deps")[..7],
            ["deps", "2", "2", "10m", "≥", "$2.00", "≥"]
        );
        assert_eq!(row(&text, "docs")[..6], ["docs", "1", "0", "10m", "—", "—"]);

        // An unknown cost comes last in either direction.
        assert_eq!(insights.visible(&f).collect::<Vec<_>>(), ["deps", "docs"]);
        insights.column = "cost".into();
        assert_eq!(insights.visible(&f).collect::<Vec<_>>(), ["deps", "docs"]);

        f.key(&Key {
            text: Some("DOC".into()),
            ..Key::named("paste")
        });
        assert_eq!(insights.visible(&f).collect::<Vec<_>>(), ["docs"]);
        let filtered = shown(&insights, &f);
        assert!(filtered.contains("1 / 2"));
        assert!(
            !filtered
                .lines()
                .any(|line| line.split_whitespace().next() == Some("deps"))
        );
        assert!(filtered.contains("Cost: ≥ $2.00 (1 of 3 sessions)"));
        assert_eq!(row(&filtered, "openai/new")[1], "Unpriced");
    }

    #[test]
    fn before_the_first_run_nothing_is_read_and_nothing_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let mut insights = Insights::default();
        let f = Filters::default();
        // Until the history is read, no figure stands for it.
        assert!(!shown(&insights, &f).contains("Executions"));
        insights.refresh(&paths, at()).unwrap();

        let text = shown(&insights, &f);
        for figure in [
            "Executions: 0",
            "Changes: 0",
            "Avg duration: —",
            "Preflight avoided: —",
            // Nothing ran, so nothing was spent; a rate of nothing is no rate.
            "Cost: $0.00  ·  Cost / change: —  ·  Failure rate: —  ·  Attention rate: —",
            "No runs in the last 7 days",
        ] {
            assert!(text.contains(figure), "{figure:?} is missing from:\n{text}");
        }
        assert_eq!(insights.visible(&f).count(), 0);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    /// What `reveil insights` reports of the `days` before `at`.
    fn reported(paths: &Paths, days: u32, group_by: Option<&str>, compare: bool) -> Value {
        report_at(paths, days, group_by, compare, at()).unwrap()
    }

    #[test]
    fn a_report_gives_both_periods_by_task_and_by_model() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        std::fs::create_dir(&sessions).unwrap();
        // Recorded a second before the period began.
        let mut earlier = record("r3", "docs", 7, RunStatus::Success);
        earlier.created_at -= TimeDelta::seconds(1);
        let paths = state(
            dir.path(),
            &[
                // Older than both periods, and still shown by the dashboard.
                executed(
                    started(record("r0", "old", 40, RunStatus::Success), 5),
                    &sessions,
                ),
                executed(
                    started(record("r1", "deps", 1, RunStatus::Success), 10),
                    &sessions,
                ),
                // Recorded the moment the period began.
                executed(
                    started(record("r2", "deps", 7, RunStatus::NoChanges), 20),
                    &sessions,
                ),
                executed(started(earlier, 30), &sessions),
            ],
        );
        let mut store = Store::open(&paths.database).unwrap();
        let spared = started(record("r4", "deps", 3, RunStatus::NoChanges), 0);
        store
            .save_event(&spared, "outcome recorded", RunEvent::PreflightEmpty)
            .unwrap();
        store
            .save_event(
                &record("r5", "docs", 10, RunStatus::Skipped),
                "outcome recorded",
                RunEvent::UsageDeferred { due_at: at() },
            )
            .unwrap();
        std::fs::write(
            sessions.join("r1.jsonl"),
            reply("anthropic/main", 100, 6.0) + &side_request("anthropic/small", 0.5),
        )
        .unwrap();
        // The advisor's transcript lies beside the run's own.
        std::fs::create_dir(sessions.join("r1")).unwrap();
        std::fs::write(
            sessions.join("r1").join("__advisor.jsonl"),
            reply("openai/advisor", 100, 2.0),
        )
        .unwrap();
        for (run, dollars) in [("r0", 9.0), ("r2", 1.5), ("r3", 4.0)] {
            let transcript = sessions.join(format!("{run}.jsonl"));
            std::fs::write(&transcript, reply("anthropic/main", 100, dollars)).unwrap();
            std::fs::File::open(transcript)
                .unwrap()
                .set_modified(at().into())
                .unwrap();
        }

        let all = reported(&paths, 7, None, true);
        let before = &all["previous"];
        let week = TimeDelta::days(7);
        assert_eq!(all["days"], 7);
        assert_eq!(
            json!([all["from"], all["to"], before["from"], before["to"]]),
            json!([at() - week, at(), at() - week * 2, at() - week])
        );
        let figures = |tally: &Value| {
            json!([
                tally["executions"],
                tally["changes"],
                tally["preflight_avoided"],
                tally["mean_duration_secs"],
                tally["cost_usd"],
                tally["cost_per_change_usd"],
                tally["partial"],
            ])
        };
        // The run the period began with is in it; the one a second older and
        // the one older than both periods are not.
        assert_eq!(all["runs"], 3);
        assert_eq!(
            figures(&all["overall"]),
            json!([2, 1, 1, 900.0, 10.0, 10.0, false])
        );
        assert_eq!(before["runs"], 2);
        assert_eq!(
            figures(&before["overall"]),
            json!([1, 1, 0, 1800.0, 4.0, 4.0, false])
        );
        let reasons = |period: &Value, reason: &str| period["reasons"][reason].clone();
        assert_eq!(
            json!([
                reasons(&all, "preflight_empty"),
                reasons(&all, "usage_deferred"),
                reasons(before, "usage_deferred"),
            ]),
            json!([1, 0, 1])
        );

        // The tasks of a period are those that ran in it.
        let tasks = |period: &Value| {
            let tasks = period["tasks"].as_object().unwrap();
            tasks.keys().cloned().collect::<Vec<_>>()
        };
        assert_eq!(tasks(&all), ["deps"]);
        assert_eq!(tasks(before), ["docs"]);
        assert_eq!(figures(&all["tasks"]["deps"]), figures(&all["overall"]));

        let paid = |cost: f64, requests: u64| {
            json!({
                "requests": requests,
                "unpriced_requests": 0,
                "cost_usd": cost,
                "partial": false,
            })
        };
        assert_eq!(
            all["roles"],
            json!({
                "main": paid(7.5, 2),
                "advisor": paid(2.0, 1),
                "subagent": paid(0.0, 0),
                "utility": paid(0.5, 1),
            })
        );
        // A model is listed with the roles it was paid in.
        let by = |role: &str, cost: f64, requests: u64| {
            let mut spent = paid(cost, requests);
            spent["roles"] = json!({role: paid(cost, requests)});
            spent
        };
        assert_eq!(
            all["models"],
            json!({
                "anthropic/main": by("main", 7.5, 2),
                "anthropic/small": by("utility", 0.5, 1),
                "openai/advisor": by("advisor", 2.0, 1),
            })
        );
        assert_eq!(
            before["models"],
            json!({"anthropic/main": by("main", 4.0, 1)})
        );

        // A short report must not scan the dashboard's entire 60-day window.
        let kept = std::fs::read_to_string(dir.path().join(CACHE)).unwrap();
        assert!(!kept.contains("r0.jsonl"), "{kept}");

        // A grouping keeps its own breakdown, and nothing is compared unasked.
        let by_task = reported(&paths, 7, Some("task"), false);
        assert_eq!(by_task["tasks"], all["tasks"]);
        // A narrower window doesn't evict a recent, already-cached session.
        assert!(
            std::fs::read_to_string(dir.path().join(CACHE))
                .unwrap()
                .contains("r3.jsonl")
        );
        for dropped in ["roles", "models", "previous"] {
            assert!(by_task.get(dropped).is_none(), "{dropped}");
        }
        let by_model = reported(&paths, 7, Some("model"), true);
        assert_eq!(by_model["models"], all["models"]);
        assert_eq!(by_model["previous"]["roles"], before["roles"]);
        assert!(by_model.get("tasks").is_none());
        assert!(by_model["previous"].get("tasks").is_none());
    }

    #[test]
    fn what_a_report_cannot_know_is_null_and_its_cost_is_marked_partial() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        std::fs::create_dir(&sessions).unwrap();
        let paths = state(
            dir.path(),
            &[
                executed(
                    started(record("r1", "deps", 1, RunStatus::Success), 10),
                    &sessions,
                ),
                // The transcripts of these two are gone.
                executed(
                    started(record("r2", "deps", 1, RunStatus::Success), 10),
                    &sessions,
                ),
                executed(
                    started(record("r3", "docs", 1, RunStatus::NoChanges), 10),
                    &sessions,
                ),
                // The worktree could not be prepared, so omp never ran.
                started(record("r4", "lint", 1, RunStatus::Failed), 0),
                // The only run of the period before: read, and without a price.
                executed(
                    started(record("r5", "deps", 10, RunStatus::Success), 10),
                    &sessions,
                ),
            ],
        );
        std::fs::write(
            sessions.join("r1.jsonl"),
            reply("anthropic/main", 100, 2.0) + &reply("openai/new", 4000, 0.0),
        )
        .unwrap();
        std::fs::write(sessions.join("r5.jsonl"), reply("openai/new", 4000, 0.0)).unwrap();

        // The report does not wait for transcripts that are gone.
        let report = reported(&paths, 7, None, true);
        let cost = |tally: &Value| {
            json!([
                tally["cost_usd"],
                tally["cost_per_change_usd"],
                tally["partial"],
            ])
        };
        let overall = &report["overall"];
        assert_eq!(
            json!([
                overall["sessions"],
                overall["sessions_read"],
                overall["unpriced_requests"],
            ]),
            json!([3, 1, 1])
        );
        // A lower bound, over the one session that is read.
        assert_eq!(cost(overall), json!([2.0, 2.0, true]));
        assert_eq!(cost(&report["tasks"]["deps"]), json!([2.0, 2.0, true]));
        // No session of `docs` is read; `lint` never reached omp, so it is
        // known to have spent nothing.
        assert_eq!(cost(&report["tasks"]["docs"]), json!([null, null, true]));
        assert_eq!(cost(&report["tasks"]["lint"]), json!([0.0, null, false]));
        // A request without a price cost something, so no amount stands
        // for it alone.
        assert_eq!(
            cost(&report["previous"]["overall"]),
            json!([null, null, true])
        );

        let paid = |requests: u64, unpriced: u64, cost: Option<f64>, partial: bool| {
            json!({
                "requests": requests,
                "unpriced_requests": unpriced,
                "cost_usd": cost,
                "partial": partial,
            })
        };
        assert_eq!(
            report["models"]["openai/new"]["roles"]["main"],
            paid(1, 1, None, true)
        );
        // A session that is not read may have consulted an advisor; where
        // every session is read, none did.
        assert_eq!(report["roles"]["advisor"], paid(0, 0, None, true));
        assert_eq!(
            report["previous"]["roles"]["advisor"],
            paid(0, 0, Some(0.0), false)
        );
    }

    #[test]
    fn before_the_first_run_a_report_has_no_rates_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let report = reported(&paths(dir.path()), 7, None, true);
        for period in [&report, &report["previous"]] {
            assert_eq!(period["runs"], 0);
            assert_eq!(
                period["overall"],
                json!({
                    "executions": 0,
                    "changes": 0,
                    "failed": 0,
                    "attention": 0,
                    "preflight_avoided": 0,
                    "preflight_failed": 0,
                    // A rate of nothing is no rate.
                    "success_rate": null,
                    "failure_rate": null,
                    "attention_rate": null,
                    "preflight_avoidance_rate": null,
                    "mean_duration_secs": null,
                    "sessions": 0,
                    "sessions_read": 0,
                    "requests": 0,
                    "unpriced_requests": 0,
                    // Nothing ran, so nothing was spent.
                    "cost_usd": 0.0,
                    "cost_per_change_usd": null,
                    "partial": false,
                })
            );
            assert_eq!(period["tasks"], json!({}));
            assert_eq!(period["models"], json!({}));
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_report_refuses_a_period_or_a_grouping_it_does_not_offer() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let refused = |days: u32, group_by: Option<&str>| {
            let error = report_at(&paths, days, group_by, true, at()).unwrap_err();
            matches!(
                error.downcast_ref::<CommandError>(),
                Some(CommandError {
                    code: ErrorCode::InvalidArguments,
                    ..
                })
            )
        };
        // No date reaches back as many days as the last of these.
        assert!(refused(0, None) && refused(MAX_DAYS + 1, None) && refused(u32::MAX, None));
        assert!(refused(7, Some("role")));
        assert!(report_at(&paths, MAX_DAYS, Some("model"), true, at()).is_ok());
    }
}
