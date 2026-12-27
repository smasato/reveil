//! Freshness comes from run and audit history. Only the outbox stretch is state.

use super::{
    SCHEDULE_FLAGS, Store, decode_opt_time, decode_status, decode_time, encode_time, json_string,
    outbox::{self, Notice},
};
use crate::model::RunStatus;
use chrono::{DateTime, TimeDelta, Utc};
use eyre::{Context, Result};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, sync::LazyLock};

const TASK: &str = "json_extract(data, '$.run.task_id')";
const STATUS: &str = "json_extract(data, '$.status')";
// Older daemons recorded readiness as a plain state transition.
const READY: &str =
    "((json_extract(data, '$.version') = 1 AND json_extract(data, '$.kind') = 'omp_ready')
    OR reason = 'native session identity saved before prompt submission')";
const STARTED: &str = "(prompt_submitted = 1 OR saw_activity = 1) AND started_at IS NOT NULL";
const RESULT: &str = "status IN ('success', 'no_changes') AND finished_at IS NOT NULL";
const UNCHECKED: &str = "status NOT IN ('success', 'no_changes')";
const ATTEMPT_AT: &str = "COALESCE(CASE WHEN segment > 0 THEN started_at END, scheduled_at)";
const REPORT: &str = "json_extract(data, '$.status') IN ('success', 'no_changes') AND (
    (json_extract(data, '$.version') = 1 AND json_extract(data, '$.kind') IN
        ('agent_result', 'agent_no_changes', 'preflight_empty', 'preflight_unchanged', 'sources_unchanged'))
    OR (json_type(data, '$.kind') IS NULL AND reason IN (
        'business result and native session committed before tab cleanup',
        'preflight reported nothing to do; omp not started',
        'preflight key unchanged since the last no_changes run; omp not started',
        'task sources unchanged; omp not started'))
)";
const FOLLOW_UP: &str = "NOT EXISTS (SELECT 1 FROM events AS origin WHERE origin.run_id = runs.id
    AND json_extract(origin.data, '$.version') = 1
    AND json_extract(origin.data, '$.kind') = 'follow_up_queued')";
const EXTRA: &str = "NOT EXISTS (SELECT 1 FROM events AS origin WHERE origin.run_id = runs.id AND (
    (json_extract(origin.data, '$.version') = 1
        AND json_extract(origin.data, '$.kind') IN ('usage_pulled_forward', 'loop_queued', 'follow_up_queued'))
    OR (json_type(origin.data, '$.kind') IS NULL AND origin.reason GLOB 'run pulled forward for usage: *')
))";

pub(super) fn initialize(conn: &Connection) -> Result<()> {
    conn.execute_batch(&format!(
        "CREATE INDEX IF NOT EXISTS idx_runs_freshness_due ON runs (task_id, scheduled_at)
            WHERE manual = 0;
        CREATE INDEX IF NOT EXISTS idx_runs_freshness_result ON runs (task_id, status, finished_at)
            WHERE {RESULT};
        CREATE INDEX IF NOT EXISTS idx_runs_freshness_omp ON runs (task_id, started_at)
            WHERE {STARTED};
        CREATE INDEX IF NOT EXISTS idx_events_freshness_omp ON events ({TASK}, at)
            WHERE {READY};
        CREATE INDEX IF NOT EXISTS idx_events_freshness_report ON events ({TASK}, {STATUS}, at)
            WHERE {REPORT};
        CREATE INDEX IF NOT EXISTS idx_runs_freshness_unchecked ON runs (task_id, {ATTEMPT_AT})
            WHERE {UNCHECKED};
        CREATE TABLE IF NOT EXISTS freshness_alerts (
            task_id TEXT PRIMARY KEY,
            since INTEGER NOT NULL,
            checked INTEGER NOT NULL
        );"
    ))
    .wrap_err("initialize task freshness")
}

/// One marker survives after delivery. Not-yet-checked and previously-checked
/// stretches differ even if a report has the same timestamp as the first due.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Stretch {
    pub since: DateTime<Utc>,
    pub checked: bool,
}

