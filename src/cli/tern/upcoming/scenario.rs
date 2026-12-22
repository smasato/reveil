//! The load ahead under one configuration, held against its capacity, and
//! the same window under two configurations side by side.

pub(super) mod prediction;

use super::buckets::Buckets;
use super::estimate::{Estimate, Estimates, SAMPLE, WINDOW_DAYS, missing};
use super::forecast::{self, Capacity, Holder, Job, PoolUse, Projection};
use super::{Upcoming, local};
use crate::config::Config;
use crate::model::{Override, RunStatus, Task};
use crate::paths::Paths;
use crate::store::Store;
use crate::store::timeline::{PendingCheck, ProbeProgress, Sampled};
use chrono::{DateTime, Datelike, Local, NaiveDate, TimeDelta, Utc};
use eyre::Result;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Launched runs of a task whose transcripts are read for its price.
const PRICED: usize = 20;

/// What a share of the projection stands for.
#[derive(Clone, Copy)]
enum Source {
    /// A queued run, by its place among the tracked runs.
    Queued(usize),
    /// A scheduled occurrence, by its place among the rows.
    Row(usize),
    /// A pending check, by its place among the scenario's checks.
    Check(usize),
}

/// A pending check that the configuration keeps.
pub(super) struct Check<'a> {
    pub pending: &'a PendingCheck,
    /// Place in the saved checks of the same reload.
    index: usize,
    /// When it may start: at its own time, or once the manual override
    /// that holds its task back is due.
    pub ready: DateTime<Utc>,
    pub estimate: Option<Estimate>,
    /// Index of its time bucket.
    pub bucket: usize,
}

/// What a set of runs adds up to.
#[derive(Clone, Copy, Default)]
struct Load {
    count: usize,
    /// Of those, the runs with an estimate.
    known: usize,
    launches: f64,
    secs: f64,
    preparation: f64,
}

impl Load {
    fn add(&mut self, estimate: Option<Estimate>) {
        self.count += 1;
        if let Some(estimate) = estimate {
            self.known += 1;
            self.launches += estimate.rate;
            self.secs += estimate.load_secs();
            self.preparation += estimate.preparation_secs;
        }
    }

    fn plus(mut self, other: &Self) -> Self {
        self.count += other.count;
        self.known += other.known;
        self.launches += other.launches;
        self.secs += other.secs;
        self.preparation += other.preparation;
        self
    }

    /// `value` of the estimated runs: a floor while some runs have no
    /// estimate, and unknown rather than zero when none of them has one.
    fn known<T>(&self, value: T) -> Option<T> {
        (self.known > 0 || self.count == 0).then_some(value)
    }
}

/// The share of the time `limit` holders have in `secs` seconds that
/// `busy` holder-seconds take.
fn share(busy: f64, limit: usize, secs: f64) -> Option<f64> {
    let capacity = limit as f64 * secs;
    (capacity > 0.0).then(|| busy / capacity)
}

#[derive(Clone, Copy)]
enum Limitation {
    Usage,
    Budget,
    TaskLock,
    Reschedule,
    FollowUpRequests,
}

impl Limitation {
    fn key(self) -> &'static str {
        match self {
            Self::Usage => "usage",
            Self::Budget => "budget",
            Self::TaskLock => "task_lock",
            Self::Reschedule => "reschedule",
            Self::FollowUpRequests => "follow_up_requests",
        }
    }
}

/// The rows of a timeline, the checks that wait for its tasks and the runs
/// in flight, held against the capacity of its configuration.
pub(super) struct Scenario<'a> {
    upcoming: &'a Upcoming,
    config: &'a Config,
    edges: Vec<DateTime<Utc>>,
    /// The pending checks of the window, in the order dispatch takes them.
    pub checks: Vec<Check<'a>>,
    /// Checks due in the window but held past the window or their expiry.
    withheld_checks: Vec<Check<'a>>,
    /// What each job of the projection stands for.
    sources: Vec<Source>,
    projection: Projection,
    /// Tracked runs that hold a slot, each with the seconds it is expected
    /// to go on.
    running: Vec<(usize, Option<f64>)>,
    /// Tracked runs that wait for a slot, and whether each has an estimate.
    queued: Vec<(usize, bool)>,
    /// Tracked runs that keep their task locked until a person acts.
    locked: Vec<usize>,
}

