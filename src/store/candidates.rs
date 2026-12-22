//! A report can only decide keys reveil actually offered to this run. Bind
//! fingerprints in the audit trail, not in a file the worker can overwrite.
use super::{Store, decode_json, encode_time};
use crate::model::RunRecord;
use crate::preflight::candidates::{Candidate, Decision};
use chrono::{DateTime, Utc};
use eyre::Result;
use rusqlite::{OptionalExtension, params};
use serde_json::json;
use std::collections::HashMap;

impl Store {
    pub(crate) fn forget_candidates(&self, task: &str) -> Result<()> {
        self.conn
            .prepare_cached("DELETE FROM candidate_memory WHERE task_id=?1")?
            .execute([task])?;
        Ok(())
    }

    /// Read-only check for whether at least one candidate still needs review,
    /// without modifying `candidate_memory` or appending an audit note.
    pub(crate) fn has_pending_candidates(
        &self,
        run: &RunRecord,
        scope: &str,
        items: &[Candidate],
        now: DateTime<Utc>,
    ) -> Result<bool> {
        if run.manual || run.rescheduled {
            return Ok(!items.is_empty());
        }
        let mut known = self.conn.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM candidate_memory \
             WHERE task_id=?1 AND key=?2 AND scope=?3 AND fingerprint=?4 AND expires_at>?5)",
        )?;
        let now = encode_time(now);
        for item in items {
            let reused = known.query_row(
                params![run.task_id, item.key, scope, item.fingerprint, now],
                |r| r.get::<_, bool>(0),
            )?;
            if !reused {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(crate) fn offer_candidates(
        &mut self,
        run: &RunRecord,
        scope: &str,
        mut items: Vec<Candidate>,
        now: DateTime<Utc>,
    ) -> Result<Vec<Candidate>> {
        let total = items.len();
        self.conn
            .prepare_cached(
                "DELETE FROM candidate_memory WHERE task_id=?1 AND (scope<>?2 OR expires_at<=?3)",
            )?
            .execute(params![run.task_id, scope, encode_time(now)])?;
        {
            // A changed item invalidates its old decision even if the new
            // run examines a different subset or fails before reporting.
            let mut invalidate = self.conn.prepare_cached("DELETE FROM candidate_memory WHERE task_id=?1 AND key=?2 AND (fingerprint<>?3 OR ?4)")?;
            let mut known = self.conn.prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM candidate_memory WHERE task_id=?1 AND key=?2)",
            )?;
            let mut pending = 0;
            for i in 0..total {
                let item = &items[i];
                invalidate.execute(params![
                    run.task_id,
                    item.key,
                    item.fingerprint,
                    run.manual || run.rescheduled
                ])?;
                if !known.query_row(params![run.task_id, item.key], |r| r.get::<_, bool>(0))? {
                    items.swap(pending, i);
                    pending += 1;
                }
            }
            items.truncate(pending);
        }
        self.note(
            &run.id,
            now,
            "preflight candidates selected",
            json!({
                "candidate_scope": scope, "pending_candidates": items, "reused": total - items.len()
            }),
        )?;
        Ok(items)
    }

    /// Inside the result transaction. Validate the complete optional field
    /// before writing any decision. A late resume cannot overwrite a newer look.
    pub(crate) fn decide_candidates(
        &mut self,
        run: &RunRecord,
        definition: &str,
        decisions: Vec<Decision>,
        now: DateTime<Utc>,
    ) -> Result<()> {
        if decisions.is_empty() {
            return Ok(());
        }
        if run.manual && self.manual_settings(&run.id)?.is_some() {
            return self.note(
                &run.id,
                now,
                "candidates ignored: one-off model settings",
                json!({}),
            );
        }
        let offer: Option<(String, String)> = self.conn.prepare_cached(
            "SELECT json_extract(e.data,'$.data.candidate_scope'), json_extract(e.data,'$.data.pending_candidates')
             FROM events e WHERE e.run_id=?1 AND json_extract(e.data,'$.kind')='note'
             AND json_type(e.data,'$.data.pending_candidates')='array'
             AND NOT EXISTS (SELECT 1 FROM events newer JOIN runs r ON r.id=newer.run_id
               WHERE newer.id>e.id AND r.task_id=?2 AND r.id<>?1
               AND json_extract(newer.data,'$.kind') IN ('probe_started','launch'))"
        )?.query_row(params![run.id, run.task_id], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
        let Some((scope, pending)) = offer else {
            return self.note(
                &run.id,
                now,
                "candidates ignored: no current offer",
                json!({}),
            );
        };
        let mut offered: HashMap<_, _> =
            decode_json::<Vec<Candidate>>(&pending, "pending candidates")?
                .into_iter()
                .map(|item| (item.key, item.fingerprint))
                .collect();
        let mut accepted = Vec::new();
        for item in decisions {
            let Some(fingerprint) = offered.remove(&item.key) else {
                return self.note(
                    &run.id,
                    now,
                    "candidates ignored: unknown or duplicate key",
                    json!({}),
                );
            };
            let delay = match item.delay() {
                Ok(delay) => delay,
                Err(error) => {
                    return self.note(
                        &run.id,
                        now,
                        &format!("candidates ignored: {error}"),
                        json!({}),
                    );
                }
            };
            accepted.push((item, fingerprint, now + delay));
        }
        {
            let mut put = self.conn.prepare_cached(
                "INSERT INTO candidate_memory(task_id,key,definition,scope,fingerprint,decision,expires_at,source_run)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8) ON CONFLICT(task_id,key) DO UPDATE SET
                 definition=excluded.definition, scope=excluded.scope, fingerprint=excluded.fingerprint,
                 decision=excluded.decision, expires_at=excluded.expires_at, source_run=excluded.source_run"
            )?;
            for (item, fingerprint, expiry) in &accepted {
                put.execute(params![
                    run.task_id,
                    item.key,
                    definition,
                    scope,
                    fingerprint,
                    item.decision,
                    encode_time(*expiry),
                    run.id
                ])?;
            }
        }
        self.note(
            &run.id,
            now,
            "candidate decisions recorded",
            json!({"decided":accepted.len()}),
        )
    }
}
