//! Reservation lifetime and its audit/outbox changes share a SQLite savepoint.

use super::FollowUpReservation;
use crate::model::{CommandError, ErrorCode, FollowUp, Task};
use crate::store::{
    Store, decode_time, encode_time,
    events::append_note,
    outbox::{Notice, enqueue},
};
use chrono::{DateTime, Utc};
use eyre::Result;
use rusqlite::{Connection, OptionalExtension, Params, Row, params};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;

pub(in crate::store) const SCHEDULED: &str = "follow-up scheduled";
pub(in crate::store) const EXPIRED: &str = "follow-up expired";

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CheckEnd {
    Expired,
    ManualCancel,
    TaskChanged,
    TaskDisabled,
    FollowUpsDisabled,
    TaskRemoved,
    SourceWithdrawn,
}

impl CheckEnd {
    fn note(self) -> &'static str {
        match self {
            Self::Expired => EXPIRED,
            Self::ManualCancel => "follow-up cancelled manually",
            Self::TaskChanged => "follow-up cancelled: task definition changed",
            Self::TaskDisabled => "follow-up cancelled: task disabled",
            Self::FollowUpsDisabled => "follow-up cancelled: follow-ups disabled",
            Self::TaskRemoved => "follow-up cancelled: task removed",
            Self::SourceWithdrawn => "follow-up cancelled: source outcome withdrawn",
        }
    }
}

fn read_follow_up(row: &Row<'_>) -> Result<FollowUp> {
    Ok(FollowUp {
        task_id: row.get("task_id")?,
        key: row.get("key")?,
        source_run: row.get("source_run")?,
        due_at: decode_time(row.get("due_at")?)?,
        expires_at: decode_time(row.get("expires_at")?)?,
        attempt: row.get("attempt")?,
        reason: row.get("reason")?,
        reference: row.get("reference")?,
    })
}

pub(in crate::store) fn read_reservation(row: &Row<'_>) -> Result<FollowUpReservation> {
    let reservation = match row.get("reservation") {
        Ok(reservation) => reservation,
        Err(rusqlite::Error::InvalidColumnName(_)) => None,
        Err(error) => return Err(error.into()),
    };
    Ok(FollowUpReservation {
        check: read_follow_up(row)?,
        reservation,
    })
}

fn cancel_warning(conn: &Connection, reservation: &str) -> Result<()> {
    conn.prepare_cached(
        "DELETE FROM notification_outbox WHERE notice IS NOT NULL AND
         json_extract(notice, '$.kind')='follow_up' AND json_extract(notice, '$.expired')=0
         AND json_extract(notice, '$.reservation')=?1",
    )?
    .execute([reservation])?;
    Ok(())
}

/// An expiry can be superseded while an outbox retry waits. Do not delete
/// its historical event, or touch a new reservation's advance warning.
fn cancel_expiries(
    conn: &Connection,
    task: &str,
    key: Option<&str>,
    source: Option<&str>,
    fingerprint: Option<&str>,
) -> Result<()> {
    conn.prepare_cached(
        "DELETE FROM notification_outbox WHERE notice IS NOT NULL AND
         json_extract(notice, '$.kind')='follow_up' AND json_extract(notice, '$.expired')=1
         AND json_extract(notice, '$.task_id')=?1
         AND (?2 IS NULL OR json_extract(notice, '$.key')=?2)
         AND (?3 IS NULL OR json_extract(notice, '$.source_run')=?3)
         AND (?4 IS NULL OR json_extract(notice, '$.fingerprint')=?4)",
    )?
    .execute(params![task, key, source, fingerprint])?;
    Ok(())
}

macro_rules! remove {
    ($filter:literal) => {
        concat!(
            "DELETE FROM follow_ups WHERE ",
            $filter,
            " RETURNING task_id, key, source_run, reservation, expires_at, fingerprint"
        )
    };
}

fn remove_checks(
    conn: &Connection,
    sql: &str,
    values: impl Params,
    outcome: Option<(CheckEnd, DateTime<Utc>)>,
) -> Result<bool> {
    let mut stmt = conn.prepare_cached(sql)?;
    let mut rows = stmt.query(values)?;
    let mut removed = false;
    while let Some(row) = rows.next()? {
        removed = true;
        let reservation = row.get_ref(3)?.as_str()?;
        cancel_warning(conn, reservation)?;
        let Some((end, at)) = outcome else {
            // The launched run is the audit trail for a consumed timer.
            continue;
        };
        let end = if row.get::<_, i64>(4)? <= encode_time(at) {
            CheckEnd::Expired
        } else {
            end
        };
        let key = row.get_ref(1)?.as_str()?;
        let source_run = row.get_ref(2)?.as_str()?;
        append_note(
            conn,
            source_run,
            at,
            end.note(),
            json!({"key":key, "reservation":reservation, "follow_up_end":end}),
        )?;
        if end == CheckEnd::Expired {
            enqueue(
                conn,
                &Notice::FollowUp {
                    task_id: row.get(0)?,
                    key: key.into(),
                    source_run: source_run.into(),
                    reservation: reservation.into(),
                    fingerprint: row.get(5)?,
                    expired: true,
                },
            )?;
        }
    }
    Ok(removed)
}

