//! Detection borrows a screening slot and a private run directory, not a task
//! lock or a history row. Only a positive automatic check promotes both the
//! directory and the completed screening into the ordinary queue.
//!
//! Windows gate only when an automatic check may start. Health is judged on
//! every tick but written only when it changes: the unchecked clock advances
//! in memory and the stored row stays valid between its pause transitions.
use super::outbox::Delivery;
use super::*;
use crate::store::poll::{
    AlertReason, PollAlert, PollHealth, PollState, Unchecked, admitted, open_time,
};

#[derive(Default)]
pub(super) struct Polls {
    pub states: BTreeMap<String, PollState>,
    pub active: HashMap<String, Pending>,
}

pub(super) struct Pending {
    pub run: RunRecord,
    reply: Option<Reply>,
    stale: bool,
    /// End of the window an automatic check started in.
    close: Option<DateTime<Utc>>,
    /// An automatic check started before the task was overdue.
    timely: bool,
}

impl Polls {
    fn checking(&self, task: &str) -> bool {
        self.active.values().any(|p| p.run.task_id == task)
    }
}

/// A check that falls due outside the windows waits for the next opening;
/// the checks missed while closed are not made up.
fn next_check(task: &Task, now: DateTime<Utc>, interval: u64, errors: u32) -> DateTime<Utc> {
    let backoff = interval.saturating_mul(1 << errors.min(12)).min(3600);
    let delay = interval.max(backoff);
    let due = i64::try_from(delay)
        .ok()
        .and_then(TimeDelta::try_seconds)
        .and_then(|delta| now.checked_add_signed(delta))
        .unwrap_or(DateTime::<Utc>::MAX_UTC);
    admitted(task, due)
}

/// The end of the window open at `now`, or `None` outside every window.
fn window_close(task: &Task, now: DateTime<Utc>) -> Option<Option<DateTime<Utc>>> {
    match &task.poll_windows {
        Some(windows) => windows
            .containing(now, task.tz())
            .map(|window| Some(window.end)),
        None => Some(None),
    }
}

/// Raise, keep or clear the task's single incident. Returns the previous
/// alert when this changes it. An overdue task with a timely check still out
/// is not reported until that check ends.
fn settle(
    task: &Task,
    health: &mut PollHealth,
    deferred: bool,
    now: DateTime<Utc>,
) -> Option<Option<PollAlert>> {
    let failing = health.failing(task);
    let overdue = health.overdue(task, now);
    let reason = if failing {
        Some(AlertReason::Failures)
    } else if overdue {
        Some(AlertReason::Unchecked)
    } else {
        None
    };
    let next = match (health.alert, reason) {
        (Some(alert), Some(reason)) => {
            let holds = match alert.reason {
                AlertReason::Failures => failing,
                AlertReason::Unchecked => overdue,
            };
            Some(if holds {
                alert
            } else {
                PollAlert { reason, ..alert }
            })
        }
        (None, Some(AlertReason::Unchecked)) if deferred => None,
        (None, Some(reason)) => Some(PollAlert { reason, since: now }),
        (_, None) => None,
    };
    (next != health.alert).then(|| std::mem::replace(&mut health.alert, next))
}

