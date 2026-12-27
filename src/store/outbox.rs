//! The daemon is the only consumer. A delivery stays pending until osascript
//! succeeds, so losing the process at any point cannot lose the request.

use super::{Store, decode_json, decode_opt_time, encode_time, json_string};
use crate::model::{RunRecord, RunStatus};
use crate::notify::{self, Handoff};
use chrono::{DateTime, NaiveDate, TimeDelta, Utc};
use eyre::Result;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const RETRY_SECONDS: [i64; 3] = [5, 30, 300];

/// A stable identifier for the condition, not a copy of the message. The
/// sender reads current state again before each attempt, including on restart.
#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Notice {
    Run {
        id: String,
        segment: u32,
        status: RunStatus,
        released: bool,
        finished: bool,
        approval_at: Option<DateTime<Utc>>,
    },
    FollowUp {
        task_id: String,
        key: String,
        source_run: String,
        reservation: String,
        fingerprint: String,
        expired: bool,
    },
    ClosedPr {
        id: String,
        segment: u32,
    },
    PrCheck {
        id: String,
        segment: u32,
    },
    ScopedSuspended {
        scope: String,
        key: String,
    },
    Cleanup {
        id: String,
        segment: u32,
    },
    Budget {
        task: String,
        period: String,
        start: NaiveDate,
    },
    Freshness {
        task: String,
        stretch: super::freshness::Stretch,
    },
    /// `since` names one incident; the poll state decides whether it is current.
    PollHealth {
        task: String,
        since: DateTime<Utc>,
    },
    TernWait,
    Suspended,
}

impl Notice {
    pub(crate) fn run(run: &RunRecord) -> Self {
        Self::Run {
            id: run.id.clone(),
            segment: run.segment,
            status: run.status,
            released: run.released,
            finished: run.finished_at.is_some(),
            approval_at: run.approval.as_ref().map(|a| a.requested_at),
        }
    }

    /// A changed count does not start a new wait, but a different oldest
    /// request does. A final report can also replace a wait in the same segment.
    pub(crate) fn applies_to(&self, run: &RunRecord) -> bool {
        match self {
            Self::Run {
                segment,
                status,
                released,
                finished,
                approval_at,
                ..
            } => {
                run.segment == *segment
                    && run.status == *status
                    && run.released == *released
                    && run.finished_at.is_some() == *finished
                    && run.approval.as_ref().map(|a| a.requested_at) == *approval_at
            }
            Self::FollowUp { .. } => false,
            Self::ClosedPr { segment, .. } | Self::PrCheck { segment, .. } => {
                run.segment == *segment
                    && run.status == RunStatus::Attention
                    && !run.released
                    && !run.tab_closed
            }
            Self::Cleanup { segment, .. } => {
                run.segment == *segment
                    && run
                        .cleanup
                        .as_deref()
                        .is_some_and(|s| s.starts_with("failed: "))
            }
            Self::Budget { .. }
            | Self::Freshness { .. }
            | Self::PollHealth { .. }
            | Self::TernWait
            | Self::Suspended
            | Self::ScopedSuspended { .. } => false,
        }
    }
}

pub(crate) struct Pending {
    pub id: i64,
    pub notice: Notice,
    failures: usize,
}

pub(super) fn initialize(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS notification_outbox (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            notice TEXT UNIQUE,
            failures INTEGER NOT NULL DEFAULT 0,
            next_at INTEGER,
            failed_at INTEGER,
            CHECK ((notice IS NOT NULL AND next_at IS NOT NULL AND failed_at IS NULL)
                OR (notice IS NULL AND next_at IS NULL AND failed_at IS NOT NULL))
        );
        CREATE INDEX IF NOT EXISTS idx_notification_due ON notification_outbox (next_at)
            WHERE next_at IS NOT NULL;
        CREATE INDEX IF NOT EXISTS idx_notification_run
            ON notification_outbox (json_extract(notice, '$.id')) WHERE notice IS NOT NULL;
        CREATE TABLE IF NOT EXISTS notification_health (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            last_success_at INTEGER,
            last_failure_at INTEGER,
            last_failure_kind TEXT
        );",
    )?;
    prune(conn, Utc::now())
}

/// Remove obsolete retries in the same transaction as the run change, not
/// minutes later at the next retry. A late worker result can only affect its id.
pub(super) fn reconcile_run(conn: &Connection, run: &RunRecord, reopened: bool) -> Result<()> {
    let mut statement = conn.prepare_cached(
        "SELECT id, notice FROM notification_outbox WHERE notice IS NOT NULL AND json_extract(notice, '$.id') = ?1",
    )?;
    let mut rows = statement.query([&run.id])?;
    let mut stale = Vec::new();
    while let Some(row) = rows.next()? {
        let notice: Notice = decode_json(row.get_ref(1)?.as_str()?, "notification")?;
        if !notice.applies_to(run)
            || (reopened && matches!(notice, Notice::ClosedPr { .. }))
            || (matches!(notice, Notice::PrCheck { .. })
                && !super::pr_watch::has_watch(conn, &run.id)?)
        {
            stale.push(row.get::<_, i64>(0)?);
        }
    }
    for id in stale {
        conn.execute("DELETE FROM notification_outbox WHERE id = ?1", [id])?;
    }
    Ok(())
}

