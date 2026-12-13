//! Dashboard snapshot of the scenario, referring to rows and saved records
//! from the same reload.

use super::super::forecast::{BucketUse, Delay};
use super::super::{EMPTY, Upcoming, layout, span};
use super::{Limitation, Projection, Scenario, Source, share};
use crate::model::RunStatus;
use chrono::{DateTime, Local, Utc};
use tern_sdk::ui::{
    self, ChartKind, Column, Icon, Point, SelectOption, StatItem, TableRow, TextAlign, TextCell,
    Tone,
};

struct CheckTiming {
    index: usize,
    due_bucket: usize,
    ready: DateTime<Utc>,
    ready_bucket: Option<usize>,
    load: Option<f64>,
}

#[derive(Default, Clone, Copy)]
struct Activity {
    scheduled: usize,
    has_check: bool,
}

pub(in crate::cli::tern::upcoming) struct Forecast {
    edges: Vec<DateTime<Utc>>,
    resources: Vec<String>,
    activity: Vec<Activity>,
    projection: Projection,
    // Only the sources that the view names, in projection order.
    longest: Vec<Source>,
    oldest_waiter: Option<Source>,
    running: Vec<(usize, Option<f64>)>,
    queued: Vec<(usize, bool)>,
    locked: Vec<usize>,
    checks: Vec<CheckTiming>,
    unknown: [usize; 4],
    limitations: Vec<Limitation>,
}

impl Scenario<'_> {
    pub(in crate::cli::tern::upcoming) fn dashboard(self) -> Forecast {
        let unknown = self.unknown();
        let limitations = self.not_projected();
        let mut activity = vec![Activity::default(); self.projection.waiting.len()];
        for row in &self.upcoming.rows {
            activity[row.bucket].scheduled += 1;
        }
        let mut checks = Vec::with_capacity(self.checks.len() + self.withheld_checks.len());
        for (included, check) in self
            .checks
            .iter()
            .map(|check| (true, check))
            .chain(self.withheld_checks.iter().map(|check| (false, check)))
        {
            let due_bucket = self
                .upcoming
                .buckets
                .index(check.pending.check.due_at, &Local);
            activity[due_bucket].has_check = true;
            let ready_bucket = included.then_some(check.bucket);
            if let Some(bucket) = ready_bucket {
                activity[bucket].has_check = true;
            }
            checks.push(CheckTiming {
                index: check.index,
                due_bucket,
                ready: check.ready,
                ready_bucket,
                load: check.estimate.map(|estimate| estimate.load_secs()),
            });
        }
        // The store orders checks by their saved due time.
        checks.sort_unstable_by_key(|check| check.index);
        let source = |delay: &Delay| match self.sources[delay.job] {
            Source::Check(index) => Source::Check(self.checks[index].index),
            other => other,
        };
        let longest = self.projection.longest.iter().map(&source).collect();
        let oldest_waiter = self.projection.oldest_waiter.as_ref().map(source);
        Forecast {
            edges: self.edges,
            resources: self
                .config
                .settings
                .resource_limits
                .keys()
                .cloned()
                .collect(),
            activity,
            projection: self.projection,
            longest,
            oldest_waiter,
            running: self.running,
            queued: self.queued,
            locked: self.locked,
            checks,
            unknown,
            limitations,
        }
    }
}

impl Forecast {
    fn pool_name(&self, pool: usize) -> &str {
        if pool == 0 {
            "Execution slots"
        } else {
            &self.resources[pool - 1]
        }
    }

    fn bounds(&self, bucket: Option<usize>) -> (DateTime<Utc>, DateTime<Utc>) {
        match bucket {
            Some(index) => (self.edges[index], self.edges[index + 1]),
            None => (self.edges[0], *self.edges.last().unwrap()),
        }
    }

    fn occupancy(&self, index: usize) -> Option<f64> {
        let slots = &self.projection.pools[0];
        let (from, to) = self.bounds(Some(index));
        share(
            slots.buckets[index].busy,
            slots.limit,
            (to - from).as_seconds_f64(),
        )
    }