fn expire_key(conn: &Connection, task: &str, key: &str, at: DateTime<Utc>) -> Result<()> {
    remove_checks(
        conn,
        remove!("task_id=?1 AND key=?2 AND expires_at<=?3"),
        params![task, key, encode_time(at)],
        Some((CheckEnd::Expired, at)),
    )?;
    Ok(())
}

pub(super) fn withdraw(
    conn: &Connection,
    task: &str,
    source: &str,
    at: DateTime<Utc>,
) -> Result<()> {
    remove_checks(
        conn,
        remove!("task_id=?1 AND source_run=?2"),
        params![task, source],
        Some((CheckEnd::SourceWithdrawn, at)),
    )?;
    cancel_expiries(conn, task, None, Some(source), None)
}

pub(super) fn discard_definition(
    conn: &Connection,
    task: &str,
    fingerprint: &str,
    at: DateTime<Utc>,
    end: CheckEnd,
) -> Result<()> {
    remove_checks(
        conn,
        remove!("task_id=?1 AND fingerprint=?2"),
        params![task, fingerprint],
        Some((end, at)),
    )?;
    cancel_expiries(conn, task, None, None, Some(fingerprint))
}

impl Store {
    /// A later regular run cannot postpone a pending check indefinitely or
    /// restart its attempt counter. The first unexpired request for a key wins.
    pub(crate) fn put_follow_up(
        &mut self,
        task: &Task,
        check: &FollowUp,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        let tx = self.conn.savepoint()?;
        expire_key(&tx, &task.id, &check.key, now)?;
        let inserted = tx.execute(
            "INSERT INTO follow_ups(task_id, key, fingerprint, source_run, due_at, expires_at, attempt, reason, reference)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9) ON CONFLICT(task_id, key) DO NOTHING",
            params![task.id, check.key, task.execution_fingerprint(), check.source_run,
                encode_time(check.due_at), encode_time(check.expires_at), check.attempt, check.reason, check.reference],
        )? != 0;
        if inserted {
            let reservation: String = tx.query_row(
                "SELECT reservation FROM follow_ups WHERE task_id=?1 AND key=?2",
                params![task.id, check.key],
                |row| row.get(0),
            )?;
            append_note(
                &tx,
                &check.source_run,
                now,
                SCHEDULED,
                json!({"follow_up":check, "reservation":reservation}),
            )?;
            cancel_expiries(&tx, &task.id, Some(&check.key), None, None)?;
        }
        tx.commit()?;
        Ok(inserted)
    }

    /// Launch consumes a timer without recording a cancellation.
    pub(crate) fn delete_follow_up(&mut self, task: &str, key: &str) -> Result<bool> {
        let tx = self.conn.savepoint()?;
        let removed = remove_checks(
            &tx,
            remove!("task_id=?1 AND key=?2"),
            params![task, key],
            None,
        )?;
        tx.commit()?;
        Ok(removed)
    }

    pub(crate) fn cancel_follow_up_by_key(
        &mut self,
        task: &str,
        key: &str,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        let tx = self.conn.savepoint()?;
        expire_key(&tx, task, key, now)?;
        let removed = remove_checks(
            &tx,
            remove!("task_id=?1 AND key=?2"),
            params![task, key],
            Some((CheckEnd::ManualCancel, now)),
        )?;
        tx.commit()?;
        Ok(removed)
    }

    pub(crate) fn cancel_follow_up(
        &mut self,
        task: &Task,
        key: &str,
        reservation: &str,
        now: DateTime<Utc>,
    ) -> Result<()> {
        if task.enabled && task.follow_up {
            let tx = self.conn.savepoint()?;
            let removed = remove_checks(
                &tx,
                remove!(
                    "task_id=?1 AND key=?2 AND reservation=?3 AND expires_at>?4 AND fingerprint=?5"
                ),
                params![
                    task.id,
                    key,
                    reservation,
                    encode_time(now),
                    task.execution_fingerprint()
                ],
                Some((CheckEnd::ManualCancel, now)),
            )?;
            tx.commit()?;
            if removed {
                return Ok(());
            }
        }
        Err(CommandError::new(
            ErrorCode::StateChanged,
            format!("follow-up {key} changed or is no longer pending; review it before cancelling"),
        )
        .into())
    }

