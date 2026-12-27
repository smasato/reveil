//! A chronological preview of scheduled occurrences, not a dispatch queue.

mod buckets;
mod calendar;
mod estimate;
mod forecast;
mod scenario;

use super::{
    EMPTY, Filters, calendar_time, format_duration, layout, local_time, model_label, relative,
    tasks::{Poll, closed_windows},
    time_cell,
};
use crate::cli::{plural, task_data};
use crate::model::{CommandError, ErrorCode, Override, Task};
use crate::store::timeline::LaunchHistory;
use crate::{config::Config, paths::Paths, schedule};
use buckets::Buckets;
use calendar::Calendar;
use chrono::{DateTime, Local, SecondsFormat, TimeDelta, Utc};
use estimate::{Estimate, Estimates, SAMPLE, WINDOW_DAYS, missing, span};
use eyre::{Context, Result};
use scenario::{Check, Scenario, prediction::Forecast};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::ops::ControlFlow;
use tern_sdk::ui::{
    self, Column, MeterCell, SelectOption, StatItem, TableRow, TextAlign, TextCell, Tone,
};
use tern_sdk::{Event, Key};

/// Occurrences in the range that is a count rather than a time span.
const LIMIT: usize = 20;
/// Rows listed at once. The search and the time buckets reach the rest.
const LISTED: usize = 200;
const RESCHEDULED: &str = "Rescheduled";
/// The longest window `reveil schedule` previews.
const MAX_AHEAD: TimeDelta = TimeDelta::days(366);

/// How far ahead the timeline looks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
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

    fn duration(self) -> Option<TimeDelta> {
        match self {
            Self::Next => None,
            Self::Day => Some(TimeDelta::hours(24)),
            Self::Week => Some(TimeDelta::days(7)),
        }
    }

    /// The last instant of a time span and its buckets in local time;
    /// neither for a count.
    fn window(self, now: DateTime<Utc>) -> Option<(DateTime<Utc>, Buckets)> {
        let until = now + self.duration()?;
        let buckets = if self == Self::Day {
            Buckets::hourly(now, until, &Local)
        } else {
            Buckets::daily(now, until, &Local)
        };
        Some((until, buckets))
    }
}

/// The schedule as a list or calendar, or a view of the capacity forecast.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Mode {
    #[default]
    Schedule,
    Calendar,
    Polls,
    Capacity,
    Waits,
}

impl Mode {
    const ALL: [Self; 5] = [
        Self::Schedule,
        Self::Calendar,
        Self::Polls,
        Self::Capacity,
        Self::Waits,
    ];

    fn id(self) -> &'static str {
        match self {
            Self::Schedule => "schedule",
            Self::Calendar => "calendar",
            Self::Polls => "polls",
            Self::Capacity => "capacity",
            Self::Waits => "waits",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Schedule => "List",
            Self::Calendar => "Calendar",
            Self::Polls => "Polls",
            Self::Capacity => "Capacity",
            Self::Waits => "Waits",
        }
    }
}

/// What the bars of the time buckets compare.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Metric {
    /// Scheduled occurrences.
    #[default]
    Count,
    /// The slot time they are expected to take.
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
    /// The daemon moved the next run past a window with low remaining quota.
    Usage,
    /// The task's last run asked for it.
    Agent,
}

impl Origin {
    pub fn of(source_run: Option<&str>, usage_deferred: bool) -> Self {
        if source_run.is_some() {
            Self::Agent
        } else if usage_deferred {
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

    /// The origin's name in data.
    fn kind(self) -> &'static str {
        match self {
            Self::Regular => "regular",
            Self::Manual => "manual",
            Self::Usage => "usage",
            Self::Agent => "agent",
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
    /// A calendar entry selected by the pointer.
    Open,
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
    pub(super) fn matches(&self, f: &Filters) -> bool {
        let kind = self.origin.label();
        let rescheduled = self.origin != Origin::Regular;
        let selected = match f.status.as_str() {
            "" => true,
            RESCHEDULED => rescheduled,
            label => label == kind,
        };
        selected
            && f.matches([
                self.task.as_str(),
                self.model.as_str(),
                self.advisor.as_str(),
                kind,
                self.reason.as_str(),
                if rescheduled { RESCHEDULED } else { "" },
            ])
    }

    /// The occurrence as data. One that replaces the regular time says why
    /// when its override does, and names the run when an agent asked.
    fn json(&self, overrides: &BTreeMap<String, Override>) -> Value {
        let mut value = json!({
            "task": self.task,
            "at": self.at,
            "local": local(self.at),
            "kind": self.origin.kind(),
        });
        if !self.reason.is_empty() {
            value["reason"] = self.reason.as_str().into();
        }
        if self.origin == Origin::Agent {
            let run = overrides
                .get(&self.task)
                .and_then(|replacement| replacement.source_run.as_deref());
            value["source_run"] = run.into();
        }
        value
    }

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
    /// Expected seconds of slot time, including preparation.
    load: f64,
    preparation: f64,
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
            self.preparation += estimate.preparation_secs;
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

    /// The expected slot time, unless no task in the set has an estimate.
    fn load_text(&self) -> Option<String> {
        (self.known > 0).then(|| span(self.load))
    }

    /// Add the counts to `value`, by who set the time. With `load`, also
    /// what the estimates add up to: a floor while some occurrences have
    /// none, and unknown rather than zero when all of them lack one.
    fn json(&self, mut value: Value, load: bool) -> Value {
        value["count"] = self.count.into();
        for (origin, count) in [
            (Origin::Regular, self.count - self.rescheduled()),
            (Origin::Manual, self.manual),
            (Origin::Usage, self.usage),
            (Origin::Agent, self.agent),
        ] {
            value[origin.kind()] = count.into();
        }
        if load {
            let known = (self.known > 0 || self.count == 0).then_some(self);
            value["unestimated"] = (self.count - self.known).into();
            value["expected_launches"] = known.map(|tally| tally.launches).into();
            value["expected_secs"] = known.map(|tally| tally.load).into();
            value["expected_preparation_secs"] = known.map(|tally| tally.preparation).into();
        }
        value
    }
}

struct PollPlan {
    task: String,
    interval: u64,
    state: Option<Poll>,
    windows: Option<crate::windows::ExecutionWindows>,
    tz: chrono_tz::Tz,
}

#[derive(Default)]
pub(super) struct Upcoming {
    pub rows: Vec<Occurrence>,
    pub errors: Vec<String>,
    mode: Mode,
    calendar: Option<Box<Calendar>>,
    has_polls: bool,
    polls: Vec<PollPlan>,
    /// Format once per task, not once per occurrence in the forecast.
    windows: BTreeMap<String, String>,
    range: Range,
    metric: Metric,
    /// Id of the time bucket the list is narrowed to; empty for all.
    bucket: String,
    /// Independent of the filtered Schedule list; shared by Capacity and Waits.
    forecast_bucket: String,
    buckets: Buckets,
    /// Buckets with a scheduled row that the current filters keep.
    matching_buckets: Vec<bool>,
    estimates: Estimates,
    forecast: Option<Forecast>,
    /// Runs the daemon starts side by side: what a bucket's load is held
    /// against.
    slots: usize,
}

#[derive(Deserialize)]
struct ViewSettings {
    mode: Mode,
    #[serde(default)]
    range: Range,
    #[serde(default)]
    metric: Metric,
    #[serde(default)]
    bucket: String,
}

/// A future replacement suppresses every regular date through its due time.
/// `after` can also be just before the first date of a later calendar week.
fn scan_task(
    task: &Task,
    replacement: Option<&Override>,
    after: DateTime<Utc>,
    mut visit: impl FnMut(DateTime<Utc>, bool) -> ControlFlow<()>,
) -> Result<()> {
    if !task.has_schedule() {
        return Ok(());
    }
    let after = if let Some(change) = replacement.filter(|value| value.is_future_at(after)) {
        if visit(change.due_at, true).is_break() {
            return Ok(());
        }
        change.due_at
    } else {
        after
    };
    schedule::scan_after(task, after, |at| visit(at, false))?;
    Ok(())
}

impl Upcoming {
    pub(super) fn mode_key(&self) -> &'static str {
        self.mode.id()
    }

    pub(super) fn has_bucket(&self) -> bool {
        match self.mode {
            Mode::Schedule => !self.bucket.is_empty(),
            Mode::Capacity | Mode::Waits => !self.forecast_bucket.is_empty(),
            Mode::Calendar | Mode::Polls => false,
        }
    }

    pub(super) fn clear_bucket(&mut self) {
        match self.mode {
            Mode::Schedule => self.bucket.clear(),
            Mode::Capacity | Mode::Waits => self.forecast_bucket.clear(),
            Mode::Calendar | Mode::Polls => (),
        }
    }

    fn bucket_chip(&self, index: usize) -> ui::Button<()> {
        let bucket = &self.buckets.list[index];
        layout::chip("clear-bucket", &format!("Time bucket: {}", bucket.label))
            .title(format!("Remove time bucket: {}", bucket.title))
    }

    pub(super) fn open_next(&mut self) {
        self.mode = Mode::Schedule;
        self.range = Range::Next;
        self.clear_bucket();
    }

    pub(super) fn view_settings(&self) -> Value {
        let mode = self.mode_key();
        let range = self.range.id();
        match self.mode {
            Mode::Schedule => json!({
                "mode": mode, "range": range, "metric": self.metric.id(), "bucket": self.bucket,
            }),
            Mode::Calendar | Mode::Polls => json!({ "mode": mode }),
            Mode::Capacity | Mode::Waits => json!({
                "mode": mode, "range": range, "bucket": self.forecast_bucket,
            }),
        }
    }

    /// Install a saved mode and its controls before reloading the schedule.
    pub(super) fn apply_view_settings(&mut self, state: &Value) -> Result<()> {
        let settings =
            ViewSettings::deserialize(state).wrap_err("Invalid schedule view settings")?;
        match settings.mode {
            Mode::Schedule => {
                self.range = settings.range;
                self.metric = settings.metric;
                self.bucket = settings.bucket;
            }
            Mode::Calendar if !self.calendar_available() => {
                eyre::bail!("Calendar is unavailable in this Tern session");
            }
            Mode::Calendar | Mode::Polls => (),
            Mode::Capacity | Mode::Waits => {
                self.range = settings.range;
                self.forecast_bucket = settings.bucket;
            }
        }
        self.mode = settings.mode;
        Ok(())
    }

    pub(super) fn apply_calendar_view_settings(&mut self, state: &Value) -> Result<()> {
        let calendar = self
            .calendar
            .as_deref_mut()
            .ok_or_else(|| eyre::eyre!("Calendar is unavailable in this Tern session"))?;
        calendar.apply_view_settings(state)?;
        self.mode = Mode::Calendar;
        Ok(())
    }

    pub(super) fn bucketed(&self) -> bool {
        !self.buckets.list.is_empty()
    }

    pub(super) fn searchable(&self) -> bool {
        matches!(self.mode, Mode::Schedule | Mode::Calendar | Mode::Polls)
    }

    pub(super) fn showing_polls(&self) -> bool {
        self.mode == Mode::Polls
    }

    pub(super) fn update_polls(&mut self, config: &Config, status: &Value) {
        self.polls.clear();
        if !self.showing_polls() {
            return;
        }
        self.polls.extend(
            config
                .tasks
                .values()
                .filter(|task| task.enabled)
                .filter_map(|task| {
                    Some(PollPlan {
                        interval: task.poll_interval_secs?,
                        task: task.id.clone(),
                        state: Poll::load(status, &task.id),
                        windows: task.poll_windows.clone(),
                        tz: task.tz(),
                    })
                }),
        );
        self.polls.sort_by_key(|plan| {
            let next = plan.state.as_ref().and_then(|state| state.next);
            (next.is_none(), next)
        });
    }

    fn visible_polls(&self, f: &Filters) -> impl Iterator<Item = &PollPlan> {
        self.polls
            .iter()
            .filter(move |plan| f.matches([plan.task.as_str()]))
    }

    pub(super) fn poll_ids(&self, f: &Filters) -> impl Iterator<Item = &str> {
        self.visible_polls(f).map(|plan| plan.task.as_str())
    }

    pub(super) fn enable_calendar(&mut self) {
        self.calendar = Some(Box::default());
    }

    pub(super) fn calendar_available(&self) -> bool {
        self.calendar.is_some()
    }

    /// Older renderers may advertise styles but reject a particular sheet.
    pub(super) fn disable_calendar(&mut self) -> bool {
        self.calendar = None;
        if self.mode != Mode::Calendar {
            return false;
        }
        self.mode = Mode::Schedule;
        true
    }

    pub(super) fn calendar(&self) -> Option<&Calendar> {
        self.calendar
            .as_deref()
            .filter(|_| self.mode == Mode::Calendar)
    }

    pub(super) fn calendar_mut(&mut self) -> Option<&mut Calendar> {
        self.calendar
            .as_deref_mut()
            .filter(|_| self.mode == Mode::Calendar)
    }

    fn modes(&self) -> impl Iterator<Item = Mode> {
        Mode::ALL
            .into_iter()
            .filter(|mode| *mode != Mode::Calendar || self.calendar_available())
            .filter(|mode| *mode != Mode::Polls || self.has_polls || self.showing_polls())
    }

    fn active_range(&self) -> Range {
        // A count has no time denominator for capacity. Entering a forecast
        // from the count uses a day without changing the Schedule preference.
        match (self.searchable(), self.range) {
            (false, Range::Next) => Range::Day,
            (_, range) => range,
        }
    }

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
        self.windows.clear();
        for task in config.tasks.values().filter(|task| task.enabled) {
            let text = match (&task.poll_windows, &task.loop_windows) {
                (None, None) => continue,
                (Some(poll), None) => format!("Poll: {poll}"),
                (None, Some(repeat)) => format!("Loop: {repeat}"),
                (Some(poll), Some(repeat)) => format!("Poll: {poll} · Loop: {repeat}"),
            };
            self.windows
                .insert(task.id.clone(), format!("{text} ({})", task.timezone));
        }
        self.has_polls = config
            .tasks
            .values()
            .any(|task| task.poll_interval_secs.is_some());
        if self.showing_polls() {
            self.errors.clear();
            self.forecast = None;
            self.rows.clear();
            return;
        }
        let history = self
            .estimates
            .refresh(paths, config.tasks.keys().map(String::as_str), now);
        if self.mode == Mode::Calendar {
            self.forecast = None;
            self.rows.clear();
            self.errors = self.calendar.as_mut().unwrap().reload(
                paths,
                config,
                overrides,
                &self.estimates,
                now,
            );
        } else {
            self.fill(config, overrides, now);
        }
        if let Err(error) = history {
            self.errors
                .push(format!("Load estimates unavailable: {error:#}"));
        } else if !self.searchable()
            && let Some(duration) = self.active_range().duration()
        {
            let forecast = Scenario::new(self, config, overrides, now, now + duration).dashboard();
            if self
                .buckets
                .position(&self.forecast_bucket)
                .is_none_or(|index| !forecast.selectable(index))
            {
                self.forecast_bucket.clear();
            }
            self.forecast = Some(forecast);
        }
    }

    /// Read the schedule over the chosen range.
    fn fill(
        &mut self,
        config: &Config,
        overrides: &BTreeMap<String, Override>,
        now: DateTime<Utc>,
    ) {
        self.forecast = None;
        let window = self.active_range().window(now);
        let failed = self.list(config, overrides, now, window);
        self.errors = failed.into_iter().map(|(_, error)| error).collect();
        self.match_buckets(None);
    }

    /// List the occurrences after `now`: through the last instant of
    /// `window` in its buckets, or the next [`LIMIT`] without one. Returns
    /// each task whose schedule could not be read to the end, with why: the
    /// rows of such a task are only those found before the search gave up.
    fn list<'a>(
        &mut self,
        config: &'a Config,
        overrides: &BTreeMap<String, Override>,
        now: DateTime<Utc>,
        window: Option<(DateTime<Utc>, Buckets)>,
    ) -> Vec<(&'a str, String)> {
        let (until, buckets) = window.unzip();
        self.buckets = buckets.unwrap_or_default();
        self.slots = config.settings.max_concurrent;
        let limit = if until.is_some() { usize::MAX } else { LIMIT };
        let mut failed = Vec::new();
        let mut found = BTreeMap::new();
        for task in config.tasks.values().filter(|task| task.enabled) {
            // Keep the earliest `limit` slots across all tasks. Once this
            // task reaches the cutoff or leaves the range, none of its later
            // dates can enter.
            let insert = |at: DateTime<Utc>, rescheduled: bool| {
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
            if let Err(error) = scan_task(task, overrides.get(&task.id), now, insert) {
                failed.push((task.id.as_str(), format!("{error:#}")));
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
                    advisor: if task.advisor_enabled == Some(false) {
                        "Off".into()
                    } else {
                        model_label(task.advisor_model.as_deref(), None)
                    },
                    origin: replacement.map_or(Origin::Regular, |value| {
                        Origin::of(value.source_run.as_deref(), value.usage_deferred)
                    }),
                    reason: replacement
                        .and_then(|value| value.reason.clone())
                        .unwrap_or_default(),
                    bucket: self.buckets.index(at, &Local),
                    estimate: self.estimates.get(id),
                }
            })
            .collect();
        failed
    }

