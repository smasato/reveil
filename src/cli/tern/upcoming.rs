//! A chronological preview of scheduled occurrences, not a dispatch queue.

mod buckets;
mod estimate;

use super::{EMPTY, Filters, local_time, model_label, relative, short_time, time_cell};
use crate::cli::plural;
use crate::{config::Config, model::Override, paths::Paths, schedule};
use buckets::Buckets;
use chrono::{DateTime, Local, TimeDelta, Utc};
use estimate::{Estimate, Estimates, SAMPLE, WINDOW_DAYS, span};
use std::collections::BTreeMap;
use std::ops::ControlFlow;
use tern_sdk::ui::{
    self, Column, MeterCell, SelectOption, StatItem, TableRow, TextAlign, TextCell, Tone,
};
use tern_sdk::{Event, Key, View};

/// Occurrences in the range that is a count rather than a time span.
const LIMIT: usize = 20;
/// Rows listed at once. The search and the time buckets reach the rest.
const LISTED: usize = 200;

/// How far ahead the timeline looks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Range {
    /// The next [`LIMIT`] occurrences, however far away.
    #[default]
    Next,
    Day,
    Week,
}

impl Range {
    const ALL: [Self; 3] = [Self::Next, Self::Day, Self::Week];

    fn id(self) -> &'static str {
        match self {
            Self::Next => "next",
            Self::Day => "day",
            Self::Week => "week",
        }
    }

    fn label(self) -> String {
        match self {
            Self::Next => format!("Next {LIMIT}"),
            Self::Day => "Next 24 hours".to_owned(),
            Self::Week => "Next 7 days".to_owned(),
        }
    }

    /// The last instant of a time span and its buckets in local time;
    /// neither for a count.
    fn window(self, now: DateTime<Utc>) -> Option<(DateTime<Utc>, Buckets)> {
        match self {
            Self::Next => None,
            Self::Day => {
                let until = now + TimeDelta::hours(24);
                Some((until, Buckets::hourly(now, until, &Local)))
            }
            Self::Week => {
                let until = now + TimeDelta::days(7);
                Some((until, Buckets::daily(now, until, &Local)))
            }
        }
    }
}

/// What the bars of the time buckets compare.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Metric {
    /// Scheduled occurrences.
    #[default]
    Count,
    /// The omp time they are expected to take.
    Load,
}

impl Metric {
    fn id(self) -> &'static str {
        match self {
            Self::Count => "count",
            Self::Load => "load",
        }
    }

    fn of(self, tally: &Tally) -> f64 {
        match self {
            Self::Count => tally.count as f64,
            Self::Load => tally.load,
        }
    }
}

/// Why an occurrence is due when it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Origin {
    /// The task's recurrence rule.
    Regular,
    /// A person replaced the next run.
    Manual,
    /// The daemon moved the next run past a low usage window.
    Usage,
    /// The task's last run asked for it.
    Agent,
}

impl Origin {
    /// Start of the reason the daemon saves when it defers a run for usage.
    /// An override keeps no other trace of who set it.
    pub const USAGE_REASON: &'static str = "usage: ";

    /// Who set an override, told by its `source_run` and `reason`.
    pub fn of(source_run: Option<&str>, reason: Option<&str>) -> Self {
        if source_run.is_some() {
            Self::Agent
        } else if reason.is_some_and(|reason| reason.starts_with(Self::USAGE_REASON)) {
            Self::Usage
        } else {
            Self::Manual
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Regular => "Regular",
            Self::Manual => "Manual change",
            Self::Usage => "Usage deferral",
            Self::Agent => "Agent request",
        }
    }

    fn tone(self) -> Tone {
        match self {
            Self::Regular => Tone::Neutral,
            Self::Manual => Tone::User,
            Self::Usage => Tone::Pending,
            Self::Agent => Tone::Info,
        }
    }
}

/// What the dashboard does after the timeline took an input.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Effect {
    /// The input was not the timeline's, or changed nothing.
    None,
    /// The listed rows changed: keep the selection on one of them.
    Redraw,
    /// The range changed: the occurrences must be read again.
    Reload,
}

pub(super) struct Occurrence {
    pub id: String,
    pub task: String,
    pub at: DateTime<Utc>,
    pub model: String,
    advisor: String,
    origin: Origin,
    /// Why its override was set, when the override says.
    reason: String,
    /// Index of its time bucket.
    bucket: usize,
    estimate: Option<Estimate>,
}

impl Occurrence {
    fn table_row(&self, now: DateTime<Utc>) -> TableRow {
        let origin = TextCell::new(self.origin.label()).dot(self.origin.tone());
        let (rate, run) = match &self.estimate {
            Some(estimate) => (
                TextCell::new(format!("{:.0}%", estimate.rate * 100.0)).title(format!(
                    "{} launches / {} occurrences",
                    estimate.launched, estimate.occurrences
                )),
                if estimate.launched > 0 {
                    span(estimate.run_secs)
                } else {
                    EMPTY.to_owned()
                },
            ),
            None => (TextCell::new(EMPTY), EMPTY.to_owned()),
        };
        TableRow::new(&self.id)
            .cell("at", time_cell(self.at, now))
            .cell("task", self.task.as_str())
            .cell(
                "kind",
                if self.reason.is_empty() {
                    origin
                } else {
                    origin.title(self.reason.as_str())
                },
            )
            .cell("rate", rate)
            .cell("run", run)
            .cell("model", self.model.as_str())
            .cell("advisor", self.advisor.as_str())
    }
}

/// What a set of occurrences adds up to.
#[derive(Clone, Copy, Default)]
struct Tally {
    count: usize,
    manual: usize,
    usage: usize,
    agent: usize,
    /// Occurrences of tasks that have an estimate.
    known: usize,
    /// How many of those are expected to start omp.
    launches: f64,
    /// Expected seconds of omp time.
    load: f64,
}

