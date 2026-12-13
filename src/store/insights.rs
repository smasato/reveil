//! Run history as the dashboard's Insights tab reads it.

use std::path::PathBuf;

use chrono::{DateTime, Utc};
use eyre::{Context, Result};

use super::{Store, decode_json, decode_opt_time, decode_status, decode_time, encode_time};
use crate::model::{NativeSession, RunStatus};

/// What Insights reads of one run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RunFacts {
    pub task_id: String,
    pub created_at: DateTime<Utc>,
    pub first_started_at: Option<DateTime<Utc>>,
    /// Start of the last segment; a resume overwrites it.
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    pub status: RunStatus,
    /// Whether omp reported a conversation for the run.
    pub agent: bool,
    /// The transcript of that conversation, when omp saved it as a file.
    pub transcript: Option<PathBuf>,
    /// Whether the run waited for a human in `attention`, now or earlier.
    pub asked: bool,
}

impl Store {
    /// The runs recorded at or after `since`, in no particular order.
    pub(crate) fn run_facts(&self, since: DateTime<Utc>) -> Result<Vec<RunFacts>> {
        // A run leaves `attention` by starting another segment or by being
        // stopped, so the audit events of no other run are searched.
        let mut stmt = self
            .conn
            .prepare(
                "SELECT task_id, created_at, first_started_at, started_at, finished_at, status, \
                 native_session, CASE \
                 WHEN status = 'attention' THEN 1 \
                 WHEN segment > 0 OR status IN ('interrupted', 'failed', 'timed_out', 'unknown') \
                 THEN EXISTS (SELECT 1 FROM events WHERE run_id = runs.id \
                 AND json_extract(data, '$.status') = 'attention') \
                 ELSE 0 END \
                 FROM runs WHERE created_at >= ?1",
            )
            .wrap_err("prepare insights query")?;
        let mut rows = stmt
            .query([encode_time(since)])
            .wrap_err("run insights query")?;
        let mut facts = Vec::new();
        while let Some(row) = rows.next().wrap_err("read insights row")? {
            let session = row
                .get::<_, Option<String>>(6)?
                .map(|raw| decode_json::<NativeSession>(&raw, "native_session"))
                .transpose()?;
            facts.push(RunFacts {
                task_id: row.get(0)?,
                created_at: decode_time(row.get(1)?)?,
                first_started_at: decode_opt_time(row.get(2)?)?,
                started_at: decode_opt_time(row.get(3)?)?,
                finished_at: decode_opt_time(row.get(4)?)?,
                status: decode_status(row.get_ref(5)?.as_str()?)?,
                agent: session.is_some(),
                transcript: session
                    .filter(|session| session.agent == "omp" && session.kind == "path")
                    .map(|session| PathBuf::from(session.value)),
                asked: row.get(7)?,
            });
        }
        Ok(facts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::RunRecord;
    use chrono::TimeDelta;
    use std::collections::BTreeMap;

    fn base() -> DateTime<Utc> {
        "2026-10-11T00:00:00Z".parse().unwrap()
    }

    /// A run of the task `id` recorded `minute` minutes after `base` that
    /// never started.
    fn run(id: &str, minute: i64, status: RunStatus) -> RunRecord {
        let at = base() + TimeDelta::minutes(minute);
        RunRecord {
            id: id.into(),
            task_id: id.into(),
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

    fn conversation(kind: &str, value: &str) -> Option<NativeSession> {
        Some(NativeSession {
            source: "reveil:omp".into(),
            agent: "omp".into(),
            kind: kind.into(),
            value: value.into(),
        })
    }

    fn store(dir: &tempfile::TempDir) -> Store {
        Store::open(&dir.path().join("state.sqlite3")).unwrap()
    }

    /// The facts since `base` by task.
    fn facts(store: &Store) -> BTreeMap<String, RunFacts> {
        store
            .run_facts(base())
            .unwrap()
            .into_iter()
            .map(|run| (run.task_id.clone(), run))
            .collect()
    }

    #[test]
    fn a_run_that_waited_for_a_human_is_remembered_whatever_became_of_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        // Asked, was answered in its tab, and went on to succeed.
        let mut answered = run("answered", 0, RunStatus::Attention);
        store.save(&answered, "asked").unwrap();
        answered.segment = 1;
        answered.status = RunStatus::Success;
        store.save(&answered, "finished").unwrap();
        // Asked, and then its tab was closed.
        let mut closed = run("closed", 1, RunStatus::Attention);
        store.save(&closed, "asked").unwrap();
        closed.status = RunStatus::Interrupted;
        store.save(&closed, "tab closed").unwrap();
        store
            .save(&run("waiting", 2, RunStatus::Attention), "asked")
            .unwrap();
        // Stopped, or resumed after a timeout, without ever asking.
        store
            .save(&run("stopped", 3, RunStatus::Interrupted), "interrupted")
            .unwrap();
        let mut resumed = run("resumed", 4, RunStatus::TimedOut);
        store.save(&resumed, "timed out").unwrap();
        resumed.segment = 1;
        resumed.status = RunStatus::Success;
        store.save(&resumed, "finished").unwrap();
        store
            .save(&run("plain", 5, RunStatus::Success), "finished")
            .unwrap();

        let asked: Vec<_> = facts(&store)
            .into_iter()
            .map(|(task, run)| (task, run.asked))
            .collect();
        assert_eq!(
            asked,
            [
                ("answered".to_owned(), true),
                ("closed".to_owned(), true),
                ("plain".to_owned(), false),
                ("resumed".to_owned(), false),
                ("stopped".to_owned(), false),
                ("waiting".to_owned(), true),
            ]
        );
    }

    #[test]
    fn runs_are_read_from_the_given_time_on_with_what_is_known_of_their_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        store
            .save(&run("earlier", -1, RunStatus::Success), "finished")
            .unwrap();
        // Preflight ended this one before omp started.
        let mut spared = run("spared", 0, RunStatus::NoChanges);
        spared.started_at = Some(spared.created_at);
        spared.first_started_at = spared.started_at;
        spared.finished_at = Some(spared.created_at + TimeDelta::seconds(8));
        store.save(&spared, "preflight").unwrap();
        let mut saved = run("saved", 1, RunStatus::Working);
        saved.native_session = conversation("path", "/sessions/saved.jsonl");
        store.save(&saved, "working").unwrap();
        // A conversation that is not a file cannot be read later.
        let mut foreign = run("foreign", 2, RunStatus::Working);
        foreign.native_session = conversation("session", "ses_123");
        store.save(&foreign, "working").unwrap();

        let facts = facts(&store);
        assert_eq!(
            facts.keys().collect::<Vec<_>>(),
            ["foreign", "saved", "spared"]
        );
        let spared = &facts["spared"];
        assert_eq!(spared.created_at, base());
        assert_eq!(spared.first_started_at, Some(base()));
        assert_eq!(
            spared.finished_at.zip(spared.started_at),
            Some((base() + TimeDelta::seconds(8), base()))
        );
        assert_eq!(
            (spared.status, spared.agent, &spared.transcript),
            (RunStatus::NoChanges, false, &None)
        );
        assert_eq!(
            (facts["saved"].agent, facts["saved"].transcript.as_deref()),
            (true, Some(std::path::Path::new("/sessions/saved.jsonl")))
        );
        assert_eq!(
            (facts["foreign"].agent, &facts["foreign"].transcript),
            (true, &None)
        );
    }
}