    pub(in crate::cli::tern::upcoming) fn selectable(&self, index: usize) -> bool {
        let activity = &self.activity[index];
        activity.scheduled > 0
            || activity.has_check
            || self.projection.pools[0].buckets[index].busy > 0.0
            || self.projection.waiting[index] > 0.0
    }

    fn bucket_picker(&self, upcoming: &Upcoming) -> ui::Row<()> {
        let options: Vec<_> = std::iter::once(SelectOption::new("", "All time buckets"))
            .chain(
                upcoming
                    .buckets
                    .list
                    .iter()
                    .enumerate()
                    .map(|(index, bucket)| {
                        let scheduled = self.activity[index].scheduled;
                        let detail = self.occupancy(index).map_or_else(
                            || format!("{scheduled} scheduled · no elapsed time"),
                            |use_share| {
                                format!("{scheduled} scheduled · {} occupied", percent(use_share))
                            },
                        );
                        SelectOption::new(&bucket.id, &bucket.label)
                            .disabled(!self.selectable(index))
                            .detail(detail)
                    }),
            )
            .collect();
        layout::toolbar()
            .key("forecast-controls")
            .child(ui::text("Time bucket").tone(Tone::Muted))
            .child(
                ui::select()
                    .key("forecast-bucket")
                    .aria("Forecast time bucket")
                    .value(&upcoming.forecast_bucket)
                    .options(options),
            )
    }

    fn capacity_chart(&self, upcoming: &Upcoming, selected: Option<usize>) -> ui::Chart<()> {
        let points = upcoming
            .buckets
            .list
            .iter()
            .enumerate()
            .filter_map(|(index, bucket)| {
                let occupied = self.occupancy(index)?;
                let (from, to) = self.bounds(Some(index));
                Some(Point {
                    value: occupied * 100.0,
                    label: Some(bucket.label.clone()),
                    title: Some(format!(
                        "{} – {} · {} occupied",
                        clock(from),
                        clock(to),
                        percent(occupied)
                    )),
                    tone: if occupied >= 1.0 {
                        Some(Tone::Warning)
                    } else {
                        (selected == Some(index)).then_some(Tone::Info)
                    },
                    ..Point::default()
                })
            })
            .collect::<Vec<_>>();
        ui::chart(ChartKind::Bars)
            .key("slot-occupancy")
            .aria("Expected execution slot occupancy by time bucket")
            .min(0.0)
            .max(100.0)
            .series(points)
            .summary("Average slot occupancy, including work carried over from earlier buckets.")
    }

    fn pool_table(&self, bucket: Option<usize>) -> ui::Table<()> {
        let (from, to) = self.bounds(bucket);
        let elapsed = (to - from).as_seconds_f64();
        let rows = self
            .projection
            .pools
            .iter()
            .enumerate()
            .map(|(index, pool)| {
                let used = bucket.map_or(
                    BucketUse {
                        busy: pool.busy,
                        peak: pool.peak,
                        full: pool.full,
                        waiting: pool.waiting,
                    },
                    |index| pool.buckets[index],
                );
                let mut wait = TextCell::new(duration(used.waiting));
                if used.waiting > 0.0 {
                    wait = wait.dot(Tone::Warning);
                }
                TableRow::new(index.to_string())
                    .cell("pool", self.pool_name(index))
                    .cell("capacity", pool.limit.to_string())
                    .cell(
                        "occupancy",
                        share(used.busy, pool.limit, elapsed)
                            .map_or_else(|| EMPTY.to_owned(), percent),
                    )
                    .cell("peak", number(used.peak))
                    .cell("full", duration(used.full))
                    .cell("wait", wait)
            })
            .collect::<Vec<_>>();
        ui::table()
            .key("resource-use")
            .col(Column::new("pool", "Resource").priority(6.).grow(1.))
            .col(numeric("capacity", "Limit", 2.))
            .col(numeric("occupancy", "Occupancy", 4.))
            .col(numeric("peak", "Peak in use", 1.))
            .col(numeric("full", "At limit", 3.))
            .col(numeric("wait", "Expected wait", 5.))
            .rows(rows)
    }

