//! What the scheduled work amounted to over the last days, and what omp
//! spent on it.
//!
//! Runs come from the store and belong to the period they were recorded in.
//! What a run spent comes from its omp transcripts, which another thread
//! reads: a figure that depends on usage not read yet, or on a transcript
//! that is gone, is shown as missing or as a lower bound, never as zero.

mod ledger;
mod metrics;
mod usage;

use super::{EMPTY, Filters};
use crate::cli::plural;
use crate::paths::Paths;
use crate::store::{
    Store,
    insights::{OutcomeReason, RunFacts, WaitKind},
};
use chrono::{DateTime, TimeDelta, Utc};
use eyre::Result;
use ledger::{Ledger, Reading, Want};
use metrics::{NoChangeSpend, Report, Tally};
use std::cmp::Ordering;
use std::time::Duration;
use tern_sdk::View;
use tern_sdk::ui::{
    self, Column, SelectOption, Sort, StatItem, TableRow, TextAlign, TextCell, Tone,
};
use usage::{Role, Spend};

/// The periods offered, in days.
const PERIODS: [u32; 3] = [7, 14, 30];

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
            usage: None,
        }
    }
}

/// Dollars to the cent, with the thousands grouped.
fn money(dollars: f64) -> String {
    if dollars > 0.0 && dollars < 0.005 {
        return "<$0.01".into();
    }
    let text = format!("{dollars:.2}");
    let (whole, cents) = text.split_at(text.len() - 3);
    let mut money = String::from("$");
    for (index, digit) in whole.char_indices() {
        if index > 0 && (whole.len() - index).is_multiple_of(3) {
            money.push(',');
        }
        money.push(digit);
    }
    money + cents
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
    humantime::format_duration(Duration::from_secs(shown)).to_string()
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
fn cost_text(spend: &Spend) -> String {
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

fn diagnostics(rows: &[(&str, &Tally)]) -> ui::Card<()> {
    let figure = |id: &str, head: &str, priority: f64| {
        Column::new(id, head)
            .priority(priority)
            .align(TextAlign::End)
    };
    let mut card = ui::card()
        .key("task-outcomes")
        .head("Task outcomes and waits");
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
        ui::table()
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
            }).collect::<Vec<_>>()),
    )
}

