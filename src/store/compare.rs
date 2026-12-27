//! The stored evidence for comparing two occurrences of one task.

use std::{path::Path, sync::LazyLock};

use chrono::{DateTime, Utc};
use eyre::Result;
use rusqlite::{Connection, params};

use super::events::{FOLLOW_UP_KIND, KIND, LOOP_KIND, POLL_KIND, PULLED_KIND, RunEvent};
use super::{Store, decode_json, decode_status, decode_time, encode_status, encode_time};
use crate::model::{ModelSettings, RunRecord, RunStatus, RunTrigger};

/// Keep a small window on either side of the selection, not the task's full history.
const NEIGHBORS: usize = 5;

#[derive(Clone)]
pub(crate) struct Choice {
    pub id: String,
    pub created_at: DateTime<Utc>,
    pub status: RunStatus,
    position: (i64, i64),
}

pub(crate) struct RequestedSettings {
    pub values: ModelSettings,
    /// An older one-off has recorded intent even if no launch was recorded.
    pub queued: bool,
}

pub(crate) struct Member {
    pub run: RunRecord,
    pub settings: Option<RequestedSettings>,
    pub trigger: RunTrigger,
    pub trigger_reason: Option<String>,
    pub outcome_reason: Option<String>,
    pub elapsed_secs: Option<u64>,
    pub base_sha: Option<String>,
}

impl Member {
    pub(crate) fn transcript(&self) -> Option<&Path> {
        let native = self.run.native_session.as_ref()?;
        (native.agent == "omp" && native.kind == "path" && !native.value.is_empty())
            .then(|| Path::new(&native.value))
    }
}

pub(crate) struct Comparison {
    pub current: Member,
    pub other: Option<Member>,
    /// Retained even if the selected run has disappeared.
    pub selection: Option<Choice>,
    pub choices: Vec<Choice>,
    pub newer: Option<Choice>,
    pub older: Option<Choice>,
}

fn adjacent(
    conn: &Connection,
    run: &RunRecord,
    (created_at, rowid): (i64, i64),
    older: bool,
    limit: usize,
) -> Result<Vec<Choice>> {
    let (direction, order) = if older { ("<", "DESC") } else { (">", "ASC") };
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT id, created_at, rowid, status FROM runs \
         WHERE task_id = ?1 AND id != ?2 AND (created_at, rowid) {direction} (?3, ?4) \
         ORDER BY created_at {order}, rowid {order} LIMIT ?5"
    ))?;
    let mut rows = stmt.query(params![
        run.task_id,
        run.id,
        created_at,
        rowid,
        limit as i64
    ])?;
    let mut choices = Vec::new();
    while let Some(row) = rows.next()? {
        let at = row.get(1)?;
        choices.push(Choice {
            id: row.get(0)?,
            created_at: decode_time(at)?,
            status: decode_status(row.get_ref(3)?.as_str()?)?,
            position: (at, row.get(2)?),
        });
    }
    Ok(choices)
}

// A cleanup (or tab closure) can leave the same outcome but a different
// audit reason. Read the event that recorded the outcome of this segment.
static AUDIT: LazyLock<String> = LazyLock::new(|| {
    format!(
        "WITH origin AS MATERIALIZED (\
        SELECT reason, json_extract(data, '$.status') AS status, \
               json_extract(data, '$.settings') AS settings \
        FROM events WHERE run_id = ?1 ORDER BY id LIMIT 1\
     ), source_event AS MATERIALIZED (\
        SELECT {KIND} AS kind, reason FROM events WHERE run_id = ?1 \
             AND {KIND} IN ('{PULLED_KIND}', '{FOLLOW_UP_KIND}', '{LOOP_KIND}', '{POLL_KIND}') ORDER BY id LIMIT 1\
     ) SELECT (SELECT kind FROM source_event), \
              COALESCE((SELECT reason FROM source_event), (SELECT reason FROM origin WHERE status = 'queued')), \
              (SELECT reason FROM events WHERE run_id = ?1 \
                  AND json_extract(data, '$.status') = ?2 \
                  AND COALESCE(json_extract(data, '$.run.segment'), 0) = ?3 ORDER BY id LIMIT 1), \
              (SELECT json_extract(data, '$.settings') FROM events WHERE run_id = ?1 \
                  AND json_extract(data, '$.version') = 1 \
                  AND json_extract(data, '$.kind') = 'agent_launch_requested' ORDER BY id LIMIT 1), \
              (SELECT settings FROM origin WHERE ?4), \
              (SELECT json_extract(data, '$.base_sha') FROM events WHERE run_id = ?1 \
                  AND json_extract(data, '$.version') = 1 \
                  AND json_extract(data, '$.kind') IN ('worktree_prepared', 'inputs') \
                  AND json_type(data, '$.base_sha') = 'text' ORDER BY id LIMIT 1)"
    )
});