impl<'a> Scenario<'a> {
    /// Project `upcoming`, which lists `config` after `now` through `until`
    /// with the store read for it, onto the slots and resources of `config`.
    pub fn new(
        upcoming: &'a Upcoming,
        config: &'a Config,
        overrides: &BTreeMap<String, Override>,
        now: DateTime<Utc>,
        until: DateTime<Utc>,
    ) -> Self {
        let estimates = &upcoming.estimates;
        let limits = &config.settings.resource_limits;
        let capacity = Capacity {
            slots: config.settings.max_concurrent,
            preflight_slots: config.settings.max_preflight_concurrent,
            resources: limits.values().copied().collect(),
            tasks: config
                .tasks
                .values()
                .map(|task| {
                    let held = task.resources.iter();
                    held.filter_map(|name| limits.keys().position(|limited| limited == name))
                        .collect()
                })
                .collect(),
        };
        // The tasks of a configuration are in the order of their IDs.
        let ids: Vec<&str> = config.tasks.keys().map(String::as_str).collect();
        let place = |task: &str| ids.binary_search(&task).ok();

        let (mut jobs, mut sources, mut holders) = (Vec::new(), Vec::new(), Vec::new());
        let (mut running, mut queued, mut locked) = (Vec::new(), Vec::new(), Vec::new());
        for (index, run) in estimates.tracked.iter().enumerate() {
            let progress = estimates.probes.get(&run.id);
            let estimate = estimates.get(&run.task_id).map(|e| {
                if progress == Some(&ProbeProgress::Passed) {
                    e.after_probe()
                } else {
                    e
                }
            });
            if run.status.holds_slot() || run.awaiting_stop {
                // A run is expected to last as long as its task's runs do
                // on average. One that has outlasted them has no expected
                // end.
                let mut remaining: Option<f64> = None;
                if let Some((estimate, since)) = estimate.zip(run.started_at) {
                    let task = place(&run.task_id);
                    let elapsed = (now - since).as_seconds_f64();
                    let mut reserve = |task, probing: bool, weight: f64, duration: f64| {
                        let secs = duration - elapsed;
                        if secs <= 0.0 || weight <= 0.0 {
                            return None;
                        }
                        remaining = Some(remaining.unwrap_or_default().max(secs));
                        let until = now + TimeDelta::microseconds((secs * 1e6) as i64);
                        holders.push(Holder {
                            task,
                            weight,
                            until,
                            probing,
                        });
                        Some(until)
                    };
                    if progress == Some(&ProbeProgress::Running) {
                        if let Some(end) = reserve(None, true, 1.0, estimate.probe.secs)
                            && let Some(task) = task
                            && (estimate.rate > 0. || estimate.stopped.weight > 0.)
                        {
                            jobs.push(Job::new(
                                end,
                                task,
                                false,
                                Estimate {
                                    probe: Default::default(),
                                    ..estimate
                                },
                            ));
                            sources.push(Source::Queued(index));
                        }
                    } else if run.prompt_submitted || run.segment > 0 {
                        reserve(task, false, 1., estimate.run_secs);
                    } else {
                        reserve(task, false, estimate.rate, estimate.run_secs);
                        reserve(task, false, estimate.stopped.weight, estimate.stopped.secs);
                    }
                }
                running.push((index, remaining));
            } else if run.status == RunStatus::Queued && !run.released {
                // The daemon cancels a queued run whose task is gone or
                // disabled, unless a person asked for the run.
                let eligible = |task: &Task| task.enabled || run.manual;
                let Some(task) =
                    place(&run.task_id).filter(|_| eligible(&config.tasks[&run.task_id]))
                else {
                    continue;
                };
                if progress == Some(&ProbeProgress::Running) {
                    if let Some(estimate) = estimate {
                        let elapsed = (now - run.updated_at).as_seconds_f64().max(0.0);
                        let secs = estimate.probe.secs - elapsed;
                        let end = if secs > 0.0 {
                            let until = now + TimeDelta::microseconds((secs * 1e6) as i64);
                            holders.push(Holder {
                                task: None,
                                weight: 1.0,
                                until,
                                probing: true,
                            });
                            until
                        } else {
                            now
                        };
                        if estimate.rate > 0. || estimate.stopped.weight > 0. {
                            jobs.push(Job::new(
                                end,
                                task,
                                false,
                                Estimate {
                                    probe: Default::default(),
                                    ..estimate
                                },
                            ));
                            sources.push(Source::Queued(index));
                        }
                    }
                } else if let Some(estimate) =
                    estimate.filter(|estimate| estimate.load_secs() > 0.0)
                {
                    jobs.push(Job::new(run.scheduled_at.min(now), task, false, estimate));
                    sources.push(Source::Queued(index));
                }
                queued.push((index, estimate.is_some()));
            } else if run.status.blocks_task() && !run.released {
                locked.push(index);
            }
        }
        for (index, row) in upcoming.rows.iter().enumerate() {
            if let Some(estimate) = row.estimate.filter(|estimate| estimate.load_secs() > 0.0)
                && let Some(task) = place(&row.task)
            {
                jobs.push(Job::new(row.at, task, false, estimate));
                sources.push(Source::Row(index));
            }
        }
        let (mut checks, mut withheld_checks) = (Vec::new(), Vec::new());
        for (index, pending) in estimates.pending.iter().enumerate() {
            let check = &pending.check;
            if check.due_at > until || check.expires_at <= now {
                continue;
            }
            // The daemon starts no check for a task that asks for none,
            // and drops those of a task whose definition changed.
            let Some(task) = config.tasks.get(&check.task_id).filter(|task| {
                task.enabled
                    && task.follow_up
                    && task.execution_fingerprint() == pending.fingerprint
            }) else {
                continue;
            };
            // A manual override holds the task's checks back until its
            // own run.
            let ready = overrides
                .get(&task.id)
                .filter(|held| {
                    held.is_future_at(now) && held.source_run.is_none() && !held.usage_deferred
                })
                .map_or(check.due_at, |held| held.due_at.max(check.due_at));
            let plan = Check {
                pending,
                index,
                ready,
                estimate: estimates.check(&task.id),
                bucket: upcoming.buckets.index(ready, &Local),
            };
            if ready <= until && ready < check.expires_at {
                checks.push(plan);
            } else {
                withheld_checks.push(plan);
            }
        }
        for (index, check) in checks.iter().enumerate() {
            if let Some(estimate) = check.estimate.filter(|estimate| estimate.load_secs() > 0.0)
                && let Some(task) = place(&check.pending.check.task_id)
            {
                jobs.push(Job::new(check.ready, task, true, estimate));
                sources.push(Source::Check(index));
            }
        }
        let edges = upcoming.buckets.edges(now, until, &Local);
        Self {
            upcoming,
            config,
            projection: forecast::project(&capacity, &holders, &jobs, &edges),
            edges,
            checks,
            withheld_checks,
            sources,
            running,
            queued,
            locked,
        }
    }