impl Tally {
    fn add(&mut self, row: &Occurrence) {
        self.count += 1;
        match row.origin {
            Origin::Regular => {}
            Origin::Manual => self.manual += 1,
            Origin::Usage => self.usage += 1,
            Origin::Agent => self.agent += 1,
        }
        if let Some(estimate) = &row.estimate {
            self.known += 1;
            self.launches += estimate.rate;
            self.load += estimate.load_secs();
        }
    }

    fn rescheduled(&self) -> usize {
        self.manual + self.usage + self.agent
    }

    /// The replaced occurrences by who replaced them: `1 manual · 2 usage`.
    fn mix(&self) -> Option<String> {
        let parts: Vec<_> = [
            (self.manual, "manual"),
            (self.usage, "usage"),
            (self.agent, "agent"),
        ]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, who)| format!("{count} {who}"))
        .collect();
        (!parts.is_empty()).then(|| parts.join(" · "))
    }

    /// The expected omp time, unless no task in the set has an estimate.
    fn load_text(&self) -> Option<String> {
        (self.known > 0).then(|| span(self.load))
    }
}

#[derive(Default)]
pub(super) struct Upcoming {
    pub rows: Vec<Occurrence>,
    pub errors: Vec<String>,
    range: Range,
    metric: Metric,
    /// Id of the time bucket the list is narrowed to; empty for all.
    bucket: String,
    buckets: Buckets,
    estimates: Estimates,
    /// Runs the daemon starts side by side: what a bucket's load is held
    /// against.
    slots: usize,
}

impl Upcoming {
    /// The Schedule tab's key legend: the dashboard's own keys around those
    /// that [`Upcoming::key`] takes.
    pub const KEYS: &'static str = "/ Search   ↑↓ Select   Enter Details   t Range   \
        m Count / Load   ← → Time bucket   Tab / Shift+Tab Switch   q Quit";

    /// The next [`LIMIT`] occurrences, without load estimates.
    pub fn new(
        config: &Config,
        overrides: &BTreeMap<String, Override>,
        now: DateTime<Utc>,
    ) -> Self {
        let mut upcoming = Self::default();
        upcoming.fill(config, overrides, now);
        upcoming
    }

    /// Read the schedule again, keeping the chosen range, metric and time
    /// bucket. Unreadable run history costs the estimates, not the schedule.
    pub fn reload(
        &mut self,
        paths: &Paths,
        config: &Config,
        overrides: &BTreeMap<String, Override>,
        now: DateTime<Utc>,
    ) {
        let history = self
            .estimates
            .refresh(paths, config.tasks.keys().map(String::as_str), now);
        self.fill(config, overrides, now);
        if let Err(error) = history {
            self.errors
                .push(format!("Load estimates unavailable: {error:#}"));
        }
    }

    fn fill(
        &mut self,
        config: &Config,
        overrides: &BTreeMap<String, Override>,
        now: DateTime<Utc>,
    ) {
        let (until, buckets) = self.range.window(now).unzip();
        self.buckets = buckets.unwrap_or_default();
        // The chosen bucket left the range, or belonged to another one.
        if self.buckets.position(&self.bucket).is_none() {
            self.bucket.clear();
        }
        self.slots = config.settings.max_concurrent;
        self.errors.clear();
        let limit = if until.is_some() { usize::MAX } else { LIMIT };
        let mut found = BTreeMap::new();
        for task in config.tasks.values().filter(|task| task.enabled) {
            // Keep the earliest `limit` slots across all tasks. Once this
            // task reaches the cutoff or leaves the range, none of its later
            // dates can enter.
            let mut insert = |at: DateTime<Utc>, rescheduled: bool| {
                if until.is_some_and(|until| at > until) {
                    return ControlFlow::Break(());
                }
                let key = (at, task.id.as_str());
                found.insert(key, (task, rescheduled));
                if found.len() > limit {
                    found.pop_last();
                }
                if found.len() == limit && key >= *found.last_key_value().unwrap().0 {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            };
            let mut after = now;
            if let Some(replacement) = overrides.get(&task.id) {
                if insert(replacement.due_at, true).is_break() {
                    continue;
                }
                // An override replaces all regular occurrences through its
                // due time. An overdue one does not replay missed ticks.
                after = now.max(replacement.due_at);
            }
            if let Err(error) = schedule::scan_after(task, after, |at| insert(at, false)) {
                self.errors.push(format!("{error:#}"));
            }
        }
        self.rows = found
            .into_iter()
            .map(|((at, id), (task, rescheduled))| {
                let replacement = if rescheduled { overrides.get(id) } else { None };
                Occurrence {
                    id: format!("{id}@{}", at.timestamp()),
                    task: id.to_owned(),
                    at,
                    model: model_label(task.model.as_deref(), task.thinking.as_deref()),
                    advisor: model_label(task.advisor_model.as_deref(), None),
                    origin: replacement.map_or(Origin::Regular, |value| {
                        Origin::of(value.source_run.as_deref(), value.reason.as_deref())
                    }),
                    reason: replacement
                        .and_then(|value| value.reason.clone())
                        .unwrap_or_default(),
                    bucket: self.buckets.index(at, &Local),
                    estimate: self.estimates.get(id),
                }
            })
            .collect();
    }

    /// Rows the search and the schedule filter keep, in every time bucket.
    fn matching(&self, f: &Filters) -> impl Iterator<Item = &Occurrence> {
        self.rows.iter().filter(move |row| {
            let kind = row.origin.label();
            (f.status.is_empty() || f.status == kind)
                && f.matches([
                    row.task.as_str(),
                    row.model.as_str(),
                    row.advisor.as_str(),
                    kind,
                    row.reason.as_str(),
                ])
        })
    }

    /// The listed rows: those that also lie in the chosen time bucket, up to
    /// [`LISTED`].
    pub fn visible(&self, f: &Filters) -> impl Iterator<Item = &Occurrence> {
        let chosen = self.buckets.position(&self.bucket);
        self.matching(f)
            .filter(move |row| chosen.is_none_or(|bucket| row.bucket == bucket))
            .take(LISTED)
    }

    /// The totals of `rows` and of each time bucket.
    fn tally<'a>(&self, rows: impl Iterator<Item = &'a Occurrence>) -> (Tally, Vec<Tally>) {
        let mut total = Tally::default();
        let mut buckets = vec![Tally::default(); self.buckets.list.len()];
        for row in rows {
            total.add(row);
            if let Some(bucket) = buckets.get_mut(row.bucket) {
                bucket.add(row);
            }
        }
        (total, buckets)
    }

