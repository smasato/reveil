//! What `status` says about capacity: who holds the execution slots and the
//! resources of `[settings.resource_limits]`, and what keeps each queued
//! run from starting.

use super::*;
use serde::Serialize;

/// One thing that keeps a queued run from starting.
#[derive(Clone, Serialize)]
struct Wait<'a> {
    /// `config`, `paused`, `tern`, `global`, `resource`, `task_lock`,
    /// `task`, `budget`, `usage` or `worker`.
    kind: &'static str,
    reason: String,
    /// The resource without room, for `resource`.
    #[serde(skip_serializing_if = "Option::is_none")]
    resource: Option<&'a str>,
    /// The runs that hold what this one waits for: the holders, then the
    /// queued runs ahead of it that take the room left.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    blockers: Vec<&'a str>,
}

impl Wait<'_> {
    fn new(kind: &'static str, reason: String) -> Self {
        Self {
            kind,
            reason,
            resource: None,
            blockers: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Serialize)]
struct RunRef<'a> {
    run: &'a str,
    task: &'a str,
}

/// The use of one resource.
struct Pool<'a> {
    limit: usize,
    holders: Vec<RunRef<'a>>,
    /// Queued runs that take room before the runs behind them.
    ahead: Vec<&'a str>,
    /// Queued runs this resource keeps from starting.
    waiting: Vec<RunRef<'a>>,
}

/// A run as `status`, `history` and `show` reply with it.
#[derive(Serialize)]
pub(super) struct Flagged<'a> {
    #[serde(flatten)]
    run: &'a RunRecord,
    #[serde(skip_serializing_if = "Option::is_none")]
    start_deadline: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    resume_blocked: bool,
    /// The daemon releases the run once it verifies that its pull request
    /// was merged.
    auto_clear_candidate: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pr_closed_unmerged: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pr_check: Option<crate::store::pr_watch::PrCheck>,
}

/// A tracked run as `status` shows it.
#[derive(Serialize)]
struct StatusRun<'a> {
    #[serde(flatten)]
    run: Flagged<'a>,
    holds_slot: bool,
    /// Pre-launch screening progress for a queued run (`running` or `passed`).
    #[serde(skip_serializing_if = "Option::is_none")]
    preflight: Option<&'static str>,
    /// Present for a queued run; empty when the next dispatch starts it.
    #[serde(skip_serializing_if = "Option::is_none")]
    waiting: Option<Vec<Wait<'a>>>,
}

/// The resources the task of `run` names.
fn resources_of<'a>(
    config: &'a Config,
    run: &RunRecord,
) -> impl Iterator<Item = &'a str> + use<'a> {
    config
        .tasks
        .get(&run.task_id)
        .into_iter()
        .flat_map(|task| task.resources.iter().map(String::as_str))
}

#[derive(Clone, Copy)]
pub(super) enum Slot<'a> {
    Run(&'a RunRecord),
    Check(&'a FollowUp),
    Poll(&'a str),
}

impl<'a> Slot<'a> {
    fn record(self) -> Option<&'a RunRecord> {
        match self {
            Self::Run(run) => Some(run),
            Self::Check(_) | Self::Poll(_) => None,
        }
    }

    pub(super) fn run(self) -> Option<&'a str> {
        match self {
            Self::Run(run) => Some(&run.id),
            Self::Check(_) | Self::Poll(_) => None,
        }
    }
}

/// The same projection supplies both ordinary queue waits and the room left
/// for follow-ups. In particular, don't choose a worker twice for `status`.
pub(super) struct Capacity<'a> {
    pub resources: ResourceUse<'a>,
    pub slots: Vec<Slot<'a>>,
    pub occupied: usize,
    pub ordinary: usize,
    pub preflight_slots: Vec<Slot<'a>>,
    pub preflight_occupied: usize,
    pub preflight_ordinary: usize,
    pub config: &'a Config,
}

struct Projection<'a> {
    next: queue::Next,
    admission: Admission<'a>,
    room: bool,
}

