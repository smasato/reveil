//! Machine-readable decisions live alongside the human reason in v8 event JSON.
//! Only events written before `kind` existed are identified by their old text.

use super::{Store, encode_time, json_string, run_from_row};
use crate::model::{ManualGuard, ModelSettings, RunRecord, RunStatus, RunTrigger};
use crate::usage;
use chrono::{DateTime, Utc};
use eyre::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use serde_json::Value;

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum RunEvent<'a> {
    State,
    LoopQueued,
    PollQueued,
    ManualQueued {
        guard: &'a ManualGuard,
        #[serde(skip_serializing_if = "Option::is_none")]
        settings: Option<&'a ModelSettings>,
    },
    MissedInterval {
        last_due: DateTime<Utc>,
    },
    StartDeadlineExceeded,
    UsagePulledForward {
        window: &'a str,
        remaining: f64,
        resets_at: DateTime<Utc>,
    },
    FollowUpQueued {
        follow_up: &'a crate::model::FollowUp,
    },
    ProbeStarted,
    ProbePassed {
        probe_micros: i64,
    },
    Launch {
        fingerprint: &'a str,
    },
    WorktreePrepared {
        base_sha: &'a str,
    },
    AgentLaunchRequested {
        settings: &'a ModelSettings,
    },
    TaskLocked,
    BudgetExceeded,
    MergeWait,
    HumanWait,
    OmpReady,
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
    PreflightInconclusive,
    PreflightEmpty,
    PreflightUnchanged,
    SourcesUnchanged,
    AgentNoChanges,
    AgentResult,
    PrClosed,
    PrReopened,
}

#[derive(Serialize)]
struct Snapshot<'a> {
    version: u8,
    at: DateTime<Utc>,
    status: RunStatus,
    reason: &'a str,
    run: &'a RunRecord,
    #[serde(flatten)]
    event: RunEvent<'a>,
}

/// A change in what we're waiting for does not change the report or the
/// run's revision. Its audit time is the observation time, not updated_at.
pub(super) fn append_snapshot(
    conn: &Connection,
    run: &RunRecord,
    at: DateTime<Utc>,
    reason: &str,
    event: RunEvent<'_>,
) -> Result<()> {
    let data = json_string(
        &Snapshot {
            version: 1,
            at,
            status: run.status,
            reason,
            run,
            event,
        },
        "event",
    )?;
    append(conn, &run.id, at, reason, &data)
}

pub(super) fn append_note(
    conn: &Connection,
    run_id: &str,
    at: DateTime<Utc>,
    reason: &str,
    data: Value,
) -> Result<()> {
    let event = json_string(
        &serde_json::json!({"version": 1, "kind": "note", "at": at, "reason": reason, "data": data}),
        "event",
    )?;
    append(conn, run_id, at, reason, &event)
}

fn append(conn: &Connection, id: &str, at: DateTime<Utc>, reason: &str, data: &str) -> Result<()> {
    conn.prepare_cached("INSERT INTO events (run_id, at, reason, data) VALUES (?1, ?2, ?3, ?4)")?
        .execute(params![id, encode_time(at), reason, data])
        .wrap_err("insert run event")?;
    Ok(())
}

#[derive(Default)]
pub(super) enum PrWait {
    #[default]
    Merge,
    Review,
    Closed,
}

pub(super) const PULLED_KIND: &str = "usage_pulled_forward";
pub(super) const FOLLOW_UP_KIND: &str = "follow_up_queued";
pub(super) const LOOP_KIND: &str = "loop_queued";
pub(super) const POLL_KIND: &str = "poll_queued";

impl RunEvent<'_> {
    pub(super) fn trigger_from_kind(kind: Option<&str>) -> Option<RunTrigger> {
        match kind {
            Some(PULLED_KIND) => Some(RunTrigger::PulledForward),
            Some(FOLLOW_UP_KIND) => Some(RunTrigger::FollowUp),
            Some(LOOP_KIND) => Some(RunTrigger::Loop),
            Some(POLL_KIND) => Some(RunTrigger::Poll),
            _ => None,
        }
    }

    /// Like [`KIND`], only snapshots without a `kind` can use the old reason.
    pub(crate) fn trigger_from_snapshot(event: &Value) -> Option<RunTrigger> {
        match event.get("kind") {
            Some(kind) if event["version"] == 1 => Self::trigger_from_kind(kind.as_str()),
            None if event["reason"]
                .as_str()
                .is_some_and(|reason| reason.starts_with("run pulled forward for usage: ")) =>
            {
                Some(RunTrigger::PulledForward)
            }
            _ => None,
        }
    }
}

