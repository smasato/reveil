//! Run history as the periodic reports read it.
//!
//! A report covers a period `[since, until)`. What a run's row cannot tell
//! comes from its events, read once in the order they were saved: when the
//! first result was recorded, what the run was when the period began, which
//! event gave it its current status, and how long it kept its task waiting
//! for a human.

use std::sync::LazyLock;

use chrono::{DateTime, Utc};
use eyre::{Context, Result};
use rusqlite::{Statement, params};

use super::events::KIND;
use super::{
    AGENT_STARTED, RUN_COLUMNS, Store, decode_status, decode_time, encode_time, run_from_row,
};
use crate::model::{RunRecord, RunStatus};

/// Which runs belong to a period.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Scope {
    /// Runs due in the period, in schedule order.
    Scheduled,
    /// Runs that can have reported, ended or spent anything in the period,
    /// in creation order: recorded before its end, and updated since its
    /// start or not finished yet.
    Touched,
}

/// What a run in `attention` waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WaitKind {
    Human,
    Merge,
}

/// A stretch of a run holding its task in `attention`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Wait {
    /// `None` when no event of the wait says what it waits for, as in
    /// records older than those events. It is never guessed.
    pub kind: Option<WaitKind>,
    pub since: DateTime<Utc>,
    /// `None` only while the wait is still open.
    pub until: Option<DateTime<Utc>>,
}

/// The event that gave a run its current status.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Cause {
    /// The event's kind, unless it is a plain state change. Events older
    /// than kinds get theirs from the reason they were saved with.
    pub kind: Option<String>,
    /// The reason recorded with the event.
    pub reason: String,
}

/// What the events of a run say.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Trail {
    /// When the first event that shows the run finished was saved. A resume
    /// clears `finished_at` and the next result replaces it; this stays.
    pub first_result_at: Option<DateTime<Utc>>,
    /// The status the run had when the period began. None for a run
    /// recorded later, and when no period was given.
    pub status_before: Option<RunStatus>,
    pub cause: Option<Cause>,
    /// In order. Only the last one can be open.
    pub waits: Vec<Wait>,
    /// Since when the run has held its task for a human without a break.
    /// None for a run that does not hold it now.
    pub blocked_since: Option<DateTime<Utc>>,
}

/// A run with what its events add to its row.
#[derive(Clone, Debug)]
pub(crate) struct PeriodRun {
    pub run: RunRecord,
    /// Whether omp started, by the criterion of `history --agent-started`.
    pub agent_started: bool,
    pub trail: Trail,
}

/// What a trail reads of each event of a run, oldest first: a few fields,
/// not the whole run that every event holds.
static EVENTS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT at, reason, {KIND}, json_extract(data, '$.status'), \
         json_extract(data, '$.run.released'), json_extract(data, '$.run.segment'), \
         json_extract(data, '$.run.finished_at') IS NOT NULL, \
         json_extract(data, '$.run.started_at') \
         FROM events WHERE run_id = ?1 ORDER BY id"
    )
});

/// Whether a run in `status` that holds its task waits for a human, not for
/// a slot or for its agent.
fn awaits_human(status: RunStatus) -> bool {
    status.blocks_task() && !status.holds_slot() && status != RunStatus::Queued
}

fn close(open: &mut Option<Wait>, waits: &mut Vec<Wait>, at: DateTime<Utc>) {
    if let Some(mut wait) = open.take() {
        wait.until = Some(at.max(wait.since));
        waits.push(wait);
    }
}