    /// The name of pool `index` of the projection.
    fn pool_name(&self, index: usize) -> &str {
        if index == self.projection.pools.len() {
            return "preflight";
        }
        let mut resources = self.config.settings.resource_limits.keys();
        match index.checked_sub(1) {
            Some(resource) => resources.nth(resource).map_or("", String::as_str),
            None => "slots",
        }
    }

    /// What can change the load ahead and has no place in the projection,
    /// named only where the configuration or the tracked runs make it
    /// possible.
    fn not_projected(&self) -> Vec<Limitation> {
        let any = |has: fn(&Task) -> bool| {
            let mut enabled = self.config.tasks.values().filter(|task| task.enabled);
            enabled.any(has)
        };
        [
            (Limitation::Usage, self.config.settings.usage.is_some()),
            (Limitation::Budget, any(|task| task.budget.is_some())),
            (Limitation::TaskLock, !self.locked.is_empty()),
            (
                Limitation::Reschedule,
                any(|task| task.reschedule.is_some()),
            ),
            (Limitation::FollowUpRequests, any(|task| task.follow_up)),
        ]
        .into_iter()
        .filter_map(|(what, possible)| possible.then_some(what))
        .collect()
    }

    /// What has no estimate is left out of the projection, not guessed.
    fn unknown(&self) -> [usize; 4] {
        [
            self.upcoming
                .rows
                .iter()
                .filter(|row| row.estimate.is_none())
                .count(),
            self.checks
                .iter()
                .filter(|check| check.estimate.is_none())
                .count(),
            self.running
                .iter()
                .filter(|(_, remaining)| remaining.is_none())
                .count(),
            self.queued.iter().filter(|(_, known)| !known).count(),
        ]
    }