fn recommendations(rows: &[(&str, &Tally)], now: DateTime<Utc>) -> Option<ui::Card<()>> {
    let mut card = None;
    for &(task, tally) in rows {
        let mut suggest = |text: String| {
            let current: ui::Card<()> = card
                .take()
                .unwrap_or_else(|| ui::card().key("recommendations").head("Recommendations"));
            card = Some(current.child(ui::text(text)));
        };
        if tally.no_change_streak >= 3 {
            let spending = no_change_cost(&tally.no_change_spend).map_or_else(
                || "cost unavailable for agent no-change runs this period".to_owned(),
                |cost| format!("{cost} spent on agent no-change runs this period"),
            );
            suggest(format!(
                "{task}: {} consecutive agent no-change runs; {spending}. Consider adding a preflight check.",
                tally.no_change_streak,
            ));
        }
        if let Some(block) = &tally.review_block
            && now - block.since >= TimeDelta::hours(24)
            && tally.last_lock_skip.is_some_and(|skip| skip >= block.since)
        {
            suggest(format!(
                "{task}: blocked for {}; {} same-task lock skip{} this period. Review run {}.",
                span((now - block.since).as_seconds_f64()),
                tally.lock_skips,
                plural(tally.lock_skips as usize),
                block.run_id,
            ));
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

/// How much ran, and how much of it pre-run checks spared.
fn activity(now: &Tally, earlier: Option<&Tally>) -> ui::Stats<()> {
    let starts = now.avoided + now.executions;
    ui::stats([
        tile(
            "Executions",
            now.executions.to_string(),
            [grew(
                Some(f64::from(now.executions)),
                earlier.map(|tally| f64::from(tally.executions)),
                whole,
            )],
        )
        .title(format!(
            "Runs that started omp, or failed on their way there, of {} recorded",
            now.occurrences
        )),
        tile(
            "Changes",
            now.changes.to_string(),
            [
                metrics::ratio(now.changes, now.executions)
                    .map(|share| format!("{} of executions", percent(share))),
                grew(
                    Some(f64::from(now.changes)),
                    earlier.map(|tally| f64::from(tally.changes)),
                    whole,
                ),
            ],
        )
        .title("Executions that ended with outcome success"),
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
    ])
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

impl Insights {
    /// Read the runs again and ask for their usage without waiting for it:
    /// a later refresh shows what was read meanwhile.
    pub fn refresh(&mut self, paths: &Paths, now: DateTime<Utc>) -> Result<()> {
        let asked = if paths.database.try_exists()? {
            let since = now - TimeDelta::days(2 * i64::from(PERIODS[2]));
            self.runs = Store::open_readonly(&paths.database)?.run_facts(since)?;
            self.ask(paths, since)
        } else {
            // Nothing ran yet: there is nothing to read, and nothing is written.
            self.runs.clear();
            Ok(())
        };
        self.read_at = Some(now);
        self.summarize(now);
        // The runs are shown even when their usage cannot be asked for.
        asked
    }

    /// Ask for the usage of the runs' conversations, starting the reader
    /// with the first of them.
    fn ask(&mut self, paths: &Paths, since: DateTime<Utc>) -> Result<()> {
        let wanted: Vec<_> = self
            .runs
            .iter()
            .filter(|run| run.created_at >= since)
            .filter_map(|run| {
                Some(Want {
                    transcript: run.transcript.clone()?,
                    live: run.finished_at.is_none(),
                })
            })
            .collect();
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
            self.days = days;
            if let Some(at) = self.read_at {
                self.summarize(at);
            }
        }
    }

    /// The tasks shown, in the order shown.
    pub fn visible(&self, f: &Filters) -> impl Iterator<Item = &str> {
        self.rows(f).into_iter().map(|(task, _)| task)
    }

    pub fn view(&self, page: ui::Col<()>, f: &Filters, _now: DateTime<Utc>) -> View {
        // Figures of a history that could not be read would all read as zero.
        let Some(read_at) = self.read_at else {
            let unread = ui::text("The run history is not read yet").tone(Tone::Muted);
            return View::new().main(page.child(unread).child(f.bar("Search tasks", 0, 0)));
        };
        let [current, previous] = &self.report.periods;
        // An earlier period without a run is nothing to compare with.
        let earlier = (previous.occurrences > 0).then_some(previous);
        let rows = self.rows(f);
        let mut page = page
            .child(self.scope(earlier.is_some()))
            .child(activity(current, earlier))
            .child(spending(current, earlier));
        if let Some(reasons) = self.outcome_reasons() {
            page = page.child(reasons);
        }
        for caveat in self.caveats() {
            page = page.child(ui::text(caveat).tone(Tone::Muted));
        }
        if !self.report.models.is_empty() {
            page = page.child(self.costs());
        }
        let bar = f.bar("Search tasks", rows.len(), self.report.tasks.len());
        page = page.child(bar).child(self.table(&rows, f));
        if !rows.is_empty() {
            page = page.child(diagnostics(&rows));
        }
        if let Some(recommendations) = recommendations(&rows, read_at) {
            page = page.child(recommendations);
        }
        View::new().main(page)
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
        let mut rows: Vec<_> = self
            .report
            .tasks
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

    /// The period picker, and what the figures are set against.
    fn scope(&self, compared: bool) -> ui::Row<()> {
        let days = self.days;
        let before = if compared {
            format!("prev is the {days} days before")
        } else {
            format!("no runs in the {days} days before")
        };
        ui::row()
            .key("scope")
            .gap("sm")
            .wrap(true)
            .child(
                ui::select().key("period").value(days.to_string()).options(
                    PERIODS.map(|days| {
                        SelectOption::new(days.to_string(), format!("Last {days} days"))
                    }),
                ),
            )
            .child(
                ui::text(format!("Runs count by when they were recorded · {before}"))
                    .tone(Tone::Muted),
            )
    }

    fn outcome_reasons(&self) -> Option<ui::Row<()>> {
        let mut counts = OutcomeReason::ALL
            .into_iter()
            .zip(&self.report.reasons)
            .filter(|&(_, count)| *count > 0)
            .peekable();
        counts.peek()?;
        let row = ui::row()
            .key("outcome-reasons")
            .wrap(true)
            .gap("sm")
            .child(ui::text("No-change and skip reasons").tone(Tone::Muted));
        Some(counts.fold(row, |row, (reason, count)| {
            let label = match reason {
                OutcomeReason::PreflightEmpty => "Preflight found nothing",
                OutcomeReason::PreflightUnchanged => "Preflight key unchanged",
                OutcomeReason::SourcesUnchanged => "Sources unchanged",
                OutcomeReason::UsageDeferred => "Deferred for usage",
                OutcomeReason::EarlyCovered => "Covered by an early run",
                OutcomeReason::TaskLocked => "Skipped because the task was locked",
                OutcomeReason::AgentNoChanges => "Agent reported no changes",
                OutcomeReason::UnclassifiedNoChanges => "Unclassified no changes",
            };
            let figure = if reason == OutcomeReason::AgentNoChanges {
                let spend = &self.report.periods[0].no_change_spend;
                let cost = no_change_cost(spend).unwrap_or_else(|| "cost unavailable".to_owned());
                format!("{label}: {count} ({cost})")
            } else {
                format!("{label}: {count}")
            };
            row.child(ui::text(figure))
        }))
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

    /// Who was paid: the roles of a run, and the models behind them.
    fn costs(&self) -> ui::Card<()> {
        let models = &self.report.models;
        let paid = |period: usize, role: Role| -> Spend {
            models
                .values()
                .map(|periods| periods[period][role.index()])
                .sum()
        };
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
        ui::card()
            .key("insights-cost")
            .head("Cost by role and model")
            .collapsible(true)
            .child(ui::stats(roles))
            .child(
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
            )
    }

    fn table(&self, rows: &[(&str, &Tally)], f: &Filters) -> ui::Table<()> {
        let (column, descending) = self.order();
        let figure = |id: &str, head: &str, priority: f64| {
            Column::new(id, head)
                .priority(priority)
                .align(TextAlign::End)
                .sortable(true)
        };
        ui::table()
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
            )
            .col(figure("executions", "Executions", 8.))
            .col(figure("changes", "Changes", 6.))
            .col(figure("duration", "Avg duration", 4.))
            .col(figure("cost", "Cost", 7.))
            .col(figure("per_change", "Cost / change", 5.))
            .col(figure("avoided", "Preflight avoided", 1.))
            .col(figure("failed", "Failure rate", 3.))
            .col(figure("attention", "Attention rate", 2.))
            .empty(if self.report.tasks.is_empty() {
                format!("No runs in the last {} days", self.days)
            } else {
                "No matching tasks".to_owned()
            })
            .rows(
                rows.iter()
                    .map(|&(task, tally)| task_row(task, tally))
                    .collect::<Vec<_>>(),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::usage::fixtures::{reply, side_request};
    use super::*;
    use crate::model::{FollowUp, NativeSession, RunRecord, RunStatus};
    use crate::store::RunEvent;
    use std::path::{Path, PathBuf};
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
            preflight_key: None,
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

    /// Refresh, as the dashboard keeps doing, until no usage is being read.
    fn settle(insights: &mut Insights, paths: &Paths) {
        for _ in 0..2000 {
            insights.refresh(paths, at()).unwrap();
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
            "Utility: $0.50 (5.0% of the cost)",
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
            "Executions: 4  ·  Changes: 2 (50% of executions)  ·  Avg duration: 15m  ·",
            "Cost: $14.00  ·  Cost / change: $7.00  ·",
            "no runs in the 14 days before",
        ] {
            assert!(text.contains(figure), "{figure:?} is missing from:\n{text}");
        }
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
            "Deferred for usage: 1",
            "Covered by an early run: 1",
            "Agent reported no changes: 1",
        ] {
            assert!(text.contains(figure), "{figure:?} is missing from:\n{text}");
        }

        insights.change("period", "14");
        let text = shown(&insights, &f);
        assert!(text.contains("Deferred for usage: 2"), "{text}");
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
        assert_eq!(insights.report.tasks["docs"].no_change_spend.cost(), None);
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
        assert_eq!(insights.report.tasks["deps"].no_change_streak, 0);
        assert!(
            !shown(&insights, &Filters::default()).contains("Consider adding a preflight check")
        );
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
        let task = &insights.report.tasks["review"];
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

        insights.change("period", "14");
        pull.released = true;
        pull.updated_at = at() - TimeDelta::hours(1);
        store
            .save(&pull, "verified merge released the task")
            .unwrap();
        insights.refresh(&paths, at()).unwrap();
        let task = &insights.report.tasks["review"];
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
        let task = &insights.report.tasks["review"];
        assert_eq!((task.resolved, task.followed_up), (1, 4));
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
        assert!(shown(&insights, &f).contains("1 / 2"));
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
            "Executions: 0  ·  Changes: 0  ·  Avg duration: —  ·  Preflight avoided: —",
            // Nothing ran, so nothing was spent; a rate of nothing is no rate.
            "Cost: $0.00  ·  Cost / change: —  ·  Failure rate: —  ·  Attention rate: —",
            "No runs in the last 7 days",
        ] {
            assert!(text.contains(figure), "{figure:?} is missing from:\n{text}");
        }
        assert_eq!(insights.visible(&f).count(), 0);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
