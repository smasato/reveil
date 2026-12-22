//! Client keys that let a manual run request be repeated safely.
use super::*;

pub(super) fn initialize(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS run_requests (
            key TEXT PRIMARY KEY,
            request TEXT NOT NULL,
            run_id TEXT NOT NULL REFERENCES runs (id)
        )",
    )
    .wrap_err("initialize run requests")
}

impl Store {
    /// The run that `key` created and the request it was created for.
    pub(crate) fn requested_run(&self, key: &str) -> Result<Option<(String, String)>> {
        self.conn
            .query_row(
                "SELECT run_id, request FROM run_requests WHERE key = ?1",
                [key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .wrap_err("read run request")
    }

    pub(crate) fn remember_request(&self, key: &str, request: &str, run_id: &str) -> Result<()> {
        self.conn
            .execute(
                "INSERT INTO run_requests (key, request, run_id) VALUES (?1, ?2, ?3)",
                params![key, request, run_id],
            )
            .wrap_err("save run request")?;
        Ok(())
    }
}
