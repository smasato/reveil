//! `reveil report daily` and `reveil report weekly`.
//!
//! Both read the store once and the omp transcripts of the runs they cover.
//! Only which runs wait for a merge is asked of a running daemon, the way
//! `reveil attention` asks it. The daily report takes the runs whose first
//! result fell in its period and prices the requests made in that period.
//! The weekly report takes the runs that were due in its period and prices
//! each of them whole. Nothing is written, and nothing outside this machine
//! is asked: a pull request is a link here, its state is not looked up.

mod daily;
mod markdown;
mod weekly;

use std::collections::{BTreeMap, HashSet};
use std::io;
use std::path::Path;

use chrono::{DateTime, Local, TimeDelta, Utc};
use eyre::{Result, bail};
use serde_json::{Map, Value, json};

use super::{reports, task_store, tern};
use crate::costs::{self, Line, Spend};
use crate::model::{CommandError, ErrorCode, RunRecord, RunStatus};
use crate::paths::Paths;
use crate::store::Store;
use crate::store::periodic::{PeriodRun, Scope};

/// How far ahead the weekly report's load forecast looks.
const FORECAST: &str = "7d";

/// The longest period a report covers. A report reads every transcript of
/// its period each time it is made, and keeps nothing for the next one.
const MAX_SPAN: TimeDelta = TimeDelta::days(31);

/// The categories of `reveil attention --all` that ask nothing of a human.
const NO_ACTION: [&str; 2] = ["waiting_for_merge", "released"];

/// The reason of a run whose events do not say what gave it its status.
const UNRECORDED: &str = "unrecorded";

/// What a session's transcripts say it spent. `None` when they are gone.
type Spent = io::Result<Option<Vec<Line>>>;

/// How a report reads the session saved at a path.
type Reader<'a> = &'a dyn Fn(&Path) -> Spent;

/// The report for `period`, `daily` or `weekly`, over `[since, until)`.
/// Both bounds are RFC 3339. `until` defaults to now and `since` to a day or
/// a week before `until`.
pub(super) async fn build(
    paths: &Paths,
    period: &str,
    since: Option<&str>,
    until: Option<&str>,
) -> Result<Value> {
    let now = Utc::now();
    let period = Period::parse(period)?;
    let window = Window::new(period.span(), since, until, now)?;
    // Only a running daemon knows which runs wait for a merge.
    let attention = reports::attention(paths, true).await?;
    let store = task_store(paths)?;
    let source = Source {
        store: store.as_ref(),
        now,
    };
    match period {
        Period::Daily => {
            let spent =
                |transcript: &Path| costs::session_spend(transcript, window.since, window.until);
            daily::report(&source, window, attention, &spent)
        }
        Period::Weekly => {
            let schedule = tern::upcoming::schedule_json(paths, FORECAST, Some("hour"), true);
            weekly::report(
                &source,
                window,
                attention,
                weekly::forecast(schedule),
                &costs::total_spend,
            )
        }
    }
}

/// `report`, as [`build`] returns it, in Markdown for a person to read, with
/// every time on the local clock.
pub(super) fn markdown(report: &Value) -> String {
    markdown::render(report, &|at| at.with_timezone(&Local).fixed_offset())
}

fn invalid(message: String) -> eyre::Report {
    CommandError::new(ErrorCode::InvalidArguments, message).into()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Period {
    Daily,
    Weekly,
}

impl Period {
    fn parse(name: &str) -> Result<Self> {
        match name {
            "daily" => Ok(Self::Daily),
            "weekly" => Ok(Self::Weekly),
            other => Err(invalid(format!(
                "the report period is daily or weekly, not '{other}'"
            ))),
        }
    }

    /// How long the period is unless `--since` says otherwise.
    fn span(self) -> TimeDelta {
        match self {
            Self::Daily => TimeDelta::days(1),
            Self::Weekly => TimeDelta::days(7),
        }
    }
}

/// The period `[since, until)` a report covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Window {
    since: DateTime<Utc>,
    until: DateTime<Utc>,
}

impl Window {
    fn new(
        span: TimeDelta,
        since: Option<&str>,
        until: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<Self> {
        let until = match until {
            Some(raw) => instant("--until", raw)?,
            None => now,
        };
        let since = match since {
            Some(raw) => instant("--since", raw)?,
            None => until
                .checked_sub_signed(span)
                .ok_or_else(|| invalid("--until is too early for a report to start".into()))?,
        };
        if since >= until {
            return Err(invalid("--since must be earlier than --until".into()));
        }
        if until - since > MAX_SPAN {
            return Err(invalid(format!(
                "a report covers at most {} days; `reveil insights` sums longer spans",
                MAX_SPAN.num_days()
            )));
        }
        Ok(Self { since, until })
    }

    fn contains(&self, at: DateTime<Utc>) -> bool {
        (self.since..self.until).contains(&at)
    }

    /// The period of the same length that ends where this one starts.
    fn previous(&self) -> Option<Self> {
        let since = self.since.checked_sub_signed(self.until - self.since)?;
        Some(Self {
            since,
            until: self.since,
        })
    }
}

fn instant(flag: &str, raw: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw.trim())
        .map(|at| at.with_timezone(&Utc))
        .map_err(|_| {
            invalid(format!(
                "{flag} takes an RFC 3339 time like 2026-11-03T09:00:00+09:00, not {raw:?}"
            ))
        })
}

