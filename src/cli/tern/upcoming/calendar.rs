//! Calendar dates are local. Occurrences and recorded intervals keep their UTC
//! identities even where the clock repeats or an interval spans several days.

mod clock;
mod layout;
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
use std::{collections::BTreeMap, ops::ControlFlow, path::PathBuf, rc::Rc};
use tern_sdk::{Event, Key};

const PAGE: usize = 80;
const WEEK_COLS: u32 = 112;

/// One definition per recurring task, replacement, or recorded segment. A
/// minutely rule doesn't need thousands of copies of its task and repository.
struct Source {
    task: String,
    repo: PathBuf,
    kind: Kind,
}

enum Kind {
    Plan {
        origin: Origin,
        reason: Option<String>,
        estimate: Option<Estimate>,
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
    fn plan(task: &Task, estimate: Option<Estimate>, change: Option<&Override>) -> Rc<Self> {
        Rc::new(Self {
            task: task.id.clone(),
            repo: task.repo.clone(),
            kind: Kind::Plan {
                origin: change.map_or(Origin::Regular, |o| {
                    Origin::of(o.source_run.as_deref(), o.usage_deferred)
                }),
                reason: change.and_then(|o| o.reason.clone()),
                estimate,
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
            Kind::Run { running: true, .. } => "Running",
            Kind::Run { label, .. } => label,
        }
    }

    fn matches(&self, filters: &Filters) -> bool {
        filters.matches([
            self.task.as_str(),
            self.repo.to_str().unwrap_or_default(),
            self.label(),
        ])
    }
}

struct Entry {
    id: String,
    source: Rc<Source>,
    /// Original occurrence or segment start, not the clipped date boundary.
    at: DateTime<Utc>,
    slice: Slice,
}

impl Entry {
    fn seconds(&self) -> f64 {
        (self.slice.end - self.slice.start).as_seconds_f64()
    }

    fn duration(&self) -> String {
        match &self.source.kind {
            Kind::Plan {
                estimate: Some(e), ..
            } if e.launched > 0 => format!("Est. {}", span(e.run_secs)),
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
    fn filter(&mut self, f: &Filters) {
        self.visible.clear();
        self.visible.extend(
            self.entries
                .iter()
                .enumerate()
                .filter_map(|(i, entry)| entry.source.matches(f).then_some(i)),
        );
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
}

#[derive(Default)]
pub(in crate::cli::tern) struct Calendar {
    pub(in crate::cli::tern) filters: Filters,
    query: String,
    days: [Day; 7],
    /// None follows today across midnight. Browsing a date pins it instead.
    focus: Option<NaiveDate>,
    now: DateTime<Utc>,
    single: bool,
    zoom: layout::Zoom,
    palette: view::Palette,
    agenda: bool,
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

    fn monday(&self) -> NaiveDate {
        let date = self.date();
        date - TimeDelta::days(weekday(date) as i64)
    }

    fn day(&self) -> &Day {
        &self.days[weekday(self.date())]
    }

    fn day_only(&self, cols: u32) -> bool {
        self.single || !self.week_fits(cols)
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
        let source = Rc::new(Source {
            task: run.task,
            repo: run.repo,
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

    fn add_plans(
        &mut self,
        week: &Week,
        task: &Task,
        change: Option<&Override>,
        estimate: Option<Estimate>,
    ) -> eyre::Result<()> {
        let duration = estimate.map_or(TimeDelta::zero(), |e| {
            TimeDelta::microseconds((e.run_secs * 1_000_000.).round() as i64)
        });
        // A long Sunday run may carry into Monday. scan_task excludes its
        // lower bound; a point exactly at Monday midnight belongs to this week.
        let after = self
            .now
            .max(week.start - duration - TimeDelta::nanoseconds(1));
        let regular = Source::plan(task, estimate, None);
        scan_task(task, change, after, |at, replaced| {
            if at >= week.end {
                return ControlFlow::Break(());
            }
            let source = if replaced {
                &Source::plan(task, estimate, change)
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
        self.now = now;
        let week = Week::new(self.date(), &Local);
        let mut errors = Vec::new();
        for task in config.tasks.values().filter(|t| t.enabled) {
            self.palette.reserve(&task.repo);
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
            day.filter(&self.filters);
        }
        errors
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
            self.filters.text().clone_into(&mut self.query);
            for day in &mut self.days {
                day.filter(&self.filters);
            }
            if self.day().visible.is_empty()
                && let Some(index) = self.days.iter().position(|day| !day.visible.is_empty())
            {
                self.focus = Some(self.monday() + TimeDelta::days(index as i64));
            }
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

    fn go(&mut self, date: Option<NaiveDate>) -> Effect {
        let monday = self.monday();
        self.focus = date;
        self.filters.selected.clear();
        self.recenter = true;
        if monday != self.monday() {
            self.days = Default::default();
            Effect::Reload
        } else {
            Effect::Redraw
        }
    }

    fn shift(&mut self, days: i64) -> Effect {
        self.go(Some(self.date() + TimeDelta::days(days)))
    }

    fn activate(&mut self, id: &str, expand: bool) -> Effect {
        let Some(day) = self.days.iter().position(|d| d.position(id).is_some()) else {
            return Effect::None;
        };
        if day != weekday(self.date()) {
            self.focus = Some(self.monday() + TimeDelta::days(day as i64));
        }
        id.clone_into(&mut self.filters.selected);
        if expand {
            self.agenda = true;
            Effect::Redraw
        } else {
            Effect::Open
        }
    }

    pub(super) fn event(&mut self, event: &Event) -> Effect {
        match event {
            Event::Select(s) if s.id.ends_with(".calendar-span") => {
                self.single = match s.item.as_str() {
                    "week" => false,
                    "day" => true,
                    _ => return Effect::None,
                };
                self.agenda = false;
            }
            Event::Select(s) | Event::Activate(s)
                if self.agenda && s.id.ends_with(".calendar-agenda") =>
            {
                return self.activate(&s.item, false);
            }
            Event::Action(a) => {
                if let Some(id) = a.act.strip_prefix("calendar-open:") {
                    return self.activate(id, false);
                }
                if let Some(id) = a.act.strip_prefix("calendar-more:") {
                    return self.activate(id, true);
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
                    "cal-zoom-in" => self.zoom.step(true),
                    "cal-zoom-out" => self.zoom.step(false),
                    "cal-agenda" => self.agenda = !self.agenda,
                    "cal-earlier" => self.move_by(-(PAGE as isize)),
                    "cal-later" => self.move_by(PAGE as isize),
                    _ => {
                        let Some(day) = key
                            .strip_prefix("cal-day-")
                            .and_then(|s| s.parse::<i64>().ok())
                            .filter(|i| (0..7).contains(i))
                        else {
                            return Effect::None;
                        };
                        return self.go(Some(self.monday() + TimeDelta::days(day)));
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
        if key.is("t") {
            self.single = !self.single;
            self.agenda = false;
        } else if key.is("space") || (key.is("escape") && self.agenda) {
            self.agenda = !self.agenda;
        } else if self.agenda && (key.is("page_up") || key.is("page_down")) {
            self.move_by(if key.is("page_up") {
                -(PAGE as isize)
            } else {
                PAGE as isize
            });
        } else if !self.agenda && (key.is("+") || key.typed() == Some("+") || key.is("-")) {
            self.zoom.step(!key.is("-"));
        } else {
            return Effect::None;
        }
        Effect::Redraw
    }

    pub(in crate::cli::tern) fn in_agenda(&self) -> bool {
        self.agenda
    }

    pub(in crate::cli::tern) fn week_fits(&self, cols: u32) -> bool {
        cols >= WEEK_COLS
    }

    pub(in crate::cli::tern) fn take_recenter(&mut self) -> bool {
        std::mem::take(&mut self.recenter)
    }

    /// Only reveal on a change of target, never on every five-second tick.
    pub(in crate::cli::tern) fn anchor(&self, cols: u32) -> Option<(NaiveDate, bool, u32, u32)> {
        if self.agenda {
            return None;
        }
        let tick = self.selected().map_or_else(
            || self.now.with_timezone(&Local).num_seconds_from_midnight() / 1800,
            |entry| (entry.slice.top * 48.) as u32,
        );
        Some((
            self.date(),
            self.day_only(cols),
            self.zoom.height(),
            tick.saturating_sub(1),
        ))
    }
}
