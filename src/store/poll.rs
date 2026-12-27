//! Only a poll that finds work creates a run. Keep the scheduler's last
//! observation and daily check totals independently of that run's lifetime.

use std::{collections::BTreeMap, sync::LazyLock};

use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use eyre::Result;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{AGENT_STARTED, Store, decode_json, encode_time, json_string};

#[derive(Default, Clone, Debug, Serialize, Deserialize)]
pub(crate) struct PollState {
    pub fingerprint: String,
    pub next_check_at: Option<DateTime<Utc>>,
    pub last_checked_at: Option<DateTime<Utc>>,
    pub last_result: Option<String>,
    pub consecutive_errors: u32,
    pub last_error: Option<String>,
}

/// Both online and offline status omit the task fingerprint. A running check
/// has consumed its due time; its successor is not scheduled until it ends.
pub(crate) fn polling_json(
    interval: u64,
    state: Option<&PollState>,
    checking: bool,
    waiting: Option<&str>,
) -> Value {
    let next = if checking {
        None
    } else {
        state.and_then(|s| s.next_check_at)
    };
    json!({
        "interval_secs": interval,
        "next_check_at": next,
        "last_checked_at": state.and_then(|s| s.last_checked_at),
        "last_result": state.and_then(|s| s.last_result.as_deref()),
        "consecutive_errors": state.map_or(0, |s| s.consecutive_errors),
        "last_error": state.and_then(|s| s.last_error.as_deref()),
        "checking": checking,
        "waiting": waiting,
    })
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct PollStats {
    pub checks: u64,
    pub work: u64,
    pub launches: u64,
}

pub(super) fn initialize(conn: &Connection) -> Result<()> {
    conn.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS poll_state (
             task_id TEXT PRIMARY KEY,
             state TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS poll_daily (
             day INTEGER NOT NULL,
             task_id TEXT NOT NULL,
             checks INTEGER NOT NULL,
             work INTEGER NOT NULL,
             PRIMARY KEY (day, task_id)
         );
         CREATE INDEX IF NOT EXISTS idx_runs_polled ON runs (created_at, task_id)
             WHERE polled = 1 AND {AGENT_STARTED};"
    ))?;
    Ok(())
}

fn day_start(day: NaiveDate) -> i64 {
    encode_time(day.and_time(NaiveTime::MIN).and_utc())
}

impl Store {
    pub(super) fn has_polling(&self) -> bool {
        !self.missing_columns.contains(&"polled")
    }

    pub(crate) fn poll_states(&self) -> Result<BTreeMap<String, PollState>> {
        let mut states = BTreeMap::new();
        if self.has_polling() {
            let mut query = self.conn.prepare("SELECT task_id, state FROM poll_state")?;
            let mut rows = query.query([])?;
            while let Some(row) = rows.next()? {
                states.insert(
                    row.get(0)?,
                    decode_json(row.get_ref(1)?.as_str()?, "poll state")?,
                );
            }
        }
        Ok(states)
    }

    pub(crate) fn save_poll_state(&self, id: &str, state: &PollState) -> Result<()> {
        self.conn
            .prepare_cached(
                "INSERT INTO poll_state(task_id, state) VALUES (?1, ?2)
             ON CONFLICT(task_id) DO UPDATE SET state = excluded.state",
            )?
            .execute(params![id, json_string(state, "poll state")?])?;
        Ok(())
    }

    pub(crate) fn delete_poll_state(&self, id: &str) -> Result<()> {
        self.conn
            .prepare_cached("DELETE FROM poll_state WHERE task_id = ?1")?
            .execute([id])?;
        Ok(())
    }

    pub(crate) fn record_poll(&self, id: &str, now: DateTime<Utc>, work: bool) -> Result<()> {
        self.conn.prepare_cached(
            "INSERT INTO poll_daily(day, task_id, checks, work) VALUES (?1, ?2, 1, ?3)
             ON CONFLICT(day, task_id) DO UPDATE SET checks = checks + 1, work = work + excluded.work",
        )?.execute(params![day_start(now.date_naive()), id, work])?;
        Ok(())
    }

    pub(crate) fn poll_stats(&self, since: NaiveDate) -> Result<BTreeMap<String, PollStats>> {
        self.poll_stats_until(since, None)
    }

    /// Count checks in UTC days `[since, until)`. Attribute a launch to the
    /// poll that queued it, excluding unstarted work and extra resume segments.
    pub(crate) fn poll_stats_until(
        &self,
        since: NaiveDate,
        until: Option<NaiveDate>,
    ) -> Result<BTreeMap<String, PollStats>> {
        static QUERY: LazyLock<String> = LazyLock::new(|| {
            format!(
                "SELECT task_id, sum(checks), sum(work), sum(launches) FROM (
                SELECT task_id, checks, work, 0 AS launches FROM poll_daily WHERE day >= ?1 AND day < ?2
                UNION ALL
                SELECT task_id, 0, 0, count(*) FROM runs
                WHERE polled = 1 AND {AGENT_STARTED} AND created_at >= ?1 AND created_at < ?2 GROUP BY task_id
             ) GROUP BY task_id"
            )
        });
        let mut stats = BTreeMap::new();
        if self.has_polling() {
            let mut query = self.conn.prepare_cached(&QUERY)?;
            let mut rows = query.query([day_start(since), until.map_or(i64::MAX, day_start)])?;
            while let Some(row) = rows.next()? {
                stats.insert(
                    row.get(0)?,
                    PollStats {
                        checks: row.get::<_, i64>(1)?.try_into()?,
                        work: row.get::<_, i64>(2)?.try_into()?,
                        launches: row.get::<_, i64>(3)?.try_into()?,
                    },
                );
            }
        }
        Ok(stats)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{LoopState, RunRecord, RunStatus, RunTrigger};
    use crate::store::{
        RunEvent,
        history::HistoryQuery,
        timeline::testing::{launched, run},
    };
    use chrono::TimeDelta;

