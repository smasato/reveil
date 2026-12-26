//! Acceptance, revalidation and retirement of requests that have not started.
use super::*;

pub(super) enum Source {
    Scheduled,
    Rescheduled,
    Manual {
        guard: ManualGuard,
        settings: Option<ModelSettings>,
        /// The only worker that may execute the run.
        worker: Option<String>,
    },
}

/// What an admitted run needs next. Screening always takes place here,
/// even when the worker's quota will govern execution.
pub(super) enum Next {
    Screen,
    Local,
    Worker(String),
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
            if self.occupies_slot(&run) {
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

    /// Dispatch and capacity projections use the same destination and quota.
    /// Skip runs already screening and, when only screening slots are free,
    /// avoid evaluating placement for runs that cannot enter that pool.
    pub(super) fn queued_admission<'a>(
        &self,
        run: &RunRecord,
        config: &'a Config,
        resources: &ResourceUse<'a>,
        now: DateTime<Utc>,
        screening_only: bool,
    ) -> Result<Option<(Next, Admission<'a>)>> {
        if self.is_screening_running(run) {
            return Ok(None);
        }
        let task = config.tasks.get(&run.task_id);
        let screening = task.is_some_and(|task| self.needs_screening(run, task));
        if screening_only && !screening {
            return Ok(None);
        }
        let worker = match task {
            Some(task) if screening => self.willing_worker(run, task, now)?,
            Some(task) => self.awaited_worker(run, task, now)?,
            None => None,
        };
        let own = worker.is_none().then_some(resources);
        let next = if screening {
            Next::Screen
        } else if let Some(worker) = worker {
            Next::Worker(worker)
        } else {
            Next::Local
        };
        Ok(Some((next, self.admission(run, config, own, now)?)))
    }

    pub(super) fn request_manual(
        &mut self,
        id: &str,
        expected: Option<&ManualGuard>,
        settings: Option<ModelSettings>,
    ) -> Result<Value> {
        self.reload_checked()?;
        Ok(serde_json::to_value(
            self.queue_manual(id, expected, settings, None)?,
        )?)
    }

    /// Queue a manual run that only `worker` may execute.
    pub(super) fn request_on(
        &mut self,
        worker: &str,
        id: &str,
        choice: ModelSettings,
        expected: Option<&ManualGuard>,
        key: Option<&str>,
    ) -> Result<Value> {
        if let Some(key) = key {
            return self.request_once(key, id, choice, expected, Some(worker));
        }
        self.reload_checked()?;
        let settings = self.one_run_settings(id, choice);
        Ok(serde_json::to_value(self.queue_manual(
            id,
            expected,
            settings,
            Some(worker),
        )?)?)
    }

    /// The settings `choice` leaves for one run of task `id`; `None` for the
    /// task's own values, which make an ordinary manual run.
    fn one_run_settings(&self, id: &str, choice: ModelSettings) -> Option<ModelSettings> {
        self.config.tasks.get(id).and_then(|task| {
            let saved = ModelSettings {
                model: task.model.clone(),
                thinking: task.thinking.clone(),
            };
            let settings = saved.for_one_run(choice.model, choice.thinking);
            (settings != saved).then_some(settings)
        })
    }

    /// Queue a manual run unless `key` already created one. The lookup comes
    /// first: a repeated request must find its run even while that run locks
    /// the task, or after the configuration changed.
    pub(super) fn request_once(
        &mut self,
        key: &str,
        id: &str,
        choice: ModelSettings,
        expected: Option<&ManualGuard>,
        worker: Option<&str>,
    ) -> Result<Value> {
        if !report::simple_id(key) {
            return Err(CommandError::new(
                ErrorCode::InvalidArguments,
                format!(
                    "the idempotency key must be 1–{} ASCII letters, digits or _-.: and start with a letter or digit",
                    report::MAX_KEY_BYTES
                ),
            )
            .into());
        }
        let request = match worker {
            Some(worker) => serde_json::to_string(&(id, &choice, worker))?,
            None => serde_json::to_string(&(id, &choice))?,
        };
        let (run, replayed) = match self.store.requested_run(key)? {
            Some((run_id, saved)) => {
                if saved != request {
                    return Err(CommandError::new(
                        ErrorCode::InvalidArguments,
                        format!(
                            "idempotency key {key} belongs to run {run_id}, which was requested with another task, model, thinking level or machine; use a new key"
                        ),
                    )
                    .into());
                }
                (self.record(&run_id)?, true)
            }
            None => {
                self.reload_checked()?;
                let settings = self.one_run_settings(id, choice);
                let run = self.atomically(|engine| {
                    let run = engine.queue_manual(id, expected, settings, worker)?;
                    engine.store.remember_request(key, &request, &run.id)?;
                    Ok(run)
                })?;
                (run, false)
            }
        };
        let mut value = serde_json::to_value(run)?;
        value["replayed"] = json!(replayed);
        Ok(value)
    }

    fn queue_manual(
        &mut self,
        id: &str,
        expected: Option<&ManualGuard>,
        settings: Option<ModelSettings>,
        worker: Option<&str>,
    ) -> Result<RunRecord> {
        let config = Arc::clone(&self.config);
        let task = self.manual_task(&config, &self.task_config_errors, id)?;
        let guard = task.manual_guard(&config.settings);
        if let Some(expected) = expected {
            expected.check(&guard)?;
        }
        if let Some(settings) = &settings {
            settings.validate(task.model.as_deref())?;
        }
        if let Some(worker) = worker {
            self.check_requested_worker(task, worker)?;
        }
        self.queue(
            task,
            Utc::now(),
            Source::Manual {
                guard,
                settings,
                worker: worker.map(str::to_owned),
            },
        )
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
            Source::Manual {
                guard,
                settings,
                worker,
            } => {
                run.requested_worker.clone_from(worker);
                (
                    "manual run queued",
                    RunEvent::ManualQueued {
                        guard,
                        settings: settings.as_ref(),
                    },
                )
            }
            Source::Rescheduled => {
                run.rescheduled = true;
                ("rescheduled run queued", RunEvent::State)
            }
            Source::Scheduled => ("scheduled run queued", RunEvent::State),
        };
        self.persist_event(&mut run, reason, event)?;
        Ok(run)
    }

    /// Queue the work of `run`, which is closed without having done it, as a
    /// new run. The old run keeps a note that names it. A schedule that was
    /// disabled or removed since has nothing to continue.
    pub(super) fn queue_again(&mut self, run: &RunRecord, now: DateTime<Utc>) -> Result<()> {
        let config = Arc::clone(&self.config);
        let Some(task) = config
            .tasks
            .get(&run.task_id)
            .filter(|task| task.enabled || run.manual)
        else {
            return Ok(());
        };
        if let Some(check) = self.store.run_follow_up(&run.id)? {
            self.store.put_follow_up(task, &check, now)?;
            return Ok(());
        }
        let source = match self.store.manual_guard(&run.id)? {
            Some(guard) if run.manual => Source::Manual {
                guard,
                settings: self.store.manual_settings(&run.id)?,
                worker: run.requested_worker.clone(),
            },
            _ if run.rescheduled => Source::Rescheduled,
            _ => Source::Scheduled,
        };
        let next = self.queue(task, now, source)?;
        self.store.note(
            &run.id,
            now,
            &format!("work continues in run {}", next.id),
            json!({"replaced_by": next.id}),
        )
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
            .map(|error| error.message)
            .or_else(|| self.invalid_worker_pin(run, task)))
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
