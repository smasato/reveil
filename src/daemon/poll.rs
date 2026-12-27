//! Detection borrows a screening slot and a private run directory, not a task
//! lock or a history row. Only a positive automatic check promotes both the
//! directory and the completed screening into the ordinary queue.
use super::*;
use crate::store::poll::PollState;

#[derive(Default)]
pub(super) struct Polls {
    pub states: BTreeMap<String, PollState>,
    pub active: HashMap<String, Pending>,
}

pub(super) struct Pending {
    pub run: RunRecord,
    reply: Option<Reply>,
    stale: bool,
}

impl Polls {
    fn checking(&self, task: &str) -> bool {
        self.active.values().any(|p| p.run.task_id == task)
    }
}

fn next_check(now: DateTime<Utc>, interval: u64, errors: u32) -> DateTime<Utc> {
    let backoff = interval.saturating_mul(1 << errors.min(12)).min(3600);
    let delay = interval.max(backoff);
    i64::try_from(delay)
        .ok()
        .and_then(TimeDelta::try_seconds)
        .and_then(|delta| now.checked_add_signed(delta))
        .unwrap_or(DateTime::<Utc>::MAX_UTC)
}

impl Engine {
    pub(super) fn reconcile_polls(&mut self, now: DateTime<Utc>) -> Result<()> {
        let mut saved = self.store.poll_states()?;
        let mut states = BTreeMap::new();
        for task in self
            .config
            .tasks
            .values()
            .filter(|t| t.enabled && t.poll_interval_secs.is_some())
        {
            let fingerprint = task.poll_fingerprint();
            let state = match saved.remove(&task.id) {
                Some(state) if state.fingerprint == fingerprint => state,
                _ => {
                    let state = PollState {
                        fingerprint,
                        next_check_at: Some(now),
                        ..PollState::default()
                    };
                    self.store.save_poll_state(&task.id, &state)?;
                    state
                }
            };
            states.insert(task.id.clone(), state);
        }
        for id in saved.keys() {
            self.store.delete_poll_state(id)?;
        }
        for pending in self.polls.active.values_mut() {
            let task = &pending.run.task_id;
            pending.stale |= self.polls.states.get(task).map(|s| &s.fingerprint)
                != states.get(task).map(|s| &s.fingerprint);
        }
        let previous = std::mem::replace(&mut self.polls.states, states);
        // A changed detector must not leave already-screened work in the queue
        // while the execution backend is offline.
        for (id, old) in previous {
            if self
                .polls
                .states
                .get(&id)
                .is_none_or(|s| s.fingerprint != old.fingerprint)
                && let Some(run) = self.store.blocking(&id, None)?
                && run.polled
                && run.status == RunStatus::Queued
            {
                self.cancel_changed(run, "Polling settings changed after detection".into(), now)?;
            }
        }
        Ok(())
    }

    pub(super) fn observe_poll_task(&mut self, run: &RunRecord) -> Result<()> {
        // A run may have started AND finished while a slow detector was out.
        // A lock check at promotion alone would miss that race.
        if run.status.blocks_task() {
            for pending in self
                .polls
                .active
                .values_mut()
                .filter(|p| p.run.task_id == run.task_id)
            {
                pending.stale = true;
            }
        }
        let Some(finished) = run.finished_at else {
            return Ok(());
        };
        if matches!(
            run.status,
            RunStatus::Missed | RunStatus::Skipped | RunStatus::Cancelled
        ) && run.started_at.is_none()
        {
            return Ok(());
        }
        let Some(state) = self.polls.states.get_mut(&run.task_id) else {
            return Ok(());
        };
        let Some(interval) = self
            .config
            .tasks
            .get(&run.task_id)
            .and_then(|task| task.poll_interval_secs)
        else {
            return Ok(());
        };
        let due = next_check(finished, interval, 0);
        if state.next_check_at.is_none_or(|at| due > at) {
            state.next_check_at = Some(due);
            self.store.save_poll_state(&run.task_id, state)?;
        }
        Ok(())
    }

