//! Calendar dates are local. Occurrences and recorded intervals keep their UTC
//! identities even where the clock repeats or an interval spans several days.

mod clock;
mod facets;
mod layout;
mod preferences;
#[cfg(test)]
mod tests;
mod view;

use super::{Effect, Estimate, Estimates, Filters, Origin, scan_task, span};
use crate::cli::{task_store, tern::status_label};
use crate::model::{Override, RunStatus, Task};
use crate::store::timeline::CalendarRun;
use crate::{config::Config, paths::Paths};
use chrono::{DateTime, Datelike, Local, NaiveDate, TimeDelta, Timelike, Utc};
use clock::{Slice, Week};
use facets::Facets;
use layout::{Rows, Scale, Zoom};
use preferences::{Colour, Hours, Period, Preferences, Window};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    ops::{ControlFlow, Range},
    path::PathBuf,
    rc::Rc,
};
use tern_sdk::{Event, Key};

const PAGE: usize = 80;
const WEEK_COLS: u32 = 112;
const THREE_COLS: u32 = 64;

// Tern dates are four-digit civil dates. These bounds also leave room to
// project a calendar boundary into UTC in any offset.
const FIRST_DATE: NaiveDate = NaiveDate::from_ymd_opt(1, 1, 1).unwrap();
const LAST_DATE: NaiveDate = NaiveDate::from_ymd_opt(9999, 12, 31).unwrap();

/// One definition per recurring task, replacement, or recorded segment. A
/// minutely rule doesn't need thousands of copies of its task and repository.
struct Source {
    task: String,
    repo: PathBuf,
    /// The machine that executed a run, or that a plan would run on now.
    worker: Option<String>,
    kind: Kind,
}

enum Kind {
    Plan {
        origin: Origin,
        reason: Option<String>,
        estimate: Option<Estimate>,
        /// Another machine comes first; which one executes the run is only
        /// known when it starts.
        prefers: bool,
    },
    Run {
        id: String,
        segment: u32,
        label: String,
        status: RunStatus,
        running: bool,
    },
}

impl Source {
    fn plan(
        task: &Task,
        estimate: Option<Estimate>,
        change: Option<&Override>,
        own: Option<&str>,
    ) -> Rc<Self> {
        // Without a worker_id this machine lends nothing.
        let worker = own.map(|own| task.workers.first().map_or(own, String::as_str));
        Rc::new(Self {
            task: task.id.clone(),
            repo: task.repo.clone(),
            worker: worker.map(str::to_owned),
            kind: Kind::Plan {
                origin: change.map_or(Origin::Regular, |o| {
                    Origin::of(o.source_run.as_deref(), o.usage_deferred)
                }),
                reason: change.and_then(|o| o.reason.clone()),
                estimate,
                prefers: worker != own,
            },
        })
    }

    fn label(&self) -> &str {
        match &self.kind {
            Kind::Plan {
                origin: Origin::Regular,
                ..
            } => "Scheduled",
            Kind::Plan { origin, .. } => origin.label(),
            Kind::Run {
                running: true,
                status,
                ..
            } if status.holds_slot() => "Running",
            Kind::Run { label, .. } => label,
        }
    }

    fn matches(&self, filters: &Filters) -> bool {
        filters.matches([
            self.task.as_str(),
            self.repo.to_str().unwrap_or_default(),
            self.worker.as_deref().unwrap_or_default(),
            self.label(),
        ])
    }

    fn worker_label(&self) -> &str {
        self.worker.as_deref().unwrap_or(NO_WORKER)
    }
}

/// Runs from before machines had an ID.
const NO_WORKER: &str = "Not recorded";

struct Entry {
    id: String,
    source: Rc<Source>,
    /// Original occurrence or segment start, not the clipped date boundary.
    at: DateTime<Utc>,
    slice: Slice,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Subset {
    Failures,
    Success,
    Warnings,
    Skipped,
    Due,
}

impl Subset {
    const ALL: [Self; 5] = [
        Self::Failures,
        Self::Success,
        Self::Warnings,
        Self::Skipped,
        Self::Due,
    ];