    /// Rows the search and the schedule filter keep, in every time bucket.
    fn matching(&self, f: &Filters) -> impl Iterator<Item = &Occurrence> {
        self.rows.iter().filter(move |row| row.matches(f))
    }

    /// Reconcile navigation after the dashboard changes the Schedule filters
    /// or reloads the occurrence list.
    pub(super) fn sync_filters(&mut self, f: &Filters) {
        if !self.showing_polls() {
            self.match_buckets(Some(f));
        }
    }

    fn match_buckets(&mut self, f: Option<&Filters>) {
        self.matching_buckets.resize(self.buckets.list.len(), false);
        self.matching_buckets.fill(false);
        if !self.matching_buckets.is_empty() {
            for row in &self.rows {
                if !self.matching_buckets[row.bucket] && f.is_none_or(|f| row.matches(f)) {
                    self.matching_buckets[row.bucket] = true;
                }
            }
        }
        if self
            .buckets
            .position(&self.bucket)
            .is_none_or(|index| !self.matching_buckets[index])
        {
            self.bucket.clear();
        }
    }

    /// The listed rows: those that also lie in the chosen time bucket, up to
    /// [`LISTED`]. The two forecast views have no occurrence selection.
    pub fn visible(&self, f: &Filters) -> impl Iterator<Item = &Occurrence> {
        let chosen = self.buckets.position(&self.bucket);
        self.matching(f)
            .filter(move |row| chosen.is_none_or(|bucket| row.bucket == bucket))
            .take(if self.mode == Mode::Schedule {
                LISTED
            } else {
                0
            })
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

    /// What the load of the listed rows and of `checks`, the pending checks
    /// of the window, rests on: for each task the sample behind its
    /// estimate, or what the task lacks to have one, the same for its
    /// checks under `follow_ups`, and the limited resources its runs hold.
    /// `history` is how the reading of those samples went.
    fn basis(&self, history: Result<()>, config: &Config, checks: &[Check<'_>]) -> Value {
        let mut basis = json!({
            "sample_limit": SAMPLE,
            "history_days": WINDOW_DAYS,
            "max_concurrent": self.slots,
            "max_preflight_concurrent": config.settings.max_preflight_concurrent,
        });
        let unreadable = history.is_err();
        if let Err(error) = history {
            basis["error"] = format!("{error:#}").into();
        }
        // The occurrences of each task, then the checks that wait for it.
        let mut counts = BTreeMap::<&str, [usize; 2]>::new();
        for row in &self.rows {
            counts.entry(row.task.as_str()).or_default()[0] += 1;
        }
        for check in checks {
            counts
                .entry(check.pending.check.task_id.as_str())
                .or_default()[1] += 1;
        }
        basis["tasks"] = counts
            .into_iter()
            .map(|(task, [count, checks])| {
                let estimates = &self.estimates;
                let mut entry = sampled(
                    count,
                    estimates.sample(task),
                    estimates.get(task),
                    unreadable,
                );
                if checks > 0 {
                    entry["follow_ups"] = sampled(
                        checks,
                        estimates.check_sample(task),
                        estimates.check(task),
                        unreadable,
                    );
                }
                let held = config.tasks.get(task).map(|task| &task.resources);
                if let Some(held) = held.filter(|held| !held.is_empty()) {
                    entry["resources"] = json!(held);
                }
                (task, entry)
            })
            .collect();
        basis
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

    fn stats(&self, total: &Tally, tallies: &[Tally], now: DateTime<Utc>) -> ui::Row<()> {
        let counted = self.buckets.list.is_empty();
        let scheduled = StatItem::new(
            if counted { "Upcoming" } else { "Scheduled" },
            total.count.to_string(),
        )
        .sub(format!("All · {} · Local time", self.range.label()));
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
        let mut rescheduled = StatItem::new(RESCHEDULED, changed.to_string())
            .title("All rescheduled occurrences in this range")
            .tone(if changed > 0 {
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
            StatItem::new(layout::NEXT_RUN, calendar_time(row.at, now))
                .sub(relative(row.at, now))
                .title(local_time(row.at))
        } else {
            StatItem::new(layout::NEXT_RUN, EMPTY)
        };
        layout::summary([
            (
                scheduled,
                if total.count > 0 {
                    "summary-schedule-all"
                } else {
                    ""
                },
            ),
            (load, ""),
            (
                rescheduled,
                if changed > 0 {
                    "summary-schedule-rescheduled"
                } else {
                    ""
                },
            ),
            (last, ""),
        ])
    }

    fn range_toolbar(&self) -> ui::Row<()> {
        let choices = Range::ALL
            .into_iter()
            .filter(|&range| self.searchable() || range != Range::Next)
            .map(|range| (range.id(), range.label()));
        let range =
            layout::segments("range", self.active_range().id(), choices).aria("Schedule range");
        layout::toolbar()
            .key("timeline")
            .child(ui::text("Range").tone(Tone::Muted))
            .child(range)
    }

    fn bucket_card(&self, tallies: &[Tally], f: &Filters) -> ui::Card<()> {
        layout::card("Time buckets", ui::Icon::Chart)
            .key("time-buckets")
            .meta("Matching runs across all buckets")
            .child(
                layout::toolbar()
                    .child(ui::text("Compare by").tone(Tone::Muted))
                    .child(
                        layout::segments(
                            "metric",
                            self.metric.id(),
                            [(Metric::Count.id(), "Count"), (Metric::Load.id(), "Estimated load")],
                        )
                        .aria("Compare time buckets by"),
                    ),
            )
            .child(f.table(self.bucket_table(tallies)))
            .child(ui::text(
                "Estimated load counts work when it is due. Capacity shows when slots are occupied.",
            ).tone(Tone::Muted))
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
                Column::new("use", "Due vs. slots")
                    .priority(3.)
                    .align(TextAlign::End)
                    .mono(true),
            )
            .col(Column::new("changed", "Rescheduled").priority(1.))
            .rows(rows)
    }

    pub fn view(
        &self,
        page: ui::Col<()>,
        f: &Filters,
        now: DateTime<Utc>,
        cols: u32,
    ) -> ui::Col<()> {
        let mut modes = layout::modes(
            "schedule-modes",
            "Schedule views",
            self.mode.id(),
            self.modes().map(|mode| (mode.id(), mode.label())),
        );
        if let Some(calendar) = self.calendar() {
            modes = modes
                .child(ui::spacer().grow(1.))
                .child(calendar.toolbar(cols));
        }
        let mut page = page.child(modes);
        if !self.searchable() {
            page = page.child(self.range_toolbar());
        }
        if !self.errors.is_empty() {
            let mut issues = layout::card("Schedule data issues", ui::Icon::Warn).key("issues");
            for error in &self.errors {
                issues = issues.child(ui::text(error.as_str()).tone(Tone::Error));
            }
            page = page.child(issues);
        }
        match (self.mode, &self.forecast) {
            (Mode::Schedule, _) => self.schedule_view(page, f, now),
            (Mode::Polls, _) => self.poll_view(page, f, now),
            (Mode::Calendar, _) => self.calendar().unwrap().view(page, cols, now),
            (Mode::Capacity, Some(forecast)) => forecast.capacity(self, page, f),
            (Mode::Waits, Some(forecast)) => forecast.waits(self, page, f),
            (mode, None) => page.child(layout::empty(
                &format!("{} forecast unavailable", mode.label()),
                ui::Icon::Warn,
                "Use Refresh to try loading the forecast again.",
            )),
        }
    }

    fn window_cell(&self, row: TableRow, task: &str) -> TableRow {
        match self.windows.get(task) {
            Some(text) => row.cell("windows", TextCell::new(text.as_str()).title(text.as_str())),
            None => row,
        }
    }

    fn window_column(&self, table: ui::Table<()>) -> ui::Table<()> {
        if self.windows.is_empty() {
            table
        } else {
            table.col(
                Column::new("windows", "Execution windows")
                    .priority(3.4)
                    .truncate(ui::Truncate::End),
            )
        }
    }

    fn poll_view(&self, page: ui::Col<()>, f: &Filters, now: DateTime<Utc>) -> ui::Col<()> {
        let rows = self
            .visible_polls(f)
            .map(|plan| {
                let row = TableRow::new(&plan.task)
                    .menu("Open details")
                    .cell("task", plan.task.as_str())
                    .cell("interval", format_duration(plan.interval));
                Poll::cells(
                    self.window_cell(row, &plan.task),
                    plan.state.as_ref(),
                    closed_windows(plan.windows.as_ref(), plan.tz, now),
                    now,
                    f.narrow,
                )
            })
            .collect::<Vec<_>>();
        let shown = rows.len();
        let total = self.polls.len();
        let page = f.toolbar(
            page.child(
                ui::text("Next checks only · No runs or costs forecast for polls")
                    .tone(Tone::Muted),
            ),
            "Search polling tasks",
            shown,
            total,
            None,
            Vec::new(),
        );
        let table = ui::table()
            .key("upcoming")
            .selectable(true)
            .selected(&f.selected)
            .col(
                Column::new("task", "Task")
                    .priority(5.)
                    .grow(1.)
                    .truncate(ui::Truncate::End),
            )
            .col(Column::new("next_poll", "Next poll").priority(4.))
            .col(Column::new("poll_health", "Poll health").priority(3.5))
            .col(Column::new("interval", "Poll interval").priority(2.))
            .col(Column::new("last_poll", "Last poll").priority(1.))
            .col(Column::new("poll_result", "Last poll result").priority(3.));
        let table = self.window_column(table).rows(rows);
        layout::results(
            page,
            f.table(table),
            shown,
            total,
            "No enabled polling tasks",
            "No matching polling tasks",
            ui::Icon::Clock,
        )
    }

    fn schedule_view(&self, page: ui::Col<()>, f: &Filters, now: DateTime<Utc>) -> ui::Col<()> {
        let (total, all) = self.tally(self.rows.iter());
        let summary = self.stats(&total, &all, now);
        // The buckets count what the search and the schedule filter keep, so
        // each bar says what choosing its bucket lists.
        let (matched, kept) = if f.status.is_empty() && f.text().trim().is_empty() {
            (total, all)
        } else {
            self.tally(self.matching(f))
        };
        let bucketed = self.bucketed();
        let chosen = self.buckets.position(&self.bucket);
        let listed = chosen.map_or(matched.count, |bucket| kept[bucket].count);
        let mut filters = self.range_toolbar().child(
            ui::select()
                .key("status")
                .label("Schedule")
                .aria("Schedule type")
                .value(&f.status)
                .options(
                    [
                        SelectOption::new("", "All"),
                        SelectOption::new(RESCHEDULED, RESCHEDULED),
                    ]
                    .into_iter()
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
                ui::select()
                    .key("bucket")
                    .label("Time bucket")
                    .aria("Schedule time bucket")
                    .value(&self.bucket)
                    .options(
                        std::iter::once(SelectOption::new("", "All"))
                            .chain(self.buckets.list.iter().zip(&kept).map(|(bucket, tally)| {
                                SelectOption::new(&bucket.id, &bucket.label)
                                    .detail(tally.count.to_string())
                                    .disabled(tally.count == 0)
                            }))
                            .collect::<Vec<_>>(),
                    ),
            );
        }
        let mut chips = Vec::new();
        if !f.status.is_empty() {
            chips.push(layout::chip("clear-status", &f.status));
        }
        if let Some(index) = chosen {
            chips.push(self.bucket_chip(index));
        }
        let page = f.toolbar(
            page.child(summary),
            "Search tasks and models",
            listed.min(LISTED),
            self.rows.len(),
            Some(filters),
            chips,
        );
        let page = self.occurrences(page, f, now, listed);
        page.children((bucketed && matched.count > 0).then(|| self.bucket_card(&kept, f)))
    }

    fn occurrences(
        &self,
        mut page: ui::Col<()>,
        f: &Filters,
        now: DateTime<Utc>,
        listed: usize,
    ) -> ui::Col<()> {
        if listed == 0 {
            let empty = if !self.rows.is_empty() {
                layout::no_matches("No matching scheduled runs")
            } else if self.bucketed() {
                layout::empty(
                    &format!("No runs in the {}", self.range.label().to_lowercase()),
                    ui::Icon::Clock,
                    "Switch ranges to look for runs farther ahead.",
                )
            } else {
                layout::empty(
                    "No upcoming runs",
                    ui::Icon::Clock,
                    "Check that your tasks are enabled and have future runs.",
                )
            };
            return page.child(empty.frame(true));
        }
        let rows: Vec<_> = self
            .visible(f)
            .map(|row| self.window_cell(row.table_row(now), &row.task))
            .collect();
        let shown = rows.len();
        page = page.child(
            f.table(
                self.window_column(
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
                        .col(Column::new("advisor", "Advisor · effort").priority(1.)),
                )
                .rows(rows),
            ),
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
        page
    }

    fn set_mode(&mut self, mode: Mode) -> Effect {
        if self.mode == mode || (mode == Mode::Calendar && !self.calendar_available()) {
            return Effect::None;
        }
        if matches!(mode, Mode::Calendar | Mode::Polls)
            || matches!(self.mode, Mode::Calendar | Mode::Polls)
        {
            self.mode = mode;
            return Effect::Reload;
        }
        let previous_range = self.active_range();
        let was_schedule = self.searchable();
        self.mode = mode;
        if self.active_range() != previous_range
            || (was_schedule && !self.searchable() && self.forecast.is_none())
        {
            Effect::Reload
        } else {
            Effect::Redraw
        }
    }

    fn bucket_enabled(&self, index: usize) -> bool {
        if self.searchable() {
            self.matching_buckets[index]
        } else {
            self.forecast
                .as_ref()
                .is_some_and(|forecast| forecast.selectable(index))
        }
    }

    /// An empty id selects all buckets.
    fn choose(&mut self, id: &str) -> Effect {
        if !id.is_empty()
            && self
                .buckets
                .position(id)
                .is_none_or(|index| !self.bucket_enabled(index))
        {
            return Effect::None;
        }
        if self.searchable() {
            id.clone_into(&mut self.bucket);
        } else {
            id.clone_into(&mut self.forecast_bucket);
        }
        Effect::Redraw
    }

    /// Step through the same buckets the current view offers with the pointer.
    fn step(&mut self, forward: bool) -> Effect {
        let schedule = self.searchable();
        let current = self.buckets.position(if schedule {
            &self.bucket
        } else {
            &self.forecast_bucket
        });
        let target = if forward {
            let from = current.map_or(0, |at| at + 1);
            let Some(next) = (from..self.buckets.list.len()).find(|&at| self.bucket_enabled(at))
            else {
                return Effect::None;
            };
            Some(next)
        } else {
            let Some(current) = current else {
                return Effect::None;
            };
            (0..current).rev().find(|&at| self.bucket_enabled(at))
        };
        let bucket = if schedule {
            &mut self.bucket
        } else {
            &mut self.forecast_bucket
        };
        if let Some(at) = target {
            self.buckets.list[at].id.clone_into(bucket);
        } else {
            bucket.clear();
        }
        Effect::Redraw
    }

    /// Take a pointer event of the timeline's own controls. The dashboard
    /// handles the occurrence list and the links to runs and tasks.
    pub fn event(&mut self, event: &Event) -> Effect {
        if let Event::Select(select) = event
            && select.id.rsplit('.').next() == Some("schedule-modes")
        {
            return Mode::ALL
                .into_iter()
                .find(|mode| mode.id() == select.item)
                .map_or(Effect::None, |mode| self.set_mode(mode));
        }
        if let Some(calendar) = self.calendar_mut() {
            return calendar.event(event);
        }
        if self.showing_polls() {
            return Effect::None;
        }
        match event {
            Event::Select(select) => match select.id.rsplit('.').next() {
                Some("range") => match Range::ALL
                    .into_iter()
                    .find(|range| range.id() == select.item)
                {
                    Some(range)
                        if range != self.active_range()
                            && (self.searchable() || range != Range::Next) =>
                    {
                        self.range = range;
                        Effect::Reload
                    }
                    _ => Effect::None,
                },
                Some("metric") if self.searchable() && !self.buckets.list.is_empty() => {
                    self.metric = match select.item.as_str() {
                        "load" => Metric::Load,
                        "count" => Metric::Count,
                        _ => return Effect::None,
                    };
                    Effect::Redraw
                }
                Some("buckets") if self.searchable() && select.item == self.bucket => {
                    self.choose("")
                }
                Some("buckets") if self.searchable() => self.choose(&select.item),
                _ => Effect::None,
            },
            Event::Change(change) => {
                let key = if self.searchable() {
                    "bucket"
                } else {
                    "forecast-bucket"
                };
                match (change.id.rsplit('.').next(), change.value.as_str()) {
                    (Some(node), Some(id)) if node == key => self.choose(id),
                    _ => Effect::None,
                }
            }
            _ => Effect::None,
        }
    }

    /// Switch view or range, change the Schedule metric, or step in time.
    pub fn key(&mut self, key: &Key) -> Effect {
        if key.is("v") {
            let next = self
                .modes()
                .skip_while(|mode| *mode != self.mode)
                .nth(1)
                .unwrap_or_default();
            return self.set_mode(next);
        }
        if let Some(calendar) = self.calendar_mut() {
            return calendar.key(key);
        }
        if self.showing_polls() {
            return Effect::None;
        }
        if key.is("t") {
            self.range = match self.active_range() {
                Range::Next => Range::Day,
                Range::Day => Range::Week,
                Range::Week if self.searchable() => Range::Next,
                Range::Week => Range::Day,
            };
            return Effect::Reload;
        }
        if self.buckets.list.is_empty() {
            return Effect::None;
        }
        if key.is("m") && self.searchable() {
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

/// What `count` runs of a task rest on: the `sample` behind their
/// `estimate`, or what the task lacks to have one.
fn sampled(
    count: usize,
    sample: LaunchHistory,
    estimate: Option<Estimate>,
    unreadable: bool,
) -> Value {
    let mut entry = json!({
        "count": count,
        "sampled": sample.occurrences,
        "launched": sample.launched,
        "finished": sample.timed,
        "launch_rate": estimate.map(|estimate| estimate.rate),
        // A task that never started omp has no run to average.
        "run_secs": estimate
            .filter(|estimate| estimate.launched > 0)
            .map(|estimate| estimate.run_secs),
        "expected_secs": estimate.map(|estimate| count as f64 * estimate.load_secs()),
        "expected_preparation_secs": estimate.map(|e| count as f64 * e.preparation_secs),
    });
    if let Some(e) = estimate.filter(|e| e.preparation_secs > 0.0) {
        entry["expected_probe_secs"] = (count as f64 * e.probe.load()).into();
        entry["expected_worktree_secs"] = (count as f64 * e.worktree_secs).into();
        entry["expected_stopped_secs"] = (count as f64 * e.stopped.load()).into();
    }
    if estimate.is_none() {
        entry["missing"] = missing(sample, unreadable).into();
    }
    entry
}

/// Why `reveil schedule` or `reveil simulate` cannot do what its arguments
/// ask.
fn invalid(message: String) -> eyre::Report {
    CommandError::new(ErrorCode::InvalidArguments, message).into()
}

/// How far ahead `--next` looks. A window outside the bounds is refused,
/// not clamped: the caller would take the cut list for the one it asked for.
pub(in crate::cli) fn ahead(next: &str) -> Result<TimeDelta> {
    humantime::parse_duration(next.trim())
        .ok()
        .and_then(|ahead| TimeDelta::from_std(ahead).ok())
        .filter(|ahead| (TimeDelta::seconds(1)..=MAX_AHEAD).contains(ahead))
        .ok_or_else(|| {
            invalid(format!(
                "--next must be a duration from 1s to {}d, such as 24h or 7d, not '{next}'",
                MAX_AHEAD.num_days()
            ))
        })
}

/// `at` on the local clock, with the offset that keeps it an instant.
fn local(at: DateTime<Utc>) -> String {
    at.with_timezone(&Local)
        .to_rfc3339_opts(SecondsFormat::Secs, false)
}

/// `reveil schedule` as data: occurrences of enabled tasks strictly after now
/// through `next` ahead, each with who set its time. With `group_by`
/// (`hour` or `day`) they are counted in every local clock hour or calendar
/// day of that window instead. `estimate_load` adds what each task's recent
/// runs say its occurrences will cost, and which tasks have no such runs;
/// the pending checks of the window, apart from the occurrences; and a
/// `forecast` that holds all of it, with the runs in flight, against the
/// execution slots and the limited resources.
/// It reads the config and the store: no daemon is asked, and none is needed.
pub(in crate::cli) fn schedule_json(
    paths: &Paths,
    next: &str,
    group_by: Option<&str>,
    estimate_load: bool,
) -> Result<Value> {
    let ahead = ahead(next)?;
    let (config, overrides) = task_data(paths)?;
    let now = Utc::now();
    timeline(
        paths,
        &config,
        &overrides,
        now,
        now + ahead,
        group_by,
        estimate_load,
    )
}

/// The timeline after `now` through `until` as data. Unlike the dashboard's
/// list it holds every occurrence of the window, and a task whose schedule
/// cannot be read to the end is left out whole and named in `errors`: no
/// part of a schedule passes for all of it.
fn timeline(
    paths: &Paths,
    config: &Config,
    overrides: &BTreeMap<String, Override>,
    now: DateTime<Utc>,
    until: DateTime<Utc>,
    group_by: Option<&str>,
    estimate_load: bool,
) -> Result<Value> {
    let buckets = match group_by {
        None => Buckets::default(),
        Some("hour") => Buckets::hourly(now, until, &Local),
        Some("day") => Buckets::daily(now, until, &Local),
        Some(other) => {
            return Err(invalid(format!(
                "--group-by must be hour or day, not '{other}'"
            )));
        }
    };
    let mut upcoming = Upcoming::default();
    // Unreadable run history costs the estimates, not the schedule.
    let history = estimate_load.then(|| {
        let enabled = config.tasks.values().filter(|task| task.enabled);
        upcoming
            .estimates
            .refresh(paths, enabled.map(|task| task.id.as_str()), now)
    });
    let failed = upcoming.list(config, overrides, now, Some((until, buckets)));
    if !failed.is_empty() {
        upcoming
            .rows
            .retain(|row| failed.iter().all(|(task, _)| *task != row.task));
    }
    let (total, tallies) = upcoming.tally(upcoming.rows.iter());
    // The load is asked for together with what it meets.
    let scenario = estimate_load.then(|| Scenario::new(&upcoming, config, overrides, now, until));
    let mut value = json!({"now": now, "until": until});
    value["total"] = total.json(json!({}), estimate_load);
    value["errors"] = failed
        .iter()
        .map(|(task, error)| json!({"task": task, "error": error}))
        .collect();
    if let (Some(history), Some(scenario)) = (history, &scenario) {
        value["load"] = upcoming.basis(history, config, &scenario.checks);
        value["follow_ups"] = scenario.follow_ups();
        value["forecast"] = scenario.json();
    }
    let Some(unit) = group_by else {
        value["occurrences"] = upcoming
            .rows
            .iter()
            .map(|row| row.json(overrides))
            .collect();
        return Ok(value);
    };
    value["group_by"] = unit.into();
    value["buckets"] = upcoming
        .buckets
        .list
        .iter()
        .zip(&tallies)
        .enumerate()
        .map(|(index, (bucket, tally))| {
            let start = match upcoming.buckets.hour(index) {
                Some(start) => json!({"start": start, "local": local(start)}),
                None => json!({"local_date": bucket.id}),
            };
            let mut entry = tally.json(start, estimate_load);
            if estimate_load {
                // No run takes no slot. Runs without an estimate take a
                // share nobody knows.
                let share = if tally.count == 0 {
                    Some(0.0)
                } else {
                    upcoming.slot_use(tally)
                };
                entry["slot_use"] = share.into();
            }
            if let Some(scenario) = &scenario {
                // `slot_use` weighs the runs due in the bucket as if they
                // ended in it; the forecast follows them into the buckets
                // they wait or go on in.
                let due = |check: &&Check<'_>| check.bucket == index;
                entry["follow_ups"] = scenario.checks.iter().filter(due).count().into();
                entry["forecast"] = scenario.bucket(index, upcoming.buckets.secs());
            }
            entry
        })
        .collect();
    Ok(value)
}

/// `reveil simulate` as data: the window after now through `next` ahead
/// under the current configuration and under the one at `against`, a main
/// config file that is loaded with the task files and snippets beside it.
/// `before` and `after` name the two files; the other keys are those of
/// [`scenario::compare`]. Both sides are read at the same instant and
/// weighed by the same run history, so they differ only by what the
/// configurations do. Like `reveil schedule` it asks no daemon.
pub(crate) fn simulate(
    paths: &Paths,
    against: &std::path::Path,
    next: &str,
) -> eyre::Result<serde_json::Value> {
    let ahead = ahead(next)?;
    let against = crate::paths::absolute(against)?;
    if !against.is_file() {
        return Err(invalid(format!(
            "--against {} is not a config file",
            against.display()
        )));
    }
    let current = crate::cli::task_config(paths)?;
    let candidate = crate::config::load(&against)
        .wrap_err_with(|| format!("invalid config {}", against.display()))
        .map_err(crate::cli::config_error)?;
    let saved = crate::cli::saved_overrides(&crate::cli::task_store(paths));
    let now = Utc::now();
    let mut value = scenario::compare(paths, [&current, &candidate], &saved, now, now + ahead);
    value["before"] = paths.config.display().to_string().into();
    value["after"] = against.display().to_string().into();
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{FOLLOW_UP_LIFETIME, FollowUp, NativeSession, RunStatus};
    use crate::store::timeline::testing::{launched, run};
    use crate::store::{RunEvent, Store};
    use std::path::Path;
    use tern_sdk::{
        View,
        wire::{Change, Select},
    };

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

    /// Enabled UTC tasks given as `(id, dtstart, rrule, further settings)`,
    /// on two slots and one `browser`.
    fn limited(tasks: &[(&str, &str, &str, &str)]) -> Config {
        let mut text = String::from(
            "[settings]\nmax_concurrent = 2\n[settings.resource_limits]\nbrowser = 1\n\
             [defaults]\nrepo = \"/tmp\"\nbase_branch = \"main\"\ntimezone = \"UTC\"\n",
        );
        for (id, dtstart, rrule, further) in tasks {
            text.push_str(&format!(
                "[tasks.{id}]\nenabled = true\nprompt = \"Check\"\n\
                 dtstart = \"{dtstart}\"\nrrule = \"{rrule}\"\n{further}"
            ));
        }
        crate::config::parse(&text).unwrap()
    }

    /// The conversation of a run whose one reply cost `dollars`, saved in
    /// `dir`.
    fn transcript(dir: &Path, name: &str, dollars: f64) -> NativeSession {
        let path = dir.join(format!("{name}.jsonl"));
        let reply = json!({
            "type": "message",
            "message": {
                "role": "assistant",
                "provider": "anthropic",
                "model": "main",
                "usage": {"input": 100, "output": 0, "cost": {"total": dollars}},
            },
        });
        std::fs::write(&path, format!("{reply}\n")).unwrap();
        NativeSession {
            source: "reveil:omp".into(),
            agent: "omp".into(),
            kind: "path".into(),
            value: path.to_string_lossy().into_owned(),
        }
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
            usage_deferred: false,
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
        View::new()
            .main(schedule.view(ui::col(), f, now, 200))
            .plain(200)
    }

    #[test]
    fn polls_are_not_occurrences_or_forecast_load() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let now = at("2026-12-01T00:00:00Z");
        let config = crate::config::parse(
            r#"
            [defaults]
            repo = "/tmp"
            base_branch = "main"
            timezone = "UTC"
            [tasks.only]
            enabled = true
            prompt = "Work"
            probe = ["check"]
            poll_interval = "1m"
            [tasks.both]
            enabled = true
            prompt = "Work"
            probe = ["check"]
            poll_interval = "5m"
            poll_windows = [{start="00:00",end="18:00"}]
            loop_limit = 3
            loop_windows = [{start="01:00",end="12:00"}]
            dtstart = "2026-12-01T01:00:00"
            rrule = "FREQ=DAILY;COUNT=1"
        "#,
        )
        .unwrap();
        let changes = BTreeMap::new();
        let data = timeline(
            &paths,
            &config,
            &changes,
            now,
            now + TimeDelta::days(1),
            None,
            true,
        )
        .unwrap();
        assert_eq!(data["total"]["count"], 1);
        assert_eq!(data["occurrences"][0]["task"], "both");
        assert!(data["load"]["tasks"].get("only").is_none());
        assert_eq!(data["errors"], json!([]));
        let mut schedule = Upcoming::default();
        schedule.reload(&paths, &config, &changes, now);
        assert_eq!(
            schedule.event(&select("schedule-modes", "polls")),
            Effect::Reload
        );
        schedule.reload(&paths, &config, &changes, now);
        schedule.update_polls(
            &config,
            &json!({"polling": {
                "both": {"next_check_at":"2026-12-01T00:05:00Z"},
                "only": {"next_check_at":"2026-12-01T00:01:00Z"}
            }}),
        );
        let all = Filters::default();
        assert_eq!(
            schedule.poll_ids(&all).collect::<Vec<_>>(),
            ["only", "both"]
        );
        assert_eq!(
            schedule.poll_ids(&search("both")).collect::<Vec<_>>(),
            ["both"]
        );
        assert!(schedule.visible(&all).next().is_none());
        assert_eq!(schedule.key(&Key::named("t")), Effect::None);
        let text = plain(&schedule, &all, now);
        assert!(text.contains("Next poll"));
        assert!(
            text.contains("Poll: 00:00-18:00") && text.contains("Loop: 01:00-12:00"),
            "{text}"
        );
    }

    #[test]
    fn calendar_keeps_replacements_and_reaches_occurrences_past_the_list_cutoff() {
        use chrono::TimeZone;
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let now = Local
            .with_ymd_and_hms(2026, 12, 7, 0, 0, 0)
            .unwrap()
            .to_utc();
        let config = config(&[
            ("minute", "2026-12-01T00:00:00", "FREQ=MINUTELY"),
            ("moved", "2026-12-01T00:00:00", "FREQ=HOURLY"),
        ]);
        let due = now + TimeDelta::hours(6);
        let changes = BTreeMap::from([replacement(&config, "moved", due, None, Some("review"))]);
        let mut schedule = Upcoming::default();
        assert_eq!(
            schedule.event(&select("schedule-modes", "calendar")),
            Effect::None
        );
        schedule.enable_calendar();
        assert_eq!(schedule.key(&Key::named("v")), Effect::Reload);
        schedule.reload(&paths, &config, &changes, now);
        assert!(schedule.errors.is_empty(), "{:?}", schedule.errors);
        let calendar = schedule.calendar_mut().unwrap();
        calendar.filters = search("minute");
        calendar.move_by(0);
        calendar.move_by(320);
        let id = calendar.filters.selected.clone();
        assert_eq!(
            calendar.task_row(&id),
            Some(("minute", Some(now + TimeDelta::minutes(321))))
        );
        let anchor = calendar.anchor(160);
        assert_ne!(anchor, calendar.anchor(80));
        schedule.reload(&paths, &config, &changes, now + TimeDelta::minutes(1));
        let calendar = schedule.calendar_mut().unwrap();
        calendar.move_by(0);
        assert_eq!(calendar.filters.selected, id);
        assert_eq!(calendar.anchor(160), anchor);
        calendar.filters = search("moved");
        calendar.move_by(0);
        assert_eq!(
            calendar.task_row(&calendar.filters.selected),
            Some(("moved", Some(due)))
        );
        assert!(plain(&schedule, &Filters::default(), now).contains("Manual change"));
        assert_eq!(schedule.key(&Key::named("]")), Effect::Reload);
        schedule.reload(&paths, &config, &changes, now);
        let calendar = schedule.calendar_mut().unwrap();
        calendar.move_by(0);
        let next = calendar
            .task_row(&calendar.filters.selected)
            .unwrap()
            .1
            .unwrap();
        assert!(next >= now + TimeDelta::days(7));
        assert!(schedule.disable_calendar());
        schedule.reload(&paths, &config, &changes, now);
        assert_eq!(
            tasks(&schedule, &Filters::default()).first(),
            Some(&"minute")
        );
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
        assert_eq!(Origin::of(None, false), Origin::Manual);
        assert_eq!(Origin::of(None, true), Origin::Usage);
        assert_eq!(Origin::of(Some("r1"), false), Origin::Agent);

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
            {
                let (id, mut value) =
                    replacement(&config, "throttled", hours(2), None, Some(usage));
                value.usage_deferred = true;
                (id, value)
            },
            replacement(&config, "asked", hours(3), Some("r1"), None),
        ]);
        let schedule = Upcoming::new(&config, &overrides, now);

        let text = plain(&schedule, &Filters::default(), now);
        assert!(text.contains("Rescheduled: 3 (1 manual · 1 usage · 1 agent)"));
        let mut rescheduled = Filters::default();
        RESCHEDULED.clone_into(&mut rescheduled.status);
        assert_eq!(
            tasks(&schedule, &rescheduled),
            ["held", "throttled", "asked"]
        );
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
            // Neither an elapsed override nor one due exactly now is upcoming.
            replacement(&config, "overdue", now - TimeDelta::hours(2), None, None),
            replacement(&config, "daily", now, None, None),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let all = Filters::default();

        let mut schedule = Upcoming::new(&config, &overrides, now);
        assert_eq!(schedule.rows.len(), LIMIT);
        assert!(schedule.rows.iter().all(|row| row.at > now));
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

        // 24 hourly, the daily one, the edge, and the overdue task's RRULE.
        assert_eq!(schedule.rows.len(), 27);
        let (first, last) = (&schedule.rows[0], schedule.rows.last().unwrap());
        assert_eq!(
            (first.task.as_str(), first.origin),
            ("hourly", Origin::Regular)
        );
        assert!(schedule.rows.iter().any(|row| {
            row.task == "overdue"
                && row.at == now + TimeDelta::hours(12)
                && row.origin == Origin::Regular
        }));
        assert_eq!((last.task.as_str(), last.at), ("edge", until));
        assert_eq!(
            (first.bucket, last.bucket),
            (0, schedule.buckets.list.len() - 1)
        );

        let now_bucket = &schedule.buckets.list[0];
        let text = plain(&schedule, &all, now);
        assert!(text.contains("Scheduled: 27 (All · Next 24 hours · Local time)"));
        assert!(text.contains("Rescheduled: 0"));
        assert!(text.contains(&format!("Peak: {} (2 runs)", now_bucket.label)));
        assert!(text.contains("Range Next 20  [Next 24 hours]  Next 7 days"));
        assert!(text.contains("Compare by [Count]  Estimated load"));
        assert!(text.lines().any(|line| {
            line.trim_start().starts_with(now_bucket.label.as_str())
                && line.contains("[##########] 100%")
        }));
        assert!(text.contains("27 / 27"));

        let (now_id, end_id) = (
            now_bucket.id.clone(),
            schedule.buckets.list.last().unwrap().id.clone(),
        );
        assert_eq!(schedule.event(&select("buckets", &now_id)), Effect::Redraw);
        assert_eq!(tasks(&schedule, &all), ["hourly", "daily"]);
        assert!(plain(&schedule, &all, now).contains("2 / 27"));
        // Choosing the chosen row again lists every bucket.
        assert_eq!(schedule.event(&select("buckets", &now_id)), Effect::Redraw);
        assert_eq!(schedule.visible(&all).count(), 27);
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
        assert_eq!(schedule.visible(&all).count(), 27);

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
        assert!(text.contains("200 / 289"));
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
            text.lines().any(|line| {
                line.trim_start().starts_with(label) && cells.iter().all(|cell| line.contains(cell))
            })
        };

        // busy 24 × 15m and heavy 2h; idle, still and calm never start omp.
        let text = plain(&schedule, &all, now);
        assert!(text.contains("Scheduled: 52 (All · Next 24 hours · Local time)"));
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
        assert!(text.contains("Compare by Count  [Estimated load]"));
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
    fn searching_again_keeps_navigation_on_buckets_with_matching_runs() {
        let config = config(&[
            ("first", "2026-01-01T01:05:00", "FREQ=DAILY;COUNT=1"),
            ("second", "2026-01-01T03:05:00", "FREQ=DAILY;COUNT=1"),
        ]);
        let now = at("2026-01-01T00:00:00Z");
        let mut schedule = Upcoming {
            range: Range::Day,
            ..Default::default()
        };
        schedule.fill(&config, &BTreeMap::new(), now);
        let starting = schedule.buckets.list[schedule.rows[0].bucket].id.clone();
        let matching = schedule.buckets.list[schedule.rows[1].bucket].id.clone();

        assert_eq!(schedule.key(&Key::named("right")), Effect::Redraw);
        assert_eq!(schedule.bucket, starting);
        let filters = search("second");
        schedule.sync_filters(&filters);
        assert_eq!(tasks(&schedule, &filters), ["second"]);
        assert_eq!(schedule.event(&pick(&starting)), Effect::None);
        assert_eq!(schedule.key(&Key::named("right")), Effect::Redraw);
        assert_eq!(schedule.bucket, matching);
        assert_eq!(schedule.key(&Key::named("left")), Effect::Redraw);
        assert!(schedule.bucket.is_empty());

        let missing = search("not in the schedule");
        schedule.sync_filters(&missing);
        let text = plain(&schedule, &missing, now);
        assert!(text.contains("Scheduled: 2 (All · Next 24 hours · Local time)"));
        assert!(text.contains("No matching scheduled runs"));
    }

    #[test]
    fn capacity_selects_occupied_buckets_with_nothing_due() {
        let config = limited(&[(
            "browser-job",
            "2026-02-01T00:00:00",
            "FREQ=DAILY;COUNT=1",
            "resources = [\"browser\"]\n",
        )]);
        let now = at("2026-01-01T00:17:00Z");
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let mut store = Store::open(&paths.database).unwrap();
        let history = launched("history", "browser-job", now - TimeDelta::days(2), 3 * 3600);
        store.save(&history, "finished").unwrap();
        let mut active = launched("active", "browser-job", now - TimeDelta::minutes(10), 0);
        active.status = RunStatus::Working;
        active.finished_at = None;
        active.released = false;
        store.save(&active, "working").unwrap();

        let overrides = BTreeMap::new();
        let all = Filters::default();
        let mut schedule = Upcoming::new(&config, &overrides, now);
        assert_eq!(tasks(&schedule, &all), ["browser-job"]);
        assert_eq!(schedule.key(&Key::named("v")), Effect::Reload);
        schedule.reload(&paths, &config, &overrides, now);
        assert!(schedule.rows.is_empty());
        assert_eq!(schedule.key(&Key::named("right")), Effect::Redraw);
        assert_eq!(schedule.forecast_bucket, schedule.buckets.list[0].id);
        let text = plain(&schedule, &all, now);
        // The summary covers the full day. The resource table covers the
        // selected bucket, where one job holds half the slots and all of browser.
        assert!(text.contains("Avg. slot occupancy: 6%"), "{text}");
        assert!(
            text.lines()
                .any(|line| line.contains("Execution slots") && line.contains("50%")),
            "{text}"
        );
        assert!(
            text.lines()
                .any(|line| line.contains("browser") && line.contains("100%")),
            "{text}"
        );

        schedule.clear_bucket();
        let whole_day = plain(&schedule, &all, now);
        assert!(
            whole_day
                .lines()
                .any(|line| line.contains("Execution slots") && line.contains("6%")),
            "{whole_day}"
        );
        assert_eq!(schedule.key(&Key::named("right")), Effect::Redraw);
        assert_eq!(schedule.key(&Key::named("right")), Effect::Redraw);
        assert_eq!(schedule.forecast_bucket, schedule.buckets.list[1].id);
        assert_eq!(
            schedule.event(&select("schedule-modes", "waits")),
            Effect::Redraw
        );
        assert!(!schedule.searchable());
        assert!(plain(&schedule, &all, now).contains("2h 50m estimated remaining"));

        // Refresh dispatch state even while the run's historic sample is cached.
        let later = now + TimeDelta::seconds(1);
        active.status = RunStatus::Success;
        active.finished_at = Some(later);
        active.released = true;
        store.save(&active, "finished").unwrap();
        schedule.reload(&paths, &config, &overrides, later);
        assert!(schedule.forecast_bucket.is_empty());
        assert_eq!(schedule.key(&Key::named("right")), Effect::None);
        assert!(plain(&schedule, &all, later).contains("No runs in flight"));

        assert_eq!(schedule.key(&Key::named("v")), Effect::Reload);
        schedule.reload(&paths, &config, &overrides, later);
        assert!(schedule.searchable());
        assert_eq!(tasks(&schedule, &all), ["browser-job"]);
    }

    #[test]
    fn waits_reports_checks_held_until_or_past_their_deadline() {
        let config = limited(&[(
            "job",
            "2026-02-01T00:00:00",
            "FREQ=DAILY;COUNT=1",
            "follow_up = true\n",
        )]);
        let now = at("2026-01-01T00:00:00Z");
        let held_until = now + TimeDelta::hours(3);
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let mut store = Store::open(&paths.database).unwrap();
        let source = launched("source", "job", now - TimeDelta::days(2), 60);
        store.save(&source, "finished").unwrap();
        let mut check = FollowUp {
            task_id: "job".into(),
            key: "too-late".into(),
            reason: "Check CI".into(),
            reference: None,
            due_at: now + TimeDelta::hours(1),
            expires_at: held_until,
            source_run: source.id,
            attempt: 1,
        };
        assert!(
            store
                .put_follow_up(&config.tasks["job"], &check, now)
                .unwrap()
        );
        check.key = "still-eligible".into();
        check.expires_at += TimeDelta::hours(1);
        assert!(
            store
                .put_follow_up(&config.tasks["job"], &check, now)
                .unwrap()
        );

        let overrides = BTreeMap::from([replacement(&config, "job", held_until, None, None)]);
        let mut schedule = Upcoming::new(&config, &overrides, now);
        assert_eq!(
            schedule.event(&select("schedule-modes", "waits")),
            Effect::Reload
        );
        schedule.reload(&paths, &config, &overrides, now);
        let text = plain(&schedule, &Filters::default(), now);
        assert!(
            text.contains("too-late") && text.contains("still-eligible"),
            "{text}"
        );
        assert!(
            text.contains("Excluded: not eligible before expiry"),
            "{text}"
        );
        assert!(
            text.contains("Manual hold until") && text.contains("Expires"),
            "{text}"
        );
        assert!(
            text.contains("Not estimated (missing history or duration): 1 follow-up"),
            "{text}"
        );

        // The CLI still returns only the check eligible for the projection.
        let cli = day_ahead(&paths, &config, &overrides, now, None, true);
        assert_eq!(cli["follow_ups"]["count"], 1);
        assert_eq!(cli["follow_ups"]["pending"][0]["key"], "still-eligible");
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

        assert_eq!(
            schedule.event(&select("list.schedule-modes", "capacity")),
            Effect::Reload
        );
        schedule.reload(&paths, &config, &BTreeMap::new(), now);
        let text = plain(&schedule, &Filters::default(), now);
        assert!(text.contains("Capacity forecast unavailable"), "{text}");
        assert!(!text.contains("No projected slot use"), "{text}");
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
        assert!(text.contains("Scheduled: 0 (All · Next 24 hours · Local time)"));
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

    #[test]
    fn saved_list_bucket_applies_on_reload_and_opens_next_without_it() {
        let config = config(&[
            ("early", "2026-01-01T00:10:00", "FREQ=DAILY"),
            ("late", "2026-01-01T02:10:00", "FREQ=DAILY"),
        ]);
        let now = at("2026-01-01T00:00:00Z");
        let overrides = BTreeMap::new();
        let mut schedule = Upcoming {
            range: Range::Day,
            metric: Metric::Load,
            ..Upcoming::default()
        };
        schedule.fill(&config, &overrides, now);
        let bucket = schedule.buckets.list[schedule.rows[0].bucket].id.clone();
        assert_eq!(schedule.choose(&bucket), Effect::Redraw);

        let mut restored = Upcoming::default();
        restored
            .apply_view_settings(&schedule.view_settings())
            .unwrap();
        restored.fill(&config, &overrides, now);
        assert_eq!(restored.mode_key(), "schedule");
        assert!(restored.has_bucket());
        assert_eq!(tasks(&restored, &Filters::default()), ["early"]);

        let invalid = json!({ "mode": "capacity", "range": "week", "bucket": false });
        assert!(restored.apply_view_settings(&invalid).is_err());
        assert_eq!(tasks(&restored, &Filters::default()), ["early"]);

        restored.open_next();
        restored.fill(&config, &overrides, now);
        assert!(!restored.has_bucket());
        assert_eq!(restored.range, Range::Next);
        assert_eq!(restored.metric, Metric::Load);
        assert!(tasks(&restored, &Filters::default()).contains(&"late"));
    }

    /// The preview of the 24 hours after `now`.
    fn day_ahead(
        paths: &Paths,
        config: &Config,
        overrides: &BTreeMap<String, Override>,
        now: DateTime<Utc>,
        group_by: Option<&str>,
        estimate_load: bool,
    ) -> Value {
        let until = now + TimeDelta::hours(24);
        timeline(
            paths,
            config,
            overrides,
            now,
            until,
            group_by,
            estimate_load,
        )
        .unwrap()
    }

    /// The hour of a grouped preview that holds the instant `text`.
    fn hour_of<'a>(value: &'a Value, text: &str) -> &'a Value {
        let instant = at(text);
        value["buckets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|hour| {
                let start = at(hour["start"].as_str().unwrap());
                start <= instant && instant < start + TimeDelta::hours(1)
            })
            .unwrap()
    }

    fn refused(error: &eyre::Report) -> bool {
        error
            .downcast_ref::<CommandError>()
            .is_some_and(|error| matches!(error.code, ErrorCode::InvalidArguments))
    }

    #[test]
    fn a_preview_refuses_a_window_or_a_grid_it_would_have_to_bend() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        // A window is refused before the config is read: there is none here.
        for next in ["", "soon", "24", "-1h", "0s", "999ms", "367d", "300000000y"] {
            let error = schedule_json(&paths, next, None, true).unwrap_err();
            assert!(refused(&error), "{next}: {error:#}");
        }
        // Both bounds are inside, and a window within them gets to the config.
        assert_eq!(ahead("1s").unwrap(), TimeDelta::seconds(1));
        assert_eq!(ahead(" 366d ").unwrap(), MAX_AHEAD);
        let missing = schedule_json(&paths, "24h", None, false).unwrap_err();
        assert!(!refused(&missing));

        let now = at("2026-01-01T00:00:00Z");
        let until = now + TimeDelta::hours(24);
        let (config, none) = (config(&[]), BTreeMap::new());
        let error = timeline(&paths, &config, &none, now, until, Some("week"), false).unwrap_err();
        assert!(refused(&error));
    }

    #[test]
    fn a_preview_lists_its_whole_window_and_who_set_each_time() {
        let usage = "usage: anthropic/5h 3% left < 10%";
        let config = config(&[
            ("often", "2026-01-01T00:00:00", "FREQ=MINUTELY;INTERVAL=5"),
            ("edge", "2026-01-02T00:00:00", "FREQ=DAILY;COUNT=1"),
            ("beyond", "2026-01-02T00:00:01", "FREQ=DAILY;COUNT=1"),
            ("moved", "2026-01-01T00:30:00", "FREQ=HOURLY"),
            ("overdue", "2026-01-01T12:00:00", "FREQ=DAILY"),
            ("throttled", "2026-01-01T08:00:00", "FREQ=DAILY"),
            ("asked", "2026-01-01T09:00:00", "FREQ=DAILY"),
        ]);
        let now = at("2026-01-01T00:00:00Z");
        let hours = |hours| now + TimeDelta::hours(hours);
        let overrides = BTreeMap::from([
            // Past the window: it hides the task's regular dates inside it.
            replacement(&config, "moved", hours(30), None, None),
            // At or before now: use the RRULE instead.
            replacement(
                &config,
                "overdue",
                hours(-2),
                None,
                Some("back from holiday"),
            ),
            replacement(&config, "edge", now, None, None),
            {
                let (id, mut value) =
                    replacement(&config, "throttled", hours(2), None, Some(usage));
                value.usage_deferred = true;
                (id, value)
            },
            replacement(&config, "asked", hours(3), Some("r1"), None),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let value = day_ahead(&paths(dir.path()), &config, &overrides, now, None, false);

        // More rows than the dashboard lists at once, and none is cut.
        let rows = value["occurrences"].as_array().unwrap();
        assert_eq!(rows.len(), 294);
        assert!(rows.len() > LISTED);
        assert_eq!(
            value["total"],
            json!({"count": 294, "regular": 292, "manual": 0, "usage": 1, "agent": 1})
        );
        assert_eq!(value["now"], "2026-01-01T00:00:00Z");
        assert_eq!(value["until"], "2026-01-02T00:00:00Z");
        assert_eq!(value["errors"], json!([]));
        for absent in ["group_by", "buckets", "load"] {
            assert_eq!(value.get(absent), None, "{absent}");
        }

        // The window's last instant is inside it, and the next second is not.
        let last: Vec<_> = rows
            .iter()
            .filter(|row| row["at"] == value["until"])
            .map(|row| row["task"].as_str().unwrap())
            .collect();
        assert_eq!(last, ["edge", "often"]);
        let kinds = |task: &str| {
            rows.iter()
                .filter(|row| row["task"] == task)
                .map(|row| row["kind"].as_str().unwrap())
                .collect::<Vec<_>>()
        };
        assert!(kinds("beyond").is_empty() && kinds("moved").is_empty());
        assert_eq!(kinds("overdue"), ["regular"]);
        assert_eq!(kinds("throttled"), ["usage", "regular"]);
        assert_eq!(kinds("asked"), ["agent", "regular"]);
        let first = |task: &str| rows.iter().find(|row| row["task"] == task).unwrap();
        assert_eq!(first("overdue")["at"], "2026-01-01T12:00:00Z");
        assert_eq!(first("throttled")["reason"], usage);
        assert_eq!(first("throttled").get("source_run"), None);
        // An agent's request names its run, and gave no reason here.
        assert_eq!(first("asked")["source_run"], "r1");
        assert_eq!(first("asked").get("reason"), None);
        for row in rows {
            // The local time is the same instant on this machine's clock.
            let local = DateTime::parse_from_rfc3339(row["local"].as_str().unwrap()).unwrap();
            assert!(local > now);
            assert_eq!(json!(local.with_timezone(&Utc)), row["at"]);
            if row["kind"] == "regular" {
                assert_eq!(row.as_object().unwrap().len(), 4);
            }
        }
    }

    #[test]
    fn a_grouped_preview_counts_every_hour_or_day_of_its_window() {
        let config = config(&[
            ("twice", "2026-01-01T03:05:00", "FREQ=HOURLY;INTERVAL=12"),
            ("overdue", "2026-01-01T03:10:00", "FREQ=DAILY"),
        ]);
        let now = at("2026-01-01T00:00:00Z");
        let overrides = BTreeMap::from([replacement(
            &config,
            "overdue",
            now - TimeDelta::hours(2),
            None,
            None,
        )]);
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let sum = |value: &Value| -> u64 {
            let buckets = value["buckets"].as_array().unwrap();
            buckets
                .iter()
                .map(|bucket| bucket["count"].as_u64().unwrap())
                .sum()
        };

        let hourly = day_ahead(&paths, &config, &overrides, now, Some("hour"), false);
        assert_eq!(hourly["group_by"], "hour");
        assert_eq!(hourly.get("occurrences"), None);
        assert_eq!(hourly["total"]["count"], 3);
        assert_eq!(sum(&hourly), 3);
        // Hours without a run stay: the grid shows where the window is free.
        let hours = hourly["buckets"].as_array().unwrap();
        assert_eq!(hours.len(), 25);
        assert_eq!(hours.iter().filter(|hour| hour["count"] == 0).count(), 23);
        let start = |hour: &Value| at(hour["start"].as_str().unwrap());
        assert!(start(&hours[0]) <= now && now < start(&hours[1]));
        assert!(
            hours
                .windows(2)
                .all(|pair| start(&pair[1]) - start(&pair[0]) == TimeDelta::hours(1))
        );
        for hour in hours {
            let local = DateTime::parse_from_rfc3339(hour["local"].as_str().unwrap()).unwrap();
            assert_eq!(local.with_timezone(&Utc), start(hour));
        }
        // The expired override does not add anything to the current hour.
        assert_eq!(
            hours[0],
            json!({
                "start": hours[0]["start"],
                "local": hours[0]["local"],
                "count": 0,
                "regular": 0,
                "manual": 0,
                "usage": 0,
                "agent": 0,
            })
        );
        assert_eq!(hour_of(&hourly, "2026-01-01T03:07:00Z")["count"], 2);
        assert_eq!(hour_of(&hourly, "2026-01-01T15:07:00Z")["regular"], 1);

        // A day is a date of the local calendar, not a span of instants.
        let daily = day_ahead(&paths, &config, &overrides, now, Some("day"), false);
        assert_eq!(daily["group_by"], "day");
        let days = daily["buckets"].as_array().unwrap();
        let date = |at: DateTime<Utc>| at.with_timezone(&Local).date_naive().to_string();
        let dates: Vec<_> = days
            .iter()
            .map(|day| day["local_date"].as_str().unwrap())
            .collect();
        assert_eq!(dates, [date(now), date(now + TimeDelta::hours(24))]);
        assert!(days.iter().all(|day| day.get("start").is_none()));
        assert!(days.iter().all(|day| day["manual"] == 0));
        assert_eq!(sum(&daily), 3);
    }

    #[test]
    fn a_probe_only_task_uses_a_slot_without_a_launch_or_named_resource() {
        let mut config = config(&[("scan", "2026-01-01T00:05:00", "FREQ=DAILY")]);
        config.settings.resource_limits.insert("device".into(), 1);
        let task = config.tasks.get_mut("scan").unwrap();
        task.resources.push("device".into());
        task.probe.push("exit 10".into());
        let now = at("2026-01-01T00:00:00Z");
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let mut store = Store::open(&paths.database).unwrap();
        let mut stopped = run(
            "scan1",
            "scan",
            now - TimeDelta::hours(3),
            RunStatus::Starting,
        );
        stopped.started_at = Some(stopped.created_at);
        store
            .save_event(&stopped, "probe", crate::store::RunEvent::ProbeStarted)
            .unwrap();
        stopped.status = RunStatus::NoChanges;
        stopped.finished_at = Some(stopped.created_at + TimeDelta::seconds(12));
        store.save(&stopped, "empty").unwrap();
        let value = day_ahead(&paths, &config, &BTreeMap::new(), now, None, true);
        assert_eq!(value["total"]["expected_launches"], 0.);
        assert_eq!(value["total"]["expected_secs"], 12.);
        assert_eq!(value["load"]["tasks"]["scan"]["expected_probe_secs"], 12.);
        assert_eq!(value["forecast"]["slots"]["busy_secs"], 0.);
        assert_eq!(value["forecast"]["preflight"]["busy_secs"], 12.);
        assert_eq!(value["forecast"]["resources"]["device"]["busy_secs"], 0.);

        config.settings.max_preflight_concurrent = 0;
        let inline = day_ahead(&paths, &config, &BTreeMap::new(), now, None, true);
        assert_eq!(inline["forecast"]["slots"]["busy_secs"], 12.);
        assert!(inline["forecast"].get("preflight").is_none());
    }

    #[test]
    fn a_load_estimate_says_what_it_rests_on_and_what_it_lacks() {
        let config = config(&[
            ("busy", "2026-01-01T00:05:00", "FREQ=HOURLY;INTERVAL=2"),
            ("idle", "2026-01-01T00:10:00", "FREQ=HOURLY;INTERVAL=2"),
            ("heavy", "2026-01-01T12:05:00", "FREQ=DAILY"),
            ("fresh", "2026-01-01T05:05:00", "FREQ=DAILY"),
            ("open", "2026-01-01T05:10:00", "FREQ=DAILY"),
        ]);
        let now = at("2026-01-01T00:00:00Z");
        let ago = |hours| now - TimeDelta::hours(hours);
        let none = BTreeMap::new();
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());

        // No store yet: nothing is known, and that is no error.
        let bare = day_ahead(&paths, &config, &none, now, None, true);
        assert_eq!(bare["occurrences"].as_array().unwrap().len(), 27);
        assert_eq!(bare["total"]["unestimated"], 27);
        assert_eq!(bare["total"]["expected_secs"], Value::Null);
        assert_eq!(bare["load"].get("error"), None);
        assert_eq!(bare["load"]["tasks"]["busy"]["missing"], "no_history");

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
        // Blocked on a human: omp started, and what it costs is not known yet.
        let mut blocked = launched("o1", "open", ago(30), 0);
        blocked.status = RunStatus::Attention;
        blocked.finished_at = None;
        store.save(&blocked, "attention").unwrap();
        drop(store);

        // busy 12 × 15m and heavy 2h; idle never starts omp.
        // An expired replacement must not add to the estimated load.
        let overrides = BTreeMap::from([replacement(&config, "busy", ago(1), None, None)]);
        let value = day_ahead(&paths, &config, &overrides, now, Some("hour"), true);
        assert_eq!(
            value["total"],
            json!({
                "count": 27,
                "regular": 27,
                "manual": 0,
                "usage": 0,
                "agent": 0,
                "unestimated": 2,
                "expected_launches": 7.0,
                "expected_secs": 18000.0,
                "expected_preparation_secs": 0.0,
            })
        );
        let load = &value["load"];
        assert_eq!(load["sample_limit"], SAMPLE);
        assert_eq!(load["history_days"], WINDOW_DAYS);
        assert_eq!(load["max_concurrent"], 4);
        assert_eq!(load.get("error"), None);
        assert_eq!(
            load["tasks"]["busy"],
            json!({
                "count": 12,
                "sampled": 4,
                "launched": 2,
                "finished": 2,
                "launch_rate": 0.5,
                "run_secs": 1800.0,
                "expected_secs": 10800.0,
                "expected_preparation_secs": 0.0,
            })
        );
        // Never starting omp costs nothing, and leaves no run to average.
        assert_eq!(
            load["tasks"]["idle"],
            json!({
                "count": 12,
                "sampled": 2,
                "launched": 0,
                "finished": 0,
                "launch_rate": 0.0,
                "run_secs": null,
                "expected_secs": 0.0,
                "expected_preparation_secs": 0.0,
            })
        );
        assert_eq!(
            load["tasks"]["fresh"],
            json!({
                "count": 1,
                "sampled": 0,
                "launched": 0,
                "finished": 0,
                "launch_rate": null,
                "run_secs": null,
                "expected_secs": null,
                "expected_preparation_secs": null,
                "missing": "no_history",
            })
        );
        assert_eq!(
            load["tasks"]["open"],
            json!({
                "count": 1,
                "sampled": 1,
                "launched": 1,
                "finished": 0,
                "launch_rate": null,
                "run_secs": null,
                "expected_secs": null,
                "expected_preparation_secs": null,
                "missing": "no_finished_run",
            })
        );

        // busy, idle and heavy share noon: 15m and 2h on four slots.
        let noon = hour_of(&value, "2026-01-01T12:07:00Z");
        assert_eq!(noon["count"], 3);
        assert_eq!(noon["expected_secs"], 8100.0);
        assert_eq!(noon["slot_use"], 0.5625);
        // An hour of tasks without an estimate has an unknown load, not none.
        let unknown = hour_of(&value, "2026-01-01T05:07:00Z");
        assert_eq!(unknown["count"], 2);
        assert_eq!(unknown["unestimated"], 2);
        assert_eq!(unknown["expected_secs"], Value::Null);
        assert_eq!(unknown["slot_use"], Value::Null);
        // And an hour without a run takes no slot.
        let free = hour_of(&value, "2026-01-01T01:07:00Z");
        assert_eq!(free["count"], 0);
        assert_eq!(free["expected_secs"], 0.0);
        assert_eq!(free["slot_use"], 0.0);

        // An unreadable store costs the estimates, and only when asked for.
        let other = tempfile::tempdir().unwrap();
        let unreadable = self::paths(other.path());
        std::fs::write(&unreadable.database, "not a database").unwrap();
        let broken = day_ahead(&unreadable, &config, &none, now, None, true);
        assert_eq!(broken["total"]["count"], 27);
        assert_eq!(broken["total"]["expected_secs"], Value::Null);
        assert!(broken["load"]["error"].is_string());
        assert_eq!(
            broken["load"]["tasks"]["heavy"]["missing"],
            "history_unreadable"
        );
        let unasked = day_ahead(&unreadable, &config, &none, now, None, false);
        assert_eq!(unasked.get("load"), None);
        assert_eq!(unasked["total"].get("unestimated"), None);
    }

    #[test]
    fn a_schedule_that_cannot_be_read_to_the_end_is_named_and_left_out_whole() {
        let each = |count: u32| {
            let numbers: Vec<_> = (0..count).map(|number| number.to_string()).collect();
            numbers.join(",")
        };
        // More candidate times a day than a search may examine.
        let dense = format!(
            "FREQ=DAILY;BYHOUR={};BYMINUTE={};BYSECOND={}",
            each(24),
            each(60),
            each(60)
        );
        let config = config(&[
            ("dense", "2026-01-01T00:00:00", dense.as_str()),
            ("daily", "2026-01-01T06:00:00", "FREQ=DAILY"),
        ]);
        let now = at("2026-01-01T00:00:00Z");
        // Its replaced next run is known. Listed alone, that row would pass
        // for all the task does in the window.
        let overrides = BTreeMap::from([replacement(
            &config,
            "dense",
            now + TimeDelta::hours(1),
            None,
            None,
        )]);
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());

        let listed = day_ahead(&paths, &config, &overrides, now, None, true);
        let errors = listed["errors"].as_array().unwrap();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0]["task"], "dense");
        let why = errors[0]["error"].as_str().unwrap();
        assert!(why.contains("bounded recurrence search"), "{why}");
        let kept: Vec<_> = listed["occurrences"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["task"].as_str().unwrap())
            .collect();
        assert_eq!(kept, ["daily"]);
        assert_eq!(listed["total"]["count"], 1);
        assert_eq!(listed["total"]["manual"], 0);
        assert_eq!(listed["load"]["tasks"].get("dense"), None);

