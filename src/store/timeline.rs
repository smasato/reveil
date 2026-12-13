//! Run history behind the Schedule timeline's load estimate.

use std::collections::HashMap;

use chrono::{DateTime, TimeDelta, Utc};
use eyre::{Context, Result};
use rusqlite::params;

use super::events::{FOLLOW_UP_KIND, KIND, PULLED_KIND};
use super::{AGENT_STARTED, Store, encode_time};

/// How a task's recent scheduled occurrences turned out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct LaunchHistory {
    /// Settled occurrences of the schedule, whether or not omp started.
    pub occurrences: u32,
    /// Runs that started omp. A run pulled forward counts only here: it does
    /// the work of the occurrence that is then recorded as skipped.
    pub launched: u32,
    /// Launched runs whose current segment has ended.
    pub timed: u32,
    /// Total length of those segments.
    pub busy: TimeDelta,
}

impl Store {
    /// For each of `task_ids` with history, how its latest `limit` settled
    /// scheduled runs since `since` turned out. Manual runs and follow-ups
    /// say nothing about the schedule, a missed record stands for an interval
    /// the scheduler did not observe rather than for one occurrence, and a
    /// resumed run is timed by its last segment only.
    pub(crate) fn launch_history<'a>(
        &self,
        task_ids: impl IntoIterator<Item = &'a str>,
        since: DateTime<Utc>,
        limit: usize,
    ) -> Result<HashMap<String, LaunchHistory>> {
        let mut stmt = self
            .conn
            .prepare(&format!(
                "SELECT COUNT(*) - COALESCE(SUM(pulled), 0), COALESCE(SUM(launched), 0), \
                 COUNT(duration), COALESCE(SUM(duration), 0) FROM ( \
                 SELECT {AGENT_STARTED} AS launched, \
                 EXISTS (SELECT 1 FROM events WHERE run_id = runs.id \
                  AND {KIND} = '{PULLED_KIND}') AS pulled, \
                 CASE WHEN {AGENT_STARTED} AND finished_at >= started_at \
                 THEN finished_at - started_at END AS duration \
                 FROM runs WHERE task_id = ?1 AND manual = 0 AND created_at >= ?2 \
                 AND status NOT IN ('queued', 'starting', 'working', 'missed') \
                 AND NOT EXISTS (SELECT 1 FROM events WHERE run_id = runs.id \
                  AND {KIND} = '{FOLLOW_UP_KIND}') \
                 ORDER BY created_at DESC, rowid DESC LIMIT ?3)"
            ))
            .wrap_err("prepare launch history query")?;
        let since = encode_time(since);
        let mut history = HashMap::new();
        for task_id in task_ids {
            let entry = stmt
                .query_row(params![task_id, since, limit as i64], |row| {
                    Ok(LaunchHistory {
                        occurrences: row.get(0)?,
                        launched: row.get(1)?,
                        timed: row.get(2)?,
                        busy: TimeDelta::microseconds(row.get(3)?),
                    })
                })
                .wrap_err_with(|| format!("read launch history for {task_id}"))?;
            if entry != LaunchHistory::default() {
                history.insert(task_id.to_owned(), entry);
            }
        }
        Ok(history)
    }
}

/// Settled occurrences for tests that read the history.
#[cfg(test)]
pub(crate) mod testing {
    use crate::model::{RunRecord, RunStatus};
    use chrono::{DateTime, TimeDelta, Utc};
    use std::path::PathBuf;

    /// A scheduled occurrence due and recorded at `at` that never started.
    pub(crate) fn run(id: &str, task: &str, at: DateTime<Utc>, status: RunStatus) -> RunRecord {
        RunRecord {
            id: id.into(),
            task_id: task.into(),
            scheduled_at: at,
            created_at: at,
            updated_at: at,
            started_at: None,
            first_started_at: None,
            finished_at: None,
            status,
            repo: PathBuf::from("/repo"),
            timeout_secs: 3600,
            branch: String::new(),
            worktree: None,
            cleanup: None,
            result_path: PathBuf::from("/tmp/result.json"),
            target: None,
            native_session: None,
            deadline: None,
            summary: None,
            artifacts: Vec::new(),
            released: true,
            prompt_submitted: false,
            saw_activity: false,
            tab_closed: false,
            segment: 0,
            report_stamp: None,
            awaiting_stop: false,
            interrupt_sent: false,
            manual: false,
            rescheduled: false,
            preflight_key: None,
        }
    }

