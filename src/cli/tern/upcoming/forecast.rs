//! The expected load held against what the daemon can run at once: the
//! execution slots and the resources of `[settings.resource_limits]`.
//!
//! This is an expected value, not a dispatch plan. Each outcome holds its
//! observed share of a slot for its mean duration. A probe uses no named
//! resources; its continuation competes for them only when the probe ends.
//! Shares queue the way the daemon dispatches. The oldest goes first, one
//! that waits for a resource lets those behind it pass, an extra check goes
//! after the ordinary queue, and an occurrence that comes due while an
//! earlier one of its task still waits is skipped.
//!
//! With chances of 0 and 1 that is the daemon's own queue. In between it
//! understates the waiting: runs that only sometimes start collide more
//! often than their shares do.

use super::estimate::{Estimate, Phase};
use chrono::{DateTime, Utc};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, VecDeque};

/// A share below this is rounding residue.
const EPS: f64 = 1e-9;
/// Runs named as those that wait longest.
const LONGEST: usize = 5;

/// What runs hold while they work.
pub(super) struct Capacity {
    /// Runs the daemon starts side by side.
    pub slots: usize,
    /// Concurrent pre-launch screening checks outside execution slots.
    pub preflight_slots: usize,
    /// For each limited resource, the number of runs that may hold it.
    pub resources: Vec<usize>,
    /// For each task, the places in `resources` of those its runs hold.
    pub tasks: Vec<Vec<usize>>,
}

impl Capacity {
    /// The resources a run of `task` holds: none when the configuration no
    /// longer has its task.
    fn held_by(&self, task: Option<usize>) -> &[usize] {
        match task {
            Some(task) => &self.tasks[task],
            None => &[],
        }
    }
}

/// A run that may start in the window.
pub(super) struct Job {
    /// When it joins the queue: at the window's start when it is already
    /// due.
    pub due: DateTime<Utc>,
    /// Place of its task in [`Capacity::tasks`].
    pub task: usize,
    /// An extra check, which the daemon starts only after the ordinary
    /// queue.
    pub check: bool,
    /// Expected share of the run that starts omp.
    pub weight: f64,
    /// Seconds a started run holds its slot.
    pub secs: f64,
    probe: Phase,
    stopped: Phase,
}

impl Job {
    pub fn new(due: DateTime<Utc>, task: usize, check: bool, estimate: Estimate) -> Self {
        Self {
            due,
            task,
            check,
            weight: estimate.rate,
            secs: estimate.run_secs,
            probe: estimate.probe,
            stopped: estimate.stopped,
        }
    }
}

/// A run that holds an execution or preflight slot when the window starts.
pub(super) struct Holder {
    /// Place of its task in [`Capacity::tasks`], when the configuration
    /// has the task.
    pub task: Option<usize>,
    /// Expected share of the run that goes on to its expected end.
    pub weight: f64,
    pub until: DateTime<Utc>,
    /// True when the holder occupies a preflight screening slot rather than an
    /// execution slot.
    pub probing: bool,
}

/// Occupancy and contention inside one time bucket.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct BucketUse {
    pub busy: f64,
    pub peak: f64,
    pub full: f64,
    pub waiting: f64,
}

/// The use of the slots or of one resource over the window.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct PoolUse {
    pub limit: usize,
    /// Expected holder-seconds inside the window.
    pub busy: f64,
    /// Most expected holders at once, and when that began.
    pub peak: f64,
    pub peak_at: Option<DateTime<Utc>>,
    /// Seconds without room for another run.
    pub full: f64,
    /// Expected run-seconds that runs waited for room here.
    pub waiting: f64,
    pub buckets: Vec<BucketUse>,
}

/// How long a run is expected to wait for its start.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Delay {
    /// Place of the run among the jobs.
    pub job: usize,
    pub secs: f64,
    /// What it waited for last: 0 for a slot, or one more than the place
    /// of a resource.
    pub pool: usize,
}

