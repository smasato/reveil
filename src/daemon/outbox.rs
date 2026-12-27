//! Only the daemon touches SQLite. One queued osascript handoff may be in
//! flight; its completion, like a worker result, comes back to the loop.

use super::*;
use crate::notify::{FailureKind, Handoff};
use crate::store::outbox::Pending;

pub(super) type Deliveries = JoinSet<(Pending, Handoff)>;

async fn handoff(tern: Result<Tern>, message: &str) -> Handoff {
    match tern {
        Ok(tern) => tern.notify(message).await,
        Err(_) => Err(FailureKind::EnvironmentUnavailable),
    }
}

pub(super) async fn test_notification(tern: Result<Tern>) -> Result<Value> {
    Ok(
        match handoff(tern, "Test notification from the reveil daemon.").await {
            Ok(()) => json!({"ok": true}),
            Err(kind) => json!({"ok": false, "kind": kind}),
        },
    )
}

pub(super) enum Delivery {
    Send(String),
    Recheck,
    /// Not a failed attempt: the condition cannot be judged before this time.
    Wait(DateTime<Utc>),
    Stale,
}

impl Engine {
    pub(super) fn persist_alert(
        &mut self,
        run: &mut RunRecord,
        reason: &str,
        event: RunEvent<'_>,
    ) -> Result<()> {
        self.atomically(|engine| {
            engine.persist_event(run, reason, event)?;
            engine.store.enqueue_notice(&Notice::run(run))
        })
    }

    fn delivery(&self, notice: &Notice, now: DateTime<Utc>) -> Result<Delivery> {
        let message = match notice {
            Notice::Run { id, .. } => {
                let run = self.record(id)?;
                if !notice.applies_to(&run) || self.pending_pr(&run).is_some() {
                    return Ok(Delivery::Stale);
                }
                if run.status == RunStatus::Attention
                    && run.finished_at.is_none()
                    && self.backend_uncertain()
                {
                    return Ok(Delivery::Recheck);
                }
                let summary = shorten(run.summary.as_deref().unwrap_or("inspect run history"));
                format!("reveil {}: {:?}: {summary}", run.task_id, run.status)
            }
            Notice::PrCheck { id, .. } => {
                let run = self.record(id)?;
                if !notice.applies_to(&run) {
                    return Ok(Delivery::Stale);
                }
                let Some(message) = self.pr_check_message(&run)? else {
                    return Ok(Delivery::Stale);
                };
                message
            }
            Notice::FollowUp {
                task_id,
                key,
                source_run,
                reservation,
                fingerprint,
                expired,
            } => {
                if *expired {
                    let Some(task) = self.config.tasks.get(task_id) else {
                        return Ok(if self.task_config_errors.contains_key(task_id) {
                            Delivery::Recheck
                        } else {
                            Delivery::Stale
                        });
                    };
                    if !task.enabled
                        || !task.follow_up
                        || task.execution_fingerprint() != fingerprint.as_str()
                    {
                        return Ok(Delivery::Stale);
                    }
                    format!(
                        "reveil {task_id}: follow-up {key} expired before starting. Review its source: reveil show {source_run}"
                    )
                } else {
                    let Some(message) = self.follow_up_warning(reservation, now)? else {
                        return Ok(Delivery::Stale);
                    };
                    message
                }
            }
            Notice::ClosedPr { id, .. } => {
                let run = self.record(id)?;
                let Some((_, number)) = self.pending_pr(&run) else {
                    return Ok(Delivery::Stale);
                };
                if !notice.applies_to(&run) || !self.store.pr_closed_unmerged(&run)? {
                    return Ok(Delivery::Stale);
                }
                format!(
                    "reveil {}: PR #{number} closed without merging. Review the run before unblocking the task: reveil show {id}",
                    run.task_id
                )
            }
            Notice::Cleanup { id, .. } => {
                let run = self.record(id)?;
                let Some(error) = run
                    .cleanup
                    .as_deref()
                    .and_then(|s| s.strip_prefix("failed: "))
                else {
                    return Ok(Delivery::Stale);
                };
                if !notice.applies_to(&run) {
                    return Ok(Delivery::Stale);
                }
                format!(
                    "reveil {}: worktree cleanup failed: {}",
                    run.task_id,
                    shorten(error)
                )
            }
            Notice::Budget {
                task,
                period,
                start,
            } => match self.budgets.check(task, now, Some((period, *start))) {
                None => return Ok(Delivery::Stale),
                Some(budget::Block::Checking) => return Ok(Delivery::Recheck),
                Some(budget::Block::Exceeded(reason)) => format!("reveil {task}: {reason}"),
            },
            Notice::Freshness { task, stretch } => {
                let Some(deadline) = self.freshness_notice_deadline(task, *stretch, now)? else {
                    return Ok(Delivery::Stale);
                };
                if now < deadline {
                    return Ok(Delivery::Stale);
                }
                self.freshness_message(task, *stretch, now)?
            }
            Notice::PollHealth { task, since } => {
                return Ok(self.poll_alert_delivery(task, *since, now));
            }
            Notice::TernWait => {
                let queued = self.queue_waiting;
                if queued == 0 {
                    return Ok(Delivery::Stale);
                }
                format!("reveil: Tern does not answer; {queued} queued run(s) wait until it does")
            }
            Notice::Suspended | Notice::ScopedSuspended { .. } => {
                let Some(stop) = self
                    .suspensions
                    .iter()
                    .find(|stop| stop.matches_notice(notice))
                else {
                    return Ok(Delivery::Stale);
                };
                format!("reveil: dispatch suspended. {}", stop.message())
            }
        };
        Ok(Delivery::Send(message))
    }

    pub(super) fn dispatch_notification(&mut self, now: DateTime<Utc>) -> Result<()> {
        if !self.notifications.is_empty() {
            return Ok(());
        }
        // Bound work on the scheduler thread even after a long outage.
        for _ in 0..16 {
            let Some(pending) = self.store.due_notice(now)? else {
                break;
            };
            match self.delivery(&pending.notice, now)? {
                Delivery::Stale => self.store.remove_notice(pending.id)?,
                Delivery::Recheck => self
                    .store
                    .defer_notice(pending.id, now + TimeDelta::seconds(1))?,
                Delivery::Wait(until) => self.store.defer_notice(pending.id, until)?,
                Delivery::Send(message) => {
                    let sender = self.tern();
                    self.notifications
                        .spawn(async move { (pending, handoff(sender, &message).await) });
                    break;
                }
            }
        }
        Ok(())
    }

    pub(super) fn notification_done(&self, (pending, result): (Pending, Handoff)) -> Result<()> {
        if let Err(kind) = result {
            tracing::warn!(id = pending.id, %kind, "notification handoff failed");
        }
        self.store.finish_notice(&pending, result, Utc::now())
    }

    pub(super) async fn stop_notifications(&mut self) {
        let drain = async {
            loop {
                self.dispatch_notification(Utc::now())?;
                let Some(done) = self.notifications.join_next().await else {
                    return Ok::<(), eyre::Report>(());
                };
                self.notification_done(done?)?;
            }
        };
        match tokio::time::timeout(STOP_GRACE, drain).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(%error, "cannot drain notification outbox"),
            Err(_) => {
                self.notifications.abort_all();
                tracing::warn!("pending notifications retained for restart");
            }
        }
    }
}