    fn key(self) -> &'static str {
        match self {
            Self::Failures => "fail",
            Self::Success => "ok",
            Self::Warnings => "warn",
            Self::Skipped => "skip",
            Self::Due => "due",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Failures => "Failure history",
            Self::Success => "Success history",
            Self::Warnings => "Warning history",
            Self::Skipped => "Skipped history",
            Self::Due => "Scheduled occurrences",
        }
    }
}

impl Entry {
    fn subset(&self) -> Option<Subset> {
        match self.source.kind {
            Kind::Run { status, .. } => match status {
                RunStatus::Failed | RunStatus::TimedOut => Some(Subset::Failures),
                RunStatus::Success => Some(Subset::Success),
                RunStatus::Attention
                | RunStatus::Interrupted
                | RunStatus::Unknown
                | RunStatus::Missed => Some(Subset::Warnings),
                RunStatus::Skipped => Some(Subset::Skipped),
                _ => None,
            },
            Kind::Plan { .. } if self.slice.start == self.at => Some(Subset::Due),
            Kind::Plan { .. } => None,
        }
    }

    fn seconds(&self) -> f64 {
        (self.slice.end - self.slice.start).as_seconds_f64()
    }

    fn duration(&self) -> String {
        match &self.source.kind {
            Kind::Plan {
                estimate: Some(e), ..
            } if e.duration() > 0. => format!("Est. {}", span(e.duration())),
            Kind::Plan {
                estimate: Some(_), ..
            } => "No launches".into(),
            Kind::Plan { estimate: None, .. } => "No estimate".into(),
            Kind::Run {
                status: RunStatus::Skipped | RunStatus::Missed,
                ..
            } => String::new(),
            Kind::Run { .. } => span(self.seconds()),
        }
    }
}

#[derive(Default)]
struct Day {
    entries: Vec<Entry>,
    /// Indices in wall-clock order, shared by the grid, the agenda and keys.
    visible: Vec<usize>,
}

impl Day {
    fn filter(&mut self, f: &Filters, facets: &Facets, group: Option<&HashSet<String>>) {
        self.visible.clear();
        self.visible
            .extend(self.entries.iter().enumerate().filter_map(|(i, entry)| {
                (group.is_none_or(|ids| ids.contains(&entry.id))
                    && facets.matches(&entry.source)
                    && entry.source.matches(f))
                .then_some(i)
            }));
    }

    fn at(&self, index: usize) -> &Entry {
        &self.entries[self.visible[index]]
    }

    fn matching(&self) -> impl Iterator<Item = &Entry> {
        self.visible.iter().map(|&i| &self.entries[i])
    }

    fn position(&self, id: &str) -> Option<usize> {
        self.matching().position(|e| e.id == id)
    }

    fn rows<'a>(&'a self, visible: &'a [usize]) -> Rows<'a> {
        Rows {
            entries: &self.entries,
            visible,
        }
    }

    /// The matching entries of one machine, in wall-clock order.
    fn of_worker(&self, worker: Option<&str>) -> Vec<usize> {
        self.visible
            .iter()
            .copied()
            .filter(|&i| self.entries[i].source.worker.as_deref() == worker)
            .collect()
    }
}

struct Position {
    focus: Option<NaiveDate>,
    three_start: Option<NaiveDate>,
    selected: String,
    pinned_minute: Option<u32>,
}

struct Drill {
    kind: Subset,
    ids: HashSet<String>,
    group_position: Option<Position>,
}

#[derive(Default)]
struct Agenda {
    grid_position: Option<Position>,
    /// Identity, not row positions: refreshes and searches may reorder the day.
    group: Option<HashSet<String>>,
    drill: Option<Drill>,
}

impl Agenda {
    fn ids(&self) -> Option<&HashSet<String>> {
        self.drill.as_ref().map(|d| &d.ids).or(self.group.as_ref())
    }
}

#[derive(Default)]
pub(in crate::cli::tern) struct Calendar {
    pub(in crate::cli::tern) filters: Filters,
    query: String,
    days: [Day; 7],
    /// None follows today across midnight. Browsing a date pins it instead.
    focus: Option<NaiveDate>,
    now: DateTime<Utc>,
    three_start: Option<NaiveDate>,
    prefs: Preferences,
    settings_path: Option<PathBuf>,
    prefs_overridden: bool,
    save_error: Option<String>,
    invalid_window: Option<Window>,
    cols: Option<u32>,
    pinned_minute: Option<u32>,
    palette: view::Palette,
    /// This machine's `worker_id`.
    own: Option<String>,
    /// Every machine that the configuration or the shown runs name.
    workers: BTreeSet<String>,
    /// Every machine seen so far. Its position picks its colour, so a colour
    /// stays through week and filter changes.
    worker_order: Vec<String>,
    agenda: Option<Agenda>,
    recenter: bool,
}