impl Trail {
    /// Read the events of `run` from `events`, a statement of [`EVENTS`].
    /// `before` is when the period begins.
    fn read(
        events: &mut Statement<'_>,
        run: &RunRecord,
        before: Option<DateTime<Utc>>,
    ) -> Result<Self> {
        let segment = i64::from(run.segment);
        let mut rows = events.query([run.id.as_str()])?;
        let mut trail = Self::default();
        let mut open: Option<Wait> = None;
        let mut last_segment: Option<i64> = None;
        let mut in_outcome = false;
        while let Some(row) = rows.next()? {
            let at = decode_time(row.get(0)?)?;
            if trail.first_result_at.is_none() && row.get::<_, bool>(6)? {
                trail.first_result_at = Some(at);
            }
            // A note changes no state.
            let Some(status) = row.get_ref(3)?.as_str_or_null()? else {
                continue;
            };
            let status = decode_status(status)?;
            let event_segment: Option<i64> = row.get(5)?;
            // An event saved late for an earlier segment says nothing of
            // the current one.
            if event_segment < last_segment {
                continue;
            }
            let new_segment = event_segment > last_segment;
            last_segment = event_segment;
            // A resume takes its slot at started_at, before saving the event.
            // The same interval should not count as execution and as waiting.
            let wait_end = if new_segment
                && let Some(wait) = open
                && let Some(start) = row.get_ref(7)?.as_str_or_null()?
            {
                let start = start.parse::<DateTime<Utc>>()?;
                if start >= wait.since {
                    start.min(at)
                } else {
                    at
                }
            } else {
                at
            };
            if before.is_some_and(|before| at < before) {
                trail.status_before = Some(status);
            }

            let kind = row.get_ref(2)?.as_str_or_null()?;
            let held = row.get::<_, Option<bool>>(4)? == Some(false);
            if status == RunStatus::Attention && held {
                let asks = match kind {
                    Some("human_wait" | "pr_closed") => Some(WaitKind::Human),
                    Some("merge_wait" | "pr_reopened") => Some(WaitKind::Merge),
                    _ => None,
                };
                // The same wait goes on until an event says that the run
                // now waits for something else.
                if open.is_none_or(|wait| new_segment || asks.is_some() && asks != wait.kind) {
                    close(&mut open, &mut trail.waits, wait_end);
                    open = Some(Wait {
                        kind: asks,
                        since: at,
                        until: None,
                    });
                }
            } else {
                close(&mut open, &mut trail.waits, wait_end);
            }
            if held && awaits_human(status) {
                trail.blocked_since.get_or_insert(at);
            } else {
                trail.blocked_since = None;
            }

            // The first event of the current outcome says what caused it.
            // The cleanup snapshots that follow do not.
            if event_segment == Some(segment) && status == run.status {
                if !in_outcome {
                    in_outcome = true;
                    trail.cause = Some(Cause {
                        kind: kind.filter(|kind| *kind != "state").map(str::to_owned),
                        reason: row.get(1)?,
                    });
                }
            } else {
                in_outcome = false;
                trail.cause = None;
            }
        }
        // The row decides where it and the last event read disagree.
        if run.status == RunStatus::Attention && !run.released {
            trail.waits.extend(open);
        } else {
            close(&mut open, &mut trail.waits, run.updated_at);
        }
        if run.released || !awaits_human(run.status) {
            trail.blocked_since = None;
        }
        Ok(trail)
    }
}

impl Store {
    /// The runs of `scope` in `[since, until)` with what their events say,
    /// read from one snapshot of the store. Only those runs' events are
    /// read, each through the index on its run.
    pub(crate) fn period_runs(
        &self,
        scope: Scope,
        since: DateTime<Utc>,
        until: DateTime<Utc>,
    ) -> Result<Vec<PeriodRun>> {
        let (condition, order) = match scope {
            Scope::Scheduled => ("scheduled_at >= ?1 AND scheduled_at < ?2", "scheduled_at"),
            Scope::Touched => (
                "created_at < ?2 AND (updated_at >= ?1 OR finished_at IS NULL)",
                "created_at",
            ),
        };
        // One snapshot, so that no run row disagrees with its events.
        let snapshot = self
            .conn
            .unchecked_transaction()
            .wrap_err("begin period snapshot")?;
        let mut runs = snapshot
            .prepare(&format!(
                "SELECT {}, {AGENT_STARTED} FROM runs WHERE {condition} ORDER BY {order}, rowid",
                self.run_projection()
            ))
            .wrap_err("prepare period query")?;
        let mut events = snapshot
            .prepare(EVENTS.as_str())
            .wrap_err("prepare period events query")?;
        let mut rows = runs
            .query(params![encode_time(since), encode_time(until)])
            .wrap_err("run period query")?;
        let mut found = Vec::new();
        while let Some(row) = rows.next().wrap_err("read period row")? {
            let run = run_from_row(row)?;
            let agent_started: bool = row.get(RUN_COLUMNS.len())?;
            let trail = Trail::read(&mut events, &run, Some(since))
                .wrap_err_with(|| format!("read events of run {}", run.id))?;
            found.push(PeriodRun {
                run,
                agent_started,
                trail,
            });
        }
        Ok(found)
    }