        let grouped = day_ahead(&paths, &config, &overrides, now, Some("hour"), false);
        assert_eq!(grouped["errors"], listed["errors"]);
        let hours = grouped["buckets"].as_array().unwrap();
        assert_eq!(hours.iter().filter(|hour| hour["count"] != 0).count(), 1);

        // The dashboard keeps the row it has, beside the error.
        let schedule = Upcoming::new(&config, &overrides, now);
        assert_eq!(schedule.errors.len(), 1);
        assert!(schedule.rows.iter().any(|row| row.task == "dense"));
    }

    #[test]
    fn a_preview_reads_the_config_and_the_store_without_a_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        std::fs::write(
            &paths.config,
            "[defaults]\nrepo = \"/tmp\"\nbase_branch = \"main\"\ntimezone = \"UTC\"\n\
             [tasks.job]\nenabled = true\nprompt = \"Check\"\n\
             dtstart = \"2020-01-01T00:00:00\"\nrrule = \"FREQ=DAILY\"\n",
        )
        .unwrap();
        let config = crate::config::load(&paths.config).unwrap();
        let due = Utc::now() + TimeDelta::hours(1);
        let (_, saved) = replacement(&config, "job", due, None, Some("after the release"));
        let mut store = Store::open(&paths.database).unwrap();
        store.put_override(&saved).unwrap();
        drop(store);

        let value = schedule_json(&paths, "7d", None, true).unwrap();
        // The saved override, then the daily runs it does not replace.
        let rows = value["occurrences"].as_array().unwrap();
        assert_eq!(rows[0]["kind"], "manual");
        assert_eq!(rows[0]["reason"], "after the release");
        assert!(rows[1..].iter().all(|row| row["kind"] == "regular"));
        assert!((7..=8).contains(&rows.len()), "{}", rows.len());
        assert_eq!(value["total"]["count"], rows.len());
        assert_eq!(value["errors"], json!([]));
        // A store without runs leaves the load unknown; it is no error.
        assert_eq!(value["load"].get("error"), None);
        assert_eq!(value["load"]["tasks"]["job"]["missing"], "no_history");
    }

    #[test]
    fn a_forecast_holds_the_load_against_the_slots_and_the_resources_it_needs() {
        let config = limited(&[
            (
                "long",
                "2026-01-01T02:30:00",
                "FREQ=DAILY",
                "resources = [\"browser\"]\n",
            ),
            (
                "short",
                "2026-01-01T02:40:00",
                "FREQ=DAILY",
                "resources = [\"browser\"]\n",
            ),
            (
                "free",
                "2026-01-01T02:45:00",
                "FREQ=DAILY",
                "follow_up = true\n",
            ),
        ]);
        let now = at("2026-01-01T00:00:00Z");
        let ago = |hours| now - TimeDelta::hours(hours);
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let mut store = Store::open(&paths.database).unwrap();
        // Every occurrence starts omp: for an hour, ten and twenty minutes.
        for (id, task, secs) in [
            ("l1", "long", 3600),
            ("s1", "short", 600),
            ("f1", "free", 1200),
        ] {
            let run = launched(id, task, ago(30), secs);
            store.save(&run, "finished").unwrap();
        }
        // A check that free once ran took five minutes; another one waits.
        let check = |key: &str, due_at: DateTime<Utc>| FollowUp {
            task_id: "free".into(),
            key: key.into(),
            reason: "Check CI".into(),
            reference: None,
            due_at,
            expires_at: due_at + FOLLOW_UP_LIFETIME,
            source_run: "f1".into(),
            attempt: 1,
        };
        let past = check("old", ago(20));
        let due = run("c1", "free", past.due_at, RunStatus::Queued);
        store
            .save_event(
                &due,
                "check due",
                RunEvent::FollowUpQueued { follow_up: &past },
            )
            .unwrap();
        let done = launched("c1", "free", past.due_at, 300);
        store.save(&done, "finished").unwrap();
        let pending = check("ci", now + TimeDelta::hours(5));
        assert!(
            store
                .put_follow_up(&config.tasks["free"], &pending, now)
                .unwrap()
        );
        drop(store);
        let none = BTreeMap::new();

        let value = day_ahead(&paths, &config, &none, now, Some("hour"), true);
        // A check is no occurrence: the schedule keeps its own totals.
        assert_eq!(value["total"]["count"], 3);
        assert_eq!(value["total"]["expected_secs"], 5400.0);
        let checks = &value["follow_ups"];
        assert_eq!(checks["count"], 1);
        assert_eq!(checks["unestimated"], 0);
        assert_eq!(checks["expected_launches"], 1.0);
        assert_eq!(checks["expected_secs"], 300.0);
        assert_eq!(checks["pending"][0]["key"], "ci");
        assert_eq!(checks["pending"][0]["due_at"], "2026-01-01T05:00:00Z");
        assert_eq!(checks["pending"][0].get("ready_at"), None);
        let load = &value["load"]["tasks"];
        assert_eq!(
            load["free"]["follow_ups"],
            json!({
                "count": 1,
                "sampled": 1,
                "launched": 1,
                "finished": 1,
                "launch_rate": 1.0,
                "run_secs": 300.0,
                "expected_secs": 300.0,
                "expected_preparation_secs": 0.0,
            })
        );
        assert_eq!(load["long"]["resources"], json!(["browser"]));
        assert_eq!(load["free"].get("resources"), None);

        // long holds the browser from 02:30 to 03:30, so short, due at
        // 02:40, waits for it; free takes the second slot meanwhile, and the
        // check runs at 05:00.
        let forecast = &value["forecast"];
        assert_eq!(
            forecast["slots"],
            json!({
                "limit": 2,
                "busy_secs": 5700.0,
                "use": 5700.0 / (2.0 * 86400.0),
                "peak": 2.0,
                "peak_at": "2026-01-01T02:45:00Z",
                "full_secs": 1200.0,
                "waiting_secs": 0.0,
            })
        );
        assert_eq!(
            forecast["resources"]["browser"],
            json!({
                "limit": 1,
                "busy_secs": 4200.0,
                "use": 4200.0 / 86400.0,
                "peak": 1.0,
                "peak_at": "2026-01-01T02:30:00Z",
                "full_secs": 4200.0,
                "waiting_secs": 3000.0,
            })
        );
        assert_eq!(
            forecast["waits"],
            json!({
                "expected_runs": 1.0,
                "expected_secs": 3000.0,
                "longest": [{
                    "task": "short",
                    "due": "2026-01-01T02:40:00Z",
                    "kind": "regular",
                    "wait_secs": 3000.0,
                    "for": "browser",
                }],
            })
        );
        assert_eq!(forecast["skipped"], 0.0);
        assert_eq!(
            forecast["beyond"],
            json!({"busy_secs": 0.0, "waiting_runs": 0.0})
        );
        for empty in ["running", "queued", "locked"] {
            assert_eq!(forecast[empty], json!([]), "{empty}");
        }
        assert_eq!(
            forecast["unknown"],
            json!({"occurrences": 0, "follow_ups": 0, "running": 0, "queued": 0})
        );
        // Nobody knows which runs will ask for another check.
        assert_eq!(forecast["not_projected"], json!(["follow_up_requests"]));

        // No run is due in the hour that holds 03:35, yet those that wait
        // or go on spill into it.
        let after = hour_of(&value, "2026-01-01T03:35:00Z");
        assert_eq!(after["count"], 0);
        assert_eq!(after["follow_ups"], 0);
        assert_eq!(after["expected_secs"], 0.0);
        assert_eq!(after["slot_use"], 0.0);
        let spilled = &after["forecast"];
        assert!(spilled["slots"]["busy_secs"].as_f64().unwrap() >= 600.0);
        assert!(spilled["slots"]["use"].as_f64().unwrap() > 0.0);
        assert_eq!(spilled["resources"]["browser"]["peak"], 1.0);
        // Every second the slots are held lies in one hour or another.
        let hours = value["buckets"].as_array().unwrap();
        let held: f64 = hours
            .iter()
            .map(|hour| hour["forecast"]["slots"]["busy_secs"].as_f64().unwrap())
            .sum();
        assert_eq!(held, 5700.0);
        let waited: f64 = hours
            .iter()
            .map(|hour| hour["forecast"]["waiting_secs"].as_f64().unwrap())
            .sum();
        assert_eq!(waited, 3000.0);
        // The check is counted in its hour, apart from the occurrences.
        let checked = hour_of(&value, "2026-01-01T05:00:00Z");
        assert_eq!(checked["count"], 0);
        assert_eq!(checked["follow_ups"], 1);

        // A manual override holds the task's checks back until its own run.
        let held = BTreeMap::from([replacement(
            &config,
            "free",
            now + TimeDelta::hours(8),
            None,
            None,
        )]);
        let value = day_ahead(&paths, &config, &held, now, None, true);
        assert_eq!(
            value["follow_ups"]["pending"][0]["ready_at"],
            "2026-01-01T08:00:00Z"
        );
        // And the daemon drops the checks of a task whose definition changed.
        let edited = limited(&[(
            "free",
            "2026-01-01T02:45:00",
            "FREQ=DAILY",
            "follow_up = true\nmodel = \"provider/other\"\n",
        )]);
        let value = day_ahead(&paths, &edited, &none, now, None, true);
        assert_eq!(value["follow_ups"]["count"], 0);
        assert_eq!(value["follow_ups"]["expected_secs"], 0.0);
        assert_eq!(value["follow_ups"]["pending"], json!([]));
    }

    #[test]
    fn a_passed_probe_keeps_its_full_resource_share_from_queue_to_submission() {
        use crate::store::RunEvent;
        let config = limited(&[
            (
                "first",
                "2026-01-03T00:00:00",
                "FREQ=DAILY",
                "resources = ['browser']\nprobe = ['true']\n",
            ),
            (
                "second",
                "2026-01-03T00:00:00",
                "FREQ=DAILY",
                "resources = ['browser']\n",
            ),
        ]);
        let now = at("2026-01-01T00:00:00Z");
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let mut store = Store::open(&paths.database).unwrap();
        let previous = now - TimeDelta::days(1);
        for index in 0..9 {
            let mut stop = run(
                &format!("empty-{index}"),
                "first",
                previous,
                RunStatus::NoChanges,
            );
            stop.started_at = Some(previous);
            stop.finished_at = Some(previous + TimeDelta::seconds(5));
            store
                .save_event(&stop, "probe", RunEvent::ProbeStarted)
                .unwrap();
            store.save(&stop, "empty").unwrap();
        }
        store
            .save(&launched("a", "first", previous, 600), "finished")
            .unwrap();
        store
            .save(&launched("b", "second", previous, 60), "finished")
            .unwrap();
        let mut first = run(
            "one",
            "first",
            now - TimeDelta::minutes(2),
            RunStatus::Queued,
        );
        first.released = false;
        store
            .save_event(
                &first,
                "passed",
                RunEvent::ProbePassed {
                    probe_micros: 5_000_000,
                },
            )
            .unwrap();
        let mut second = run(
            "two",
            "second",
            now - TimeDelta::minutes(1),
            RunStatus::Queued,
        );
        second.released = false;
        store.save(&second, "queued").unwrap();

        let assert_contention = || {
            let value = day_ahead(&paths, &config, &BTreeMap::new(), now, None, true);
            let pool = &value["forecast"]["resources"]["browser"];
            assert_eq!(pool["busy_secs"], 660.0);
            assert_eq!(pool["waiting_secs"], 600.0);
        };
        assert_contention();
        first.status = RunStatus::Starting;
        first.started_at = Some(now);
        store
            .save_event(
                &first,
                "reserved",
                RunEvent::Launch {
                    fingerprint: "task",
                },
            )
            .unwrap();
        assert_contention();
    }

    #[test]
    fn a_forecast_starts_from_the_runs_in_flight() {
        let config = limited(&[
            (
                "long",
                "2026-01-01T02:30:00",
                "FREQ=DAILY",
                "resources = [\"browser\"]\n",
            ),
            (
                "short",
                "2026-01-01T02:40:00",
                "FREQ=DAILY",
                "resources = [\"browser\"]\n",
            ),
            ("new", "2026-01-01T12:00:00", "FREQ=DAILY", ""),
        ]);
        let now = at("2026-01-01T00:00:00Z");
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let mut store = Store::open(&paths.database).unwrap();
        for (id, task, secs) in [("l1", "long", 3600), ("s1", "short", 600)] {
            let run = launched(id, task, now - TimeDelta::hours(30), secs);
            store.save(&run, "finished").unwrap();
        }
        // Twenty minutes into a run that takes an hour on average, and five
        // into the first run of a task nothing is known of.
        for (id, task, minutes) in [("w1", "long", 20), ("n1", "new", 5)] {
            let mut working = launched(id, task, now - TimeDelta::minutes(minutes), 0);
            working.status = RunStatus::Working;
            working.finished_at = None;
            working.released = false;
            store.save(&working, "working").unwrap();
        }
        let mut waiting = run(
            "q1",
            "short",
            now - TimeDelta::minutes(1),
            RunStatus::Queued,
        );
        waiting.released = false;
        store.save(&waiting, "queued").unwrap();
        // A person has yet to look at this one: it keeps its task locked.
        let mut asked = run(
            "a1",
            "short",
            now - TimeDelta::hours(2),
            RunStatus::Attention,
        );
        asked.manual = true;
        asked.released = false;
        store.save(&asked, "asked").unwrap();
        drop(store);

        let value = day_ahead(&paths, &config, &BTreeMap::new(), now, None, true);
        let forecast = &value["forecast"];
        assert_eq!(
            forecast["running"],
            json!([
                {"run": "w1", "task": "long", "remaining_secs": 2400.0},
                {"run": "n1", "task": "new", "remaining_secs": null},
            ])
        );
        assert_eq!(forecast["queued"], json!([{"run": "q1", "task": "short"}]));
        assert_eq!(
            forecast["locked"],
            json!([{"run": "a1", "task": "short", "status": "attention"}])
        );
        // What has no estimate holds nothing in the forecast, and is counted.
        assert_eq!(
            forecast["unknown"],
            json!({"occurrences": 1, "follow_ups": 0, "running": 1, "queued": 0})
        );
        assert_eq!(forecast["not_projected"], json!(["task_lock"]));
        // The queued run waits 40 minutes for the browser that the working
        // one holds; then the day goes as scheduled.
        assert_eq!(forecast["slots"]["busy_secs"], 7200.0);
        assert_eq!(forecast["slots"]["peak_at"], "2026-01-01T00:00:00Z");
        assert_eq!(forecast["resources"]["browser"]["waiting_secs"], 5400.0);
        assert_eq!(forecast["waits"]["expected_runs"], 2.0);
        let longest = forecast["waits"]["longest"].as_array().unwrap();
        assert_eq!(longest.len(), 2);
        assert_eq!(longest[0]["kind"], "regular");
        assert_eq!(
            longest[1],
            json!({
                "task": "short",
                "due": "2025-12-31T23:59:00Z",
                "kind": "queued",
                "run": "q1",
                "wait_secs": 2400.0,
                "for": "browser",
            })
        );

        let overrides = BTreeMap::new();
        let mut schedule = Upcoming::default();
        assert_eq!(
            schedule.event(&select("schedule-modes", "waits")),
            Effect::Reload
        );
        schedule.reload(&paths, &config, &overrides, now);
        let text = plain(&schedule, &Filters::default(), now);
        assert!(text.contains("40m wait before start · browser"), "{text}");
        assert!(text.contains("remaining time unknown"), "{text}");
        assert!(
            text.lines()
                .any(|line| line.contains("browser") && line.contains("1h 30m")),
            "{text}"
        );
    }

    #[test]
    fn a_comparison_weighs_two_configurations_by_the_same_history() {
        let now = at("2026-01-01T00:00:00Z");
        let until = now + TimeDelta::hours(24);
        let ago = |hours| now - TimeDelta::hours(hours);
        let current = config(&[
            ("keep", "2026-01-01T00:05:00", "FREQ=HOURLY;INTERVAL=12"),
            ("gone", "2026-01-01T06:00:00", "FREQ=DAILY"),
        ]);
        let candidate = config(&[
            ("keep", "2026-01-01T00:05:00", "FREQ=HOURLY;INTERVAL=6"),
            ("fresh", "2026-01-01T09:00:00", "FREQ=DAILY"),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let mut store = Store::open(&paths.database).unwrap();
        // Half of keep's occurrences start omp, for half an hour and half a
        // dollar; every one of gone's does, for ten minutes and two dollars.
        let mut k1 = launched("k1", "keep", ago(30), 1800);
        k1.native_session = Some(transcript(dir.path(), "k1", 0.5));
        store.save(&k1, "finished").unwrap();
        let mut k2 = run("k2", "keep", ago(31), RunStatus::NoChanges);
        k2.started_at = Some(k2.created_at);
        k2.finished_at = Some(k2.created_at + TimeDelta::seconds(60));
        store.save(&k2, "preflight").unwrap();
        let mut g1 = launched("g1", "gone", ago(30), 600);
        g1.native_session = Some(transcript(dir.path(), "g1", 2.0));
        store.save(&g1, "finished").unwrap();
        drop(store);

        let value = scenario::compare(&paths, [&current, &candidate], &[], now, until);
        assert_eq!(value["now"], "2026-01-01T00:00:00Z");
        assert_eq!(value["until"], "2026-01-02T00:00:00Z");
        let (before, after) = (&value["current"], &value["candidate"]);
        assert_eq!(before["occurrences"], 3);
        assert_eq!(before["unestimated"], 0);
        assert_eq!(before["expected_launches"], 2.0);
        assert_eq!(before["expected_secs"], 2460.0);
        assert_eq!(before["expected_preparation_secs"], 60.0);
        assert_eq!(before["expected_usd"], 2.5);
        assert_eq!(before["forecast"]["slots"]["busy_secs"], 2460.0);
        // The candidate runs keep twice as often, drops gone and adds a
        // task that never ran: its load is a floor, and says so.
        assert_eq!(after["occurrences"], 5);
        assert_eq!(after["unestimated"], 1);
        assert_eq!(after["expected_launches"], 2.0);
        assert_eq!(after["expected_usd"], 1.0);
        assert_eq!(after["unpriced_launches"], 0.0);
        assert_eq!(after["forecast"]["unknown"]["occurrences"], 1);
        assert_eq!(after["errors"], json!([]));
        assert_eq!(
            value["delta"],
            json!({
                "occurrences": 2,
                "follow_ups": 0,
                "expected_launches": 0.0,
                "expected_secs": 1260.0,
                "expected_preparation_secs": 60.0,
                "expected_usd": -1.5,
                "slot_busy_secs": 1260.0,
                "slot_peak": 0.0,
                "delayed_runs": 0.0,
                "waiting_secs": 0.0,
                "skipped": 0.0,
            })
        );

        let tasks = &value["tasks"];
        assert_eq!(
            tasks["keep"],
            json!({
                "change": "changed",
                "changed": ["schedule"],
                "launch_rate": 0.5,
                "run_secs": 1800.0,
                "usd_per_launch": 0.5,
                "launched_runs": 1,
                "priced_runs": 1,
                "unpriced_requests": 0,
                "current": {
                    "occurrences": 2,
                    "follow_ups": 0,
                    "expected_launches": 1.0,
                    "expected_secs": 1860.0,
                    "expected_preparation_secs": 60.0,
                    "expected_usd": 0.5,
                },
                "candidate": {
                    "occurrences": 4,
                    "follow_ups": 0,
                    "expected_launches": 2.0,
                    "expected_secs": 3720.0,
                    "expected_preparation_secs": 120.0,
                    "expected_usd": 1.0,
                },
            })
        );
        assert_eq!(tasks["gone"]["change"], "removed");
        assert_eq!(tasks["gone"]["current"]["expected_usd"], 2.0);
        assert_eq!(tasks["gone"]["candidate"], Value::Null);
        // Nothing is known of a task that never ran: no side invents its
        // load or its price.
        assert_eq!(tasks["fresh"]["change"], "added");
        assert_eq!(tasks["fresh"]["missing"], "no_history");
        assert_eq!(tasks["fresh"]["usd_per_launch"], Value::Null);
        assert_eq!(tasks["fresh"]["current"], Value::Null);
        assert_eq!(
            tasks["fresh"]["candidate"],
            json!({
                "occurrences": 1,
                "follow_ups": 0,
                "expected_launches": null,
                "expected_secs": null,
                "expected_preparation_secs": null,
                "expected_usd": null,
            })
        );
        assert_eq!(
            value["unknown"],
            json!({
                "no_estimate": ["fresh"],
                "no_price": [],
                "unpriced_requests": 0,
                "changed_definition": [],
                "changed_schedule": ["keep"],
            })
        );
        assert_eq!(value["basis"].get("error"), None);

        // Without a readable history nothing is weighed, and that is said.
        let other = tempfile::tempdir().unwrap();
        let unreadable = self::paths(other.path());
        std::fs::write(&unreadable.database, "not a database").unwrap();
        let blind = scenario::compare(&unreadable, [&current, &candidate], &[], now, until);
        assert!(blind["basis"]["error"].is_string());
        assert_eq!(blind["current"]["occurrences"], 3);
        assert_eq!(blind["current"]["expected_launches"], Value::Null);
        assert_eq!(blind["current"]["expected_usd"], Value::Null);
        assert_eq!(blind["delta"]["occurrences"], 2);
        assert_eq!(blind["delta"]["expected_usd"], Value::Null);
        assert_eq!(blind["tasks"]["keep"]["missing"], "history_unreadable");
    }

    #[test]
    fn a_comparison_holds_the_expected_cost_against_a_budget() {
        // A Thursday: the 36 hours after it touch two days of one ISO week.
        let now = at("2026-01-01T00:00:00Z");
        let until = now + TimeDelta::hours(36);
        let every_six_hours = |further| {
            limited(&[(
                "job",
                "2026-01-01T00:05:00",
                "FREQ=HOURLY;INTERVAL=6",
                further,
            )])
        };
        let plain = every_six_hours("");
        let capped = every_six_hours("budget = { daily_usd = 1.5, weekly_usd = 2.5 }\n");
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let mut store = Store::open(&paths.database).unwrap();
        // Every occurrence starts omp, for a dollar.
        let mut j1 = launched("j1", "job", now - TimeDelta::hours(30), 600);
        j1.native_session = Some(transcript(dir.path(), "j1", 1.0));
        store.save(&j1, "finished").unwrap();
        drop(store);

        let value = scenario::compare(&paths, [&plain, &capped], &[], now, until);
        let job = &value["tasks"]["job"];
        assert_eq!(job["changed"], json!(["budget"]));
        assert_eq!(job["current"]["occurrences"], 6);
        assert_eq!(job["current"]["expected_usd"], 6.0);
        assert_eq!(job["current"].get("budget_usd"), None);
        // Two days at 1.5 allow more than the one week at 2.5 does.
        assert_eq!(job["candidate"]["budget_usd"], 2.5);
        assert_eq!(job["candidate"]["over_budget"], true);
        // The forecast does not stop the task at its budget, and says so.
        assert_eq!(value["candidate"]["expected_usd"], 6.0);
        assert_eq!(value["delta"]["expected_usd"], 0.0);
        let unmodeled = |side: &str| value[side]["forecast"]["not_projected"].clone();
        assert_eq!(unmodeled("current"), json!([]));
        assert_eq!(unmodeled("candidate"), json!(["budget"]));
    }

    #[test]
    fn a_simulation_refuses_a_window_or_a_candidate_it_cannot_read() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let candidate = dir.path().join("candidate.toml");
        // The window is refused before either configuration is read.
        let error = simulate(&paths, &candidate, "soon").unwrap_err();
        assert!(refused(&error), "{error:#}");
        // And the candidate before the current one: no file is at its path.
        let error = simulate(&paths, &candidate, "7d").unwrap_err();
        assert!(refused(&error), "{error:#}");
        assert!(format!("{error:#}").contains("is not a config file"));
    }

    #[test]
    fn a_simulation_reads_both_configurations_at_the_same_instant() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let text = |rrule: &str| {
            format!(
                "[defaults]\nrepo = \"/tmp\"\nbase_branch = \"main\"\ntimezone = \"UTC\"\n\
                 [tasks.job]\nenabled = true\nprompt = \"Check\"\n\
                 dtstart = \"2020-01-01T00:00:00\"\nrrule = \"{rrule}\"\n"
            )
        };
        std::fs::write(&paths.config, text("FREQ=DAILY")).unwrap();
        let candidate = dir.path().join("candidate.toml");
        std::fs::write(&candidate, text("FREQ=HOURLY;INTERVAL=12")).unwrap();

        let value = simulate(&paths, &candidate, "7d").unwrap();
        assert_eq!(value["before"], paths.config.display().to_string());
        assert_eq!(value["after"], candidate.display().to_string());
        // Seven days hold seven daily runs and fourteen twelve-hourly ones,
        // whenever the window starts.
        assert_eq!(value["current"]["occurrences"], 7);
        assert_eq!(value["candidate"]["occurrences"], 14);
        assert_eq!(value["delta"]["occurrences"], 7);
        assert_eq!(value["tasks"]["job"]["change"], "changed");
        assert_eq!(value["tasks"]["job"]["changed"], json!(["schedule"]));
        // No store yet: the load is unknown on both sides, and that is no
        // error.
        assert_eq!(value["basis"].get("error"), None);
        assert_eq!(value["unknown"]["no_estimate"], json!(["job"]));
        assert_eq!(value["delta"]["expected_usd"], Value::Null);
    }
}