/// Every `kind` an event carries: the [`RunEvent`] variants, and `note` for
/// what [`Store::note`] appends.
pub(super) const KINDS: [&str; 32] = [
    "state",
    "manual_queued",
    "missed_interval",
    "start_deadline_exceeded",
    PULLED_KIND,
    FOLLOW_UP_KIND,
    LOOP_KIND,
    POLL_KIND,
    "probe_started",
    "probe_passed",
    "launch",
    "worktree_prepared",
    "agent_launch_requested",
    "task_locked",
    "budget_exceeded",
    "merge_wait",
    "human_wait",
    "omp_ready",
    "prompt_submission_intent",
    "usage_deferred",
    "early_covered",
    "inputs",
    "preflight_failed",
    "preflight_inconclusive",
    "preflight_empty",
    "preflight_unchanged",
    "sources_unchanged",
    "agent_no_changes",
    "agent_result",
    "pr_closed",
    "pr_reopened",
    "note",
];

/// The `kind` of an `events` row. Early lock skips used a generic `state`
/// snapshot. Older events had no kind at all, only the recorded reason.
pub(super) const KIND: &str = "CASE \
     WHEN (json_type(data, '$.kind') IS NULL OR \
         (json_extract(data, '$.version') = 1 AND json_extract(data, '$.kind') = 'state')) \
         AND reason IN ('same-task overlap skipped', \
                        'queued occurrence skipped after native resume acquired task lock') \
         THEN 'task_locked' \
     WHEN json_type(data, '$.kind') IS NULL THEN CASE \
     WHEN reason GLOB 'run pulled forward for usage: *' THEN 'usage_pulled_forward' \
     WHEN reason = 'prompt submission intent committed' THEN 'prompt_submission_intent' \
     WHEN reason = 'occurrence deferred for usage' THEN 'usage_deferred' \
     WHEN reason = 'occurrence covered by an early run' THEN 'early_covered' \
     WHEN reason = 'preflight failed; occurrence skipped' THEN 'preflight_failed' \
     WHEN reason = 'preflight reported nothing to do; omp not started' THEN 'preflight_empty' \
     WHEN reason = 'preflight key unchanged since the last no_changes run; omp not started' \
         THEN 'preflight_unchanged' \
     WHEN reason = 'business result and native session committed before tab cleanup' \
         THEN CASE json_extract(data, '$.status') WHEN 'no_changes' THEN 'agent_no_changes' \
             ELSE 'agent_result' END \
     END \
     WHEN json_type(data, '$.kind') = 'text' AND json_extract(data, '$.version') = 1 \
         THEN json_extract(data, '$.kind') END";

/// Facts of the one prior run whose decision the worker may reuse.
pub(crate) struct Baseline {
    pub id: String,
    pub base_sha: Option<String>,
    pub summary: Option<String>,
    pub reused: bool,
}