#[derive(Debug, Default)]
pub(super) struct Projection {
    /// The slots, then each resource in the order given.
    pub pools: Vec<PoolUse>,
    /// Dedicated preflight screening pool when `preflight_slots > 0`.
    pub preflight: Option<PoolUse>,
    /// Expected run-seconds of waiting inside each bucket.
    pub waiting: Vec<f64>,
    /// Expected number of runs that start late.
    pub delayed: f64,
    /// The starts that waited longest, longest first.
    pub longest: Vec<Delay>,
    /// The longest wait that had not ended when the window closed.
    pub oldest_waiter: Option<Delay>,
    /// Expected launches lost because an earlier run of the task still
    /// waited when its next occurrence came due.
    pub skipped: f64,
    /// Expected slot-seconds past the window of runs that started by its
    /// end.
    pub beyond: f64,
    /// Expected runs still waiting when the window ends.
    pub unstarted: f64,
}

struct Waiting {
    job: usize,
    weight: f64,
    secs: f64,
    arrived: i64,
    probing: bool,
    delayed: bool,
}

struct Running {
    weight: f64,
    task: Option<usize>,
    probing: bool,
    /// Only a screening phase can return to the queue for execution.
    continuation: Option<(usize, bool)>,
}

/// The queued shares of one task's ordinary runs, or of its checks.
#[derive(Default)]
struct Line {
    entries: VecDeque<Waiting>,
    /// What the entries add up to.
    weight: f64,
    /// The pool that kept the line from starting at the last dispatch.
    kept_by: usize,
}

struct Sim<'a> {
    capacity: &'a Capacity,
    jobs: &'a [Job],
    /// The bounds of the buckets, in microseconds since the Unix epoch.
    edges: Vec<i64>,
    /// The bucket `clock` is in.
    bucket: usize,
    clock: i64,
    /// Expected holders of each pool: the slots, then each resource.
    held: Vec<f64>,
    /// Queued shares that each pool keeps from starting.
    kept: Vec<f64>,
    preflight_held: f64,
    preflight_kept: f64,
    /// Started shares by when they end, with their place in `shares`.
    running: BinaryHeap<Reverse<(i64, usize)>>,
    /// Each started share and the task whose resources it holds.
    shares: Vec<Running>,
    /// A line for the ordinary runs of each task, then one for the checks
    /// of each.
    lines: Vec<Line>,
    /// Entries in all lines.
    waiting: usize,
    /// For each job, the share that started, the share-seconds it waited
    /// and the pool it waited for.
    started: Vec<(f64, f64, usize)>,
    out: Projection,
}