fn weekday(date: NaiveDate) -> usize {
    date.weekday().num_days_from_monday() as usize
}

impl Calendar {
    fn date(&self) -> NaiveDate {
        self.focus
            .unwrap_or_else(|| self.now.with_timezone(&Local).date_naive())
    }

    fn first(&self) -> NaiveDate {
        let date = self.date();
        if self.prefs.period == Period::Three {
            self.three_start.unwrap_or(date)
        } else {
            date - TimeDelta::days(weekday(date) as i64)
        }
    }

    fn date_count(&self) -> usize {
        let days = if self.prefs.period == Period::Three {
            3
        } else {
            7
        };
        days.min((LAST_DATE - self.first()).num_days() as usize + 1)
    }

    fn index(&self) -> usize {
        (self.date() - self.first()).num_days() as usize
    }

    fn day(&self) -> &Day {
        &self.days[self.index()]
    }

    pub(in crate::cli::tern) fn viewport(&mut self, cols: u32) {
        self.cols = Some(cols);
    }

    fn period(&self, cols: u32) -> Period {
        match self.prefs.period {
            Period::Week if cols >= WEEK_COLS => Period::Week,
            Period::Three if cols >= THREE_COLS => Period::Three,
            _ => Period::Day,
        }
    }

    fn range(&self, cols: u32) -> Range<usize> {
        match self.period(cols) {
            Period::Week | Period::Three if self.agenda.is_none() => 0..self.date_count(),
            _ => self.index()..self.index() + 1,
        }
    }

    /// With one machine there is nothing to tell apart.
    fn multi(&self) -> bool {
        self.workers.len() > 1
    }

    /// This machine first, then the others by name, then the unrecorded.
    fn lane_order(&self, worker: Option<&str>) -> (bool, bool) {
        (worker.is_none(), worker != self.own.as_deref())
    }

    /// The machines that get a column of their own in each day, this one
    /// first. A week leaves too little width, as does a narrow window.
    fn worker_lanes(&self, cols: u32) -> Vec<Option<&str>> {
        let range = self.range(cols);
        if !self.multi() || self.period(cols) == Period::Week {
            return Vec::new();
        }
        let shown: BTreeSet<Option<&str>> = self.days[range.clone()]
            .iter()
            .flat_map(Day::matching)
            .map(|entry| entry.source.worker.as_deref())
            .collect();
        let mut lanes: Vec<_> = shown.into_iter().collect();
        lanes.sort_by_key(|worker| self.lane_order(*worker));
        let width = cols.saturating_sub(view::GUTTER_COLS) as usize / range.len();
        if lanes.len() < 2 || width / lanes.len() < view::LANE_COLS {
            lanes.clear();
        }
        lanes
    }

    fn zoom(&self, cols: u32) -> Zoom {
        self.prefs.zooms[self.period(cols) as usize]
    }

    fn scale(&self, cols: u32) -> Scale {
        let window = self.prefs.window();
        // Fit stretches to the actual scroll pane in CSS. Tern reports its
        // width only; budget one line per half hour in the overview.
        self.zoom(cols).scale(window.from, window.until, 456)
    }

    fn set_zoom(&mut self, zoom: Zoom) {
        let period = self.period(self.cols.unwrap_or(WEEK_COLS));
        if self.prefs.zooms[period as usize] != zoom {
            self.prefs.zooms[period as usize] = zoom;
            self.save_preferences();
            self.recenter = true;
        }
    }

    fn zoom_by(&mut self, closer: bool) {
        let mut zoom = self.zoom(self.cols.unwrap_or(WEEK_COLS));
        zoom.step(closer);
        self.set_zoom(zoom);
    }

    fn switch(&mut self, period: Period) -> Effect {
        let old = self.prefs.period;
        if old == period {
            return Effect::None;
        }
        self.prefs.period = period;
        self.three_start = None;
        let agenda = self.agenda.take();
        self.recenter = true;
        self.save_preferences();
        if old == Period::Three || period == Period::Three {
            self.days = Default::default();
            Effect::Reload
        } else {
            if agenda.as_ref().and_then(Agenda::ids).is_some() {
                self.refilter(false);
            }
            Effect::Redraw
        }
    }