impl Store {
    /// Replaying a report cannot replace a stop or enqueue a second child.
    pub(crate) fn loop_decided(&self, id: &str) -> Result<bool> {
        Ok(self.conn.prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM events WHERE run_id=?1 \
             AND json_extract(data, '$.kind')='note' AND (json_type(data, '$.data.loop_next')='text' \
             OR json_type(data, '$.data.loop_stop')='text'))"
        )?.query_row([id], |row| row.get(0))?)
    }

    /// Only the original queue event owns the reviewed guard. Waiting for a
    /// resource may append later snapshots to this run.
    pub(crate) fn manual_guard(&self, id: &str) -> Result<Option<ManualGuard>> {
        let raw: Option<String> = self.conn.prepare_cached(
            "SELECT json_extract(data, '$.guard') FROM events WHERE run_id=?1 ORDER BY id LIMIT 1"
        )?.query_row([id], |row| row.get(0))?;
        raw.as_deref()
            .map(|json| super::decode_json(json, "manual run guard"))
            .transpose()
    }

    /// The queue's requested launch values, if it did not use task defaults.
    pub(crate) fn manual_settings(&self, id: &str) -> Result<Option<ModelSettings>> {
        let raw: Option<String> = self.conn.prepare_cached(
            "SELECT json_extract(data, '$.settings') FROM events WHERE run_id=?1 ORDER BY id LIMIT 1"
        )?.query_row([id], |row| row.get(0))?;
        raw.as_deref()
            .map(|json| super::decode_json(json, "manual run model settings"))
            .transpose()
    }

    /// Compare the latest attempt, not the latest *matching* attempt. A failed
    /// run or a new task definition must not reveal an older cached decision.
    /// Key-only tasks keep their original last-keyed-run semantics.
    /// A one-off model's result cannot stand in for the configured model.
    pub(crate) fn baseline(
        &self,
        run: &RunRecord,
        fingerprint: &str,
        sources: bool,
    ) -> Result<Option<Baseline>> {
        self.baseline_for(run, run.preflight_key.as_deref(), fingerprint, sources)
    }

    /// Read-only baseline lookup using an explicit `key` without mutating `run`.
    pub(crate) fn baseline_for(
        &self,
        run: &RunRecord,
        key: Option<&str>,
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
             FROM (SELECT id, status, preflight_key, summary, manual FROM runs \
                WHERE task_id = ?1 AND id != ?2 AND \
                    CASE WHEN ?3 THEN first_started_at IS NOT NULL ELSE preflight_key IS NOT NULL END \
                ORDER BY created_at DESC, rowid DESC LIMIT 1) r \
             JOIN events e ON e.run_id = r.id \
             WHERE (r.status = 'no_changes' OR (?3 AND ?4 IS NULL AND r.status = 'success')) \
                 AND r.preflight_key IS ?4 AND json_extract(e.data, '$.version') = 1 \
                 AND (NOT r.manual OR (SELECT json_type(data, '$.settings') FROM events \
                                       WHERE run_id = r.id ORDER BY id LIMIT 1) IS NULL) \
                 AND json_extract(e.data, '$.kind') = 'inputs' \
                AND json_extract(e.data, '$.fingerprint') = ?5 \
                AND (json_extract(e.data, '$.base_sha') IS NOT NULL) = ?3",
            params![run.task_id, run.id, sources, key, fingerprint],
            |row| Ok(Baseline {
                id: row.get(0)?, base_sha: row.get(1)?, summary: row.get(2)?, reused: row.get(3)?,
            }),
        ).optional().wrap_err("read previous task inputs")
    }

    /// Only a verified observation of this report counts. A fresh report
    /// starts a new wait, even when it links the same pull request.
    pub(crate) fn pr_closed_unmerged(&self, run: &RunRecord) -> Result<bool> {
        Ok(matches!(self.pr_wait(run)?, PrWait::Closed))
    }

    pub(super) fn pr_wait(&self, run: &RunRecord) -> Result<PrWait> {
        self.conn
            .prepare_cached(
                "SELECT json_extract(data, '$.kind') FROM events \
                 WHERE run_id = ?1 AND json_extract(data, '$.version') = 1 \
                   AND json_extract(data, '$.kind') IN ('pr_closed', 'pr_reopened', 'agent_result', 'merge_wait', 'human_wait') \
                   AND json_extract(data, '$.run.report_stamp') = ?2 \
                 ORDER BY id DESC LIMIT 1",
            )?
            .query_row(params![run.id, run.report_stamp], |row| {
                Ok(match row.get_ref(0)?.as_str()? {
                    "pr_closed" => PrWait::Closed,
                    "human_wait" => PrWait::Review,
                    _ => PrWait::Merge,
                })
            })
            .optional()
            .map(Option::unwrap_or_default)
            .wrap_err("read last verified PR state")
    }

    pub(crate) fn was_pulled(&self, id: &str) -> Result<bool> {
        self.conn
            .query_row(
                &format!(
                    "SELECT EXISTS (SELECT 1 FROM events \
                     WHERE run_id = ?1 AND {KIND} = '{PULLED_KIND}')"
                ),
                [id],
                |row| row.get(0),
            )
            .wrap_err("check early run")
    }

    /// Read the original decision, not a later snapshot or a new usage report.
    /// A malformed pull must never be retried as an ordinary occurrence.
    pub(crate) fn pull_origin(&self, id: &str) -> Result<Option<usage::Surplus>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT reason, json_extract(data, '$.kind'), json_extract(data, '$.window'), \
                    data -> '$.remaining', json_extract(data, '$.resets_at') \
             FROM events WHERE run_id = ?1 AND {KIND} = '{PULLED_KIND}' ORDER BY id LIMIT 1"
        ))?;
        let mut rows = stmt.query([id])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let surplus = if row.get_ref(1)?.as_str_or_null()?.is_none() {
            usage::parse_pull_surplus(row.get_ref(0)?.as_str()?)
                .ok_or_else(|| eyre::eyre!("invalid legacy usage pull for run {id}"))?
        } else {
            usage::Surplus {
                key: row.get(2).wrap_err("invalid usage window in pull event")?,
                remaining: row
                    .get_ref(3)?
                    .as_str()?
                    .parse()
                    .wrap_err("invalid remaining percentage in pull event")?,
                resets_at: row
                    .get_ref(4)?
                    .as_str()?
                    .parse()
                    .wrap_err("invalid usage reset in pull event")?,
            }
        };
        eyre::ensure!(
            !surplus.key.is_empty() && (0.0..=100.0).contains(&surplus.remaining),
            "invalid usage pull for run {id}"
        );
        Ok(Some(surplus))
    }

    // `show` returns the entire event JSON. Keep this scheduling cursor
    // private, keyed by run, in a namespace no task ID can occupy.
    pub(crate) fn set_pull_target(&mut self, id: &str, due: DateTime<Utc>) -> Result<()> {
        self.set_cursor(&format!("pull/{id}"), due)
    }

    pub(crate) fn pull_target(&self, id: &str) -> Result<Option<DateTime<Utc>>> {
        self.cursor(&format!("pull/{id}"))
    }

    /// Prompt submission is a durable fence, even if a later resume cleared
    /// the segment's `prompt_submitted` flag.
    /// When withdrawn work passes to another early run, only the new
    /// owner's own submission can cover its occurrence.
    pub(crate) fn last_submitted_pull(
        &self,
        task_id: &str,
        since: DateTime<Utc>,
    ) -> Result<Option<RunRecord>> {
        self.conn
            .query_row(
                &format!(
                    "SELECT {} FROM runs WHERE task_id = ?1 AND created_at >= ?2 \
                AND EXISTS (SELECT 1 FROM events WHERE run_id = runs.id AND {KIND} = '{PULLED_KIND}') \
                AND EXISTS (SELECT 1 FROM events WHERE run_id = runs.id AND \
                    CASE WHEN json_type(data, '$.kind') IS NULL \
                        THEN reason = 'prompt submission intent committed' \
                        ELSE json_extract(data, '$.version') = 1 \
                            AND json_extract(data, '$.kind') = 'prompt_submission_intent' END) \
                AND NOT EXISTS (SELECT 1 FROM events WHERE run_id = runs.id \
                    AND json_extract(data, '$.kind') = 'note' \
                    AND EXISTS (SELECT 1 FROM cursors WHERE task_id = \
                        'pull/' || json_extract(events.data, '$.data.replaced_by'))) \
                ORDER BY created_at DESC, rowid DESC LIMIT 1",
                    self.run_projection()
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
              FROM events e JOIN runs r ON r.id = e.run_id \
              WHERE e.at >= ?1 AND {KIND} = '{PULLED_KIND}' ORDER BY e.id"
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pull_origin_round_trip() {
        use crate::store::timeline::testing::run;

        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("state.sqlite3")).unwrap();
        let at = DateTime::UNIX_EPOCH;
        let resets_at = "2026-11-27T04:00:00.394123456Z".parse().unwrap();
        let reason = "run pulled forward for usage: old/7d has 58% left and resets at 2026-11-27 04:00:00.394123456 UTC";
        let modern = run("new", "job", at, RunStatus::Queued);
        store.save(&modern, reason).unwrap();
        assert_eq!(store.pull_origin("new").unwrap(), None);
        store
            .save_event(
                &modern,
                reason,
                RunEvent::UsagePulledForward {
                    window: "provider/5h",
                    remaining: 67.8125,
                    resets_at,
                },
            )
            .unwrap();
        store.save(&modern, "later snapshot").unwrap();
        assert_eq!(
            store.pull_origin("new").unwrap(),
            Some(usage::Surplus {
                key: "provider/5h".into(),
                remaining: 67.8125,
                resets_at,
            })
        );
        assert_eq!(store.pull_target("new").unwrap(), None);
        store
            .conn
            .execute(
                "UPDATE events SET data = json_remove(data, '$.remaining') \
             WHERE run_id='new' AND json_extract(data,'$.kind')='usage_pulled_forward'",
                [],
            )
            .unwrap();
        assert!(store.pull_origin("new").is_err());
        assert!(store.was_pulled("new").unwrap());

        for (id, text) in [
            ("legacy", reason.to_owned()),
            ("bad", reason.replace("58%", "?")),
        ] {
            store
                .save(&run(id, "old", at, RunStatus::Queued), &text)
                .unwrap();
            store.conn.execute(
                "UPDATE events SET data = json_remove(data, '$.kind', '$.version') WHERE run_id=?1", [id]
            ).unwrap();
        }
        assert_eq!(
            store.pull_origin("legacy").unwrap(),
            Some(usage::Surplus {
                key: "old/7d".into(),
                remaining: 58.0,
                resets_at,
            })
        );
        assert!(store.pull_origin("bad").is_err());
        assert_eq!(
            store.pull_marks(at).unwrap(),
            [
                ("job".into(), "provider/5h".into(), resets_at),
                ("old".into(), "old/7d".into(), resets_at),
                ("old".into(), "old/7d".into(), resets_at),
            ]
        );
    }

    #[test]
    fn every_kind_an_event_is_saved_with_is_listed() {
        let at = DateTime::UNIX_EPOCH;
        let follow_up = crate::model::FollowUp {
            task_id: "review".into(),
            key: "ci".into(),
            reason: "Check CI".into(),
            reference: None,
            due_at: at,
            expires_at: at + crate::model::FOLLOW_UP_LIFETIME,
            source_run: "source".into(),
            attempt: 1,
        };
        let guard = serde_json::from_value(serde_json::json!({"repo": "digest"})).unwrap();
        let events = [
            RunEvent::ManualQueued {
                guard: &guard,
                settings: None,
            },
            RunEvent::MissedInterval { last_due: at },
            RunEvent::StartDeadlineExceeded,
            RunEvent::FollowUpQueued {
                follow_up: &follow_up,
            },
            RunEvent::ProbeStarted,
            RunEvent::ProbePassed { probe_micros: 123 },
            RunEvent::Launch {
                fingerprint: "fingerprint",
            },
            RunEvent::WorktreePrepared { base_sha: "sha" },
            RunEvent::AgentLaunchRequested {
                settings: &ModelSettings::default(),
            },
            RunEvent::TaskLocked,
            RunEvent::BudgetExceeded,
            RunEvent::MergeWait,
            RunEvent::HumanWait,
            RunEvent::State,
            RunEvent::LoopQueued,
            RunEvent::PollQueued,
            RunEvent::UsagePulledForward {
                window: "provider/5h",
                remaining: 1.0,
                resets_at: at,
            },
            RunEvent::OmpReady,
            RunEvent::PromptSubmissionIntent,
            RunEvent::UsageDeferred { due_at: at },
            RunEvent::EarlyCovered {
                source_run: "run".into(),
            },
            RunEvent::Inputs {
                fingerprint: "fingerprint",
                base_sha: None,
            },
            RunEvent::PreflightFailed,
            RunEvent::PreflightInconclusive,
            RunEvent::PreflightEmpty,
            RunEvent::PreflightUnchanged,
            RunEvent::SourcesUnchanged,
            RunEvent::AgentNoChanges,
            RunEvent::AgentResult,
            RunEvent::PrClosed,
            RunEvent::PrReopened,
        ];
        for event in &events {
            // A new variant does not compile here: add it above and to KINDS,
            // or `history --reason` rejects its kind.
            match event {
                RunEvent::State
                | RunEvent::LoopQueued
                | RunEvent::PollQueued
                | RunEvent::ManualQueued { .. }
                | RunEvent::MissedInterval { .. }
                | RunEvent::StartDeadlineExceeded
                | RunEvent::UsagePulledForward { .. }
                | RunEvent::FollowUpQueued { .. }
                | RunEvent::ProbeStarted
                | RunEvent::ProbePassed { .. }
                | RunEvent::Launch { .. }
                | RunEvent::WorktreePrepared { .. }
                | RunEvent::AgentLaunchRequested { .. }
                | RunEvent::TaskLocked
                | RunEvent::BudgetExceeded
                | RunEvent::MergeWait
                | RunEvent::HumanWait
                | RunEvent::OmpReady
                | RunEvent::PromptSubmissionIntent
                | RunEvent::UsageDeferred { .. }
                | RunEvent::EarlyCovered { .. }
                | RunEvent::Inputs { .. }
                | RunEvent::PreflightFailed
                | RunEvent::PreflightInconclusive
                | RunEvent::PreflightEmpty
                | RunEvent::PreflightUnchanged
                | RunEvent::SourcesUnchanged
                | RunEvent::AgentNoChanges
                | RunEvent::AgentResult
                | RunEvent::PrClosed
                | RunEvent::PrReopened => {}
            }
            let saved = serde_json::to_value(event).unwrap();
            let kind = saved["kind"].as_str().unwrap();
            assert!(KINDS.contains(&kind), "{kind}");
        }
        // `note` is the one kind no RunEvent carries.
        assert_eq!(KINDS.len(), events.len() + 1);
    }
}
