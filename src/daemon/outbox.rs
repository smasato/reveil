//! Only the daemon touches SQLite. One asynchronous osascript invocation may
//! be in flight; its completion, like a worker result, comes back to the loop.

use super::*;
use crate::store::outbox::Pending;

pub(super) type Deliveries = JoinSet<(Pending, Result<()>)>;

enum Delivery {
    Send(String),
    Recheck,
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
                    && self.backend_uncertain
                {
                    return Ok(Delivery::Recheck);
                }
                let summary = shorten(run.summary.as_deref().unwrap_or("inspect run history"));
                format!("reveil {}: {:?}: {summary}", run.task_id, run.status)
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
            Notice::TernWait => {
                let queued = self.queue_waiting;
                if queued == 0 || !self.backend_uncertain {
                    return Ok(Delivery::Stale);
                }
                format!("reveil: Tern does not answer; {queued} queued run(s) wait until it does")
            }
            Notice::Suspended => {
                let Some(reason) = &self.dispatch_suspended else {
                    return Ok(Delivery::Stale);
                };
                format!("reveil: dispatch suspended until `reveil daemon resume`: {reason}")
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
                Delivery::Send(message) => {
                    let sender = self.tern();
                    self.notifications.spawn(async move {
                        let result = match sender {
                            Ok(tern) => tern.notify(&message).await,
                            Err(error) => Err(error),
                        };
                        (pending, result)
                    });
                    break;
                }
            }
        }
        Ok(())
    }

    pub(super) fn notification_done(&self, (pending, result): (Pending, Result<()>)) -> Result<()> {
        match result {
            Ok(()) => self.store.remove_notice(pending.id),
            Err(error) => {
                tracing::warn!(id = pending.id, %error, "notification handoff failed");
                self.store.fail_notice(&pending, Utc::now())
            }
        }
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
