//! A successful report can leave context, hold a pull request for a later run
//! or arrange a separate check. None of these modifies the recurrence cursor,
//! a next-run override or a live conversation.

use super::report::{FollowUpRequest, HoldRequest};
use super::*;

const MAX_CHECKS: u32 = 3;

impl Engine {
    /// Called inside the same transaction as the business result. A rejected
    /// optional field is auditable, not a reason to lose a valid report.
    pub(super) fn apply_context(
        &mut self,
        run: &RunRecord,
        next_run: Option<Result<NextRun, String>>,
        memory: Option<Result<Memory, String>>,
        request: Option<Result<FollowUpRequest, String>>,
    ) -> Result<()> {
        let at = run.finished_at.expect("committed report has a timestamp");
        let origin = self.store.run_follow_up(&run.id)?;
        if origin.is_some() && run.status.is_success() && request.is_none() {
            self.store.note(
                &run.id,
                at,
                "follow-up resolved",
                json!({"follow_up_resolved":true}),
            )?;
        }
        if next_run.is_none() && memory.is_none() && request.is_none() {
            return Ok(());
        }
        // All three fields affect future runs. Only the definition that
        // actually launched this run may receive those effects.
        let config = Arc::clone(&self.config);
        let task = match config.tasks.get(&run.task_id) {
            _ if !run.status.is_success() => {
                Err("only success and no_changes may update task state")
            }
            Some(task)
                if self.config_error.is_none()
                    && self
                        .store
                        .launched_with(&run.id, &task.execution_fingerprint())? =>
            {
                Ok(task)
            }
            _ => Err("task definition changed or is unavailable"),
        };
        let pulled = (next_run.is_some() || request.is_some()) && self.store.was_pulled(&run.id)?;
        let trigger = RunTrigger::from_launch(run, pulled, origin.is_some());
        if let Some(next) = next_run {
            let scheduled_task = match trigger {
                RunTrigger::PulledForward => {
                    Err("the run was pulled forward for usage; the task keeps its schedule")
                }
                RunTrigger::FollowUp => Err("a follow-up cannot replace the regular schedule"),
                _ => task,
            };
            self.apply_next_run(run, scheduled_task, next)?;
        }
        if let Some(memory) = memory {
            match task
                .map_err(str::to_owned)
                .and_then(|task| memory.map(|memory| (task, memory)))
            {
                Ok((task, memory)) => {
                    if self.store.put_memory(
                        task,
                        &TaskMemory {
                            memory,
                            source_run: run.id.clone(),
                            updated_at: at,
                        },
                    )? {
                        self.store
                            .note(&run.id, at, "task memory updated", json!({}))?;
                    } else {
                        self.store.note(
                            &run.id,
                            at,
                            "memory ignored: task memory changed after this run launched",
                            json!({"memory_ignored":"stale"}),
                        )?;
                    }
                }
                Err(why) => {
                    self.store
                        .note(&run.id, at, &format!("memory ignored: {why}"), json!({}))?
                }
            }
        }
        let Some(request) = request else {
            return Ok(());
        };
        let planned = (|| {
            let task = task?;
            if !task.follow_up || !task.enabled {
                return Err("task must be enabled with follow_up = true".into());
            }
            if trigger == RunTrigger::PulledForward {
                return Err("an early run cannot schedule extra checks".into());
            }
            let request = request?;
            let (attempt, expires_at) = match origin {
                Some(previous) => {
                    if request.key != previous.key {
                        return Err("a follow-up cannot start another key".to_owned());
                    }
                    if previous.attempt >= MAX_CHECKS {
                        return Err("the limit of three consecutive checks was reached".to_owned());
                    }
                    (previous.attempt + 1, previous.expires_at)
                }
                None => (1, at + FOLLOW_UP_LIFETIME),
            };
            let due_at = at + request.after;
            if due_at >= expires_at {
                return Err("the check would fall outside its seven-day lifetime".into());
            }
            Ok((
                task,
                FollowUp {
                    task_id: task.id.clone(),
                    source_run: run.id.clone(),
                    attempt,
                    due_at,
                    expires_at,
                    key: request.key,
                    reason: request.reason,
                    reference: request.reference,
                },
            ))
        })();
        let why = match planned {
            Ok((task, check)) => {
                if self.store.put_follow_up(task, &check, at)? {
                    return self.store.note(
                        &run.id,
                        at,
                        "follow-up scheduled",
                        json!({"follow_up":check}),
                    );
                }
                format!("a check for {} is already pending", check.key)
            }
            Err(why) => why,
        };
        self.store
            .note(&run.id, at, &format!("follow_up ignored: {why}"), json!({}))
    }