struct Audit {
    trigger: Option<String>,
    trigger_reason: Option<String>,
    outcome_reason: Option<String>,
    launch: Option<String>,
    queued: Option<String>,
    base_sha: Option<String>,
}

fn member(store: &Store, run: RunRecord, now: DateTime<Utc>) -> Result<Member> {
    let outcome = matches!(
        run.status,
        RunStatus::Skipped | RunStatus::Missed | RunStatus::Cancelled | RunStatus::NoChanges
    )
    .then(|| encode_status(run.status))
    .transpose()?;
    let audit = store.conn.prepare_cached(&AUDIT)?.query_row(
        params![run.id, outcome, i64::from(run.segment), run.manual],
        |row| {
            Ok(Audit {
                trigger: row.get(0)?,
                trigger_reason: row.get(1)?,
                outcome_reason: row.get(2)?,
                launch: row.get(3)?,
                queued: row.get(4)?,
                base_sha: row.get(5)?,
            })
        },
    )?;
    let queued_only = audit.launch.is_none();
    let settings = audit
        .launch
        .or(audit.queued)
        .map(|raw| -> Result<_> {
            Ok(RequestedSettings {
                values: decode_json(&raw, "requested model settings")?,
                queued: queued_only,
            })
        })
        .transpose()?;
    let elapsed_secs = if run.first_started_at.or(run.started_at).is_some() {
        Some(store.execution_time(&run, now)?.num_seconds() as u64)
    } else {
        None
    };
    Ok(Member {
        trigger: RunEvent::trigger_from_kind(audit.trigger.as_deref())
            .unwrap_or_else(|| RunTrigger::from_run_flags(run.manual, run.rescheduled, run.polled)),
        trigger_reason: audit.trigger_reason,
        outcome_reason: audit.outcome_reason,
        settings,
        elapsed_secs,
        base_sha: audit.base_sha,
        run,
    })
}

impl Store {
    /// Read the pair and its choices from one SQLite snapshot. When no choice
    /// has been made, use the immediate predecessor, or the nearest newer run
    /// if this is the earliest record. Row order breaks equal creation times.
    pub(crate) fn run_comparison(
        &self,
        id: &str,
        selected: Option<Choice>,
        now: DateTime<Utc>,
    ) -> Result<Option<Comparison>> {
        let tx = self.conn.unchecked_transaction()?;
        let Some(run) = self.get(id)? else {
            return Ok(None);
        };
        let selection = match selected {
            Some(choice) => Some(choice),
            None => {
                let rowid = tx.query_row("SELECT rowid FROM runs WHERE id = ?1", [id], |row| {
                    row.get(0)
                })?;
                let position = (encode_time(run.created_at), rowid);
                match adjacent(&tx, &run, position, true, 1)?.pop() {
                    Some(choice) => Some(choice),
                    None => adjacent(&tx, &run, position, false, 1)?.pop(),
                }
            }
        };
        let mut choices = Vec::new();
        let mut other = None;
        let mut newer = None;
        let mut older = None;
        if let Some(choice) = &selection {
            choices = adjacent(&tx, &run, choice.position, false, NEIGHBORS + 1)?;
            if choices.len() > NEIGHBORS {
                newer = choices.pop();
            }
            choices.reverse();
            if choice.id != id
                && let Some(peer) = self
                    .get(&choice.id)?
                    .filter(|peer| peer.task_id == run.task_id)
            {
                choices.push(Choice {
                    status: peer.status,
                    ..choice.clone()
                });
                other = Some(member(self, peer, now)?);
            }
            let mut earlier = adjacent(&tx, &run, choice.position, true, NEIGHBORS + 1)?;
            if earlier.len() > NEIGHBORS {
                older = earlier.pop();
            }
            choices.extend(earlier);
        }
        let current = member(self, run, now)?;
        tx.commit()?;
        Ok(Some(Comparison {
            current,
            other,
            selection,
            choices,
            newer,
            older,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::timeline::testing::run;
    use chrono::TimeDelta;
    use serde_json::json;

    #[test]
    fn a_prior_run_wins_at_equal_times_and_a_deleted_choice_is_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("state.db")).unwrap();
        let at = DateTime::UNIX_EPOCH;
        for (id, task) in [
            ("first", "job"),
            ("different", "other"),
            ("current", "job"),
            ("later", "job"),
        ] {
            store
                .save(&run(id, task, at, RunStatus::Skipped), "skipped")
                .unwrap();
        }
        let page = store.run_comparison("current", None, at).unwrap().unwrap();
        assert_eq!(page.other.unwrap().run.id, "first");
        assert_eq!(
            page.choices
                .iter()
                .map(|choice| choice.id.as_str())
                .collect::<Vec<_>>(),
            ["later", "first"]
        );
        let oldest = store.run_comparison("first", None, at).unwrap().unwrap();
        assert_eq!(oldest.other.unwrap().run.id, "current");

        store
            .conn
            .execute("DELETE FROM events WHERE run_id = 'first'", [])
            .unwrap();
        store
            .conn
            .execute("DELETE FROM runs WHERE id = 'first'", [])
            .unwrap();
        let page = store
            .run_comparison("current", page.selection, at)
            .unwrap()
            .unwrap();
        assert!(page.other.is_none());
        assert_eq!(page.selection.unwrap().id, "first");
        assert_eq!(page.choices[0].id, "later");
        assert!(store.run_comparison("first", None, at).unwrap().is_none());
    }

    #[test]
    fn the_choices_reach_both_sides_of_a_long_history() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("state.db")).unwrap();
        let at = DateTime::UNIX_EPOCH;
        for index in 0..20 {
            let id = format!("run-{index:02}");
            store
                .save(
                    &run(
                        &id,
                        "job",
                        at + TimeDelta::seconds(index),
                        RunStatus::Skipped,
                    ),
                    "skipped",
                )
                .unwrap();
        }
        let mut page = store.run_comparison("run-19", None, at).unwrap().unwrap();
        assert_eq!(page.other.as_ref().unwrap().run.id, "run-18");
        while let Some(older) = page.older.take() {
            assert!(page.choices.len() <= NEIGHBORS * 2 + 1);
            page = store
                .run_comparison("run-19", Some(older), at)
                .unwrap()
                .unwrap();
        }
        assert!(page.choices.iter().any(|choice| choice.id == "run-00"));
        let mut previous = page.selection.as_ref().unwrap().created_at;
        while let Some(newer) = page.newer.take() {
            assert!(newer.created_at > previous);
            previous = newer.created_at;
            page = store
                .run_comparison("run-19", Some(newer), at)
                .unwrap()
                .unwrap();
        }
        assert!(page.choices.iter().any(|choice| choice.id == "run-18"));
    }

