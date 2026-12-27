//! Run history as the dashboard's Insights tab reads it.

use std::path::PathBuf;

use chrono::{DateTime, Utc};
use eyre::{Context, Result};
use rusqlite::Statement;

use super::events::{KIND, RunEvent};
use super::{Store, decode_json, decode_opt_time, decode_status, decode_time, encode_time};
use crate::model::{NativeSession, RunStatus, RunTrigger};

/// The reasons Insights breaks out of the no-change and skipped outcomes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OutcomeReason {
    PreflightEmpty,
    PreflightUnchanged,
    SourcesUnchanged,
    UsageDeferred,
    EarlyCovered,
    TaskLocked,
    BudgetExceeded,
    StartDeadlineExceeded,
    AgentNoChanges,
    UnclassifiedNoChanges,
}

impl OutcomeReason {
    pub(crate) const ALL: [Self; 10] = [
        Self::PreflightEmpty,
        Self::PreflightUnchanged,
        Self::SourcesUnchanged,
        Self::UsageDeferred,
        Self::EarlyCovered,
        Self::TaskLocked,
        Self::BudgetExceeded,
        Self::StartDeadlineExceeded,
        Self::AgentNoChanges,
        Self::UnclassifiedNoChanges,
    ];

    /// The name the reason's event records as its `kind`. No event records
    /// an unclassified outcome.
    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::PreflightEmpty => "preflight_empty",
            Self::PreflightUnchanged => "preflight_unchanged",
            Self::SourcesUnchanged => "sources_unchanged",
            Self::UsageDeferred => "usage_deferred",
            Self::EarlyCovered => "early_covered",
            Self::TaskLocked => "task_locked",
            Self::BudgetExceeded => "budget_exceeded",
            Self::StartDeadlineExceeded => "start_deadline_exceeded",
            Self::AgentNoChanges => "agent_no_changes",
            Self::UnclassifiedNoChanges => "unclassified_no_changes",
        }
    }

    /// The status of a run that ended for this reason.
    fn status(self) -> RunStatus {
        match self {
            Self::UsageDeferred
            | Self::EarlyCovered
            | Self::TaskLocked
            | Self::BudgetExceeded
            | Self::StartDeadlineExceeded => RunStatus::Skipped,
            Self::PreflightEmpty
            | Self::PreflightUnchanged
            | Self::SourcesUnchanged
            | Self::AgentNoChanges
            | Self::UnclassifiedNoChanges => RunStatus::NoChanges,
        }
    }

    fn from_event(status: RunStatus, kind: Option<&str>) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|reason| reason.status() == status && Some(reason.key()) == kind)
            // A run without changes has a reason, recorded or not.
            .or((status == RunStatus::NoChanges).then_some(Self::UnclassifiedNoChanges))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WaitKind {
    Human,
    Merge,
    /// A historical PR report without evidence of what would release it.
    Unclassified,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Wait {
    pub kind: WaitKind,
    pub since: DateTime<Utc>,
    /// `None` only while the wait is still open.
    pub until: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReviewBlock {
    pub run_id: String,
    pub since: DateTime<Utc>,
}

/// What Insights reads of one run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RunFacts {
    pub id: String,
    pub task_id: String,
    pub created_at: DateTime<Utc>,
    pub first_started_at: Option<DateTime<Utc>>,
    /// Start of the last segment; a resume overwrites it.
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    pub status: RunStatus,
    pub reason: Option<OutcomeReason>,
    /// Whether omp reported a conversation for the run.
    pub agent: bool,
    /// The transcript of that conversation, when omp saved it as a file.
    pub transcript: Option<PathBuf>,
    pub waits: Vec<Wait>,
    /// A run that still holds its task while awaiting a decision or recovery.
    pub review_block: Option<ReviewBlock>,
    /// Whether a finished follow-up resolved its check. No value for other
    /// runs or for follow-ups not yet finished.
    pub follow_up: Option<bool>,
}

impl RunFacts {
    pub(crate) fn asked(&self) -> bool {
        self.waits.iter().any(|wait| wait.kind == WaitKind::Human)
    }
}

fn review_status(status: &str) -> bool {
    matches!(
        status,
        "attention" | "interrupted" | "failed" | "timed_out" | "unknown"
    )
}

struct Snapshot<'a> {
    at: DateTime<Utc>,
    status: &'a str,
    kind: Option<&'a str>,
    released: Option<bool>,
    segment: Option<i64>,
    stamp: Option<&'a str>,
    possible_merge: bool,
}

