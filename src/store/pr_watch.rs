//! Health belongs to one report and its watch configuration, not the task lock.

use super::{
    RunEvent, Store, decode_json, encode_opt_time,
    events::{PrWait, append_snapshot},
    json_string,
    outbox::Notice,
};
use crate::model::{RunRecord, RunStatus};
use chrono::{DateTime, Utc};
use eyre::Result;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use std::{borrow::Cow, mem::discriminant};

const FAILURE_LIMIT: u32 = 3;

#[derive(Deserialize, Serialize)]
#[serde(tag = "state", content = "reason", rename_all = "snake_case")]
pub(crate) enum PrCheckState {
    Waiting(Option<Cow<'static, str>>),
    Unavailable(Cow<'static, str>),
    Manual(Cow<'static, str>),
}

#[derive(Deserialize, Serialize)]
pub(crate) struct PrCheck {
    #[serde(flatten)]
    pub(crate) state: PrCheckState,
    checked_at: DateTime<Utc>,
    last_success_at: Option<DateTime<Utc>>,
    failures: u32,
}

#[derive(Clone, Copy)]
pub(crate) enum Reading {
    Confirmed,
    Failed(&'static str),
    Manual(&'static str),
}

pub(crate) struct Watch<'a> {
    pub(crate) run: &'a RunRecord,
    pub(crate) url: &'a str,
    pub(crate) base_remote: &'a str,
    pub(crate) base_branch: &'a str,
}

/// Only an unchanged report with exactly one GitHub PR can be a merge wait.
/// Other artifacts can represent outstanding work unrelated to the merge.
pub(crate) fn eligible_pr(run: &RunRecord) -> Option<(&str, u64)> {
    if run.status != RunStatus::Attention
        || run.released
        || run.awaiting_stop
        || run.tab_closed
        || run.finished_at.is_none()
        || run.report_stamp.is_none()
        || run.branch.is_empty()
    {
        return None;
    }
    let [url] = run.artifacts.as_slice() else {
        return None;
    };
    let (_, number) = url
        .strip_prefix("https://github.com/")?
        .rsplit_once("/pull/")?;
    Some((url, number.parse().ok()?))
}

pub(super) fn initialize(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS pr_watch (
            run_id TEXT PRIMARY KEY REFERENCES runs (id),
            segment INTEGER NOT NULL,
            url TEXT NOT NULL,
            report_stamp TEXT NOT NULL,
            finished_at INTEGER NOT NULL,
            repo TEXT NOT NULL,
            branch TEXT NOT NULL,
            base_remote TEXT NOT NULL,
            base_branch TEXT NOT NULL,
            health TEXT NOT NULL
        );",
    )?;
    Ok(())
}

/// Drop a replaced watch before reconciling pending notices in the same save.
pub(super) fn reconcile_run(conn: &Connection, run: &RunRecord) -> Result<()> {
    let Some((url, _)) = eligible_pr(run) else {
        conn.prepare_cached("DELETE FROM pr_watch WHERE run_id = ?1")?
            .execute([&run.id])?;
        return Ok(());
    };
    conn.prepare_cached(
        "DELETE FROM pr_watch WHERE run_id = ?1 AND NOT (
            segment = ?2 AND url = ?3 AND report_stamp = ?4 AND finished_at = ?5
            AND repo = ?6 AND branch = ?7
        )",
    )?
    .execute(params![
        run.id,
        run.segment,
        url,
        run.report_stamp,
        encode_opt_time(run.finished_at),
        &*run.repo.to_string_lossy(),
        run.branch,
    ])?;
    Ok(())
}

pub(super) fn has_watch(conn: &Connection, id: &str) -> Result<bool> {
    Ok(conn
        .prepare_cached("SELECT EXISTS (SELECT 1 FROM pr_watch WHERE run_id = ?1)")?
        .query_row([id], |row| row.get(0))?)
}

impl Store {
    pub(crate) fn watched_pr(&self, watch: &Watch<'_>) -> Result<Option<PrCheck>> {
        let run = watch.run;
        let mut sql = self.conn.prepare_cached(
            "SELECT health FROM pr_watch WHERE run_id = ?1
             AND segment = ?2 AND url = ?3 AND report_stamp = ?4 AND finished_at = ?5
             AND repo = ?6 AND branch = ?7 AND base_remote = ?8 AND base_branch = ?9",
        )?;
        let mut rows = sql.query(params![
            run.id,
            run.segment,
            watch.url,
            run.report_stamp,
            encode_opt_time(run.finished_at),
            &*run.repo.to_string_lossy(),
            run.branch,
            watch.base_remote,
            watch.base_branch,
        ])?;
        rows.next()?
            .map(|row| decode_json(row.get_ref(0)?.as_str()?, "PR check health"))
            .transpose()
    }

    /// Called inside the daemon's write group so the health, its notification
    /// and any corresponding lock transition are committed together.
    pub(crate) fn record_pr_check(
        &self,
        watch: &Watch<'_>,
        reading: Reading,
        at: DateTime<Utc>,
        track_wait: bool,
    ) -> Result<()> {
        let previous = self.watched_pr(watch)?;
        let previous_state = previous.as_ref().map(|check| discriminant(&check.state));
        let mut check = previous.unwrap_or(PrCheck {
            state: PrCheckState::Waiting(None),
            checked_at: at,
            last_success_at: None,
            failures: 0,
        });
        let reason_changed = match (&check.state, reading) {
            (PrCheckState::Manual(old), Reading::Manual(new))
            | (PrCheckState::Unavailable(old), Reading::Failed(new)) => old != new,
            _ => false,
        };
        check.checked_at = at;
        match reading {
            Reading::Confirmed => {
                check.state = PrCheckState::Waiting(None);
                check.last_success_at = Some(at);
                check.failures = 0;
            }
            Reading::Manual(reason) => {
                check.state = PrCheckState::Manual(Cow::Borrowed(reason));
                check.failures = 0;
            }
            Reading::Failed(reason) => {
                check.failures = check.failures.saturating_add(1);
                // A temporary error doesn't undo a confirmed reason for review.
                if !matches!(check.state, PrCheckState::Manual(_)) {
                    check.state = if check.failures >= FAILURE_LIMIT {
                        PrCheckState::Unavailable(Cow::Borrowed(reason))
                    } else {
                        PrCheckState::Waiting(Some(Cow::Borrowed(reason)))
                    };
                }
            }
        }
        let run = watch.run;
        self.conn
            .prepare_cached(
                "INSERT INTO pr_watch (
                    run_id, segment, url, report_stamp, finished_at, repo, branch,
                    base_remote, base_branch, health
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(run_id) DO UPDATE SET segment = excluded.segment,
                    url = excluded.url, report_stamp = excluded.report_stamp,
                    finished_at = excluded.finished_at, repo = excluded.repo,
                    branch = excluded.branch, base_remote = excluded.base_remote,
                    base_branch = excluded.base_branch, health = excluded.health",
            )?
            .execute(params![
                run.id,
                run.segment,
                watch.url,
                run.report_stamp,
                encode_opt_time(run.finished_at),
                &*run.repo.to_string_lossy(),
                run.branch,
                watch.base_remote,
                watch.base_branch,
                json_string(&check, "PR check health")?,
            ])?;
        let changed = previous_state != Some(discriminant(&check.state));
        if changed {
            let notice = Notice::PrCheck {
                id: run.id.clone(),
                segment: run.segment,
            };
            self.cancel_notice(&notice)?;
            if !matches!(check.state, PrCheckState::Waiting(_)) {
                self.enqueue_notice(&notice)?;
            }
        }
        // A close/reopen has its own wait boundary. Never obscure a
        // previously verified close with a later failed check.
        if track_wait && (changed || reason_changed) {
            match (&check.state, self.pr_wait(run)?) {
                (PrCheckState::Waiting(_), PrWait::Review) => {
                    append_snapshot(
                        &self.conn,
                        run,
                        at,
                        "PR checks recovered; waiting for merge",
                        RunEvent::MergeWait,
                    )?;
                }
                (
                    PrCheckState::Manual(reason) | PrCheckState::Unavailable(reason),
                    PrWait::Merge | PrWait::Review,
                ) => {
                    append_snapshot(&self.conn, run, at, reason, RunEvent::HumanWait)?;
                }
                _ => {}
            }
        }
        Ok(())
    }
}