impl Sim<'_> {
    /// Count `weight` more of a run as holding either a preflight slot or an
    /// execution slot plus its task's resources; less for a negative weight.
    fn hold(&mut self, task: Option<usize>, probing: bool, weight: f64) {
        if probing && self.capacity.preflight_slots > 0 {
            self.preflight_held += weight;
            if self.preflight_held.abs() < EPS {
                self.preflight_held = 0.0;
            }
            return;
        }
        let capacity = self.capacity;
        let resources = capacity.held_by(task).iter().map(|resource| resource + 1);
        for pool in std::iter::once(0).chain(resources) {
            let held = &mut self.held[pool];
            *held += weight;
            if held.abs() < EPS {
                *held = 0.0;
            }
        }
    }

    /// Start a share of a run of `task` that ends at `until`.
    fn start(&mut self, run: Running, until: i64) {
        self.hold(run.task, run.probing, run.weight);
        self.running.push(Reverse((until, self.shares.len())));
        self.shares.push(run);
    }

    /// Give back what the shares that end by `at` held.
    fn release(&mut self, at: i64) {
        while let Some(&Reverse((until, share))) = self.running.peek()
            && until <= at
        {
            self.running.pop();
            let Running {
                weight,
                task,
                probing,
                continuation,
            } = self.shares[share];
            self.hold(task, probing, -weight);
            if let Some((job, delayed)) = continuation {
                self.enqueue(
                    job,
                    at,
                    weight / self.jobs[job].probe.weight,
                    false,
                    delayed,
                );
            }
        }
    }

    /// Let time pass until `to`, counting what is held and what waits.
    fn advance(&mut self, to: i64) {
        while self.clock < to {
            // A bucket that ends at the clock holds no more time.
            while self.bucket + 2 < self.edges.len() && self.edges[self.bucket + 1] <= self.clock {
                self.bucket += 1;
            }
            let stop = if self.bucket + 2 < self.edges.len() {
                to.min(self.edges[self.bucket + 1])
            } else {
                to
            };
            let secs = (stop - self.clock) as f64 / 1e6;
            let since = DateTime::from_timestamp_micros(self.clock);
            let record = |used: &mut PoolUse,
                          held: f64,
                          kept: f64,
                          bucket_idx: usize,
                          wait_acc: &mut f64| {
                let (busy, waiting) = (held * secs, kept * secs);
                used.busy += busy;
                used.waiting += waiting;
                *wait_acc += waiting;
                let bucket = &mut used.buckets[bucket_idx];
                bucket.busy += busy;
                bucket.peak = bucket.peak.max(held);
                bucket.waiting += waiting;
                if held > used.peak + EPS {
                    (used.peak, used.peak_at) = (held, since);
                }
                if held > used.limit as f64 - EPS {
                    used.full += secs;
                    bucket.full += secs;
                }
            };
            for (pool, used) in self.out.pools.iter_mut().enumerate() {
                record(
                    used,
                    self.held[pool],
                    self.kept[pool],
                    self.bucket,
                    &mut self.out.waiting[self.bucket],
                );
            }
            if let Some(used) = self.out.preflight.as_mut() {
                record(
                    used,
                    self.preflight_held,
                    self.preflight_kept,
                    self.bucket,
                    &mut self.out.waiting[self.bucket],
                );
            }
            self.clock = stop;
        }
    }

    /// Put job `index` in its task's line.
    fn arrive(&mut self, index: usize) {
        let job = &self.jobs[index];
        let queued = if job.check {
            0.0
        } else {
            self.lines[job.task].weight.min(1.0)
        };
        self.out.skipped += job.weight * queued;
        self.enqueue(
            index,
            self.clock,
            1.0 - queued,
            job.probe.weight > EPS,
            false,
        );
    }

    fn enqueue(&mut self, index: usize, arrived: i64, scale: f64, probing: bool, delayed: bool) {
        let job = &self.jobs[index];
        let line = &mut self.lines[job.task + usize::from(job.check) * self.capacity.tasks.len()];
        let mut push = |phase: Phase| {
            let weight = phase.weight * scale;
            if weight > EPS {
                line.entries.push_back(Waiting {
                    job: index,
                    weight,
                    secs: phase.secs,
                    arrived,
                    probing,
                    delayed,
                });
                line.weight += weight;
                self.waiting += 1;
            }
        };
        if probing {
            push(job.probe);
        } else {
            push(Phase {
                weight: job.weight,
                secs: job.secs,
            });
            push(job.stopped);
        }
    }

    /// The share of a run of `task` that can start, and the pool that
    /// limits it. Without a free slot the daemon looks at no run, whatever
    /// its resources.
    fn room(&self, task: usize) -> (f64, usize) {
        let mut least = (self.capacity.slots as f64 - self.held[0], 0);
        if least.0 > EPS {
            for &resource in &self.capacity.tasks[task] {
                let room = self.capacity.resources[resource] as f64 - self.held[resource + 1];
                if room < least.0 {
                    least = (room, resource + 1);
                }
            }
        }
        least
    }

    /// Start what has room at `at`, in the order the daemon walks its
    /// queue: the ordinary runs oldest first, then the checks. A line that
    /// finds no room is counted as kept by the pool that has none.
    fn dispatch(&mut self, at: i64) {
        self.kept.fill(0.0);
        self.preflight_kept = 0.0;
        if self.waiting == 0 {
            return;
        }
        let (jobs, tasks) = (self.jobs, self.capacity.tasks.len());
        let preflight_pool = self.out.pools.len();
        let head = |line: usize, entry: &Waiting| {
            Reverse((line >= tasks, jobs[entry.job].due, entry.job, line))
        };
        let mut heads: BinaryHeap<_> = self
            .lines
            .iter()
            .enumerate()
            .filter_map(|(line, queued)| queued.entries.front().map(|entry| head(line, entry)))
            .collect();
        while let Some(Reverse((_, _, _, index))) = heads.pop() {
            let task = index % tasks;
            let probing = self.lines[index].entries[0].probing;
            let (room, pool) = if probing {
                if self.capacity.preflight_slots > 0 {
                    (
                        self.capacity.preflight_slots as f64 - self.preflight_held,
                        preflight_pool,
                    )
                } else {
                    (self.capacity.slots as f64 - self.held[0], 0)
                }
            } else {
                self.room(task)
            };
            let line = &mut self.lines[index];
            if room <= EPS {
                line.kept_by = pool;
                if pool == preflight_pool {
                    self.preflight_kept += line.weight;
                } else {
                    self.kept[pool] += line.weight;
                }
                continue;
            }
            let entry = line.entries.front_mut().expect("a listed line holds a run");
            let (job, share) = (entry.job, entry.weight.min(room));
            let (secs, delayed) = (entry.secs, entry.delayed);
            let waited = (at - entry.arrived) as f64 / 1e6;
            entry.weight -= share;
            let rest = entry.weight;
            line.weight -= share;
            if rest <= EPS {
                line.entries.pop_front();
                self.waiting -= 1;
            }
            let kept_by = line.kept_by;
            match line.entries.front() {
                // What is left of the line is looked at again in its turn.
                Some(entry) => heads.push(head(index, entry)),
                // No residue stays for the next occurrence to be weighed
                // against.
                None => line.weight = 0.0,
            }
            self.start(
                Running {
                    weight: share,
                    task: (!probing).then_some(task),
                    probing,
                    continuation: probing.then_some((job, delayed || waited > 0.0)),
                },
                at + (secs * 1e6).round() as i64,
            );
            let started = &mut self.started[job];
            if probing || jobs[job].probe.weight <= EPS {
                started.0 += share;
            }
            if waited > 0.0 {
                started.1 += share * waited;
                started.2 = kept_by;
                if !delayed {
                    self.out.delayed += share;
                }
            }
        }
    }

    /// The projection once the window has ended.
    fn finish(mut self) -> Projection {
        let end = self.clock;
        self.out.beyond = self
            .running
            .iter()
            .map(|&Reverse((until, share))| {
                self.shares[share].weight * (until - end).max(0) as f64 / 1e6
            })
            .sum();
        self.out.unstarted = self.lines.iter().map(|line| line.weight).sum();
        let mut longest: Vec<Delay> = self
            .started
            .iter()
            .enumerate()
            .filter(|(_, started)| started.1 > 0.0)
            .map(|(job, &(share, waited, pool))| Delay {
                job,
                secs: waited / share,
                pool,
            })
            .collect();
        longest.sort_by(|a, b| b.secs.total_cmp(&a.secs).then(a.job.cmp(&b.job)));
        longest.truncate(LONGEST);
        self.out.longest = longest;
        self.out.oldest_waiter = self
            .lines
            .iter()
            .filter_map(|line| {
                let entry = line.entries.front()?;
                let job = entry.job;
                let arrived = entry.arrived;
                (arrived < end).then_some((arrived, job, line.kept_by))
            })
            .min()
            .map(|(arrived, job, pool)| Delay {
                job,
                pool,
                secs: (end - arrived) as f64 / 1e6,
            });
        self.out
    }
}