    /// The pending checks of the window, apart from the occurrences of the
    /// schedule: each as the daemon saved it, with its local time and, when
    /// a manual override holds it back, the time it may start at. Their load
    /// is a floor while some have no estimate, and unknown when none has.
    pub fn follow_ups(&self) -> Value {
        let mut load = Load::default();
        let pending: Vec<Value> = self
            .checks
            .iter()
            .map(|check| {
                load.add(check.estimate);
                let saved = &check.pending.check;
                let mut entry = json!(saved);
                entry["local"] = local(saved.due_at).into();
                if check.ready != saved.due_at {
                    entry["ready_at"] = json!(check.ready);
                }
                entry
            })
            .collect();
        json!({
            "count": load.count,
            "unestimated": load.count - load.known,
            "expected_launches": load.known(load.launches),
            "expected_secs": load.known(load.secs),
            "expected_preparation_secs": load.known(load.preparation),
            "pending": pending,
        })
    }

    /// The projection as data: how full the slots and each limited resource
    /// get, what waits and for which of them, the runs in flight it starts
    /// from, and what it could not weigh or does not model.
    pub fn json(&self) -> Value {
        let projection = &self.projection;
        let tracked = &self.upcoming.estimates.tracked;
        let window = (self.edges[self.edges.len() - 1] - self.edges[0]).as_seconds_f64();
        let pool = |used: &PoolUse| {
            json!({
                "limit": used.limit,
                "busy_secs": used.busy,
                "use": share(used.busy, used.limit, window),
                "peak": used.peak,
                "peak_at": used.peak_at,
                "full_secs": used.full,
                "waiting_secs": used.waiting,
            })
        };
        let names = self.config.settings.resource_limits.keys();
        let resources: Map<String, Value> = names
            .zip(&projection.pools[1..])
            .map(|(name, used)| (name.clone(), pool(used)))
            .collect();
        let longest: Vec<Value> = projection
            .longest
            .iter()
            .map(|delay| {
                let mut entry = match self.sources[delay.job] {
                    Source::Queued(index) => {
                        let run = &tracked[index];
                        json!({
                            "task": run.task_id,
                            "due": run.scheduled_at,
                            "kind": "queued",
                            "run": run.id,
                        })
                    }
                    Source::Row(index) => {
                        let row = &self.upcoming.rows[index];
                        json!({"task": row.task, "due": row.at, "kind": row.origin.kind()})
                    }
                    Source::Check(index) => {
                        let check = &self.checks[index].pending.check;
                        json!({
                            "task": check.task_id,
                            "due": check.due_at,
                            "kind": "follow_up",
                            "key": check.key,
                        })
                    }
                };
                entry["wait_secs"] = delay.secs.into();
                entry["for"] = self.pool_name(delay.pool).into();
                entry
            })
            .collect();
        let run = |index: usize| {
            let run = &tracked[index];
            json!({"run": run.id, "task": run.task_id})
        };
        let running: Vec<Value> = self
            .running
            .iter()
            .map(|&(index, remaining)| {
                let mut entry = run(index);
                entry["remaining_secs"] = remaining.into();
                entry
            })
            .collect();
        let queued: Vec<Value> = self.queued.iter().map(|&(index, _)| run(index)).collect();
        let locked: Vec<Value> = self
            .locked
            .iter()
            .map(|&index| {
                let mut entry = run(index);
                entry["status"] = json!(tracked[index].status);
                entry
            })
            .collect();
        let waiting: f64 = projection
            .pools
            .iter()
            .chain(projection.preflight.iter())
            .map(|used| used.waiting)
            .sum();
        let [occurrences, checks, unknown_running, unknown_queued] = self.unknown();
        let mut value = json!({
            "slots": pool(&projection.pools[0]),
            "resources": resources,
            "waits": {
                "expected_runs": projection.delayed,
                "expected_secs": waiting,
                "longest": longest,
            },
            "skipped": projection.skipped,
            "beyond": {
                "busy_secs": projection.beyond,
                "waiting_runs": projection.unstarted,
            },
            "running": running,
            "queued": queued,
            "locked": locked,
            "unknown": {
                "occurrences": occurrences,
                "follow_ups": checks,
                "running": unknown_running,
                "queued": unknown_queued,
            },
            "not_projected": self.not_projected().into_iter().map(Limitation::key).collect::<Vec<_>>(),
        });
        if let Some(preflight) = &projection.preflight {
            value["preflight"] = pool(preflight);
        }
        value
    }