    fn push(&mut self, week: &Week, source: &Rc<Source>, at: DateTime<Utc>, end: DateTime<Utc>) {
        for slice in week.slices(at, end) {
            let id = match &source.kind {
                Kind::Plan { .. } => format!(
                    "p:{}:{}:{}",
                    source.task,
                    at.timestamp_micros(),
                    slice.start.timestamp_micros()
                ),
                Kind::Run { id, segment, .. } => format!(
                    "r:{id}:{segment}:{}:{}",
                    at.timestamp_micros(),
                    slice.start.timestamp_micros()
                ),
            };
            let day = (slice.date - week.first).num_days() as usize;
            self.days[day].entries.push(Entry {
                id,
                source: Rc::clone(source),
                at,
                slice,
            });
        }
    }

    fn add_run(&mut self, week: &Week, run: CalendarRun) {
        let end = run.end.unwrap_or(self.now).min(self.now);
        self.palette.reserve(&run.repo);
        // An occurrence that never started was dropped here.
        let worker = run.worker.or_else(|| {
            matches!(run.status, RunStatus::Skipped | RunStatus::Missed)
                .then(|| self.own.clone())
                .flatten()
        });
        if let Some(worker) = &worker {
            self.add_worker(worker);
        }
        let source = Rc::new(Source {
            task: run.task,
            repo: run.repo,
            worker,
            kind: Kind::Run {
                id: run.id,
                segment: run.segment,
                label: status_label(serde_json::json!(run.status).as_str().unwrap()),
                status: run.status,
                running: run.end.is_none(),
            },
        });
        self.push(week, &source, run.start, end);
    }

    fn add_worker(&mut self, worker: &str) {
        if !self.workers.contains(worker) {
            if !self.worker_order.iter().any(|seen| seen == worker) {
                self.worker_order.push(worker.to_owned());
            }
            self.workers.insert(worker.to_owned());
        }
    }

    fn add_plans(
        &mut self,
        week: &Week,
        task: &Task,
        change: Option<&Override>,
        estimate: Option<Estimate>,
    ) -> eyre::Result<()> {
        let duration = estimate.map_or(TimeDelta::zero(), |e| {
            TimeDelta::microseconds((e.duration() * 1_000_000.).round() as i64)
        });
        // A long Sunday run may carry into Monday. scan_task excludes its
        // lower bound; a point exactly at Monday midnight belongs to this week.
        let after = self
            .now
            .max(week.start - duration - TimeDelta::nanoseconds(1));
        let own = self.own.clone();
        let regular = Source::plan(task, estimate, None, own.as_deref());
        scan_task(task, change, after, |at, replaced| {
            if at >= week.end {
                return ControlFlow::Break(());
            }
            let source = if replaced {
                &Source::plan(task, estimate, change, own.as_deref())
            } else {
                &regular
            };
            self.push(week, source, at, at + duration);
            ControlFlow::Continue(())
        })
    }

    pub(super) fn reload(
        &mut self,
        paths: &Paths,
        config: &Config,
        overrides: &BTreeMap<String, Override>,
        estimates: &Estimates,
        now: DateTime<Utc>,
    ) -> Vec<String> {
        self.load_preferences(paths);
        self.now = now;
        let dates = Week::starting(self.first(), self.date_count() as i64, &Local);
        let window = self.prefs.window();
        let week = dates.during(window.from, window.until);
        let mut errors = Vec::new();
        self.own.clone_from(&config.settings.worker_id);
        self.workers.clear();
        if let Some(own) = self.own.clone() {
            self.add_worker(&own);
        }
        for task in config.tasks.values().filter(|t| t.enabled) {
            self.palette.reserve(&task.repo);
            if self.own.is_some() {
                for worker in &task.workers {
                    self.add_worker(worker);
                }
            }
        }
        for day in &mut self.days {
            day.entries.clear();
        }
        if week.start <= now {
            let history = task_store(paths).and_then(|store| {
                store
                    .map(|s| {
                        s.calendar_runs(week.start, week.end.min(now + TimeDelta::microseconds(1)))
                    })
                    .transpose()
            });
            match history {
                Ok(Some(runs)) => {
                    for run in runs {
                        self.add_run(&week, run);
                    }
                }
                Ok(None) => (),
                Err(error) => errors.push(format!("Run history unavailable: {error:#}")),
            }
        }
        if now < week.end {
            for task in config.tasks.values().filter(|t| t.enabled) {
                if let Err(error) = self.add_plans(
                    &week,
                    task,
                    overrides.get(&task.id),
                    estimates.get(&task.id),
                ) {
                    errors.push(format!("{}: {error:#}", task.id));
                }
            }
        }
        for day in &mut self.days {
            day.entries.sort_unstable_by(|a, b| {
                a.slice
                    .top
                    .total_cmp(&b.slice.top)
                    .then_with(|| a.slice.start.cmp(&b.slice.start))
                    .then_with(|| a.id.cmp(&b.id))
            });
        }
        self.refilter(false);
        errors
    }