    /// Share of the slots' time in a whole bucket that `tally` is expected
    /// to take, as if the work ended in the bucket it starts in.
    fn slot_use(&self, tally: &Tally) -> Option<f64> {
        let capacity = self.slots as f64 * self.buckets.secs() as f64;
        (tally.known > 0 && capacity > 0.0).then(|| tally.load / capacity)
    }

    /// The busiest time bucket by the chosen metric, the earliest on a tie.
    fn peak(&self, tallies: &[Tally]) -> StatItem {
        let label = match self.metric {
            Metric::Count => "Peak",
            Metric::Load => "Peak load",
        };
        let busiest = self
            .buckets
            .list
            .iter()
            .zip(tallies)
            .filter(|(_, tally)| self.metric.of(tally) > 0.0)
            .min_by(|a, b| self.metric.of(b.1).total_cmp(&self.metric.of(a.1)));
        let Some((bucket, tally)) = busiest else {
            return StatItem::new(label, EMPTY);
        };
        let mut detail = match self.metric {
            Metric::Count => format!("{} run{}", tally.count, plural(tally.count)),
            Metric::Load => span(tally.load),
        };
        if self.metric == Metric::Load
            && let Some(share) = self.slot_use(tally)
        {
            detail.push_str(&format!(" · {:.0}% of slots", share * 100.0));
        }
        StatItem::new(label, bucket.label.as_str())
            .sub(detail)
            .title(bucket.title.as_str())
    }

    fn stats(&self, total: &Tally, tallies: &[Tally], now: DateTime<Utc>) -> ui::Stats<()> {
        let counted = self.buckets.list.is_empty();
        let scheduled = StatItem::new(
            if counted { "Upcoming" } else { "Scheduled" },
            total.count.to_string(),
        )
        .sub(format!("{} · Local time", self.range.label()));
        let load = match total.load_text() {
            Some(load) => {
                let mut sub = format!(
                    "{:.0} of {} expected to start omp",
                    total.launches, total.known
                );
                if total.known < total.count {
                    sub.push_str(&format!(" · {} without history", total.count - total.known));
                }
                StatItem::new("Estimated load", load).sub(sub).title(format!(
                    "From up to {SAMPLE} scheduled runs of each task in the last {WINDOW_DAYS} days"
                ))
            }
            None if total.count > 0 => StatItem::new("Estimated load", EMPTY).sub("No run history"),
            None => StatItem::new("Estimated load", EMPTY),
        };
        let changed = total.rescheduled();
        let mut rescheduled =
            StatItem::new("Rescheduled", changed.to_string()).tone(if changed > 0 {
                Tone::Warning
            } else {
                Tone::Neutral
            });
        if let Some(mix) = total.mix() {
            rescheduled = rescheduled.sub(mix);
        }
        let last = if !counted {
            self.peak(tallies)
        } else if let Some(row) = self.rows.first() {
            StatItem::new("Next run", short_time(row.at))
                .sub(relative(row.at, now))
                .title(local_time(row.at))
        } else {
            StatItem::new("Next run", EMPTY)
        };
        ui::stats([scheduled, load, rescheduled, last])
    }

    /// The range, and beside it what the bucket bars compare.
    fn toolbar(&self) -> ui::Row<()> {
        let mut range = ui::tabs()
            .key("range")
            .variant("segmented")
            .active(self.range.id());
        for choice in Range::ALL {
            range = range.tab(choice.id(), choice.label());
        }
        let bar = ui::row()
            .key("timeline")
            .gap("sm")
            .justify("between")
            .align("center")
            .wrap(true)
            .child(range);
        if self.buckets.list.is_empty() {
            return bar;
        }
        bar.child(
            ui::tabs()
                .key("metric")
                .variant("segmented")
                .active(self.metric.id())
                .tab(Metric::Count.id(), "Count")
                .tab(Metric::Load.id(), "Estimated load"),
        )
    }

