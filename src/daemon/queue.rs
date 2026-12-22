//! Acceptance, revalidation and retirement of requests that have not started.
use super::*;

pub(super) enum Source {
    Scheduled,
    Rescheduled,
    Manual {
        guard: ManualGuard,
        settings: Option<ModelSettings>,
    },
}

pub(super) struct Batch {
    pub queue: Vec<RunRecord>,
    pub holders: Vec<RunRecord>,
    pub checks: Vec<FollowUp>,
}

impl Batch {
    pub fn waiting(&self) -> usize {
        self.queue.len() + self.checks.len()
    }
}

pub(super) fn deadline(task: &Task, scheduled_at: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let seconds = i64::try_from(task.max_start_delay_secs?).ok()?;
    scheduled_at.checked_add_signed(TimeDelta::try_seconds(seconds)?)
}

pub(super) fn expired_summary(deadline: DateTime<Utc>) -> String {
    format!("Start deadline exceeded at {deadline}; skipped without starting omp")
}

impl Engine {
    pub(super) fn dispatch_batch(&mut self, now: DateTime<Utc>) -> Result<Batch> {
        let mut queue = Vec::new();
        let mut holders = Vec::new();
        for run in self.store.tracked()? {
            if occupies_slot(&run) {
                holders.push(run);
            } else if run.status == RunStatus::Queued && !run.released {
                if let Some(deadline) = self.start_deadline(&run).filter(|at| *at <= now) {
                    self.expire_run(run, deadline, now)?;
                } else {
                    queue.push(run);
                }
            }
        }
        // Keep follow-up runs behind ordinary queued runs so a screened
        // follow-up never overtakes regular work for an execution slot.
        queue.sort_by_key(|run| self.is_queued_follow_up(run));
        Ok(Batch {
            queue,
            holders,
            checks: self.ready_checks(now)?,
        })
    }

    pub(super) fn request_manual(
        &mut self,
        id: &str,
        expected: Option<&ManualGuard>,
        settings: Option<ModelSettings>,
    ) -> Result<Value> {
        self.reload_checked()?;
        let config = Arc::clone(&self.config);
        let task = self.manual_task(&config, &self.task_config_errors, id)?;
        let guard = task.manual_guard(&config.settings);
        if let Some(expected) = expected {
            expected.check(&guard)?;
        }
        if let Some(settings) = &settings {
            settings.validate(task.model.as_deref())?;
        }
        Ok(serde_json::to_value(self.queue(
            task,
            Utc::now(),
            Source::Manual { guard, settings },
        )?)?)
    }

    pub(super) fn queue(
        &mut self,
        task: &Task,
        scheduled_at: DateTime<Utc>,
        source: Source,
    ) -> Result<RunRecord> {
        self.check_unlocked(&task.id, None)?;
        let mut run = new_record(
            task,
            &self.paths,
            scheduled_at,
            matches!(source, Source::Manual { .. }),
        );
        let (reason, event) = match &source {
            Source::Manual { guard, settings } => (
                "manual run queued",
                RunEvent::ManualQueued {
                    guard,
                    settings: settings.as_ref(),
                },
            ),
            Source::Rescheduled => {
                run.rescheduled = true;
                ("rescheduled run queued", RunEvent::State)
            }
            Source::Scheduled => ("scheduled run queued", RunEvent::State),
        };
        self.persist_event(&mut run, reason, event)?;
        Ok(run)
    }

    pub(super) fn manual_change(&self, run: &RunRecord, task: &Task) -> Result<Option<String>> {
        let Some(guard) = self.store.manual_guard(&run.id)? else {
            return Ok(Some(
                "Manual run has no review snapshot. Review the task and run again.".into(),
            ));
        };
        Ok(guard
            .check(&task.manual_guard(&self.config.settings))
            .err()
            .map(|error| error.message))
    }

    /// A changed request should release its task lock even while the backend
    /// is unavailable. Admission checks the original guard again before launch.
    pub(super) fn recheck_manual_queue(&mut self, now: DateTime<Utc>) -> Result<()> {
        for run in self.store.queued(true)? {
            let change = match self.config.tasks.get(&run.task_id) {
                Some(task) => self.manual_change(&run, task)?,
                None => Some("Manual run not started. Task removed or invalid. Review the task and run again.".into()),
            };
            if let Some(reason) = change {
                self.cancel_changed(run, reason, now)?;
            }
        }
        Ok(())
    }

    pub(super) fn cancel_changed(
        &mut self,
        mut run: RunRecord,
        summary: String,
        now: DateTime<Utc>,
    ) -> Result<()> {
        run.status = RunStatus::Cancelled;
        run.released = true;
        run.finished_at = Some(now);
        run.summary = Some(summary);
        self.persist_alert(
            &mut run,
            "run settings changed before dispatch",
            RunEvent::State,
        )
    }

    pub(super) fn start_deadline(&self, run: &RunRecord) -> Option<DateTime<Utc>> {
        if run.manual
            || run.status != RunStatus::Queued
            || run.released
            || run.first_started_at.is_some()
        {
            return None;
        }
        if let Some(expires) = self
            .screenings
            .get(&run.id)
            .and_then(Screening::check_expires)
        {
            return Some(expires);
        }
        deadline(self.config.tasks.get(&run.task_id)?, run.scheduled_at)
    }

    /// Expiry does not require available capacity or a successful Tern probe.
    pub(super) fn expire_queue(&mut self, now: DateTime<Utc>) -> Result<()> {
        if !self
            .config
            .tasks
            .values()
            .any(|task| task.max_start_delay_secs.is_some())
            && self.screenings.is_empty()
        {
            return Ok(());
        }
        for run in self.store.queued(false)? {
            if let Some(deadline) = self
                .start_deadline(&run)
                .filter(|deadline| *deadline <= now)
            {
                self.expire_run(run, deadline, now)?;
            }
        }
        Ok(())
    }

    pub(super) fn expire_run(
        &mut self,
        run: RunRecord,
        deadline: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<()> {
        self.finish_queued(
            run,
            RunStatus::Skipped,
            now,
            expired_summary(deadline),
            "queued occurrence exceeded its start deadline",
            RunEvent::StartDeadlineExceeded,
        )
    }

    pub(super) fn finish_queued(
        &mut self,
        mut run: RunRecord,
        status: RunStatus,
        now: DateTime<Utc>,
        summary: String,
        reason: &str,
        event: RunEvent<'_>,
    ) -> Result<()> {
        run.status = status;
        run.released = true;
        run.finished_at = Some(now);
        run.summary = Some(summary);
        self.persist_event(&mut run, reason, event)
    }
}