impl<'a> Capacity<'a> {
    pub(super) fn new(engine: &'a Engine, tracked: &'a [RunRecord]) -> Self {
        let config = &*engine.config;
        let slots: Vec<_> = tracked
            .iter()
            .filter(|run| engine.occupies_slot(run))
            .map(Slot::Run)
            .collect();
        let preflight_slots: Vec<_> = tracked
            .iter()
            .filter(|run| engine.is_screening_running(run))
            .map(Slot::Run)
            .chain(
                engine
                    .polls
                    .active
                    .values()
                    .map(|p| Slot::Poll(&p.run.task_id)),
            )
            .collect();
        Self {
            resources: engine.resource_use(config, slots.iter().filter_map(|slot| slot.record())),
            occupied: slots.len(),
            slots,
            ordinary: 0,
            preflight_occupied: preflight_slots.len(),
            preflight_slots,
            preflight_ordinary: 0,
            config,
        }
    }

    fn project(
        &mut self,
        engine: &Engine,
        run: &'a RunRecord,
        now: DateTime<Utc>,
        screening_only: bool,
    ) -> Result<Option<Projection<'a>>> {
        let Some((next, admission)) =
            engine.queued_admission(run, self.config, &self.resources, now, screening_only)?
        else {
            return Ok(None);
        };
        let room = match next {
            queue::Next::Screen => {
                self.preflight_slots.len() < self.config.settings.max_preflight_concurrent
            }
            queue::Next::Local => self.slots.len() < self.config.settings.max_concurrent,
            queue::Next::Worker(_) => true,
        };
        if room && let Admission::Start(task) = admission {
            match next {
                queue::Next::Screen => {
                    self.preflight_slots.push(Slot::Run(run));
                    self.preflight_ordinary += 1;
                }
                queue::Next::Local => {
                    self.resources.hold(task);
                    self.slots.push(Slot::Run(run));
                    self.ordinary += 1;
                }
                queue::Next::Worker(_) => {}
            }
        }
        Ok(Some(Projection {
            next,
            admission,
            room,
        }))
    }

    /// Warnings also need a projection when there is no `status` request.
    pub(super) fn after_queue(
        engine: &'a Engine,
        tracked: &'a mut [RunRecord],
        now: DateTime<Utc>,
    ) -> Result<Self> {
        tracked.sort_by_key(|run| engine.is_queued_follow_up(run));
        let mut capacity = Self::new(engine, tracked);
        for run in tracked
            .iter()
            .filter(|run| run.status == RunStatus::Queued && !run.released)
        {
            let exec_full = capacity.slots.len() >= capacity.config.settings.max_concurrent;
            if exec_full
                && capacity.preflight_slots.len()
                    >= capacity.config.settings.max_preflight_concurrent
            {
                break;
            }
            capacity.project(engine, run, now, exec_full)?;
        }
        Ok(capacity)
    }
}

