use super::*;

impl Store {
    /// A resumed run can incur charges long after it was created. Only rule
    /// out conversations that ended before the window; the transcript gives
    /// the exact request times. Keep missing session identities as unknowns.
    pub(crate) fn budget_sessions(
        &self,
        task: &str,
        since: DateTime<Utc>,
    ) -> Result<Vec<Option<PathBuf>>> {
        let mut query = self.conn.prepare_cached(&format!(
            "SELECT native_session FROM runs WHERE task_id = ?1 AND {AGENT_STARTED} \
             AND (updated_at >= ?2 OR status IN ('starting', 'working'))"
        ))?;
        let mut rows = query.query(params![task, encode_time(since)])?;
        let mut paths = Vec::new();
        while let Some(row) = rows.next()? {
            let session = row
                .get::<_, Option<String>>(0)?
                .map(|raw| decode_json::<NativeSession>(&raw, "native_session"))
                .transpose()?;
            paths.push(
                session
                    .filter(|s| s.agent == "omp" && s.kind == "path")
                    .map(|s| PathBuf::from(s.value)),
            );
        }
        Ok(paths)
    }

    /// One durable marker per task and limit, not one row per day.
    pub(crate) fn mark_budget_alert(
        &mut self,
        task: &str,
        period: &str,
        start: chrono::NaiveDate,
    ) -> Result<()> {
        let tx = self.conn.savepoint()?;
        let changed = tx.execute(
            "INSERT INTO budget_alerts (task_id, period, start) VALUES (?1, ?2, ?3) \
             ON CONFLICT(task_id, period) DO UPDATE SET start = excluded.start \
             WHERE budget_alerts.start <> excluded.start",
            params![task, period, start.to_string()],
        )?;
        if changed != 0 {
            super::outbox::enqueue(
                &tx,
                &super::outbox::Notice::Budget {
                    task: task.to_owned(),
                    period: period.to_owned(),
                    start,
                },
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}