    /// What the events of `run` say, for a run read some other way.
    pub(crate) fn trail(&self, run: &RunRecord) -> Result<Trail> {
        let mut events = self
            .conn
            .prepare_cached(EVENTS.as_str())
            .wrap_err("prepare run events query")?;
        Trail::read(&mut events, run, None)
            .wrap_err_with(|| format!("read events of run {}", run.id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::RunEvent;
    use crate::store::history::{HistoryQuery, TimeField};
    use crate::store::timeline::testing::{launched, run};
    use chrono::TimeDelta;
    use serde_json::json;
    use std::collections::BTreeMap;

    fn minute(minute: i64) -> DateTime<Utc> {
        "2026-10-11T00:00:00Z".parse::<DateTime<Utc>>().unwrap() + TimeDelta::minutes(minute)
    }

    fn store(dir: &tempfile::TempDir) -> Store {
        Store::open(&dir.path().join("state.sqlite3")).unwrap()
    }

    /// What the events of every run touched in the hour after `minute(0)`
    /// say, by run.
    fn trails(store: &Store) -> BTreeMap<String, Trail> {
        store
            .period_runs(Scope::Touched, minute(0), minute(60))
            .unwrap()
            .into_iter()
            .map(|found| (found.run.id, found.trail))
            .collect()
    }

    fn ids(store: &Store, scope: Scope) -> Vec<String> {
        store
            .period_runs(scope, minute(0), minute(60))
            .unwrap()
            .into_iter()
            .map(|found| found.run.id)
            .collect()
    }

    #[test]
    fn a_resume_keeps_the_first_result_and_the_status_the_period_began_with() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let mut asked = run("asked", "job", minute(0), RunStatus::Queued);
        asked.released = false;
        store.save(&asked, "queued").unwrap();
        // The first report asks for a human.
        asked.status = RunStatus::Attention;
        asked.finished_at = Some(minute(10));
        asked.updated_at = minute(10);
        store
            .save_event(&asked, "reported", RunEvent::HumanWait)
            .unwrap();
        // The answer resumes the run, which then reports a change.
        asked.status = RunStatus::Working;
        asked.segment = 1;
        asked.finished_at = None;
        asked.updated_at = minute(20);
        store.save(&asked, "resumed").unwrap();
        asked.status = RunStatus::Success;
        asked.finished_at = Some(minute(30));
        asked.updated_at = minute(30);
        store
            .save_event(&asked, "reported again", RunEvent::AgentResult)
            .unwrap();
        asked.updated_at = minute(31);
        store.save(&asked, "tab closed").unwrap();

        let found = store
            .period_runs(Scope::Touched, minute(15), minute(40))
            .unwrap();
        assert_eq!(found.len(), 1);
        let found = &found[0];
        // A later segment proves that omp started.
        assert!(found.agent_started);
        assert_eq!(
            found.trail,
            Trail {
                first_result_at: Some(minute(10)),
                status_before: Some(RunStatus::Attention),
                cause: Some(Cause {
                    kind: Some("agent_result".into()),
                    reason: "reported again".into(),
                }),
                waits: vec![Wait {
                    kind: Some(WaitKind::Human),
                    since: minute(10),
                    until: Some(minute(20)),
                }],
                blocked_since: None,
            }
        );

        // `reveil history --time-field first_result_at` dates it the same.
        let query = HistoryQuery {
            time_field: TimeField::FirstResultAt,
            limit: 10,
            ..HistoryQuery::default()
        };
        let page = store
            .history_page(&query, |run| Ok(serde_json::to_value(run)?))
            .unwrap();
        assert_eq!(page["runs"][0]["first_result_at"], json!(minute(10)));
    }

    #[test]
    fn a_wait_ends_when_the_run_moves_on_or_lets_go_and_names_only_what_an_event_named() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        // Waits for its merge, sees the pull request closed, and is cleared.
        let mut pull = run("pull", "job", minute(0), RunStatus::Attention);
        pull.released = false;
        pull.finished_at = Some(minute(0));
        store
            .save_event(&pull, "reported", RunEvent::MergeWait)
            .unwrap();
        pull.updated_at = minute(10);
        store
            .save_event(&pull, "closed", RunEvent::PrClosed)
            .unwrap();
        pull.updated_at = minute(25);
        pull.released = true;
        store.save(&pull, "cleared").unwrap();
        // No event says what this one waits for, and it still does.
        let mut plain = run("plain", "job", minute(5), RunStatus::Attention);
        plain.released = false;
        store.save(&plain, "asked").unwrap();
        plain.updated_at = minute(6);
        store.save(&plain, "still asking").unwrap();
        // Holds its task for a human, but asked nothing.
        let mut broken = run("broken", "job", minute(7), RunStatus::Failed);
        broken.released = false;
        store.save(&broken, "failed").unwrap();

        let found = trails(&store);
        assert_eq!(
            found["pull"].waits,
            [
                Wait {
                    kind: Some(WaitKind::Merge),
                    since: minute(0),
                    until: Some(minute(10)),
                },
                Wait {
                    kind: Some(WaitKind::Human),
                    since: minute(10),
                    until: Some(minute(25)),
                },
            ]
        );
        assert_eq!(found["pull"].blocked_since, None);
        assert_eq!(
            found["plain"].waits,
            [Wait {
                kind: None,
                since: minute(5),
                until: None,
            }]
        );
        assert_eq!(found["plain"].blocked_since, Some(minute(5)));
        assert!(found["broken"].waits.is_empty());
        assert_eq!(found["broken"].blocked_since, Some(minute(7)));
        // A run read some other way has the same trail, without a period.
        let tracked = store.get("plain").unwrap().unwrap();
        assert_eq!(store.trail(&tracked).unwrap(), found["plain"]);
    }

    #[test]
    fn a_period_takes_runs_by_when_they_were_due_or_by_whether_they_could_act_in_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        for (id, at) in [("before", -1), ("first", 0), ("inside", 30), ("end", 60)] {
            store
                .save(&launched(id, "job", minute(at), 20), "finished")
                .unwrap();
        }
        // Due long before the period and not finished yet.
        let working = run("working", "job", minute(-600), RunStatus::Working);
        store.save(&working, "working").unwrap();
        // Due before the period, reported in it.
        let mut late = launched("late", "job", minute(-30), 20);
        late.finished_at = Some(minute(5));
        late.updated_at = minute(5);
        store.save(&late, "finished").unwrap();

        // The start belongs to the period, the end does not.
        assert_eq!(ids(&store, Scope::Scheduled), ["first", "inside"]);
        assert_eq!(
            ids(&store, Scope::Touched),
            ["working", "late", "first", "inside"]
        );
    }