fn prune(conn: &Connection, now: DateTime<Utc>) -> Result<()> {
    conn.execute(
        "DELETE FROM notification_outbox WHERE failed_at <= ?1",
        [encode_time(now - TimeDelta::days(1))],
    )?;
    Ok(())
}

pub(super) fn enqueue(conn: &Connection, notice: &Notice) -> Result<()> {
    conn.execute(
        "INSERT INTO notification_outbox (notice, next_at) VALUES (?1, ?2) \
         ON CONFLICT(notice) DO NOTHING",
        params![
            json_string(notice, "notification")?,
            encode_time(Utc::now())
        ],
    )?;
    Ok(())
}

fn record_handoff(conn: &Connection, result: Handoff, now: DateTime<Utc>) -> Result<()> {
    let now = encode_time(now);
    match result {
        Ok(()) => conn.execute(
            "INSERT INTO notification_health (id, last_success_at) VALUES (1, ?1) \
             ON CONFLICT(id) DO UPDATE SET last_success_at = excluded.last_success_at",
            [now],
        )?,
        Err(kind) => conn.execute(
            "INSERT INTO notification_health (id, last_failure_at, last_failure_kind) VALUES (1, ?1, ?2) \
             ON CONFLICT(id) DO UPDATE SET last_failure_at = excluded.last_failure_at, \
                last_failure_kind = excluded.last_failure_kind",
            params![now, kind.as_str()],
        )?,
    };
    Ok(())
}

impl Store {
    pub(crate) fn enqueue_notice(&self, notice: &Notice) -> Result<()> {
        enqueue(&self.conn, notice)
    }

    pub(crate) fn cancel_notice(&self, notice: &Notice) -> Result<()> {
        self.conn.execute(
            "DELETE FROM notification_outbox WHERE notice = ?1",
            [json_string(notice, "notification")?],
        )?;
        Ok(())
    }

