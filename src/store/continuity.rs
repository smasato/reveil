//! Mutable task context, separate from the append-only history of each run.

use super::{Store, decode_json, decode_time, encode_time, json_string};
use crate::model::{CommandError, ErrorCode, FollowUp, Task, TaskHold, TaskMemory};
use chrono::{DateTime, Utc};
use eyre::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::Serialize;
use std::collections::BTreeMap;

// These two tables extend v8 without changing a run, event or cursor. Old
// histories stay readable even before the first writable open.
pub(super) fn available(conn: &Connection) -> Result<bool> {
    match conn.query_row(
        "SELECT count(*) FROM sqlite_schema WHERE type='table' AND name IN ('task_memory', 'follow_ups')",
        [], |row| row.get::<_, u32>(0),
    )? {
        0 => Ok(false),
        2 => Ok(true),
        _ => bail!("incomplete task state: expected both task_memory and follow_ups"),
    }
}

/// Side tables added later may not exist in a read-only v8 history.
fn has_table(conn: &Connection, name: &str) -> Result<bool> {
    Ok(conn
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1)",
        )?
        .query_row([name], |row| row.get(0))?)
}

/// Whether run `?2` may change a saved hold: it recorded that hold itself, or
/// it launched after the hold was recorded and so was shown it. `events.id`
/// only grows, so the order does not depend on a clock.
macro_rules! knows_hold {
    () => {
        "(task_holds.source_run = ?2 OR task_holds.recorded_event < \
         (SELECT min(id) FROM events \
          WHERE run_id = ?2 AND json_extract(data, '$.kind') = 'launch'))"
    };
}

fn has_reservation_ids(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('follow_ups') WHERE name='reservation')",
        [],
        |row| row.get(0),
    )?)
}

pub(super) fn initialize(conn: &Connection) -> Result<()> {
    if available(conn)?
        && has_table(conn, "task_holds")?
        && has_reservation_ids(conn)?
        && has_table(conn, "task_memory_fences")?
    {
        return Ok(());
    }
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS task_memory (
            task_id TEXT PRIMARY KEY,
            fingerprint TEXT NOT NULL,
            source_run TEXT NOT NULL REFERENCES runs(id),
            updated_at INTEGER NOT NULL,
            memory TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS follow_ups (
            task_id TEXT NOT NULL,
            key TEXT NOT NULL,
            fingerprint TEXT NOT NULL,
            source_run TEXT NOT NULL REFERENCES runs(id),
            due_at INTEGER NOT NULL,
            expires_at INTEGER NOT NULL,
            attempt INTEGER NOT NULL,
            reason TEXT NOT NULL,
            reference TEXT,
            PRIMARY KEY (task_id, key)
        );
        CREATE INDEX IF NOT EXISTS idx_follow_ups_due ON follow_ups(due_at, task_id, key);
        CREATE TABLE IF NOT EXISTS task_holds (
            task_id TEXT PRIMARY KEY,
            source_run TEXT NOT NULL REFERENCES runs(id),
            updated_at INTEGER NOT NULL,
            recorded_event INTEGER NOT NULL,
            pr TEXT,
            head TEXT,
            reason TEXT
        );",
    )?;
    if !has_reservation_ids(&tx)? {
        // Give every insertion a new identity, even when all the visible fields
        // are identical to a cancelled row. The trigger covers older writers too.
        tx.execute_batch(
            "ALTER TABLE follow_ups ADD COLUMN reservation TEXT;
             UPDATE follow_ups SET reservation=hex(randomblob(16));
             CREATE TRIGGER follow_up_reservation AFTER INSERT ON follow_ups
             BEGIN
                 UPDATE follow_ups SET reservation=hex(randomblob(16))
                 WHERE task_id=NEW.task_id AND key=NEW.key;
             END;",
        )?;
    }
    if !has_table(&tx, "task_memory_fences")? {
        // Legacy reports saved the payload and its note in the same transaction.
        // Without a note, protect the saved decision from other pre-upgrade runs.
        tx.execute_batch(
            "CREATE TABLE task_memory_fences (
                task_id TEXT PRIMARY KEY,
                recorded_event INTEGER NOT NULL,
                source_run TEXT REFERENCES runs(id)
             );
             INSERT INTO task_memory_fences(task_id, recorded_event, source_run)
             SELECT memory.task_id, coalesce(
                 (SELECT id FROM events
                  WHERE run_id=memory.source_run AND reason='task memory updated'
                  ORDER BY id DESC LIMIT 1),
                 (SELECT max(id) FROM events), 0
             ), memory.source_run FROM task_memory AS memory;",
        )?;
    }
    tx.commit().wrap_err("initialize task state")
}