    /// The same occurrence after omp ran for `secs` seconds.
    pub(crate) fn launched(id: &str, task: &str, at: DateTime<Utc>, secs: i64) -> RunRecord {
        let mut run = run(id, task, at, RunStatus::Success);
        run.prompt_submitted = true;
        run.started_at = Some(run.created_at);
        run.first_started_at = run.started_at;
        run.finished_at = Some(run.created_at + TimeDelta::seconds(secs));
        run
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{launched, run};
    use super::*;
    use crate::model::{FOLLOW_UP_LIFETIME, FollowUp, RunStatus};
    use crate::store::RunEvent;

    fn base() -> DateTime<Utc> {
        "2026-10-11T00:00:00Z".parse().unwrap()
    }

    fn minute(minute: i64) -> DateTime<Utc> {
        base() + TimeDelta::minutes(minute)
    }

    fn store(dir: &tempfile::TempDir) -> Store {
        Store::open(&dir.path().join("state.sqlite3")).unwrap()
    }

    fn history(store: &Store, task: &str, since: DateTime<Utc>, limit: usize) -> LaunchHistory {
        store
            .launch_history([task], since, limit)
            .unwrap()
            .remove(task)
            .unwrap_or_default()
    }

    #[test]
    fn only_settled_scheduled_occurrences_count_and_only_started_ones_are_timed() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let ok = launched("ok", "job", minute(0), 600);
        store.save(&ok, "finished").unwrap();
        // Preflight ended this one: it held a slot, but omp never started.
        let mut stopped = run("stopped", "job", minute(1), RunStatus::NoChanges);
        stopped.started_at = Some(stopped.created_at);
        stopped.finished_at = Some(stopped.created_at + TimeDelta::seconds(5));
        store.save(&stopped, "preflight").unwrap();
        let overlap = run("overlap", "job", minute(2), RunStatus::Skipped);
        store.save(&overlap, "skipped").unwrap();
        // Neither a human's request nor an unobserved interval is an occurrence.
        let mut manual = launched("manual", "job", minute(3), 9000);
        manual.manual = true;
        store.save(&manual, "manual").unwrap();
        let gap = run("gap", "job", minute(4), RunStatus::Missed);
        store.save(&gap, "missed").unwrap();
        // Still running: neither its launch nor its length is known yet.
        let mut working = launched("working", "job", minute(5), 0);
        working.status = RunStatus::Working;
        working.finished_at = None;
        store.save(&working, "working").unwrap();
        // Blocked on a human: omp started, but the segment has no end.
        let mut blocked = launched("blocked", "job", minute(6), 0);
        blocked.status = RunStatus::Attention;
        blocked.finished_at = None;
        store.save(&blocked, "attention").unwrap();
        let other = launched("other", "elsewhere", minute(7), 30);
        store.save(&other, "finished").unwrap();

        assert_eq!(
            history(&store, "job", base(), 50),
            LaunchHistory {
                occurrences: 4,
                launched: 2,
                timed: 1,
                busy: TimeDelta::seconds(600),
            }
        );
        let all = store
            .launch_history(["job", "elsewhere", "unknown"], base(), 50)
            .unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all["elsewhere"].busy, TimeDelta::seconds(30));
    }

    #[test]
    fn an_early_run_adds_a_launch_without_adding_an_occurrence() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let pulled = || RunEvent::UsagePulledForward {
            window: "anthropic/7d",
            remaining: 58.0,
            resets_at: minute(90),
        };
        let early = launched("early", "job", minute(0), 300);
        store.save_event(&early, "a surplus", pulled()).unwrap();
        // A later event must not hide the one that marks the run as early.
        store.save(&early, "finished").unwrap();
        let covered = run("covered", "job", minute(10), RunStatus::Skipped);
        store.save(&covered, "covered").unwrap();
        // An early run that never started omp did no occurrence's work.
        let dropped = run("dropped", "job", minute(20), RunStatus::Skipped);
        store.save_event(&dropped, "a surplus", pulled()).unwrap();

        assert_eq!(
            history(&store, "job", base(), 50),
            LaunchHistory {
                occurrences: 1,
                launched: 1,
                timed: 1,
                busy: TimeDelta::seconds(300),
            }
        );
    }

    #[test]
    fn follow_ups_do_not_displace_scheduled_runs_in_the_sample() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let regular = launched("regular", "job", minute(0), 100);
        store.save(&regular, "finished").unwrap();
        let mut rescheduled = launched("rescheduled", "job", minute(10), 200);
        rescheduled.rescheduled = true;
        store.save(&rescheduled, "finished").unwrap();

        let check = FollowUp {
            task_id: "job".into(),
            key: "ci".into(),
            reason: "Check CI".into(),
            reference: None,
            due_at: minute(20),
            expires_at: base() + FOLLOW_UP_LIFETIME,
            source_run: regular.id,
            attempt: 1,
        };
        let queued = run("check", "job", check.due_at, RunStatus::Queued);
        store
            .save_event(
                &queued,
                "check due",
                RunEvent::FollowUpQueued { follow_up: &check },
            )
            .unwrap();
        let completed = launched("check", "job", check.due_at, 3600);
        store.save(&completed, "finished").unwrap();

        assert_eq!(
            history(&store, "job", base(), 2),
            LaunchHistory {
                occurrences: 2,
                launched: 2,
                timed: 2,
                busy: TimeDelta::seconds(300),
            }
        );
        assert_eq!(
            history(&store, "job", check.due_at, 2),
            LaunchHistory::default()
        );
    }

    #[test]
    fn the_sample_is_the_newest_runs_in_the_window_and_a_resume_counts_as_a_launch() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let old = launched("old", "job", minute(0), 100);
        store.save(&old, "finished").unwrap();
        let mid = launched("mid", "job", minute(10), 200);
        store.save(&mid, "finished").unwrap();
        // A resume clears `prompt_submitted` until the new prompt is sent and
        // restarts the clock, so only the last segment is timed.
        let mut resumed = run("new", "job", minute(20), RunStatus::Interrupted);
        resumed.segment = 1;
        resumed.started_at = Some(resumed.created_at + TimeDelta::hours(5));
        resumed.finished_at = resumed.started_at.map(|at| at + TimeDelta::seconds(40));
        store.save(&resumed, "interrupted").unwrap();

        let newest_two = history(&store, "job", base(), 2);
        assert_eq!(
            newest_two,
            LaunchHistory {
                occurrences: 2,
                launched: 2,
                timed: 2,
                busy: TimeDelta::seconds(240),
            }
        );
        // The window's first instant is inside it.
        assert_eq!(history(&store, "job", minute(10), 50), newest_two);
        assert_eq!(history(&store, "job", base(), 0), LaunchHistory::default());
        assert_eq!(
            history(&store, "job", minute(21), 50),
            LaunchHistory::default()
        );
    }
}
