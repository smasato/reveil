//! Mutable task context, separate from the append-only history of each run.

use super::{Store, decode_json, decode_time, encode_time, json_string};
use crate::model::{CommandError, ErrorCode, FollowUp, Task, TaskMemory};
use chrono::{DateTime, Utc};
use eyre::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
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

pub(super) fn initialize(conn: &Connection) -> Result<()> {
    if available(conn)? {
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
        CREATE INDEX IF NOT EXISTS idx_follow_ups_due ON follow_ups(due_at, task_id, key);",
    )?;
    tx.commit().wrap_err("initialize task state")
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

    pub(crate) fn put_memory(&mut self, task: &Task, value: &TaskMemory) -> Result<()> {
        self.conn.execute(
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
        Ok(())
    }

    pub(crate) fn clear_memory(&mut self, task_id: &str, expected: Option<&str>) -> Result<bool> {
        let cleared = self.conn.execute(
            "DELETE FROM task_memory WHERE task_id=?1 AND (?2 IS NULL OR source_run=?2)",
            params![task_id, expected],
        )? != 0;
        if !cleared && expected.is_some() {
            return Err(CommandError::new(
                ErrorCode::StateChanged,
                "task memory changed; review it before clearing",
            )
            .into());
        }
        Ok(cleared)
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

    pub(crate) fn follow_ups(&self, task: &Task) -> Result<Vec<FollowUp>> {
        if !self.has_continuity || !task.enabled || !task.follow_up {
            return Ok(Vec::new());
        }
        self.checks("SELECT * FROM follow_ups WHERE task_id=?1 AND fingerprint=?2 AND expires_at>?3 ORDER BY due_at, key",
            params![task.id, task.execution_fingerprint(), encode_time(Utc::now())])
    }

    pub(crate) fn due_follow_ups(&self, now: DateTime<Utc>) -> Result<Vec<FollowUp>> {
        self.checks(
            "SELECT * FROM follow_ups WHERE due_at<=?1 ORDER BY due_at, task_id, key",
            [encode_time(now)],
        )
    }

    fn checks(&self, sql: &str, values: impl rusqlite::Params) -> Result<Vec<FollowUp>> {
        let mut stmt = self.conn.prepare_cached(sql)?;
        let mut rows = stmt.query(values)?;
        let mut checks = Vec::new();
        while let Some(row) = rows.next()? {
            checks.push(FollowUp {
                task_id: row.get("task_id")?,
                key: row.get("key")?,
                source_run: row.get("source_run")?,
                due_at: decode_time(row.get("due_at")?)?,
                expires_at: decode_time(row.get("expires_at")?)?,
                attempt: row.get("attempt")?,
                reason: row.get("reason")?,
                reference: row.get("reference")?,
            });
        }
        Ok(checks)
    }

    /// Only context usable with `before` and newly discarded by `after`.
    /// Read the memory's presence and pending keys in one snapshot, never
    /// their contents. Started checks live with their runs, not in this table.
    pub(crate) fn context_loss(
        &self,
        before: &Task,
        after: Option<&Task>,
        now: DateTime<Utc>,
    ) -> Result<(bool, Vec<String>)> {
        if !self.has_continuity {
            return Ok((false, Vec::new()));
        }
        let saved = before.execution_fingerprint();
        let (memory, follow_ups) = context_discard(after, &saved);
        let follow_ups = follow_ups && before.enabled && before.follow_up;
        if !memory && !follow_ups {
            return Ok((false, Vec::new()));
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
        let (mut memory, mut keys) = (false, Vec::new());
        while let Some(row) = rows.next()? {
            match row.get::<_, Option<String>>(0)? {
                Some(key) => keys.push(key),
                None => memory = true,
            }
        }
        Ok((memory, keys))
    }

    /// Invalidate on reload, not just at read time: restoring an old prompt
    /// later must not bring back a cancelled timer or forgotten decision.
    pub(crate) fn reconcile_context(&mut self, tasks: &BTreeMap<String, Task>) -> Result<()> {
        let tx = self.conn.transaction()?;
        let states = tx.prepare(
            "SELECT task_id, fingerprint FROM task_memory UNION SELECT task_id, fingerprint FROM follow_ups"
        )?.query_map([], |r| Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (id, saved) in states {
            let (memory, follow_ups) = context_discard(tasks.get(&id), &saved);
            if memory {
                tx.execute(
                    "DELETE FROM task_memory WHERE task_id=?1 AND fingerprint=?2",
                    params![id, saved],
                )?;
            }
            if follow_ups {
                tx.execute(
                    "DELETE FROM follow_ups WHERE task_id=?1 AND fingerprint=?2",
                    params![id, saved],
                )?;
            }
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