/// Keep the event fence even though the memory itself is no longer visible.
/// Only a withdrawal leaves its own run eligible to report a new decision.
fn record_memory_discard(conn: &Connection, task_id: &str, source_run: Option<&str>) -> Result<()> {
    conn.prepare_cached(
        "UPDATE task_memory_fences SET recorded_event=(SELECT coalesce(max(id), 0) FROM events), \
         source_run=?2 WHERE task_id=?1",
    )?
    .execute(params![task_id, source_run])?;
    Ok(())
}

/// A run whose success was withdrawn no longer vouches for what it left to
/// later runs. Joins the caller's save.
pub(super) fn withdraw(conn: &Connection, task_id: &str, run: &str) -> Result<()> {
    if conn.execute(
        "DELETE FROM task_memory WHERE task_id=?1 AND source_run=?2",
        params![task_id, run],
    )? != 0
    {
        record_memory_discard(conn, task_id, Some(run))?;
    }
    for sql in [
        "DELETE FROM follow_ups WHERE task_id=?1 AND source_run=?2",
        "UPDATE task_holds SET pr=NULL, head=NULL, reason=NULL, recorded_event=(SELECT max(id) FROM events)
         WHERE task_id=?1 AND source_run=?2 AND pr IS NOT NULL",
    ] {
        conn.execute(sql, params![task_id, run])?;
    }
    Ok(())
}

/// What a configuration change would discard of a task's saved state.
#[derive(Debug, Default)]
pub(crate) struct ContextLoss {
    pub memory: bool,
    pub follow_up_keys: Vec<String>,
    /// URL of the pull request the task would stop holding.
    pub held_pr: Option<String>,
}

impl ContextLoss {
    pub(crate) fn is_empty(&self) -> bool {
        !self.memory && self.follow_up_keys.is_empty() && self.held_pr.is_none()
    }
}

#[derive(Serialize)]
pub(crate) struct FollowUpReservation {
    #[serde(flatten)]
    pub(crate) check: FollowUp,
    /// An old database opened read-only has no reservation IDs until a daemon migrates it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reservation: Option<String>,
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

impl Store {
    pub(crate) fn task_memory(&self, task: &Task) -> Result<Option<TaskMemory>> {
        if !self.has_continuity {
            return Ok(None);
        }
        let row = self.conn.query_row(
            "SELECT fingerprint, source_run, updated_at, memory FROM task_memory WHERE task_id=?1",
            [&task.id], |row| Ok((row.get::<_, String>(0)?,row.get(1)?,row.get(2)?,row.get::<_, String>(3)?)),
        ).optional()?;
        let Some((fingerprint, source_run, at, data)) = row else {
            return Ok(None);
        };
        if fingerprint != task.execution_fingerprint() {
            return Ok(None);
        }
        Ok(Some(TaskMemory {
            memory: decode_json(&data, "task memory")?,
            source_run,
            updated_at: decode_time(at)?,
        }))
    }

    /// Write only if this conversation knows the current memory decision.
    /// A resume does not see the context of a new launch.
    pub(crate) fn put_memory(&mut self, task: &Task, value: &TaskMemory) -> Result<bool> {
        let tx = self.conn.savepoint()?;
        let recorded = tx
            .prepare_cached(
                "INSERT INTO task_memory_fences(task_id, recorded_event, source_run) \
                 VALUES (?1, (SELECT coalesce(max(id), 0) FROM events), ?2) \
                 ON CONFLICT(task_id) DO UPDATE SET \
                 recorded_event=excluded.recorded_event, source_run=excluded.source_run \
                 WHERE task_memory_fences.source_run=?2 OR task_memory_fences.recorded_event < \
                    (SELECT id FROM events WHERE run_id=?2 AND json_extract(data, '$.kind')='launch' \
                     ORDER BY id LIMIT 1)",
            )?
            .execute(params![task.id, value.source_run])?
            != 0;
        if recorded {
            tx.execute(
                "INSERT INTO task_memory(task_id, fingerprint, source_run, updated_at, memory) \
                 VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT(task_id) DO UPDATE SET \
                 fingerprint=excluded.fingerprint, source_run=excluded.source_run, \
                 updated_at=excluded.updated_at, memory=excluded.memory",
                params![
                    task.id,
                    task.execution_fingerprint(),
                    value.source_run,
                    encode_time(value.updated_at),
                    json_string(&value.memory, "task memory")?
                ],
            )?;
        }
        tx.commit()?;
        Ok(recorded)
    }