    fn refilter(&mut self, follow: bool) {
        self.filters.text().clone_into(&mut self.query);
        let ids = self.agenda.as_ref().and_then(Agenda::ids);
        for day in &mut self.days {
            day.filter(&self.filters, &self.prefs.facets, ids);
        }
        if follow
            && self.day().visible.is_empty()
            && let Some(index) = self
                .range(self.cols.unwrap_or(WEEK_COLS))
                .find(|&i| !self.days[i].visible.is_empty())
        {
            self.focus_day(index);
        }
    }

    pub(in crate::cli::tern) fn has_filters(&self) -> bool {
        self.prefs.facets.active() || self.prefs.hours != Hours::All
    }

    pub(in crate::cli::tern) fn clear_filters(&mut self) -> Effect {
        self.filters.clear();
        let reload = self.prefs.hours != Hours::All;
        self.prefs.hours = Hours::All;
        self.invalid_window = None;
        self.prefs.facets = Facets::default();
        self.save_preferences();
        if reload {
            self.reset_agenda();
            self.pinned_minute = None;
            Effect::Reload
        } else {
            self.refilter(true);
            Effect::Redraw
        }
    }

    fn selected(&self) -> Option<&Entry> {
        self.day()
            .matching()
            .find(|e| e.id == self.filters.selected)
    }

    pub(in crate::cli::tern) fn task_row(&self, id: &str) -> Option<(&str, Option<DateTime<Utc>>)> {
        let entry = self.day().matching().find(|e| e.id == id)?;
        matches!(entry.source.kind, Kind::Plan { .. })
            .then_some((&entry.source.task, Some(entry.at)))
    }

    pub(in crate::cli::tern) fn run_row(&self, id: &str) -> Option<&str> {
        let entry = self.day().matching().find(|e| e.id == id)?;
        match &entry.source.kind {
            Kind::Run { id, .. } => Some(id),
            Kind::Plan { .. } => None,
        }
    }

    pub(in crate::cli::tern) fn move_by(&mut self, step: isize) {
        if self.query != self.filters.text() {
            self.refilter(true);
        }
        if step != 0 {
            self.pinned_minute = None;
        }
        let day = self.day();
        if day.visible.is_empty() {
            self.filters.selected.clear();
            return;
        }
        let last = day.visible.len() - 1;
        let index = match day.position(&self.filters.selected) {
            Some(_) if step == 0 => return,
            Some(index) => index.saturating_add_signed(step).min(last),
            None if self.date() == self.now.with_timezone(&Local).date_naive() => day
                .matching()
                .position(|e| e.slice.end >= self.now)
                .unwrap_or(last),
            None => 0,
        };
        self.filters.selected = day.at(index).id.clone();
        self.recenter |= step != 0;
    }

    fn focus_day(&mut self, index: usize) {
        let first = self.first();
        if self.prefs.period == Period::Three {
            self.three_start = Some(first);
        }
        self.focus = Some(first + TimeDelta::days(index as i64));
    }

    fn go(&mut self, date: Option<NaiveDate>) -> Effect {
        self.go_from(date, self.first())
    }