#[derive(Default)]
struct Waits {
    closed: Vec<Wait>,
    open: Option<Wait>,
    // Remember the last report across a resume: an advisor turn can restore
    // the same report without producing a new result.
    segment: Option<i64>,
    stamp: Option<String>,
}

impl Waits {
    fn close(&mut self, at: DateTime<Utc>) {
        if let Some(mut wait) = self.open.take() {
            wait.until = Some(at.max(wait.since));
            self.closed.push(wait);
        }
    }

    /// False for a PR observation of a different report or segment.
    fn observe(&mut self, event: &Snapshot<'_>) -> bool {
        let waiting = event.status == "attention" && event.released == Some(false);
        let same_stamp = event.stamp == self.stamp.as_deref();
        let same_wait = self.open.is_some() && event.segment == self.segment && same_stamp;
        let pr_observation = matches!(event.kind, Some("pr_closed" | "pr_reopened"));
        if pr_observation && !(waiting && same_wait && event.stamp.is_some()) {
            return false;
        }
        if !waiting {
            self.close(event.at);
            return true;
        }

        let kind = match event.kind {
            Some("human_wait" | "pr_closed") => WaitKind::Human,
            Some("merge_wait" | "pr_reopened") => WaitKind::Merge,
            _ if same_wait => self.open.unwrap().kind,
            _ if event.possible_merge => {
                if same_stamp && event.stamp.is_some() && event.kind != Some("agent_result") {
                    self.closed
                        .last()
                        .map_or(WaitKind::Unclassified, |wait| wait.kind)
                } else {
                    WaitKind::Unclassified
                }
            }
            _ => WaitKind::Human,
        };
        if !same_wait || self.open.is_some_and(|wait| wait.kind != kind) {
            self.close(event.at);
            self.open = Some(Wait {
                kind,
                since: event.at,
                until: None,
            });
            self.segment = event.segment;
            if !same_stamp {
                self.stamp = event.stamp.map(str::to_owned);
            }
        }
        true
    }
}

#[derive(Default)]
struct History {
    waits: Waits,
    block_since: Option<DateTime<Utc>>,
    reason: Option<OutcomeReason>,
    trigger: Option<RunTrigger>,
    resolved: bool,
}

impl History {
    fn read(
        stmt: &mut Statement<'_>,
        id: &str,
        status: RunStatus,
        status_name: &str,
        segment: i64,
    ) -> Result<Self> {
        let mut rows = stmt.query([id])?;
        let mut history = Self::default();
        let mut last_segment = None;
        let mut matches_outcome = false;
        let mut reported = false;
        while let Some(row) = rows.next()? {
            let kind = row.get_ref(1)?.as_str_or_null()?;
            history.trigger = history
                .trigger
                .or_else(|| RunEvent::trigger_from_kind(kind));
            let Some(event_status) = row.get_ref(2)?.as_str_or_null()? else {
                if history.trigger == Some(RunTrigger::FollowUp)
                    && reported
                    && kind == Some("note")
                    && row.get::<_, bool>(7)?
                {
                    history.resolved = true;
                }
                continue;
            };
            let event_segment: Option<i64> = row.get(4)?;
            if event_segment < last_segment {
                continue;
            }
            last_segment = event_segment;
            let artifact = row.get_ref(6)?.as_str_or_null()?;
            let event = Snapshot {
                at: decode_time(row.get(0)?)?,
                status: event_status,
                kind,
                released: row.get(3)?,
                segment: event_segment,
                stamp: row.get_ref(5)?.as_str_or_null()?,
                possible_merge: artifact.is_some_and(|url| {
                    url.strip_prefix("https://github.com/")
                        .and_then(|path| path.rsplit_once("/pull/"))
                        .is_some_and(|(_, number)| number.parse::<u64>().is_ok())
                }),
            };
            if !history.waits.observe(&event) {
                continue;
            }

            if event.released == Some(false) && review_status(event.status) {
                history.block_since.get_or_insert(event.at);
            } else {
                history.block_since = None;
            }

            // The first event of the current outcome gives its reason. Later
            // cleanup snapshots do not. A new result needs its own resolution
            // note, even if the same follow-up run was previously resumed.
            if event.segment == Some(segment) && event.status == status_name {
                if !matches_outcome {
                    history.reason = OutcomeReason::from_event(status, event.kind);
                    matches_outcome = true;
                }
                if status.is_success()
                    && matches!(event.kind, Some("agent_result" | "agent_no_changes"))
                {
                    reported = true;
                    history.resolved = false;
                }
            } else {
                matches_outcome = false;
                reported = false;
                history.reason = None;
                history.resolved = false;
            }
        }
        Ok(history)
    }
}