    pub(crate) fn clear_memory(&mut self, task_id: &str, expected: Option<&str>) -> Result<bool> {
        let tx = self.conn.savepoint()?;
        let cleared = tx.execute(
            "DELETE FROM task_memory WHERE task_id=?1 AND (?2 IS NULL OR source_run=?2)",
            params![task_id, expected],
        )? != 0;
        if cleared {
            record_memory_discard(&tx, task_id, None)?;
        } else if expected.is_some() {
            return Err(CommandError::new(
                ErrorCode::StateChanged,
                "task memory changed; review it before clearing",
            )
            .into());
        }
        tx.commit()?;
        Ok(cleared)
    }

    /// The pull request an earlier run left held for `task`, as that run
    /// reported it. Unlike memory it is not tied to the task's definition: it
    /// points at open work, which an edited prompt does not close.
    pub(crate) fn task_hold(&self, task: &Task) -> Result<Option<TaskHold>> {
        if !self.has_continuity || !has_table(&self.conn, "task_holds")? {
            return Ok(None);
        }
        let row = self
            .conn
            .prepare_cached(
                "SELECT pr, head, reason, source_run, updated_at FROM task_holds WHERE task_id=?1 AND pr IS NOT NULL",
            )?
            .query_row([&task.id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            })
            .optional()?;
        let Some((pr, head, reason, source_run, at)) = row else {
            return Ok(None);
        };
        Ok(Some(TaskHold {
            pr,
            head,
            reason,
            source_run,
            updated_at: decode_time(at)?,
        }))
    }

    /// Save `hold` as the task's held pull request, unless its source run
    /// could not know the one saved now: a resumed old run must not replace
    /// what a later run recorded.
    pub(crate) fn put_hold(&mut self, task_id: &str, hold: &TaskHold) -> Result<bool> {
        Ok(self
            .conn
            .prepare_cached(concat!(
                "INSERT INTO task_holds(task_id, source_run, updated_at, recorded_event, pr, head, reason) \
                 VALUES (?1, ?2, ?3, (SELECT coalesce(max(id), 0) FROM events), ?4, ?5, ?6) \
                 ON CONFLICT(task_id) DO UPDATE SET source_run=excluded.source_run, \
                 updated_at=excluded.updated_at, recorded_event=excluded.recorded_event, \
                 pr=excluded.pr, head=excluded.head, reason=excluded.reason WHERE ",
                knows_hold!()
            ))?
            .execute(params![
                task_id,
                hold.source_run,
                encode_time(hold.updated_at),
                hold.pr,
                hold.head,
                hold.reason
            ])?
            != 0)
    }

    /// Forget the hold on `pr` when `run`, which must know that hold, reports
    /// it resolved. Keep just the source and event fence: a run that never saw
    /// the resolution must not resurrect the old hold on a later resume.
    pub(crate) fn resolve_hold(&mut self, task_id: &str, run: &str, pr: &str) -> Result<bool> {
        Ok(self
            .conn
            .prepare_cached(concat!(
                "UPDATE task_holds SET pr=NULL, head=NULL, reason=NULL, source_run=?2, \
                 recorded_event=(SELECT max(id) FROM events), \
                 updated_at=(SELECT updated_at FROM runs WHERE id=?2) \
                 WHERE task_id=?1 AND pr=?3 AND ",
                knows_hold!()
            ))?
            .execute(params![task_id, run, pr])?
            != 0)
    }