    fn poll_wait(&self, task: &Task, now: DateTime<Utc>) -> Result<Option<&'static str>> {
        let reason = if !task.enabled {
            "Disabled"
        } else if self.config_error.is_some()
            || self.task_stop(task).is_some()
            || self.observation_failed
        {
            "Dispatch suspended"
        } else if self
            .next_due
            .get(&task.id)
            .copied()
            .flatten()
            .is_some_and(|due| due <= now)
        {
            "Scheduled run due"
        } else if self.budgets.block(task, now).is_some() {
            "Waiting for task budget"
        } else if task.usage_defer && self.usage_block(task, now).is_some() {
            "Low remaining quota"
        } else if self.store.blocking(&task.id, None)?.is_some() {
            "Task locked"
        } else {
            return Ok(None);
        };
        Ok(Some(reason))
    }

    pub(super) fn polling_status(&self, now: DateTime<Utc>) -> Result<Value> {
        let mut map = serde_json::Map::new();
        for task in self.config.tasks.values() {
            let Some(interval) = task.poll_interval_secs else {
                continue;
            };
            let state = self.polls.states.get(&task.id);
            let checking = self.polls.checking(&task.id);
            let next = state.and_then(|s| s.next_check_at);
            let mut waiting = self.poll_wait(task, now)?;
            if !checking
                && waiting.is_none()
                && next.is_some_and(|at| at <= now)
                && self.running_screenings() >= self.config.settings.max_preflight_concurrent
            {
                waiting = Some("Waiting for a preflight slot");
            }
            map.insert(
                task.id.clone(),
                crate::store::poll::polling_json(interval, state, checking, waiting),
            );
        }
        Ok(Value::Object(map))
    }

    pub(super) fn start_due_polls(&mut self, now: DateTime<Utc>) -> Result<()> {
        if self.polls.states.is_empty()
            || self.config_error.is_some()
            || self.observation_failed
            || self.global_stop().is_some()
        {
            return Ok(());
        }
        let config = Arc::clone(&self.config);
        let mut room = config
            .settings
            .max_preflight_concurrent
            .saturating_sub(self.running_screenings());
        if room == 0 {
            return Ok(());
        }
        let mut due = Vec::new();
        for (id, state) in &self.polls.states {
            if let Some(at) = state.next_check_at
                && at <= now
                && !self.polls.checking(id)
            {
                due.push((at, &config.tasks[id]));
            }
        }
        due.sort_unstable_by(|(at, a), (bt, b)| at.cmp(bt).then_with(|| a.id.cmp(&b.id)));
        for (_, task) in due {
            if self.poll_wait(task, now)?.is_some() {
                continue;
            }
            let Some(guard) = worktree::try_repository_guard(&task.repo) else {
                continue;
            };
            self.begin_poll(task, guard, false, now)?;
            room -= 1;
            if room == 0 {
                break;
            }
        }
        Ok(())
    }

    pub(super) fn check_now(&mut self, id: &str, reply: Reply) {
        let mut reply = Some(reply);
        let start = (|| -> Result<()> {
            self.reload_checked()?;
            let config = Arc::clone(&self.config);
            let task = self.manual_task(&config, &self.task_config_errors, id)?;
            if !task.has_detector() {
                bail!("task needs probe or a preflight without resources");
            }
            self.check_unlocked(id, None)?;
            if self.polls.checking(id) {
                bail!("already checking this task")
            }
            if self.running_screenings() >= config.settings.max_preflight_concurrent {
                bail!("no preflight slot is available");
            }
            let guard = worktree::try_repository_guard(&task.repo)
                .ok_or_else(|| eyre!("repository busy"))?;
            self.begin_poll(task, guard, true, Utc::now())?.reply = reply.take();
            Ok(())
        })();
        if let Err(error) = start
            && let Some(reply) = reply
        {
            let _ = reply.send(Err(CommandError::from_report(
                error,
                ErrorCode::DaemonRejected,
            )));
        }
    }

    fn begin_poll(
        &mut self,
        task: &Task,
        guard: OwnedMutexGuard<()>,
        interactive: bool,
        now: DateTime<Utc>,
    ) -> Result<&mut Pending> {
        let mut run = new_record(task, &self.paths, now, false);
        run.polled = true;
        let plan = ScreenPlan::for_task(task, self.config.settings.max_preflight_concurrent);
        self.start_screening(
            &mut run,
            task,
            plan,
            guard,
            ScreenFor::Detect { interactive },
            now,
        )?;
        Ok(self
            .polls
            .active
            .entry(run.id.clone())
            .insert_entry(Pending {
                run,
                reply: None,
                stale: false,
            })
            .into_mut())
    }

    fn discard_poll_files(&self, id: &str) {
        if let Err(error) = std::fs::remove_dir_all(self.paths.run_dir(id)) {
            tracing::warn!(%id, %error, "cannot remove temporary poll files");
        }
    }

    pub(super) fn stop_polls(&mut self) {
        for (id, pending) in std::mem::take(&mut self.polls.active) {
            if let Some(reply) = pending.reply {
                let _ = reply.send(Err(stopping()));
            }
            self.discard_poll_files(&id);
        }
    }

    pub(super) fn finish_poll(
        &mut self,
        id: &str,
        outcome: Result<ScreenOutcome, String>,
        now: DateTime<Utc>,
    ) -> Result<()> {
        self.reload(false)?;
        let Some(Pending {
            mut run,
            reply,
            stale,
        }) = self.polls.active.remove(id)
        else {
            return Ok(());
        };
        if let Some(worker) = self.screen_workers.remove(id) {
            worker.abort();
        }
        let Some(Screening::Running { deadline, .. }) = self.screenings.remove(id) else {
            unreachable!("active poll without a screening")
        };
        let (result, summary, passed) = match outcome {
            _ if now >= deadline => (
                "error",
                format!("poll exceeded its deadline of {deadline}"),
                None,
            ),
            Err(why) | Ok(ScreenOutcome::Stopped(preflight::Stop::Failed(why), _)) => {
                ("error", why, None)
            }
            Ok(ScreenOutcome::Inconclusive(why)) => ("inconclusive", why, None),
            Ok(ScreenOutcome::Stopped(
                preflight::Stop::NothingToDo(why)
                | preflight::Stop::SourcesUnchanged(why)
                | preflight::Stop::Unchanged(why),
                _,
            )) => ("empty", why, None),
            Ok(ScreenOutcome::Passed(screened)) => {
                ("work", "Work detected".to_owned(), Some(screened))
            }
        };
        if let Some(reply) = reply {
            self.discard_poll_files(id);
            let _ = reply.send(Ok(json!({"result":result, "summary":summary})));
            return Ok(());
        }
        let config = Arc::clone(&self.config);
        let Some(task) = config
            .tasks
            .get(&run.task_id)
            .filter(|t| t.enabled && t.poll_interval_secs.is_some())
        else {
            self.discard_poll_files(id);
            return Ok(());
        };
        let Some(previous) = self.polls.states.get(&task.id) else {
            unreachable!("configured poll without state")
        };
        if stale
            || previous.next_check_at.is_some_and(|at| at > now)
            || self.poll_wait(task, now)?.is_some()
            || passed
                .as_ref()
                .is_some_and(|s| s.guard != task.manual_guard(&config.settings))
        {
            self.discard_poll_files(id);
            return Ok(());
        }
        let errors = if result == "error" {
            previous.consecutive_errors.saturating_add(1)
        } else {
            0
        };
        let state = PollState {
            fingerprint: previous.fingerprint.clone(),
            last_checked_at: Some(now),
            next_check_at: Some(next_check(now, task.poll_interval_secs.unwrap(), errors)),
            last_result: Some(result.to_owned()),
            last_error: matches!(result, "error" | "inconclusive").then_some(summary),
            consecutive_errors: errors,
        };
        self.atomically(|engine| {
            engine.store.save_poll_state(&task.id, &state)?;
            engine.store.record_poll(&task.id, now, passed.is_some())?;
            if let Some(screened) = &passed {
                run.scheduled_at = now;
                run.created_at = now;
                run.loop_state = task
                    .loop_limit
                    .allows_more(1)
                    .then(|| LoopState::first(task.loop_limit));
                engine.persist_event(
                    &mut run,
                    "poll detected work; run queued",
                    RunEvent::PollQueued,
                )?;
                engine.persist_event(
                    &mut run,
                    "poll screening passed",
                    RunEvent::ProbePassed {
                        probe_micros: screened.elapsed.num_microseconds().unwrap_or(i64::MAX),
                    },
                )?;
            }
            Ok(())
        })?;
        self.polls.states.insert(run.task_id, state);
        if let Some(screened) = passed {
            self.screenings.insert(run.id, Screening::Passed(screened));
        } else {
            self.discard_poll_files(id);
        }
        Ok(())
    }
}