    fn caveats(&self) -> ui::Col<()> {
        let mut notes = ui::col().gap("xs").child(note(
            "These projections use recent run history and are not a dispatch plan. Schedule filters do not affect them.",
        ));
        let missing = self
            .unknown
            .into_iter()
            .zip(["scheduled", "follow-up", "running", "queued"])
            .filter(|(count, _)| *count > 0)
            .map(|(count, label)| format!("{count} {label}"))
            .collect::<Vec<_>>();
        if !missing.is_empty() {
            notes = notes.child(
                layout::toolbar()
                    .child(ui::icon(Icon::Warn).tone(Tone::Warning))
                    .child(
                        ui::text(format!(
                            "Not estimated (missing history or duration): {}.",
                            missing.join(", ")
                        ))
                        .tone(Tone::Warning),
                    ),
            );
        }
        let mut excluded = self
            .limitations
            .iter()
            .map(|limit| match limit {
                Limitation::Usage => "usage gates",
                Limitation::Budget => "budget limits",
                Limitation::TaskLock => "existing task locks",
                Limitation::Reschedule => "future reschedules",
                Limitation::FollowUpRequests => "checks not yet requested",
            })
            .collect::<Vec<_>>();
        if self
            .checks
            .iter()
            .any(|check| check.ready_bucket.is_some() && check.load.is_some_and(|load| load > 0.0))
        {
            excluded.push("checks expiring while queued");
        }
        if !excluded.is_empty() {
            notes = notes.child(note(format!("Not modeled: {}.", excluded.join(", "))));
        }
        notes
    }

    fn overview(
        &self,
        upcoming: &Upcoming,
        page: ui::Col<()>,
        stats: [StatItem; 4],
    ) -> ui::Col<()> {
        page.child(ui::stats(stats))
            .child(self.bucket_picker(upcoming))
            .child(self.caveats())
    }

    fn pools(&self, title: &str, selected: Option<usize>) -> ui::Card<()> {
        let (from, to) = self.bounds(selected);
        layout::card(title, Icon::Gauge)
            .key("resources")
            .child(note(format!(
                "{} – {} · Local time",
                clock(from),
                clock(to)
            )))
            .child(self.pool_table(selected))
            .child(note(
                "At limit measures elapsed time. Expected wait adds up the time runs spend blocked here.",
            ))
    }

    pub(in crate::cli::tern::upcoming) fn capacity(
        &self,
        upcoming: &Upcoming,
        page: ui::Col<()>,
    ) -> ui::Col<()> {
        let selected = upcoming.buckets.position(&upcoming.forecast_bucket);
        let slots = &self.projection.pools[0];
        let (from, to) = self.bounds(None);
        let occupancy = share(slots.busy, slots.limit, (to - from).as_seconds_f64())
            .map_or_else(|| EMPTY.to_owned(), percent);
        let stats = [
            StatItem::new("Execution slots", slots.limit.to_string()).sub("Configured limit"),
            StatItem::new("Avg. slot occupancy", occupancy).sub("Across the full range"),
            StatItem::new("Peak slots in use", number(slots.peak)).sub("Expected at once"),
            StatItem::new("At slot limit", duration(slots.full)).sub("Elapsed time in range"),
        ];
        let chart = layout::card("Slot occupancy by time", Icon::Chart).key("occupancy");
        let chart = if slots.busy > 0.0 {
            chart.child(self.capacity_chart(upcoming, selected))
        } else {
            chart.child(layout::empty(
                "No projected slot use",
                Icon::Chart,
                "Try a longer range. Work without a duration estimate is not included.",
            ))
        };
        self.overview(upcoming, page, stats)
            .child(chart)
            .child(self.pools("Execution slots & resources", selected))
    }

    pub(in crate::cli::tern::upcoming) fn waits(
        &self,
        upcoming: &Upcoming,
        page: ui::Col<()>,
    ) -> ui::Col<()> {
        let selected = upcoming.buckets.position(&upcoming.forecast_bucket);
        let model = &self.projection;
        let stats = [
            StatItem::new("Delayed starts", number(model.delayed)).sub("Expected in range"),
            StatItem::new("Still waiting", number(model.unstarted)).sub("Expected at range end"),
            StatItem::new("Skipped overlaps", number(model.skipped))
                .sub("Earlier run still queued"),
            StatItem::new("Work beyond range", duration(model.beyond)).sub("Expected slot time"),
        ];
        self.overview(upcoming, page, stats)
            .child(self.pools("Waits by resource", selected))
            .child(self.longest_waits(upcoming))
            .child(self.tracked(upcoming))
            .child(self.follow_ups(upcoming, selected))
    }

