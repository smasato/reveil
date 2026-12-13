use super::super::{
    Filters,
    attention::{ActionFilter, Category},
    insights::{PERIOD_HISTORY, REASON_HISTORY_PREFIX, reason_label},
    layout, lists, local_time_tz,
};
use super::{Dashboard, Tab};
use crate::{
    cli::history::{HistoryPage, HistoryReader},
    model::RunStatus,
    paths::Paths,
    store::{history::HistoryQuery, insights::OutcomeReason},
};
use chrono::{DateTime, Local, NaiveDate, NaiveTime, TimeDelta, TimeZone, Utc};
use eyre::{Result, eyre};
use serde_json::Value;
use std::collections::{HashSet, VecDeque};
use tern_sdk::{
    Event,
    ui::{self, SelectOption, Tone},
};

const PAGE_SIZE: usize = 20;
// Scan a batch at a time when the store cannot completely filter the rows.
// Even an empty result must return control to Tern.
const FILTER_CHUNK: usize = 64;
const MAX_READS: usize = 4;
const PERIOD: &str = "history-period";
const DATES: &str = "history-dates";
const REASON: &str = "history-reason";
const AGENT: &str = "history-agent";
const NEW_WINDOW: &str = "history-new-window";
const MORE: &str = "history-more";

fn run_status(key: &str) -> Option<RunStatus> {
    lists::STATUSES
        .iter()
        .find_map(|&(value, status)| (value == key).then_some(status))
}

fn event_reasons() -> impl Iterator<Item = (&'static str, &'static str)> {
    OutcomeReason::ALL
        .into_iter()
        .filter(|&reason| reason != OutcomeReason::UnclassifiedNoChanges)
        .map(|reason| (reason.key(), reason_label(reason)))
        .chain([
            ("preflight_failed", "Preflight failed"),
            ("preflight_inconclusive", "Preflight inconclusive"),
            ("human_wait", "Waited for a reply"),
            ("merge_wait", "Waited for a merge"),
            ("pr_closed", "Pull request closed"),
            ("pr_reopened", "Pull request reopened"),
            ("usage_pulled_forward", "Pulled forward for usage"),
            ("follow_up_queued", "Follow-up queued"),
            ("agent_result", "Agent result"),
        ])
}

#[derive(Clone, Copy)]
struct Preset {
    key: &'static str,
    label: &'static str,
    days: i64,
}

const PRESETS: [Preset; 4] = [
    Preset {
        key: "24h",
        label: "Last 24 hours",
        days: 1,
    },
    Preset {
        key: "7d",
        label: "Last 7 days",
        days: 7,
    },
    Preset {
        key: "14d",
        label: "Last 14 days",
        days: 14,
    },
    Preset {
        key: "30d",
        label: "Last 30 days",
        days: 30,
    },
];

#[derive(Clone, Copy)]
struct Bounds {
    since: DateTime<Utc>,
    until: DateTime<Utc>,
}

impl Bounds {
    /// Analytics counts both endpoints; the store uses integer microseconds
    /// and an exclusive upper bound. Round toward the first representable
    /// instant at/after `since`, and the first one strictly after `end`.
    fn through(since: DateTime<Utc>, end: DateTime<Utc>) -> Self {
        let remainder = |at: DateTime<Utc>| i64::from(at.timestamp_subsec_nanos() % 1_000);
        Self {
            since: since + TimeDelta::nanoseconds((1_000 - remainder(since)) % 1_000),
            until: end + TimeDelta::nanoseconds(1_000 - remainder(end)),
        }
    }

    fn label(self) -> String {
        format!(
            "{} to {}",
            local_time_tz(self.since),
            local_time_tz(self.until)
        )
    }
}

#[derive(Clone, Copy, Default)]
enum Period {
    #[default]
    All,
    Relative(Preset, Bounds),
    Dates {
        from: NaiveDate,
        through: NaiveDate,
        bounds: Bounds,
    },
    Insights(u32, Bounds),
}

impl Period {
    fn relative(preset: Preset, now: DateTime<Utc>) -> Self {
        Self::Relative(
            preset,
            Bounds::through(now - TimeDelta::days(preset.days), now),
        )
    }

    fn dates(first: NaiveDate, last: NaiveDate) -> Result<Self> {
        let from = first.min(last);
        let through = first.max(last);
        let next = through
            .succ_opt()
            .ok_or_else(|| eyre!("Pick an earlier end date"))?;
        let midnight = |date: NaiveDate| {
            let at = date.and_time(NaiveTime::MIN);
            // Use the first occurrence of a repeated midnight, or UTC if it's skipped.
            Local
                .from_local_datetime(&at)
                .earliest()
                .map_or_else(|| at.and_utc(), |local| local.with_timezone(&Utc))
        };
        Ok(Self::Dates {
            from,
            through,
            bounds: Bounds {
                since: midnight(from),
                until: midnight(next),
            },
        })
    }

