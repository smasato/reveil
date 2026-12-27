//! Run history and pending checks behind the Schedule timeline and calendar.

use std::collections::HashMap;
use std::path::PathBuf;

use chrono::{DateTime, TimeDelta, Utc};
use eyre::{Context, Result};
use rusqlite::{Statement, params};

use super::events::{FOLLOW_UP_KIND, KIND, LOOP_KIND, PULLED_KIND};
use super::{AGENT_STARTED, SCHEDULE_FLAGS, Store, decode_json, decode_time, encode_time};
use crate::model::{FollowUp, NativeSession, RunRecord, RunStatus};

mod calendar;

/// One occupied interval of a run, or a skipped/missed occurrence marker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CalendarRun {
    pub id: String,
    pub task: String,
    pub repo: PathBuf,
    pub status: RunStatus,
    pub segment: u32,
    /// The machine that executed it. `None` without a recorded one.
    pub worker: Option<String>,
    pub start: DateTime<Utc>,
    pub end: Option<DateTime<Utc>>,
}

/// How a task's recent runs of one kind turned out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct LaunchHistory {
    /// Settled runs of the sample, whether or not omp started.
    pub occurrences: u32,
    /// Runs that started omp. A run pulled forward counts only here: it does
    /// the work of the occurrence that is then recorded as skipped.
    pub launched: u32,
    /// Launched runs whose current segment has ended.
    pub timed: u32,
    /// Total time those runs held an execution slot, over all their
    /// segments.
    pub busy: TimeDelta,
    pub startup: Startup,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Startup {
    /// A probe holds a slot but never a named resource.
    pub probes: u32,
    pub probing: TimeDelta,
    /// Time holding resources in attempts that did not submit a prompt.
    pub stops: u32,
    pub stopped: TimeDelta,
    /// Already included in `busy`: never add it to the total again.
    pub before_prompt: TimeDelta,
    /// Portion after worktree creation, up to submission or early stop.
    pub worktree: TimeDelta,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProbeProgress {
    Running,
    Passed,
}

/// The runs a history samples.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Sampled {
    /// Occurrences of the schedule, those an override moved among them.
    Occurrences,
    /// Extra checks that a run asked for.
    FollowUps,
}

/// A check that waits for its time, beside the task definition it was
/// saved for: the daemon drops the check once the task's differs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PendingCheck {
    pub check: FollowUp,
    pub fingerprint: String,
}

/// The newest settled runs of one task that `sampled` covers. Each row is
/// the run's ID, whether omp started, whether usage pulled it forward, the
/// bounds and the number of its current segment, whether it ended with a
/// result, and its conversation.
fn sample_sql(sampled: Sampled, has_polling: bool) -> String {
    let flags = SCHEDULE_FLAGS[usize::from(has_polling)];
    let check = match sampled {
        Sampled::Occurrences => "NOT EXISTS",
        Sampled::FollowUps => "EXISTS",
    };
    format!(
        "SELECT id, {AGENT_STARTED}, \
         EXISTS (SELECT 1 FROM events WHERE run_id = runs.id \
          AND {KIND} = '{PULLED_KIND}'), \
         started_at, finished_at, segment, \
         status IN ('success', 'no_changes', 'failed', 'timed_out'), native_session, first_started_at \
         FROM runs WHERE task_id = ?1 AND {flags} AND created_at >= ?2 \
         AND status NOT IN ('queued', 'starting', 'working', 'missed') \
         AND NOT EXISTS (SELECT 1 FROM events WHERE run_id = runs.id \
          AND {KIND} = '{LOOP_KIND}') \
         AND {check} (SELECT 1 FROM events WHERE run_id = runs.id \
          AND {KIND} = '{FOLLOW_UP_KIND}') \
         ORDER BY created_at DESC, rowid DESC LIMIT ?3"
    )
}