    fn longest_waits(&self, upcoming: &Upcoming) -> ui::Card<()> {
        let mut section = layout::card("Longest waits in range", Icon::Clock).key("longest-waits");
        if self.projection.longest.is_empty() && self.oldest_waiter.is_none() {
            return section.child(layout::empty(
                "No projected waits",
                Icon::Clock,
                "Try a longer range to look farther ahead.",
            ));
        }
        section = section.child(note(
            "Waits already underway are counted from the start of the forecast.",
        ));
        for (delay, source) in self.projection.longest.iter().zip(&self.longest) {
            section = section.child(self.wait_row(upcoming, *source, delay, false));
        }
        if let Some((delay, source)) = self
            .projection
            .oldest_waiter
            .as_ref()
            .zip(self.oldest_waiter)
        {
            section = section.child(self.wait_row(upcoming, source, delay, true));
        }
        section
    }

    fn wait_row(
        &self,
        upcoming: &Upcoming,
        source: Source,
        delay: &Delay,
        ongoing: bool,
    ) -> ui::Row<()> {
        let (link, due, kind) = match source {
            Source::Queued(index) => {
                let run = &upcoming.estimates.tracked[index];
                (
                    run_link(&run.id, &run.task_id, Icon::Play),
                    run.scheduled_at,
                    "Queued run",
                )
            }
            Source::Row(index) => {
                let row = &upcoming.rows[index];
                (
                    task_link(&row.task, &row.task, Icon::Clock),
                    row.at,
                    row.origin.label(),
                )
            }
            Source::Check(index) => {
                let saved = &upcoming.estimates.pending[index].check;
                (
                    task_link(&saved.task_id, &saved.task_id, Icon::ListChecks),
                    saved.due_at,
                    "Follow-up check",
                )
            }
        };
        let state = if ongoing {
            "still waiting at range end"
        } else {
            "wait before start"
        };
        layout::toolbar()
            .key(format!("wait-{}-{ongoing}", delay.job))
            .child(link)
            .child(
                ui::text(format!(
                    "{} {state} · {}",
                    duration(delay.secs),
                    self.pool_name(delay.pool)
                ))
                .tone(Tone::Warning),
            )
            .child(note(format!("{kind} · due {}", clock(due))))
    }

    fn tracked(&self, upcoming: &Upcoming) -> ui::Card<()> {
        let mut section = layout::card("Runs at refresh", Icon::Activity).key("tracked-runs");
        if self.running.is_empty() && self.queued.is_empty() && self.locked.is_empty() {
            return section.child(layout::empty(
                "No runs in flight",
                Icon::Activity,
                "The forecast starts without active runs, queued runs, or task locks.",
            ));
        }
        let tracked = &upcoming.estimates.tracked;
        for &(index, remaining) in &self.running {
            let run = &tracked[index];
            let state = if run.awaiting_stop {
                "Stopping"
            } else if run.status == RunStatus::Starting {
                "Starting"
            } else {
                "Running"
            };
            let remains = remaining.map_or_else(
                || "remaining time unknown".to_owned(),
                |secs| format!("{} estimated remaining", duration(secs)),
            );
            section = section.child(tracked_row(
                &run.id,
                &run.task_id,
                Icon::Play,
                state,
                remains,
            ));
        }
        for &(index, known) in &self.queued {
            let run = &tracked[index];
            let timing = if known {
                format!("due {}", clock(run.scheduled_at))
            } else {
                format!("due {} · not estimated", clock(run.scheduled_at))
            };
            section = section.child(tracked_row(
                &run.id,
                &run.task_id,
                Icon::Clock,
                "Queued",
                timing,
            ));
        }
        for &index in &self.locked {
            let run = &tracked[index];
            section = section.child(tracked_row(
                &run.id,
                &run.task_id,
                Icon::Lock,
                "Holds task lock",
                "lock not modeled",
            ));
        }
        section
    }