    fn go_from(&mut self, date: Option<NaiveDate>, start: NaiveDate) -> Effect {
        if date.is_some_and(|d| !(FIRST_DATE..=LAST_DATE).contains(&d)) {
            return Effect::None;
        }
        let first = self.first();
        self.three_start = date
            .filter(|&d| {
                self.prefs.period == Period::Three && (0..3).contains(&(d - start).num_days())
            })
            .map(|_| start);
        self.focus = date;
        self.filters.selected.clear();
        self.pinned_minute = None;
        self.recenter = true;
        let was_scoped = self.reset_agenda();
        self.after_navigation(first, was_scoped)
    }

    fn after_navigation(&mut self, first: NaiveDate, was_scoped: bool) -> Effect {
        if first != self.first() {
            self.days = Default::default();
            Effect::Reload
        } else {
            if was_scoped {
                self.refilter(false);
            }
            Effect::Redraw
        }
    }

    fn shifted_date(&self, days: i64) -> Option<NaiveDate> {
        self.date()
            .checked_add_signed(TimeDelta::days(days))
            .filter(|date| (FIRST_DATE..=LAST_DATE).contains(date))
    }

    fn shift(&mut self, days: i64) -> Effect {
        let Some(date) = self.shifted_date(days) else {
            return Effect::None;
        };
        let mut start = self.first();
        if self.prefs.period == Period::Three && days.unsigned_abs() >= 3 {
            start = (start + TimeDelta::days(days)).max(FIRST_DATE);
        }
        self.go_from(Some(date), start)
    }

    fn position(&self) -> Position {
        Position {
            focus: self.focus,
            three_start: self.three_start,
            selected: self.filters.selected.clone(),
            pinned_minute: self.pinned_minute,
        }
    }

    fn restore(&mut self, position: Position) {
        self.focus = position.focus;
        self.three_start = position.three_start;
        self.filters.selected = position.selected;
        self.pinned_minute = position.pinned_minute;
        self.recenter = true;
    }

    fn reset_agenda(&mut self) -> bool {
        self.agenda
            .as_mut()
            .is_some_and(|agenda| std::mem::take(agenda).ids().is_some())
    }

    fn open_agenda(&mut self) {
        self.agenda = Some(Agenda {
            grid_position: Some(self.position()),
            ..Default::default()
        });
    }

    fn toggle_agenda(&mut self) -> Effect {
        if self.agenda.is_some() {
            self.leave_agenda(false)
        } else {
            self.open_agenda();
            Effect::Redraw
        }
    }

    fn leave_agenda(&mut self, back: bool) -> Effect {
        let Some(mut agenda) = self.agenda.take() else {
            return Effect::None;
        };
        if back
            && let Some(position) = agenda
                .drill
                .as_mut()
                .and_then(|drill| drill.group_position.take())
        {
            agenda.drill = None;
            self.agenda = Some(agenda);
            self.restore(position);
            self.refilter(false);
            return Effect::Redraw;
        }
        let first = self.first();
        let was_scoped = agenda.ids().is_some();
        if let Some(position) = agenda.grid_position {
            self.restore(position);
        }
        self.after_navigation(first, was_scoped)
    }

    fn whole_day(&mut self) -> Effect {
        let Some(agenda) = &mut self.agenda else {
            return Effect::None;
        };
        agenda.drill = None;
        agenda.group = None;
        self.refilter(false);
        Effect::Redraw
    }

    fn drill(&mut self, index: usize, kind: Subset) -> Effect {
        let ids: HashSet<_> = self.days[index]
            .matching()
            .filter(|e| e.subset() == Some(kind))
            .map(|e| e.id.clone())
            .collect();
        if ids.is_empty() {
            return Effect::None;
        }
        let group_position = self.agenda.as_ref().map(|_| self.position());
        if self.agenda.is_none() {
            self.open_agenda();
        }
        self.focus_day(index);
        let agenda = self.agenda.as_mut().unwrap();
        agenda.drill = Some(Drill {
            kind,
            ids,
            group_position,
        });
        self.refilter(false);
        self.move_by(0);
        Effect::Redraw
    }

