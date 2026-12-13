//! Startup failures and operator acknowledgements survive a daemon restart.
use super::{
    Connection, DateTime, Result, RunRecord, Store, Utc, decode_time, encode_time, eyre, params,
};
use std::path::Path;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Scope {
    Global,
    Repo,
    Task,
}

impl Scope {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Repo => "repo",
            Self::Task => "task",
        }
    }

    pub(crate) fn key(self, run: &RunRecord) -> Result<&str> {
        match self {
            Self::Global => Ok(""),
            Self::Repo => run
                .repo
                .to_str()
                .ok_or_else(|| eyre!("invalid repository path")),
            Self::Task => Ok(&run.task_id),
        }
    }
}

// Typed error context attaches the failure domain at the operation, not by
// guessing from a subprocess's message or the locale in which it was run.
impl std::fmt::Display for Scope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} startup failed", self.name())
    }
}

pub(crate) struct Suspension {
    pub(crate) scope: Scope,
    pub(crate) key: String,
    pub(crate) failures: u32,
    pub(crate) reason: String,
    pub(crate) since: DateTime<Utc>,
}

impl Suspension {
    pub(crate) fn affects(&self, id: &str, repo: &Path) -> bool {
        match self.scope {
            Scope::Global => true,
            Scope::Repo => repo == Path::new(&self.key),
            Scope::Task => id == self.key,
        }
    }
}

pub(super) fn initialize(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS dispatch_failures (
            scope TEXT NOT NULL CHECK(scope IN ('task','repo','global')),
            key TEXT NOT NULL,
            failures INTEGER NOT NULL,
            reason TEXT,
            since INTEGER,
            PRIMARY KEY(scope, key)
        );",
    )?;
    Ok(())
}

impl Store {
    pub(crate) fn suspensions(&self) -> Result<Vec<Suspension>> {
        let mut stmt = self.conn.prepare(
            "SELECT scope, key, failures, reason, since FROM dispatch_failures
             WHERE since IS NOT NULL ORDER BY since, scope, key",
        )?;
        let mut rows = stmt.query([])?;
        let mut stops = Vec::new();
        while let Some(row) = rows.next()? {
            let scope = match row.get_ref(0)?.as_str()? {
                "global" => Scope::Global,
                "repo" => Scope::Repo,
                "task" => Scope::Task,
                other => return Err(eyre!("invalid dispatch scope {other}")),
            };
            stops.push(Suspension {
                scope,
                key: row.get(1)?,
                failures: row.get(2)?,
                reason: row.get(3)?,
                since: decode_time(row.get(4)?)?,
            });
        }
        Ok(stops)
    }

    /// Only the transition across the threshold cancels queued work or alerts.
    pub(crate) fn startup_failure(
        &self,
        scope: Scope,
        run: &RunRecord,
        limit: u32,
        summary: &str,
    ) -> Result<Option<Suspension>> {
        let key = scope.key(run)?;
        let failures: u32 = self.conn.query_row(
            "INSERT INTO dispatch_failures(scope,key,failures) VALUES (?1,?2,1)
             ON CONFLICT(scope,key) DO UPDATE SET failures=failures+1 RETURNING failures",
            params![scope.name(), key],
            |row| row.get(0),
        )?;
        if failures < limit {
            return Ok(None);
        }
        let reason = format!(
            "{failures} consecutive runs failed to start; last {}: {summary}",
            run.task_id
        );
        let since = Utc::now();
        self.conn.execute(
            "UPDATE dispatch_failures SET since=?3,reason=?4 WHERE scope=?1 AND key=?2",
            params![scope.name(), key, encode_time(since), reason],
        )?;
        Ok(Some(Suspension {
            scope,
            key: key.into(),
            failures,
            reason,
            since,
        }))
    }

    /// An unrelated successful run proves nothing about another repo or task.
    /// A success already in flight never clears an operator-visible suspension.
    pub(crate) fn startup_succeeded(&self, run: &RunRecord) -> Result<()> {
        self.conn.execute(
            "DELETE FROM dispatch_failures WHERE since IS NULL AND
             (scope='global' OR (scope='repo' AND key=?1) OR (scope='task' AND key=?2))",
            params![Scope::Repo.key(run)?, run.task_id],
        )?;
        Ok(())
    }

    pub(crate) fn resume_dispatch(&self, scope: Scope, key: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM dispatch_failures WHERE scope=?1 AND key=?2",
            params![scope.name(), key],
        )?;
        Ok(())
    }
}