/// The snapshots of one run, oldest first: when each was saved, its status,
/// the segment it belongs to, that segment's bounds, and whether the run
/// was being stopped.
const SEGMENTS: &str = "SELECT at, json_extract(data, '$.status'), \
     json_extract(data, '$.run.segment'), json_extract(data, '$.run.started_at'), \
     json_extract(data, '$.run.finished_at'), json_extract(data, '$.run.awaiting_stop') \
     FROM events WHERE run_id = ?1 ORDER BY id";

/// A timestamp of a snapshot's run, in microseconds since the Unix epoch.
fn instant(text: Option<&str>) -> Result<Option<i64>> {
    text.map(|text| {
        text.parse::<DateTime<Utc>>()
            .map(|at| at.timestamp_micros())
            .wrap_err_with(|| format!("stored event timestamp {text:?} is not a time"))
    })
    .transpose()
}

#[derive(Default)]
struct SegmentState {
    number: Option<i64>,
    released: bool,
    was_stopping: bool,
    reacquired_at: Option<i64>,
}

impl SegmentState {
    fn open_start(&self, number: u32, started_at: Option<i64>) -> Option<i64> {
        if self.number == Some(i64::from(number)) && self.released {
            self.reacquired_at
        } else {
            started_at
        }
    }
}

struct ClosedSlot<'a> {
    segment: Option<i64>,
    status: &'a str,
    start: i64,
    end: i64,
    // The launch sample uses the recorded finish and does not count a stop
    // requested after the segment had already given up its slot.
    sample_end: Option<i64>,
}