    fn bucket_table(&self, tallies: &[Tally]) -> ui::Table<()> {
        let top = tallies
            .iter()
            .map(|tally| self.metric.of(tally))
            .fold(0.0, f64::max);
        let rows: Vec<_> = self
            .buckets
            .list
            .iter()
            .zip(tallies)
            .map(|(bucket, tally)| {
                let share = if top > 0.0 {
                    self.metric.of(tally) / top
                } else {
                    0.0
                };
                let slot_use = match self.slot_use(tally) {
                    Some(share) => {
                        let cell = TextCell::new(format!("{:.0}%", share * 100.0));
                        // More work than the slots can take inside the bucket.
                        if share >= 1.0 {
                            cell.dot(Tone::Warning)
                        } else {
                            cell
                        }
                    }
                    None => TextCell::new(EMPTY),
                };
                TableRow::new(&bucket.id)
                    .title(bucket.title.as_str())
                    .disabled(tally.count == 0)
                    .cell("time", bucket.label.as_str())
                    .cell(
                        "bar",
                        MeterCell {
                            value: Some(share),
                            ..MeterCell::default()
                        },
                    )
                    .cell("count", tally.count.to_string())
                    .cell(
                        "load",
                        tally.load_text().unwrap_or_else(|| EMPTY.to_owned()),
                    )
                    .cell("use", slot_use)
                    .cell("changed", tally.mix().unwrap_or_else(|| EMPTY.to_owned()))
            })
            .collect();
        ui::table()
            .key("buckets")
            .selectable(true)
            .selected(&self.bucket)
            .col(Column::new("time", "Time").priority(6.).grow(1.))
            .col(Column::new("bar", "Share of peak").priority(2.))
            .col(
                Column::new("count", "Runs")
                    .priority(5.)
                    .align(TextAlign::End)
                    .mono(true),
            )
            .col(
                Column::new("load", "Est. load")
                    .priority(4.)
                    .align(TextAlign::End)
                    .mono(true),
            )
            .col(
                Column::new("use", "Slot use")
                    .priority(3.)
                    .align(TextAlign::End)
                    .mono(true),
            )
            .col(Column::new("changed", "Rescheduled").priority(1.))
            .rows(rows)
    }

    pub fn view(&self, page: ui::Col<()>, f: &Filters, now: DateTime<Utc>) -> View {
        let (total, all) = self.tally(self.rows.iter());
        let mut page = page.child(self.stats(&total, &all, now));
        for error in &self.errors {
            page = page.child(ui::text(error.as_str()).tone(Tone::Error));
        }
        // The buckets count what the search and the schedule filter keep, so
        // each bar says what choosing its bucket lists.
        let (matched, kept) = self.tally(self.matching(f));
        let bucketed = !self.buckets.list.is_empty();
        let listed = self
            .buckets
            .position(&self.bucket)
            .map_or(matched.count, |bucket| kept[bucket].count);
        let rows: Vec<_> = self.visible(f).map(|row| row.table_row(now)).collect();
        let shown = rows.len();
        let mut filters = f
            .bar("Search tasks and models", listed, self.rows.len())
            .child(
                ui::select().key("status").value(&f.status).options(
                    std::iter::once(SelectOption::new("", "All schedules"))
                        .chain(
                            [
                                Origin::Regular,
                                Origin::Manual,
                                Origin::Usage,
                                Origin::Agent,
                            ]
                            .map(|origin| SelectOption::new(origin.label(), origin.label())),
                        )
                        .collect::<Vec<_>>(),
                ),
            );
        if bucketed {
            filters = filters.child(
                ui::select().key("bucket").value(&self.bucket).options(
                    std::iter::once(SelectOption::new("", "All time buckets"))
                        .chain(self.buckets.list.iter().zip(&kept).map(|(bucket, tally)| {
                            SelectOption::new(&bucket.id, &bucket.label)
                                .detail(tally.count.to_string())
                                .disabled(tally.count == 0)
                        }))
                        .collect::<Vec<_>>(),
                ),
            );
        }
        let empty = if !self.rows.is_empty() {
            "No matching scheduled runs".to_owned()
        } else if bucketed {
            format!("No runs in the {}", self.range.label().to_lowercase())
        } else {
            "No upcoming runs".to_owned()
        };
        let mut page = page.child(self.toolbar()).child(filters);
        if bucketed {
            page = page.child(self.bucket_table(&kept));
        }
        page = page.child(
            ui::table()
                .key("upcoming")
                .selectable(true)
                .selected(&f.selected)
                .col(Column::new("at", "Scheduled").priority(7.))
                .col(Column::new("task", "Task").priority(6.).grow(1.))
                .col(Column::new("kind", "Schedule").priority(5.))
                .col(
                    Column::new("rate", "Launch rate")
                        .priority(4.)
                        .align(TextAlign::End)
                        .mono(true),
                )
                .col(
                    Column::new("run", "Avg run")
                        .priority(3.)
                        .align(TextAlign::End)
                        .mono(true),
                )
                .col(Column::new("model", "Model · effort").priority(2.))
                .col(Column::new("advisor", "Advisor · effort").priority(1.))
                .empty(empty)
                .rows(rows),
        );
        if listed > shown {
            page = page.child(
                ui::text(format!(
                    "Listing the first {shown} of {listed} matching runs. \
                     Search or choose a time bucket to reach the rest."
                ))
                .tone(Tone::Muted),
            );
        }
        View::new().main(page)
    }

    /// Narrow the list to time bucket `id`; an empty id lists all buckets.
    fn choose(&mut self, id: &str) -> Effect {
        if !id.is_empty() && self.buckets.position(id).is_none() {
            return Effect::None;
        }
        id.clone_into(&mut self.bucket);
        Effect::Redraw
    }

    /// Move to the next or previous time bucket that holds a run. Stepping
    /// back from the first one lists all buckets again.
    fn step(&mut self, forward: bool) -> Effect {
        let mut busy = vec![false; self.buckets.list.len()];
        for row in &self.rows {
            if let Some(seen) = busy.get_mut(row.bucket) {
                *seen = true;
            }
        }
        let current = self.buckets.position(&self.bucket);
        let target = if forward {
            let from = current.map_or(0, |at| at + 1);
            let Some(next) = (from..busy.len()).find(|&at| busy[at]) else {
                return Effect::None;
            };
            Some(next)
        } else {
            let Some(current) = current else {
                return Effect::None;
            };
            (0..current).rev().find(|&at| busy[at])
        };
        match target {
            Some(at) => self.buckets.list[at].id.clone_into(&mut self.bucket),
            None => self.bucket.clear(),
        }
        Effect::Redraw
    }