    fn bounds(self) -> Option<Bounds> {
        match self {
            Self::All => None,
            Self::Relative(_, bounds) | Self::Dates { bounds, .. } | Self::Insights(_, bounds) => {
                Some(bounds)
            }
        }
    }

    fn label(self) -> String {
        match self {
            Self::All => "All recorded runs".into(),
            Self::Relative(_, bounds) => bounds.label(),
            Self::Dates { from, through, .. } if from == through => format!("Recorded on {from}"),
            Self::Dates { from, through, .. } => format!("Recorded {from} through {through}"),
            Self::Insights(days, bounds) => format!("Insights · {days} days · {}", bounds.label()),
        }
    }

    fn selector(self) -> ui::Select<()> {
        let selected = match self {
            Self::All | Self::Insights(..) => "",
            Self::Relative(preset, _) => preset.key,
            Self::Dates { .. } => "dates",
        };
        ui::select()
            .key(PERIOD)
            .label("Period")
            .value(selected)
            .options(
                std::iter::once(SelectOption::new("", "All time"))
                    .chain(PRESETS.map(|preset| SelectOption::new(preset.key, preset.label)))
                    .chain([SelectOption::new("dates", "Date range")])
                    .collect::<Vec<_>>(),
            )
    }
}

#[derive(Clone, Copy, Default)]
enum Agent {
    #[default]
    All,
    Started,
    NotStarted,
}

impl Agent {
    const OPTIONS: [(Self, &str, &str); 3] = [
        (Self::All, "", "Any"),
        (Self::Started, "started", "Started"),
        (Self::NotStarted, "not-started", "Not started"),
    ];

    fn key(self) -> &'static str {
        match self {
            Self::All => "",
            Self::Started => "started",
            Self::NotStarted => "not-started",
        }
    }

    fn matches(self, run: &Value) -> bool {
        // The complement of the store's positive filter, including resumes.
        !matches!(self, Self::NotStarted)
            || (run["prompt_submitted"] != true && run["segment"].as_u64().unwrap_or(0) == 0)
    }
}

#[derive(Clone, Copy, Default)]
struct Criteria {
    period: Period,
    event_reason: Option<&'static str>,
    agent: Agent,
}

impl Criteria {
    fn is_default(&self) -> bool {
        matches!(self.period, Period::All)
            && self.event_reason.is_none()
            && matches!(self.agent, Agent::All)
    }
}

#[derive(Default)]
struct Listing {
    criteria: Criteria,
    cursor: Option<String>,
    /// Matching runs from the last underlying page beyond the display limit.
    pending: VecDeque<Value>,
    /// How many runs to refresh, including any older runs already loaded.
    limit: usize,
    /// Also true after advancing through a page with no matching runs.
    reading_older: bool,
}

impl Listing {
    fn has_more(&self) -> bool {
        !self.pending.is_empty() || self.cursor.is_some()
    }
}

struct Outcome {
    reason: OutcomeReason,
    // The snapshot classified by Insights. An event of the same kind on
    // an earlier segment doesn't make a run part of this count.
    ids: HashSet<String>,
}

struct InsightHistory {
    listing: Listing,
    outcome: Option<Outcome>,
    previous_history: Value,
}

#[derive(Default)]
pub(super) struct HistoryUi {
    main: Listing,
    // A partial calendar selection doesn't replace the applied range.
    date_start: Option<NaiveDate>,
    insight: Option<InsightHistory>,
}

impl HistoryUi {
    fn listing(&self) -> &Listing {
        self.insight
            .as_ref()
            .map_or(&self.main, |insight| &insight.listing)
    }

    fn listing_mut(&mut self) -> &mut Listing {
        self.insight
            .as_mut()
            .map_or(&mut self.main, |insight| &mut insight.listing)
    }

    fn outcome(&self) -> Option<&Outcome> {
        self.insight
            .as_ref()
            .and_then(|insight| insight.outcome.as_ref())
    }
}

struct Read<'a> {
    task: Option<&'a str>,
    criteria: Criteria,
    status: Option<RunStatus>,
    action: ActionFilter,
    outcome: Option<&'a Outcome>,
}

fn run_id(run: &Value) -> &str {
    run["id"].as_str().unwrap_or_default()
}