    #[test]
    fn the_cause_is_the_first_event_of_the_current_outcome_by_kind_or_by_its_old_wording() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let stopped = "preflight reported nothing to do; omp not started";
        let mut spared = run("spared", "job", minute(0), RunStatus::NoChanges);
        store
            .save_event(&spared, stopped, RunEvent::PreflightEmpty)
            .unwrap();
        spared.updated_at = minute(1);
        store.save(&spared, "worktree cleanup finished").unwrap();
        // Saved before events had a kind.
        store
            .save(&run("old", "job", minute(2), RunStatus::NoChanges), stopped)
            .unwrap();
        store
            .save(
                &run("gap", "job", minute(3), RunStatus::Missed),
                "missed recurrence interval",
            )
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE events SET data = json_remove(data, '$.version', '$.kind') \
                 WHERE run_id IN ('old', 'gap')",
                [],
            )
            .unwrap();
        // The outcome of an earlier segment is not the current one.
        let mut resumed = run("resumed", "job", minute(4), RunStatus::NoChanges);
        store
            .save_event(&resumed, "reported", RunEvent::AgentNoChanges)
            .unwrap();
        resumed.segment = 1;
        resumed.status = RunStatus::Failed;
        resumed.updated_at = minute(9);
        store.save(&resumed, "agent exited").unwrap();

        let found = trails(&store);
        let cause = |id: &str| {
            let cause = found[id].cause.clone().unwrap();
            (cause.kind, cause.reason)
        };
        assert_eq!(
            cause("spared"),
            (Some("preflight_empty".to_owned()), stopped.to_owned())
        );
        assert_eq!(
            cause("old"),
            (Some("preflight_empty".to_owned()), stopped.to_owned())
        );
        assert_eq!(
            cause("gap"),
            (None, "missed recurrence interval".to_owned())
        );
        assert_eq!(cause("resumed"), (None, "agent exited".to_owned()));
    }
}
