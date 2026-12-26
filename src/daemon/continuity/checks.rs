//! Follow-ups use spare capacity after the ordinary queue. The same task
//! policy drives dispatch, status and expiry warnings.

use super::*;
use serde::Serialize;
use std::borrow::Cow;

const WARNING_WINDOW: TimeDelta = TimeDelta::hours(24);

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum WaitKind {
    Scheduled,
    Ready,
    Observing,
    Config,
    Paused,
    ManualOverride,
    Budget,
    Usage,
    TaskLock,
    Tern,
    Preflight,
    Global,
    Resource,
}

#[derive(Serialize)]
struct Wait {
    kind: WaitKind,
    reason: Cow<'static, str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    blockers: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ahead_source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    resource: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    until: Option<DateTime<Utc>>,
}

impl Wait {
    fn new(kind: WaitKind, reason: impl Into<Cow<'static, str>>) -> Self {
        Self {
            kind,
            reason: reason.into(),
            blockers: Vec::new(),
            ahead_source: None,
            resource: None,
            until: None,
        }
    }

    fn blocked(&self) -> bool {
        !matches!(
            self.kind,
            WaitKind::Scheduled | WaitKind::Ready | WaitKind::Observing
        )
    }
}

enum Policy<'a> {
    Eligible,
    Config(Option<&'a str>),
    Paused(&'a Suspension),
    Budget(budget::Block),
    ManualOverride(DateTime<Utc>),
    Usage(usage::Block),
    Locked(String),
}

impl From<Policy<'_>> for Wait {
    fn from(policy: Policy<'_>) -> Self {
        match policy {
            Policy::Eligible => Self::new(WaitKind::Ready, "Ready for dispatch"),
            Policy::Config(Some(error)) => Self::new(
                WaitKind::Config,
                format!("Task configuration rejected: {error}"),
            ),
            Policy::Config(None) => {
                Self::new(WaitKind::Config, "Task is not enabled for follow-ups")
            }
            Policy::Paused(stop) => Self::new(WaitKind::Paused, stop.message()),
            Policy::Budget(budget::Block::Checking) => {
                Self::new(WaitKind::Budget, "Checking task budget")
            }
            Policy::Budget(budget::Block::Exceeded(reason)) => Self::new(WaitKind::Budget, reason),
            Policy::ManualOverride(due) => Self {
                until: Some(due),
                ..Self::new(
                    WaitKind::ManualOverride,
                    "A manual next-run override takes precedence",
                )
            },
            Policy::Usage(block) => Self {
                until: Some(block.until),
                ..Self::new(
                    WaitKind::Usage,
                    format!("Low remaining quota ({})", block.why),
                )
            },
            Policy::Locked(run) => {
                let reason = format!("Run {run} holds the task lock");
                Self {
                    blockers: vec![run],
                    ..Self::new(WaitKind::TaskLock, reason)
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Slot<'a> {
    Run(&'a RunRecord),
    Check(&'a FollowUp),
}

impl<'a> Slot<'a> {
    fn task(self) -> &'a str {
        match self {
            Self::Run(run) => &run.task_id,
            Self::Check(check) => &check.task_id,
        }
    }

    fn run(self) -> Option<&'a str> {
        match self {
            Self::Run(run) => Some(&run.id),
            Self::Check(_) => None,
        }
    }

    fn check_source(self) -> Option<&'a str> {
        match self {
            Self::Run(_) => None,
            Self::Check(check) => Some(&check.source_run),
        }
    }
}

struct Capacity<'a> {
    resources: ResourceUse<'a>,
    slots: Vec<Slot<'a>>,
    occupied: usize,
    ordinary: usize,
    preflight_slots: Vec<Slot<'a>>,
    preflight_occupied: usize,
    preflight_ordinary: usize,
    config: &'a Config,
}

impl<'a> Capacity<'a> {
    fn after_queue(
        engine: &'a Engine,
        tracked: &'a [RunRecord],
        now: DateTime<Utc>,
    ) -> Result<Self> {
        let config = &*engine.config;
        let slots: Vec<_> = tracked
            .iter()
            .filter(|run| engine.occupies_slot(run))
            .map(Slot::Run)
            .collect();
        let occupied = slots.len();
        let preflight_slots: Vec<_> = tracked
            .iter()
            .filter(|run| engine.is_screening_running(run))
            .map(Slot::Run)
            .collect();
        let preflight_occupied = preflight_slots.len();
        let resources = engine.resource_use(
            config,
            tracked.iter().filter(|run| engine.occupies_slot(run)),
        );
        let mut result = Self {
            resources,
            slots,
            occupied,
            ordinary: 0,
            preflight_slots,
            preflight_occupied,
            preflight_ordinary: 0,
            config,
        };
        let mut queued: Vec<&RunRecord> = tracked
            .iter()
            .filter(|run| run.status == RunStatus::Queued && !run.released)
            .collect();
        queued.sort_by_key(|run| engine.is_queued_follow_up(run));
        for run in queued {
            if engine.is_screening_running(run) {
                continue;
            }
            let exec_full = result.slots.len() >= config.settings.max_concurrent;
            let preflight_full =
                result.preflight_slots.len() >= config.settings.max_preflight_concurrent;
            if exec_full && preflight_full {
                break;
            }
            let screening = config
                .tasks
                .get(&run.task_id)
                .is_some_and(|task| engine.needs_screening(run, task));
            if exec_full && !screening {
                continue;
            }
            if let Some(task) = config.tasks.get(&run.task_id)
                && !screening
                && engine.awaited_worker(run, task, now)?.is_some()
            {
                continue;
            }
            let elsewhere = match config.tasks.get(&run.task_id) {
                Some(task) if screening => engine.willing_worker(run, task, now)?.is_some(),
                _ => false,
            };
            let own = (!elsewhere).then_some(&result.resources);
            if let Admission::Start(task) = engine.admission(run, config, own, now)? {
                if screening {
                    if !preflight_full {
                        result.preflight_slots.push(Slot::Run(run));
                        result.preflight_ordinary += 1;
                    }
                } else if !exec_full {
                    result.resources.hold(task);
                    result.slots.push(Slot::Run(run));
                    result.ordinary += 1;
                }
            }
        }
        Ok(result)
    }

    fn hold(&mut self, task: &'a Task, slot: Slot<'a>) {
        if ScreenPlan::for_task(task, self.config.settings.max_preflight_concurrent).needed() {
            self.preflight_slots.push(slot);
        } else {
            self.resources.hold(task);
            self.slots.push(slot);
        }
    }

    fn claims(&self, slot: Slot<'_>) -> bool {
        match slot {
            Slot::Run(_) => true,
            Slot::Check(check) => !ScreenPlan::for_task(
                &self.config.tasks[&check.task_id],
                self.config.settings.max_preflight_concurrent,
            )
            .needed(),
        }
    }

    fn wait(&self, task: &'a Task) -> Option<Wait> {
        let ahead_same_task = self.slots[self.occupied + self.ordinary..]
            .iter()
            .chain(&self.preflight_slots[self.preflight_occupied + self.preflight_ordinary..])
            .find_map(|slot| match *slot {
                Slot::Check(check) if check.task_id == task.id => Some(check),
                _ => None,
            });
        if let Some(check) = ahead_same_task {
            return Some(Wait {
                ahead_source: Some(check.source_run.clone()),
                ..Wait::new(
                    WaitKind::TaskLock,
                    format!("Follow-up {} is ahead for this task", check.key),
                )
            });
        }
        let max_preflight = self.config.settings.max_preflight_concurrent;
        if ScreenPlan::for_task(task, max_preflight).needed() {
            if self.preflight_slots.len() >= max_preflight {
                let ahead_source = self
                    .preflight_slots
                    .iter()
                    .find_map(|slot| slot.check_source());
                let reason = if self.preflight_occupied >= max_preflight {
                    format!("All {max_preflight} preflight slots are in use")
                } else {
                    let ahead = ahead_label(self.preflight_ordinary > 0, ahead_source.is_some());
                    format!("{ahead} take the available preflight slots (limit {max_preflight})")
                };
                return Some(Wait {
                    blockers: self
                        .preflight_slots
                        .iter()
                        .filter_map(|slot| slot.run().map(str::to_owned))
                        .collect(),
                    ahead_source: ahead_source.map(str::to_owned),
                    ..Wait::new(WaitKind::Preflight, reason)
                });
            }
            return None;
        }
        let max = self.config.settings.max_concurrent;
        if self.slots.len() >= max {
            let ahead_source = self.slots.iter().find_map(|slot| slot.check_source());
            let reason = if self.occupied >= max {
                format!("All {max} execution slots are in use")
            } else {
                let ahead = ahead_label(self.ordinary > 0, ahead_source.is_some());
                format!("{ahead} take the available execution slots (limit {max})")
            };
            return Some(Wait {
                blockers: self
                    .slots
                    .iter()
                    .filter_map(|slot| slot.run().map(str::to_owned))
                    .collect(),
                ahead_source: ahead_source.map(str::to_owned),
                ..Wait::new(WaitKind::Global, reason)
            });
        }
        let (name, limit) = self.resources.full(task)?;
        let (mut held, mut queued) = (0, 0);
        let mut blockers = Vec::new();
        let mut ahead_source = None;
        for (index, slot) in self.slots.iter().enumerate() {
            if !self.claims(*slot)
                || !self
                    .config
                    .tasks
                    .get(slot.task())
                    .is_some_and(|task| task.resources.iter().any(|resource| resource == name))
            {
                continue;
            }
            if let Some(run) = slot.run() {
                blockers.push(run.to_owned());
                if index < self.occupied {
                    held += 1;
                } else {
                    queued += 1;
                }
            } else if ahead_source.is_none() {
                ahead_source = slot.check_source();
            }
        }
        let reason = if held >= limit {
            format!("Resource '{name}' is at its limit of {limit}")
        } else {
            let ahead = ahead_label(queued > 0, ahead_source.is_some());
            format!("{ahead} take capacity in resource '{name}' (limit {limit})")
        };
        Some(Wait {
            resource: Some(name.to_owned()),
            blockers,
            ahead_source: ahead_source.map(str::to_owned),
            ..Wait::new(WaitKind::Resource, reason)
        })
    }
}

fn ahead_label(ordinary: bool, checks: bool) -> &'static str {
    match (ordinary, checks) {
        (true, true) => "Runs ahead in the ordinary queue and earlier follow-ups",
        (true, false) => "Runs ahead in the ordinary queue",
        (false, _) => "Earlier follow-ups",
    }
}

impl Engine {
    fn follow_up_policy(&self, task_id: &str, now: DateTime<Utc>) -> Result<Policy<'_>> {
        let task = self
            .config
            .tasks
            .get(task_id)
            .filter(|task| task.enabled && task.follow_up);
        let Some(task) = task else {
            return Ok(Policy::Config(
                self.task_config_errors.get(task_id).map(String::as_str),
            ));
        };
        Ok(if let Some(stop) = self.task_stop(task) {
            Policy::Paused(stop)
        } else if let Some(block) = self.budgets.block(task, now) {
            Policy::Budget(block)
        } else if let Some(due) = self.manual_due(task_id) {
            Policy::ManualOverride(due)
        } else if task.usage_defer
            && let Some(block) = self.usage_block(task, now)
        {
            Policy::Usage(block)
        } else if let Some(run) = self.store.blocking(task_id, None)? {
            Policy::Locked(run.id)
        } else {
            Policy::Eligible
        })
    }

    /// Policy-ready checks decide whether there is work worth probing Tern
    /// for. The actual start rechecks policy and remains behind the queue.
    pub(in crate::daemon) fn ready_checks(&mut self, now: DateTime<Utc>) -> Result<Vec<FollowUp>> {
        let mut ready = Vec::new();
        let mut expired = false;
        for check in self.store.due_follow_ups(now)? {
            if check.expires_at <= now {
                expired = true;
            } else if matches!(
                self.follow_up_policy(&check.task_id, now)?,
                Policy::Eligible
            ) {
                ready.push(check);
            }
        }
        if expired {
            self.store.expire_follow_ups(now)?;
        }
        Ok(ready)
    }

    pub(in crate::daemon) fn check_can_screen(
        &self,
        check: &FollowUp,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        Ok(check.expires_at > now
            && matches!(
                self.follow_up_policy(&check.task_id, now)?,
                Policy::Eligible
            ))
    }

    pub(in crate::daemon) fn check_can_start<'a>(
        &self,
        check: &FollowUp,
        task: &'a Task,
        resources: &ResourceUse<'a>,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        Ok(check.expires_at > now
            && resources.full(task).is_none()
            && matches!(
                self.follow_up_policy(&check.task_id, now)?,
                Policy::Eligible
            ))
    }

    fn check_plan<'c>(
        &self,
        checks: impl Iterator<Item = &'c FollowUp> + Clone,
        now: DateTime<Utc>,
        tracked: Option<&[RunRecord]>,
    ) -> Result<Vec<Wait>> {
        let mut waits = Vec::new();
        for check in checks.clone() {
            let wait = if check.due_at > now {
                Wait {
                    until: Some(check.due_at),
                    ..Wait::new(WaitKind::Scheduled, "Not due yet")
                }
            } else if let Some(error) = &self.config_error {
                Wait::new(WaitKind::Config, format!("Configuration rejected: {error}"))
            } else if let Some(stop) = self.global_stop() {
                Wait::new(WaitKind::Paused, stop.message())
            } else {
                let wait = Wait::from(self.follow_up_policy(&check.task_id, now)?);
                if matches!(wait.kind, WaitKind::Ready) && self.backend_uncertain() {
                    Wait::new(
                        WaitKind::Tern,
                        "Tern does not answer; starts wait until it does",
                    )
                } else {
                    wait
                }
            };
            waits.push(wait);
        }
        if waits
            .iter()
            .any(|wait| matches!(wait.kind, WaitKind::Ready))
        {
            let snapshot;
            let tracked = if let Some(tracked) = tracked {
                tracked
            } else {
                snapshot = self.store.tracked()?;
                &snapshot
            };
            let mut capacity = Capacity::after_queue(self, tracked, now)?;
            for (check, wait) in checks.zip(&mut waits) {
                if matches!(wait.kind, WaitKind::Ready) {
                    let task = &self.config.tasks[&check.task_id];
                    if let Some(blocked) = capacity.wait(task) {
                        *wait = blocked;
                    } else {
                        capacity.hold(task, Slot::Check(check));
                        if self.observing_since.is_some() {
                            *wait = Wait::new(WaitKind::Observing, "Checking Tern before starting");
                        }
                    }
                }
            }
        }
        Ok(waits)
    }

    pub(in crate::daemon) fn check_status(
        &self,
        now: DateTime<Utc>,
        tracked: &[RunRecord],
    ) -> Result<Value> {
        let checks = self.store.pending_follow_ups(now)?;
        let decisions =
            self.check_plan(checks.iter().map(|saved| &saved.check), now, Some(tracked))?;
        let mut ranked = checks.iter().zip(decisions).collect::<Vec<_>>();
        ranked.sort_by_key(|(saved, _)| saved.check.expires_at);
        Ok(Value::Array(ranked.into_iter().map(|(saved, decision)| {
            let check = &saved.check;
            json!({
                "task_id": check.task_id, "key": check.key, "source_run": check.source_run,
                "due_at": check.due_at, "expires_at": check.expires_at, "attempt": check.attempt,
                "reason": check.reason, "reservation": saved.reservation,
                "remaining_seconds": (check.expires_at - now).num_seconds(), "wait": decision,
            })
        }).collect()))
    }

    pub(in crate::daemon) fn refresh_checks(&mut self, now: DateTime<Utc>) -> Result<()> {
        self.store.expire_follow_ups(now)?;
        let alerts = self.store.follow_up_alerts(now, now + WARNING_WINDOW)?;
        if alerts.is_empty() {
            return Ok(());
        }
        let checks = self.store.pending_follow_ups(now)?;
        let decisions = self.check_plan(checks.iter().map(|saved| &saved.check), now, None)?;
        for (saved, decision) in checks.into_iter().zip(decisions) {
            let Some(reservation) = saved.reservation.as_deref() else {
                continue;
            };
            let Some(&queued) = alerts.get(reservation) else {
                continue;
            };
            if decision.blocked() && within_warning_window(&saved.check, now) {
                if !queued {
                    self.store.warn_follow_up(&saved.check, reservation)?;
                }
            } else if queued {
                self.store.clear_follow_up_warning(reservation)?;
            }
        }
        Ok(())
    }

    /// Revalidate the exact reservation and its blocker at the time of each
    /// delivery attempt; neither the report text nor the old wait is queued.
    pub(in crate::daemon) fn follow_up_warning(
        &self,
        reservation: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<String>> {
        let checks = self.store.pending_follow_ups(now)?;
        let Some(index) = checks.iter().position(|saved| {
            saved.reservation.as_deref() == Some(reservation)
                && within_warning_window(&saved.check, now)
        }) else {
            return Ok(None);
        };
        let decisions = self.check_plan(checks.iter().map(|saved| &saved.check), now, None)?;
        let check = &checks[index].check;
        Ok(decisions[index].blocked().then(|| format!(
            "reveil {}: blocked follow-up {} expires within 24 hours. Review its source: reveil show {}",
            check.task_id, check.key, check.source_run,
        )))
    }
}

fn within_warning_window(check: &FollowUp, now: DateTime<Utc>) -> bool {
    check.due_at <= now && check.expires_at > now && check.expires_at - now <= WARNING_WINDOW
}
