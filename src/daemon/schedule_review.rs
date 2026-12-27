use super::*;
use serde::Serialize;
use std::ops::ControlFlow;

const SKIPPED_EXAMPLES: usize = 3;

#[derive(Serialize)]
struct Times {
    current_at: Option<DateTime<Utc>>,
    proposed_at: Option<DateTime<Utc>>,
    skipped: [Option<DateTime<Utc>>; SKIPPED_EXAMPLES],
    more_skipped: bool,
}

impl Times {
    fn elapsed_at(&self, now: DateTime<Utc>) -> bool {
        [self.current_at, self.proposed_at, self.skipped[0]]
            .into_iter()
            .flatten()
            .any(|at| at <= now)
    }
}

struct Review<'a> {
    guard: ScheduleGuard,
    times: Times,
    current_override: Option<&'a Override>,
}

enum Change {
    Replace {
        due_at: DateTime<Utc>,
        reason: Option<String>,
    },
    Restore {
        next_due: Option<DateTime<Utc>>,
    },
}

fn require_enabled(task: &Task) -> Result<()> {
    if !task.has_schedule() {
        bail!(
            "task {} only polls for work and has no schedule to change",
            task.id
        );
    }
    if !task.enabled {
        bail!(
            "task {} is disabled; enable it before rescheduling",
            task.id
        );
    }
    Ok(())
}

fn require_future(due_at: DateTime<Utc>, now: DateTime<Utc>, code: ErrorCode) -> Result<()> {
    if due_at <= now {
        return Err(CommandError::new(
            code,
            format!("the next run must be in the future, got {due_at}"),
        )
        .into());
    }
    Ok(())
}

impl Engine {
    fn configured_schedule(&self, id: &str) -> Result<Task> {
        // Reloading would reconcile the store and possibly delete an override.
        // A preview (or a rejected review) must do neither.
        let (mut config, mut invalid) = config::load_for_scheduler(&self.paths.config)
            .map_err(|error| CommandError::from_report(error, ErrorCode::ConfigInvalid))?;
        if let Some(reason) = invalid.remove(id) {
            return Err(CommandError::new(ErrorCode::ConfigInvalid, reason).into());
        }
        config
            .tasks
            .remove(id)
            .ok_or_else(|| CommandError::task_not_found(id).into())
    }

    fn schedule_review(
        &self,
        task: &Task,
        due_at: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> Result<Review<'_>> {
        require_enabled(task)?;
        if let Some(due_at) = due_at {
            require_future(due_at, now, ErrorCode::InvalidArguments)?;
        }
        let saved = self.overrides.get(&task.id);
        let current_override = saved
            .filter(|value| value.is_future_at(now) && value.invalid_for(Some(task)).is_none());
        if due_at.is_none() && current_override.is_none() {
            return Err(CommandError::new(
                ErrorCode::InvalidArguments,
                format!("task {} has no pending override to restore", task.id),
            )
            .into());
        }

        // A replacement suppresses regular occurrences in (now, due_at],
        // including a regular occurrence at the same time. One extra date
        // establishes truncation without scanning the rest of the window.
        let mut regular_at = None;
        let mut skipped = [None; SKIPPED_EXAMPLES];
        let mut slots = skipped.iter_mut();
        let more_skipped = schedule::scan_after(task, now, |at| {
            regular_at.get_or_insert(at);
            if due_at.is_none_or(|through| at > through) {
                return ControlFlow::Break(false);
            }
            let Some(slot) = slots.next() else {
                return ControlFlow::Break(true);
            };
            *slot = Some(at);
            ControlFlow::Continue(())
        })?
        .unwrap_or(false);
        let times = Times {
            current_at: current_override.map(|value| value.due_at).or(regular_at),
            proposed_at: due_at.or(regular_at),
            skipped,
            more_skipped,
        };
        Ok(Review {
            guard: ScheduleGuard::for_review(task, due_at, saved, &times),
            times,
            current_override,
        })
    }