    /// What bucket `index`, `secs` long when whole, holds of the
    /// projection: the time the slots and each limited resource are held
    /// inside it, by runs that are due in it or spill into it, the most
    /// holders at once, and the time runs spend waiting.
    pub fn bucket(&self, index: usize, secs: i64) -> Value {
        let pools = &self.projection.pools;
        let used = |pool: &PoolUse| {
            let bucket = pool.buckets[index];
            json!({
                "busy_secs": bucket.busy,
                "use": share(bucket.busy, pool.limit, secs as f64),
                "peak": bucket.peak,
            })
        };
        let names = self.config.settings.resource_limits.keys();
        let resources: Map<String, Value> = names
            .zip(&pools[1..])
            .map(|(name, pool)| (name.clone(), used(pool)))
            .collect();
        let mut value = json!({
            "slots": used(&pools[0]),
            "resources": resources,
            "waiting_secs": self.projection.waiting[index],
        });
        if let Some(preflight) = &self.projection.preflight {
            value["preflight"] = used(preflight);
        }
        value
    }
}

/// What the launched runs of a task cost, by the transcripts omp saved.
#[derive(Clone, Copy, Default)]
struct Price {
    /// Launched runs looked at.
    runs: u32,
    /// Of those, the runs whose transcript could be read.
    priced: u32,
    usd: f64,
    /// Requests in those transcripts that have no price.
    unpriced: u64,
}

impl Price {
    /// What the newest launched runs of `task` among its sampled runs
    /// cost. A conversation that omp did not save, that is gone or that
    /// cannot be read prices nothing.
    fn read(store: &Store, sampled: Sampled, task: &str, since: DateTime<Utc>) -> Result<Self> {
        let mut price = Self::default();
        let transcripts = store.launch_transcripts(sampled, task, since, SAMPLE)?;
        for transcript in transcripts.into_iter().take(PRICED) {
            price.runs += 1;
            let spent = transcript.map(|path| crate::costs::total_spend(&path));
            let Some(Ok(Some(lines))) = spent else {
                continue;
            };
            price.priced += 1;
            for line in lines {
                price.usd += line.spend.cost;
                price.unpriced += line.spend.unpriced;
            }
        }
        Ok(price)
    }

    /// Mean dollars of a launched run: unknown without a transcript.
    fn per_launch(&self) -> Option<f64> {
        (self.priced > 0).then(|| self.usd / f64::from(self.priced))
    }
}

/// The most the budget of `task` lets it spend on the local days and ISO
/// weeks that the window touches, before the launch that crosses a limit.
fn allowance(task: &Task, now: DateTime<Utc>, until: DateTime<Utc>) -> Option<f64> {
    let budget = task.budget?;
    let zone: chrono_tz::Tz = task.timezone.parse().ok()?;
    let date = |at: DateTime<Utc>| at.with_timezone(&zone).date_naive();
    let monday =
        |date: NaiveDate| date - TimeDelta::days(i64::from(date.weekday().num_days_from_monday()));
    let (first, last) = (date(now), date(until));
    let days = (last - first).num_days() + 1;
    let weeks = (monday(last) - monday(first)).num_days() / 7 + 1;
    [
        budget.daily_usd.map(|usd| usd * days as f64),
        budget.weekly_usd.map(|usd| usd * weeks as f64),
    ]
    .into_iter()
    .flatten()
    .reduce(f64::min)
}