    pub(crate) fn expire_follow_ups(&mut self, now: DateTime<Utc>) -> Result<()> {
        let tx = self.conn.savepoint()?;
        remove_checks(
            &tx,
            remove!("expires_at<=?1"),
            [encode_time(now)],
            Some((CheckEnd::Expired, now)),
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn resolve_follow_up_case(
        &mut self,
        task: &str,
        run: &str,
        at: DateTime<Utc>,
    ) -> Result<()> {
        let tx = self.conn.savepoint()?;
        append_note(
            &tx,
            run,
            at,
            "follow-up resolved",
            json!({"follow_up_resolved":true}),
        )?;
        cancel_expiries(&tx, task, None, Some(run), None)?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn follow_ups(&self, task: &Task) -> Result<Vec<FollowUp>> {
        self.task_pending_checks(task, read_follow_up)
    }

    pub(crate) fn follow_up_reservations(&self, task: &Task) -> Result<Vec<FollowUpReservation>> {
        self.task_pending_checks(task, read_reservation)
    }

    fn task_pending_checks<T>(
        &self,
        task: &Task,
        read: impl Fn(&Row<'_>) -> Result<T>,
    ) -> Result<Vec<T>> {
        if !self.has_continuity || !task.enabled || !task.follow_up {
            return Ok(Vec::new());
        }
        self.checks(
            "SELECT * FROM follow_ups WHERE task_id=?1 AND fingerprint=?2 AND expires_at>?3 ORDER BY due_at, key",
            params![task.id, task.execution_fingerprint(), encode_time(Utc::now())], read,
        )
    }

    pub(crate) fn due_follow_ups(&self, now: DateTime<Utc>) -> Result<Vec<FollowUp>> {
        self.checks(
            "SELECT * FROM follow_ups WHERE due_at<=?1 ORDER BY due_at, task_id, key",
            [encode_time(now)],
            read_follow_up,
        )
    }

    pub(crate) fn pending_follow_ups(
        &self,
        now: DateTime<Utc>,
    ) -> Result<Vec<FollowUpReservation>> {
        self.checks(
            "SELECT * FROM follow_ups WHERE expires_at>?1 ORDER BY due_at, task_id, key",
            [encode_time(now)],
            read_reservation,
        )
    }

    fn checks<T>(
        &self,
        sql: &str,
        values: impl Params,
        read: impl Fn(&Row<'_>) -> Result<T>,
    ) -> Result<Vec<T>> {
        if !self.has_continuity {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare_cached(sql)?;
        let mut rows = stmt.query(values)?;
        let mut checks = Vec::new();
        while let Some(row) = rows.next()? {
            checks.push(read(row)?);
        }
        Ok(checks)
    }

    /// Unclaimed warnings approaching expiry (false), and still-queued
    /// warnings that may have become stale (true). No work for sent notices.
    pub(crate) fn follow_up_alerts(
        &self,
        now: DateTime<Utc>,
        horizon: DateTime<Utc>,
    ) -> Result<HashMap<String, bool>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT reservation, 0 FROM follow_ups
             WHERE expires_at>?1 AND expires_at<=?2 AND due_at<=?1 AND expiry_warned=0
             UNION ALL
             SELECT json_extract(notice, '$.reservation'), 1 FROM notification_outbox WHERE notice IS NOT NULL
             AND json_extract(notice, '$.kind')='follow_up' AND json_extract(notice, '$.expired')=0",
        )?;
        let rows = stmt.query_map(params![encode_time(now), encode_time(horizon)], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn clear_follow_up_warning(&self, reservation: &str) -> Result<()> {
        cancel_warning(&self.conn, reservation)
    }

    pub(crate) fn warn_follow_up(&mut self, check: &FollowUp, reservation: &str) -> Result<()> {
        let tx = self.conn.savepoint()?;
        let fingerprint: Option<String> = tx
            .prepare_cached(
                "UPDATE follow_ups SET expiry_warned=1
             WHERE task_id=?1 AND key=?2 AND reservation=?3 AND expiry_warned=0
             RETURNING fingerprint",
            )?
            .query_row(params![check.task_id, check.key, reservation], |row| {
                row.get(0)
            })
            .optional()?;
        if let Some(fingerprint) = fingerprint {
            enqueue(
                &tx,
                &Notice::FollowUp {
                    task_id: check.task_id.clone(),
                    key: check.key.clone(),
                    source_run: check.source_run.clone(),
                    reservation: reservation.into(),
                    fingerprint,
                    expired: false,
                },
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}