    /// Expiry and its audit event join the caller's report or dispatch transaction.
    pub(crate) fn expire_follow_up(
        &mut self,
        task: &str,
        key: &str,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let source: Option<String> = self.conn.query_row(
            "DELETE FROM follow_ups WHERE task_id=?1 AND key=?2 AND expires_at<=?3 RETURNING source_run",
            params![task, key, encode_time(now)], |row| row.get(0)
        ).optional()?;
        if let Some(source) = source {
            self.note(
                &source,
                now,
                "follow-up expired",
                serde_json::json!({"key": key}),
            )?;
        }
        Ok(())
    }

    /// A later regular run cannot postpone a pending check indefinitely or
    /// restart its attempt counter. The first unexpired request for a key wins.
    pub(crate) fn put_follow_up(
        &mut self,
        task: &Task,
        check: &FollowUp,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        self.expire_follow_up(&task.id, &check.key, now)?;
        Ok(self.conn.execute(
            "INSERT INTO follow_ups(task_id, key, fingerprint, source_run, due_at, expires_at, attempt, reason, reference) \
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9) ON CONFLICT(task_id, key) DO NOTHING",
            params![task.id, check.key, task.execution_fingerprint(), check.source_run,
                encode_time(check.due_at), encode_time(check.expires_at), check.attempt, check.reason, check.reference],
        )? != 0)
    }

    pub(crate) fn delete_follow_up(&mut self, task: &str, key: &str) -> Result<bool> {
        Ok(self.conn.execute(
            "DELETE FROM follow_ups WHERE task_id=?1 AND key=?2",
            params![task, key],
        )? != 0)
    }

    pub(crate) fn cancel_follow_up(
        &mut self,
        task: &Task,
        key: &str,
        reservation: &str,
        now: DateTime<Utc>,
    ) -> Result<()> {
        if task.enabled
            && task.follow_up
            && self.conn.execute(
                "DELETE FROM follow_ups WHERE task_id=?1 AND key=?2 AND reservation=?3 \
                 AND expires_at>?4 AND fingerprint=?5",
                params![
                    task.id,
                    key,
                    reservation,
                    encode_time(now),
                    task.execution_fingerprint()
                ],
            )? != 0
        {
            return Ok(());
        }
        Err(CommandError::new(
            ErrorCode::StateChanged,
            format!("follow-up {key} changed or is no longer pending; review it before cancelling"),
        )
        .into())
    }

    pub(crate) fn follow_ups(&self, task: &Task) -> Result<Vec<FollowUp>> {
        self.task_pending_checks(task, read_follow_up)
    }

    pub(crate) fn follow_up_reservations(&self, task: &Task) -> Result<Vec<FollowUpReservation>> {
        self.task_pending_checks(task, |row| {
            let reservation = match row.get("reservation") {
                Ok(reservation) => reservation,
                Err(rusqlite::Error::InvalidColumnName(_)) => None,
                Err(error) => return Err(error.into()),
            };
            Ok(FollowUpReservation {
                check: read_follow_up(row)?,
                reservation,
            })
        })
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
            params![task.id, task.execution_fingerprint(), encode_time(Utc::now())],
            read,
        )
    }

    pub(crate) fn due_follow_ups(&self, now: DateTime<Utc>) -> Result<Vec<FollowUp>> {
        self.checks(
            "SELECT * FROM follow_ups WHERE due_at<=?1 ORDER BY due_at, task_id, key",
            [encode_time(now)],
            read_follow_up,
        )
    }

