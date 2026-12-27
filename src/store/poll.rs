//! Only a poll that finds work creates a run. Keep the scheduler's last
//! observation and daily check totals independently of that run's lifetime.

use std::{collections::BTreeMap, sync::LazyLock};

use chrono::{DateTime, NaiveDate, NaiveTime, TimeDelta, Utc};
use eyre::Result;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{AGENT_STARTED, Store, decode_json, encode_time, json_string};
use crate::model::Task;

/// Unlike resource holds, this wait has a known next check time.
pub(crate) const OUTSIDE_WINDOW: &str = "Outside poll window";

#[derive(Default, Clone, Debug, Serialize, Deserialize)]
pub(crate) struct PollState {
    pub fingerprint: String,
    pub next_check_at: Option<DateTime<Utc>>,
    pub last_checked_at: Option<DateTime<Utc>>,
    pub last_result: Option<String>,
    /// Drives the retry backoff; an inconclusive check resets it.
    pub consecutive_errors: u32,
    pub last_error: Option<String>,
    #[serde(default)]
    pub health: PollHealth,
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct PollHealth {
    pub last_conclusive_at: Option<DateTime<Utc>>,
    /// Failed and inconclusive checks since the last conclusive one.
    pub consecutive_failures: u32,
    /// Present only while the task sets `max_poll_unchecked`.
    pub unchecked: Option<Unchecked>,
    /// One incident lasts from the first breach until a conclusive check.
    pub alert: Option<PollAlert>,
}

/// Eligible time without a conclusive check, measured up to `at`. The row is
/// rewritten only when `paused` changes, so after a restart the time since
/// `at` counts exactly when the task could have been checked at the last write.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Unchecked {
    pub at: DateTime<Utc>,
    pub eligible_micros: i64,
    pub paused: bool,
}