/// One configuration's side of a comparison.
struct Side<'a> {
    /// The occurrences and the checks of each task in the window.
    loads: BTreeMap<&'a str, [Load; 2]>,
    forecast: Value,
    errors: Vec<Value>,
}

impl Side<'_> {
    /// Whether runs of `kind` of `task` are expected to start omp.
    fn launches(&self, task: &str, kind: usize) -> bool {
        self.loads
            .get(task)
            .is_some_and(|loads| loads[kind].launches > 0.0)
    }

    /// Whether the window holds runs of `kind` of `task`.
    fn holds(&self, task: &str, kind: usize) -> bool {
        self.loads
            .get(task)
            .is_some_and(|loads| loads[kind].count > 0)
    }
}

/// What `task` adds up to on one side, or nothing when the side does not
/// schedule it. The cost is unknown while a kind of run that is expected to
/// launch has no price.
fn task_side(
    task: Option<&Task>,
    loads: Option<&[Load; 2]>,
    prices: &[Price; 2],
    now: DateTime<Utc>,
    until: DateTime<Utc>,
) -> Value {
    let Some(task) = task else {
        return Value::Null;
    };
    let loads = loads.copied().unwrap_or_default();
    let all = loads[0].plus(&loads[1]);
    let mut usd = all.known(0.0);
    for (load, price) in loads.iter().zip(prices) {
        if load.launches > 0.0 {
            usd = usd
                .zip(price.per_launch())
                .map(|(usd, each)| usd + load.launches * each);
        }
    }
    let mut side = json!({
        "occurrences": loads[0].count,
        "follow_ups": loads[1].count,
        "expected_launches": all.known(all.launches),
        "expected_secs": all.known(all.secs),
        "expected_preparation_secs": all.known(all.preparation),
        "expected_usd": usd,
    });
    if let Some(allowed) = allowance(task, now, until) {
        side["budget_usd"] = allowed.into();
        side["over_budget"] = usd.is_some_and(|usd| usd > allowed).into();
    }
    side
}

/// What a side adds up to over all its tasks. The cost counts the launches
/// that have a price; `unpriced_launches` are those that have none.
fn summary(side: Side<'_>, prices: &BTreeMap<&str, [Price; 2]>) -> Value {
    let mut total = [Load::default(); 2];
    let (mut usd, mut unpriced) = (None, 0.0);
    for (task, loads) in &side.loads {
        for kind in 0..2 {
            let load = loads[kind];
            total[kind] = total[kind].plus(&load);
            match prices[task][kind].per_launch() {
                Some(each) => usd = Some(usd.unwrap_or(0.0) + load.launches * each),
                None => unpriced += load.launches,
            }
        }
    }
    let all = total[0].plus(&total[1]);
    // Nothing that launches costs nothing; launches without a price cost
    // an unknown amount.
    let usd = usd.or((unpriced == 0.0).then_some(0.0));
    let mut value = json!({
        "occurrences": total[0].count,
        "follow_ups": total[1].count,
        "unestimated": all.count - all.known,
        "expected_launches": all.known(all.launches),
        "expected_secs": all.known(all.secs),
        "expected_preparation_secs": all.known(all.preparation),
        "expected_usd": all.known(()).and(usd),
        "unpriced_launches": unpriced,
    });
    value["forecast"] = side.forecast;
    value["errors"] = side.errors.into();
    value
}

/// The numbers of a side that a comparison subtracts.
const DELTAS: [(&str, &str); 11] = [
    ("occurrences", "/occurrences"),
    ("follow_ups", "/follow_ups"),
    ("expected_launches", "/expected_launches"),
    ("expected_secs", "/expected_secs"),
    ("expected_preparation_secs", "/expected_preparation_secs"),
    ("expected_usd", "/expected_usd"),
    ("slot_busy_secs", "/forecast/slots/busy_secs"),
    ("slot_peak", "/forecast/slots/peak"),
    ("delayed_runs", "/forecast/waits/expected_runs"),
    ("waiting_secs", "/forecast/waits/expected_secs"),
    ("skipped", "/forecast/skipped"),
];

