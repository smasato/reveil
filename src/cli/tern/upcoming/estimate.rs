//! What an occurrence is expected to cost, judged by its task's recent runs.

use crate::cli::tern::format_duration;
use crate::model::RunRecord;
use crate::paths::Paths;
use crate::store::Store;
use crate::store::timeline::{LaunchHistory, PendingCheck, ProbeProgress, Sampled};
use chrono::{DateTime, TimeDelta, Utc};
use eyre::Result;
use std::collections::{BTreeSet, HashMap};

/// Scheduled occurrences sampled per task, newest first.
pub(super) const SAMPLE: usize = 50;
/// How far back the sample reaches.
pub(super) const WINDOW_DAYS: i64 = 30;
/// History moves slowly next to the dashboard's refresh.
const MAX_AGE: TimeDelta = TimeDelta::minutes(1);

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Phase {
    pub weight: f64,
    pub secs: f64,
}

impl Phase {
    fn measured(count: u32, total: TimeDelta, occurrences: u32) -> Self {
        if count == 0 {
            return Self::default();
        }
        Self {
            weight: (f64::from(count) / f64::from(occurrences)).min(1.0),
            secs: total.as_seconds_f64() / f64::from(count),
        }
    }

    pub fn load(self) -> f64 {
        self.weight * self.secs
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Estimate {
    /// Settled occurrences in the sample.
    pub occurrences: u32,
    /// Runs in the sample that started omp.
    pub launched: u32,
    /// Chance that an occurrence starts omp.
    pub rate: f64,
    /// Mean seconds a started run kept its slot; 0 when none started.
    pub run_secs: f64,
    pub probe: Phase,
    pub stopped: Phase,
    pub preparation_secs: f64,
    pub worktree_secs: f64,
}

impl Estimate {
    /// `None` without a sample, and when runs started omp but none of them
    /// has ended: then the chance is known and the cost is not.
    pub fn new(history: LaunchHistory) -> Option<Self> {
        let (rate, run_secs) = if history.launched == 0 {
            if history.occurrences == 0 {
                return None;
            }
            (0.0, 0.0)
        } else if history.timed == 0 {
            return None;
        } else {
            (
                // An early run is no occurrence of its own, so launches can
                // outnumber the occurrences they covered.
                (f64::from(history.launched) / f64::from(history.occurrences)).min(1.0),
                history.busy.as_seconds_f64() / f64::from(history.timed),
            )
        };
        let startup = history.startup;
        let probe = Phase::measured(startup.probes, startup.probing, history.occurrences);
        let stopped = Phase::measured(startup.stops, startup.stopped, history.occurrences);
        let before_prompt =
            startup.before_prompt.as_seconds_f64() / f64::from(history.timed.max(1));
        let preparation_secs = probe.load() + stopped.load() + rate * before_prompt;
        let worktree_secs = startup.worktree.as_seconds_f64()
            / f64::from(
                history
                    .occurrences
                    .max(history.launched + startup.stops)
                    .max(1),
            );
        Some(Self {
            occurrences: history.occurrences,
            launched: history.launched,
            rate,
            run_secs,
            probe,
            stopped,
            preparation_secs,
            worktree_secs,
        })
    }

    /// Expected slot time. A launched run already includes its own setup.
    pub fn load_secs(&self) -> f64 {
        self.probe.load() + self.stopped.load() + self.rate * self.run_secs
    }

    /// A queued continuation has already passed its probe. Condition the
    /// remaining outcomes on reaching the resource reservation.
    pub fn after_probe(mut self) -> Self {
        self.probe = Phase::default();
        let weight = self.rate + self.stopped.weight;
        if weight > 0.0 {
            self.rate /= weight;
            self.stopped.weight /= weight;
        }
        self
    }

    pub fn duration(&self) -> f64 {
        self.probe.secs + self.run_secs.max(self.stopped.secs)
    }
}

/// Why `sample` gives no estimate. `unreadable` says that the history
/// could not be read at all.
pub(super) fn missing(sample: LaunchHistory, unreadable: bool) -> &'static str {
    if unreadable {
        "history_unreadable"
    } else if sample.launched > 0 {
        "no_finished_run"
    } else {
        "no_history"
    }
}

/// A length of omp time, to the minute once it reaches one.
pub(super) fn span(secs: f64) -> String {
    let secs = secs.round() as u64;
    let shown = if secs < 60 {
        secs
    } else {
        (secs + 30) / 60 * 60
    };
    format_duration(shown)
}

/// The samples of tasks with history, each beside what it says.
type Samples = HashMap<String, (LaunchHistory, Option<Estimate>)>;

fn samples(history: HashMap<String, LaunchHistory>) -> Samples {
    history
        .into_iter()
        .map(|(task, history)| (task, (history, Estimate::new(history))))
        .collect()
}

/// What the store says of the load ahead: samples refreshed at most once
/// per [`MAX_AGE`], and the currently saved checks and tracked runs.
#[derive(Default)]
pub(super) struct Estimates {
    /// By the scheduled occurrences of each task.
    by_task: Samples,
    /// By the extra checks of each task that has one pending.
    checks: Samples,
    /// Checks that have not expired, in the order dispatch takes them.
    pub pending: Vec<PendingCheck>,
    /// Runs that hold a slot, wait for one or keep their task locked, in
    /// the order dispatch takes them.
    pub tracked: Vec<RunRecord>,
    pub probes: HashMap<String, ProbeProgress>,
    read_at: Option<DateTime<Utc>>,
}

impl Estimates {
    /// Refresh dispatch state and sample history when it is stale. A
    /// failed reading leaves nothing rather than what is outdated.
    pub fn refresh<'a>(
        &mut self,
        paths: &Paths,
        tasks: impl IntoIterator<Item = &'a str>,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let result = self.read(paths, tasks, now);
        if result.is_err() {
            *self = Self::default();
        }
        result
    }