    /// Open an entry, or `count` of them from `id` on. `lane` takes those of
    /// its machine only.
    fn activate(&mut self, id: &str, count: usize, lane: bool) -> Effect {
        let Some((index, start)) = self
            .days
            .iter()
            .enumerate()
            .find_map(|(i, day)| day.position(id).map(|pos| (i, pos)))
        else {
            return Effect::None;
        };
        let day = &self.days[index];
        if count > 1 && self.agenda.is_none() {
            let worker = &day.at(start).source.worker;
            let ids: HashSet<_> = day
                .matching()
                .skip(start)
                .filter(|entry| !lane || entry.source.worker == *worker)
                .take(count)
                .map(|entry| entry.id.clone())
                .collect();
            if ids.len() < count {
                return Effect::None;
            }
            self.open_agenda();
            if !ids.contains(&self.filters.selected) {
                id.clone_into(&mut self.filters.selected);
            }
            self.focus_day(index);
            self.agenda.as_mut().unwrap().group = Some(ids);
            self.refilter(false);
            Effect::Redraw
        } else if count == 1 {
            self.focus_day(index);
            self.pinned_minute = None;
            id.clone_into(&mut self.filters.selected);
            Effect::Open
        } else {
            Effect::None
        }
    }

    pub(super) fn event(&mut self, event: &Event) -> Effect {
        if self.prefs.facets.event(event) {
            self.refilter(true);
            self.save_preferences();
            return Effect::Redraw;
        }
        match event {
            Event::Select(s) if s.id.ends_with(".calendar-span") => {
                return self.switch(match s.item.as_str() {
                    "week" => Period::Week,
                    "three" => Period::Three,
                    "day" => Period::Day,
                    _ => return Effect::None,
                });
            }
            Event::Change(change) => {
                let key = change.id.rsplit('.').next().unwrap_or_default();
                let Some(value) = change.value.as_str() else {
                    return Effect::None;
                };
                match key {
                    "cal-date" => {
                        return value
                            .parse()
                            .map_or(Effect::None, |date| self.go(Some(date)));
                    }
                    "cal-zoom" => {
                        let Some(zoom) = Zoom::ALL.into_iter().find(|z| z.label() == value) else {
                            return Effect::None;
                        };
                        self.set_zoom(zoom);
                    }
                    "cal-colour" => {
                        let Some(colour) = Colour::ALL.into_iter().find(|c| c.key() == value)
                        else {
                            return Effect::None;
                        };
                        self.prefs.colour = colour;
                        self.save_preferences();
                    }
                    _ => return self.change_hours(key, value),
                }
            }
            Event::Select(s) | Event::Activate(s)
                if self.agenda.is_some() && s.id.ends_with(".calendar-agenda") =>
            {
                return self.activate(&s.item, 1, false);
            }
            Event::Action(a) => {
                if let Some((kind, date)) = a
                    .act
                    .strip_prefix("calendar-count:")
                    .and_then(|s| s.split_once(':'))
                {
                    let Some(kind) = Subset::ALL.into_iter().find(|c| c.key() == kind) else {
                        return Effect::None;
                    };
                    let Some(index) = date
                        .parse::<NaiveDate>()
                        .ok()
                        .and_then(|date| usize::try_from((date - self.first()).num_days()).ok())
                        .filter(|i| self.range(self.cols.unwrap_or(WEEK_COLS)).contains(i))
                    else {
                        return Effect::None;
                    };
                    if self.agenda.is_none() {
                        return self.drill(index, kind);
                    }
                    return Effect::None;
                }
                if let Some(id) = a.act.strip_prefix("calendar-open:") {
                    return self.activate(id, 1, false);
                }
                for (prefix, lane) in [("calendar-more:", false), ("calendar-lane:", true)] {
                    if let Some((count, id)) =
                        a.act.strip_prefix(prefix).and_then(|s| s.split_once(':'))
                    {
                        return self.activate(id, count.parse().unwrap_or_default(), lane);
                    }
                }
                if let Some(minute) = a
                    .act
                    .strip_prefix("calendar-time:")
                    .and_then(|s| s.parse::<u32>().ok())
                {
                    self.pinned_minute = Some(minute);
                    self.recenter = true;
                    self.zoom_by(!a.mods.iter().any(|m| m == "shift"));
                    return Effect::Redraw;
                }
                if a.act != "click" {
                    return Effect::None;
                }
                let key = a.id.rsplit('.').next().unwrap_or_default();
                match key {
                    "cal-today" => return self.go(None),
                    "cal-prev-week" => return self.shift(-7),
                    "cal-next-week" => return self.shift(7),
                    "cal-prev-day" => return self.shift(-1),
                    "cal-next-day" => return self.shift(1),
                    "cal-prev-three" => return self.shift(-3),
                    "cal-next-three" => return self.shift(3),
                    "cal-zoom-in" => self.zoom_by(true),
                    "cal-zoom-out" => self.zoom_by(false),
                    "cal-fit" => self.set_zoom(Zoom::Fit),
                    "cal-chip-hours" => return self.change_hours("cal-hours", "all"),
                    "cal-agenda" => return self.toggle_agenda(),
                    "cal-whole-day" => return self.whole_day(),
                    "cal-back" => return self.leave_agenda(true),
                    "cal-group-failures"
                        if self
                            .agenda
                            .as_ref()
                            .is_some_and(|a| a.group.is_some() && a.drill.is_none()) =>
                    {
                        return self.drill(self.index(), Subset::Failures);
                    }
                    "cal-earlier" => self.move_by(-(PAGE as isize)),
                    "cal-later" => self.move_by(PAGE as isize),
                    _ => {
                        let Some(day) = key
                            .strip_prefix("cal-day-")
                            .and_then(|s| s.parse::<i64>().ok())
                            .filter(|i| {
                                self.range(self.cols.unwrap_or(WEEK_COLS))
                                    .contains(&(*i as usize))
                            })
                        else {
                            return Effect::None;
                        };
                        return self.go(Some(self.first() + TimeDelta::days(day)));
                    }
                }
            }
            _ => return Effect::None,
        }
        Effect::Redraw
    }