/// How much more the candidate has of the number at `pointer`: unknown
/// when either side is.
fn difference(current: &Value, candidate: &Value, pointer: &str) -> Value {
    let (before, after) = (current.pointer(pointer), candidate.pointer(pointer));
    let whole = before
        .and_then(Value::as_i64)
        .zip(after.and_then(Value::as_i64));
    let real = before
        .and_then(Value::as_f64)
        .zip(after.and_then(Value::as_f64));
    match (whole, real) {
        (Some((before, after)), _) => json!(after - before),
        (None, Some((before, after))) => json!(after - before),
        (None, None) => Value::Null,
    }
}

/// The window after `now` through `until` under the current configuration
/// and under a candidate, in that order: both read at the same instant,
/// weighed by the same run history and started from the same runs in
/// flight, with the overrides and pending checks each would keep.
///
/// `current` and `candidate` hold what each side adds up to and its
/// capacity `forecast`; `delta` what the candidate has more of; `tasks`
/// each task either side schedules, with the estimate and the price behind
/// its numbers; `unknown` the tasks whose load or cost could not be
/// estimated, or whose history is that of another schedule or definition;
/// and `basis` the history all of it rests on.
pub(super) fn compare<'a>(
    paths: &Paths,
    configs: [&'a Config; 2],
    saved: &[Override],
    now: DateTime<Utc>,
    until: DateTime<Utc>,
) -> Value {
    let scheduled = |config: &'a Config, id: &str| config.tasks.get(id).filter(|task| task.enabled);
    let ids: BTreeSet<&'a str> = configs
        .into_iter()
        .flat_map(|config| config.tasks.values())
        .filter(|task| task.enabled)
        .map(|task| task.id.as_str())
        .collect();
    let mut estimates = Estimates::default();
    // Unreadable run history costs the estimates, not the schedules.
    let history = estimates.refresh(paths, ids.iter().copied(), now);
    let mut sides = Vec::with_capacity(2);
    for config in configs {
        // The daemon discards an override that the configuration it loads
        // no longer fits.
        let overrides: BTreeMap<String, Override> = saved
            .iter()
            .filter(|value| {
                value
                    .invalid_for(config.tasks.get(&value.task_id))
                    .is_none()
            })
            .map(|value| (value.task_id.clone(), value.clone()))
            .collect();
        let mut upcoming = Upcoming {
            estimates: std::mem::take(&mut estimates),
            ..Upcoming::default()
        };
        let failed = upcoming.list(config, &overrides, now, Some((until, Buckets::default())));
        upcoming
            .rows
            .retain(|row| failed.iter().all(|(task, _)| *task != row.task));
        let side = {
            let scenario = Scenario::new(&upcoming, config, &overrides, now, until);
            let mut loads = BTreeMap::<&'a str, [Load; 2]>::new();
            for row in &upcoming.rows {
                if let Some(id) = ids.get(row.task.as_str()) {
                    loads.entry(*id).or_default()[0].add(row.estimate);
                }
            }
            for check in &scenario.checks {
                if let Some(id) = ids.get(check.pending.check.task_id.as_str()) {
                    loads.entry(*id).or_default()[1].add(check.estimate);
                }
            }
            Side {
                loads,
                forecast: scenario.json(),
                errors: failed
                    .iter()
                    .map(|(task, error)| json!({"task": task, "error": error}))
                    .collect(),
            }
        };
        sides.push(side);
        // The other side is weighed by the same reading of the store.
        estimates = upcoming.estimates;
    }

    // Only a task that is expected to launch has a price worth reading.
    let since = now - TimeDelta::days(WINDOW_DAYS);
    let store = match &history {
        Ok(()) if paths.database.try_exists().unwrap_or(false) => {
            Store::open_readonly(&paths.database).ok()
        }
        _ => None,
    };
    let priced = |task: &str, kind: usize| {
        let sampled = [Sampled::Occurrences, Sampled::FollowUps][kind];
        match &store {
            Some(store) if sides.iter().any(|side| side.launches(task, kind)) => {
                Price::read(store, sampled, task, since).unwrap_or_default()
            }
            _ => Price::default(),
        }
    };
    let prices: BTreeMap<&str, [Price; 2]> = ids
        .iter()
        .map(|id| (*id, [priced(id, 0), priced(id, 1)]))
        .collect();

    let unreadable = history.is_err();
    let mut tasks = Map::new();
    let (mut no_estimate, mut no_price) = (Vec::new(), Vec::new());
    let (mut redefined, mut rescheduled) = (Vec::new(), Vec::new());
    let mut unpriced_requests = 0;
    for id in &ids {
        let [old, new] = configs.map(|config| scheduled(config, id));
        let changed: Vec<&str> = match (old, new) {
            (Some(old), Some(new)) => [
                (
                    "schedule",
                    old.schedule_fingerprint() != new.schedule_fingerprint(),
                ),
                (
                    "definition",
                    old.execution_fingerprint() != new.execution_fingerprint(),
                ),
                ("resources", old.resources != new.resources),
                ("budget", old.budget != new.budget),
            ]
            .into_iter()
            .filter(|(_, differs)| *differs)
            .map(|(what, _)| what)
            .collect(),
            _ => Vec::new(),
        };
        let change = match (old, new) {
            (None, _) => "added",
            (_, None) => "removed",
            _ if changed.is_empty() => "unchanged",
            _ => "changed",
        };
        let estimate = estimates.get(id);
        let [price, check_price] = prices[id];
        let mut entry = json!({
            "change": change,
            "launch_rate": estimate.map(|estimate| estimate.rate),
            // A task that never started omp has no run to average.
            "run_secs": estimate
                .filter(|estimate| estimate.launched > 0)
                .map(|estimate| estimate.run_secs),
            "usd_per_launch": price.per_launch(),
            "launched_runs": price.runs,
            "priced_runs": price.priced,
            "unpriced_requests": price.unpriced,
            "current": task_side(old, sides[0].loads.get(id), &prices[id], now, until),
            "candidate": task_side(new, sides[1].loads.get(id), &prices[id], now, until),
        });
        if !changed.is_empty() {
            entry["changed"] = json!(changed);
        }
        if estimate.is_none() {
            entry["missing"] = missing(estimates.sample(id), unreadable).into();
        }
        let checked = estimates.check(id);
        if sides.iter().any(|side| side.holds(id, 1)) {
            let mut checks = json!({
                "launch_rate": checked.map(|estimate| estimate.rate),
                "run_secs": checked
                    .filter(|estimate| estimate.launched > 0)
                    .map(|estimate| estimate.run_secs),
                "usd_per_launch": check_price.per_launch(),
                "priced_runs": check_price.priced,
            });
            if checked.is_none() {
                checks["missing"] = missing(estimates.check_sample(id), unreadable).into();
            }
            entry["follow_ups"] = checks;
        }
        tasks.insert((*id).to_owned(), entry);

        let held = |kind: usize| sides.iter().any(|side| side.holds(id, kind));
        if (estimate.is_none() && held(0)) || (checked.is_none() && held(1)) {
            no_estimate.push(*id);
        }
        let launching = |kind: usize| sides.iter().any(|side| side.launches(id, kind));
        if (price.per_launch().is_none() && launching(0))
            || (check_price.per_launch().is_none() && launching(1))
        {
            no_price.push(*id);
        }
        unpriced_requests += price.unpriced + check_price.unpriced;
        if changed.contains(&"definition") {
            redefined.push(*id);
        }
        if changed.contains(&"schedule") {
            rescheduled.push(*id);
        }
    }

    let mut value = json!({
        "now": now,
        "until": until,
        "unknown": {
            "no_estimate": no_estimate,
            "no_price": no_price,
            "unpriced_requests": unpriced_requests,
            "changed_definition": redefined,
            "changed_schedule": rescheduled,
        },
        "basis": {
            "sample_limit": SAMPLE,
            "history_days": WINDOW_DAYS,
            "priced_runs_limit": PRICED,
        },
    });
    if let Err(error) = history {
        value["basis"]["error"] = format!("{error:#}").into();
    }
    value["tasks"] = tasks.into();
    let mut sides = sides.into_iter().map(|side| summary(side, &prices));
    let (current, candidate) = (
        sides.next().unwrap_or_default(),
        sides.next().unwrap_or_default(),
    );
    value["delta"] = DELTAS
        .iter()
        .map(|(name, pointer)| (*name, difference(&current, &candidate, pointer)))
        .collect();
    value["current"] = current;
    value["candidate"] = candidate;
    value
}