/// Where a report reads what it says.
struct Source<'a> {
    /// None before the daemon first ran. Every count is zero then.
    store: Option<&'a Store>,
    now: DateTime<Utc>,
}

impl Source<'_> {
    fn runs(
        &self,
        scope: Scope,
        since: DateTime<Utc>,
        until: DateTime<Utc>,
    ) -> Result<Vec<PeriodRun>> {
        match self.store {
            Some(store) => store.period_runs(scope, since, until),
            None => Ok(Vec::new()),
        }
    }

    /// The runs the daemon still tracks: on their way, holding their task,
    /// or kept for a resume.
    fn tracked(&self) -> Result<Vec<RunRecord>> {
        match self.store {
            Some(store) => store.tracked(),
            None => Ok(Vec::new()),
        }
    }

    /// `rows`, the list of `reveil attention --all`, counted by category,
    /// each row with how long its run has held its task. This is the state
    /// now, whatever period the report covers.
    fn attention(&self, tracked: &[RunRecord], rows: Value) -> Result<Value> {
        let Value::Array(mut rows) = rows else {
            bail!("the attention list is not a list");
        };
        let mut counts = BTreeMap::<String, u64>::new();
        let mut needs_action = 0u64;
        for row in &mut rows {
            let category = row["category"].as_str().unwrap_or_default();
            needs_action += u64::from(!NO_ACTION.contains(&category));
            *counts.entry(category.to_owned()).or_default() += 1;
            let run = row["run_id"]
                .as_str()
                .and_then(|id| tracked.iter().find(|run| run.id == id));
            let since = match (self.store, run) {
                (Some(store), Some(run)) => store.trail(run)?.blocked_since,
                _ => None,
            };
            row["since"] = json!(since);
            row["waiting_secs"] = json!(since.map(|since| seconds(since, self.now)));
        }
        Ok(object([
            ("needs_action", needs_action.into()),
            ("counts", json!(counts)),
            ("runs", Value::Array(rows)),
        ]))
    }
}

/// The runs of `tracked` that are queued or under way.
fn active(tracked: &[RunRecord]) -> Value {
    let mut tasks: Vec<&str> = Vec::new();
    let mut runs = Vec::new();
    for run in tracked {
        if run.status != RunStatus::Queued && !run.status.holds_slot() {
            continue;
        }
        if !tasks.contains(&run.task_id.as_str()) {
            tasks.push(&run.task_id);
        }
        runs.push(json!({
            "run_id": run.id,
            "task_id": run.task_id,
            "status": run.status,
        }));
    }
    object([
        ("count", runs.len().into()),
        ("tasks", json!(tasks)),
        ("runs", Value::Array(runs)),
    ])
}

/// A JSON object of `fields` in their order. Unlike `json!` it takes each
/// value as it is, without copying it.
fn object<const N: usize>(fields: [(&str, Value); N]) -> Value {
    Value::from_iter(fields)
}

/// Seconds from `since` to `until`, never negative.
fn seconds(since: DateTime<Utc>, until: DateTime<Utc>) -> f64 {
    (until - since).as_seconds_f64().max(0.0)
}

/// The name `status` has in the store and in JSON.
fn status_name(status: RunStatus) -> String {
    match json!(status) {
        Value::String(name) => name,
        other => other.to_string(),
    }
}

/// Where a report lists `status`: results first, then what went wrong, what
/// never ran, and what is still on its way.
fn rank(status: RunStatus) -> u8 {
    match status {
        RunStatus::Success => 0,
        RunStatus::NoChanges => 1,
        RunStatus::Attention => 2,
        RunStatus::Failed => 3,
        RunStatus::TimedOut => 4,
        RunStatus::Interrupted => 5,
        RunStatus::Unknown => 6,
        RunStatus::Skipped => 7,
        RunStatus::Missed => 8,
        RunStatus::Cancelled => 9,
        RunStatus::Queued => 10,
        RunStatus::Starting => 11,
        RunStatus::Working => 12,
    }
}

/// Runs counted by status.
#[derive(Clone, Debug, Default)]
struct ByStatus(Vec<(RunStatus, u32)>);

impl ByStatus {
    fn add(&mut self, status: RunStatus) {
        match self.0.iter_mut().find(|(known, _)| *known == status) {
            Some((_, count)) => *count += 1,
            None => self.0.push((status, 1)),
        }
    }