impl Stretch {
    fn new(last_checked: Option<DateTime<Utc>>, first_due: Option<DateTime<Utc>>) -> Option<Self> {
        let since = last_checked.or(first_due)?;
        Some(Self {
            since,
            checked: last_checked.is_some(),
        })
    }

    pub(crate) fn deadline(self, max_unchecked_secs: u64) -> Option<DateTime<Utc>> {
        let delay = TimeDelta::try_seconds(i64::try_from(max_unchecked_secs).ok()?)?;
        self.since.checked_add_signed(delay)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct NotChecked {
    pub run_id: String,
    pub status: RunStatus,
    pub reason: Option<String>,
}

impl NotChecked {
    pub(crate) fn explanation(&self) -> &str {
        self.reason.as_deref().unwrap_or(match self.status {
            RunStatus::Queued => "Waiting to start",
            RunStatus::Starting => "Preparing the check",
            RunStatus::Working => "Check in progress",
            RunStatus::Attention => "Needs attention",
            RunStatus::Failed => "Check failed",
            RunStatus::TimedOut => "Check timed out",
            RunStatus::Interrupted => "Check interrupted",
            RunStatus::Unknown => "Check outcome unknown",
            RunStatus::Missed => "Scheduled occurrence missed",
            RunStatus::Skipped => "Check skipped",
            RunStatus::Cancelled => "Check cancelled",
            RunStatus::Success | RunStatus::NoChanges => "Check completed",
        })
    }
}

#[derive(Default, Deserialize, Serialize)]
pub(crate) struct Freshness {
    pub last_due_at: Option<DateTime<Utc>>,
    pub last_checked_at: Option<DateTime<Utc>>,
    pub last_omp_at: Option<DateTime<Utc>>,
    pub last_success_at: Option<DateTime<Utc>>,
    pub age_secs: Option<u64>,
    pub unchecked_since: Option<DateTime<Utc>>,
    pub overdue_at: Option<DateTime<Utc>>,
    pub overdue: bool,
    /// An exhausted schedule has no next occurrence to cover a missed check.
    pub unfulfilled: bool,
    /// Recent unchecked full attempts after the last confirmation, newest first.
    pub not_checked: Vec<NotChecked>,
}

struct Attempt {
    id: String,
    scheduled: DateTime<Utc>,
    status: RunStatus,
    summary: Option<String>,
}

fn attempt(row: &Row<'_>) -> Result<Attempt> {
    Ok(Attempt {
        id: row.get(0)?,
        scheduled: decode_time(row.get(1)?)?,
        status: decode_status(row.get_ref(2)?.as_str()?)?,
        summary: row.get(3)?,
    })
}

impl Attempt {
    fn unresolved(self, store: &Store) -> Result<Option<NotChecked>> {
        if self.status.is_success() {
            return Ok(None);
        }
        if self.status == RunStatus::Skipped {
            let source: Option<String> = store
                .conn
                .prepare_cached(
                    "SELECT json_extract(data, '$.source_run') FROM events WHERE run_id = ?1
                    AND json_extract(data, '$.version') = 1
                    AND json_extract(data, '$.kind') = 'early_covered' LIMIT 1",
                )?
                .query_row([&self.id], |row| row.get(0))
                .optional()?
                .flatten();
            // Older v8 coverage events named the run only in the stored summary.
            let source = source.as_deref().or_else(|| {
                self.summary
                    .as_deref()?
                    .strip_prefix("occurrence covered by early run ")?
                    .split_once(',')
                    .map(|(id, _)| id)
            });
            if let Some(source) = source {
                let mut stmt = store.conn.prepare_cached(
                    "SELECT id, scheduled_at, status, summary FROM runs WHERE id = ?1",
                )?;
                let mut rows = stmt.query([source])?;
                if let Some(row) = rows.next()? {
                    let early = attempt(row)?;
                    return Ok((!early.status.is_success()).then_some(NotChecked {
                        run_id: early.id,
                        status: early.status,
                        reason: early.summary,
                    }));
                }
            }
        }
        Ok(Some(NotChecked {
            run_id: self.id,
            status: self.status,
            reason: self.summary,
        }))
    }
}

impl Store {
    fn first_due(&self, task_id: &str, now: DateTime<Utc>) -> Result<Option<DateTime<Utc>>> {
        static QUERY: LazyLock<[String; 2]> = LazyLock::new(|| {
            SCHEDULE_FLAGS.map(|flags| format!(
                 "SELECT scheduled_at FROM runs WHERE task_id = ?1 AND {flags} AND scheduled_at <= ?2
                  AND {EXTRA} ORDER BY scheduled_at LIMIT 1"
             ))
        });
        let first = self
            .conn
            .prepare_cached(&QUERY[usize::from(self.has_polling())])?
            .query_row(params![task_id, encode_time(now)], |row| row.get(0))
            .optional()?;
        decode_opt_time(first)
    }

    /// A restart advances the cursor even when nothing fell due. Check the
    /// recorded occurrence so consumed overrides count as well as regular ticks.
    pub(crate) fn occurrence_since(&self, task_id: &str, after: DateTime<Utc>) -> Result<bool> {
        let Some(through) = self.cursor(task_id)?.filter(|&at| at > after) else {
            return Ok(false);
        };
        Ok(self
            .last_due(task_id, through)?
            .is_some_and(|(_, due)| due > after))
    }

    fn last_due(
        &self,
        task_id: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<(Attempt, DateTime<Utc>)>> {
        static QUERY: LazyLock<[String; 2]> = LazyLock::new(|| {
            SCHEDULE_FLAGS.map(|flags| {
                format!(
                    "SELECT id, scheduled_at, status, summary FROM runs
                 WHERE task_id = ?1 AND {flags} AND scheduled_at <= ?2 AND {EXTRA}
                 ORDER BY scheduled_at DESC, rowid DESC LIMIT 1"
                )
            })
        });
        let mut stmt = self
            .conn
            .prepare_cached(&QUERY[usize::from(self.has_polling())])?;
        let mut rows = stmt.query(params![task_id, encode_time(now)])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let attempt = attempt(row)?;
        let last_due = if attempt.status == RunStatus::Missed {
            // The missed run itself identifies the start of a compressed gap.
            let last: Option<String> = self
                .conn
                .prepare_cached(
                    "SELECT json_extract(data, '$.last_due') FROM events WHERE run_id = ?1
                    AND json_extract(data, '$.version') = 1
                    AND json_extract(data, '$.kind') = 'missed_interval' LIMIT 1",
                )?
                .query_row([&attempt.id], |row| row.get(0))
                .optional()?;
            last.map(|s| s.parse::<DateTime<Utc>>())
                .transpose()?
                .filter(|due| *due <= now)
                .unwrap_or(attempt.scheduled)
        } else {
            attempt.scheduled
        };
        Ok(Some((attempt, last_due)))
    }

    fn latest_result(
        &self,
        task_id: &str,
        status: &str,
        full: bool,
    ) -> Result<Option<DateTime<Utc>>> {
        static RUNS: LazyLock<[String; 2]> = LazyLock::new(|| {
            ["1", FOLLOW_UP].map(|scope| format!(
            "SELECT finished_at FROM runs WHERE task_id = ?1 AND {RESULT} AND status = ?2 AND {scope}
                ORDER BY finished_at DESC LIMIT 1"
        ))
        });
        static EVENTS: LazyLock<[String; 2]> = LazyLock::new(|| {
            ["1", FOLLOW_UP].map(|scope| format!(
            "SELECT json_extract(data, '$.run.finished_at') FROM events JOIN runs ON runs.id = events.run_id
                WHERE runs.task_id = ?1 AND {TASK} = ?1 AND {REPORT} AND {STATUS} = ?2 AND {scope}
                ORDER BY at DESC LIMIT 1"
        ))
        });
        let i = usize::from(full);
        let current = self
            .conn
            .prepare_cached(&RUNS[i])?
            .query_row(params![task_id, status], |row| row.get(0))
            .optional()?;
        // Check audit outcomes as well: a later segment can change the run row,
        // but does not undo a check that demonstrably completed earlier.
        let event: Option<String> = self
            .conn
            .prepare_cached(&EVENTS[i])?
            .query_row(params![task_id, status], |row| row.get(0))
            .optional()?
            .flatten();
        let audited = event.map(|s| s.parse::<DateTime<Utc>>()).transpose()?;
        // Use the store's timestamp precision for the stretch identity.
        let latest = current.max(audited.map(encode_time));
        decode_opt_time(latest)
    }

    fn last_checked(&self, task_id: &str) -> Result<Option<DateTime<Utc>>> {
        Ok(self
            .latest_result(task_id, "success", true)?
            .max(self.latest_result(task_id, "no_changes", true)?))
    }

    fn last_omp(&self, task_id: &str) -> Result<Option<DateTime<Utc>>> {
        static RUNS: LazyLock<String> = LazyLock::new(|| {
            format!(
                "SELECT started_at FROM runs WHERE task_id = ?1 AND {STARTED} ORDER BY started_at DESC LIMIT 1"
            )
        });
        static EVENTS: LazyLock<String> = LazyLock::new(|| {
            format!(
                "SELECT at FROM events JOIN runs ON runs.id = events.run_id
                WHERE runs.task_id = ?1 AND {TASK} = ?1 AND {READY} ORDER BY at DESC LIMIT 1"
            )
        });
        // Slot reservation alone is not evidence. The ready event confirms omp;
        // submitted prompts or observed activity also prove it in older rows.
        let current = self
            .conn
            .prepare_cached(&RUNS)?
            .query_row([task_id], |r| r.get(0))
            .optional()?;
        let confirmed = self
            .conn
            .prepare_cached(&EVENTS)?
            .query_row([task_id], |r| r.get(0))
            .optional()?;
        decode_opt_time(current.max(confirmed))
    }

    fn recent_unchecked(
        &self,
        task_id: &str,
        checked: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> Result<Vec<NotChecked>> {
        static QUERY: LazyLock<String> = LazyLock::new(|| {
            format!(
                "SELECT id, scheduled_at, status, summary FROM runs
                WHERE task_id = ?1 AND {ATTEMPT_AT} <= ?2 AND {ATTEMPT_AT} > ?3
                    AND {UNCHECKED} AND {FOLLOW_UP}
                ORDER BY {ATTEMPT_AT} DESC, rowid DESC LIMIT 3"
            )
        });
        let mut stmt = self.conn.prepare_cached(&QUERY)?;
        let after = checked.map_or(i64::MIN, encode_time);
        let mut rows = stmt.query(params![task_id, encode_time(now), after])?;
        let mut reasons = Vec::<NotChecked>::new();
        while let Some(row) = rows.next()? {
            if let Some(reason) = attempt(row)?.unresolved(self)?
                && !reasons.iter().any(|previous| {
                    previous.status == reason.status
                        && previous.explanation() == reason.explanation()
                })
            {
                reasons.push(reason);
            }
        }
        Ok(reasons)
    }

    pub(crate) fn freshness_stretch(
        &self,
        task_id: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<Stretch>> {
        let checked = self.last_checked(task_id)?;
        let first = if checked.is_none() {
            self.first_due(task_id, now)?
        } else {
            None
        };
        Ok(Stretch::new(checked, first))
    }

    pub(crate) fn freshness_alerts(&self) -> Result<HashMap<String, Stretch>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT task_id, since, checked FROM freshness_alerts")?;
        let mut rows = stmt.query([])?;
        let mut alerts = HashMap::new();
        while let Some(row) = rows.next()? {
            alerts.insert(
                row.get(0)?,
                Stretch {
                    since: decode_time(row.get(1)?)?,
                    checked: row.get(2)?,
                },
            );
        }
        Ok(alerts)
    }

    pub(crate) fn reconcile_freshness_alert(
        &mut self,
        task: &str,
        previous: Option<Stretch>,
        next: Option<Stretch>,
    ) -> Result<()> {
        if previous == next {
            return Ok(());
        }
        let tx = self.conn.savepoint()?;
        if let Some(stretch) = previous {
            tx.execute(
                "DELETE FROM notification_outbox WHERE notice = ?1",
                [json_string(
                    &Notice::Freshness {
                        task: task.to_owned(),
                        stretch,
                    },
                    "freshness notification",
                )?],
            )?;
        }
        if let Some(stretch) = next {
            tx.execute(
                "INSERT INTO freshness_alerts(task_id, since, checked) VALUES (?1, ?2, ?3)
                    ON CONFLICT(task_id) DO UPDATE SET since = excluded.since, checked = excluded.checked",
                params![task, encode_time(stretch.since), stretch.checked],
            )?;
            outbox::enqueue(
                &tx,
                &Notice::Freshness {
                    task: task.to_owned(),
                    stretch,
                },
            )?;
        } else {
            tx.execute("DELETE FROM freshness_alerts WHERE task_id = ?1", [task])?;
        }
        tx.commit()?;
        Ok(())
    }
}

pub(crate) fn snapshot(
    store: Option<&Store>,
    task_id: &str,
    enabled: bool,
    max_unchecked_secs: Option<u64>,
    next: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Result<Freshness> {
    let Some(store) = store else {
        return Ok(Freshness::default());
    };
    let last_checked_at = store.last_checked(task_id)?;
    let last_due = store.last_due(task_id, now)?;
    let last_due_at = last_due.as_ref().map(|(_, due)| *due);
    let first = if last_checked_at.is_none() && last_due.is_some() {
        store.first_due(task_id, now)?
    } else {
        None
    };
    let stretch = Stretch::new(last_checked_at, first);
    let overdue_at = enabled
        .then_some(max_unchecked_secs)
        .flatten()
        .and_then(|limit| stretch?.deadline(limit));
    let mut not_checked = store.recent_unchecked(task_id, last_checked_at, now)?;
    let mut unfulfilled = false;
    if let Some((attempt, due)) = last_due
        && Some(due) > last_checked_at
        && (enabled && next.is_none() || due != attempt.scheduled)
        && let Some(issue) = attempt.unresolved(store)?
    {
        unfulfilled = enabled
            && next.is_none()
            && !matches!(
                issue.status,
                RunStatus::Queued | RunStatus::Starting | RunStatus::Working
            );
        if !not_checked.iter().any(|other| other.run_id == issue.run_id) {
            not_checked.push(issue);
        }
    }
    Ok(Freshness {
        last_due_at,
        last_checked_at,
        last_omp_at: store.last_omp(task_id)?,
        last_success_at: store.latest_result(task_id, "success", false)?,
        age_secs: last_checked_at.map(|at| (now - at).num_seconds().max(0) as u64),
        unchecked_since: stretch.map(|s| s.since),
        overdue_at,
        overdue: overdue_at.is_some_and(|due| now >= due),
        unfulfilled,
        not_checked,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::{FollowUp, RunRecord},
        store::RunEvent,
    };

    fn at(hours: i64) -> DateTime<Utc> {
        "2026-12-01T00:00:00Z".parse::<DateTime<Utc>>().unwrap() + TimeDelta::hours(hours)
    }

    fn run(id: &str, due: i64, status: RunStatus) -> RunRecord {
        RunRecord {
            id: id.into(),
            task_id: "nightly".into(),
            scheduled_at: at(due),
            created_at: at(due),
            updated_at: at(due + 1),
            started_at: None,
            first_started_at: None,
            finished_at: (!matches!(status, RunStatus::Queued | RunStatus::Starting))
                .then_some(at(due + 1)),
            status,
            repo: "/repo".into(),
            timeout_secs: 3600,
            branch: String::new(),
            worktree: None,
            cleanup: None,
            result_path: "result.json".into(),
            target: None,
            native_session: None,
            approval: None,
            deadline: None,
            summary: None,
            artifacts: Vec::new(),
            released: true,
            prompt_submitted: false,
            saw_activity: false,
            tab_closed: true,
            segment: 0,
            report_stamp: None,
            awaiting_stop: false,
            interrupt_sent: false,
            manual: false,
            rescheduled: false,
            polled: false,
            preflight_key: None,
            worker_id: None,
            requested_worker: None,
            loop_state: None,
        }
    }

    #[test]
    fn source_reuse_counts_but_follow_ups_do_not_hide_a_missed_one_off() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(&directory.path().join("store.db")).unwrap();
        let mut earlier = run("earlier", 0, RunStatus::NoChanges);
        earlier.started_at = Some(at(0));
        store
            .save_event(&earlier, "sources unchanged", RunEvent::SourcesUnchanged)
            .unwrap();
        let mut missed = run("missed", 3, RunStatus::Missed);
        missed.summary = Some("scheduler clock gap".into());
        store.save(&missed, "missed recurrence interval").unwrap();
        let check = FollowUp {
            task_id: missed.task_id.clone(),
            source_run: earlier.id.clone(),
            key: "status".into(),
            due_at: at(5),
            expires_at: at(10),
            attempt: 1,
            reason: "check status only".into(),
            reference: None,
        };
        let mut extra = run("extra", 5, RunStatus::Queued);
        store
            .save_event(
                &extra,
                "follow-up queued",
                RunEvent::FollowUpQueued { follow_up: &check },
            )
            .unwrap();
        extra.status = RunStatus::Success;
        extra.finished_at = Some(at(6));
        extra.started_at = Some(at(5));
        extra.prompt_submitted = true;
        store
            .save_event(&extra, "confirmed result", RunEvent::AgentResult)
            .unwrap();
        let current = snapshot(Some(&store), "nightly", true, Some(7200), None, at(7)).unwrap();
        assert_eq!(current.last_due_at, Some(at(3)));
        assert_eq!(current.last_checked_at, Some(at(1)));
        assert_eq!(current.last_omp_at, Some(at(5)));
        assert_eq!(current.last_success_at, Some(at(6)));
        assert!(current.unfulfilled && current.overdue);
        assert_eq!(current.not_checked[0].explanation(), "scheduler clock gap");

        let mut manual = run("manual", 7, RunStatus::NoChanges);
        manual.manual = true;
        store
            .save_event(&manual, "preflight found nothing", RunEvent::PreflightEmpty)
            .unwrap();
        let current = snapshot(Some(&store), "nightly", true, Some(7200), None, at(8)).unwrap();
        assert_eq!(current.last_due_at, Some(at(3)));
        assert_eq!(current.last_checked_at, Some(at(8)));
        assert_eq!(current.last_omp_at, Some(at(5)));
        assert!(!current.unfulfilled && !current.overdue);
        assert!(current.not_checked.is_empty());
    }

    #[test]
    fn unchecked_age_starts_at_first_due_and_marker_survives_restart() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("store.db");
        let mut store = Store::open(&path).unwrap();
        let mut manual = run("manual", 0, RunStatus::Failed);
        manual.manual = true;
        store.save(&manual, "manual check failed").unwrap();
        let mut missed = run("first", 2, RunStatus::Missed);
        missed.finished_at = Some(at(3) + TimeDelta::minutes(20));
        store
            .save_event(
                &missed,
                "missed recurrence interval",
                RunEvent::MissedInterval { last_due: at(3) },
            )
            .unwrap();
        assert_eq!(store.freshness_stretch("nightly", at(1)).unwrap(), None);
        let data = snapshot(Some(&store), "nightly", true, Some(7200), None, at(3)).unwrap();
        assert_eq!(data.last_due_at, Some(at(3)));
        assert_eq!(data.overdue_at, Some(at(4)));
        assert!(data.unfulfilled && !data.overdue);
        store
            .save(&run("second", 4, RunStatus::Skipped), "could not start")
            .unwrap();
        let old = store.freshness_stretch("nightly", at(4)).unwrap().unwrap();
        assert_eq!(old.since, at(2));
        assert!(!old.checked);
        store
            .reconcile_freshness_alert("nightly", None, Some(old))
            .unwrap();
        let notice = store.due_notice(Utc::now()).unwrap().unwrap();
        store.finish_notice(&notice, Ok(()), Utc::now()).unwrap();
        drop(store);
        let mut store = Store::open(&path).unwrap();
        let saved = store.freshness_alerts().unwrap()["nightly"];
        store
            .reconcile_freshness_alert("nightly", Some(saved), Some(old))
            .unwrap();
        assert!(store.due_notice(Utc::now()).unwrap().is_none());

        store
            .save(&run("resolved", 5, RunStatus::NoChanges), "no changes")
            .unwrap();
        let new = store.freshness_stretch("nightly", at(7)).unwrap().unwrap();
        assert_eq!(new.since, at(6));
        assert!(new.checked);
        store
            .reconcile_freshness_alert("nightly", Some(old), Some(new))
            .unwrap();
        let notice = store.due_notice(Utc::now()).unwrap().unwrap();
        assert!(matches!(notice.notice, Notice::Freshness { stretch, .. } if stretch == new));
        store
            .reconcile_freshness_alert("nightly", Some(new), None)
            .unwrap();
        assert!(store.due_notice(Utc::now()).unwrap().is_none());
    }

    #[test]
    fn a_later_unconfirmed_segment_does_not_erase_an_observed_launch_or_report() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(&directory.path().join("store.db")).unwrap();
        let mut checked = run("checked", 0, RunStatus::Starting);
        checked.started_at = Some(at(0));
        store.save(&checked, "reserved").unwrap();
        let data = snapshot(Some(&store), "nightly", true, None, None, at(0)).unwrap();
        assert!(data.last_omp_at.is_none());
        store
            .save(
                &checked,
                "native session identity saved before prompt submission",
            )
            .unwrap();
        checked.status = RunStatus::Success;
        checked.updated_at = at(2);
        checked.finished_at = Some(at(2));
        store
            .save_event(&checked, "result", RunEvent::AgentResult)
            .unwrap();

        checked.status = RunStatus::Starting;
        checked.segment = 1;
        checked.started_at = Some(at(3));
        checked.updated_at = at(3);
        checked.finished_at = None;
        store.save(&checked, "resume reserved").unwrap();
        let data = snapshot(Some(&store), "nightly", true, None, None, at(3)).unwrap();
        assert_eq!(data.last_omp_at, Some(at(1)));
        assert_eq!(data.last_success_at, Some(at(2)));
        assert_eq!(data.last_checked_at, Some(at(2)));
        assert_eq!(data.not_checked[0].status, RunStatus::Starting);

        checked.updated_at = at(4);
        store
            .save_event(&checked, "resumed session ready", RunEvent::OmpReady)
            .unwrap();
        assert_eq!(store.last_omp("nightly").unwrap(), Some(at(4)));
    }

    #[test]
    fn read_only_v8_can_read_prior_checks_without_freshness_schema() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("store.db");
        let conn = Connection::open(&path).unwrap();
        super::super::apply_schema(&conn).unwrap();
        let time = encode_time(at(2));
        conn.execute(
            "INSERT INTO runs(id, task_id, scheduled_at, created_at, updated_at, started_at,
                   finished_at, status, repo, timeout_secs, branch, result_path, artifacts)
             VALUES ('old', 'nightly', ?1, ?1, ?1, ?1, ?1, 'no_changes', '/repo', 60, '', 'result', '[]')",
            [time],
        ).unwrap();
        drop(conn);
        let store = Store::open_readonly(&path).unwrap();
        let data = snapshot(Some(&store), "nightly", true, Some(3600), None, at(4)).unwrap();
        assert_eq!(data.last_due_at, Some(at(2)));
        assert_eq!(data.last_checked_at, Some(at(2)));
        assert!(
            data.last_omp_at.is_none(),
            "a slot reservation alone is not an omp launch"
        );
        assert!(data.overdue && !data.unfulfilled);
    }
}
