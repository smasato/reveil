//! Dashboard snapshot of the scenario, referring to rows and saved records
//! from the same reload.

use super::super::forecast::{BucketUse, Delay, PoolUse};
use super::super::{EMPTY, Filters, Upcoming, layout, span};
use super::{Limitation, Projection, Scenario, Source, share};
use crate::model::{RunRecord, RunStatus};
use crate::store::timeline::ProbeProgress;
use chrono::{DateTime, Local, Utc};
use tern_sdk::ui::{
    self, ChartKind, ChartMark, Column, Icon, Point, SelectOption, StatItem, TableRow, TextAlign,
    TextCell, Tone,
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
        } else if pool == self.projection.pools.len() {
            "Preflight slots"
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
            || self
                .projection
                .preflight
                .as_ref()
                .is_some_and(|pool| pool.buckets[index].busy > 0.0)
            || self.projection.waiting[index] > 0.0
    }

    fn bucket_picker(&self, upcoming: &Upcoming) -> ui::Row<()> {
        let options: Vec<_> = std::iter::once(SelectOption::new("", "All"))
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
        let row = layout::toolbar().key("forecast-controls").child(
            ui::select()
                .key("forecast-bucket")
                .label("Time bucket")
                .aria("Forecast time bucket")
                .value(&upcoming.forecast_bucket)
                .options(options),
        );
        if let Some(index) = upcoming.buckets.position(&upcoming.forecast_bucket) {
            row.child(upcoming.bucket_chip(index))
                .child(layout::reset_filters())
        } else {
            row
        }
    }

    fn capacity_chart(&self, upcoming: &Upcoming) -> (ui::Chart<()>, f64) {
        let mut points = Vec::new();
        let mut labels = Vec::new();
        let mut peak = 0.0_f64;
        for (index, bucket) in upcoming.buckets.list.iter().enumerate() {
            let Some(occupied) = self.occupancy(index) else {
                continue;
            };
            peak = peak.max(occupied);
            let (from, to) = self.bounds(Some(index));
            let short_label = bucket
                .label
                .split_whitespace()
                .last()
                .unwrap_or(&bucket.label)
                .to_owned();
            labels.push(short_label);
            points.push(Point {
                value: occupied * 100.0,
                label: Some(bucket.label.clone()),
                title: Some(format!(
                    "{} – {} · {} occupied",
                    clock(from),
                    clock(to),
                    percent(occupied)
                )),
                tone: (occupied >= 1.0).then_some(Tone::Warning),
                ..Point::default()
            });
        }
        let chart = ui::chart(ChartKind::Area)
            .key("slot-occupancy")
            .aria("Expected execution slot occupancy by time bucket")
            .size("lg")
            .unit("%")
            .labels(labels)
            .min(0.0)
            .max((peak * 100.0).max(100.0))
            .marks(vec![ChartMark {
                value: 100.0,
                tone: Some(Tone::Warning),
                title: Some("Slot limit".into()),
            }])
            .series(points)
            .summary("Average slot occupancy, including work carried over from earlier buckets.");
        (chart, peak)
    }

    fn pool_table(&self, bucket: Option<usize>) -> ui::Table<()> {
        let (from, to) = self.bounds(bucket);
        let elapsed = (to - from).as_seconds_f64();
        let preflight_index = self.projection.pools.len();
        let ordered = std::iter::once((0, &self.projection.pools[0]))
            .chain(
                self.projection
                    .preflight
                    .as_ref()
                    .map(|pool| (preflight_index, pool)),
            )
            .chain(self.projection.pools.iter().enumerate().skip(1));
        let rows = ordered
            .map(|(index, pool)| {
                let used = pool_use(pool, bucket);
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

    fn pools(&self, selected: Option<usize>, f: &Filters) -> ui::Card<()> {
        let (from, to) = self.bounds(selected);
        layout::card("Execution slots & resources", Icon::Gauge)
            .key("resources")
            .child(note(format!(
                "{} – {} · Local time",
                clock(from),
                clock(to)
            )))
            .child(f.table(self.pool_table(selected)))
            .child(note(
                "At limit measures elapsed time. Expected wait adds up the time runs spend blocked here.",
            ))
    }

    pub(in crate::cli::tern::upcoming) fn capacity(
        &self,
        upcoming: &Upcoming,
        page: ui::Col<()>,
        f: &Filters,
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
        let card = layout::card("Slot occupancy by time", Icon::Chart).key("occupancy");
        let (card, peak) = if slots.busy > 0.0 {
            let (chart, peak) = self.capacity_chart(upcoming);
            (card.child(chart), peak)
        } else {
            (
                card.child(layout::empty(
                    "No projected slot use",
                    Icon::Chart,
                    "Try a longer range. Work without a duration estimate is not included.",
                )),
                0.0,
            )
        };
        let card = card.meta(format!(
            "Peak {} · {} – {}",
            percent(peak),
            from.with_timezone(&Local).format("%m/%d %H:%M"),
            to.with_timezone(&Local).format("%m/%d %H:%M"),
        ));
        self.overview(upcoming, page, stats)
            .child(card)
            .child(self.pools(selected, f))
    }

    pub(in crate::cli::tern::upcoming) fn waits(
        &self,
        upcoming: &Upcoming,
        page: ui::Col<()>,
        f: &Filters,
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
            .child(self.waits_by_resource(selected, f))
            .child(self.longest_waits(upcoming))
            .child(self.tracked(upcoming, f))
            .child(self.follow_ups(upcoming, selected))
    }

    fn waits_by_resource(&self, selected: Option<usize>, f: &Filters) -> ui::Card<()> {
        let card = layout::card("Waits by resource", Icon::Gauge).key("wait-resources");
        let pools = &self.projection.pools;
        let preflight_index = pools.len();
        let total_pools = pools.len() + usize::from(self.projection.preflight.is_some());
        let ordered = std::iter::once((0, &pools[0]))
            .chain(
                self.projection
                    .preflight
                    .as_ref()
                    .map(|pool| (preflight_index, pool)),
            )
            .chain(pools.iter().enumerate().skip(1));
        let rows: Vec<_> = ordered
            .filter_map(|(index, pool)| {
                let used = pool_use(pool, selected);
                let status = if used.waiting > 0.0 {
                    TextCell::new("Delayed").dot(Tone::Warning)
                } else if used.full > 0.0 {
                    TextCell::new("At limit").dot(Tone::Info)
                } else {
                    return None;
                };
                Some(
                    TableRow::new(index.to_string())
                        .cell("pool", self.pool_name(index))
                        .cell("capacity", pool.limit.to_string())
                        .cell("peak", number(used.peak))
                        .cell("full", duration(used.full))
                        .cell("wait", duration(used.waiting))
                        .cell("status", status),
                )
            })
            .collect();
        if rows.is_empty() {
            return card.child(layout::empty(
                "No projected resource contention",
                Icon::Check,
                "All execution slots and resource pools stay within their limits in this range.",
            ));
        }
        let others = total_pools - rows.len();
        let (from, to) = self.bounds(selected);
        let card = card
            .child(note(format!("{} – {} · Local time", clock(from), clock(to))))
            .child(
                f.table(ui::table()
                    .key("resource-waits")
                    .col(Column::new("pool", "Resource").priority(6.).grow(1.))
                    .col(numeric("capacity", "Limit", 2.))
                    .col(numeric("peak", "Peak in use", 1.))
                    .col(numeric("full", "At limit", 4.))
                    .col(numeric("wait", "Expected wait", 5.))
                    .col(Column::new("status", "Status").priority(3.))
                    .rows(rows)),
            )
            .child(note(
                "At limit measures elapsed time. Expected wait adds up the time runs spend blocked here.",
            ));
        match others {
            0 => card,
            1 => card.child(note("1 other pool has no projected waits.")),
            _ => card.child(note(format!(
                "{others} other pools have no projected waits."
            ))),
        }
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

    fn tracked(&self, upcoming: &Upcoming, f: &Filters) -> ui::Card<()> {
        let section = layout::card("Runs at refresh", Icon::Activity).key("tracked-runs");
        let count = self.running.len() + self.queued.len() + self.locked.len();
        if count == 0 {
            return section.child(layout::empty(
                "No runs in flight",
                Icon::Activity,
                "The forecast starts without active runs, queued runs, or task locks.",
            ));
        }
        let tracked = &upcoming.estimates.tracked;
        let mut rows = Vec::with_capacity(count);
        for &(index, remaining) in &self.running {
            let run = &tracked[index];
            let (state, tone) = if run.awaiting_stop {
                ("Stopping", Tone::Warning)
            } else if run.status == RunStatus::Starting {
                ("Starting", Tone::Info)
            } else {
                ("Working", Tone::Info)
            };
            let remains = remaining.map_or_else(
                || "remaining time unknown".to_owned(),
                |secs| format!("{} estimated remaining", duration(secs)),
            );
            rows.push(tracked_run_row(run, state, tone, remains));
        }
        for &(index, known) in &self.queued {
            let run = &tracked[index];
            let (state, tone) = match upcoming.estimates.probes.get(&run.id) {
                Some(ProbeProgress::Running) => ("Queued · Preflight", Tone::Info),
                Some(ProbeProgress::Passed) => ("Queued · Screened", Tone::Success),
                None => ("Queued", crate::cli::tern::status_tone(RunStatus::Queued)),
            };
            let timing = if known {
                format!("due {}", clock(run.scheduled_at))
            } else {
                format!("due {} · not estimated", clock(run.scheduled_at))
            };
            rows.push(tracked_run_row(run, state, tone, timing));
        }
        for &index in &self.locked {
            rows.push(tracked_run_row(
                &tracked[index],
                "Holds task lock",
                Tone::Warning,
                "lock not modeled",
            ));
        }
        section.child(
            f.table(
                ui::table()
                    .key("queue-runs")
                    .selectable(true)
                    .col(Column::new("task", "Task").priority(4.).grow(1.))
                    .col(Column::new("state", "State").priority(3.))
                    .col(Column::new("timing", "Forecast note").priority(2.).grow(1.))
                    .col(Column::new("id", "Run ID").priority(1.).mono(true))
                    .rows(rows),
            ),
        )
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
                    "Reset the time bucket to see checks in the full range.",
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

fn pool_use(pool: &PoolUse, bucket: Option<usize>) -> BucketUse {
    match bucket {
        Some(index) => pool.buckets[index],
        None => BucketUse {
            busy: pool.busy,
            peak: pool.peak,
            full: pool.full,
            waiting: pool.waiting,
        },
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

fn tracked_run_row(
    run: &RunRecord,
    state: &str,
    tone: Tone,
    timing: impl Into<ui::Cell>,
) -> TableRow {
    let id = &run.id;
    let short_id = id
        .char_indices()
        .rev()
        .nth(7)
        .filter(|&(start, _)| start > 0)
        .map_or_else(
            || TextCell::new(id),
            |(start, _)| TextCell::new(format!("…{}", &id[start..])),
        )
        .title(id);
    TableRow::new(id)
        .cell("task", &run.task_id)
        .cell("state", TextCell::new(state).dot(tone))
        .cell("timing", timing)
        .cell("id", short_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::tern::upcoming::{buckets::Buckets, estimate::Estimate};
    use crate::store::timeline::testing::run;
    use chrono::TimeDelta;
    use serde_json::json;
    use tern_sdk::ui::Node;

    fn window() -> (DateTime<Utc>, DateTime<Utc>) {
        let now: DateTime<Utc> = "2026-01-01T00:00:00Z".parse().unwrap();
        (now, now + TimeDelta::hours(2))
    }

    fn fixture() -> (Upcoming, Forecast) {
        let (now, until) = window();
        let config = crate::config::parse(
            r#"
[settings]
max_concurrent = 4

[settings.resource_limits]
browser = 1
cpu = 1
idle = 1

[defaults]
repo = "/tmp"
base_branch = "main"
timezone = "UTC"

[tasks.first]
enabled = true
prompt = "Check"
dtstart = "2026-01-01T00:03:00"
rrule = "FREQ=DAILY;COUNT=1"
resources = ["browser", "cpu"]

[tasks.second]
enabled = true
prompt = "Check"
dtstart = "2026-01-01T00:04:00"
rrule = "FREQ=DAILY;COUNT=1"
resources = ["browser"]

[tasks.background]
enabled = true
prompt = "Check"
dtstart = "2026-01-01T01:01:00"
rrule = "FREQ=DAILY;COUNT=1"
"#,
        )
        .unwrap();
        let overrides = Default::default();
        let mut upcoming = Upcoming::default();
        assert!(
            upcoming
                .list(
                    &config,
                    &overrides,
                    now,
                    Some((until, Buckets::hourly(now, until, &Utc))),
                )
                .is_empty()
        );
        for row in &mut upcoming.rows {
            row.estimate = Some(Estimate {
                occurrences: 1,
                launched: 1,
                rate: 1.0,
                run_secs: 300.0,
                ..Default::default()
            });
        }
        let mut queued = run("queued-12345678", "second", now, RunStatus::Queued);
        queued.released = false;
        upcoming.estimates.tracked = vec![queued];
        let forecast = Scenario::new(&upcoming, &config, &overrides, now, until).dashboard();
        (upcoming, forecast)
    }

    fn child<'a>(parent: &'a Node<()>, key: &str) -> &'a Node<()> {
        parent
            .child_nodes()
            .iter()
            .find(|node| node.props().get("key").and_then(serde_json::Value::as_str) == Some(key))
            .unwrap()
    }

    #[test]
    fn capacity_explains_low_occupancy_on_a_percent_scale() {
        let (upcoming, forecast) = fixture();
        let page = Node::from(forecast.capacity(&upcoming, ui::col(), &Filters::default()));
        let card = child(&page, "occupancy");
        let chart = child(card, "slot-occupancy").props();
        assert_eq!(chart["kind"], "area");
        assert_eq!(chart["unit"], "%");
        assert_eq!(chart["labels"], json!(["00:00", "01:00"]));
        assert_eq!(chart["marks"][0]["value"], 100.0);

        let (from, to) = window();
        assert_eq!(
            card.props()["meta"],
            format!(
                "Peak 4% · {} – {}",
                from.with_timezone(&Local).format("%m/%d %H:%M"),
                to.with_timezone(&Local).format("%m/%d %H:%M"),
            )
        );
    }

    #[test]
    fn waits_show_only_delays_and_saturated_pools_for_the_selected_range() {
        let (mut upcoming, forecast) = fixture();
        let page = Node::from(forecast.waits(&upcoming, ui::col(), &Filters::default()));
        let card = child(&page, "wait-resources");
        let rows = child(card, "resource-waits").props()["rows"]
            .as_array()
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["cells"]["pool"], "browser");
        assert_eq!(rows[0]["cells"]["wait"], "4m");
        assert_eq!(rows[0]["cells"]["status"]["text"], "Delayed");
        assert_eq!(rows[1]["cells"]["pool"], "cpu");
        assert_eq!(rows[1]["cells"]["status"]["text"], "At limit");
        assert!(card.child_nodes().iter().any(|node| {
            node.props().get("text").and_then(serde_json::Value::as_str)
                == Some("3 other pools have no projected waits.")
        }));

        upcoming
            .forecast_bucket
            .clone_from(&upcoming.buckets.list[1].id);
        let page = Node::from(forecast.waits(&upcoming, ui::col(), &Filters::default()));
        let card = child(&page, "wait-resources");
        assert!(card.child_nodes().iter().any(|node| {
            node.kind() == "empty"
                && node
                    .props()
                    .get("title")
                    .and_then(serde_json::Value::as_str)
                    == Some("No projected resource contention")
        }));
        assert!(!card.child_nodes().iter().any(|node| node.kind() == "table"));
    }

    #[test]
    fn waits_tabulates_tracked_runs_with_their_full_selection_ids() {
        let (upcoming, forecast) = fixture();
        let page = Node::from(forecast.waits(&upcoming, ui::col(), &Filters::default()));
        let table = child(child(&page, "tracked-runs"), "queue-runs");
        assert_eq!(table.kind(), "table");
        assert_eq!(table.props()["selectable"], true);
        let columns: Vec<_> = table.props()["cols"]
            .as_array()
            .unwrap()
            .iter()
            .map(|column| column["head"].as_str().unwrap())
            .collect();
        assert_eq!(columns, ["Task", "State", "Forecast note", "Run ID"]);

        let row = &table.props()["rows"][0];
        assert_eq!(row["id"], "queued-12345678");
        assert_eq!(row["cells"]["task"], "second");
        assert_eq!(
            row["cells"]["state"],
            json!({"text": "Queued", "dot": "neutral"}),
        );
        assert_eq!(
            row["cells"]["id"],
            json!({"text": "…12345678", "title": "queued-12345678"}),
        );
    }

    #[test]
    fn preflight_pool_appears_in_capacity_waits_and_longest_without_panicking() {
        let (now, until) = window();
        let config = crate::config::parse(
            r#"
[settings]
max_concurrent = 2
max_preflight_concurrent = 1

[defaults]
repo = "/tmp"
base_branch = "main"
timezone = "UTC"

[tasks.first]
enabled = true
prompt = "Check"
dtstart = "2026-01-01T00:05:00"
rrule = "FREQ=DAILY;COUNT=1"
probe = ["true"]

[tasks.second]
enabled = true
prompt = "Check"
dtstart = "2026-01-01T00:05:00"
rrule = "FREQ=DAILY;COUNT=1"
probe = ["true"]
"#,
        )
        .unwrap();
        let overrides = Default::default();
        let mut upcoming = Upcoming::default();
        assert!(
            upcoming
                .list(
                    &config,
                    &overrides,
                    now,
                    Some((until, Buckets::hourly(now, until, &Local))),
                )
                .is_empty()
        );
        let probe_only = Estimate {
            occurrences: 1,
            launched: 0,
            rate: 0.0,
            run_secs: 0.0,
            probe: crate::cli::tern::upcoming::estimate::Phase {
                weight: 1.0,
                secs: 60.0,
            },
            stopped: Default::default(),
            preparation_secs: 60.0,
            worktree_secs: 0.0,
        };
        for row in &mut upcoming.rows {
            row.estimate = Some(probe_only);
        }
        let mut active_screen = run(
            "screen-1",
            "first",
            now - TimeDelta::minutes(1),
            RunStatus::Queued,
        );
        active_screen.released = false;
        upcoming.estimates.tracked.push(active_screen);
        upcoming
            .estimates
            .probes
            .insert("screen-1".into(), ProbeProgress::Running);

        let forecast = Scenario::new(&upcoming, &config, &overrides, now, until).dashboard();
        let cap_page = Node::from(forecast.capacity(&upcoming, ui::col(), &Filters::default()));
        let pool_rows = child(child(&cap_page, "resources"), "resource-use").props()["rows"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(pool_rows[0]["cells"]["pool"], "Execution slots");
        assert_eq!(pool_rows[1]["cells"]["pool"], "Preflight slots");
        assert_eq!(pool_rows[1]["cells"]["capacity"], "1");

        let waits_page = Node::from(forecast.waits(&upcoming, ui::col(), &Filters::default()));
        let wait_rows =
            child(child(&waits_page, "wait-resources"), "resource-waits").props()["rows"]
                .as_array()
                .unwrap()
                .clone();
        assert!(
            wait_rows
                .iter()
                .any(|row| row["cells"]["pool"] == "Preflight slots"
                    && row["cells"]["status"]["text"] == "Delayed"),
            "{wait_rows:?}"
        );
        let longest_text = tern_sdk::View::new().main(waits_page).plain(200);
        assert!(longest_text.contains("Preflight slots"), "{longest_text}");
        assert!(
            longest_text.contains("Queued · Preflight"),
            "{longest_text}"
        );
    }
}