impl Store {
    /// Runs in creation order, plus older runs whose waits may overlap the
    /// period or whose lock is still held.
    pub(crate) fn run_facts(&self, since: DateTime<Utc>) -> Result<Vec<RunFacts>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, task_id, created_at, first_started_at, started_at, finished_at, status, \
                    native_session, segment, released, report_stamp, updated_at \
             FROM runs \
             WHERE created_at >= ?1 OR updated_at >= ?1 OR \
                   (released = 0 AND status IN ('attention', 'interrupted', 'failed', 'timed_out', 'unknown')) \
             ORDER BY created_at, rowid",
        ).wrap_err("prepare insights query")?;
        // One pass over each candidate's indexed event stream. Project only
        // the snapshot fields needed here, not its full serialized RunRecord.
        let mut history_stmt = self.conn.prepare(&format!(
            "SELECT at, {KIND}, json_extract(data, '$.status'), json_extract(data, '$.run.released'), \
             json_extract(data, '$.run.segment'), json_extract(data, '$.run.report_stamp'), \
             CASE WHEN json_extract(data, '$.status') = 'attention' \
                       AND (json_extract(data, '$.run.finished_at') IS NOT NULL OR \
                            json_extract(data, '$.kind') = 'agent_result') \
                       AND json_array_length(data, '$.run.artifacts') = 1 \
                  THEN json_extract(data, '$.run.artifacts[0]') END, \
             json_type(data, '$.data.follow_up_resolved') IS 'true' \
             FROM events WHERE run_id = ?1 ORDER BY id"
        )).wrap_err("prepare insights events query")?;
        let mut rows = stmt
            .query([encode_time(since)])
            .wrap_err("run insights query")?;
        let mut facts = Vec::new();
        while let Some(row) = rows.next().wrap_err("read insights row")? {
            let id = row.get_ref(0)?.as_str()?;
            let status_name = row.get_ref(6)?.as_str()?;
            let status = decode_status(status_name)?;
            let segment = row.get(8)?;
            let released: bool = row.get(9)?;
            let stamp = row.get_ref(10)?.as_str_or_null()?;
            let mut history = History::read(&mut history_stmt, id, status, status_name, segment)
                .wrap_err("read insights events")?;
            if status == RunStatus::Attention
                && !released
                && history.waits.segment == Some(segment)
                && history.waits.stamp.as_deref() == stamp
            {
                history.waits.closed.extend(history.waits.open.take());
            } else {
                history.waits.close(decode_time(row.get(11)?)?);
            }
            let session = row
                .get_ref(7)?
                .as_str_or_null()?
                .map(|raw| decode_json::<NativeSession>(raw, "native_session"))
                .transpose()?;
            let finished_at = decode_opt_time(row.get(5)?)?;
            let completed = finished_at.is_some()
                && !status.holds_slot()
                && !matches!(status, RunStatus::Queued | RunStatus::Cancelled);
            let review_block = if !released && review_status(status_name) {
                history.block_since.map(|since| ReviewBlock {
                    run_id: id.to_owned(),
                    since,
                })
            } else {
                None
            };

            facts.push(RunFacts {
                id: id.to_owned(),
                task_id: row.get(1)?,
                created_at: decode_time(row.get(2)?)?,
                first_started_at: decode_opt_time(row.get(3)?)?,
                started_at: decode_opt_time(row.get(4)?)?,
                finished_at,
                status,
                reason: history
                    .reason
                    .or_else(|| OutcomeReason::from_event(status, None)),
                agent: session.is_some(),
                transcript: session
                    .filter(|session| session.agent == "omp" && session.kind == "path")
                    .map(|session| PathBuf::from(session.value)),
                waits: history.waits.closed,
                review_block,
                follow_up: (history.trigger == Some(RunTrigger::FollowUp) && completed)
                    .then_some(history.resolved),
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
            polled: false,
            approval: None,
            preflight_key: None,
            worker_id: None,
            requested_worker: None,
            loop_state: None,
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
        answered.released = false;
        store.save(&answered, "asked").unwrap();
        answered.segment = 1;
        answered.status = RunStatus::Success;
        store.save(&answered, "finished").unwrap();
        // Asked, and then its tab was closed.
        let mut closed = run("closed", 1, RunStatus::Attention);
        closed.released = false;
        store.save(&closed, "asked").unwrap();
        closed.status = RunStatus::Interrupted;
        store.save(&closed, "tab closed").unwrap();
        let mut waiting = run("waiting", 2, RunStatus::Attention);
        waiting.released = false;
        store.save(&waiting, "asked").unwrap();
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
            .map(|(task, run)| (task, run.asked()))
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
    fn wait_phases_follow_the_current_report_and_stop_on_release() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let at = |minute| base() + TimeDelta::minutes(minute);
        let mut run = run("pull", -5, RunStatus::Attention);
        run.finished_at = Some(run.created_at);
        run.released = false;
        run.report_stamp = Some("original".into());
        run.artifacts = vec!["https://github.com/example/repo/pull/1".into()];
        store
            .save_event(&run, "old report", RunEvent::AgentResult)
            .unwrap();
        run.updated_at = at(10);
        store
            .save_event(&run, "closed", RunEvent::PrClosed)
            .unwrap();
        run.updated_at = at(20);
        store
            .save_event(&run, "reopened", RunEvent::PrReopened)
            .unwrap();
        run.updated_at = at(30);
        run.released = true;
        store.save(&run, "released").unwrap();
        run.updated_at = at(40);
        store.save(&run, "still released").unwrap();

        let found = facts(&store);
        assert_eq!(
            found["pull"].waits,
            [
                Wait {
                    kind: WaitKind::Unclassified,
                    since: at(-5),
                    until: Some(at(10))
                },
                Wait {
                    kind: WaitKind::Human,
                    since: at(10),
                    until: Some(at(20))
                },
                Wait {
                    kind: WaitKind::Merge,
                    since: at(20),
                    until: Some(at(30))
                },
            ],
        );
        assert!(found["pull"].review_block.is_none());

        run.released = false;
        run.segment += 1;
        run.status = RunStatus::Working;
        run.updated_at = at(50);
        store.save(&run, "resumed").unwrap();
        run.status = RunStatus::Attention;
        run.report_stamp = Some("new".into());
        run.updated_at = at(60);
        store
            .save_event(&run, "new human report", RunEvent::HumanWait)
            .unwrap();
        // A PR observation for the previous report is not a transition in
        // this wait, even if it was appended after the new report.
        store
            .conn
            .execute(
                "INSERT INTO events (run_id, at, reason, data) \
             SELECT run_id, ?1, reason, json_set(data, '$.run.segment', ?2) \
             FROM events WHERE run_id = ?3 AND json_extract(data, '$.kind') = 'pr_reopened'",
                rusqlite::params![encode_time(at(65)), run.segment, run.id],
            )
            .unwrap();
        assert_eq!(
            facts(&store)["pull"].waits.last(),
            Some(&Wait {
                kind: WaitKind::Human,
                since: at(60),
                until: None
            }),
        );
    }

    #[test]
    fn old_reasons_require_the_matching_status_and_no_kind() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let empty = "preflight reported nothing to do; omp not started";
        let unchanged = "preflight key unchanged since the last no_changes run; omp not started";
        let cases = [
            (
                "empty",
                RunStatus::NoChanges,
                empty,
                Some(OutcomeReason::PreflightEmpty),
            ),
            (
                "unchanged",
                RunStatus::NoChanges,
                unchanged,
                Some(OutcomeReason::PreflightUnchanged),
            ),
            ("other_skip", RunStatus::Skipped, empty, None),
        ];
        for (id, status, reason, _) in cases {
            let run = run(id, 0, status);
            store.save(&run, reason).unwrap();
            store
                .conn
                .execute(
                    "UPDATE events SET data = json_remove(data, '$.version', '$.kind') \
                     WHERE run_id = ?1",
                    [id],
                )
                .unwrap();
            store.save(&run, "later audit note").unwrap();
        }
        store
            .save(&run("typed_state", 0, RunStatus::NoChanges), empty)
            .unwrap();

        let found = facts(&store);
        for (id, _, _, expected) in cases {
            assert_eq!(found[id].reason, expected, "{id}");
        }
        assert_eq!(
            found["typed_state"].reason,
            Some(OutcomeReason::UnclassifiedNoChanges)
        );
    }

    #[test]
    fn a_future_reason_version_does_not_reuse_an_earlier_segments_outcome() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let mut resumed = run("resumed", 0, RunStatus::NoChanges);
        resumed.native_session = conversation("session", "ses_123");
        store
            .save_event(&resumed, "result saved", RunEvent::AgentNoChanges)
            .unwrap();
        resumed.segment += 1;
        store
            .save_event(&resumed, "result saved", RunEvent::AgentNoChanges)
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE events SET data = json_set(data, '$.version', 2) \
                 WHERE run_id = ?1 AND json_extract(data, '$.run.segment') = ?2",
                rusqlite::params![resumed.id, resumed.segment as i64],
            )
            .unwrap();
        store.save(&resumed, "later audit note").unwrap();

        assert_eq!(
            facts(&store)["resumed"].reason,
            Some(OutcomeReason::UnclassifiedNoChanges)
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