    /// The pull request a task holds for its later runs changes only when a
    /// successful report says so outright: an omitted field leaves it alone,
    /// and a run cannot touch a hold recorded after it launched. Like
    /// [`Self::apply_context`] this shares the business result's transaction.
    /// A hold is a record for later runs: it locks, schedules and approves
    /// nothing.
    pub(super) fn apply_hold(
        &mut self,
        run: &RunRecord,
        request: Option<Result<HoldRequest, String>>,
    ) -> Result<()> {
        let Some(request) = request else {
            return Ok(());
        };
        let at = run.finished_at.expect("committed report has a timestamp");
        let config = Arc::clone(&self.config);
        let why = match (config.tasks.get(&run.task_id), request) {
            _ if !run.status.is_success() => {
                "only success and no_changes may update task state".to_owned()
            }
            (None, _) => "task is no longer configured".to_owned(),
            (_, Err(why)) => why,
            (Some(task), Ok(HoldRequest::Hold { pr, head, reason })) => {
                let hold = TaskHold {
                    pr,
                    head,
                    reason,
                    source_run: run.id.clone(),
                    updated_at: at,
                };
                if self.store.put_hold(&task.id, &hold)? {
                    return self.store.note(
                        &run.id,
                        at,
                        "held pull request recorded",
                        json!({"hold": hold}),
                    );
                }
                self.hold_refusal(task, None)?
            }
            (Some(task), Ok(HoldRequest::Resolve(pr))) => {
                if self.store.resolve_hold(&task.id, &run.id, &pr)? {
                    return self.store.note(
                        &run.id,
                        at,
                        "held pull request resolved",
                        json!({"hold_resolved": pr}),
                    );
                }
                self.hold_refusal(task, Some(&pr))?
            }
        };
        self.store
            .note(&run.id, at, &format!("hold ignored: {why}"), json!({}))
    }

    /// Why the store kept the hold of `task` as it is. `resolved` is the pull
    /// request a report called resolved, when that was the change.
    fn hold_refusal(&self, task: &Task, resolved: Option<&str>) -> Result<String> {
        Ok(match (self.store.task_hold(task)?, resolved) {
            (None, None) => "a later run already withdrew or resolved the hold".to_owned(),
            (None, Some(_)) => "the task holds no pull request".to_owned(),
            (Some(held), Some(pr)) if held.pr != pr => format!("the task holds {}", held.pr),
            (Some(held), _) => format!(
                "run {} recorded the hold after this run launched",
                held.source_run
            ),
        })
    }

    /// Keep due checks in their durable store until they actually get a slot.
    /// Waiting on usage, a human or a previous run never changes the schedule.
    pub(super) fn ready_checks(&mut self, now: DateTime<Utc>) -> Result<Vec<FollowUp>> {
        let mut ready = Vec::new();
        for check in self.store.due_follow_ups(now)? {
            if check.expires_at <= now {
                self.atomically(|engine| {
                    engine
                        .store
                        .expire_follow_up(&check.task_id, &check.key, now)
                })?;
                continue;
            }
            let Some(task) = self.config.tasks.get(&check.task_id) else {
                continue;
            };
            if task.enabled
                && task.follow_up
                && self.task_stop(task).is_none()
                && self.budgets.block(task, now).is_none()
                && self.manual_due(&task.id).is_none()
                && (!task.usage_defer || self.usage_block(task, now).is_none())
                && self.store.blocking(&task.id, None)?.is_none()
            {
                ready.push(check);
            }
        }
        Ok(ready)
    }

    /// Bind the origin and remove the timer together with the slot reservation.
    /// Recovery sees either a pending timer or a normal tracked run, never both.
    /// In particular no timer survives the later PromptSubmissionIntent fence.
    pub(super) fn start_check(
        &mut self,
        task: &Task,
        check: &FollowUp,
        now: DateTime<Utc>,
    ) -> Result<RunRecord> {
        self.atomically(|engine| {
            if !engine.store.delete_follow_up(&task.id, &check.key)? {
                bail!("follow-up {} is no longer pending", check.key);
            }
            let mut run = new_record(task, &engine.paths, check.due_at, false);
            let reason = format!(
                "follow-up {} ({}/{}), from {}: {}",
                check.key, check.attempt, MAX_CHECKS, check.source_run, check.reason
            );
            engine.persist_event(
                &mut run,
                &reason,
                RunEvent::FollowUpQueued { follow_up: check },
            )?;
            engine.reserve_slot(&mut run, task, now)?;
            Ok(run)
        })
    }
}