    /// The statuses that occur, in the order of [`rank`]: the order a table
    /// lists them in, whatever order a JSON object keeps.
    fn names(&self) -> Value {
        let mut statuses: Vec<RunStatus> = self.0.iter().map(|(status, _)| *status).collect();
        statuses.sort_by_key(|status| rank(*status));
        statuses.into_iter().map(status_name).collect()
    }

    /// `{"success": 3, …}`, in the order of [`rank`].
    fn json(&self) -> Value {
        let mut counts = self.0.clone();
        counts.sort_by_key(|(status, _)| rank(*status));
        counts
            .into_iter()
            .map(|(status, count)| (status_name(status), Value::from(count)))
            .collect::<Map<String, Value>>()
            .into()
    }
}

/// Whether `run` still keeps its task from running again.
fn blocks(run: &RunRecord) -> bool {
    (run.status.blocks_task() && !run.released) || run.awaiting_stop
}

/// Why `run` has its current status: the kind of the event that gave it,
/// or the reason saved with an event that has no kind of its own.
fn reason(run: &PeriodRun) -> Option<&str> {
    let cause = run.trail.cause.as_ref()?;
    Some(cause.kind.as_deref().unwrap_or(&cause.reason))
}

/// Whether `run` ended before omp started with nothing to look into. Such
/// runs are counted, not listed one by one.
fn quiet(run: &PeriodRun) -> bool {
    !run.agent_started
        && matches!(
            run.run.status,
            RunStatus::NoChanges | RunStatus::Skipped | RunStatus::Missed | RunStatus::Cancelled
        )
}

/// Why runs ended without changes or never ran, counted by status.
#[derive(Default)]
struct Reasons<'a>(Vec<(RunStatus, BTreeMap<&'a str, u32>)>);

impl<'a> Reasons<'a> {
    fn add(&mut self, run: &'a PeriodRun) {
        let status = run.run.status;
        if !matches!(
            status,
            RunStatus::NoChanges | RunStatus::Skipped | RunStatus::Missed | RunStatus::Cancelled
        ) {
            return;
        }
        let index = match self.0.iter().position(|(known, _)| *known == status) {
            Some(index) => index,
            None => {
                self.0.push((status, BTreeMap::new()));
                self.0.len() - 1
            }
        };
        *self.0[index]
            .1
            .entry(reason(run).unwrap_or(UNRECORDED))
            .or_default() += 1;
    }

    /// `{"no_changes": {"preflight_empty": 12, …}, …}`.
    fn json(&self) -> Value {
        let mut groups: Vec<_> = self.0.iter().collect();
        groups.sort_by_key(|(status, _)| rank(*status));
        groups
            .into_iter()
            .map(|(status, reasons)| (status_name(*status), json!(reasons)))
            .collect::<Map<String, Value>>()
            .into()
    }
}

/// The occurrences among `runs` that were skipped, missed or cancelled,
/// counted by task and reason, each with what its latest one says.
fn skipped<'a>(runs: impl Iterator<Item = &'a PeriodRun>) -> Value {
    let mut groups = BTreeMap::<(&str, u8, &str), (u32, &PeriodRun)>::new();
    for run in runs {
        if !matches!(
            run.run.status,
            RunStatus::Skipped | RunStatus::Missed | RunStatus::Cancelled
        ) {
            continue;
        }
        let key = (
            run.run.task_id.as_str(),
            rank(run.run.status),
            reason(run).unwrap_or(UNRECORDED),
        );
        let group = groups.entry(key).or_insert((0, run));
        group.0 += 1;
        if run.run.scheduled_at >= group.1.run.scheduled_at {
            group.1 = run;
        }
    }
    groups
        .into_iter()
        .map(|((task, _, reason), (count, last))| {
            json!({
                "task_id": task,
                "status": last.run.status,
                "reason": reason,
                "count": count,
                "last_scheduled_at": last.run.scheduled_at,
                "summary": last.run.summary,
            })
        })
        .collect()
}

/// What became of reading a run's session.
enum Reading {
    Known(Vec<Line>),
    /// The transcript is gone, or the conversation is no transcript file.
    Missing,
    /// The transcript could not be read to its end.
    Unreadable,
}

/// Reads every session once, however many runs name it.
struct Sessions<'a> {
    read: Reader<'a>,
    seen: HashSet<&'a str>,
}

impl<'a> Sessions<'a> {
    fn new(read: Reader<'a>) -> Self {
        Self {
            read,
            seen: HashSet::new(),
        }
    }

    /// What the session of `run` spent. None for a run without a
    /// conversation, and for one whose session an earlier run answered for.
    fn reading(&mut self, run: &'a RunRecord) -> Option<Reading> {
        let session = run.native_session.as_ref()?;
        if session.agent != "omp" || session.kind != "path" {
            return Some(Reading::Missing);
        }
        if !self.seen.insert(&session.value) {
            return None;
        }
        Some(match (self.read)(Path::new(&session.value)) {
            Ok(Some(lines)) => Reading::Known(lines),
            Ok(None) => Reading::Missing,
            Err(_) => Reading::Unreadable,
        })
    }
}