    #[test]
    fn restart_keeps_backoff_but_not_a_running_check() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let db = Store::open(&path).unwrap();
        let at = DateTime::UNIX_EPOCH;
        let mut state = PollState {
            fingerprint: "first".into(),
            next_check_at: Some(at),
            ..Default::default()
        };
        db.save_poll_state("job", &state).unwrap();
        state.last_checked_at = Some(at);
        state.next_check_at = Some(at + TimeDelta::minutes(8));
        state.last_result = Some("error".into());
        state.last_error = Some("timeout".into());
        state.consecutive_errors = 3;
        db.save_poll_state("job", &state).unwrap();
        db.record_poll("job", at, false).unwrap();
        drop(db);

        let reader = Store::open_readonly(&path).unwrap();
        let states = reader.poll_states().unwrap();
        assert_eq!(states["job"].fingerprint, "first");
        assert_eq!(
            polling_json(60, states.get("job"), false, Some("paused")),
            json!({
                "interval_secs": 60, "next_check_at": at + TimeDelta::minutes(8),
                "last_checked_at": at, "last_result": "error", "consecutive_errors": 3,
                "last_error": "timeout", "checking": false, "waiting": "paused",
            })
        );
        assert_eq!(
            polling_json(60, states.get("job"), true, None)["next_check_at"],
            Value::Null
        );
        let writer = Store::open(&path).unwrap();
        writer.delete_poll_state("job").unwrap();
        assert!(reader.poll_states().unwrap().is_empty());
        assert_eq!(reader.poll_stats(at.date_naive()).unwrap()["job"].checks, 1);
    }

    #[test]
    fn daily_counts_distinguish_work_from_launched_roots() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Store::open(&dir.path().join("state.db")).unwrap();
        let today: DateTime<Utc> = "2026-12-01T00:00:00Z".parse().unwrap();
        let yesterday = today - TimeDelta::microseconds(1);
        db.record_poll("job", yesterday, true).unwrap();
        db.record_poll("job", today, false).unwrap();
        db.record_poll("job", today, true).unwrap();
        db.record_poll("job", today, true).unwrap();
        db.record_poll("idle", today, false).unwrap();
        let mut old = launched("old", "job", yesterday, 20);
        old.polled = true;
        db.save(&old, "done").unwrap();
        let mut queued = run("pending", "job", today, RunStatus::Queued);
        queued.polled = true;
        db.save_event(&queued, "poll found work", RunEvent::PollQueued)
            .unwrap();
        let mut root = launched("root", "job", today, 30);
        root.polled = true;
        db.save(&root, "finished").unwrap();
        db.save(&launched("scheduled", "job", today, 30), "finished")
            .unwrap();
        let mut continuation = launched("continuation", "job", today, 30);
        continuation.loop_state = Some(LoopState {
            iteration: 2,
            parent_run: Some(root.id.clone()),
            limit: Default::default(),
        });
        db.save_event(&continuation, "next", RunEvent::LoopQueued)
            .unwrap();
        let previous = db
            .poll_stats_until(yesterday.date_naive(), Some(today.date_naive()))
            .unwrap();
        assert!(!previous.contains_key("idle"));
        assert_eq!(
            previous["job"],
            PollStats {
                checks: 1,
                work: 1,
                launches: 1
            }
        );
        let counts = db.poll_stats(today.date_naive()).unwrap();
        assert_eq!(
            counts["idle"],
            PollStats {
                checks: 1,
                work: 0,
                launches: 0
            }
        );
        assert_eq!(
            counts["job"],
            PollStats {
                checks: 3,
                work: 2,
                launches: 1
            }
        );
        // A resume clears prompt_submitted for its own segment, not the first launch.
        root.segment = 1;
        root.prompt_submitted = false;
        db.save(&root, "resumed").unwrap();
        assert_eq!(
            db.poll_stats(yesterday.date_naive()).unwrap()["job"],
            PollStats {
                checks: 4,
                work: 3,
                launches: 2
            }
        );
    }

    #[test]
    fn polling_is_a_history_origin_but_not_a_schedule_occurrence() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Store::open(&dir.path().join("state.db")).unwrap();
        let at = DateTime::UNIX_EPOCH;
        let mut pending = run("root", "job", at, RunStatus::Queued);
        let mut legacy = json!(pending);
        legacy.as_object_mut().unwrap().remove("polled");
        assert!(!serde_json::from_value::<RunRecord>(legacy).unwrap().polled);
        pending.polled = true;
        db.save_event(&pending, "poll detected work", RunEvent::PollQueued)
            .unwrap();
        db.save(&run("regular", "other", at, RunStatus::Queued), "queued")
            .unwrap();
        db.set_cursor("job", at).unwrap();
        assert!(
            !db.occurrence_since("job", at - TimeDelta::seconds(1))
                .unwrap()
        );
        assert!(db.freshness_stretch("job", at).unwrap().is_none());
        let root = db.get("root").unwrap().unwrap();
        assert_eq!(
            RunTrigger::from_launch(&root, false, false),
            RunTrigger::Poll
        );
        assert_eq!(
            db.run_comparison("root", None, at)
                .unwrap()
                .unwrap()
                .current
                .trigger,
            RunTrigger::Poll
        );
        let page = db
            .history_page(
                &HistoryQuery {
                    reason: Some("poll_queued".into()),
                    fields: Some(vec!["id".into(), "polled".into()]),
                    limit: 10,
                    ..Default::default()
                },
                |r| Ok(json!(r)),
            )
            .unwrap();
        assert_eq!(page["runs"], json!([{"id":"root", "polled":true}]));
    }
}