    fn follow_ups(&self, upcoming: &Upcoming, bucket: Option<usize>) -> ui::Card<()> {
        let mut section =
            layout::card("Pending follow-up checks", Icon::ListChecks).key("pending-checks");
        let mut has_checks = false;
        for timing in &self.checks {
            if bucket.is_some_and(|index| {
                timing.due_bucket != index && timing.ready_bucket != Some(index)
            }) {
                continue;
            }
            has_checks = true;
            let check = &upcoming.estimates.pending[timing.index].check;
            let estimate = if timing.ready >= check.expires_at {
                "Excluded: not eligible before expiry".to_owned()
            } else if timing.ready_bucket.is_none() {
                "Excluded: manual change holds past range".to_owned()
            } else {
                timing.load.map_or_else(
                    || "Not estimated".to_owned(),
                    |load| format!("{} estimated work", duration(load)),
                )
            };
            let mut times = format!("Due {}", clock(check.due_at));
            if timing.ready > check.due_at {
                times.push_str(&format!(" · Manual hold until {}", clock(timing.ready)));
            }
            times.push_str(&format!(" · Expires {}", clock(check.expires_at)));
            section = section.child(
                layout::toolbar()
                    .key(format!("check-{}", timing.index))
                    .child(
                        task_link(
                            &check.task_id,
                            format!("{} · {}", check.task_id, check.key),
                            Icon::ListChecks,
                        )
                        .title(&check.reason),
                    )
                    .child(ui::text(times))
                    .child(note(estimate)),
            );
        }
        if !has_checks {
            let (title, hint) = if bucket.is_some() {
                (
                    "No checks due or eligible in this bucket",
                    "Choose All time buckets to see checks in the full range.",
                )
            } else {
                (
                    "No pending checks due in this range",
                    "Try a longer range to look farther ahead.",
                )
            };
            section = section.child(layout::empty(title, Icon::ListChecks, hint));
        }
        section
    }
}

fn numeric(id: &str, label: &str, priority: f64) -> Column {
    Column::new(id, label)
        .priority(priority)
        .align(TextAlign::End)
        .mono(true)
}

fn number(value: f64) -> String {
    if value > 0.0 && value < 0.1 {
        "<0.1".to_owned()
    } else if value.fract().abs() < 1e-9 {
        format!("{value:.0}")
    } else {
        format!("{value:.1}")
    }
}

fn duration(secs: f64) -> String {
    if secs > 0.0 && secs < 1.0 {
        "<1s".to_owned()
    } else {
        span(secs)
    }
}

fn percent(share: f64) -> String {
    let pct = share * 100.0;
    if pct > 0.0 && pct < 1.0 {
        "<1%".to_owned()
    } else {
        format!("{pct:.0}%")
    }
}

fn clock(time: DateTime<Utc>) -> String {
    time.with_timezone(&Local)
        .format("%m/%d %H:%M:%S %:z")
        .to_string()
}

fn note(text: impl Into<String>) -> ui::TextNode<()> {
    let text: String = text.into();
    ui::text(text).tone(Tone::Muted)
}

fn task_link(id: &str, label: impl Into<String>, icon: Icon) -> ui::Button<()> {
    ui::button(label)
        .key(format!("jump-task-{id}"))
        .icon(icon)
        .variant("quiet")
        .on_click(())
}

fn run_link(id: &str, task: &str, icon: Icon) -> ui::Button<()> {
    ui::button(task)
        .key(format!("jump-run-{id}"))
        .icon(icon)
        .variant("quiet")
        .title(id)
        .on_click(())
}

fn tracked_row(
    id: &str,
    task: &str,
    icon: Icon,
    state: &str,
    timing: impl Into<String>,
) -> ui::Row<()> {
    layout::toolbar()
        .key(format!("tracked-{id}"))
        .child(run_link(id, task, icon))
        .child(ui::text(state))
        .child(note(timing))
}
