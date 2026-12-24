//! Work items outside reveil that a run has claimed, such as an issue.
//!
//! Unlike a named lock, a claim outlives the execution slot of its run: what
//! the run changed elsewhere is still there. It ends when the run succeeds or
//! gives it back, or when a later run takes it over.
use super::*;
use crate::model::Claim;

/// A run that can no longer act on what it claimed.
const OVER: &str = "(runs.awaiting_stop = 0 AND runs.status NOT IN ('starting', 'working') \
     AND (runs.released = 1 OR runs.blocked = 0))";

pub(super) fn initialize(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS claims (
            key TEXT PRIMARY KEY,
            run_id TEXT NOT NULL REFERENCES runs (id),
            note TEXT,
            claimed_at INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_claims_run ON claims (run_id);",
    )
    .wrap_err("initialize claims")
}

impl Store {
    pub(crate) fn claims(&self) -> Result<Vec<Claim>> {
        self.select_claims("1 = 1", [])
    }

    pub(crate) fn claim(&self, key: &str) -> Result<Option<Claim>> {
        Ok(self.select_claims("claims.key = ?1", [key])?.pop())
    }

    pub(crate) fn has_claims(&self, run_id: &str) -> Result<bool> {
        self.conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM claims WHERE run_id = ?1)",
                [run_id],
                |row| row.get(0),
            )
            .wrap_err("read claims of a run")
    }

    fn select_claims(&self, filter: &str, params: impl rusqlite::Params) -> Result<Vec<Claim>> {
        self.conn
            .prepare_cached(&format!(
                "SELECT claims.key, claims.run_id, runs.task_id, claims.note, \
                 claims.claimed_at, {OVER} FROM claims JOIN runs ON runs.id = claims.run_id \
                 WHERE {filter} ORDER BY claims.key"
            ))
            .wrap_err("prepare claims query")?
            .query_map(params, |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get::<_, i64>(4)?,
                    row.get(5)?,
                ))
            })?
            .map(|row| {
                let (key, run_id, task_id, note, claimed_at, abandoned) = row?;
                Ok(Claim {
                    key,
                    run_id,
                    task_id,
                    note,
                    claimed_at: decode_time(claimed_at)?,
                    abandoned,
                })
            })
            .collect()
    }

    /// Give `key` to `run_id`, replacing any previous holder.
    pub(crate) fn put_claim(
        &self,
        key: &str,
        run_id: &str,
        note: Option<&str>,
        at: DateTime<Utc>,
    ) -> Result<()> {
        self.conn
            .execute(
                "INSERT OR REPLACE INTO claims (key, run_id, note, claimed_at) \
                 VALUES (?1, ?2, ?3, ?4)",
                params![key, run_id, note, encode_time(at)],
            )
            .wrap_err("write claim")?;
        Ok(())
    }

    pub(crate) fn delete_claim(&self, key: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM claims WHERE key = ?1", [key])
            .wrap_err("delete claim")?;
        Ok(())
    }

    /// A successful run has left its items in their final state.
    pub(crate) fn settle_claims(&self, run_id: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM claims WHERE run_id = ?1", [run_id])
            .wrap_err("settle claims")?;
        Ok(())
    }
}