    pub(crate) fn due_notice(&self, now: DateTime<Utc>) -> Result<Option<Pending>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, notice, failures FROM notification_outbox \
             WHERE next_at <= ?1 ORDER BY next_at, id LIMIT 1",
        )?;
        let mut rows = stmt.query([encode_time(now)])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        Ok(Some(Pending {
            id: row.get(0)?,
            notice: decode_json(row.get_ref(1)?.as_str()?, "notification")?,
            failures: usize::from(row.get::<_, u8>(2)?),
        }))
    }

    /// Never remove by content: a new occurrence can have the same wording.
    pub(crate) fn remove_notice(&self, id: i64) -> Result<()> {
        self.conn
            .execute("DELETE FROM notification_outbox WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Waiting for a fresh local observation is not a failed delivery.
    pub(crate) fn defer_notice(&self, id: i64, until: DateTime<Utc>) -> Result<()> {
        self.conn.execute(
            "UPDATE notification_outbox SET next_at = ?2 WHERE id = ?1",
            params![id, encode_time(until)],
        )?;
        Ok(())
    }

    pub(crate) fn finish_notice(
        &self,
        pending: &Pending,
        result: Handoff,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        if result.is_ok() {
            tx.execute(
                "DELETE FROM notification_outbox WHERE id = ?1",
                [pending.id],
            )?;
        } else if let Some(&delay) = RETRY_SECONDS.get(pending.failures) {
            tx.execute(
                "UPDATE notification_outbox SET failures = failures + 1, next_at = ?2 WHERE id = ?1",
                params![pending.id, encode_time(now + TimeDelta::seconds(delay))],
            )?;
        } else {
            tx.execute(
                "UPDATE notification_outbox SET failures = failures + 1, notice = NULL, \
                 next_at = NULL, failed_at = ?2 WHERE id = ?1",
                params![pending.id, encode_time(now)],
            )?;
            prune(&tx, now)?;
        }
        // An already-stale notice stays gone, but its attempted handoff still counts.
        record_handoff(&tx, result, now)?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn record_notification_test(
        &self,
        result: &Value,
        now: DateTime<Utc>,
    ) -> Result<()> {
        record_handoff(&self.conn, notify::test_handoff(result)?, now)
    }

    pub(crate) fn outbox_status(&self, now: DateTime<Utc>) -> Result<Value> {
        let (pending, retrying, failed, next, success, failure, kind) = self.conn.query_row(
            "SELECT queue.*, h.last_success_at, h.last_failure_at, h.last_failure_kind \
             FROM (SELECT count(*) FILTER (WHERE failures = 0), \
                          count(*) FILTER (WHERE failures > 0 AND next_at IS NOT NULL), \
                          count(*) FILTER (WHERE failed_at > ?1), \
                          min(next_at) FILTER (WHERE failures > 0) FROM notification_outbox) AS queue \
             LEFT JOIN notification_health AS h ON h.id = 1",
            [encode_time(now - TimeDelta::days(1))],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get::<_, Option<String>>(6)?,
                ))
            },
        )?;
        Ok(json!({
            "pending": pending,
            "retrying": retrying,
            "failed": failed,
            "next_retry_at": decode_opt_time(next)?,
            "last_success_at": decode_opt_time(success)?,
            "last_failure_at": decode_opt_time(failure)?,
            "last_failure_kind": kind,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notify::FailureKind;

    #[test]
    fn retries_keep_their_deadline_and_exhaustion_expires_from_status() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite3");
        let store = Store::open(&path).unwrap();
        store.enqueue_notice(&Notice::Suspended).unwrap();
        let mut now = DateTime::from_timestamp_micros(Utc::now().timestamp_micros()).unwrap();
        for delay in [5, 30, 300] {
            let pending = store.due_notice(now).unwrap().unwrap();
            store
                .finish_notice(&pending, Err(FailureKind::Timeout), now)
                .unwrap();
            store.enqueue_notice(&Notice::Suspended).unwrap();
            now += TimeDelta::seconds(delay);
            assert!(
                store
                    .due_notice(now - TimeDelta::microseconds(1))
                    .unwrap()
                    .is_none()
            );
            assert_eq!(store.outbox_status(now).unwrap()["retrying"], 1);
        }
        let pending = store.due_notice(now).unwrap().unwrap();
        store
            .finish_notice(&pending, Err(FailureKind::NonzeroExit), now)
            .unwrap();
        assert_eq!(
            store.outbox_status(now).unwrap(),
            json!({
                "pending": 0, "retrying": 0, "failed": 1, "next_retry_at": null,
                "last_success_at": null,
                "last_failure_at": now,
                "last_failure_kind": "nonzero_exit",
            })
        );
        assert!(
            store
                .due_notice(now + TimeDelta::days(1))
                .unwrap()
                .is_none()
        );
        let later = now + TimeDelta::days(1);
        prune(&store.conn, later).unwrap();
        drop(store);
        let reopened = Store::open(&path).unwrap().outbox_status(later).unwrap();
        assert_eq!(reopened["failed"], 0);
        assert_eq!(reopened["last_failure_at"], json!(now));
        assert_eq!(reopened["last_failure_kind"], "nonzero_exit");
    }

    #[test]
    fn a_late_failure_cannot_defer_a_new_occurrence_of_the_same_notice() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("state.sqlite3")).unwrap();
        store.enqueue_notice(&Notice::Suspended).unwrap();
        let stale = store.due_notice(Utc::now()).unwrap().unwrap();
        store.remove_notice(stale.id).unwrap();
        store.enqueue_notice(&Notice::Suspended).unwrap();

        let now = Utc::now();
        store
            .finish_notice(&stale, Err(FailureKind::Timeout), now)
            .unwrap();
        let current = store.due_notice(now).unwrap().unwrap();
        assert_ne!(current.id, stale.id);
        let status = store.outbox_status(now).unwrap();
        assert_eq!(status["pending"], 1);
        assert_eq!(status["retrying"], 0);
        assert_eq!(status["last_failure_kind"], "timeout");
    }

    #[test]
    fn a_budget_marker_cannot_commit_without_its_pending_alert() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite3");
        let mut store = Store::open(&path).unwrap();
        let day = Utc::now().date_naive();
        store
            .conn
            .execute_batch(
                "CREATE TRIGGER reject_alert BEFORE INSERT ON notification_outbox
             BEGIN SELECT RAISE(ABORT, 'cannot queue'); END;",
            )
            .unwrap();
        assert!(store.mark_budget_alert("task", "daily", day).is_err());
        store
            .conn
            .execute_batch("DROP TRIGGER reject_alert")
            .unwrap();
        store.mark_budget_alert("task", "daily", day).unwrap();
        drop(store);
        let mut store = Store::open(&path).unwrap();
        let alert = store.due_notice(Utc::now()).unwrap().unwrap();
        assert!(
            matches!(alert.notice, Notice::Budget { task, period, start }
            if task == "task" && period == "daily" && start == day)
        );
        store.remove_notice(alert.id).unwrap();
        store.mark_budget_alert("task", "daily", day).unwrap();
        assert!(store.due_notice(Utc::now()).unwrap().is_none());
    }
}
