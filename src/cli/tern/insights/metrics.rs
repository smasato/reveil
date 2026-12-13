//! What the runs of a period amounted to.

use std::collections::BTreeMap;
use std::path::Path;

use chrono::{DateTime, TimeDelta, Utc};

use super::ledger::Reading;
use crate::costs::{Role, Spend};
use crate::model::RunStatus;
use crate::store::insights::{OutcomeReason, ReviewBlock, RunFacts, WaitKind};

/// What became of a run.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Fate {
    /// omp started, or the run failed on its way there.
    Executed,
    /// A pre-run check ended the run as `no_changes` before omp started.
    Avoided,
    /// A failing preflight check skipped the run.
    CheckFailed,
    /// Never started, or still getting ready.
    Idle,
}

pub(super) fn fate_of(run: &RunFacts) -> Fate {
    if run.agent || run.reason == Some(OutcomeReason::AgentNoChanges) {
        return Fate::Executed;
    }
    if run.first_started_at.is_none() {
        return Fate::Idle;
    }
    match run.status {
        RunStatus::NoChanges => Fate::Avoided,
        // Every other skip is decided before the run starts.
        RunStatus::Skipped => Fate::CheckFailed,
        // Preflight and the worktree come before omp reports a conversation.
        RunStatus::Queued | RunStatus::Starting | RunStatus::Missed | RunStatus::Cancelled => {
            Fate::Idle
        }
        RunStatus::Working
        | RunStatus::Attention
        | RunStatus::Success
        | RunStatus::Failed
        | RunStatus::TimedOut
        | RunStatus::Interrupted
        | RunStatus::Unknown => Fate::Executed,
    }
}

#[derive(Debug, Default, PartialEq)]
pub(super) struct NoChangeSpend {
    pub runs: u32,
    pub read: u32,
    pub spend: Spend,
}

impl NoChangeSpend {
    pub fn partial(&self) -> bool {
        self.read < self.runs || self.spend.unpriced > 0
    }

    pub fn cost(&self) -> Option<f64> {
        // A known free check is zero; missing or entirely unpriced usage is not.
        (!self.partial() || self.spend.cost > 0.0).then_some(self.spend.cost)
    }
}

#[derive(Debug, Default, PartialEq)]
pub(super) struct WaitTime {
    pub seconds: f64,
    pub open: u32,
}

impl WaitTime {
    pub fn present(&self) -> bool {
        self.seconds > 0.0 || self.open > 0
    }
}

/// Sums over the runs of a period, or over those of one task in it.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Tally {
    /// Runs recorded, whatever became of them.
    pub occurrences: u32,
    /// Runs that started omp, or failed on their way there.
    pub executions: u32,
    /// Executions that ended in `success`.
    pub changes: u32,
    /// Recorded runs with these outcomes, whether or not they executed.
    pub skipped: u32,
    pub no_changes: u32,
    /// Runs pre-run checks ended as `no_changes` before omp started.
    pub avoided: u32,
    /// Runs a failing preflight check skipped.
    pub check_failures: u32,
    /// Executions that ended `failed` or `timed_out`.
    pub failed: u32,
    /// Executions that waited for a human in `attention`.
    pub asked: u32,
    /// Executions whose last segment ended, and how long those segments
    /// took together.
    timed: u32,
    busy_secs: f64,
    /// Executions with an omp conversation.
    pub sessions: u32,
    /// Sessions whose usage is read.
    pub read: u32,
    /// Sessions nobody has looked at yet.
    pub pending: u32,
    /// Read sessions that ended in `success`.
    read_changes: u32,
    /// What the read sessions spent.
    pub spend: Spend,
    pub no_change_spend: NoChangeSpend,
    /// The latest consecutive agent no-change runs recorded in the period.
    pub no_change_streak: u32,
    pub waits: [WaitTime; 3],
    pub lock_skips: u32,
    pub last_lock_skip: Option<DateTime<Utc>>,
    pub review_block: Option<ReviewBlock>,
    pub followed_up: u32,
    pub resolved: u32,
}