/// What sessions spent, and how many of them could be read.
#[derive(Clone, Copy, Debug, Default)]
struct Cost {
    spend: Spend,
    /// Runs with a conversation of their own.
    sessions: u32,
    read: u32,
    missing: u32,
    unreadable: u32,
}

impl Cost {
    /// One session and what it is known to have spent.
    fn session(reading: &Reading) -> Self {
        let mut cost = Self {
            sessions: 1,
            ..Self::default()
        };
        match reading {
            Reading::Known(lines) => {
                cost.read = 1;
                for line in lines {
                    cost.spend += line.spend;
                }
            }
            Reading::Missing => cost.missing = 1,
            Reading::Unreadable => cost.unreadable = 1,
        }
        cost
    }

    fn add(&mut self, other: &Self) {
        self.spend += other.spend;
        self.sessions += other.sessions;
        self.read += other.read;
        self.missing += other.missing;
        self.unreadable += other.unreadable;
    }

    /// Whether the dollars leave something out: a session that is not read,
    /// or a request without a price.
    fn partial(&self) -> bool {
        self.read < self.sessions || self.spend.unpriced > 0
    }

    /// Dollars as far as they are known: a lower bound when partial, and
    /// unknown rather than zero when a partial amount comes to nothing.
    fn usd(&self) -> Option<f64> {
        (self.spend.cost > 0.0 || !self.partial()).then_some(self.spend.cost)
    }