impl Engine {
    /// Keep watching a closed PR for a reopen, but ask the user to act.
    pub(super) fn flagged<'a>(&self, run: &'a RunRecord) -> Result<Flagged<'a>> {
        let watching = self.config_error.is_none() && self.pending_pr(run).is_some();
        let pr_closed_unmerged = watching && self.store.pr_closed_unmerged(run)?;
        Ok(Flagged {
            run,
            start_deadline: self.start_deadline(run),
            resume_blocked: run.controls().allows(RunAction::Resume)
                && (self.origin_blocks_resume(&run.id) || self.executed_elsewhere(run)),
            auto_clear_candidate: watching && !pr_closed_unmerged,
            pr_closed_unmerged,
            pr_check: if watching { self.pr_check(run)? } else { None },
        })
    }

    /// What stops every queued run, whatever room there is.
    fn gates<'a>(&self) -> Vec<Wait<'a>> {
        let mut gates = Vec::new();
        if let Some(error) = &self.config_error {
            gates.push(Wait::new(
                "config",
                format!("configuration rejected: {error}"),
            ));
        }
        if let Some(stop) = self.global_stop() {
            gates.push(Wait::new("paused", stop.message()));
        }
        if self.observing_since.is_some() {
            gates.push(Wait::new(
                "observing",
                "Checking Tern before starting queued runs".into(),
            ));
        }
        if self.backend_uncertain() {
            gates.push(Wait::new(
                "tern",
                "Tern does not answer; the queue waits until it does".into(),
            ));
        }
        gates
    }

    /// The reply to `status`. Each queued run carries what `dispatch` would
    /// do with it now: the queue is walked in dispatch order, and a run
    /// that would start takes its slot and resources from the runs behind
    /// it, also while a gate holds the whole queue.
    pub(super) fn status(&self) -> Result<Value> {
        let mut tracked = self.store.tracked()?;
        // Match dispatch_batch: screened follow-ups stay behind ordinary runs.
        tracked.sort_by_key(|run| {
            run.status == RunStatus::Queued && !run.released && self.is_queued_follow_up(run)
        });
        let config = &*self.config;
        let max = config.settings.max_concurrent;
        let max_preflight = config.settings.max_preflight_concurrent;
        let now = Utc::now();
        let mut pools: BTreeMap<&str, Pool> = config
            .settings
            .resource_limits
            .iter()
            .map(|(name, &limit)| {
                let pool = Pool {
                    limit,
                    holders: Vec::new(),
                    ahead: Vec::new(),
                    waiting: Vec::new(),
                };
                (name.as_str(), pool)
            })
            .collect();
        let mut capacity = Capacity::new(self, &tracked);
        for run in capacity.slots.iter().filter_map(|slot| slot.record()) {
            if !self.claims_resources(run) {
                continue;
            }
            for name in resources_of(config, run) {
                if let Some(pool) = pools.get_mut(name) {
                    pool.holders.push(RunRef {
                        run: &run.id,
                        task: &run.task_id,
                    });
                }
            }
        }
        let occupied = capacity.occupied;
        let occupied_preflight = capacity.preflight_occupied;
        let gates = self.gates();
        let mut runs = Vec::with_capacity(tracked.len());
        for run in &tracked {
            let queued = run.status == RunStatus::Queued && !run.released;
            let waiting = if queued {
                let mut waits = gates.clone();
                if let Some(Projection {
                    next,
                    admission,
                    room,
                }) = capacity.project(self, run, now, false)?
                {
                    if let queue::Next::Worker(worker) = &next {
                        waits.push(Wait::new("worker", self.worker_wait(worker, now)));
                    }
                    if !room {
                        if matches!(next, queue::Next::Screen) {
                            let reason = if occupied_preflight >= max_preflight {
                                format!("all {max_preflight} preflight slots are in use")
                            } else {
                                format!(
                                    "runs ahead in the queue take the free preflight slots (limit {max_preflight})"
                                )
                            };
                            waits.push(Wait {
                                blockers: capacity
                                    .preflight_slots
                                    .iter()
                                    .filter_map(|s| s.run())
                                    .collect(),
                                ..Wait::new("preflight", reason)
                            });
                        } else {
                            let reason = if occupied >= max {
                                format!("all {max} execution slots are in use")
                            } else {
                                format!(
                                    "runs ahead in the queue take the free execution slots (limit {max})"
                                )
                            };
                            waits.push(Wait {
                                blockers: capacity.slots.iter().filter_map(|s| s.run()).collect(),
                                ..Wait::new("global", reason)
                            });
                        }
                    }
                    match admission {
                        Admission::Start(task) => {
                            if room && matches!(next, queue::Next::Local) {
                                for name in &task.resources {
                                    if let Some(pool) = pools.get_mut(name.as_str()) {
                                        pool.ahead.push(&run.id);
                                    }
                                }
                            }
                        }
                        Admission::Expired(deadline) => waits.push(Wait::new(
                            "start_deadline_exceeded",
                            queue::expired_summary(deadline),
                        )),
                        Admission::Changed(reason) => {
                            waits.push(Wait::new("state_changed", reason))
                        }
                        Admission::Suspended(reason) => waits.push(Wait::new("paused", reason)),
                        Admission::Ineligible => waits.push(Wait::new(
                            "task",
                            "task removed or automatic scheduling disabled; \
                         the run is cancelled at dispatch"
                                .into(),
                        )),
                        Admission::Locked(blocker) => {
                            let reason = format!(
                                "run {blocker} of this task holds its lock; \
                             this run is skipped at dispatch"
                            );
                            // A run that blocks its task is tracked.
                            let blockers = tracked
                                .iter()
                                .filter(|other| other.id == blocker)
                                .map(|other| other.id.as_str())
                                .collect();
                            waits.push(Wait {
                                blockers,
                                ..Wait::new("task_lock", reason)
                            });
                        }
                        Admission::Full(name, limit) => {
                            let mut held = 0;
                            let mut blockers = Vec::new();
                            if let Some(pool) = pools.get_mut(name) {
                                held = pool.holders.len();
                                blockers.extend(pool.holders.iter().map(|holder| holder.run));
                                blockers.extend(&pool.ahead);
                                pool.waiting.push(RunRef {
                                    run: &run.id,
                                    task: &run.task_id,
                                });
                            }
                            let reason = if held >= limit {
                                format!("resource '{name}' is at its limit of {limit}")
                            } else {
                                format!(
                                    "runs ahead in the queue take the room left in resource \
                                 '{name}' (limit {limit})"
                                )
                            };
                            waits.push(Wait {
                                resource: Some(name),
                                blockers,
                                ..Wait::new("resource", reason)
                            });
                        }
                        Admission::Budget(block) => {
                            let reason = match block {
                                budget::Block::Checking => "checking task budget".to_owned(),
                                budget::Block::Exceeded(why) => {
                                    format!("{why}; skipped at dispatch")
                                }
                            };
                            waits.push(Wait::new("budget", reason));
                        }
                        Admission::Dropped(block) => waits.push(Wait::new(
                            "usage",
                            format!(
                                "low remaining quota ({}); this extra run is dropped at dispatch",
                                block.why
                            ),
                        )),
                        Admission::Deferred(task, block) => {
                            let reason = match self.manual_due(&task.id) {
                                Some(due) => format!(
                                    "low remaining quota ({}); the run is skipped and the manual override for {due} kept",
                                    block.why
                                ),
                                None => format!(
                                    "low remaining quota ({}); the run is deferred at dispatch until after {}",
                                    block.why, block.until
                                ),
                            };
                            waits.push(Wait::new("usage", reason));
                        }
                    }
                } else if let Some(at) = run.loop_wait_until(now) {
                    waits.push(Wait::new(
                        "loop_interval",
                        format!("Waiting for loop interval until {at}"),
                    ));
                } else {
                    waits.push(Wait::new(
                        "preflight",
                        "running preflight screening checks".into(),
                    ));
                }
                Some(waits)
            } else {
                None
            };
            runs.push(StatusRun {
                run: self.flagged(run)?,
                holds_slot: self.occupies_slot(run),
                preflight: self.screening_status(run),
                waiting,
            });
        }
        let resources: Vec<_> = pools
            .iter()
            .map(|(name, pool)| {
                json!({
                    "name": name,
                    "limit": pool.limit,
                    "held": pool.holders.len(),
                    "holders": pool.holders,
                    "waiting": pool.waiting,
                })
            })
            .collect();
        Ok(json!({
            "pid": std::process::id(),
            "daemon_version": env!("CARGO_PKG_VERSION"),
            "config": self.paths.config,
            "state_dir": self.paths.state_dir,
            "config_error": self.config_error,
            "max_concurrent": max,
            "occupied_slots": occupied,
            "max_preflight_concurrent": max_preflight,
            "occupied_preflight_slots": occupied_preflight,
            "worker_id": config.settings.worker_id,
            "worker_name": config.settings.worker_name,
            "load": self.load.current,
            "workers": self.worker_status(now),
            "origin": self.link_status(),
            "backend_uncertain": self.backend_uncertain(),
            "dispatch_suspended": self.global_stop().map(|stop| &stop.reason),
            "dispatch_suspensions": self.suspension_status(),
            "task_config_errors": self.task_config_errors,
            "observing_since": self.observing_since,
            "last_observed_at": self.last_observed_at,
            "usage": self.usage_status(),
            "budgets": self.budgets.status(config, now),
            "polling": self.polling_status(now)?,
            "follow_ups": self.check_status(now, Some(capacity))?,
            "freshness": self.task_freshness(now)?,
            "outbox": self.store.outbox_status(now)?,
            "overrides": self.store.overrides()?,
            "resources": resources,
            "runs": runs,
        }))
    }
}