impl Unchecked {
    pub(crate) fn eligible(&self, task: &Task, now: DateTime<Utc>) -> TimeDelta {
        let measured = TimeDelta::microseconds(self.eligible_micros);
        if self.paused {
            measured
        } else {
            measured
                .checked_add(&open_time(task, self.at, now))
                .unwrap_or(TimeDelta::MAX)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PollAlert {
    pub reason: AlertReason,
    pub since: DateTime<Utc>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AlertReason {
    #[serde(rename = "consecutive_failures")]
    Failures,
    Unchecked,
}

impl PollHealth {
    pub(crate) fn failing(&self, task: &Task) -> bool {
        task.max_poll_failures
            .is_some_and(|max| self.consecutive_failures >= max.max(1))
    }

    pub(crate) fn overdue(&self, task: &Task, now: DateTime<Utc>) -> bool {
        task.max_poll_unchecked_secs
            .zip(self.unchecked)
            .is_some_and(|(max, unchecked)| {
                let max = i64::try_from(max)
                    .ok()
                    .and_then(TimeDelta::try_seconds)
                    .unwrap_or(TimeDelta::MAX);
                unchecked.eligible(task, now) >= max
            })
    }
}

/// Time between two instants during which automatic checks are allowed.
pub(crate) fn open_time(task: &Task, from: DateTime<Utc>, until: DateTime<Utc>) -> TimeDelta {
    if until <= from {
        return TimeDelta::zero();
    }
    match &task.poll_windows {
        Some(windows) => windows.active_duration(from, until, task.tz()),
        None => until - from,
    }
}

/// `at`, or the next window start when automatic checks are not allowed then.
pub(crate) fn admitted(task: &Task, at: DateTime<Utc>) -> DateTime<Utc> {
    match &task.poll_windows {
        Some(windows) => windows.next_allowed(at, task.tz()),
        None => at,
    }
}

/// Both online and offline status omit the task fingerprint. A running check
/// has consumed its due time; its successor is not scheduled until it ends.
/// An overdue check outside its windows is next due when one opens.
pub(crate) fn polling_json(
    task: &Task,
    state: Option<&PollState>,
    checking: bool,
    waiting: Option<&str>,
    now: DateTime<Utc>,
) -> Value {
    let next = state
        .and_then(|s| s.next_check_at)
        .filter(|_| !checking)
        .map(|at| {
            let allowed = admitted(task, now.max(at));
            if allowed == now { at } else { allowed }
        });
    let health = state.map(|s| s.health).unwrap_or_default();
    json!({
        "interval_secs": task.poll_interval_secs,
        "next_check_at": next,
        "last_checked_at": state.and_then(|s| s.last_checked_at),
        "last_result": state.and_then(|s| s.last_result.as_deref()),
        "consecutive_errors": state.map_or(0, |s| s.consecutive_errors),
        "last_error": state.and_then(|s| s.last_error.as_deref()),
        "last_conclusive_at": health.last_conclusive_at,
        "consecutive_failures": health.consecutive_failures,
        "unchecked_secs": health.unchecked.map(|u| u.eligible(task, now).num_seconds()),
        "health": if health.alert.is_some() {
            "alerting"
        } else if health.consecutive_failures > 0 {
            "failing"
        } else {
            "healthy"
        },
        "alert_reason": health.alert.map(|alert| alert.reason),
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
    fn polling_task(repo: &std::path::Path, extra: &str) -> Task {
        let text = format!(
            "[tasks.job]\nrepo={repo:?}\nbase_branch='main'\nprompt='task'\nenabled=true\n\
             timezone='UTC'\npoll_interval='1m'\nprobe=['exit 10']\n{extra}"
        );
        crate::config::parse(&text)
            .unwrap()
            .tasks
            .remove("job")
            .unwrap()
    }

    #[test]
    fn restart_keeps_backoff_but_not_a_running_check() {
        let dir = tempfile::tempdir().unwrap();
        let task = polling_task(dir.path(), "");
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
            polling_json(&task, states.get("job"), false, Some("paused"), at),
            json!({
                "interval_secs": 60, "next_check_at": at + TimeDelta::minutes(8),
                "last_checked_at": at, "last_result": "error", "consecutive_errors": 3,
                "last_error": "timeout", "last_conclusive_at": null,
                "consecutive_failures": 0, "unchecked_secs": null, "health": "healthy",
                "alert_reason": null, "checking": false, "waiting": "paused",
            })
        );
        assert_eq!(
            polling_json(&task, states.get("job"), true, None, at)["next_check_at"],
            Value::Null
        );
        let writer = Store::open(&path).unwrap();
        writer.delete_poll_state("job").unwrap();
        assert!(reader.poll_states().unwrap().is_empty());
        assert_eq!(reader.poll_stats(at.date_naive()).unwrap()["job"].checks, 1);
    }

    #[test]
    fn offline_status_derives_health_and_the_next_open_window_from_the_saved_row() {
        let dir = tempfile::tempdir().unwrap();
        let task = polling_task(
            dir.path(),
            "poll_windows=[{start='09:00',end='18:00'}]\nmax_poll_unchecked='1h'\nmax_poll_failures=2\n",
        );
        let at = |text: &str| text.parse::<DateTime<Utc>>().unwrap();
        let opened = at("2026-12-01T09:00:00Z");
        let closing = at("2026-12-01T17:59:00Z");
        let state = PollState {
            next_check_at: Some(closing),
            health: PollHealth {
                last_conclusive_at: Some(opened),
                consecutive_failures: 2,
                unchecked: Some(Unchecked {
                    at: closing,
                    eligible_micros: 30_000_000,
                    paused: false,
                }),
                alert: Some(PollAlert {
                    reason: AlertReason::Failures,
                    since: closing,
                }),
            },
            ..Default::default()
        };
        let db = Store::open(&dir.path().join("state.db")).unwrap();
        db.save_poll_state("job", &state).unwrap();
        let saved = db.poll_states().unwrap().remove("job").unwrap();
        assert_eq!(saved.health, state.health);

        // Due and still open: the stored time stands. Closed: the next opening.
        let open = polling_json(&task, Some(&saved), false, None, closing);
        assert_eq!(open["next_check_at"], json!(closing));
        assert_eq!(open["unchecked_secs"], 30);
        let closed = polling_json(&task, Some(&saved), false, None, at("2026-12-01T18:00:00Z"));
        assert_eq!(closed["next_check_at"], json!(at("2026-12-02T09:00:00Z")));
        // Only the minute before the window closed is eligible.
        let morning = at("2026-12-02T09:00:10Z");
        let later = polling_json(&task, Some(&saved), false, None, morning);
        assert_eq!(later["next_check_at"], json!(closing));
        assert_eq!(later["unchecked_secs"], 100);
        assert_eq!(later["last_conclusive_at"], json!(opened));
        assert_eq!(later["consecutive_failures"], 2);
        assert_eq!(later["health"], "alerting");
        assert_eq!(later["alert_reason"], "consecutive_failures");

        let mut paused = saved.clone();
        paused.health.unchecked.as_mut().unwrap().paused = true;
        paused.health.alert = None;
        let held = polling_json(&task, Some(&paused), false, None, morning);
        assert_eq!(held["unchecked_secs"], 30);
        assert_eq!(held["health"], "failing");
        assert_eq!(held["alert_reason"], Value::Null);
        assert!(paused.health.failing(&task));
        assert!(!paused.health.overdue(&task, morning + TimeDelta::days(30)));
        assert!(!saved.health.overdue(&task, at("2026-12-02T09:58:29Z")));
        assert!(saved.health.overdue(&task, at("2026-12-02T09:58:30Z")));

        // A row written before health existed still loads.
        let legacy = json!({
            "fingerprint": "f", "next_check_at": null, "last_checked_at": null,
            "last_result": null, "consecutive_errors": 1, "last_error": null,
        });
        let legacy: PollState = serde_json::from_value(legacy).unwrap();
        assert_eq!(legacy.health, PollHealth::default());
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
            ..LoopState::first(Default::default())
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