    pub(super) fn preview_reschedule(
        &self,
        id: &str,
        due_at: Option<DateTime<Utc>>,
        now: impl FnOnce() -> DateTime<Utc>,
    ) -> Result<ReschedulePreview> {
        let task = self.configured_schedule(id)?;
        let review = self.schedule_review(&task, due_at, now())?;
        Ok(ReschedulePreview {
            guard: review.guard,
            current_at: review.times.current_at,
            proposed_at: review.times.proposed_at,
            timezone: task.timezone,
            skipped: review.times.skipped.into_iter().flatten().collect(),
            more_skipped: review.times.more_skipped,
            current_override: review.current_override.cloned(),
        })
    }

    pub(super) fn reschedule(
        &mut self,
        id: &str,
        due_at: Option<DateTime<Utc>>,
        reason: Option<String>,
    ) -> Result<Value> {
        self.reload_checked()?;
        let config = Arc::clone(&self.config);
        let task = config
            .tasks
            .get(id)
            .ok_or_else(|| CommandError::task_not_found(id))?;
        require_enabled(task)?;
        let now = Utc::now();
        let change = if let Some(due_at) = due_at {
            require_future(due_at, now, ErrorCode::DaemonRejected)?;
            Change::Replace { due_at, reason }
        } else {
            let next_due = if self.overrides.contains_key(id) {
                schedule::next_after(task, now)?
            } else {
                None
            };
            Change::Restore { next_due }
        };
        self.write_reschedule(task, change, now)
    }

    pub(super) fn reschedule_if_current(
        &mut self,
        id: &str,
        due_at: Option<DateTime<Utc>>,
        reason: Option<String>,
        expected: &ScheduleGuard,
        mut now: impl FnMut() -> DateTime<Utc>,
    ) -> Result<Value> {
        let (task, next_due, now) = (|| {
            let stamp = config::stamp(&self.paths.config)?;
            let task = self.configured_schedule(id)?;
            let checked_at = now();
            let review = self.schedule_review(&task, due_at, checked_at)?;
            if &review.guard != expected || config::stamp(&self.paths.config)? != stamp {
                bail!("the task schedule or next run changed");
            }
            // The clock can move while the recurrence and config are checked.
            let now = now();
            if now < checked_at || review.times.elapsed_at(now) {
                bail!("the reviewed times are no longer current");
            }
            Ok((task, review.times.proposed_at, now))
        })()
        .map_err(|error: eyre::Report| {
            CommandError::new(
                ErrorCode::StateChanged,
                format!("Schedule not changed: {error:#}. Review the schedule again."),
            )
        })?;
        let change = match due_at {
            Some(due_at) => Change::Replace { due_at, reason },
            None => Change::Restore { next_due },
        };
        self.write_reschedule(&task, change, now)
    }

    fn write_reschedule(
        &mut self,
        task: &Task,
        change: Change,
        now: DateTime<Utc>,
    ) -> Result<Value> {
        let id = &task.id;
        match change {
            Change::Replace { due_at, reason } => {
                let reason = reason.and_then(|mut reason| {
                    reason.truncate(reason.trim_end().len());
                    let start = reason.len() - reason.trim_start().len();
                    reason.replace_range(..start, "");
                    (!reason.is_empty()).then_some(reason)
                });
                self.atomically(|engine| {
                    engine.set_override(Override {
                        task_id: id.clone(),
                        due_at,
                        source_run: None,
                        usage_deferred: false,
                        reason,
                        created_at: now,
                        schedule: task.schedule_fingerprint(),
                    })
                })?;
                tracing::info!(task = %id, due = %due_at, "next run rescheduled by hand");
                Ok(json!({"task": id, "override": &self.overrides[id]}))
            }
            Change::Restore { next_due } => {
                let cleared = self.discard_override_at(
                    id,
                    "cleared by `reveil task reschedule --clear`",
                    now,
                    Some(next_due),
                )?;
                Ok(json!({
                    "task": id,
                    "cleared": cleared,
                    "next_due": self.next_due.get(id).copied().flatten(),
                }))
            }
        }
    }
}