    fn checks<T>(
        &self,
        sql: &str,
        values: impl rusqlite::Params,
        read: impl Fn(&Row<'_>) -> Result<T>,
    ) -> Result<Vec<T>> {
        let mut stmt = self.conn.prepare_cached(sql)?;
        let mut rows = stmt.query(values)?;
        let mut checks = Vec::new();
        while let Some(row) = rows.next()? {
            checks.push(read(row)?);
        }
        Ok(checks)
    }

    /// Only context usable with `before` and newly discarded by `after`.
    /// Read the memory's presence and pending keys in one snapshot, never
    /// their contents. Started checks live with their runs, not in this table.
    /// A hold outlives edits of its task and ends only with the task itself.
    pub(crate) fn context_loss(
        &self,
        before: &Task,
        after: Option<&Task>,
        now: DateTime<Utc>,
    ) -> Result<ContextLoss> {
        let mut loss = ContextLoss::default();
        if !self.has_continuity {
            return Ok(loss);
        }
        if after.is_none() && has_table(&self.conn, "task_holds")? {
            loss.held_pr = self
                .conn
                .prepare_cached("SELECT pr FROM task_holds WHERE task_id=?1 AND pr IS NOT NULL")?
                .query_row([&before.id], |row| row.get(0))
                .optional()?;
        }
        let saved = before.execution_fingerprint();
        let (memory, follow_ups) = context_discard(after, &saved);
        let follow_ups = follow_ups && before.enabled && before.follow_up;
        if !memory && !follow_ups {
            return Ok(loss);
        }
        let mut stmt = self.conn.prepare_cached(
            "SELECT NULL AS key FROM task_memory
             WHERE ?3 AND task_id=?1 AND fingerprint=?2
             UNION ALL
             SELECT key FROM follow_ups
             WHERE ?4 AND task_id=?1 AND fingerprint=?2 AND expires_at>?5
             ORDER BY key",
        )?;
        let mut rows = stmt.query(params![
            before.id,
            saved,
            memory,
            follow_ups,
            encode_time(now)
        ])?;
        while let Some(row) = rows.next()? {
            match row.get::<_, Option<String>>(0)? {
                Some(key) => loss.follow_up_keys.push(key),
                None => loss.memory = true,
            }
        }
        Ok(loss)
    }

    /// Invalidate on reload, not just at read time: restoring an old prompt
    /// later must not bring back a cancelled timer or forgotten decision.
    pub(crate) fn reconcile_context(
        &mut self,
        tasks: &BTreeMap<String, Task>,
        invalid: &BTreeMap<String, String>,
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        let states = tx.prepare(
            "SELECT task_id, fingerprint FROM task_memory UNION SELECT task_id, fingerprint FROM follow_ups"
        )?.query_map([], |r| Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (id, saved) in states {
            if invalid.contains_key(&id) {
                continue;
            }
            let (memory, follow_ups) = context_discard(tasks.get(&id), &saved);
            if memory
                && tx.execute(
                    "DELETE FROM task_memory WHERE task_id=?1 AND fingerprint=?2",
                    params![id, saved],
                )? != 0
            {
                record_memory_discard(&tx, &id, None)?;
            }
            if follow_ups {
                tx.execute(
                    "DELETE FROM follow_ups WHERE task_id=?1 AND fingerprint=?2",
                    params![id, saved],
                )?;
            }
        }
        // A hold points at open work, not at a decision of one definition.
        let held = tx
            .prepare("SELECT task_id FROM task_holds")?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for id in held
            .iter()
            .filter(|id| !tasks.contains_key(*id) && !invalid.contains_key(*id))
        {
            tx.execute("DELETE FROM task_holds WHERE task_id=?1", [id])?;
        }
        tx.commit().wrap_err("reconcile task state")
    }

    /// A report may arrive after the task was edited or the daemon restarted.
    pub(crate) fn launched_with(&self, run: &str, fingerprint: &str) -> Result<bool> {
        Ok(self.conn.prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM events WHERE run_id=?1 AND json_extract(data,'$.kind')='launch' \
                AND json_extract(data,'$.fingerprint')=?2)"
        )?.query_row(params![run, fingerprint], |r| r.get(0))?)
    }

    pub(crate) fn run_follow_up(&self, run: &str) -> Result<Option<FollowUp>> {
        // A follow-up is always the first event. Later segments keep that identity.
        let raw: Option<String> = self.conn.prepare_cached(
            "SELECT json_extract(data,'$.follow_up') FROM events WHERE run_id=?1 ORDER BY id LIMIT 1"
        )?.query_row([run], |r| r.get(0))?;
        raw.map(|v| decode_json(&v, "follow-up origin")).transpose()
    }
}

/// Whether to discard memory and follow-ups saved for this definition.
fn context_discard(task: Option<&Task>, saved: &str) -> (bool, bool) {
    let task = task.filter(|task| task.execution_fingerprint() == saved);
    (
        task.is_none(),
        task.is_none_or(|task| !task.enabled || !task.follow_up),
    )
}