/// `part` of `whole`, when there is a whole.
pub(super) fn ratio(part: u32, whole: u32) -> Option<f64> {
    (whole > 0).then(|| f64::from(part) / f64::from(whole))
}

impl Tally {
    fn absorb(&mut self, other: &Self) {
        self.occurrences += other.occurrences;
        self.executions += other.executions;
        self.changes += other.changes;
        self.skipped += other.skipped;
        self.no_changes += other.no_changes;
        self.avoided += other.avoided;
        self.check_failures += other.check_failures;
        self.failed += other.failed;
        self.asked += other.asked;
        self.timed += other.timed;
        self.busy_secs += other.busy_secs;
        self.sessions += other.sessions;
        self.read += other.read;
        self.pending += other.pending;
        self.read_changes += other.read_changes;
        self.spend += other.spend;
        self.no_change_spend.runs += other.no_change_spend.runs;
        self.no_change_spend.read += other.no_change_spend.read;
        self.no_change_spend.spend += other.no_change_spend.spend;
        self.lock_skips += other.lock_skips;
        self.last_lock_skip = self.last_lock_skip.max(other.last_lock_skip);
        self.followed_up += other.followed_up;
        self.resolved += other.resolved;
    }

    pub fn follow_up_rate(&self) -> Option<f64> {
        ratio(self.resolved, self.followed_up)
    }

    pub fn wait(&self, kind: WaitKind) -> &WaitTime {
        &self.waits[kind as usize]
    }

    /// Mean seconds of an execution's last segment.
    pub fn mean_secs(&self) -> Option<f64> {
        (self.timed > 0).then(|| self.busy_secs / f64::from(self.timed))
    }

    /// The share pre-run checks ended among the runs they ended or let through.
    pub fn avoidance(&self) -> Option<f64> {
        ratio(self.avoided, self.avoided + self.executions)
    }

    pub fn failure_rate(&self) -> Option<f64> {
        ratio(self.failed, self.executions)
    }

    pub fn attention_rate(&self) -> Option<f64> {
        ratio(self.asked, self.executions)
    }

    /// Sessions whose transcript is gone or cannot be read.
    pub fn unavailable(&self) -> u32 {
        self.sessions - self.read - self.pending
    }

    /// Dollars the read sessions spent; `None` while there are sessions and
    /// none of them is read.
    pub fn cost(&self) -> Option<f64> {
        (self.sessions == 0 || self.read > 0).then_some(self.spend.cost)
    }

    /// Whether a request of the read sessions has no price.
    pub fn unpriced(&self) -> bool {
        self.spend.unpriced > 0
    }

    /// Whether [`Tally::cost`] leaves something out: a session that is not
    /// read, or a request without a price.
    pub fn partial(&self) -> bool {
        self.read < self.sessions || self.unpriced()
    }

    /// Dollars per change, both counted over the read sessions only.
    pub fn cost_per_change(&self) -> Option<f64> {
        (self.read_changes > 0).then(|| self.spend.cost / f64::from(self.read_changes))
    }
}

/// When the `days` before `now` begin, and when the `days` before those do.
pub(super) fn starts(days: u32, now: DateTime<Utc>) -> [DateTime<Utc>; 2] {
    let span = TimeDelta::days(days.into());
    [now - span, now - span * 2]
}

/// The last days next to the same number of days before them.
#[derive(Default)]
pub(super) struct Report {
    /// The period, then the one before it.
    pub periods: [Tally; 2],
    /// Why the runs of each period ended without changes or were skipped.
    pub reasons: [[u32; OutcomeReason::ALL.len()]; 2],
    /// Tasks with runs or overlapping waits in each period, plus active blocks.
    pub tasks: [BTreeMap<String, Tally>; 2],
    /// What each model was paid, by period and then by [`Role`].
    pub models: BTreeMap<String, [[Spend; 4]; 2]>,
}