    fn read<'a>(
        &mut self,
        paths: &Paths,
        tasks: impl IntoIterator<Item = &'a str>,
        now: DateTime<Utc>,
    ) -> Result<()> {
        // The schedule is useful before the daemon ever ran.
        if !paths.database.try_exists()? {
            *self = Self {
                read_at: Some(now),
                ..Self::default()
            };
            return Ok(());
        }
        let store = Store::open_readonly(&paths.database)?;
        let since = now - TimeDelta::days(WINDOW_DAYS);
        if self.read_at.is_none_or(|at| (now - at).abs() >= MAX_AGE) {
            self.by_task =
                samples(store.launch_history(Sampled::Occurrences, tasks, since, SAMPLE)?);
            self.checks.clear();
            self.read_at = Some(now);
        }

        let pending = store.pending_checks(now)?;
        let checked: BTreeSet<&str> = pending
            .iter()
            .map(|pending| pending.check.task_id.as_str())
            .filter(|task| !self.checks.contains_key(*task))
            .collect();
        if !checked.is_empty() {
            let mut history =
                store.launch_history(Sampled::FollowUps, checked.iter().copied(), since, SAMPLE)?;
            self.checks.extend(checked.into_iter().map(|task| {
                // Remember checks without history, too, until sampling is due.
                let sample = history.remove(task).unwrap_or_default();
                (task.to_owned(), (sample, Estimate::new(sample)))
            }));
        }
        self.pending = pending;
        self.tracked = store.tracked()?;
        self.probes = store.probe_progress(&self.tracked)?;
        Ok(())
    }

    /// What the scheduled occurrences of `task` are expected to cost.
    pub fn get(&self, task: &str) -> Option<Estimate> {
        self.by_task.get(task)?.1
    }

    /// The runs behind a task's estimate, or behind its lack of one; empty
    /// for a task without history.
    pub fn sample(&self, task: &str) -> LaunchHistory {
        self.by_task
            .get(task)
            .map(|(sample, _)| *sample)
            .unwrap_or_default()
    }

    /// What an extra check of `task` is expected to cost. Only a task with
    /// a pending check has its checks sampled.
    pub fn check(&self, task: &str) -> Option<Estimate> {
        self.checks.get(task)?.1
    }

    /// The checks behind that estimate, or behind its lack of one.
    pub fn check_sample(&self, task: &str) -> LaunchHistory {
        self.checks
            .get(task)
            .map(|(sample, _)| *sample)
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::timeline::testing::launched;

    fn history(occurrences: u32, launched: u32, timed: u32, busy_secs: i64) -> LaunchHistory {
        LaunchHistory {
            occurrences,
            launched,
            timed,
            busy: TimeDelta::seconds(busy_secs),
            ..Default::default()
        }
    }

    #[test]
    fn no_slot_use_costs_nothing_but_an_untimed_start_is_unknown() {
        let idle = Estimate::new(history(40, 0, 0, 0)).unwrap();
        assert_eq!((idle.rate, idle.load_secs()), (0.0, 0.0));
        // Started, still running or blocked: a zero cost would be a guess.
        assert_eq!(Estimate::new(history(3, 1, 0, 0)), None);
        assert_eq!(Estimate::new(LaunchHistory::default()), None);
    }

    #[test]
    fn load_is_the_launch_rate_times_the_mean_timed_run() {
        // 10 of 40 started; the 8 that ended took 80 minutes together.
        let estimate = Estimate::new(history(40, 10, 8, 4800)).unwrap();
        assert_eq!(estimate.rate, 0.25);
        assert_eq!(estimate.run_secs, 600.0);
        assert_eq!(estimate.load_secs(), 150.0);
    }

    #[test]
    fn early_runs_cannot_push_the_rate_past_certainty() {
        let only_early = Estimate::new(history(0, 2, 2, 120)).unwrap();
        assert_eq!((only_early.rate, only_early.run_secs), (1.0, 60.0));
        let more_starts = Estimate::new(history(3, 5, 5, 500)).unwrap();
        assert_eq!(more_starts.rate, 1.0);
    }

    #[test]
    fn spans_round_to_the_minute_but_keep_seconds_below_one() {
        assert_eq!(span(0.0), "0s");
        assert_eq!(span(59.4), "59s");
        assert_eq!(span(59.6), "1m");
        assert_eq!(span(89.0), "1m");
        assert_eq!(span(90.0), "2m");
        assert_eq!(span(3570.0), "1h");
        assert_eq!(span(11_820.0), "3h 17m");
        assert_eq!(span(93_600.0), "1d 2h");
        assert_eq!(span(93_720.0), "1d 2h");
    }

    #[test]
    fn a_reading_is_kept_for_a_minute_and_dropped_when_the_next_one_fails() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths {
            config: dir.path().join("config.toml"),
            state_dir: dir.path().to_owned(),
            socket: dir.path().join("daemon.sock"),
            database: dir.path().join("state.sqlite3"),
            runs_dir: dir.path().join("runs"),
        };
        let now: DateTime<Utc> = "2026-12-13T00:00:00Z".parse().unwrap();
        let mut estimates = Estimates::default();
        // No store yet: no history, and no error either.
        estimates.refresh(&paths, ["job"], now).unwrap();
        assert_eq!(estimates.get("job"), None);

        let mut store = Store::open(&paths.database).unwrap();
        let hour = launched("r1", "job", now - TimeDelta::hours(2), 3600);
        store.save(&hour, "finished").unwrap();
        drop(store);
        estimates
            .refresh(&paths, ["job"], now + TimeDelta::seconds(59))
            .unwrap();
        assert_eq!(estimates.get("job"), None);
        estimates
            .refresh(&paths, ["job"], now + TimeDelta::seconds(60))
            .unwrap();
        assert_eq!(estimates.get("job").unwrap().load_secs(), 3600.0);
        assert_eq!(estimates.sample("job").launched, 1);

        std::fs::write(&paths.database, "not a database").unwrap();
        let later = now + TimeDelta::minutes(5);
        assert!(estimates.refresh(&paths, ["job"], later).is_err());
        assert_eq!(estimates.get("job"), None);
        assert_eq!(estimates.sample("job"), LaunchHistory::default());
    }
}