impl Read<'_> {
    async fn fetch<'a>(
        &self,
        paths: &Paths,
        limit: usize,
        cursor: Option<String>,
        loaded: impl Iterator<Item = &'a Value>,
    ) -> Result<HistoryPage> {
        let mut result = HistoryPage::default();
        if limit == 0 {
            return Ok(result);
        }
        let bounds = self.criteria.period.bounds();
        let reason = self.criteria.event_reason.or_else(|| {
            let outcome = self.outcome?;
            (outcome.reason != OutcomeReason::UnclassifiedNoChanges).then(|| outcome.reason.key())
        });
        let status = self.status.or_else(|| {
            self.outcome
                .is_some_and(|o| o.reason == OutcomeReason::UnclassifiedNoChanges)
                .then_some(RunStatus::NoChanges)
        });
        let mut query = HistoryQuery {
            task_id: self.task.map(str::to_owned),
            since: bounds.map(|bounds| bounds.since),
            until: bounds.map(|bounds| bounds.until),
            statuses: status.into_iter().collect(),
            reason: reason.map(str::to_owned),
            agent_started: matches!(self.criteria.agent, Agent::Started),
            unreleased: !matches!(
                self.action,
                ActionFilter::All | ActionFilter::Category(Category::Released)
            ),
            cursor,
            ..HistoryQuery::default()
        };
        let known: HashSet<_> = loaded.map(run_id).collect();
        let post_filter = self.outcome.is_some()
            || self.action != ActionFilter::All
            || matches!(self.criteria.agent, Agent::NotStarted);
        let mut reader = HistoryReader::default();
        for _ in 0..MAX_READS {
            let remaining = limit - result.runs.len();
            query.limit = if post_filter {
                remaining.max(FILTER_CHUNK)
            } else {
                remaining
            };
            let page = reader.page(paths, &query).await?;
            result.runs.extend(page.runs.into_iter().filter(|run| {
                let id = run_id(run);
                !known.contains(id)
                    && self.criteria.agent.matches(run)
                    && self.action.matches(run)
                    && self.outcome.is_none_or(|outcome| outcome.ids.contains(id))
            }));
            if self
                .outcome
                .is_some_and(|outcome| result.runs.len() + known.len() == outcome.ids.len())
            {
                return Ok(result);
            }
            query.cursor = page.next_cursor;
            if query.cursor.is_none() || result.runs.len() >= limit {
                break;
            }
        }
        result.next_cursor = query.cursor;
        Ok(result)
    }
}

impl Dashboard {
    fn history_start(&self) -> (Option<&str>, usize) {
        if let Some(task) = self.insight_task.as_deref() {
            return ((!task.is_empty()).then_some(task), PAGE_SIZE);
        }
        self.history_filter
            .as_ref()
            .map_or((None, PAGE_SIZE), |(task, limit)| (task.as_deref(), *limit))
    }