    fn json(&self) -> Value {
        json!({
            "cost_usd": self.usd(),
            "partial": self.partial(),
            "requests": self.spend.requests,
            "unpriced_requests": self.spend.unpriced,
            "sessions": self.sessions,
            "sessions_read": self.read,
            "sessions_missing": self.missing,
            "sessions_unreadable": self.unreadable,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::costs::fixtures::reply;
    use crate::model::NativeSession;
    use crate::store::RunEvent;
    use crate::store::timeline::testing::{launched, run};
    use std::path::PathBuf;

    const PR: &str = "https://github.com/acme/app/pull/12";

    fn minute(minute: i64) -> DateTime<Utc> {
        "2026-10-11T00:00:00Z".parse::<DateTime<Utc>>().unwrap() + TimeDelta::minutes(minute)
    }

    fn day(day: i64) -> DateTime<Utc> {
        minute(day * 24 * 60)
    }

    fn rfc(at: DateTime<Utc>) -> String {
        at.to_rfc3339()
    }

    /// A state directory that no daemon serves and no config describes.
    fn paths(dir: &Path) -> Paths {
        Paths {
            config: dir.join("config.toml"),
            state_dir: dir.to_owned(),
            socket: dir.join("daemon.sock"),
            database: dir.join("state.sqlite3"),
            runs_dir: dir.join("runs"),
        }
    }

    /// The line of a transcript for a reply made at `at` that cost `dollars`.
    fn request(at: DateTime<Utc>, dollars: f64) -> String {
        let entry = json!({
            "type": "message",
            "timestamp": at,
            "message": {
                "role": "assistant",
                "provider": "anthropic",
                "model": "main",
                "usage": {"input": 10, "output": 5, "cost": {"total": dollars}},
            },
        });
        format!("{entry}\n")
    }

    /// Give `run` the omp conversation saved as `text` under `dir`.
    fn converse(run: &mut RunRecord, dir: &Path, text: &str) -> PathBuf {
        let transcript = dir.join(format!("{}.jsonl", run.id));
        std::fs::write(&transcript, text).unwrap();
        run.native_session = Some(NativeSession {
            source: "reveil:omp".into(),
            agent: "omp".into(),
            kind: "path".into(),
            value: transcript.to_string_lossy().into_owned(),
        });
        run.prompt_submitted = true;
        transcript
    }

    fn is_invalid(error: &eyre::Report) -> bool {
        matches!(
            error.downcast_ref::<CommandError>(),
            Some(CommandError {
                code: ErrorCode::InvalidArguments,
                ..
            })
        )
    }

    fn close(value: &Value, expected: f64) -> bool {
        value
            .as_f64()
            .is_some_and(|value| (value - expected).abs() < 1e-9)
    }

    #[test]
    fn a_period_ends_now_and_lasts_a_day_or_a_week_unless_told_otherwise() {
        let now = minute(0);
        let daily = Window::new(Period::Daily.span(), None, None, now).unwrap();
        assert_eq!((daily.since, daily.until), (day(-1), now));
        let weekly = Window::new(Period::Weekly.span(), None, None, now).unwrap();
        assert_eq!((weekly.since, weekly.until), (day(-7), now));
        assert_eq!(
            weekly.previous(),
            Some(Window {
                since: day(-14),
                until: day(-7),
            })
        );

        // The default start follows the end that was asked for.
        let earlier = Window::new(
            Period::Daily.span(),
            None,
            Some("2026-10-10T09:00:00+09:00"),
            now,
        )
        .unwrap();
        assert_eq!((earlier.since, earlier.until), (day(-2), day(-1)));
        let custom = Window::new(
            Period::Weekly.span(),
            Some(&rfc(minute(-90))),
            Some(&rfc(minute(-30))),
            now,
        )
        .unwrap();
        assert_eq!((custom.since, custom.until), (minute(-90), minute(-30)));
        // The start belongs to the period, the end does not.
        assert!(custom.contains(minute(-90)) && !custom.contains(minute(-30)));
        // Thirty-one days are the most a report covers.
        let month = Window::new(Period::Daily.span(), Some(&rfc(day(-31))), None, now);
        assert_eq!(month.unwrap().since, day(-31));

        for (since, until) in [
            (Some("yesterday"), None),
            (None, Some("7d")),
            (Some("2026-10-11T00:00:00Z"), Some("2026-10-11T00:00:00Z")),
            (Some("2026-10-12T00:00:00Z"), Some("2026-10-11T00:00:00Z")),
            (Some("2026-09-09T23:59:59Z"), Some("2026-10-11T00:00:00Z")),
        ] {
            let error = Window::new(Period::Daily.span(), since, until, now).unwrap_err();
            assert!(is_invalid(&error), "{since:?} {until:?}");
        }
        assert!(is_invalid(&Period::parse("monthly").unwrap_err()));
    }

    #[tokio::test]
    async fn before_the_daemon_ever_ran_both_reports_are_empty_and_say_so() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());

        let daily = build(&paths, "daily", None, None).await.unwrap();
        assert_eq!(daily["period"], "daily");
        assert_eq!(daily["overall"]["runs"], 0);
        assert_eq!(daily["attention"]["needs_action"], 0);
        assert_eq!(daily["active"]["count"], 0);
        // Nothing ran, so nothing was spent: zero, and known.
        assert_eq!(daily["cost"]["cost_usd"], 0.0);
        assert_eq!(daily["cost"]["partial"], false);
        let page = markdown(&daily);
        assert!(page.starts_with("# reveil 日次レポート\n"), "{page}");
        assert!(page.contains("## 人の対応が要るもの"), "{page}");
        assert!(page.ends_with('\n'));

        let weekly = build(&paths, "weekly", None, None).await.unwrap();
        assert_eq!(weekly["basis"], "scheduled_at");
        assert_eq!(weekly["overall"]["runs"], 0);
        assert_eq!(weekly["previous"]["overall"]["runs"], 0);
        // Without a configuration there is no schedule to forecast.
        assert!(weekly["forecast"]["error"].is_string());
        assert!(markdown(&weekly).starts_with("# reveil 週次レポート\n"));

        let error = build(&paths, "monthly", None, None).await.unwrap_err();
        assert!(is_invalid(&error));
        // Nothing was created to answer.
        assert!(!paths.database.exists());
    }

    #[tokio::test]
    async fn the_daily_report_counts_a_run_once_and_prices_only_the_requests_of_its_period() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let mut store = Store::open(&paths.database).unwrap();
        // The period is the hour after `minute(0)`.
        let (since, until) = (minute(0), minute(60));

        // Reported a change in the period.
        let mut changed = launched("changed", "deps", minute(5), 600);
        changed.updated_at = minute(15);
        changed.artifacts = vec![PR.into()];
        changed.summary = Some("Opened a pull request".into());
        converse(
            &mut changed,
            dir.path(),
            &[request(minute(6), 1.0), request(minute(14), 0.5)].concat(),
        );
        store
            .save_event(&changed, "reported", RunEvent::AgentResult)
            .unwrap();

        // Asked a human yesterday, was answered, and ended in the period.
        let mut answered = run("answered", "review", minute(-600), RunStatus::Attention);
        answered.released = false;
        answered.finished_at = Some(minute(-590));
        answered.updated_at = minute(-590);
        converse(
            &mut answered,
            dir.path(),
            &[request(minute(-595), 3.0), request(minute(25), 0.25)].concat(),
        );
        store
            .save_event(&answered, "reported", RunEvent::HumanWait)
            .unwrap();
        answered.status = RunStatus::Working;
        answered.segment = 1;
        answered.finished_at = None;
        answered.updated_at = minute(20);
        store.save(&answered, "resumed").unwrap();
        answered.status = RunStatus::Success;
        answered.finished_at = Some(minute(30));
        answered.updated_at = minute(30);
        store
            .save_event(&answered, "reported", RunEvent::AgentResult)
            .unwrap();

        // Preflight had nothing to do, twice.
        for (id, at) in [("spared-1", 10), ("spared-2", 40)] {
            let mut spared = run(id, "deps", minute(at), RunStatus::NoChanges);
            spared.finished_at = Some(minute(at));
            store
                .save_event(&spared, "nothing to do", RunEvent::PreflightEmpty)
                .unwrap();
        }
        // The task was still held when its next occurrence came.
        let mut locked = run("locked", "review", minute(45), RunStatus::Skipped);
        locked.finished_at = Some(minute(45));
        locked.summary = Some("task already queued".into());
        store
            .save_event(&locked, "same-task overlap skipped", RunEvent::TaskLocked)
            .unwrap();

        // Asks a human now, since the period.
        let mut asking = launched("asking", "audit", minute(50), 300);
        asking.status = RunStatus::Attention;
        asking.released = false;
        asking.updated_at = minute(55);
        asking.summary = Some("Which version?\nDetails follow.".into());
        converse(&mut asking, dir.path(), &request(minute(52), 2.0));
        store
            .save_event(&asking, "reported", RunEvent::HumanWait)
            .unwrap();

        // Still working: no result yet, but it spends.
        let mut working = run("working", "slow", minute(58), RunStatus::Working);
        working.released = false;
        converse(
            &mut working,
            dir.path(),
            &[request(minute(59), 0.25), request(minute(61), 8.0)].concat(),
        );
        store.save(&working, "working").unwrap();

        // Ended before the period, and reported after it.
        store
            .save(&launched("earlier", "deps", minute(-30), 60), "finished")
            .unwrap();
        store
            .save(&launched("later", "deps", minute(70), 60), "finished")
            .unwrap();
        drop(store);

        let report = build(&paths, "daily", Some(&rfc(since)), Some(&rfc(until)))
            .await
            .unwrap();

        // Five first results. The answered run is an update, not a sixth.
        assert_eq!(
            report["overall"],
            json!({
                "runs": 5,
                "agent_started": 2,
                "by_status": {"success": 1, "no_changes": 2, "attention": 1, "skipped": 1},
            })
        );
        assert_eq!(report["tasks"]["deps"]["runs"], 3);
        assert_eq!(report["tasks"]["deps"]["by_status"]["no_changes"], 2);
        assert_eq!(
            report["tasks"]["review"]["by_status"],
            json!({"skipped": 1})
        );
        assert_eq!(report["tasks"].get("slow"), None);
        assert_eq!(
            report["reasons"],
            json!({"no_changes": {"preflight_empty": 2}, "skipped": {"task_locked": 1}})
        );

        // Only what a person may have to look at is listed run by run.
        let listed: Vec<&str> = report["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|run| run["run_id"].as_str().unwrap())
            .collect();
        assert_eq!(listed, ["changed", "asking"]);
        assert_eq!(report["results"][1]["blocks_task"], true);
        assert_eq!(report["results"][1]["reason"], "human_wait");
        assert_eq!(report["skipped"][0]["task_id"], "review");
        assert_eq!(report["skipped"][0]["reason"], "task_locked");
        assert_eq!(report["skipped"][0]["count"], 1);

        let resumed = report["resumed"].as_array().unwrap();
        assert_eq!(resumed.len(), 1);
        assert_eq!(resumed[0]["run_id"], "answered");
        assert_eq!(resumed[0]["previous_status"], "attention");
        assert_eq!(resumed[0]["status"], "success");
        assert_eq!(resumed[0]["first_result_at"], json!(minute(-590)));
        assert_eq!(
            report["artifacts"],
            json!([{
                "url": PR,
                "run_id": "changed",
                "task_id": "deps",
                "status": "success",
                "resumed": false,
            }])
        );

        // What holds a task now, with since when.
        let attention = &report["attention"];
        assert_eq!(attention["needs_action"], 1);
        assert_eq!(attention["counts"], json!({"needs_reply": 1}));
        assert_eq!(attention["runs"][0]["run_id"], "asking");
        assert_eq!(attention["runs"][0]["since"], json!(minute(55)));
        assert!(attention["runs"][0]["waiting_secs"].is_number());
        assert_eq!(report["active"]["count"], 1);
        assert_eq!(report["active"]["tasks"], json!(["slow"]));

        // 1.0 + 0.5, the answered run's 0.25, 2.0 and the working run's
        // 0.25. Yesterday's 3.0 and the 8.0 after the period are not in.
        let cost = &report["cost"];
        assert!(close(&cost["cost_usd"], 4.0), "{cost}");
        assert_eq!(cost["requests"], 5);
        assert_eq!(cost["partial"], false);
        assert!(close(&cost["tasks"]["review"]["cost_usd"], 0.25));
        assert!(close(&cost["tasks"]["slow"]["cost_usd"], 0.25));

        // The period before prices the same conversation's earlier request
        // and nothing twice.
        let before = build(&paths, "daily", Some(&rfc(minute(-600))), Some(&rfc(since)))
            .await
            .unwrap();
        assert!(close(&before["cost"]["cost_usd"], 3.0), "{before}");
        assert_eq!(before["overall"]["runs"], 2);
        assert_eq!(before["resumed"], json!([]));

        let page = markdown(&report);
        assert!(page.contains("`asking`"), "{page}");
        assert!(page.contains("Which version?"), "{page}");
        assert!(!page.contains("Details follow."), "{page}");
        assert!(page.contains(PR), "{page}");
        assert!(page.contains("attention → success"), "{page}");
        assert!(page.contains("$4.00"), "{page}");
    }

    #[tokio::test]
    async fn the_weekly_report_takes_runs_by_when_they_were_due_and_prices_each_whole() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let mut store = Store::open(&paths.database).unwrap();
        // The week is the seven days after `day(0)`.
        let (since, until) = (day(0), day(7));
        let hour = |day: i64, hour: i64| minute(day * 24 * 60 + hour * 60);

        // A change with an advisor, due in the week.
        let mut changed = launched("changed", "deps", hour(1, 0), 600);
        let transcript = converse(
            &mut changed,
            dir.path(),
            &[
                reply("anthropic/main", 100, 6.0),
                reply("anthropic/main", 100, 1.0),
            ]
            .concat(),
        );
        let beside = transcript.with_extension("");
        std::fs::create_dir(&beside).unwrap();
        std::fs::write(
            beside.join("__advisor.jsonl"),
            reply("openai/advisor", 100, 1.0),
        )
        .unwrap();
        store
            .save_event(&changed, "reported", RunEvent::AgentResult)
            .unwrap();

        // omp started twice only to find nothing to change.
        for (id, day, dollars) in [("idle-1", 2, 0.5), ("idle-2", 3, 1.5)] {
            let mut idle = launched(id, "lint", hour(day, 0), 300);
            idle.status = RunStatus::NoChanges;
            converse(
                &mut idle,
                dir.path(),
                &reply("anthropic/small", 100, dollars),
            );
            store
                .save_event(&idle, "reported", RunEvent::AgentNoChanges)
                .unwrap();
        }
        // Preflight spared a third start.
        let mut spared = run("spared", "lint", hour(4, 0), RunStatus::NoChanges);
        spared.finished_at = Some(hour(4, 0));
        store
            .save_event(&spared, "unchanged", RunEvent::PreflightUnchanged)
            .unwrap();

        // Waited two hours for an answer, then failed, and still holds its
        // task. Its transcript is gone.
        let mut failed = launched("failed", "audit", hour(5, 0), 600);
        failed.status = RunStatus::Attention;
        failed.released = false;
        failed.updated_at = hour(5, 1);
        converse(&mut failed, dir.path(), "");
        std::fs::remove_file(dir.path().join("failed.jsonl")).unwrap();
        store
            .save_event(&failed, "reported", RunEvent::HumanWait)
            .unwrap();
        failed.status = RunStatus::Working;
        failed.segment = 1;
        failed.finished_at = None;
        failed.updated_at = hour(5, 3);
        store.save(&failed, "resumed").unwrap();
        failed.status = RunStatus::Failed;
        failed.finished_at = Some(hour(5, 4));
        failed.updated_at = hour(5, 4);
        failed.summary = Some("The registry did not answer".into());
        store.save(&failed, "agent reported a failure").unwrap();

        // The scheduler was down for two occurrences.
        for (id, day) in [("missed-1", 6), ("missed-2", 6)] {
            let mut missed = run(id, "audit", hour(day, 12), RunStatus::Missed);
            missed.finished_at = Some(hour(day, 13));
            missed.summary = Some("scheduler was not running".into());
            store.save(&missed, "missed recurrence interval").unwrap();
        }

        // The week before: lint cost less and deps did not run at all.
        let mut earlier = launched("earlier", "lint", hour(-3, 0), 300);
        earlier.status = RunStatus::NoChanges;
        converse(
            &mut earlier,
            dir.path(),
            &reply("anthropic/small", 100, 0.25),
        );
        store
            .save_event(&earlier, "reported", RunEvent::AgentNoChanges)
            .unwrap();
        // Due before both weeks, and due at the end of this one.
        store
            .save(&launched("ancient", "deps", hour(-8, 0), 60), "finished")
            .unwrap();
        store
            .save(&launched("next", "deps", day(7), 60), "finished")
            .unwrap();
        drop(store);

        let report = build(&paths, "weekly", Some(&rfc(since)), Some(&rfc(until)))
            .await
            .unwrap();

        assert_eq!(report["overall"]["runs"], 7);
        assert_eq!(report["overall"]["agent_started"], 4);
        assert_eq!(
            report["overall"]["by_status"],
            json!({"success": 1, "no_changes": 3, "failed": 1, "missed": 2})
        );
        assert_eq!(report["tasks"]["lint"]["runs"], 3);
        assert_eq!(report["tasks"]["lint"]["agent_started"], 2);
        assert_eq!(report["tasks"]["lint"]["no_change_runs"], 2);
        assert_eq!(
            report["reasons"],
            json!({
                "no_changes": {"agent_no_changes": 2, "preflight_unchanged": 1},
                "missed": {"missed recurrence interval": 2},
            })
        );

        // 8.0 for the change and 2.0 for the idle runs. The failed run's
        // transcript is gone, so the total is a lower bound.
        let cost = &report["cost"];
        assert!(close(&cost["cost_usd"], 10.0), "{cost}");
        assert_eq!(cost["partial"], true);
        assert_eq!(cost["sessions"], 4);
        assert_eq!(cost["sessions_read"], 3);
        assert_eq!(cost["sessions_missing"], 1);
        assert!(close(&cost["roles"]["main"]["cost_usd"], 9.0));
        assert!(close(&cost["roles"]["advisor"]["cost_usd"], 1.0));
        assert!(close(&cost["roles"]["advisor"]["share"], 0.1));
        assert_eq!(cost["roles"]["subagent"]["requests"], 0);
        let models: Vec<(&str, &str)> = cost["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|paid| {
                (
                    paid["role"].as_str().unwrap(),
                    paid["model"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            models,
            [
                ("main", "anthropic/main"),
                ("main", "anthropic/small"),
                ("advisor", "openai/advisor"),
            ]
        );
        // The parts add up to the whole.
        let by_model: f64 = cost["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|paid| paid["cost_usd"].as_f64().unwrap())
            .sum();
        assert!((by_model - 10.0).abs() < 1e-9);
        assert_eq!(cost["tasks"][0]["task_id"], "deps");
        assert_eq!(cost["top_runs"][0]["run_id"], "changed");
        assert_eq!(cost["top_runs"][1]["run_id"], "idle-2");

        let waste = &report["no_change_waste"];
        assert_eq!(waste["runs"], 2);
        assert!(close(&waste["cost_usd"], 2.0));
        assert_eq!(waste["tasks"][0]["task_id"], "lint");

        let attention = &report["attention"];
        assert_eq!(attention["asked"], 1);
        assert_eq!(attention["open"], 0);
        assert!(close(&attention["wait_secs"], 7200.0));
        assert!(close(&attention["human_wait_secs"], 7200.0));
        assert_eq!(attention["runs"][0]["run_id"], "failed");
        assert_eq!(attention["runs"][0]["category"], "needs_recovery");
        assert_eq!(attention["current"]["needs_action"], 1);

        let failures = &report["failures"];
        assert_eq!(failures["by_status"], json!({"failed": 1, "missed": 2}));
        assert_eq!(failures["runs"][0]["run_id"], "failed");
        assert_eq!(failures["runs"][0]["blocks_task"], true);
        assert_eq!(failures["runs"][0]["reason"], "agent reported a failure");
        assert_eq!(failures["skipped"][0]["count"], 2);
        assert_eq!(failures["skipped"][0]["status"], "missed");

        // The week before holds one run, and both tasks rose from it.
        let previous = &report["previous"];
        assert_eq!(previous["since"], json!(day(-7)));
        assert_eq!(previous["overall"]["runs"], 1);
        assert!(close(&previous["overall"]["cost_usd"], 0.25));
        let increased: Vec<&str> = report["increased"]
            .as_array()
            .unwrap()
            .iter()
            .map(|task| task["task_id"].as_str().unwrap())
            .collect();
        assert_eq!(increased, ["deps", "lint"]);
        assert_eq!(report["increased"][1]["previous_no_change_runs"], 1);
        assert_eq!(report["increased"][1]["no_change_runs"], 2);

        let page = markdown(&report);
        for part in [
            "## タスク別の結果",
            "## preflight の取りこぼし",
            "The registry did not answer",
            "$10.00 以上",
            "anthropic/small",
        ] {
            assert!(page.contains(part), "{part} is missing in\n{page}");
        }
    }

    #[test]
    fn a_session_two_runs_share_is_priced_for_the_first_and_an_unread_one_is_never_free() {
        let mut first = run("first", "job", minute(0), RunStatus::Success);
        let mut second = run("second", "job", minute(1), RunStatus::Success);
        let mut foreign = run("foreign", "job", minute(2), RunStatus::Success);
        let silent = run("silent", "job", minute(3), RunStatus::NoChanges);
        for run in [&mut first, &mut second] {
            run.native_session = Some(NativeSession {
                source: "reveil:omp".into(),
                agent: "omp".into(),
                kind: "path".into(),
                value: "/sessions/shared.jsonl".into(),
            });
        }
        foreign.native_session = Some(NativeSession {
            source: "reveil:omp".into(),
            agent: "omp".into(),
            kind: "session".into(),
            value: "ses_123".into(),
        });
        let read = |_: &Path| -> Spent { Err(io::Error::other("damaged")) };
        let mut sessions = Sessions::new(&read);

        let mut cost = Cost::default();
        for run in [&first, &second, &foreign, &silent] {
            if let Some(reading) = sessions.reading(run) {
                cost.add(&Cost::session(&reading));
            }
        }
        // The shared transcript once, and the conversation that is no file.
        assert_eq!(
            (cost.sessions, cost.read, cost.unreadable, cost.missing),
            (2, 0, 1, 1)
        );
        // Nothing could be read: the cost is unknown, not zero.
        assert_eq!(cost.usd(), None);
        assert!(cost.partial());
        // A run without a conversation spent nothing, and that is known.
        assert_eq!(Cost::default().usd(), Some(0.0));
    }
}
