//! Acceptance, revalidation and retirement of requests that have not started.
use super::*;

pub(super) enum Source {
    Scheduled,
    Rescheduled,
    PulledForward {
        surplus: usage::Surplus,
        target: DateTime<Utc>,
    },
    Poll,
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
                } else if run.loop_wait_until(now).is_none() {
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
        if self.is_screening_running(run) || run.loop_wait_until(now).is_some() {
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
            self.queue_manual(id, expected, settings, None, false)?,
        )?)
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
    pub(super) fn request_run(
        &mut self,
        id: &str,
        choice: ModelSettings,
        expected: Option<&ManualGuard>,
        worker: Option<&str>,
        key: Option<&str>,
        start_loop: bool,
    ) -> Result<Value> {
        let Some(key) = key else {
            self.reload_checked()?;
            let settings = self.one_run_settings(id, choice);
            return Ok(serde_json::to_value(
                self.queue_manual(id, expected, settings, worker, start_loop)?,
            )?);
        };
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
        // Preserve the identity of single-run requests saved by earlier versions.
        let request = match (start_loop, worker) {
            (true, worker) => serde_json::to_string(&(id, &choice, worker, "loop"))?,
            (false, Some(worker)) => serde_json::to_string(&(id, &choice, worker))?,
            (false, None) => serde_json::to_string(&(id, &choice))?,
        };
        let (run, replayed) = match self.store.requested_run(key)? {
            Some((run_id, saved)) => {
                if saved != request {
                    return Err(CommandError::new(
                        ErrorCode::InvalidArguments,
                        format!(
                            "idempotency key {key} belongs to run {run_id}, which was requested with another task, model, thinking level, machine or loop choice; use a new key"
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
                    let run = engine.queue_manual(id, expected, settings, worker, start_loop)?;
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
        start_loop: bool,
    ) -> Result<RunRecord> {
        let config = Arc::clone(&self.config);
        let task = self.manual_task(&config, &self.task_config_errors, id)?;
        let guard = task.request_guard(&config.settings, start_loop)?;
        if let Some(expected) = expected {
            expected.check(&guard)?;
        }
        if let Some(settings) = &settings {
            settings.validate(task.model.as_deref())?;
        }
        if let Some(worker) = worker {
            self.check_requested_worker(task, worker)?;
        }
        self.queue_with_state(
            task,
            Utc::now(),
            Source::Manual {
                guard,
                settings,
                worker: worker.map(str::to_owned),
            },
            start_loop.then(|| task.first_loop()),
        )
    }

    pub(super) fn queue(
        &mut self,
        task: &Task,
        scheduled_at: DateTime<Utc>,
        source: Source,
    ) -> Result<RunRecord> {
        let start_loop = matches!(source, Source::Scheduled) && task.loop_limit.allows_more(1);
        self.queue_with_state(
            task,
            scheduled_at,
            source,
            start_loop.then(|| task.first_loop()),
        )
    }

    fn queue_with_state(
        &mut self,
        task: &Task,
        scheduled_at: DateTime<Utc>,
        source: Source,
        state: Option<LoopState>,
    ) -> Result<RunRecord> {
        self.check_unlocked(&task.id, None)?;
        self.queue_unlocked(task, scheduled_at, source, state)
    }

    /// The caller has checked the task lock, including when lack of room
    /// should skip a candidate rather than reject a request.
    pub(super) fn queue_unlocked(
        &mut self,
        task: &Task,
        scheduled_at: DateTime<Utc>,
        source: Source,
        state: Option<LoopState>,
    ) -> Result<RunRecord> {
        let mut run = new_record(
            task,
            &self.paths,
            scheduled_at,
            matches!(source, Source::Manual { .. }),
        );
        run.loop_state = state;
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
            Source::PulledForward { surplus, target } => {
                let reason = usage::pull_reason(surplus);
                self.atomically(|engine| {
                    engine.store.set_pull_target(&run.id, *target)?;
                    engine.persist_event(
                        &mut run,
                        &reason,
                        RunEvent::UsagePulledForward {
                            window: &surplus.key,
                            remaining: surplus.remaining,
                            resets_at: surplus.resets_at,
                        },
                    )
                })?;
                tracing::info!(task = %task.id, run = %run.id, %reason, "run pulled forward for usage");
                return Ok(run);
            }
            Source::Poll => {
                run.polled = true;
                ("poll work requeued", RunEvent::PollQueued)
            }
            Source::Rescheduled => {
                run.rescheduled = true;
                ("rescheduled run queued", RunEvent::State)
            }
            Source::Scheduled if run.is_loop_continuation() => {
                ("loop run queued after success", RunEvent::LoopQueued)
            }
            Source::Scheduled => ("scheduled run queued", RunEvent::State),
        };
        self.persist_event(&mut run, reason, event)?;
        Ok(run)
    }

    /// Called inside the origin's report transaction, after applying any next_run.
    pub(super) fn continue_loop(
        &mut self,
        run: &RunRecord,
        decision: Result<bool, &'static str>,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let Some(state) = &run.loop_state else {
            return Ok(());
        };
        if run.status != RunStatus::Success
            || run.segment != 0
            || self.store.loop_decided(&run.id)?
        {
            return Ok(());
        }
        let stop = |engine: &mut Self, kind: &str, reason: &str| {
            engine
                .store
                .note(&run.id, now, reason, json!({"loop_stop": kind}))
        };
        match decision {
            Ok(true) => {}
            Ok(false) => return stop(self, "result", "Loop stopped by result"),
            Err(reason) => return stop(self, "invalid_result", reason),
        }
        if !state.limit.allows_more(state.iteration) {
            return stop(self, "limit", "Loop limit reached");
        }
        let config = Arc::clone(&self.config);
        let Some(task) = config.tasks.get(&run.task_id) else {
            return stop(self, "task_removed", "Loop task removed");
        };
        if !task.enabled
            || task.loop_limit != state.limit
            || task.loop_policy() != state.policy
            || self.config_error.is_some()
            || self.task_stop(task).is_some()
            || !self
                .store
                .launched_with(&run.id, &task.execution_fingerprint())?
        {
            return stop(
                self,
                "settings",
                "Loop stopped after task settings or eligibility changed",
            );
        }
        if self.overrides.contains_key(&task.id)
            || self
                .next_due
                .get(&task.id)
                .copied()
                .flatten()
                .is_some_and(|at| at <= now)
            || self.store.occurrence_since(&task.id, run.created_at)?
            || self.store.blocking(&task.id, None)?.is_some()
        {
            return stop(
                self,
                "superseded",
                "Loop superseded by another occurrence or task lock",
            );
        }
        // Use the origin's clock, not a worker's (possibly delayed) finish time.
        let Some(ready) = i64::try_from(task.loop_interval_secs)
            .ok()
            .and_then(TimeDelta::try_seconds)
            .and_then(|delay| now.checked_add_signed(delay))
        else {
            return stop(
                self,
                "interval",
                "Loop interval exceeds the supported date range",
            );
        };
        let window_end = if let Some(windows) = &task.loop_windows {
            // The first reservation fixes the window for the entire chain.
            let end = state.window_end.or_else(|| {
                windows
                    .containing(run.first_started_at?, task.tz())
                    .map(|w| w.end)
            });
            if end.is_none_or(|end| ready >= end) {
                return stop(
                    self,
                    "window_closed",
                    "No time for another run in this loop window",
                );
            }
            end
        } else {
            None
        };
        let next = self.queue_unlocked(
            task,
            now,
            Source::Scheduled,
            Some(LoopState {
                iteration: state.iteration + 1,
                limit: state.limit,
                parent_run: Some(run.id.clone()),
                not_before: (ready > now).then_some(ready),
                window_end,
                policy: state.policy.clone(),
            }),
        )?;
        self.store.note(
            &run.id,
            now,
            "next loop run queued",
            json!({"loop_next": next.id}),
        )
    }

    /// A waiting continuation must not take the lock from a scheduled occurrence.
    pub(super) fn cancel_queued_loop(&mut self, id: &str, now: DateTime<Utc>) -> Result<()> {
        if let Some(run) = self.store.blocking(id, None)?
            && run.status == RunStatus::Queued
            && run.is_loop_continuation()
        {
            self.finish_queued(
                run,
                RunStatus::Cancelled,
                now,
                "Loop stopped by a schedule or configuration change".into(),
                "queued loop run superseded",
                RunEvent::State,
            )?;
        }
        Ok(())
    }

    /// Revalidate the origin, not just whether the task can run some other way.
    fn retired_origin(
        &self,
        run: &RunRecord,
        task: &Task,
        trigger: RunTrigger,
    ) -> Option<&'static str> {
        match trigger {
            RunTrigger::Manual => None,
            _ if !task.enabled => Some("Automatic scheduling was disabled"),
            RunTrigger::Regular | RunTrigger::Rescheduled | RunTrigger::PulledForward
                if !task.has_schedule() =>
            {
                Some("The task no longer has a schedule")
            }
            RunTrigger::Poll if task.poll_interval_secs.is_none() => Some("Polling was disabled"),
            RunTrigger::FollowUp if !task.follow_up => Some("Follow-ups were disabled"),
            RunTrigger::Loop
                if self.overrides.contains_key(&task.id)
                    || run.loop_state.as_ref().is_some_and(|state| {
                        state.limit != task.loop_limit || state.policy != task.loop_policy()
                    }) =>
            {
                Some("Loop superseded by a schedule or limit change")
            }
            _ => None,
        }
    }

    /// Regular and early runs have the same eligibility, so projections and
    /// reload need no per-row queries for audit events.
    pub(super) fn retired_queued_origin(
        &self,
        run: &RunRecord,
        task: &Task,
    ) -> Option<&'static str> {
        let trigger = RunTrigger::from_launch(run, false, self.is_queued_follow_up(run));
        self.retired_origin(run, task, trigger)
    }

    pub(super) fn recheck_automatic_queue(&mut self, now: DateTime<Utc>) -> Result<()> {
        for run in self.store.queued(false)? {
            let reason = match self.config.tasks.get(&run.task_id) {
                Some(task) => self.retired_queued_origin(&run, task),
                None if self.task_config_errors.contains_key(&run.task_id) => continue,
                None => Some("The task was removed"),
            };
            if let Some(reason) = reason {
                self.finish_queued(
                    run,
                    RunStatus::Cancelled,
                    now,
                    reason.into(),
                    "queued run cancelled after its trigger was removed",
                    RunEvent::State,
                )?;
            }
        }
        Ok(())
    }

    pub(super) fn local_trigger(&self, run: &RunRecord, follow_up: bool) -> Result<RunTrigger> {
        Ok(RunTrigger::from_launch(
            run,
            self.store.was_pulled(&run.id)?,
            follow_up,
        ))
    }

    /// The caller closes the previous owner and records its replacement in
    /// one transaction. A follow-up goes back to its timer, not the queue.
    pub(super) fn queue_again(&mut self, run: &RunRecord, now: DateTime<Utc>) -> Result<()> {
        let config = Arc::clone(&self.config);
        let Some(task) = config.tasks.get(&run.task_id) else {
            return Ok(());
        };
        let surplus = self.store.pull_origin(&run.id)?;
        let check = self.store.run_follow_up(&run.id)?;
        let trigger = RunTrigger::from_launch(run, surplus.is_some(), check.is_some());
        if let Some(reason) = self.retired_origin(run, task, trigger) {
            return self.store.note(&run.id, now, reason, json!({}));
        }
        if self.window_end(run, task).is_some_and(|end| now >= end) {
            return self.store.note(
                &run.id,
                now,
                "Execution window closed before retry",
                json!({}),
            );
        }
        let source = match trigger {
            RunTrigger::PulledForward => {
                let Some(target) = self.store.pull_target(&run.id)? else {
                    return self.store.note(
                        &run.id,
                        now,
                        "early run not requeued: original occurrence unknown",
                        json!({}),
                    );
                };
                if target <= now || schedule::next_after(task, run.created_at)? != Some(target) {
                    return self.store.note(
                        &run.id,
                        now,
                        "early run not requeued: original occurrence due or changed",
                        json!({}),
                    );
                }
                Source::PulledForward {
                    surplus: surplus.expect("pull trigger has a usage decision"),
                    target,
                }
            }
            RunTrigger::FollowUp => {
                let check = check.expect("follow-up trigger has a reservation");
                if check.expires_at > now
                    && self
                        .store
                        .launched_with(&run.id, &task.execution_fingerprint())?
                {
                    self.store.put_follow_up(task, &check, now)?;
                }
                return Ok(());
            }
            RunTrigger::Manual => {
                let Some(guard) = self.store.manual_guard(&run.id)? else {
                    return self.store.note(
                        &run.id,
                        now,
                        "manual run not requeued: missing review snapshot",
                        json!({}),
                    );
                };
                Source::Manual {
                    guard,
                    settings: self.store.manual_settings(&run.id)?,
                    worker: run.requested_worker.clone(),
                }
            }
            RunTrigger::Poll => Source::Poll,
            RunTrigger::Rescheduled => Source::Rescheduled,
            RunTrigger::Regular | RunTrigger::Loop => Source::Scheduled,
        };
        let next = self.queue_with_state(task, now, source, run.loop_state.clone())?;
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
        Ok(task
            .request_guard(&self.config.settings, run.loop_state.is_some())
            .and_then(|current| guard.check(&current))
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

    fn window_end(&self, run: &RunRecord, task: &Task) -> Option<DateTime<Utc>> {
        if run.polled {
            let windows = task.poll_windows.as_ref()?;
            return Some(
                windows
                    .containing(run.scheduled_at, task.tz())
                    .map_or(run.scheduled_at, |window| window.end),
            );
        }
        run.loop_state.as_ref()?.window_end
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
        let task = self.config.tasks.get(&run.task_id)?;
        let start = run
            .loop_state
            .as_ref()
            .and_then(|state| state.not_before)
            .unwrap_or(run.scheduled_at);
        deadline(task, start)
            .into_iter()
            .chain(self.window_end(run, task))
            .min()
    }

    /// Expiry does not require available capacity or a successful Tern probe.
    pub(super) fn expire_queue(&mut self, now: DateTime<Utc>) -> Result<()> {
        if !self.config.tasks.values().any(|task| {
            task.max_start_delay_secs.is_some()
                || task.poll_windows.is_some()
                || task.loop_windows.is_some()
        }) && self.screenings.is_empty()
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
        if let Some(task) = self.config.tasks.get(&run.task_id)
            && self.window_end(&run, task) == Some(deadline)
        {
            let reason = if run.polled {
                "Polling window closed"
            } else {
                "Loop window closed"
            };
            return self.finish_queued(
                run,
                RunStatus::Cancelled,
                now,
                reason.into(),
                reason,
                RunEvent::State,
            );
        }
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