    /// Take a pointer event of the timeline's own controls: the range and
    /// metric tabs, a row of the bucket table (choosing the chosen bucket
    /// again lists all of them) and the bucket menu.
    pub fn event(&mut self, event: &Event) -> Effect {
        match event {
            Event::Select(select) => match select.id.rsplit('.').next() {
                Some("range") => match Range::ALL
                    .into_iter()
                    .find(|range| range.id() == select.item)
                {
                    Some(range) if range != self.range => {
                        self.range = range;
                        Effect::Reload
                    }
                    _ => Effect::None,
                },
                Some("metric") => {
                    self.metric = if select.item == Metric::Load.id() {
                        Metric::Load
                    } else {
                        Metric::Count
                    };
                    Effect::Redraw
                }
                Some("buckets") if select.item == self.bucket => self.choose(""),
                Some("buckets") => self.choose(&select.item),
                _ => Effect::None,
            },
            Event::Change(change) if change.id.ends_with(".bucket") => {
                self.choose(change.value.as_str().unwrap_or_default())
            }
            _ => Effect::None,
        }
    }

    /// Take one of the timeline's own keys: `t` turns to the next range,
    /// `m` flips the metric and the horizontal arrows step through the time
    /// buckets.
    pub fn key(&mut self, key: &Key) -> Effect {
        if key.is("t") {
            self.range = match self.range {
                Range::Next => Range::Day,
                Range::Day => Range::Week,
                Range::Week => Range::Next,
            };
            return Effect::Reload;
        }
        if self.buckets.list.is_empty() {
            return Effect::None;
        }
        if key.is("m") {
            self.metric = match self.metric {
                Metric::Count => Metric::Load,
                Metric::Load => Metric::Count,
            };
            Effect::Redraw
        } else if key.is("right") {
            self.step(true)
        } else if key.is("left") {
            self.step(false)
        } else {
            Effect::None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::RunStatus;
    use crate::store::Store;
    use crate::store::timeline::testing::{launched, run};
    use serde_json::json;
    use std::path::Path;
    use tern_sdk::wire::{Change, Select};

    fn at(text: &str) -> DateTime<Utc> {
        text.parse().unwrap()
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

    /// Enabled UTC tasks given as `(id, dtstart, rrule)`, on four slots.
    fn config(tasks: &[(&str, &str, &str)]) -> Config {
        let mut text = String::from(
            "[settings]\nmax_concurrent = 4\n\
             [defaults]\nrepo = \"/tmp\"\nbase_branch = \"main\"\ntimezone = \"UTC\"\n",
        );
        for (id, dtstart, rrule) in tasks {
            text.push_str(&format!(
                "[tasks.{id}]\nenabled = true\nprompt = \"Check\"\n\
                 dtstart = \"{dtstart}\"\nrrule = \"{rrule}\"\n"
            ));
        }
        crate::config::parse(&text).unwrap()
    }

    fn replacement(
        config: &Config,
        task: &str,
        due_at: DateTime<Utc>,
        source_run: Option<&str>,
        reason: Option<&str>,
    ) -> (String, Override) {
        let value = Override {
            task_id: task.to_owned(),
            due_at,
            source_run: source_run.map(str::to_owned),
            reason: reason.map(str::to_owned),
            created_at: due_at - TimeDelta::days(1),
            schedule: config.tasks[task].schedule_fingerprint(),
        };
        (task.to_owned(), value)
    }

    fn select(key: &str, item: &str) -> Event {
        Event::Select(Select {
            id: format!("main.{key}"),
            item: item.to_owned(),
            ..Default::default()
        })
    }

    fn pick(bucket: &str) -> Event {
        Event::Change(Change {
            id: "main.filters.bucket".to_owned(),
            value: json!(bucket),
            ..Default::default()
        })
    }

    fn search(text: &str) -> Filters {
        let mut filters = Filters::default();
        filters.key(&Key {
            text: Some(text.to_owned()),
            ..Key::named("paste")
        });
        filters
    }

    fn tasks<'a>(schedule: &'a Upcoming, f: &Filters) -> Vec<&'a str> {
        schedule.visible(f).map(|row| row.task.as_str()).collect()
    }

    fn plain(schedule: &Upcoming, f: &Filters, now: DateTime<Utc>) -> String {
        schedule.view(ui::col(), f, now).plain(200)
    }

    #[test]
    fn replacement_suppresses_regular_dates_through_its_due_time_only() {
        let config = crate::config::parse(
            r#"
[defaults]
repo = "/tmp"
base_branch = "main"
timezone = "Asia/Tokyo"
model = "provider/main"
thinking = "medium"
advisor_model = "provider/reviewer:high"
[tasks.daily]
enabled = true
prompt = "Check"
dtstart = "2026-01-01T09:00:00"
rrule = "FREQ=DAILY;COUNT=4"
[tasks.disabled]
prompt = "Skip"
dtstart = "2026-01-01T09:00:00"
rrule = "FREQ=HOURLY"
"#,
        )
        .unwrap();
        let now = at("2026-01-01T00:00:00Z");
        let overrides = BTreeMap::from([replacement(
            &config,
            "daily",
            now + TimeDelta::days(2),
            None,
            None,
        )]);
        let schedule = Upcoming::new(&config, &overrides, now);
        let dates: Vec<_> = schedule.rows.iter().map(|r| (r.at, r.origin)).collect();
        assert_eq!(
            dates,
            [
                (now + TimeDelta::days(2), Origin::Manual),
                (now + TimeDelta::days(3), Origin::Regular)
            ]
        );
        let mut filters = Filters::default();
        filters.status = "Manual change".into();
        let dates: Vec<_> = schedule.visible(&filters).map(|row| row.at).collect();
        assert_eq!(dates, [now + TimeDelta::days(2)]);

        let text = plain(&schedule, &filters, now);
        assert!(text.contains("provider/main · medium"));
        assert!(text.contains("provider/reviewer:high"));
        assert!(
            text.lines()
                .any(|line| line.contains("daily") && line.contains("Manual change"))
        );
        // A count of occurrences has no time buckets to compare.
        assert!(text.contains("[Next 20]  Next 24 hours  Next 7 days"));
        assert!(!text.contains("[Count]"));
        assert!(text.contains("Estimated load: — (No run history)"));
    }

    #[test]
    fn later_tasks_can_displace_dates_from_a_frequent_task_and_share_a_time() {
        let config = config(&[
            ("frequent", "2026-01-01T00:00:00", "FREQ=MINUTELY"),
            ("once", "2026-01-01T00:02:00", "FREQ=DAILY;COUNT=1"),
        ]);
        let now = at("2026-01-01T00:00:00Z");
        let schedule = Upcoming::new(&config, &BTreeMap::new(), now);
        let rows = schedule.rows;
        assert_eq!(rows.len(), LIMIT);
        assert_eq!(rows[0].at, now + TimeDelta::minutes(1));
        assert_eq!(rows[1].at, rows[2].at);
        assert_eq!(rows[1].task, "frequent");
        assert_eq!(rows[2].task, "once");
        assert_eq!(
            rows.last().unwrap().at,
            now + TimeDelta::minutes(LIMIT as i64 - 1)
        );
    }

    #[test]
    fn an_override_is_told_apart_by_who_set_it() {
        let usage = "usage: anthropic/5h 3% left < 10%";
        assert_eq!(Origin::of(None, None), Origin::Manual);
        assert_eq!(Origin::of(None, Some("back from holiday")), Origin::Manual);
        assert_eq!(Origin::of(None, Some(usage)), Origin::Usage);
        // Only the daemon's exact prefix marks a deferral.
        assert_eq!(Origin::of(None, Some("usage is fine")), Origin::Manual);
        assert_eq!(Origin::of(None, Some("Usage: low")), Origin::Manual);
        // A run's request stays one whatever reason it gives.
        assert_eq!(Origin::of(Some("r1"), Some(usage)), Origin::Agent);

        let config = config(&[
            ("plain", "2026-01-01T06:00:00", "FREQ=DAILY"),
            ("held", "2026-01-01T07:00:00", "FREQ=DAILY"),
            ("throttled", "2026-01-01T08:00:00", "FREQ=DAILY"),
            ("asked", "2026-01-01T09:00:00", "FREQ=DAILY"),
        ]);
        let now = at("2026-01-01T00:00:00Z");
        let hours = |hours| now + TimeDelta::hours(hours);
        let overrides = BTreeMap::from([
            replacement(&config, "held", hours(1), None, Some("back from holiday")),
            replacement(&config, "throttled", hours(2), None, Some(usage)),
            replacement(&config, "asked", hours(3), Some("r1"), None),
        ]);
        let schedule = Upcoming::new(&config, &overrides, now);

        let text = plain(&schedule, &Filters::default(), now);
        assert!(text.contains("Rescheduled: 3 (1 manual · 1 usage · 1 agent)"));
        for (task, label) in [
            ("plain", "Regular"),
            ("held", "Manual change"),
            ("throttled", "Usage deferral"),
            ("asked", "Agent request"),
        ] {
            assert!(
                text.lines()
                    .any(|line| line.contains(task) && line.contains(label)),
                "{task}"
            );
        }
        let mut deferred = Filters::default();
        deferred.status = "Usage deferral".into();
        assert_eq!(tasks(&schedule, &deferred), ["throttled"]);
        // Only a tooltip shows the reason, but the search reads it.
        assert_eq!(tasks(&schedule, &search("5H 3%")), ["throttled"]);
        assert_eq!(tasks(&schedule, &search("holiday")), ["held"]);
    }

    #[test]
    fn a_time_span_lists_every_occurrence_through_its_last_instant() {
        let config = config(&[
            ("hourly", "2026-01-01T00:05:00", "FREQ=HOURLY"),
            ("daily", "2026-01-01T00:10:00", "FREQ=DAILY"),
            ("edge", "2026-01-02T00:00:00", "FREQ=DAILY;COUNT=1"),
            ("beyond", "2026-01-02T00:00:01", "FREQ=DAILY;COUNT=1"),
            ("moved", "2026-01-01T00:30:00", "FREQ=HOURLY"),
            ("overdue", "2026-01-01T12:00:00", "FREQ=DAILY"),
        ]);
        let now = at("2026-01-01T00:00:00Z");
        let until = now + TimeDelta::hours(24);
        let overrides = BTreeMap::from([
            // Past the range: it hides the task's regular dates inside it.
            replacement(&config, "moved", now + TimeDelta::hours(30), None, None),
            // Not started yet: it is due now, and replays nothing.
            replacement(&config, "overdue", now - TimeDelta::hours(2), None, None),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let all = Filters::default();

        let mut schedule = Upcoming::new(&config, &overrides, now);
        assert_eq!(schedule.rows.len(), LIMIT);
        assert_eq!(
            schedule.event(&select("timeline.range", "next")),
            Effect::None
        );
        assert_eq!(
            schedule.event(&select("timeline.range", "month")),
            Effect::None
        );
        assert_eq!(
            schedule.event(&select("timeline.range", "day")),
            Effect::Reload
        );
        schedule.reload(&paths, &config, &overrides, now);
        assert!(schedule.errors.is_empty());

        // 24 hourly, the daily one, the edge, and the overdue task twice.
        assert_eq!(schedule.rows.len(), 28);
        let (first, last) = (&schedule.rows[0], &schedule.rows[27]);
        assert_eq!(
            (first.task.as_str(), first.origin),
            ("overdue", Origin::Manual)
        );
        assert_eq!((last.task.as_str(), last.at), ("edge", until));
        assert_eq!(
            (first.bucket, last.bucket),
            (0, schedule.buckets.list.len() - 1)
        );

        let now_bucket = &schedule.buckets.list[0];
        let text = plain(&schedule, &all, now);
        assert!(text.contains("Scheduled: 28 (Next 24 hours · Local time)"));
        assert!(text.contains("Rescheduled: 1 (1 manual)"));
        assert!(text.contains(&format!("Peak: {} (3 runs)", now_bucket.label)));
        assert!(text.contains("Next 20  [Next 24 hours]  Next 7 days [Count]  Estimated load"));
        assert!(text.lines().any(|line| {
            line.starts_with(now_bucket.label.as_str())
                && line.contains("[##########] 100%")
                && line.ends_with("1 manual")
        }));
        assert!(text.contains("28 / 28"));

        let (now_id, end_id) = (
            now_bucket.id.clone(),
            schedule.buckets.list.last().unwrap().id.clone(),
        );
        assert_eq!(schedule.event(&select("buckets", &now_id)), Effect::Redraw);
        assert_eq!(tasks(&schedule, &all), ["overdue", "hourly", "daily"]);
        assert!(plain(&schedule, &all, now).contains("3 / 28"));
        // Choosing the chosen row again lists every bucket.
        assert_eq!(schedule.event(&select("buckets", &now_id)), Effect::Redraw);
        assert_eq!(schedule.visible(&all).count(), 28);
        // The menu sets its value instead: twice is still that bucket.
        assert_eq!(schedule.event(&pick(&end_id)), Effect::Redraw);
        assert_eq!(schedule.event(&pick(&end_id)), Effect::Redraw);
        assert_eq!(tasks(&schedule, &all), ["edge"]);
        // A day is no bucket of this range.
        assert_eq!(
            schedule.event(&select("buckets", "2026-01-01")),
            Effect::None
        );
        assert_eq!(schedule.event(&pick("2026-01-01")), Effect::None);
        assert_eq!(tasks(&schedule, &all), ["edge"]);
        assert_eq!(schedule.event(&pick("")), Effect::Redraw);
        assert_eq!(schedule.visible(&all).count(), 28);

        // Two hours on, the chosen hour has left the range.
        assert_eq!(schedule.event(&select("buckets", &now_id)), Effect::Redraw);
        schedule.reload(&paths, &config, &overrides, now + TimeDelta::hours(2));
        assert!(schedule.bucket.is_empty());
        assert_eq!(schedule.visible(&all).count(), schedule.rows.len());
        assert!(schedule.rows.iter().any(|row| row.task == "beyond"));
    }

    #[test]
    fn a_long_list_is_cut_after_filtering_and_says_so() {
        let config = config(&[
            ("often", "2026-01-01T00:00:00", "FREQ=MINUTELY;INTERVAL=5"),
            ("rare", "2026-01-01T23:59:00", "FREQ=DAILY"),
        ]);
        let now = at("2026-01-01T00:00:00Z");
        let mut schedule = Upcoming {
            range: Range::Day,
            ..Default::default()
        };
        schedule.fill(&config, &BTreeMap::new(), now);
        let all = Filters::default();

        assert_eq!(schedule.rows.len(), 289);
        assert_eq!(schedule.visible(&all).count(), LISTED);
        let text = plain(&schedule, &all, now);
        assert!(text.contains("289 / 289"));
        assert!(text.contains("Listing the first 200 of 289 matching runs."));

        // The last row of the range is past the cut, yet the search finds it.
        let rare = search("rare");
        assert_eq!(tasks(&schedule, &rare), ["rare"]);
        let text = plain(&schedule, &rare, now);
        assert!(text.contains("1 / 289"));
        assert!(!text.contains("Listing the first"));

        // A whole hour holds twelve five-minute runs, far below the cut.
        let noon = schedule.buckets.index(at("2026-01-01T12:30:00Z"), &Local);
        let noon = schedule.buckets.list[noon].id.clone();
        assert_eq!(schedule.event(&pick(&noon)), Effect::Redraw);
        assert_eq!(schedule.visible(&all).count(), 12);
        let text = plain(&schedule, &all, now);
        assert!(text.contains("12 / 289"));
        assert!(!text.contains("Listing the first"));
    }

    #[test]
    fn estimated_load_weighs_each_occurrence_by_its_task_history() {
        let config = config(&[
            ("busy", "2026-01-01T00:05:00", "FREQ=HOURLY"),
            ("idle", "2026-01-01T00:10:00", "FREQ=HOURLY"),
            ("heavy", "2026-01-01T12:05:00", "FREQ=DAILY"),
            ("fresh", "2026-01-01T05:06:00", "FREQ=DAILY"),
            ("still", "2026-01-01T05:07:00", "FREQ=DAILY"),
            ("calm", "2026-01-01T05:08:00", "FREQ=DAILY"),
        ]);
        let now = at("2026-01-01T00:00:00Z");
        let ago = |hours| now - TimeDelta::hours(hours);
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let mut store = Store::open(&paths.database).unwrap();
        // Half of busy's occurrences start omp, for half an hour each.
        for (id, hours) in [("b1", 30), ("b2", 31)] {
            let run = launched(id, "busy", ago(hours), 1800);
            store.save(&run, "finished").unwrap();
        }
        for (id, task, hours) in [
            ("b3", "busy", 32),
            ("b4", "busy", 33),
            ("i1", "idle", 30),
            ("i2", "idle", 31),
            ("s1", "still", 30),
            ("c1", "calm", 30),
        ] {
            let run = run(id, task, ago(hours), RunStatus::NoChanges);
            store.save(&run, "preflight").unwrap();
        }
        for (id, hours) in [("h1", 30), ("h2", 54)] {
            let run = launched(id, "heavy", ago(hours), 7200);
            store.save(&run, "finished").unwrap();
        }
        // A run a person asked for says nothing about fresh's schedule.
        let mut asked = launched("f1", "fresh", ago(30), 600);
        asked.manual = true;
        store.save(&asked, "manual").unwrap();
        drop(store);

        let mut schedule = Upcoming {
            range: Range::Day,
            ..Default::default()
        };
        schedule.reload(&paths, &config, &BTreeMap::new(), now);
        assert!(schedule.errors.is_empty());
        let all = Filters::default();
        let bucket = |text| &schedule.buckets.list[schedule.buckets.index(at(text), &Local)];
        let (five, noon) = (
            bucket("2026-01-01T05:05:00Z"),
            bucket("2026-01-01T12:05:00Z"),
        );
        let (five_id, five_label, noon_label) =
            (five.id.clone(), five.label.clone(), noon.label.clone());
        let row = |text: &str, label: &str, cells: &[&str]| {
            text.lines()
                .any(|line| line.starts_with(label) && cells.iter().all(|cell| line.contains(cell)))
        };

        // busy 24 × 15m and heavy 2h; idle, still and calm never start omp.
        let text = plain(&schedule, &all, now);
        assert!(text.contains("Scheduled: 52 (Next 24 hours · Local time)"));
        assert!(
            text.contains(
                "Estimated load: 8h (13 of 51 expected to start omp · 1 without history)"
            )
        );
        // Five runs share the busiest hour, but only busy's is expected to
        // cost anything there.
        assert!(text.contains(&format!("Peak: {five_label} (5 runs)")));
        assert!(row(&text, &five_label, &["[##########] 100%", "15m", "6%"]));
        assert!(row(
            &text,
            &noon_label,
            &["[######----] 60%", "2h 15m", "56%"]
        ));

        assert_eq!(schedule.key(&Key::named("m")), Effect::Redraw);
        let text = plain(&schedule, &all, now);
        assert!(text.contains(&format!("Peak load: {noon_label} (2h 15m · 56% of slots)")));
        assert!(text.contains("Next 20  [Next 24 hours]  Next 7 days Count  [Estimated load]"));
        assert!(row(&text, &noon_label, &["[##########] 100%", "2h 15m"]));
        assert!(row(&text, &five_label, &["[#---------] 11%", "15m"]));

        assert_eq!(schedule.event(&select("buckets", &five_id)), Effect::Redraw);
        assert_eq!(
            tasks(&schedule, &all),
            ["busy", "fresh", "still", "calm", "idle"]
        );
        let text = plain(&schedule, &all, now);
        let listed = |task: &str| text.lines().find(|line| line.contains(task)).unwrap();
        assert!(listed("busy").contains("50%") && listed("busy").contains("30m"));
        assert!(listed("idle").contains("0%") && !listed("idle").contains("0s"));
        assert!(!listed("fresh").contains('%'));

        // Arrow keys walk the buckets that hold runs; the range's last hour
        // holds none.
        assert_eq!(schedule.event(&pick("")), Effect::Redraw);
        assert_eq!(schedule.key(&Key::named("left")), Effect::None);
        assert_eq!(schedule.key(&Key::named("right")), Effect::Redraw);
        assert_eq!(schedule.bucket, schedule.buckets.list[0].id);
        assert_eq!(schedule.key(&Key::named("left")), Effect::Redraw);
        assert!(schedule.bucket.is_empty());
        let last_busy = schedule.buckets.list[23].id.clone();
        assert_eq!(schedule.event(&pick(&last_busy)), Effect::Redraw);
        assert_eq!(schedule.key(&Key::named("right")), Effect::None);
        assert_eq!(schedule.bucket, last_busy);
    }

    #[test]
    fn unreadable_history_costs_the_estimates_not_the_schedule() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        std::fs::write(&paths.database, "not a database").unwrap();
        let config = config(&[("job", "2026-01-01T00:05:00", "FREQ=HOURLY")]);
        let now = at("2026-01-01T00:00:00Z");
        let mut schedule = Upcoming::default();
        schedule.reload(&paths, &config, &BTreeMap::new(), now);

        assert_eq!(schedule.rows.len(), LIMIT);
        assert_eq!(schedule.errors.len(), 1);
        let text = plain(&schedule, &Filters::default(), now);
        assert!(text.contains("Load estimates unavailable: "));
        assert!(text.contains("Estimated load: — (No run history)"));
    }

    #[test]
    fn an_empty_range_says_so_and_its_keys_have_nothing_to_move() {
        let config = config(&[]);
        let now = at("2026-01-01T00:00:00Z");
        let none = BTreeMap::new();
        let all = Filters::default();
        let mut schedule = Upcoming::new(&config, &none, now);
        let text = plain(&schedule, &all, now);
        assert!(text.contains("No upcoming runs"));
        assert!(text.contains("Next run: —"));
        // Without time buckets there is nothing to compare or to step through.
        assert_eq!(schedule.key(&Key::named("m")), Effect::None);
        assert_eq!(schedule.key(&Key::named("right")), Effect::None);

        assert_eq!(schedule.key(&Key::named("t")), Effect::Reload);
        schedule.fill(&config, &none, now);
        let text = plain(&schedule, &all, now);
        assert!(text.contains("Scheduled: 0 (Next 24 hours · Local time)"));
        assert!(text.contains("Peak: —"));
        assert!(text.contains("No runs in the next 24 hours"));
        assert_eq!(schedule.key(&Key::named("right")), Effect::None);

        assert_eq!(schedule.key(&Key::named("t")), Effect::Reload);
        schedule.fill(&config, &none, now);
        assert!(plain(&schedule, &all, now).contains("No runs in the next 7 days"));
        // A chord is someone else's key.
        let chord = Key {
            ctrl: true,
            ..Key::named("t")
        };
        assert_eq!(schedule.key(&chord), Effect::None);
        assert_eq!(schedule.key(&Key::named("t")), Effect::Reload);
        assert_eq!(schedule.range, Range::Next);
    }
}
