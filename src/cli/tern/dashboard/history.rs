use super::super::{
    Filters,
    attention::{ActionFilter, Category},
    facets::{StatusFilter, StatusScope, run_status},
    insights::{COUNT_HISTORY_PREFIX, PERIOD_HISTORY, REASON_HISTORY_PREFIX, reason_label},
    layout, lists, local_time_tz, workers,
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
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashSet, VecDeque},
    sync::Arc,
};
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
const CLEAR_PERIOD: &str = "clear-history-period";
const CLEAR_AGENT: &str = "clear-history-agent";
const CLEAR_REASON: &str = "clear-history-reason";

fn event_reasons() -> impl Iterator<Item = (&'static str, &'static str)> {
    OutcomeReason::ALL
        .into_iter()
        .filter(|&reason| reason != OutcomeReason::UnclassifiedNoChanges)
        .map(|reason| (reason.key(), reason_label(reason)))
        .chain([
            ("probe_started", "Probe started"),
            ("probe_passed", "Probe passed"),
            ("preflight_failed", "Preflight failed"),
            ("preflight_inconclusive", "Preflight inconclusive"),
            ("human_wait", "Waited for a reply"),
            ("merge_wait", "Waited for a merge"),
            ("pr_closed", "Pull request closed"),
            ("pr_reopened", "Pull request reopened"),
            ("usage_pulled_forward", "Pulled forward for usage"),
            ("follow_up_queued", "Follow-up queued"),
            ("loop_queued", "Loop run queued"),
            ("poll_queued", "Polling run queued"),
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
    Window(Bounds),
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
            Self::Relative(_, bounds)
            | Self::Dates { bounds, .. }
            | Self::Window(bounds)
            | Self::Insights(_, bounds) => Some(bounds),
        }
    }

    fn label(self) -> String {
        match self {
            Self::All => "All recorded runs".into(),
            Self::Relative(_, bounds) | Self::Window(bounds) => bounds.label(),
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
            Self::Window(_) => "Custom window",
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

#[derive(Clone, Copy, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Agent {
    #[default]
    All,
    Started,
    NotStarted,
}

impl Agent {
    const ALL: [Self; 3] = [Self::All, Self::Started, Self::NotStarted];

    fn option(self) -> (&'static str, &'static str) {
        match self {
            Self::All => ("", "Any"),
            Self::Started => ("started", "Started"),
            Self::NotStarted => ("not-started", "Not started"),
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
        matches!(self.period, Period::All) && !self.refined()
    }

    fn refined(&self) -> bool {
        self.event_reason.is_some() || self.agent != Agent::All
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum SavedPeriod {
    #[default]
    All,
    Relative {
        preset: String,
    },
    Dates {
        from: NaiveDate,
        through: NaiveDate,
    },
    Window {
        since: DateTime<Utc>,
        until: DateTime<Utc>,
    },
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    period: SavedPeriod,
    agent: Agent,
    reason: Option<String>,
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
    /// Keep a known repo or worker selectable when changing criteria hides its
    /// last row.
    repos: HashSet<String>,
    workers: HashSet<String>,
}

impl Listing {
    fn has_more(&self) -> bool {
        !self.pending.is_empty() || self.cursor.is_some()
    }

    fn restart(&mut self) {
        self.cursor = None;
        self.pending.clear();
        self.limit = 0;
        self.reading_older = false;
    }

    fn remember_facets(&mut self, runs: &[Value]) {
        for repo in runs.iter().filter_map(|run| run["repo"].as_str()) {
            if !repo.is_empty() && !self.repos.contains(repo) {
                self.repos.insert(repo.to_owned());
            }
        }
        for worker in runs.iter().flat_map(workers::names) {
            if !self.workers.contains(worker) {
                self.workers.insert(worker.to_owned());
            }
        }
    }
}

struct Subset {
    label: &'static str,
    reason: Option<OutcomeReason>,
    // The snapshot counted by Insights. An event of the same kind on an
    // earlier segment doesn't make a run part of a reason count.
    ids: HashSet<String>,
}

struct InsightHistory {
    listing: Listing,
    subset: Option<Arc<Subset>>,
    previous_history: Value,
    previous_updated: Option<DateTime<Local>>,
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

    fn subset(&self) -> Option<&Arc<Subset>> {
        self.insight
            .as_ref()
            .and_then(|insight| insight.subset.as_ref())
    }

    fn pinned_reason(&self) -> Option<OutcomeReason> {
        self.subset().and_then(|subset| subset.reason)
    }
}

struct Read {
    task: Option<String>,
    criteria: Criteria,
    statuses: StatusFilter,
    repo: String,
    worker: String,
    action: ActionFilter,
    trigger: String,
    subset: Option<Arc<Subset>>,
}

pub(super) struct Request {
    read: Read,
    mode: ReadMode,
}

enum ReadMode {
    Replace(usize),
    More {
        from_pending: usize,
        cursor: Option<String>,
        loaded: HashSet<String>,
    },
    Insight,
}

pub(super) struct Update {
    page: HistoryPage,
    apply: Apply,
}

enum Apply {
    Replace(usize),
    More {
        from_pending: usize,
        fetched: bool,
    },
    Insight {
        task: Option<String>,
        criteria: Criteria,
        subset: Option<Arc<Subset>>,
    },
}

impl Request {
    pub(super) async fn load(self, paths: &Paths) -> Result<Update> {
        let (page, apply) = match self.mode {
            ReadMode::Replace(limit) => (
                self.read.fetch(paths, limit, None, &HashSet::new()).await?,
                Apply::Replace(limit),
            ),
            ReadMode::More {
                from_pending,
                cursor,
                loaded,
            } => {
                let fetched = cursor.is_some();
                let page = if fetched {
                    self.read
                        .fetch(paths, PAGE_SIZE - from_pending, cursor, &loaded)
                        .await?
                } else {
                    HistoryPage::default()
                };
                (
                    page,
                    Apply::More {
                        from_pending,
                        fetched,
                    },
                )
            }
            ReadMode::Insight => (
                self.read
                    .fetch(paths, PAGE_SIZE, None, &HashSet::new())
                    .await?,
                Apply::Insight {
                    task: self.read.task,
                    criteria: self.read.criteria,
                    subset: self.read.subset,
                },
            ),
        };
        Ok(Update { page, apply })
    }
}

fn run_id(run: &Value) -> &str {
    run["id"].as_str().unwrap_or_default()
}

impl Read {
    async fn fetch(
        &self,
        paths: &Paths,
        limit: usize,
        cursor: Option<String>,
        known: &HashSet<String>,
    ) -> Result<HistoryPage> {
        let mut result = HistoryPage::default();
        if limit == 0
            || self
                .subset
                .as_ref()
                .is_some_and(|subset| subset.ids.is_empty())
        {
            return Ok(result);
        }
        let Some(mut statuses) = self.statuses.query_statuses() else {
            return Ok(result);
        };
        let bounds = self.criteria.period.bounds();
        let pinned_reason = self.subset.as_ref().and_then(|subset| subset.reason);
        let reason = match pinned_reason {
            Some(OutcomeReason::UnclassifiedNoChanges) => {
                if !statuses.is_empty() && !statuses.contains(&RunStatus::NoChanges) {
                    return Ok(result);
                }
                statuses.clear();
                statuses.push(RunStatus::NoChanges);
                None
            }
            Some(reason) => Some(reason.key()),
            None => self.criteria.event_reason,
        };
        let mut query = HistoryQuery {
            task_id: self.task.clone(),
            since: bounds.map(|bounds| bounds.since),
            until: bounds.map(|bounds| bounds.until),
            statuses,
            reason: reason.map(str::to_owned),
            agent_started: matches!(self.criteria.agent, Agent::Started),
            unreleased: !matches!(
                self.action,
                ActionFilter::All | ActionFilter::Category(Category::Released)
            ),
            cursor,
            ..HistoryQuery::default()
        };
        let needs_run_data = self.statuses.needs_run_data();
        let post_filter = self.subset.is_some()
            || self.action != ActionFilter::All
            || !self.trigger.is_empty()
            || !self.repo.is_empty()
            || !self.worker.is_empty()
            || needs_run_data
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
                    && (self.repo.is_empty() || run["repo"].as_str() == Some(self.repo.as_str()))
                    && workers::matches(run, &self.worker)
                    && (!needs_run_data
                        || self
                            .statuses
                            .matches_run(run, run["status"].as_str().and_then(run_status)))
                    && self.criteria.agent.matches(run)
                    && self.action.matches(run)
                    && lists::matches_trigger(run, &self.trigger)
                    && self
                        .subset
                        .as_ref()
                        .is_none_or(|subset| subset.ids.contains(id))
            }));
            if self
                .subset
                .as_ref()
                .is_some_and(|subset| result.runs.len() + known.len() == subset.ids.len())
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
        if let Some(task) = self.history_task.as_deref() {
            return (Some(task), PAGE_SIZE);
        }
        self.history_filter
            .as_ref()
            .map_or((None, PAGE_SIZE), |(task, limit)| (task.as_deref(), *limit))
    }

    fn history_read(&self, criteria: Criteria) -> Read {
        let filters = self.filter();
        Read {
            task: self.history_start().0.map(str::to_owned),
            criteria,
            statuses: filters.statuses.clone(),
            repo: filters.repo.clone(),
            worker: filters.worker.clone(),
            action: filters.action,
            trigger: filters.trigger.clone(),
            subset: self.history_ui.subset().cloned(),
        }
    }

    fn replace_history(&mut self, mut page: HistoryPage, limit: usize) {
        let listing = self.history_ui.listing_mut();
        listing.remember_facets(&page.runs);
        let pending = page.runs.split_off(limit.min(page.runs.len()));
        self.history = Value::Array(page.runs);
        listing.cursor = page.next_cursor;
        listing.pending = pending.into();
        listing.limit = limit;
    }

    pub(super) fn history_reading_older(&self) -> bool {
        self.history_ui.listing().reading_older
    }

    /// User-set criteria, excluding the period and subset pinned by Insights.
    pub(super) fn history_scope_active(&self) -> bool {
        let criteria = self.history_ui.listing().criteria;
        if self.history_ui.insight.is_some() {
            criteria.refined()
        } else {
            !criteria.is_default() || self.history_ui.date_start.is_some()
        }
    }

    pub(super) fn restart_history(&mut self) {
        self.history_ui.listing_mut().restart();
    }

    pub(super) fn clear_history_scope(&mut self) -> bool {
        if !self.history_scope_active() {
            return false;
        }
        let insight = self.history_ui.insight.is_some();
        let listing = self.history_ui.listing_mut();
        listing.criteria = Criteria {
            period: if insight {
                listing.criteria.period
            } else {
                Period::All
            },
            ..Criteria::default()
        };
        listing.restart();
        if !insight {
            self.history_ui.date_start = None;
        }
        true
    }

    pub(super) fn set_history_window(&mut self, since: DateTime<Utc>, until: DateTime<Utc>) {
        self.history_ui.main.criteria.period = Period::Window(Bounds { since, until });
    }

    pub(super) fn history_settings(&self) -> Value {
        let criteria = self.history_ui.main.criteria;
        let period = match criteria.period {
            Period::All | Period::Insights(..) => SavedPeriod::All,
            Period::Relative(preset, _) => SavedPeriod::Relative {
                preset: preset.key.into(),
            },
            Period::Dates { from, through, .. } => SavedPeriod::Dates { from, through },
            Period::Window(Bounds { since, until }) => SavedPeriod::Window { since, until },
        };
        json!(Settings {
            period,
            agent: criteria.agent,
            reason: criteria.event_reason.map(str::to_owned),
        })
    }

    pub(super) fn apply_history_settings(&mut self, state: &Value) -> Result<()> {
        let settings = Settings::deserialize(state)?;
        let period = match settings.period {
            SavedPeriod::All => Period::All,
            SavedPeriod::Relative { preset } => {
                let choice = PRESETS
                    .into_iter()
                    .find(|choice| choice.key == preset)
                    .ok_or_else(|| eyre!("Unknown history period: {preset}"))?;
                Period::relative(choice, Utc::now())
            }
            SavedPeriod::Dates { from, through } => Period::dates(from, through)?,
            SavedPeriod::Window { since, until } => {
                if since >= until {
                    return Err(eyre!("History window must end after it starts"));
                }
                Period::Window(Bounds { since, until })
            }
        };
        let event_reason = settings
            .reason
            .as_deref()
            .map(|key| {
                event_reasons()
                    .find_map(|(reason, _)| (reason == key).then_some(reason))
                    .ok_or_else(|| eyre!("Unknown history event reason: {key}"))
            })
            .transpose()?;
        let listing = &mut self.history_ui.main;
        listing.criteria = Criteria {
            period,
            agent: settings.agent,
            event_reason,
        };
        listing.restart();
        self.history_ui.date_start = None;
        Ok(())
    }

    pub(super) fn history_refresh(&self) -> Option<Request> {
        if self.loaded_filter.is_some() {
            return None;
        }
        let listing = self.history_ui.listing();
        Some(Request {
            read: self.history_read(listing.criteria),
            mode: ReadMode::Replace(listing.limit.max(self.history_start().1)),
        })
    }

    fn more_history(&mut self, paths: &Paths) {
        let listing = self.history_ui.listing();
        if !listing.has_more() {
            return;
        }
        let from_pending = PAGE_SIZE.min(listing.pending.len());
        let cursor = if from_pending < PAGE_SIZE {
            listing.cursor.clone()
        } else {
            None
        };
        let loaded = if cursor.is_some() {
            self.runs()
                .iter()
                .chain(&listing.pending)
                .map(|run| run_id(run).to_owned())
                .collect()
        } else {
            HashSet::new()
        };
        self.error = None;
        self.request_history(
            paths,
            Request {
                read: self.history_read(listing.criteria),
                mode: ReadMode::More {
                    from_pending,
                    cursor,
                    loaded,
                },
            },
            false,
        );
    }

    /// Merge data into the current view. Paging extends a snapshot without
    /// changing when its first page was read.
    pub(super) fn apply_history(&mut self, update: Update) -> bool {
        let Update { mut page, apply } = update;
        let replaced = match apply {
            Apply::Replace(limit) => {
                self.replace_history(page, limit);
                true
            }
            Apply::More {
                from_pending,
                fetched,
            } => {
                if let Value::Array(runs) = &mut self.history {
                    let listing = self.history_ui.listing_mut();
                    runs.extend(listing.pending.drain(..from_pending));
                    if fetched {
                        let needed = PAGE_SIZE - from_pending;
                        listing.remember_facets(&page.runs);
                        listing.pending = page.runs.split_off(needed.min(page.runs.len())).into();
                        runs.append(&mut page.runs);
                        listing.cursor = page.next_cursor;
                    }
                    listing.limit = listing.limit.max(runs.len());
                    listing.reading_older = true;
                }
                false
            }
            Apply::Insight {
                task,
                criteria,
                subset,
            } => {
                if let Some(task) = &task {
                    self.filter_mut().selected.clone_from(task);
                }
                // Reason and all-task drilldowns also get independent search and selection.
                self.insight_task = Some(task.unwrap_or_default());
                self.insight_filter = Filters::default();
                self.history_ui.insight = Some(InsightHistory {
                    listing: Listing {
                        criteria,
                        ..Listing::default()
                    },
                    subset,
                    previous_history: std::mem::take(&mut self.history),
                    previous_updated: self.updated,
                });
                self.replace_history(page, PAGE_SIZE);
                self.clear_feedback();
                true
            }
        };
        self.move_by(0);
        replaced
    }

    pub(super) fn history_view(&self, mut page: ui::Col<()>, now: DateTime<Utc>) -> ui::Col<()> {
        let listing = self.history_ui.listing();
        let criteria = listing.criteria;
        let snapshot = self.loaded_filter.is_some();
        let mut scope = layout::toolbar().key("history-scope");
        let mut chips = Vec::new();
        if !snapshot {
            if self.insight_task.is_none() {
                if let Some(task) = self.history_task.as_deref() {
                    chips.push(layout::chip("clear-history-task", &format!("Task: {task}")));
                }
                scope = scope.child(criteria.period.selector());
                match criteria.period {
                    Period::Relative(preset, _) => {
                        chips.push(layout::chip(CLEAR_PERIOD, preset.label));
                        scope = scope.child(
                            ui::button("Move window to now")
                                .key(NEW_WINDOW)
                                .icon(ui::Icon::Clock)
                                .on_click(()),
                        );
                    }
                    Period::Dates { from, through, .. } => {
                        chips.push(layout::chip(CLEAR_PERIOD, &criteria.period.label()));
                        let value = match self.history_ui.date_start {
                            Some(first) => ui::DateValue::Range(first.to_string(), None),
                            None => {
                                ui::DateValue::Range(from.to_string(), Some(through.to_string()))
                            }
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
                            page =
                                page.child(ui::text("Pick an end date to apply").tone(Tone::Muted));
                        }
                    }
                    Period::Window(_) => chips.push(layout::chip(CLEAR_PERIOD, "Custom window")),
                    Period::All | Period::Insights(..) => (),
                }
            }
            let (agent, label) = criteria.agent.option();
            scope = scope.child(
                ui::select()
                    .key(AGENT)
                    .label("Agent")
                    .size(ui::Size::Sm)
                    .value(agent)
                    .options(Agent::ALL.map(|option| {
                        let (key, label) = option.option();
                        SelectOption::new(key, label)
                    })),
            );
            if criteria.agent != Agent::All {
                chips.push(layout::chip(CLEAR_AGENT, &format!("Agent: {label}")));
            }
            if self.history_ui.pinned_reason().is_none() {
                scope = scope.child(
                    ui::select()
                        .key(REASON)
                        .label("Event reason")
                        .size(ui::Size::Sm)
                        .title("Runs with a recorded event of this kind")
                        .value(criteria.event_reason.unwrap_or_default())
                        .options(
                            std::iter::once(SelectOption::new("", "Any"))
                                .chain(
                                    event_reasons()
                                        .map(|(key, label)| SelectOption::new(key, label)),
                                )
                                .collect::<Vec<_>>(),
                        ),
                );
                if let Some(key) = criteria.event_reason
                    && let Some((_, label)) = event_reasons().find(|(reason, _)| *reason == key)
                {
                    chips.push(layout::chip(CLEAR_REASON, label));
                }
            }
        }
        let task = self.history_start().0;
        if snapshot || !matches!(criteria.period, Period::All) || task.is_some() {
            let mut label = if snapshot {
                let mut label = "Loaded history snapshot".to_owned();
                if !matches!(criteria.period, Period::All) {
                    label.push_str(" · ");
                    label.push_str(&criteria.period.label());
                }
                label
            } else {
                criteria.period.label()
            };
            if let Some(task) = task {
                label.push_str(" · ");
                label.push_str(task);
            }
            if let Some(subset) = self.history_ui.subset() {
                label.push_str(" · ");
                label.push_str(subset.label);
            }
            page = page.child(ui::text(label).tone(Tone::Muted));
        }
        // In a loaded drilldown only what the snapshot holds can match.
        let repos = listing.repos.iter().map(String::as_str);
        let workers = listing.workers.iter().map(String::as_str);
        let facets = lists::RunFacets::new(
            self.runs(),
            self.filter(),
            repos.filter(|_| !snapshot),
            workers
                .chain(workers::known(&self.status))
                .filter(|_| !snapshot),
        );
        let page = lists::history(page, scope, chips, facets, self.runs(), self.filter(), now);
        if !snapshot && listing.has_more() {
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

    pub(super) fn insight_history(&mut self, paths: &Paths, task: &str) {
        self.open_insight_history(paths, Some(task), None);
    }

    fn open_insight_history(&mut self, paths: &Paths, task: Option<&str>, subset: Option<Subset>) {
        let Some((days, [start, end])) = self.insights.history_period() else {
            return;
        };
        let criteria = Criteria {
            period: Period::Insights(days, Bounds::through(start, end)),
            ..Criteria::default()
        };
        self.request_history(
            paths,
            Request {
                read: Read {
                    task: task.map(str::to_owned),
                    criteria,
                    statuses: StatusFilter::All,
                    repo: String::new(),
                    worker: String::new(),
                    action: ActionFilter::All,
                    trigger: String::new(),
                    subset: subset.map(Arc::new),
                },
                mode: ReadMode::Insight,
            },
            true,
        );
    }

    pub(super) fn history_event(&mut self, paths: &Paths, event: &Event) -> Result<bool> {
        let (key, value) = match event {
            Event::Action(action) if action.act == "click" => (&action.id, None),
            Event::Change(change) => (&change.id, Some(&change.value)),
            _ => return Ok(false),
        };
        let key = key.rsplit('.').next().unwrap_or_default();
        if self.tab == Tab::Insights && self.insight_task.is_none() {
            if value.is_none() {
                if key == PERIOD_HISTORY {
                    self.open_insight_history(paths, None, None);
                    return Ok(true);
                }
                let subset = key
                    .strip_prefix(REASON_HISTORY_PREFIX)
                    .and_then(|key| self.insights.history_reason(key))
                    .map(|reason| Subset {
                        label: reason_label(reason),
                        reason: Some(reason),
                        ids: self
                            .insights
                            .reason_ids(reason)
                            .map(str::to_owned)
                            .collect(),
                    })
                    .or_else(|| {
                        let metric = key.strip_prefix(COUNT_HISTORY_PREFIX)?;
                        let (label, ids) = self.insights.count_runs(metric)?;
                        Some(Subset {
                            label,
                            reason: None,
                            ids,
                        })
                    });
                if let Some(subset) = subset {
                    self.open_insight_history(paths, None, Some(subset));
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        let snapshot = self.loaded_filter.is_some();
        if key == MORE && value.is_none() {
            if !snapshot {
                self.more_history(paths);
            }
            return Ok(true);
        }
        let mut read = self.history_read(self.history_ui.listing().criteria);
        let criteria = &mut read.criteria;
        let mut period_changed = false;
        match (key, value) {
            (CLEAR_PERIOD, None) if !snapshot && self.insight_task.is_none() => {
                criteria.period = Period::All;
                period_changed = true;
            }
            (NEW_WINDOW, None) if !snapshot && self.insight_task.is_none() => {
                let Period::Relative(preset, _) = criteria.period else {
                    return Ok(true);
                };
                criteria.period = Period::relative(preset, Utc::now());
                period_changed = true;
            }
            (PERIOD, Some(value)) if !snapshot && self.insight_task.is_none() => {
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
            (DATES, Some(value))
                if !snapshot && matches!(criteria.period, Period::Dates { .. }) =>
            {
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
            (CLEAR_REASON, None) if !snapshot && self.history_ui.pinned_reason().is_none() => {
                criteria.event_reason = None;
            }
            (REASON, Some(value)) if !snapshot && self.history_ui.pinned_reason().is_none() => {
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
            (CLEAR_AGENT, None) if !snapshot => criteria.agent = Agent::All,
            (AGENT, Some(value)) if !snapshot => {
                let Some(agent) = Agent::ALL
                    .into_iter()
                    .find(|agent| value.as_str() == Some(agent.option().0))
                else {
                    return Ok(true);
                };
                criteria.agent = agent;
            }
            ("clear-trigger", None) => read.trigger.clear(),
            ("trigger", Some(Value::String(trigger))) => read.trigger.clone_from(trigger),
            ("clear-action", None) => read.action = ActionFilter::All,
            ("action", Some(value)) => {
                let Some(selected) = value.as_str().and_then(ActionFilter::from_key) else {
                    return Ok(true);
                };
                read.action = selected;
            }
            ("repo", Some(value)) => {
                let Some(path) = value.as_str() else {
                    return Ok(true);
                };
                path.clone_into(&mut read.repo);
            }
            ("clear-repo", None) => read.repo.clear(),
            ("worker", Some(value)) => {
                let Some(worker) = value.as_str() else {
                    return Ok(true);
                };
                worker.clone_into(&mut read.worker);
            }
            ("clear-worker", None) => read.worker.clear(),
            _ if StatusScope::History.handles(key) => {
                if !read.statuses.event(StatusScope::History, event)
                    || read.statuses == self.filter().statuses
                {
                    return Ok(true);
                }
            }
            _ => return Ok(false),
        }
        let filters = self.filter_mut();
        filters.statuses.clone_from(&read.statuses);
        filters.repo.clone_from(&read.repo);
        filters.worker.clone_from(&read.worker);
        filters.action = read.action;
        filters.trigger.clone_from(&read.trigger);
        if !snapshot {
            let limit = self.history_start().1;
            let listing = self.history_ui.listing_mut();
            listing.criteria = read.criteria;
            listing.restart();
            self.request_history(
                paths,
                Request {
                    read,
                    mode: ReadMode::Replace(limit),
                },
                false,
            );
        } else {
            self.reads.cancel_target();
        }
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
            self.updated = insight.previous_updated;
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

    async fn reload_history(app: &mut Dashboard, paths: &Paths) {
        app.reload(paths);
        app.finish_read(paths).await;
    }

    async fn history_event(app: &mut Dashboard, paths: &Paths, event: Event) -> Result<bool> {
        let handled = app.history_event(paths, &event)?;
        app.finish_read(paths).await;
        Ok(handled)
    }

    #[tokio::test]
    async fn polling_filter_reaches_beyond_the_first_history_page() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let mut store = Store::open(&paths.database).unwrap();
        let mut polled = launched("polled", "job", at(1), 60);
        polled.polled = true;
        store.save(&polled, "done").unwrap();
        for i in 0..PAGE_SIZE {
            store
                .save(&launched(&format!("regular-{i}"), "job", at(2), 60), "done")
                .unwrap();
        }
        let mut app = Dashboard {
            tab: Tab::History,
            ..Default::default()
        };
        reload_history(&mut app, &paths).await;
        assert!(!ids(&app).contains(&"polled"));
        assert!(
            history_event(&mut app, &paths, change("trigger", json!("Polling")))
                .await
                .unwrap()
        );
        assert_eq!(ids(&app), ["polled"]);
        assert!(
            history_event(&mut app, &paths, click("clear-trigger"))
                .await
                .unwrap()
        );
        assert_eq!(ids(&app).len(), PAGE_SIZE);
    }

    #[tokio::test]
    async fn reset_refetches_history_after_each_store_filter() {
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
        reload_history(&mut app, &paths).await;
        let everything = ["closed", "old", "recent"];
        assert_eq!(sorted_ids(&app), everything);
        let reset = || tern_sdk::Input::Event(click("reset-filters"));

        for (key, value, expected) in [
            (PERIOD, json!("24h"), vec!["closed", "recent"]),
            (AGENT, json!("started"), vec!["recent"]),
            (REASON, json!("preflight_unchanged"), vec!["closed"]),
        ] {
            assert!(
                history_event(&mut app, &paths, change(key, value))
                    .await
                    .unwrap()
            );
            assert_eq!(sorted_ids(&app), expected, "{key} narrows the store query");
            assert!(app.history_scope_active() && app.has_active_filters());

            // Rows added after filtering prove Reset reads the store again.
            let extra = format!("extra-{key}");
            store
                .save(
                    &run(&extra, "job", now - TimeDelta::days(5), RunStatus::Skipped),
                    "done",
                )
                .unwrap();
            assert!(app.handle(&paths, reset()).await.unwrap());
            app.finish_read(&paths).await;
            assert!(!app.history_scope_active(), "{key} is reset");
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
        history_event(&mut app, &paths, change(PERIOD, json!("dates")))
            .await
            .unwrap();
        let today = now.with_timezone(&Local).date_naive().to_string();
        history_event(&mut app, &paths, change(DATES, json!([today])))
            .await
            .unwrap();
        assert!(app.history_ui.date_start.is_some());
        assert!(app.handle(&paths, reset()).await.unwrap());
        assert!(app.history_ui.date_start.is_none() && !app.history_scope_active());
        assert!(matches!(app.history_ui.main.criteria.period, Period::All));
    }

    #[test]
    fn history_shows_loaded_stats_above_the_filters() {
        let app = Dashboard {
            tab: Tab::History,
            history: json!([{"id": "queued", "task_id": "nightly-backup", "status": "queued"}]),
            ..Dashboard::default()
        };
        let view = View::new().main(app.history_view(ui::col(), at(13)));
        let wire = view.regions()[0].unwrap().to_json();
        let children = wire["c"].as_array().unwrap();
        let position = |predicate: fn(&Value) -> bool| children.iter().position(predicate).unwrap();
        let stats = position(|child| child["p"]["key"] == "summary");
        let search = position(|child| child["p"]["key"] == "filters");
        let results = position(|child| child["k"] == "table");

        assert!(stats < search && search < results);
        assert!(node_with_key(&children[search], "history-period").is_some());
        assert!(
            view.plain(240)
                .contains("Loaded: 1 (Search & stats cover loaded runs)")
        );
    }

    fn node_with_key<'a>(node: &'a Value, key: &str) -> Option<&'a Value> {
        if node["p"]["key"] == key {
            return Some(node);
        }
        node["c"]
            .as_array()?
            .iter()
            .find_map(|child| node_with_key(child, key))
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
        reload_history(&mut app, &paths).await;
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

        history_event(&mut app, &paths, click(MORE)).await.unwrap();
        assert_eq!(ids(&app), ["newest", "wanted"]);
        assert_eq!(app.selected(), "wanted");
        history_event(&mut app, &paths, click(MORE)).await.unwrap();
        reload_history(&mut app, &paths).await;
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
        history_event(&mut app, &paths, change(PERIOD, json!("dates")))
            .await
            .unwrap();
        history_event(&mut app, &paths, change(DATES, json!(["2026-12-01", null])))
            .await
            .unwrap();
        history_event(
            &mut app,
            &paths,
            change(DATES, json!(["2026-12-01", "2026-12-01"])),
        )
        .await
        .unwrap();
        assert_eq!(ids(&app), ["no-changes"]);
        assert_eq!(
            app.history_ui.main.criteria.period.label(),
            "Recorded on 2026-12-01"
        );
        history_event(&mut app, &paths, change("status", json!("failed")))
            .await
            .unwrap();
        assert_eq!(ids(&app), ["resumed"]);
        history_event(&mut app, &paths, change("action", json!("needs_action")))
            .await
            .unwrap();
        history_event(&mut app, &paths, change(AGENT, json!("not-started")))
            .await
            .unwrap();
        assert_eq!(ids(&app), ["pending"]);
        assert_eq!(app.selected(), "pending");
    }

    #[tokio::test]
    async fn history_fetches_all_selected_statuses_and_matches_repo_paths_exactly() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let mut store = Store::open(&paths.database).unwrap();
        for (index, (id, repo, status)) in [
            ("left-timeout", "/left/repo", RunStatus::TimedOut),
            ("left-failure", "/left/repo", RunStatus::Failed),
            ("right-timeout", "/right/repo", RunStatus::TimedOut),
            ("latest", "/left/repo", RunStatus::Success),
        ]
        .into_iter()
        .enumerate()
        {
            let mut row = run(id, "job", at(13) + TimeDelta::seconds(index as i64), status);
            row.repo = repo.into();
            store.save(&row, "recorded").unwrap();
        }
        let mut app = Dashboard {
            tab: Tab::History,
            history_filter: Some((None, 1)),
            ..Dashboard::default()
        };
        reload_history(&mut app, &paths).await;
        assert_eq!(ids(&app), ["latest"]);
        for (key, value) in [
            ("repo", "/left/repo"),
            ("status", "toggle:failed"),
            ("status", "toggle:timed_out"),
        ] {
            history_event(&mut app, &paths, change(key, json!(value)))
                .await
                .unwrap();
        }
        assert_eq!(ids(&app), ["left-failure"]);
        history_event(&mut app, &paths, click(MORE)).await.unwrap();
        assert_eq!(ids(&app), ["left-failure", "left-timeout"]);
        history_event(&mut app, &paths, click("clear-run-status-failed"))
            .await
            .unwrap();
        assert_eq!(ids(&app), ["left-timeout"]);
        history_event(&mut app, &paths, click("clear-repo"))
            .await
            .unwrap();
        assert_eq!(ids(&app), ["right-timeout"]);
    }

    #[tokio::test]
    async fn the_worker_filter_reads_past_the_loaded_runs_and_resets() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let mut store = Store::open(&paths.database).unwrap();
        for (index, (id, worker)) in [
            ("lent", Some("studio")),
            ("unrecorded", None),
            ("latest", Some("mini")),
        ]
        .into_iter()
        .enumerate()
        {
            let at = at(13) + TimeDelta::seconds(index as i64);
            let mut row = run(id, "job", at, RunStatus::Success);
            row.worker_id = worker.map(str::to_owned);
            store.save(&row, "recorded").unwrap();
        }
        let mut app = Dashboard {
            tab: Tab::History,
            history_filter: Some((None, 1)),
            ..Dashboard::default()
        };
        reload_history(&mut app, &paths).await;
        assert_eq!(ids(&app), ["latest"]);
        for (worker, expected) in [("studio", "lent"), (workers::UNRECORDED, "unrecorded")] {
            history_event(&mut app, &paths, change("worker", json!(worker)))
                .await
                .unwrap();
            assert_eq!(ids(&app), [expected]);
        }
        history_event(&mut app, &paths, click("clear-worker"))
            .await
            .unwrap();
        assert_eq!(ids(&app), ["latest"]);

        app.filter_mut().worker = "studio".into();
        assert!(app.has_active_filters());
        app.clear_list_filters(&paths);
        assert!(app.filter().worker.is_empty() && !app.has_active_filters());
    }

    #[tokio::test]
    async fn loaded_history_drill_can_refine_but_not_replace_or_extend_its_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let mut app = Dashboard {
            tab: Tab::History,
            history: json!([
                {"id": "wanted", "status": "failed", "repo": "/a/repo"},
                {"id": "other", "status": "failed", "repo": "/b/repo"},
            ]),
            loaded_filter: Some(Filters::default()),
            ..Dashboard::default()
        };
        app.history_ui
            .main
            .pending
            .push_back(json!({"id": "older"}));

        history_event(&mut app, &paths, change("repo", json!("/a/repo")))
            .await
            .unwrap();
        assert_eq!(
            lists::visible_runs(app.runs(), app.filter())
                .map(run_id)
                .collect::<Vec<_>>(),
            ["wanted"]
        );
        history_event(&mut app, &paths, click(MORE)).await.unwrap();
        reload_history(&mut app, &paths).await;
        assert_eq!(ids(&app), ["wanted", "other"]);
    }

    #[test]
    fn named_history_settings_restart_paging_without_replacing_loaded_rows() {
        let mut app = Dashboard {
            history: json!([{"id": "loaded"}]),
            ..Dashboard::default()
        };
        let date = |day| at(day).date_naive();
        app.history_ui.main.criteria = Criteria {
            period: Period::dates(date(3), date(7)).unwrap(),
            event_reason: Some("preflight_unchanged"),
            agent: Agent::NotStarted,
        };
        let saved = app.history_settings();
        let listing = &mut app.history_ui.main;
        listing.criteria = Criteria::default();
        listing.cursor = Some("older".into());
        listing.pending.push_back(json!({"id": "pending"}));
        listing.reading_older = true;
        listing.limit = 40;
        app.history_ui.date_start = Some(date(1));

        app.apply_history_settings(&saved).unwrap();
        assert_eq!(app.history_settings(), saved);
        assert!(!app.history_ui.main.has_more() && !app.history_reading_older());
        assert_eq!(app.history_ui.main.limit, 0);
        assert!(app.history_ui.date_start.is_none());
        assert_eq!(app.history, json!([{"id": "loaded"}]));

        let mut invalid = saved.clone();
        invalid["reason"] = json!("nonexistent");
        assert!(app.apply_history_settings(&invalid).is_err());
        assert_eq!(app.history_settings(), saved);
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
        let date = &node_with_key(&wire, DATES).unwrap()["p"];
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
        history_event(&mut app, &paths, click("insight-reason-preflight_empty"))
            .await
            .unwrap();
        assert_eq!(ids(&app), ["at-report-end", "boundary"]);
        app.clear_insight_history();
        history_event(
            &mut app,
            &paths,
            click("insight-reason-unclassified_no_changes"),
        )
        .await
        .unwrap();
        assert_eq!(ids(&app), ["unclassified"]);
        app.clear_insight_history();
        history_event(&mut app, &paths, click("insight-count-no-changes"))
            .await
            .unwrap();
        assert_eq!(ids(&app), ["at-report-end", "unclassified", "boundary"]);
        app.clear_insight_history();
        app.insight_history(&paths, "job");
        app.finish_read(&paths).await;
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
        history_event(&mut app, &paths, change(AGENT, json!("not-started")))
            .await
            .unwrap();
        assert!(ids(&app).is_empty());

        history_event(&mut app, &paths, click(MORE)).await.unwrap();
        assert!(ids(&app).is_empty());
        assert!(app.history_reading_older());
        history_event(&mut app, &paths, click(MORE)).await.unwrap();
        assert_eq!(
            ids(&app),
            (1..=PAGE_SIZE)
                .rev()
                .map(|i| format!("r{i}"))
                .collect::<Vec<_>>()
        );

        // The store is exhausted, but the last match still needs a UI page.
        history_event(&mut app, &paths, click(MORE)).await.unwrap();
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
        reload_history(&mut app, &paths).await;
        assert_eq!(app.history, json!([]));
        assert!(!paths.database.exists());
    }
}