    pub(super) fn key(&mut self, key: &Key) -> Effect {
        if key.is("[") {
            return self.shift(-7);
        }
        if key.is("]") {
            return self.shift(7);
        }
        if key.is("left") {
            return self.shift(-1);
        }
        if key.is("right") {
            return self.shift(1);
        }
        if key.is("g") {
            return self.go(None);
        }
        if key.is("t") && self.agenda.is_none() {
            let cols = self.cols.unwrap_or(WEEK_COLS);
            return self.switch(match self.period(cols) {
                Period::Week => Period::Three,
                Period::Three => Period::Day,
                Period::Day if cols >= WEEK_COLS => Period::Week,
                Period::Day if cols >= THREE_COLS => Period::Three,
                Period::Day => return Effect::None,
            });
        } else if key.is("space") {
            return self.toggle_agenda();
        } else if key.is("escape") && self.agenda.is_some() {
            return self.leave_agenda(true);
        } else if self.agenda.is_some() && (key.is("page_up") || key.is("page_down")) {
            self.move_by(if key.is("page_up") {
                -(PAGE as isize)
            } else {
                PAGE as isize
            });
        } else if self.agenda.is_none() && key.is("0") {
            self.set_zoom(Zoom::default());
        } else if self.agenda.is_none() && (key.is("+") || key.typed() == Some("+") || key.is("-"))
        {
            self.zoom_by(!key.is("-"));
        } else {
            return Effect::None;
        }
        Effect::Redraw
    }

    pub(in crate::cli::tern) fn in_agenda(&self) -> bool {
        self.agenda.is_some()
    }

    pub(in crate::cli::tern) fn can_switch_period(&self, cols: u32) -> bool {
        cols >= THREE_COLS
    }

    pub(in crate::cli::tern) fn take_recenter(&mut self) -> bool {
        std::mem::take(&mut self.recenter)
    }

    /// Only reveal on a change of target, never on every five-second tick.
    pub(in crate::cli::tern) fn anchor(&self, cols: u32) -> Option<(NaiveDate, usize, u32, u32)> {
        if self.agenda.is_some() || self.zoom(cols) == Zoom::Fit {
            return None;
        }
        let scale = self.scale(cols);
        let window = self.prefs.window();
        let minute = self.pinned_minute.unwrap_or_else(|| {
            self.selected().map_or_else(
                || self.now.with_timezone(&Local).num_seconds_from_midnight() / 60,
                |entry| {
                    window.from
                        + ((entry.slice.top * f64::from(window.minutes()) * 60.).round() as u32
                            / 60)
                },
            )
        });
        let tick = (minute.clamp(window.from, window.until - 1) - window.from) / scale.tick;
        Some((
            self.date(),
            self.range(cols).len(),
            scale.height,
            tick.saturating_sub(1),
        ))
    }
}