impl Report {
    /// Sum runs in creation order over the `days` before `now` and over the
    /// `days` before those. Waits can carry into the period from older runs.
    /// `reading` tells what is known of a transcript's session.
    pub fn new<'a>(
        runs: &[RunFacts],
        reading: impl Fn(&Path) -> Reading<'a>,
        days: u32,
        now: DateTime<Utc>,
    ) -> Self {
        let [start, before] = starts(days, now);
        let mut periods = <[Tally; 2]>::default();
        let mut reasons = [[0; OutcomeReason::ALL.len()]; 2];
        let mut tasks = <[BTreeMap<&str, Tally>; 2]>::default();
        let mut models: BTreeMap<&'a str, [[Spend; 4]; 2]> = BTreeMap::new();
        for run in runs {
            if run.created_at > now {
                continue;
            }
            for wait in &run.waits {
                for (period, (lower, upper)) in
                    [(start, now), (before, start)].into_iter().enumerate()
                {
                    let from = wait.since.max(lower);
                    let to = wait.until.unwrap_or(now).min(upper);
                    let open = period == 0 && wait.until.is_none();
                    if to > from || (to == from && open) {
                        let time =
                            &mut tasks[period].entry(run.task_id.as_str()).or_default().waits
                                [wait.kind as usize];
                        time.seconds += (to - from).as_seconds_f64();
                        time.open += u32::from(open);
                    }
                }
            }
            if let Some(block) = &run.review_block {
                let current = &mut tasks[0]
                    .entry(run.task_id.as_str())
                    .or_default()
                    .review_block;
                if current.as_ref().is_none_or(|old| block.since < old.since) {
                    *current = Some(block.clone());
                }
            }
            let period = if run.created_at >= start {
                0
            } else if run.created_at >= before {
                1
            } else {
                continue;
            };
            if let Some(reason) = run.reason {
                reasons[period][reason as usize] += 1;
            }
            let fate = fate_of(run);
            let agent_no_changes = run.reason == Some(OutcomeReason::AgentNoChanges);
            let lock_skip = run.reason == Some(OutcomeReason::TaskLocked);
            let mut one = Tally {
                occurrences: 1,
                skipped: (run.status == RunStatus::Skipped).into(),
                no_changes: (run.status == RunStatus::NoChanges).into(),
                lock_skips: lock_skip.into(),
                last_lock_skip: lock_skip.then_some(run.finished_at.unwrap_or(run.created_at)),
                followed_up: run.follow_up.is_some().into(),
                resolved: (run.follow_up == Some(true)).into(),
                ..Tally::default()
            };
            match fate {
                Fate::Idle => {}
                Fate::Avoided => one.avoided = 1,
                Fate::CheckFailed => one.check_failures = 1,
                Fate::Executed => {
                    one.executions = 1;
                    one.changes = (run.status == RunStatus::Success).into();
                    one.failed =
                        matches!(run.status, RunStatus::Failed | RunStatus::TimedOut).into();
                    one.asked = run.asked().into();
                    // A resume restarts the clock, so this is the last segment.
                    if let (Some(from), Some(to)) = (run.started_at, run.finished_at)
                        && to >= from
                    {
                        one.timed = 1;
                        one.busy_secs = (to - from).as_seconds_f64();
                    }
                    if run.agent || agent_no_changes {
                        one.sessions = 1;
                        // A conversation that is no transcript file cannot be read.
                        match run
                            .transcript
                            .as_deref()
                            .map_or(Reading::Unavailable, &reading)
                        {
                            Reading::Known(lines) => {
                                one.read = 1;
                                one.read_changes = one.changes;
                                for line in lines {
                                    one.spend += line.spend;
                                    models.entry(line.model.as_str()).or_default()[period]
                                        [line.role.index()] += line.spend;
                                }
                            }
                            Reading::Pending => one.pending = 1,
                            Reading::Unavailable => {}
                        }
                    }
                }
            }
            if agent_no_changes {
                one.no_change_spend = NoChangeSpend {
                    runs: 1,
                    read: (one.spend.requests > 0).into(),
                    spend: one.spend,
                };
            }
            periods[period].absorb(&one);
            let task = tasks[period].entry(run.task_id.as_str()).or_default();
            task.absorb(&one);
            task.no_change_streak = if agent_no_changes {
                task.no_change_streak + 1
            } else {
                0
            };
        }
        Self {
            periods,
            reasons,
            tasks: tasks.map(|tasks| {
                tasks
                    .into_iter()
                    .map(|(task, tally)| (task.to_owned(), tally))
                    .collect()
            }),
            models: models
                .into_iter()
                .map(|(model, spend)| (model.to_owned(), spend))
                .collect(),
        }
    }

    /// What `role` was paid in `period`, over every model.
    pub fn paid(&self, period: usize, role: Role) -> Spend {
        self.models
            .values()
            .map(|periods| periods[period][role.index()])
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::costs::Line;
    use crate::store::insights::Wait;
    use std::collections::HashMap;
    use std::path::PathBuf;

    fn now() -> DateTime<Utc> {
        "2026-12-01T00:00:00Z".parse().unwrap()
    }

    /// A run of `task` recorded `age` before `now` that never started.
    fn run(task: &str, age: TimeDelta, status: RunStatus) -> RunFacts {
        RunFacts {
            id: task.into(),
            task_id: task.into(),
            created_at: now() - age,
            first_started_at: None,
            started_at: None,
            finished_at: None,
            status,
            reason: None,
            agent: false,
            transcript: None,
            waits: Vec::new(),
            review_block: None,
            follow_up: None,
        }
    }

    /// The same run after its only segment ended `minutes` after its start.
    fn started(task: &str, age: TimeDelta, status: RunStatus, minutes: i64) -> RunFacts {
        let mut run = run(task, age, status);
        run.first_started_at = Some(run.created_at);
        run.started_at = run.first_started_at;
        run.finished_at = Some(run.created_at + TimeDelta::minutes(minutes));
        run
    }

    /// The same run with the omp conversation saved at `transcript`.
    fn executed(
        task: &str,
        age: TimeDelta,
        status: RunStatus,
        minutes: i64,
        transcript: &str,
    ) -> RunFacts {
        let mut run = started(task, age, status, minutes);
        run.agent = true;
        run.transcript = Some(PathBuf::from(transcript));
        run
    }

    fn day() -> TimeDelta {
        TimeDelta::days(1)
    }

    fn line(role: Role, model: &str, cost: f64, unpriced: u64) -> Line {
        Line {
            role,
            model: model.into(),
            spend: Spend {
                cost,
                requests: 1,
                unpriced,
            },
        }
    }

    /// A report over `days`, with the sessions of `usage` read and every
    /// other session's transcript gone.
    fn report(runs: &[RunFacts], usage: &[(&str, Vec<Line>)], days: u32) -> Report {
        let usage: HashMap<&Path, &[Line]> = usage
            .iter()
            .map(|(transcript, lines)| (Path::new(transcript), lines.as_slice()))
            .collect();
        Report::new(
            runs,
            |transcript| {
                usage
                    .get(transcript)
                    .copied()
                    .map_or(Reading::Unavailable, Reading::Known)
            },
            days,
            now(),
        )
    }

    #[test]
    fn only_a_run_that_reached_omp_is_an_execution_and_preflight_answers_for_the_rest() {
        let mut preparing = started("a", day(), RunStatus::Starting, 0);
        preparing.finished_at = None;
        let runs = [
            executed("a", day(), RunStatus::Success, 10, "/s1"),
            executed("a", day(), RunStatus::NoChanges, 20, "/s2"),
            // Preflight had nothing to do, three times.
            started("a", day(), RunStatus::NoChanges, 1),
            started("a", day(), RunStatus::NoChanges, 1),
            started("a", day(), RunStatus::NoChanges, 1),
            // A check failed.
            started("a", day(), RunStatus::Skipped, 1),
            // The worktree could not be prepared.
            started("a", day(), RunStatus::Failed, 0),
            preparing,
            run("a", day(), RunStatus::Skipped),
            run("a", day(), RunStatus::Missed),
            run("a", day(), RunStatus::Queued),
            run("a", day(), RunStatus::Cancelled),
        ];
        let report = report(&runs, &[], 7);
        let tally = &report.periods[0];

        assert_eq!(
            (tally.occurrences, tally.executions, tally.changes),
            (12, 3, 1)
        );
        assert_eq!(
            (tally.avoided, tally.check_failures, tally.failed),
            (3, 1, 1)
        );
        assert_eq!(tally.avoidance(), Some(0.5));
        assert_eq!(tally.failure_rate(), Some(1.0 / 3.0));
        assert_eq!(tally.mean_secs(), Some(600.0));
        // Only the two conversations could have spent anything.
        assert_eq!((tally.sessions, tally.unavailable()), (2, 2));
        assert_eq!(report.tasks[0]["a"].executions, 3);
    }

    #[test]
    fn what_is_not_known_is_not_zero() {
        // Preflight ended the only run: nothing ran, so nothing was spent.
        let idle = report(&[started("a", day(), RunStatus::NoChanges, 1)], &[], 7);
        let tally = &idle.periods[0];
        assert_eq!((tally.cost(), tally.partial()), (Some(0.0), false));
        assert_eq!(tally.avoidance(), Some(1.0));
        assert_eq!(
            (
                tally.failure_rate(),
                tally.attention_rate(),
                tally.mean_secs(),
                tally.cost_per_change()
            ),
            (None, None, None, None)
        );
        assert_eq!(idle.periods[1].avoidance(), None);

        // omp ran. One transcript is gone, one conversation is no file, and
        // the third is still running and not looked at yet.
        let mut foreign = executed("a", day(), RunStatus::Success, 10, "/unused");
        foreign.transcript = None;
        let mut running = executed("a", day(), RunStatus::Working, 0, "/running");
        running.finished_at = None;
        let runs = [
            executed("a", day(), RunStatus::Success, 10, "/gone"),
            foreign,
            running,
        ];
        let unread = Report::new(
            &runs,
            |transcript| {
                if transcript == Path::new("/running") {
                    Reading::Pending
                } else {
                    Reading::Unavailable
                }
            },
            7,
            now(),
        );
        let tally = &unread.periods[0];
        assert_eq!(
            (tally.sessions, tally.pending, tally.unavailable()),
            (3, 1, 2)
        );
        assert_eq!((tally.cost(), tally.cost_per_change()), (None, None));
        assert!(tally.partial());
        // The run that has not ended has no length yet.
        assert_eq!(tally.mean_secs(), Some(600.0));
    }

    #[test]
    fn cost_per_change_counts_only_the_executions_whose_usage_is_read() {
        let runs = [
            executed("a", day(), RunStatus::Success, 10, "/change"),
            executed("a", day(), RunStatus::NoChanges, 10, "/nothing"),
            executed("b", day(), RunStatus::Success, 10, "/gone"),
            executed("b", day(), RunStatus::Success, 10, "/unpriced"),
        ];
        let usage = [
            (
                "/change",
                vec![
                    line(Role::Main, "anthropic/main", 6.0, 0),
                    line(Role::Advisor, "openai/advisor", 1.5, 0),
                ],
            ),
            ("/nothing", vec![line(Role::Main, "anthropic/main", 0.5, 0)]),
            ("/unpriced", vec![line(Role::Main, "openai/new", 0.0, 1)]),
        ];
        let report = report(&runs, &usage, 7);

        let all = &report.periods[0];
        assert_eq!((all.changes, all.sessions, all.read), (3, 4, 3));
        assert_eq!((all.cost(), all.partial()), (Some(8.0), true));
        assert_eq!(all.cost_per_change(), Some(4.0));

        let a = &report.tasks[0]["a"];
        assert_eq!((a.cost(), a.partial()), (Some(8.0), false));
        assert_eq!(a.cost_per_change(), Some(8.0));
        // The one change of `b` whose usage is read has no price.
        let b = &report.tasks[0]["b"];
        assert_eq!((b.cost(), b.partial()), (Some(0.0), true));
        assert_eq!(b.cost_per_change(), Some(0.0));

        let main = &report.models["anthropic/main"][0][Role::Main.index()];
        assert_eq!((main.cost, main.requests), (6.5, 2));
        assert_eq!(
            report.models["openai/advisor"][0][Role::Advisor.index()].cost,
            1.5
        );
        assert_eq!(
            report.models["openai/new"][0][Role::Main.index()].unpriced,
            1
        );
    }

    #[test]
    fn a_run_belongs_to_the_period_it_was_recorded_in() {
        let week = TimeDelta::days(7);
        let second = TimeDelta::seconds(1);
        let runs = [
            executed("new", week, RunStatus::Success, 10, "/new"),
            executed("old", week + second, RunStatus::Failed, 30, "/old"),
            executed("old", week * 2, RunStatus::Success, 30, "/older"),
            executed("gone", week * 2 + second, RunStatus::Success, 30, "/oldest"),
        ];
        let usage = [
            ("/new", vec![line(Role::Main, "anthropic/main", 2.0, 0)]),
            ("/old", vec![line(Role::Main, "anthropic/main", 3.0, 0)]),
            ("/older", vec![line(Role::Main, "anthropic/main", 4.0, 0)]),
            ("/oldest", vec![line(Role::Main, "anthropic/main", 8.0, 0)]),
        ];

        let report_7 = report(&runs, &usage, 7);
        let [current, previous] = &report_7.periods;
        assert_eq!((current.executions, current.cost()), (1, Some(2.0)));
        assert_eq!((previous.executions, previous.failed), (2, 1));
        assert_eq!(previous.cost(), Some(7.0));
        // The tasks of a period are those with a run in it.
        assert_eq!(report_7.tasks[0].keys().collect::<Vec<_>>(), ["new"]);
        assert_eq!(report_7.tasks[1].keys().collect::<Vec<_>>(), ["old"]);
        assert_eq!(report_7.tasks[1]["old"].failure_rate(), Some(0.5));
        let paid = &report_7.models["anthropic/main"];
        assert_eq!(
            (
                paid[0][Role::Main.index()].cost,
                paid[1][Role::Main.index()].cost
            ),
            (2.0, 7.0)
        );

        let report_14 = report(&runs, &usage, 14);
        let [current, previous] = &report_14.periods;
        assert_eq!((current.executions, current.cost()), (3, Some(9.0)));
        assert_eq!((previous.executions, previous.cost()), (1, Some(8.0)));
    }

    #[test]
    fn a_resumed_run_is_timed_by_its_last_segment_and_counts_as_having_asked() {
        let mut resumed = executed("a", day(), RunStatus::Success, 0, "/s");
        // The human answered six hours later; omp then worked five minutes.
        let answered = resumed.created_at + TimeDelta::hours(6);
        resumed.waits.push(Wait {
            kind: WaitKind::Human,
            since: resumed.created_at,
            until: Some(answered),
        });
        resumed.started_at = Some(answered);
        resumed.finished_at = Some(answered + TimeDelta::minutes(5));
        let mut waiting = executed("a", day(), RunStatus::Attention, 0, "/w");
        waiting.waits.push(Wait {
            kind: WaitKind::Human,
            since: waiting.created_at,
            until: None,
        });
        waiting.finished_at = None;
        let runs = [
            resumed,
            waiting,
            executed("a", day(), RunStatus::Success, 15, "/t"),
            executed("a", day(), RunStatus::TimedOut, 60, "/u"),
        ];
        let report = report(&runs, &[], 7);
        let tally = &report.periods[0];

        assert_eq!(tally.mean_secs(), Some(1600.0));
        assert_eq!(tally.attention_rate(), Some(0.5));
        assert_eq!(tally.failure_rate(), Some(0.25));
    }
}