    #[test]
    fn recorded_defaults_and_queued_overrides_are_distinct_from_unknown_settings() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("state.db")).unwrap();
        let at = DateTime::UNIX_EPOCH;
        let guard = serde_json::from_value(json!({"repo": "digest"})).unwrap();
        let defaults = ModelSettings::default();
        let one_off = ModelSettings {
            model: Some("provider/old".into()),
            thinking: Some("high".into()),
        };
        let mut queued = run("one-off", "job", at, RunStatus::Queued);
        queued.manual = true;
        store
            .save_event(
                &queued,
                "accepted manual request",
                RunEvent::ManualQueued {
                    guard: &guard,
                    settings: Some(&one_off),
                },
            )
            .unwrap();
        queued.status = RunStatus::Skipped;
        store
            .save_event(&queued, "inputs were stale", RunEvent::PreflightFailed)
            .unwrap();
        store.save(&queued, "cleaned up later").unwrap();

        let old = run("old", "job", at, RunStatus::Success);
        store
            .save(&old, "completed before launch settings were recorded")
            .unwrap();
        let fresh = run("fresh", "job", at, RunStatus::Starting);
        store.save(&fresh, "scheduled").unwrap();
        store
            .save_event(
                &fresh,
                "prepared",
                RunEvent::WorktreePrepared { base_sha: "abc123" },
            )
            .unwrap();
        store
            .save_event(
                &fresh,
                "requested",
                RunEvent::AgentLaunchRequested {
                    settings: &defaults,
                },
            )
            .unwrap();

        let fresh = store.run_comparison("fresh", None, at).unwrap().unwrap();
        let recorded = fresh.current.settings.unwrap();
        assert_eq!(recorded.values, defaults);
        assert!(!recorded.queued);
        assert_eq!(fresh.current.base_sha.as_deref(), Some("abc123"));
        assert!(fresh.other.unwrap().settings.is_none());

        let queued = store
            .run_comparison("one-off", None, at)
            .unwrap()
            .unwrap()
            .current;
        assert_eq!(queued.outcome_reason.as_deref(), Some("inputs were stale"));
        assert_eq!(queued.trigger, RunTrigger::Manual);
        let settings = queued.settings.unwrap();
        assert!(settings.queued);
        assert_eq!(settings.values, one_off);
    }
}