fn sync_notice(
    store: &Store,
    task: &str,
    previous: Option<PollAlert>,
    current: Option<PollAlert>,
) -> Result<()> {
    let notice = |alert: PollAlert| Notice::PollHealth {
        task: task.to_owned(),
        since: alert.since,
    };
    match (previous, current) {
        (Some(old), None) => store.cancel_notice(&notice(old)),
        (None, Some(new)) => store.enqueue_notice(&notice(new)),
        _ => Ok(()),
    }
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
                replaced => {
                    if let Some(old) = &replaced {
                        sync_notice(&self.store, &task.id, old.health.alert, None)?;
                    }
                    let state = PollState {
                        fingerprint,
                        next_check_at: Some(admitted(task, now)),
                        ..PollState::default()
                    };
                    self.store.save_poll_state(&task.id, &state)?;
                    state
                }
            };
            states.insert(task.id.clone(), state);
        }
        for (id, old) in &saved {
            self.store.delete_poll_state(id)?;
            sync_notice(&self.store, id, old.health.alert, None)?;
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
        let Some(due) = self
            .config
            .tasks
            .get(&run.task_id)
            .and_then(|task| Some(next_check(task, finished, task.poll_interval_secs?, 0)))
        else {
            return Ok(());
        };
        if state.next_check_at.is_none_or(|at| due > at) {
            state.next_check_at = Some(due);
            self.store.save_poll_state(&run.task_id, state)?;
        }
        Ok(())
    }

    fn poll_wait(&self, task: &Task, now: DateTime<Utc>) -> Result<Option<&'static str>> {
        if !task.enabled {
            Ok(Some("Disabled"))
        } else if self.config_error.is_some() || self.observation_failed {
            Ok(Some("Dispatch suspended"))
        } else {
            self.poll_hold(task, now)
        }
    }

    /// The reasons a missing check is expected rather than a fault: the task
    /// is deliberately stopped or held back, or it is about to run anyway.
    fn poll_hold(&self, task: &Task, now: DateTime<Utc>) -> Result<Option<&'static str>> {
        let reason = if self.task_stop(task).is_some() {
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
            if task.poll_interval_secs.is_none() {
                continue;
            }
            let state = self.polls.states.get(&task.id);
            let checking = self.polls.checking(&task.id);
            let next = state.and_then(|s| s.next_check_at);
            let mut waiting = self.poll_wait(task, now)?;
            if !checking && waiting.is_none() {
                if window_close(task, now).is_none() {
                    waiting = Some(crate::store::poll::OUTSIDE_WINDOW);
                } else if next.is_some_and(|at| at <= now)
                    && self.running_screenings() >= self.config.settings.max_preflight_concurrent
                {
                    waiting = Some("Waiting for a preflight slot");
                }
            }
            map.insert(
                task.id.clone(),
                crate::store::poll::polling_json(task, state, checking, waiting, now),
            );
        }
        Ok(Value::Object(map))
    }

    /// Advance each unchecked clock to `now` and settle alerts. A held task
    /// accrues nothing; time outside the windows never counts.
    fn watch_poll_health(&mut self, config: &Config, now: DateTime<Utc>) -> Result<()> {
        let mut states = std::mem::take(&mut self.polls.states);
        let result = states
            .iter_mut()
            .try_for_each(|(id, state)| self.watch_poll(&config.tasks[id], state, now));
        self.polls.states = states;
        result
    }

    fn watch_poll(&mut self, task: &Task, state: &mut PollState, now: DateTime<Utc>) -> Result<()> {
        let mut health = state.health;
        if task.max_poll_unchecked_secs.is_none()
            && task.max_poll_failures.is_none()
            && health.unchecked.is_none()
            && health.alert.is_none()
        {
            return Ok(());
        }
        let save = if task.max_poll_unchecked_secs.is_none() {
            health.unchecked.take().is_some()
        } else {
            match &mut health.unchecked {
                None => {
                    health.unchecked = Some(Unchecked {
                        at: now,
                        eligible_micros: 0,
                        paused: self.poll_hold(task, now)?.is_some(),
                    });
                    true
                }
                Some(unchecked) => {
                    if now > unchecked.at {
                        if !unchecked.paused {
                            let open = open_time(task, unchecked.at, now);
                            unchecked.eligible_micros = unchecked
                                .eligible_micros
                                .saturating_add(open.num_microseconds().unwrap_or(i64::MAX));
                        }
                        unchecked.at = now;
                    }
                    // Record a hold or release even while the windows are
                    // closed, so a restart never resumes from a stale one.
                    let held = self.poll_hold(task, now)?.is_some();
                    std::mem::replace(&mut unchecked.paused, held) != held
                }
            }
        };
        let deferred = self
            .polls
            .active
            .values()
            .any(|p| p.timely && p.run.task_id == task.id);
        let previous = settle(task, &mut health, deferred, now);
        let unsaved = std::mem::replace(&mut state.health, health);
        if save || previous.is_some() {
            let written = self.atomically(|engine| {
                engine.store.save_poll_state(&task.id, state)?;
                match previous {
                    Some(previous) => sync_notice(&engine.store, &task.id, previous, health.alert),
                    None => Ok(()),
                }
            });
            if written.is_err() {
                state.health = unsaved;
            }
            written?;
        }
        Ok(())
    }

    /// Stale once the incident named by `since` is over. Outside the windows
    /// nothing can end it, so the notice waits for the next opening instead
    /// of interrupting or being dropped.
    pub(super) fn poll_alert_delivery(
        &self,
        id: &str,
        since: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Delivery {
        let current = self.polls.states.get(id).and_then(|state| {
            let alert = state.health.alert.filter(|alert| alert.since == since)?;
            Some((state, alert, self.config.tasks.get(id)?))
        });
        let Some((state, alert, task)) = current else {
            return Delivery::Stale;
        };
        // The outbox runs before the first tick after a restart or reload.
        // A changed threshold can retire the incident or change its reason;
        // let the health tick settle both the state and notice together.
        let still_due = match alert.reason {
            AlertReason::Failures => state.health.failing(task),
            AlertReason::Unchecked => state.health.overdue(task, now),
        };
        if !still_due {
            return Delivery::Recheck;
        }
        if window_close(task, now).is_none() {
            return Delivery::Wait(admitted(task, now));
        }
        Delivery::Send(match alert.reason {
            AlertReason::Failures => format!(
                "reveil {id}: {} poll checks in a row failed or were inconclusive: {}",
                state.health.consecutive_failures,
                shorten(state.last_error.as_deref().unwrap_or("inspect the task"))
            ),
            AlertReason::Unchecked => {
                let secs = state
                    .health
                    .unchecked
                    .map_or(0, |unchecked| unchecked.eligible(task, now).num_seconds());
                format!(
                    "reveil {id}: no conclusive poll check in {} of eligible time",
                    humantime::format_duration(Duration::from_secs(secs.max(0).unsigned_abs()))
                )
            }
        })
    }

    pub(super) fn start_due_polls(&mut self, now: DateTime<Utc>) -> Result<()> {
        if self.polls.states.is_empty() {
            return Ok(());
        }
        let config = Arc::clone(&self.config);
        self.watch_poll_health(&config, now)?;
        if self.config_error.is_some() || self.observation_failed || self.global_stop().is_some() {
            return Ok(());
        }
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
            let Some(close) = window_close(task, now) else {
                continue;
            };
            if self.poll_wait(task, now)?.is_some() {
                continue;
            }
            let Some(guard) = worktree::try_repository_guard(&task.repo) else {
                continue;
            };
            let pending = self.begin_poll(task, guard, false, now)?;
            pending.close = close;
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
        let timely = !interactive
            && self
                .polls
                .states
                .get(&task.id)
                .is_some_and(|state| !state.health.overdue(task, now));
        Ok(self
            .polls
            .active
            .entry(run.id.clone())
            .insert_entry(Pending {
                run,
                reply: None,
                stale: false,
                close: None,
                timely,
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
            close,
            ..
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
        let work = passed.is_some();
        // Work found after the window closed is detected again when it reopens.
        let passed = passed.filter(|_| close.is_none_or(|end| now < end));
        let mut health = previous.health;
        if work || result == "empty" {
            health.last_conclusive_at = Some(now);
            health.consecutive_failures = 0;
            health.unchecked = task.max_poll_unchecked_secs.map(|_| Unchecked {
                at: now,
                eligible_micros: 0,
                paused: passed.is_some(),
            });
        } else {
            health.consecutive_failures = health.consecutive_failures.saturating_add(1);
        }
        let alerted = settle(task, &mut health, false, now);
        let state = PollState {
            fingerprint: previous.fingerprint.clone(),
            last_checked_at: Some(now),
            next_check_at: Some(next_check(
                task,
                now,
                task.poll_interval_secs.unwrap(),
                errors,
            )),
            last_result: Some(result.to_owned()),
            last_error: matches!(result, "error" | "inconclusive").then_some(summary),
            consecutive_errors: errors,
            health,
        };
        self.atomically(|engine| {
            engine.store.save_poll_state(&task.id, &state)?;
            engine.store.record_poll(&task.id, now, work)?;
            if let Some(previous) = alerted {
                sync_notice(&engine.store, &task.id, previous, health.alert)?;
            }
            if let Some(screened) = &passed {
                run.scheduled_at = now;
                run.created_at = now;
                run.loop_state = task.loop_limit.allows_more(1).then(|| task.first_loop());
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
