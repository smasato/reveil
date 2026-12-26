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

impl Engine {
    /// Keep watching a closed PR for a reopen, but ask the user to act.
    pub(super) fn flagged<'a>(&self, run: &'a RunRecord) -> Result<Flagged<'a>> {
        let watching = self.config_error.is_none() && self.pending_pr(run).is_some();
        let pr_closed_unmerged = watching && self.store.pr_closed_unmerged(run)?;
        Ok(Flagged {
            run,
            start_deadline: self.start_deadline(run),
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
        // The runs that hold an execution slot, then the queued runs that take
        // the free ones. Screening slots are tracked separately.
        let mut slots = Vec::new();
        for run in tracked.iter().filter(|run| self.occupies_slot(run)) {
            slots.push(run.id.as_str());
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
        let occupied = slots.len();
        let mut preflight_slots: Vec<&str> = tracked
            .iter()
            .filter(|run| self.is_screening_running(run))
            .map(|run| run.id.as_str())
            .collect();
        let occupied_preflight = preflight_slots.len();
        let mut resources =
            self.resource_use(config, tracked.iter().filter(|run| self.occupies_slot(run)));
        let gates = self.gates();
        let mut runs = Vec::with_capacity(tracked.len());
        for run in &tracked {
            let queued = run.status == RunStatus::Queued && !run.released;
            let waiting = if queued {
                let mut waits = gates.clone();
                if self.is_screening_running(run) {
                    waits.push(Wait::new(
                        "preflight",
                        "running preflight screening checks".into(),
                    ));
                } else {
                    let screening = config
                        .tasks
                        .get(&run.task_id)
                        .is_some_and(|task| self.needs_screening(run, task));
                    let awaited = match config.tasks.get(&run.task_id) {
                        Some(task) if !screening => self.awaited_worker(run, task, now)?,
                        _ => None,
                    };
                    if let Some(worker) = &awaited {
                        waits.push(Wait::new("worker", self.worker_wait(worker, now)));
                    }
                    let room = if awaited.is_some() {
                        true
                    } else if screening {
                        preflight_slots.len() < max_preflight
                    } else {
                        slots.len() < max
                    };
                    if !room {
                        if screening {
                            let reason = if occupied_preflight >= max_preflight {
                                format!("all {max_preflight} preflight slots are in use")
                            } else {
                                format!(
                                    "runs ahead in the queue take the free preflight slots (limit {max_preflight})"
                                )
                            };
                            waits.push(Wait {
                                blockers: preflight_slots.clone(),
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
                                blockers: slots.clone(),
                                ..Wait::new("global", reason)
                            });
                        }
                    }
                    let elsewhere = awaited.is_some()
                        || match config.tasks.get(&run.task_id) {
                            Some(task) if screening => {
                                self.willing_worker(run, task, now)?.is_some()
                            }
                            _ => false,
                        };
                    let own = (!elsewhere).then_some(&resources);
                    match self.admission(run, config, own, now)? {
                        Admission::Start(_) if awaited.is_some() => {}
                        Admission::Start(task) => {
                            if screening {
                                if room {
                                    preflight_slots.push(run.id.as_str());
                                }
                            } else if room {
                                slots.push(run.id.as_str());
                                resources.hold(task);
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
                                "low remaining quota ({}); this early run is dropped at dispatch",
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
            "follow_ups": self.check_status(now, &tracked)?,
            "freshness": self.task_freshness(now)?,
            "outbox": self.store.outbox_status(now)?,
            "overrides": self.store.overrides()?,
            "resources": resources,
            "runs": runs,
        }))
    }
}