/// Read slot releases in event order. A segment gives up its slot when it
/// reports, waits for a person, or actually stops after an interruption.
fn closed_slots(
    segments: &mut Statement<'_>,
    run_id: &str,
    mut visit: impl FnMut(ClosedSlot<'_>) -> Result<()>,
) -> Result<SegmentState> {
    let mut rows = segments.query([run_id])?;
    let mut state = SegmentState::default();
    while let Some(row) = rows.next()? {
        // A note records no state.
        let Some(status) = row.get_ref(1)?.as_str_or_null()? else {
            continue;
        };
        let segment = row.get(2)?;
        if segment < state.number {
            continue;
        }
        if segment > state.number {
            state = SegmentState {
                number: segment,
                ..Default::default()
            };
        }
        let awaiting_stop = row.get::<_, Option<bool>>(5)?.unwrap_or(false);
        if state.released {
            // Interrupting a waiting tab reserves a slot again, but there
            // is no new execution segment or change to its original start.
            if awaiting_stop {
                if state.reacquired_at.is_none() {
                    state.reacquired_at = Some(row.get(0)?);
                }
            } else if let Some(start) = state.reacquired_at.take() {
                visit(ClosedSlot {
                    segment,
                    status,
                    start,
                    end: row.get(0)?,
                    sample_end: None,
                })?;
            }
            continue;
        }
        state.was_stopping |= awaiting_stop;
        if awaiting_stop || matches!(status, "starting" | "working") {
            continue;
        }
        // A snapshot from before the segment took its slot has no start.
        let Some(start) = instant(row.get_ref(3)?.as_str_or_null()?)? else {
            continue;
        };
        let at = row.get(0)?;
        let sample_end = instant(row.get_ref(4)?.as_str_or_null()?)?.unwrap_or(at);
        visit(ClosedSlot {
            segment,
            status,
            start,
            end: if state.was_stopping { at } else { sample_end },
            sample_end: Some(sample_end),
        })?;
        state.released = true;
    }
    Ok(state)
}

/// Microseconds the sample counted over every segment, if any was timed.
fn slot_time(segments: &mut Statement<'_>, run_id: &str) -> Result<Option<i64>> {
    let mut total = None;
    closed_slots(segments, run_id, |slot| {
        if let Some(end) = slot.sample_end.filter(|&end| end >= slot.start) {
            total = Some(total.unwrap_or(0) + end - slot.start);
        }
        Ok(())
    })?;
    Ok(total)
}

/// Boundaries from the first startup only. A passed probe has its own
/// elapsed duration because the wait before the next reservation is idle.
const STAGES: &str = "SELECT
    coalesce(max(CASE WHEN kind='probe_started' THEN 1 ELSE 0 END),0),
    max(CASE WHEN kind='probe_passed' THEN json_extract(data,'$.probe_micros') END),
    min(CASE WHEN kind='worktree_prepared' THEN at END),
    min(CASE WHEN kind='prompt_submission_intent' THEN at END)
    FROM (SELECT at, data, json_extract(data,'$.kind') AS kind FROM events WHERE run_id=?1)";

/// What the rows of `runs`, a statement of [`sample_sql`], add up to for
/// one task.
fn sample(
    runs: &mut Statement<'_>,
    segments: &mut Statement<'_>,
    stages: &mut Statement<'_>,
    task_id: &str,
    since: i64,
    limit: usize,
) -> Result<LaunchHistory> {
    let mut rows = runs.query(params![task_id, since, limit as i64])?;
    let mut history = LaunchHistory::default();
    let mut busy = 0;
    while let Some(row) = rows.next()? {
        if !row.get::<_, bool>(2)? {
            history.occurrences += 1;
        }
        let launched: bool = row.get(1)?;
        history.launched += u32::from(launched);
        let id = row.get_ref(0)?.as_str()?;
        let (probe, passed, prepared, submitted) = stages.query_row([id], |r| {
            Ok((
                r.get::<_, bool>(0)?,
                r.get::<_, Option<i64>>(1)?,
                r.get::<_, Option<i64>>(2)?,
                r.get::<_, Option<i64>>(3)?,
            ))
        })?;
        let startup = &mut history.startup;
        if let Some(micros) = passed {
            startup.probes += 1;
            startup.probing += TimeDelta::microseconds(micros.max(0));
        }
        let (Some(started), Some(finished)) =
            (row.get::<_, Option<i64>>(3)?, row.get::<_, Option<i64>>(4)?)
        else {
            continue;
        };
        if finished < started {
            continue;
        }
        let last = finished - started;
        let first = row
            .get::<_, Option<i64>>(8)?
            .unwrap_or(started)
            .min(started);
        let end = if launched {
            submitted.unwrap_or(first)
        } else {
            finished
        };
        let end = end.clamp(first, finished);
        if let Some(at) = prepared {
            startup.worktree += TimeDelta::microseconds(end - at.clamp(first, end));
        }
        if !launched {
            if probe && passed.is_none() {
                startup.probes += 1;
                startup.probing += TimeDelta::microseconds(last);
            } else {
                startup.stops += 1;
                startup.stopped += TimeDelta::microseconds(last);
            }
            continue;
        }
        startup.before_prompt += TimeDelta::microseconds(end - first);
        // A run that ended with a result in its first segment held its slot
        // for all of it. Any other may have run in several segments, or
        // waited for a person inside one: its snapshots tell.
        let reported: bool = row.get(6)?;
        busy += if reported && row.get::<_, i64>(5)? == 0 {
            last
        } else {
            slot_time(segments, row.get_ref(0)?.as_str()?)?.unwrap_or(last)
        };
        history.timed += 1;
    }
    history.busy = TimeDelta::microseconds(busy);
    Ok(history)
}

impl Store {
    /// Actual execution up to the recorded finish or interruption intent,
    /// over every segment. Waiting for a reply or for an interrupt to settle
    /// is not execution, even when the latter still reserves a slot.
    pub(super) fn execution_time(&self, run: &RunRecord, now: DateTime<Utc>) -> Result<TimeDelta> {
        let mut segments = self.conn.prepare_cached(SEGMENTS)?;
        let mut elapsed = 0;
        let state = closed_slots(&mut segments, &run.id, |slot| {
            if let Some(end) = slot.sample_end {
                elapsed += (end - slot.start).max(0);
            }
            Ok(())
        })
        .wrap_err_with(|| format!("read execution segments for {}", run.id))?;
        let end = if run.status.holds_slot() {
            Some(now)
        } else {
            run.finished_at
        };
        if (state.number != Some(i64::from(run.segment)) || !state.released)
            && let (Some(start), Some(end)) = (run.started_at, end)
        {
            elapsed += (encode_time(end) - encode_time(start)).max(0);
        }
        Ok(TimeDelta::microseconds(elapsed))
    }

    /// Passing a probe conditions both the queued continuation and its
    /// resource reservation, until prompt submission makes the launch certain.
    pub(crate) fn probe_progress(
        &self,
        tracked: &[RunRecord],
    ) -> Result<HashMap<String, ProbeProgress>> {
        let mut statement = self.conn.prepare_cached(
            "SELECT json_extract(data,'$.kind') FROM events WHERE run_id=?1
             AND json_extract(data,'$.kind') IN ('probe_started','probe_passed')
             ORDER BY id DESC LIMIT 1",
        )?;
        let mut progress = HashMap::new();
        for run in tracked.iter().filter(|run| {
            run.segment == 0
                && !run.prompt_submitted
                && matches!(run.status, RunStatus::Starting | RunStatus::Queued)
        }) {
            let mut rows = statement.query([&run.id])?;
            if let Some(row) = rows.next()? {
                let stage = match row.get_ref(0)?.as_str()? {
                    "probe_started" => ProbeProgress::Running,
                    "probe_passed" => ProbeProgress::Passed,
                    _ => continue,
                };
                progress.insert(run.id.clone(), stage);
            }
        }
        Ok(progress)
    }

    /// For each of `task_ids` with history, how its latest `limit` settled
    /// runs of `sampled` since `since` turned out. Manual and polled runs say
    /// nothing about the schedule. A missed record stands for an interval the
    /// scheduler did not observe rather than for one occurrence. A run is
    /// timed over every segment in which it held a slot, and not while it
    /// waited for a person.
    pub(crate) fn launch_history<'a>(
        &self,
        sampled: Sampled,
        task_ids: impl IntoIterator<Item = &'a str>,
        since: DateTime<Utc>,
        limit: usize,
    ) -> Result<HashMap<String, LaunchHistory>> {
        let mut runs = self
            .conn
            .prepare(&sample_sql(sampled, self.has_polling()))
            .wrap_err("prepare launch history query")?;
        let mut segments = self
            .conn
            .prepare(SEGMENTS)
            .wrap_err("prepare run segments query")?;
        let mut stages = self.conn.prepare(STAGES)?;
        let since = encode_time(since);
        let mut history = HashMap::new();
        for task_id in task_ids {
            let entry = sample(&mut runs, &mut segments, &mut stages, task_id, since, limit)
                .wrap_err_with(|| format!("read launch history for {task_id}"))?;
            if entry != LaunchHistory::default() {
                history.insert(task_id.to_owned(), entry);
            }
        }
        Ok(history)
    }

    /// The conversations of the runs that started omp among `task_id`'s
    /// latest `limit` settled runs of `sampled` since `since`, newest first:
    /// the transcript omp saved, or `None` for a run without one.
    pub(crate) fn launch_transcripts(
        &self,
        sampled: Sampled,
        task_id: &str,
        since: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<Option<PathBuf>>> {
        let mut runs = self
            .conn
            .prepare_cached(&sample_sql(sampled, self.has_polling()))
            .wrap_err("prepare launch transcripts query")?;
        let mut rows = runs.query(params![task_id, encode_time(since), limit as i64])?;
        let mut transcripts = Vec::new();
        while let Some(row) = rows.next()? {
            if !row.get::<_, bool>(1)? {
                continue;
            }
            let session = row
                .get_ref(7)?
                .as_str_or_null()?
                .map(|raw| decode_json::<NativeSession>(raw, "native_session"))
                .transpose()?;
            transcripts.push(
                session
                    .filter(|session| session.agent == "omp" && session.kind == "path")
                    .map(|session| PathBuf::from(session.value)),
            );
        }
        Ok(transcripts)
    }

    /// The checks that wait for their time and have not expired at `now`,
    /// in the order dispatch takes them.
    pub(crate) fn pending_checks(&self, now: DateTime<Utc>) -> Result<Vec<PendingCheck>> {
        // A history older than the checks holds none.
        if !self.has_continuity {
            return Ok(Vec::new());
        }
        let mut stmt = self
            .conn
            .prepare(
                "SELECT task_id, key, fingerprint, source_run, due_at, expires_at, attempt, \
                 reason, reference FROM follow_ups WHERE expires_at > ?1 \
                 ORDER BY due_at, task_id, key",
            )
            .wrap_err("prepare pending checks query")?;
        let mut rows = stmt.query([encode_time(now)])?;
        let mut checks = Vec::new();
        while let Some(row) = rows.next()? {
            checks.push(PendingCheck {
                check: FollowUp {
                    task_id: row.get(0)?,
                    key: row.get(1)?,
                    source_run: row.get(3)?,
                    due_at: decode_time(row.get(4)?)?,
                    expires_at: decode_time(row.get(5)?)?,
                    attempt: row.get(6)?,
                    reason: row.get(7)?,
                    reference: row.get(8)?,
                },
                fingerprint: row.get(2)?,
            });
        }
        Ok(checks)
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
            polled: false,
            approval: None,
            preflight_key: None,
            worker_id: None,
            requested_worker: None,
            loop_state: None,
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
    use crate::model::FOLLOW_UP_LIFETIME;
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

    /// How the scheduled occurrences of `task` turned out.
    fn history(store: &Store, task: &str, since: DateTime<Utc>, limit: usize) -> LaunchHistory {
        store
            .launch_history(Sampled::Occurrences, [task], since, limit)
            .unwrap()
            .remove(task)
            .unwrap_or_default()
    }

    #[test]
    fn settled_scheduled_occurrences_include_preflight_but_not_queue_waits_or_manual_runs() {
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
        let mut polled = launched("poll", "job", minute(8), 60);
        polled.polled = true;
        store.save(&polled, "work found").unwrap();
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
                startup: Startup {
                    stops: 1,
                    stopped: TimeDelta::seconds(5),
                    ..Default::default()
                },
            }
        );
        let all = store
            .launch_history(
                Sampled::Occurrences,
                ["job", "elsewhere", "unknown"],
                base(),
                50,
            )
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
                ..Default::default()
            }
        );
    }

    #[test]
    fn setup_ends_at_submission_without_charging_the_resource_wait() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let mut r = run("r", "job", minute(0), RunStatus::Queued);
        store
            .save_event(
                &r,
                "probe passed",
                RunEvent::ProbePassed {
                    probe_micros: 5_000_000,
                },
            )
            .unwrap();
        r.status = RunStatus::Starting;
        r.started_at = Some(minute(10));
        r.updated_at = minute(11);
        store
            .save_event(
                &r,
                "prepared",
                RunEvent::WorktreePrepared { base_sha: "base" },
            )
            .unwrap();
        r.updated_at = minute(12);
        r.prompt_submitted = true;
        store
            .save_event(&r, "submit", RunEvent::PromptSubmissionIntent)
            .unwrap();
        r.status = RunStatus::Success;
        r.finished_at = Some(minute(15));
        r.updated_at = minute(15);
        store.save(&r, "done").unwrap();
        let sample = history(&store, "job", base(), 50);
        assert_eq!(sample.busy, TimeDelta::minutes(5));
        assert_eq!(sample.startup.probing, TimeDelta::seconds(5));
        assert_eq!(sample.startup.before_prompt, TimeDelta::minutes(2));
        assert_eq!(sample.startup.worktree, TimeDelta::minutes(1));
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
                ..Default::default()
            }
        );
        assert_eq!(
            history(&store, "job", check.due_at, 2),
            LaunchHistory::default()
        );
        // The check is sampled apart from them.
        let checks = store
            .launch_history(Sampled::FollowUps, ["job"], base(), 50)
            .unwrap();
        assert_eq!(
            checks["job"],
            LaunchHistory {
                occurrences: 1,
                launched: 1,
                timed: 1,
                busy: TimeDelta::seconds(3600),
                ..Default::default()
            }
        );
    }

    #[test]
    fn a_run_is_timed_over_every_segment_and_not_while_it_waits_for_a_person() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        // Worked ten minutes, asked a person, and went on for five more an
        // hour later, once it was answered.
        let mut answered = run("answered", "job", minute(0), RunStatus::Working);
        answered.prompt_submitted = true;
        answered.released = false;
        answered.started_at = Some(minute(0));
        answered.first_started_at = answered.started_at;
        store.save(&answered, "working").unwrap();
        answered.status = RunStatus::Attention;
        answered.updated_at = minute(10);
        store
            .save_event(&answered, "asked", RunEvent::HumanWait)
            .unwrap();
        answered.segment = 1;
        answered.status = RunStatus::Working;
        answered.started_at = Some(minute(70));
        answered.updated_at = minute(70);
        store.save(&answered, "answered").unwrap();
        answered.status = RunStatus::Success;
        answered.released = true;
        answered.finished_at = Some(minute(75));
        answered.updated_at = minute(75);
        store.save(&answered, "finished").unwrap();
        // Worked two minutes, asked, and its tab was closed a day later: the
        // end of its only segment says nothing of the slot it gave up.
        let mut closed = run("closed", "job", minute(1), RunStatus::Working);
        closed.prompt_submitted = true;
        closed.released = false;
        closed.started_at = Some(minute(1));
        closed.first_started_at = closed.started_at;
        store.save(&closed, "working").unwrap();
        closed.status = RunStatus::Attention;
        closed.updated_at = minute(3);
        store
            .save_event(&closed, "asked", RunEvent::HumanWait)
            .unwrap();
        closed.status = RunStatus::Interrupted;
        closed.finished_at = Some(minute(1443));
        closed.updated_at = minute(1443);
        store.save(&closed, "tab closed").unwrap();

        assert_eq!(
            history(&store, "job", base(), 50),
            LaunchHistory {
                occurrences: 2,
                launched: 2,
                timed: 2,
                busy: TimeDelta::seconds(15 * 60 + 2 * 60),
                ..Default::default()
            }
        );
    }

    #[test]
    fn calendar_separates_resumed_work_from_the_wait() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let mut resumed = run("resumed", "job", minute(0), RunStatus::Working);
        resumed.started_at = Some(minute(0));
        resumed.first_started_at = resumed.started_at;
        store.save(&resumed, "working").unwrap();
        resumed.status = RunStatus::Attention;
        resumed.updated_at = minute(10);
        store
            .save_event(&resumed, "asked", RunEvent::HumanWait)
            .unwrap();
        store
            .note(&resumed.id, minute(20), "audit", serde_json::Value::Null)
            .unwrap();
        resumed.segment += 1;
        resumed.status = RunStatus::Working;
        resumed.started_at = Some(minute(70));
        resumed.updated_at = minute(70);
        store.save(&resumed, "answered").unwrap();
        resumed.status = RunStatus::Success;
        resumed.updated_at = minute(75);
        resumed.finished_at = Some(minute(75));
        store.save(&resumed, "finished").unwrap();

        let span = |segment, status, start, end| CalendarRun {
            id: resumed.id.clone(),
            task: resumed.task_id.clone(),
            repo: resumed.repo.clone(),
            status,
            segment,
            worker: None,
            start: minute(start),
            end: Some(minute(end)),
        };
        assert_eq!(
            store.calendar_runs(minute(5), minute(73)).unwrap(),
            [
                span(0, RunStatus::Attention, 0, 10),
                span(1, RunStatus::Success, 70, 75),
            ]
        );
        assert!(
            store
                .calendar_runs(minute(10), minute(70))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn calendar_keeps_cross_midnight_bounds_and_excludes_touching_runs() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let mut crossing = launched("crossing", "old-task", minute(-10), 30 * 60);
        crossing.manual = true;
        crossing.repo = PathBuf::from("/old-repo");
        crossing.worker_id = Some("studio".into());
        store.save(&crossing, "finished").unwrap();
        for other in [
            launched("ends-at-midnight", "job", minute(-15), 15 * 60),
            launched("starts-at-window-end", "job", minute(15), 15 * 60),
            launched("empty", "job", minute(5), 0),
        ] {
            store.save(&other, "finished").unwrap();
        }

        assert_eq!(
            store.calendar_runs(base(), minute(15)).unwrap(),
            [CalendarRun {
                id: crossing.id,
                task: crossing.task_id,
                repo: crossing.repo,
                status: RunStatus::Success,
                segment: 0,
                worker: Some("studio".into()),
                start: minute(-10),
                end: Some(minute(20)),
            }]
        );
        assert!(
            store
                .calendar_runs(minute(5), minute(5))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn calendar_shows_active_slots_and_markers_but_not_queued_work() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let mut live = run("live", "job", minute(-10), RunStatus::Starting);
        live.started_at = Some(minute(-8));
        store.save(&live, "reserved slot").unwrap();

        let mut skipped = run("skip", "job", minute(4), RunStatus::Skipped);
        skipped.started_at = Some(minute(6));
        skipped.finished_at = Some(minute(40));
        skipped.updated_at = minute(40);
        store.save(&skipped, "preflight failed").unwrap();
        let mut missed = run("missed", "job", minute(50), RunStatus::Missed);
        missed.scheduled_at = base();
        missed.finished_at = Some(minute(50));
        store.save(&missed, "gap").unwrap();
        for other in [
            run("queued", "job", minute(2), RunStatus::Queued),
            run("at-end", "job", minute(15), RunStatus::Skipped),
        ] {
            store.save(&other, "saved").unwrap();
        }

        let mut spans = store.calendar_runs(base(), minute(15)).unwrap();
        spans.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        assert_eq!(
            spans
                .iter()
                .map(|run| (run.id.as_str(), run.status, run.start, run.end))
                .collect::<Vec<_>>(),
            [
                ("live", RunStatus::Starting, minute(-8), None),
                ("missed", RunStatus::Missed, base(), Some(base())),
                ("skip", RunStatus::Skipped, minute(4), Some(minute(4))),
            ]
        );
    }

    #[test]
    fn calendar_keeps_an_interrupted_slot_until_it_is_released() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let mut stopped = launched("stopped", "job", base(), 0);
        stopped.status = RunStatus::Working;
        stopped.finished_at = None;
        store.save(&stopped, "working").unwrap();
        stopped.status = RunStatus::Interrupted;
        stopped.awaiting_stop = true;
        stopped.finished_at = Some(minute(10));
        stopped.updated_at = minute(10);
        store.save(&stopped, "stop requested").unwrap();

        let mut span = CalendarRun {
            id: stopped.id.clone(),
            task: stopped.task_id.clone(),
            repo: stopped.repo.clone(),
            status: RunStatus::Interrupted,
            segment: 0,
            worker: None,
            start: base(),
            end: None,
        };
        assert_eq!(
            store.calendar_runs(minute(15), minute(20)).unwrap(),
            [span.clone()]
        );
        stopped.awaiting_stop = false;
        stopped.updated_at = minute(30);
        store.save(&stopped, "stopped").unwrap();
        span.end = Some(minute(30));
        assert_eq!(store.calendar_runs(minute(15), minute(20)).unwrap(), [span]);
        assert_eq!(
            history(&store, "job", base(), 50).busy,
            TimeDelta::minutes(10)
        );
    }

    #[test]
    fn calendar_does_not_join_a_later_stop_across_a_human_wait() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let mut stopped = run("stopped", "job", base(), RunStatus::Working);
        stopped.started_at = Some(base());
        store.save(&stopped, "working").unwrap();
        stopped.status = RunStatus::Attention;
        stopped.updated_at = minute(10);
        store.save(&stopped, "waiting").unwrap();
        stopped.status = RunStatus::Interrupted;
        stopped.awaiting_stop = true;
        stopped.updated_at = minute(20);
        stopped.finished_at = Some(minute(20));
        store.save(&stopped, "stop requested").unwrap();

        assert!(
            store
                .calendar_runs(minute(10), minute(20))
                .unwrap()
                .is_empty()
        );
        let stopping = CalendarRun {
            id: stopped.id.clone(),
            task: stopped.task_id.clone(),
            repo: stopped.repo.clone(),
            status: RunStatus::Interrupted,
            segment: 0,
            worker: None,
            start: minute(20),
            end: None,
        };
        assert_eq!(
            store.calendar_runs(minute(20), minute(30)).unwrap(),
            std::slice::from_ref(&stopping)
        );

        stopped.awaiting_stop = false;
        stopped.updated_at = minute(25);
        store.save(&stopped, "stopped").unwrap();
        assert_eq!(
            store.calendar_runs(base(), minute(30)).unwrap(),
            [
                CalendarRun {
                    start: base(),
                    end: Some(minute(10)),
                    ..stopping.clone()
                },
                CalendarRun {
                    end: Some(minute(25)),
                    ..stopping
                },
            ]
        );
    }

    #[test]
    fn transcripts_are_those_of_the_sampled_runs_that_started_omp() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let session = |kind: &str, value: &str| {
            Some(NativeSession {
                source: "reveil:omp".into(),
                agent: "omp".into(),
                kind: kind.into(),
                value: value.into(),
            })
        };
        let mut saved = launched("saved", "job", minute(0), 60);
        saved.native_session = session("path", "/sessions/saved.jsonl");
        store.save(&saved, "finished").unwrap();
        // omp named this conversation without saving it as a file.
        let mut unsaved = launched("unsaved", "job", minute(1), 60);
        unsaved.native_session = session("id", "abc");
        store.save(&unsaved, "finished").unwrap();
        let idle = run("idle", "job", minute(2), RunStatus::NoChanges);
        store.save(&idle, "preflight").unwrap();

        assert_eq!(
            store
                .launch_transcripts(Sampled::Occurrences, "job", base(), 50)
                .unwrap(),
            [None, Some(PathBuf::from("/sessions/saved.jsonl"))]
        );
        assert!(
            store
                .launch_transcripts(Sampled::FollowUps, "job", base(), 50)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn pending_checks_come_in_dispatch_order_until_they_expire() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let config = crate::config::parse(
            "[defaults]\nrepo = \"/tmp\"\nbase_branch = \"main\"\ntimezone = \"UTC\"\n\
             [tasks.job]\nenabled = true\nfollow_up = true\nprompt = \"Check\"\n\
             dtstart = \"2026-01-01T00:00:00\"\nrrule = \"FREQ=DAILY\"\n",
        )
        .unwrap();
        let task = &config.tasks["job"];
        let source = launched("source", "job", minute(0), 60);
        store.save(&source, "finished").unwrap();
        let check = |key: &str, due: i64, expires: i64| FollowUp {
            task_id: "job".into(),
            key: key.into(),
            reason: "Check CI".into(),
            reference: None,
            due_at: minute(due),
            expires_at: minute(expires),
            source_run: "source".into(),
            attempt: 1,
        };
        for saved in [
            check("later", 90, 500),
            check("sooner", 30, 500),
            check("stale", 20, 60),
        ] {
            assert!(store.put_follow_up(task, &saved, minute(1)).unwrap());
        }

        // A check is past its life at the instant it expires.
        let pending = store.pending_checks(minute(60)).unwrap();
        let keys: Vec<_> = pending
            .iter()
            .map(|pending| pending.check.key.as_str())
            .collect();
        assert_eq!(keys, ["sooner", "later"]);
        assert_eq!(pending[0].check, check("sooner", 30, 500));
        assert_eq!(pending[0].fingerprint, task.execution_fingerprint());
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
                ..Default::default()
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
