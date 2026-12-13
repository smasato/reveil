//! Machine-readable decisions live alongside the human reason in v8 event JSON.
//! Only events written before `kind` existed are identified by their old text.

use super::{Store, encode_time, run_from_row, run_projection};
use crate::model::{RunRecord, RunStatus};
use crate::usage;
use chrono::{DateTime, Utc};
use eyre::{Context, Result};
use rusqlite::{OptionalExtension, params};
use serde::Serialize;

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum RunEvent<'a> {
    State,
    UsagePulledForward {
        window: &'a str,
        remaining: f64,
        resets_at: DateTime<Utc>,
    },
    FollowUpQueued {
        follow_up: &'a crate::model::FollowUp,
    },
    Launch {
        fingerprint: &'a str,
    },
    TaskLocked,
    MergeWait,
    HumanWait,
    PromptSubmissionIntent,
    UsageDeferred {
        due_at: DateTime<Utc>,
    },
    EarlyCovered {
        source_run: String,
    },
    Inputs {
        fingerprint: &'a str,
        base_sha: Option<&'a str>,
    },
    PreflightFailed,
    PreflightEmpty,
    PreflightUnchanged,
    SourcesUnchanged,
    AgentNoChanges,
    AgentResult,
    PrClosed,
    PrReopened,
}

#[derive(Serialize)]
pub(super) struct Snapshot<'a> {
    pub version: u8,
    pub at: DateTime<Utc>,
    pub status: RunStatus,
    pub reason: &'a str,
    pub run: &'a RunRecord,
    #[serde(flatten)]
    pub event: RunEvent<'a>,
}

pub(super) const PULLED: &str = "CASE WHEN json_type(data, '$.kind') IS NULL \
     THEN reason GLOB 'run pulled forward for usage: *' \
     ELSE json_extract(data, '$.version') = 1 AND json_extract(data, '$.kind') = 'usage_pulled_forward' END";

/// Facts of the one prior run whose decision the worker may reuse.
pub(crate) struct Baseline {
    pub id: String,
    pub base_sha: Option<String>,
    pub summary: Option<String>,
    pub reused: bool,
}

impl Store {
    /// Compare the latest attempt, not the latest *matching* attempt. A failed
    /// run or a new task definition must not reveal an older cached decision.
    /// Key-only tasks keep their original last-keyed-run semantics.
    pub(crate) fn baseline(
        &self,
        run: &RunRecord,
        fingerprint: &str,
        sources: bool,
    ) -> Result<Option<Baseline>> {
        if run.manual || run.rescheduled {
            return Ok(None);
        }
        self.conn.query_row(
            "SELECT r.id, json_extract(e.data, '$.base_sha'), r.summary, \
                EXISTS (SELECT 1 FROM events WHERE run_id = r.id \
                     AND json_extract(data, '$.version') = 1 \
                     AND json_extract(data, '$.kind') = 'preflight_unchanged') \
             FROM (SELECT id, status, preflight_key, summary FROM runs \
                WHERE task_id = ?1 AND id != ?2 AND \
                    CASE WHEN ?3 THEN first_started_at IS NOT NULL ELSE preflight_key IS NOT NULL END \
                ORDER BY created_at DESC, rowid DESC LIMIT 1) r \
             JOIN events e ON e.run_id = r.id \
             WHERE (r.status = 'no_changes' OR (?3 AND ?4 IS NULL AND r.status = 'success')) \
                 AND r.preflight_key IS ?4 AND json_extract(e.data, '$.version') = 1 \
                 AND json_extract(e.data, '$.kind') = 'inputs' \
                AND json_extract(e.data, '$.fingerprint') = ?5 \
                AND (json_extract(e.data, '$.base_sha') IS NOT NULL) = ?3",
            params![run.task_id, run.id, sources, run.preflight_key, fingerprint],
            |row| Ok(Baseline {
                id: row.get(0)?, base_sha: row.get(1)?, summary: row.get(2)?, reused: row.get(3)?,
            }),
        ).optional().wrap_err("read previous task inputs")
    }

    /// Only a verified observation of this report counts. A fresh report
    /// starts a new wait, even when it links the same pull request.
    pub(crate) fn pr_closed_unmerged(&self, run: &RunRecord) -> Result<bool> {
        self.conn
            .prepare_cached(
                "SELECT json_extract(data, '$.kind') = 'pr_closed' FROM events \
                 WHERE run_id = ?1 AND json_extract(data, '$.version') = 1 \
                   AND json_extract(data, '$.kind') IN ('pr_closed', 'pr_reopened', 'agent_result', 'merge_wait', 'human_wait') \
                   AND json_extract(data, '$.run.report_stamp') = ?2 \
                 ORDER BY id DESC LIMIT 1",
            )?
            .query_row(params![run.id, run.report_stamp], |row| row.get(0))
            .optional()
            .map(Option::unwrap_or_default)
            .wrap_err("read last verified PR state")
    }

    pub(crate) fn was_pulled(&self, id: &str) -> Result<bool> {
        self.conn
            .query_row(
                &format!("SELECT EXISTS (SELECT 1 FROM events WHERE run_id = ?1 AND {PULLED})"),
                [id],
                |row| row.get(0),
            )
            .wrap_err("check early run")
    }

    /// Prompt submission is a durable fence, even if a later resume cleared
    /// the segment's `prompt_submitted` flag.
    pub(crate) fn last_submitted_pull(
        &self,
        task_id: &str,
        since: DateTime<Utc>,
    ) -> Result<Option<RunRecord>> {
        self.conn
            .query_row(
                &format!(
                    "SELECT {} FROM runs WHERE task_id = ?1 AND created_at >= ?2 \
                AND EXISTS (SELECT 1 FROM events WHERE run_id = runs.id AND {PULLED}) \
                AND EXISTS (SELECT 1 FROM events WHERE run_id = runs.id AND \
                    CASE WHEN json_type(data, '$.kind') IS NULL \
                        THEN reason = 'prompt submission intent committed' \
                        ELSE json_extract(data, '$.version') = 1 \
                            AND json_extract(data, '$.kind') = 'prompt_submission_intent' END) \
                ORDER BY created_at DESC, rowid DESC LIMIT 1",
                    run_projection()
                ),
                params![task_id, encode_time(since)],
                run_from_row,
            )
            .optional()
            .wrap_err("read last submitted early run")
    }

    pub(crate) fn pull_marks(
        &self,
        since: DateTime<Utc>,
    ) -> Result<Vec<(String, String, DateTime<Utc>)>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT r.task_id, e.reason, json_extract(e.data, '$.kind'), \
                json_extract(e.data, '$.window'), json_extract(e.data, '$.resets_at') \
              FROM events e JOIN runs r ON r.id = e.run_id WHERE e.at >= ?1 AND {PULLED} ORDER BY e.id"
        ))?;
        let mut rows = stmt.query([encode_time(since)])?;
        let mut marks = Vec::new();
        while let Some(row) = rows.next()? {
            let (window, resets_at) = if row.get_ref(2)?.as_str_or_null()?.is_none() {
                let Some(mark) = usage::parse_pull_reason(row.get_ref(1)?.as_str()?) else {
                    continue;
                };
                mark
            } else {
                (
                    row.get(3)?,
                    row.get_ref(4)?
                        .as_str()?
                        .parse()
                        .wrap_err("invalid usage reset in event")?,
                )
            };
            marks.push((row.get(0)?, window, resets_at));
        }
        Ok(marks)
    }
}