    fn history_read(&self, criteria: Criteria) -> Read<'_> {
        Read {
            task: self.history_start().0,
            criteria,
            status: run_status(&self.filter().status),
            action: self.filter().action,
            outcome: self.history_ui.outcome(),
        }
    }

    fn replace_history(&mut self, mut page: HistoryPage, limit: usize) {
        let pending = page.runs.split_off(limit.min(page.runs.len()));
        self.history = Value::Array(page.runs);
        let listing = self.history_ui.listing_mut();
        listing.cursor = page.next_cursor;
        listing.pending = pending.into();
        listing.limit = limit;
    }

    pub(super) fn history_reading_older(&self) -> bool {
        self.history_ui.listing().reading_older
    }

    /// Whether the History tab's own scope (period, agent start, event
    /// reason, or a half-picked date range) differs from its defaults.
    pub(super) fn history_scope_active(&self) -> bool {
        self.history_ui.insight.is_none()
            && (!self.history_ui.main.criteria.is_default() || self.history_ui.date_start.is_some())
    }

    /// Resets the History tab's scope to its defaults and restarts paging
    /// from the first page. Returns whether anything changed.
    pub(super) fn clear_history_scope(&mut self) -> bool {
        if !self.history_scope_active() {
            return false;
        }
        let listing = &mut self.history_ui.main;
        listing.criteria = Criteria::default();
        listing.limit = 0;
        listing.reading_older = false;
        self.history_ui.date_start = None;
        true
    }

    pub(super) async fn refresh_history(&mut self, paths: &Paths) -> Result<()> {
        let listing = self.history_ui.listing();
        let limit = listing.limit.max(self.history_start().1);
        let page = self
            .history_read(listing.criteria)
            .fetch(paths, limit, None, std::iter::empty())
            .await?;
        self.replace_history(page, limit);
        Ok(())
    }

    async fn more_history(&mut self, paths: &Paths) -> Result<()> {
        let listing = self.history_ui.listing();
        if !listing.has_more() {
            return Ok(());
        }
        let from_pending = PAGE_SIZE.min(listing.pending.len());
        let needed = PAGE_SIZE - from_pending;
        let fetched = if needed > 0
            && let Some(cursor) = &listing.cursor
        {
            let loaded = self.runs().iter().chain(&listing.pending);
            Some(
                self.history_read(listing.criteria)
                    .fetch(paths, needed, Some(cursor.clone()), loaded)
                    .await?,
            )
        } else {
            None
        };
        if let Value::Array(runs) = &mut self.history {
            let listing = self.history_ui.listing_mut();
            runs.extend(listing.pending.drain(..from_pending));
            if let Some(mut page) = fetched {
                listing.pending = page.runs.split_off(needed.min(page.runs.len())).into();
                runs.append(&mut page.runs);
                listing.cursor = page.next_cursor;
            }
            listing.limit = listing.limit.max(runs.len());
            listing.reading_older = true;
        }
        self.error = None;
        self.move_by(0);
        Ok(())
    }

    pub(super) fn history_view(&self, page: ui::Col<()>, now: DateTime<Utc>) -> ui::Col<()> {
        let listing = self.history_ui.listing();
        let criteria = listing.criteria;
        let mut scope = layout::toolbar().key("history-scope");
        if self.insight_task.is_none() {
            scope = scope.child(criteria.period.selector());
            match criteria.period {
                Period::Relative(..) => {
                    scope = scope.child(
                        ui::button("Move window to now")
                            .key(NEW_WINDOW)
                            .icon(ui::Icon::Clock)
                            .on_click(()),
                    );
                }
                Period::Dates { from, through, .. } => {
                    let value = match self.history_ui.date_start {
                        Some(first) => ui::DateValue::Range(first.to_string(), None),
                        None => ui::DateValue::Range(from.to_string(), Some(through.to_string())),
                    };
                    scope = scope.child(
                        ui::date()
                            .key(DATES)
                            .range(true)
                            .value(value)
                            .today(now.with_timezone(&Local).date_naive().to_string())
                            .aria("History date range (local time)"),
                    );
                    if self.history_ui.date_start.is_some() {
                        scope =
                            scope.child(ui::text("Pick an end date to apply").tone(Tone::Muted));
                    }
                }
                _ => (),
            }
        }
        scope = scope.child(
            ui::select()
                .key(AGENT)
                .label("omp")
                .value(criteria.agent.key())
                .options(Agent::OPTIONS.map(|(_, key, label)| SelectOption::new(key, label))),
        );
        if self.history_ui.outcome().is_none() {
            scope = scope.child(
                ui::select()
                    .key(REASON)
                    .label("Event reason")
                    .title("Runs with a recorded event of this kind")
                    .value(criteria.event_reason.unwrap_or_default())
                    .options(
                        std::iter::once(SelectOption::new("", "Any"))
                            .chain(
                                event_reasons().map(|(key, label)| SelectOption::new(key, label)),
                            )
                            .collect::<Vec<_>>(),
                    ),
            );
        }
        let task = self.history_start().0;
        if !matches!(criteria.period, Period::All) || task.is_some() {
            let mut label = criteria.period.label();
            if let Some(task) = task {
                label.push_str(" · ");
                label.push_str(task);
            }
            if let Some(outcome) = self.history_ui.outcome() {
                label.push_str(" · ");
                label.push_str(reason_label(outcome.reason));
            }
            scope = scope.child(ui::text(label).tone(Tone::Muted));
        }
        let page = lists::history(page, scope, self.runs(), self.filter(), now);
        if listing.has_more() {
            page.child(
                ui::row().child(
                    ui::button("Load older runs")
                        .icon(ui::Icon::More)
                        .key(MORE)
                        .on_click(()),
                ),
            )
        } else {
            page
        }
    }

    pub(super) async fn insight_history(&mut self, paths: &Paths, task: &str) -> Result<()> {
        self.open_insight_history(paths, Some(task), None).await
    }

    async fn open_insight_history(
        &mut self,
        paths: &Paths,
        task: Option<&str>,
        reason: Option<OutcomeReason>,
    ) -> Result<()> {
        let Some((days, [start, end])) = self.insights.history_period() else {
            return Ok(());
        };
        let criteria = Criteria {
            period: Period::Insights(days, Bounds::through(start, end)),
            ..Criteria::default()
        };
        let outcome = reason.map(|reason| Outcome {
            reason,
            ids: self
                .insights
                .reason_ids(reason)
                .map(str::to_owned)
                .collect(),
        });
        let page = Read {
            task,
            criteria,
            status: None,
            action: ActionFilter::All,
            outcome: outcome.as_ref(),
        }
        .fetch(paths, PAGE_SIZE, None, std::iter::empty())
        .await?;
        if let Some(task) = task {
            task.clone_into(&mut self.filter_mut().selected);
        }
        // A reason or all-task drilldown still uses the Insight history's
        // navigation and independent row selection/search state.
        self.insight_task = Some(task.unwrap_or_default().to_owned());
        self.insight_filter = Filters::default();
        self.history_ui.insight = Some(InsightHistory {
            listing: Listing {
                criteria,
                ..Listing::default()
            },
            outcome,
            previous_history: std::mem::take(&mut self.history),
        });
        self.replace_history(page, PAGE_SIZE);
        self.clear_feedback();
        self.move_by(0);
        Ok(())
    }

    pub(super) async fn history_event(&mut self, paths: &Paths, event: &Event) -> Result<bool> {
        let (key, value) = match event {
            Event::Action(action) if action.act == "click" => (&action.id, None),
            Event::Change(change) => (&change.id, Some(&change.value)),
            _ => return Ok(false),
        };
        let key = key.rsplit('.').next().unwrap_or_default();
        if self.tab == Tab::Insights && self.insight_task.is_none() {
            if value.is_none() {
                if key == PERIOD_HISTORY {
                    self.open_insight_history(paths, None, None).await?;
                    return Ok(true);
                }
                if let Some(key) = key.strip_prefix(REASON_HISTORY_PREFIX)
                    && let Some(reason) = self.insights.history_reason(key)
                {
                    self.open_insight_history(paths, None, Some(reason)).await?;
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        if key == MORE && value.is_none() {
            self.more_history(paths).await?;
            return Ok(true);
        }
        let mut read = self.history_read(self.history_ui.listing().criteria);
        let criteria = &mut read.criteria;
        let mut selected_status = None;
        let mut period_changed = false;
        match (key, value) {
            (NEW_WINDOW, None) if self.insight_task.is_none() => {
                let Period::Relative(preset, _) = criteria.period else {
                    return Ok(true);
                };
                criteria.period = Period::relative(preset, Utc::now());
                period_changed = true;
            }
            (PERIOD, Some(value)) if self.insight_task.is_none() => {
                let now = Utc::now();
                criteria.period = match value.as_str() {
                    Some("") => Period::All,
                    Some("dates") if matches!(criteria.period, Period::Dates { .. }) => {
                        return Ok(true);
                    }
                    Some("dates") => {
                        let today = now.with_timezone(&Local).date_naive();
                        Period::dates(today, today)?
                    }
                    Some(key) => {
                        let Some(preset) = PRESETS.into_iter().find(|preset| preset.key == key)
                        else {
                            return Ok(true);
                        };
                        Period::relative(preset, now)
                    }
                    None => return Ok(true),
                };
                period_changed = true;
            }
            (DATES, Some(value)) if matches!(criteria.period, Period::Dates { .. }) => {
                let date = |index| -> Result<Option<NaiveDate>> {
                    value
                        .get(index)
                        .and_then(Value::as_str)
                        .map(|text| text.parse().map_err(Into::into))
                        .transpose()
                };
                let Some(from) = date(0usize)? else {
                    return Ok(true);
                };
                let Some(through) = date(1usize)? else {
                    self.history_ui.date_start = Some(from);
                    self.searching = false;
                    return Ok(true);
                };
                criteria.period = Period::dates(from, through)?;
                period_changed = true;
            }
            (REASON, Some(value)) if self.history_ui.outcome().is_none() => {
                criteria.event_reason = match value.as_str() {
                    Some("") => None,
                    Some(key) => {
                        let Some((reason, _)) = event_reasons().find(|(reason, _)| *reason == key)
                        else {
                            return Ok(true);
                        };
                        Some(reason)
                    }
                    None => return Ok(true),
                };
            }
            (AGENT, Some(value)) => {
                let Some((agent, _, _)) = Agent::OPTIONS
                    .into_iter()
                    .find(|&(_, key, _)| value.as_str() == Some(key))
                else {
                    return Ok(true);
                };
                criteria.agent = agent;
            }
            ("action", Some(value)) => {
                let Some(selected) = value.as_str().and_then(ActionFilter::from_key) else {
                    return Ok(true);
                };
                read.action = selected;
            }
            ("status", Some(value)) => {
                let Some(key) = value.as_str() else {
                    return Ok(true);
                };
                read.status = run_status(key);
                if read.status.is_none() && !key.is_empty() {
                    return Ok(true);
                }
                selected_status = Some(key);
            }
            _ => return Ok(false),
        }
        let limit = self.history_start().1;
        let page = read.fetch(paths, limit, None, std::iter::empty()).await?;
        let Read {
            criteria, action, ..
        } = read;
        if let Some(status) = selected_status {
            status.clone_into(&mut self.filter_mut().status);
        }
        self.filter_mut().action = action;
        let listing = self.history_ui.listing_mut();
        listing.criteria = criteria;
        listing.reading_older = false;
        self.replace_history(page, limit);
        if period_changed {
            self.history_ui.date_start = None;
        }
        self.searching = false;
        self.error = None;
        self.move_by(0);
        Ok(true)
    }

    pub(super) fn clear_insight_history(&mut self) {
        self.insight_task = None;
        if let Some(insight) = self.history_ui.insight.take() {
            self.history = insight.previous_history;
            self.insight_filter = Filters::default();
            self.searching = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{
        RunEvent, Store,
        timeline::testing::{launched, run},
    };
    use serde_json::json;
    use std::path::Path;
    use tern_sdk::{
        Key, View,
        wire::{Action, Change},
    };

    fn paths(dir: &Path) -> Paths {
        Paths {
            config: dir.join("config.toml"),
            state_dir: dir.to_owned(),
            socket: dir.join("daemon.sock"),
            database: dir.join("state.sqlite3"),
            runs_dir: dir.join("runs"),
        }
    }

    fn at(day: u32) -> DateTime<Utc> {
        NaiveDate::from_ymd_opt(2026, 12, day)
            .unwrap()
            .and_time(NaiveTime::MIN)
            .and_utc()
    }

    fn click(key: &str) -> Event {
        Event::Action(Action {
            id: format!("main.list.{key}"),
            act: "click".into(),
            ..Action::default()
        })
    }

    fn change(key: &str, value: Value) -> Event {
        Event::Change(Change {
            id: format!("main.list.{key}"),
            value,
            ..Change::default()
        })
    }

    fn ids(app: &Dashboard) -> Vec<&str> {
        app.runs().iter().map(run_id).collect()
    }

    fn sorted_ids(app: &Dashboard) -> Vec<&str> {
        let mut ids = ids(app);
        ids.sort_unstable();
        ids
    }

    #[tokio::test]
    async fn escape_resets_each_history_scope_and_refetches_from_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let mut store = Store::open(&paths.database).unwrap();
        let now = Utc::now();
        store
            .save(
                &launched("recent", "job", now - TimeDelta::hours(1), 60),
                "done",
            )
            .unwrap();
        store
            .save_event(
                &run(
                    "closed",
                    "job",
                    now - TimeDelta::hours(2),
                    RunStatus::NoChanges,
                ),
                "preflight unchanged",
                RunEvent::PreflightUnchanged,
            )
            .unwrap();
        store
            .save(
                &run("old", "job", now - TimeDelta::days(3), RunStatus::Skipped),
                "done",
            )
            .unwrap();
        let mut app = Dashboard {
            tab: Tab::History,
            ..Dashboard::default()
        };
        app.refresh_history(&paths).await.unwrap();
        let everything = ["closed", "old", "recent"];
        assert_eq!(sorted_ids(&app), everything);
        let escape = || tern_sdk::Input::Key(Key::named("escape"));

        for (key, value, expected) in [
            (PERIOD, json!("24h"), vec!["closed", "recent"]),
            (AGENT, json!("started"), vec!["recent"]),
            (REASON, json!("preflight_unchanged"), vec!["closed"]),
        ] {
            assert!(
                app.history_event(&paths, &change(key, value))
                    .await
                    .unwrap()
            );
            assert_eq!(sorted_ids(&app), expected, "{key} narrows the store query");
            assert!(app.history_scope_active() && app.has_active_filters());

            // Rows added after filtering prove Esc reads the store again.
            let extra = format!("extra-{key}");
            store
                .save(
                    &run(&extra, "job", now - TimeDelta::days(5), RunStatus::Skipped),
                    "done",
                )
                .unwrap();
            assert!(
                app.handle(&paths, escape()).await.unwrap(),
                "Esc must not quit"
            );
            assert!(!app.history_scope_active(), "{key} is reset by Esc");
            assert!(app.history_ui.main.criteria.is_default());
            assert!(
                sorted_ids(&app).contains(&extra.as_str()),
                "{key}: refetched"
            );
            for id in everything {
                assert!(sorted_ids(&app).contains(&id), "{key}: {id} is back");
            }
        }

        // A half-picked custom range is scope too.
        app.history_event(&paths, &change(PERIOD, json!("dates")))
            .await
            .unwrap();
        let today = now.with_timezone(&Local).date_naive().to_string();
        app.history_event(&paths, &change(DATES, json!([today])))
            .await
            .unwrap();
        assert!(app.history_ui.date_start.is_some());
        assert!(app.handle(&paths, escape()).await.unwrap());
        assert!(app.history_ui.date_start.is_none() && !app.history_scope_active());
        assert!(matches!(app.history_ui.main.criteria.period, Period::All));
    }

    #[test]
    fn history_shows_loaded_stats_before_both_filter_bars() {
        let app = Dashboard {
            tab: Tab::History,
            history: json!([{"id": "queued", "task_id": "nightly-backup", "status": "queued"}]),
            ..Dashboard::default()
        };
        let view = View::new().main(app.history_view(ui::col(), at(13)));
        let wire = view.regions()[0].unwrap().to_json();
        let children = wire["c"].as_array().unwrap();
        let position = |predicate: fn(&Value) -> bool| children.iter().position(predicate).unwrap();
        let stats = position(|child| child["k"] == "stats");
        let search = position(|child| child["c"][0]["k"] == "input");
        let scope = position(|child| child["c"][0]["p"]["label"] == "Period");
        let results = position(|child| child["k"] == "table");

        assert!(stats < search && search < scope && scope < results);
        assert!(
            view.plain(240)
                .contains("Loaded: 1 (Search & stats cover loaded runs)")
        );
    }

    #[tokio::test]
    async fn refresh_and_more_keep_a_relative_window_and_search() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let mut store = Store::open(&paths.database).unwrap();
        let day = TimeDelta::days(1);
        let microsecond = TimeDelta::microseconds(1);
        for (id, at) in [
            ("newest", at(13)),
            ("wanted", at(13) - day),
            ("too-early", at(13) - day - microsecond),
        ] {
            store
                .save(&run(id, "job", at, RunStatus::Success), "done")
                .unwrap();
        }
        let mut app = Dashboard {
            tab: Tab::History,
            history_filter: Some((None, 1)),
            ..Dashboard::default()
        };
        app.history_ui.main.criteria.period = Period::relative(PRESETS[0], at(13));
        app.refresh_history(&paths).await.unwrap();
        assert_eq!(ids(&app), ["newest"]);
        app.filter_mut().key(&Key {
            text: Some("wanted".into()),
            ..Key::named("paste")
        });
        store
            .save(
                &run("later", "job", at(13) + microsecond, RunStatus::Success),
                "done",
            )
            .unwrap();

        app.history_event(&paths, &click(MORE)).await.unwrap();
        assert_eq!(ids(&app), ["newest", "wanted"]);
        assert_eq!(app.selected(), "wanted");
        app.history_event(&paths, &click(MORE)).await.unwrap();
        app.refresh_history(&paths).await.unwrap();
        assert_eq!(ids(&app), ["newest", "wanted"]);
        assert_eq!(
            lists::visible_runs(app.runs(), app.filter())
                .map(run_id)
                .collect::<Vec<_>>(),
            ["wanted"]
        );
    }

    #[tokio::test]
    async fn a_custom_single_day_includes_its_last_microsecond_and_filters_before_paging() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let mut store = Store::open(&paths.database).unwrap();
        let midnight = |day| {
            Local
                .with_ymd_and_hms(2026, 12, day, 0, 0, 0)
                .earliest()
                .unwrap()
                .with_timezone(&Utc)
        };
        let first = midnight(1);
        let next = midnight(2);
        let last = next - TimeDelta::microseconds(1);
        let mut resumed = run("resumed", "job", last, RunStatus::Failed);
        resumed.segment = 1;
        resumed.released = false;
        let mut pending = run("pending", "job", first, RunStatus::Failed);
        pending.released = false;
        for record in [
            pending,
            run("released", "job", last, RunStatus::Failed),
            resumed,
            run("no-changes", "job", last, RunStatus::NoChanges),
            run("next-day", "job", next, RunStatus::Failed),
        ] {
            store.save(&record, "recorded").unwrap();
        }
        let mut app = Dashboard {
            tab: Tab::History,
            history_filter: Some((None, 1)),
            ..Dashboard::default()
        };
        app.history_event(&paths, &change(PERIOD, json!("dates")))
            .await
            .unwrap();
        app.history_event(&paths, &change(DATES, json!(["2026-12-01", null])))
            .await
            .unwrap();
        app.history_event(&paths, &change(DATES, json!(["2026-12-01", "2026-12-01"])))
            .await
            .unwrap();
        assert_eq!(ids(&app), ["no-changes"]);
        assert_eq!(
            app.history_ui.main.criteria.period.label(),
            "Recorded on 2026-12-01"
        );
        app.history_event(&paths, &change("status", json!("failed")))
            .await
            .unwrap();
        assert_eq!(ids(&app), ["resumed"]);
        app.history_event(&paths, &change("action", json!("needs_action")))
            .await
            .unwrap();
        app.history_event(&paths, &change(AGENT, json!("not-started")))
            .await
            .unwrap();
        assert_eq!(ids(&app), ["pending"]);
        assert_eq!(app.selected(), "pending");
    }

    #[test]
    fn history_date_ranges_and_bounds_use_the_local_clock() {
        let now = at(13);
        let from = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        let through = NaiveDate::from_ymd_opt(2026, 12, 12).unwrap();
        let period = Period::dates(through, from).unwrap();
        assert_eq!(period.label(), "Recorded 2026-12-01 through 2026-12-12");
        let bounds = period.bounds().unwrap();
        let since = bounds.since.with_timezone(&Local);
        let until = bounds.until.with_timezone(&Local);
        assert_eq!(since.naive_local(), from.and_time(NaiveTime::MIN));
        assert_eq!(
            until.naive_local(),
            through.succ_opt().unwrap().and_time(NaiveTime::MIN)
        );
        assert_eq!(
            bounds.label(),
            format!(
                "{} to {}",
                since.format("%Y-%m-%d %H:%M:%S %:z"),
                until.format("%Y-%m-%d %H:%M:%S %:z")
            )
        );

        let mut app = Dashboard {
            tab: Tab::History,
            ..Dashboard::default()
        };
        app.history_ui.main.criteria.period = period;
        let view = View::new().main(app.history_view(ui::col(), now));
        let wire = view.regions()[0].unwrap().to_json();
        let scope = wire["c"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["p"]["key"] == "history-scope")
            .unwrap();
        let date = &scope["c"][1]["p"];
        assert_eq!(date["aria"], "History date range (local time)");
        assert_eq!(
            date["today"],
            now.with_timezone(&Local).date_naive().to_string()
        );
    }

    #[tokio::test]
    async fn insights_opens_the_counted_outcomes_in_its_selected_period() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let mut store = Store::open(&paths.database).unwrap();
        let report_end = at(17) + TimeDelta::nanoseconds(500);
        let microsecond = TimeDelta::microseconds(1);
        for (id, created) in [
            ("below-start", at(3)),
            ("boundary", at(3) + microsecond),
            ("at-report-end", at(17)),
            ("above-end", at(17) + microsecond),
        ] {
            store
                .save_event(
                    &run(id, "job", created, RunStatus::NoChanges),
                    "preflight",
                    RunEvent::PreflightEmpty,
                )
                .unwrap();
        }
        let mut resumed = run("unclassified", "job", at(16), RunStatus::NoChanges);
        store
            .save_event(&resumed, "preflight", RunEvent::PreflightEmpty)
            .unwrap();
        resumed.segment = 1;
        store.save(&resumed, "new reason not recorded").unwrap();

        let mut app = Dashboard {
            tab: Tab::Insights,
            ..Dashboard::default()
        };
        app.insights.refresh(&paths, report_end).unwrap();
        app.insights.change("period", "14");
        app.history_event(&paths, &click("insight-reason-preflight_empty"))
            .await
            .unwrap();
        assert_eq!(ids(&app), ["at-report-end", "boundary"]);
        app.clear_insight_history();
        app.history_event(&paths, &click("insight-reason-unclassified_no_changes"))
            .await
            .unwrap();
        assert_eq!(ids(&app), ["unclassified"]);
        app.clear_insight_history();
        app.insight_history(&paths, "job").await.unwrap();
        assert_eq!(ids(&app), ["at-report-end", "unclassified", "boundary"]);
    }

    #[tokio::test]
    async fn older_loads_continue_after_empty_batches_and_keep_matching_overflow() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let mut store = Store::open(&paths.database).unwrap();
        let rows = (FILTER_CHUNK * MAX_READS * 2 + PAGE_SIZE + 1) as i64;
        for i in 0..rows {
            let mut row = run(
                &format!("r{i}"),
                "job",
                at(1) + TimeDelta::seconds(i),
                RunStatus::Success,
            );
            row.prompt_submitted = i > PAGE_SIZE as i64;
            store.save(&row, "done").unwrap();
        }
        let mut app = Dashboard {
            tab: Tab::History,
            ..Dashboard::default()
        };
        app.history_event(&paths, &change(AGENT, json!("not-started")))
            .await
            .unwrap();
        assert!(ids(&app).is_empty());

        app.history_event(&paths, &click(MORE)).await.unwrap();
        assert!(ids(&app).is_empty());
        assert!(app.history_reading_older());
        app.history_event(&paths, &click(MORE)).await.unwrap();
        assert_eq!(
            ids(&app),
            (1..=PAGE_SIZE)
                .rev()
                .map(|i| format!("r{i}"))
                .collect::<Vec<_>>()
        );

        // The store is exhausted, but the last match still needs a UI page.
        app.history_event(&paths, &click(MORE)).await.unwrap();
        assert_eq!(
            ids(&app),
            (0..=PAGE_SIZE)
                .rev()
                .map(|i| format!("r{i}"))
                .collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn offline_first_use_does_not_create_a_database() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let mut app = Dashboard {
            tab: Tab::History,
            ..Dashboard::default()
        };
        app.refresh_history(&paths).await.unwrap();
        assert_eq!(app.history, json!([]));
        assert!(!paths.database.exists());
    }
}