/// Hold `jobs`, given in the order the daemon takes runs that are due at
/// the same instant, against `capacity` from `edges[0]` through the last
/// of `edges`, with `holders` at work when the window starts. `edges`
/// parts the window into buckets: at least its two ends, in order.
pub(super) fn project(
    capacity: &Capacity,
    holders: &[Holder],
    jobs: &[Job],
    edges: &[DateTime<Utc>],
) -> Projection {
    let edges: Vec<i64> = edges.iter().map(|edge| edge.timestamp_micros()).collect();
    let (start, end) = (edges[0], edges[edges.len() - 1]);
    let buckets = edges.len() - 1;
    let limits = std::iter::once(capacity.slots).chain(capacity.resources.iter().copied());
    let pools: Vec<PoolUse> = limits
        .map(|limit| PoolUse {
            limit,
            buckets: vec![BucketUse::default(); buckets],
            ..PoolUse::default()
        })
        .collect();
    let preflight = (capacity.preflight_slots > 0).then(|| PoolUse {
        limit: capacity.preflight_slots,
        buckets: vec![BucketUse::default(); buckets],
        ..PoolUse::default()
    });
    let mut sim = Sim {
        capacity,
        jobs,
        edges,
        bucket: 0,
        clock: start,
        held: vec![0.0; pools.len()],
        kept: vec![0.0; pools.len()],
        preflight_held: 0.0,
        preflight_kept: 0.0,
        running: BinaryHeap::new(),
        shares: Vec::new(),
        lines: (0..2 * capacity.tasks.len())
            .map(|_| Line::default())
            .collect(),
        waiting: 0,
        started: vec![(0.0, 0.0, 0); jobs.len()],
        out: Projection {
            pools,
            preflight,
            waiting: vec![0.0; buckets],
            ..Projection::default()
        },
    };
    for holder in holders {
        let until = holder.until.timestamp_micros();
        if until > start && holder.weight > EPS {
            sim.start(
                Running {
                    task: holder.task,
                    weight: holder.weight,
                    probing: holder.probing,
                    continuation: None,
                },
                until,
            );
        }
    }
    // Stable: runs due at the same instant keep the order they came in.
    let mut order: Vec<usize> = (0..jobs.len()).collect();
    order.sort_by_key(|&job| jobs[job].due);
    let arrival = |job: usize| jobs[job].due.timestamp_micros().max(start);
    let mut next = 0;
    loop {
        let due = order.get(next).map(|&job| arrival(job));
        let freed = sim.running.peek().map(|&Reverse((until, _))| until);
        let Some(at) = due.into_iter().chain(freed).min() else {
            break;
        };
        // What happens past the window is not its load.
        if at > end {
            break;
        }
        sim.advance(at);
        sim.release(at);
        while let Some(&job) = order.get(next)
            && arrival(job) <= at
        {
            sim.arrive(job);
            next += 1;
        }
        sim.dispatch(at);
    }
    sim.advance(end);
    sim.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeDelta;

    /// The instant `secs` seconds into the window.
    fn at(secs: i64) -> DateTime<Utc> {
        "2026-01-01T00:00:00Z".parse::<DateTime<Utc>>().unwrap() + TimeDelta::seconds(secs)
    }

    fn job(task: usize, due: i64, weight: f64, secs: f64) -> Job {
        Job {
            due: at(due),
            task,
            check: false,
            weight,
            secs,
            probe: Phase::default(),
            stopped: Phase::default(),
        }
    }

    /// `slots` slots, resources with the limits given, and tasks that hold
    /// the listed ones of them.
    fn capacity(slots: usize, resources: &[usize], tasks: &[&[usize]]) -> Capacity {
        Capacity {
            slots,
            preflight_slots: 0,
            resources: resources.to_vec(),
            tasks: tasks.iter().map(|held| held.to_vec()).collect(),
        }
    }

    fn delay(job: usize, secs: f64, pool: usize) -> Delay {
        Delay { job, secs, pool }
    }

    #[test]
    fn a_run_waits_for_a_slot_and_its_time_spills_into_the_next_bucket() {
        let one = capacity(1, &[], &[&[], &[]]);
        // Both come due ten minutes before the hour ends.
        let jobs = [job(0, 3000, 1.0, 1200.0), job(1, 3000, 1.0, 600.0)];
        let edges = [at(0), at(3600), at(7200)];
        let projection = project(&one, &[], &jobs, &edges);

        let slots = &projection.pools[0];
        assert_eq!((slots.limit, slots.busy, slots.full), (1, 1800.0, 1800.0));
        assert_eq!((slots.peak, slots.peak_at), (1.0, Some(at(3000))));
        // The second run starts in the next hour, where most of the work is.
        assert_eq!(
            slots.buckets,
            [
                BucketUse {
                    busy: 600.0,
                    peak: 1.0,
                    full: 600.0,
                    waiting: 600.0,
                },
                BucketUse {
                    busy: 1200.0,
                    peak: 1.0,
                    full: 1200.0,
                    waiting: 600.0,
                },
            ]
        );
        assert_eq!(slots.waiting, 1200.0);
        assert_eq!(projection.waiting, [600.0, 600.0]);
        assert_eq!(projection.delayed, 1.0);
        assert_eq!(projection.longest, [delay(1, 1200.0, 0)]);
        assert_eq!(
            (projection.skipped, projection.beyond, projection.unstarted),
            (0.0, 0.0, 0.0)
        );
    }

    #[test]
    fn a_run_that_waits_for_a_resource_lets_those_behind_it_pass() {
        // The first two tasks share a browser; the third needs none.
        let limited = capacity(2, &[1], &[&[0], &[0], &[]]);
        let jobs = [
            job(0, 0, 1.0, 600.0),
            job(1, 0, 1.0, 600.0),
            job(2, 0, 1.0, 300.0),
        ];
        let projection = project(&limited, &[], &jobs, &[at(0), at(3600)]);

        let (slots, browser) = (&projection.pools[0], &projection.pools[1]);
        // The third run took the second slot while the second waited.
        assert_eq!((slots.busy, slots.peak, slots.full), (1500.0, 2.0, 300.0));
        assert_eq!(slots.waiting, 0.0);
        assert_eq!(
            (browser.limit, browser.busy, browser.peak, browser.full),
            (1, 1200.0, 1.0, 1200.0)
        );
        assert_eq!(browser.waiting, 600.0);
        assert_eq!(projection.delayed, 1.0);
        assert_eq!(projection.longest, [delay(1, 600.0, 1)]);
    }

    #[test]
    fn shares_fill_a_slot_before_any_of_them_waits() {
        let one = capacity(1, &[], &[&[], &[], &[]]);
        // Each of three tasks starts omp every other time.
        let jobs = [
            job(0, 0, 0.5, 600.0),
            job(1, 0, 0.5, 600.0),
            job(2, 0, 0.5, 600.0),
        ];
        let projection = project(&one, &[], &jobs, &[at(0), at(3600)]);

        let slots = &projection.pools[0];
        assert_eq!((slots.busy, slots.peak, slots.full), (900.0, 1.0, 600.0));
        assert_eq!(slots.waiting, 300.0);
        assert_eq!(projection.delayed, 0.5);
        assert_eq!(projection.longest, [delay(2, 600.0, 0)]);
    }

    #[test]
    fn an_occurrence_is_skipped_while_an_earlier_one_of_its_task_still_waits() {
        let one = capacity(1, &[], &[&[], &[]]);
        let jobs = [
            job(0, 0, 1.0, 3600.0),
            job(1, 600, 1.0, 60.0),
            // The task lock drops these two: the run before them is queued.
            job(1, 1200, 1.0, 60.0),
            job(1, 1800, 0.5, 60.0),
        ];
        let projection = project(&one, &[], &jobs, &[at(0), at(7200)]);

        assert_eq!(projection.skipped, 1.5);
        assert_eq!(projection.delayed, 1.0);
        assert_eq!(projection.pools[0].waiting, 3000.0);
        assert_eq!(projection.pools[0].busy, 3660.0);
        assert_eq!(projection.longest, [delay(1, 3000.0, 0)]);
        assert_eq!(projection.unstarted, 0.0);
    }

    #[test]
    fn a_probe_can_finish_while_a_resource_is_full_and_only_its_continuation_waits() {
        let cap = capacity(2, &[1], &[&[0], &[0]]);
        let mut checked = job(1, 0, 0.25, 60.);
        checked.probe = Phase {
            weight: 1.,
            secs: 10.,
        };
        checked.stopped = Phase {
            weight: 0.75,
            secs: 4.,
        };
        let out = project(&cap, &[], &[job(0, 0, 1., 30.), checked], &[at(0), at(120)]);
        assert_eq!(out.pools[0].busy, 58.);
        assert_eq!(out.pools[1].busy, 48.);
        assert_eq!(out.pools[1].waiting, 20.);
        assert_eq!(out.longest, [delay(1, 20., 1)]);
    }

    #[test]
    fn preflight_slots_screen_without_consuming_execution_slots_or_resources() {
        let mut cap = capacity(1, &[1], &[&[0], &[0]]);
        cap.preflight_slots = 2;
        let mut checked = job(1, 0, 0.25, 60.);
        checked.probe = Phase {
            weight: 1.,
            secs: 10.,
        };
        checked.stopped = Phase {
            weight: 0.75,
            secs: 4.,
        };
        let out = project(&cap, &[], &[job(0, 0, 1., 30.), checked], &[at(0), at(120)]);
        // Execution slot is full during [0, 30), yet the probe ran in [0, 10)
        // on the dedicated preflight pool.
        assert_eq!(out.preflight.as_ref().unwrap().busy, 10.);
        assert_eq!(out.pools[0].busy, 48.);
        assert_eq!(out.pools[1].busy, 48.);
        assert_eq!(out.pools[0].waiting, 20.);
        assert_eq!(out.longest, [delay(1, 20., 0)]);
    }

    #[test]
    fn a_check_goes_after_the_ordinary_queue_and_the_window_cuts_what_is_left() {
        let one = capacity(1, &[], &[&[], &[]]);
        let working = [Holder {
            task: Some(0),
            weight: 1.0,
            until: at(300),
            probing: false,
        }];
        // The check is listed first and due no later, yet it goes last.
        let jobs = [
            Job {
                check: true,
                ..job(1, 0, 1.0, 400.0)
            },
            job(0, 0, 1.0, 200.0),
        ];
        let projection = project(&one, &working, &jobs, &[at(0), at(600)]);

        let slots = &projection.pools[0];
        assert_eq!(
            (slots.busy, slots.full, slots.waiting),
            (600.0, 600.0, 800.0)
        );
        assert_eq!((slots.peak, slots.peak_at), (1.0, Some(at(0))));
        assert_eq!(projection.delayed, 2.0);
        assert_eq!(projection.longest, [delay(0, 500.0, 0), delay(1, 300.0, 0)]);
        // The check started at 500 and runs 300 seconds past the window.
        assert_eq!((projection.beyond, projection.unstarted), (300.0, 0.0));

        // A window that ends before the check gets its slot leaves it waiting.
        let cut = project(&one, &working, &jobs, &[at(0), at(400)]);
        assert_eq!((cut.pools[0].busy, cut.pools[0].waiting), (400.0, 700.0));
        assert_eq!((cut.beyond, cut.unstarted), (100.0, 1.0));
        assert_eq!(cut.longest, [delay(1, 300.0, 0)]);
        assert_eq!(cut.oldest_waiter, Some(delay(0, 400.0, 0)));
    }
}
