//! Recurrence expansion for task schedules.
//!
//! A task schedule is a fixed `dtstart` anchor (timezone-local ISO datetime to
//! seconds, interpreted in `task.timezone`) plus an iCalendar RRULE body
//! (`task.rrule`, e.g. `FREQ=DAILY;INTERVAL=2`). Expansion preserves the anchor
//! seconds exactly and honors COUNT/UNTIL/INTERVAL/BY* semantics.
//!
//! Unfiltered subdaily rules without COUNT seek a clock-aligned cursor without
//! changing their original phase. Other queries consume a bounded prefix,
//! including occurrences discarded before the requested window. The dependency
//! remains the recurrence authority and guards each individual `next`.
//! The iterator does not expose why it stopped, so exhaustion is accepted only
//! when COUNT or a conservatively bounded UNTIL proves it; otherwise it is an
//! explicit bounded-search error, never an empty or truncated answer.

use chrono::{DateTime, Datelike, NaiveDateTime, TimeZone, Utc};
use eyre::{Context, Result, eyre};
use rrule::{Frequency, RRule, RRuleSet, RRuleSetIter, Tz as RRuleTz, Unvalidated};
use std::ops::ControlFlow;
use std::str::FromStr;

use crate::model::Task;

/// All consumed occurrences count, including dates outside the query window.
const OCCURRENCE_LIMIT: usize = u16::MAX as usize;
/// rrule 0.14.0's limited iterator caps each generation at 100,000 periods.
/// Reserve that whole allowance before every native `next`, since its private
/// counter and stop reason are not exposed by the public iterator API.
const NATIVE_PERIOD_LIMIT: u64 = 100_000;
/// Candidate/day/clock examinations, including the reserved native scan.
const SCAN_WORK_LIMIT: u64 = 100_000_000;

#[derive(Debug, thiserror::Error)]
#[error(
    "task '{task_id}': bounded recurrence search stopped at {limit} {unit}; \
     unable to establish a complete answer"
)]
struct SearchLimitError {
    task_id: String,
    limit: u64,
    unit: &'static str,
}

struct BoundedRecurrence<'a> {
    task: &'a Task,
    rule: &'a RRule,
    start: DateTime<RRuleTz>,
    iter: RRuleSetIter,
    yielded: usize,
    observed_periods: u64,
    work_per_period: u64,
}

impl<'a> BoundedRecurrence<'a> {
    fn new(task: &'a Task, set: &'a RRuleSet) -> Self {
        // recurrence_set builds exactly one validated RRULE, without EXRULEs
        // or RDATEs. Native iteration therefore only advances that one cursor.
        let rule = &set.get_rrule()[0];
        let days = match rule.get_freq() {
            Frequency::Yearly => 366,
            Frequency::Monthly => 31,
            Frequency::Weekly => 7,
            _ => 1,
        };
        let hours = u64::try_from(rule.get_by_hour().len()).unwrap();
        let minutes = u64::try_from(rule.get_by_minute().len()).unwrap();
        let seconds = u64::try_from(rule.get_by_second().len()).unwrap();
        let times = match rule.get_freq() {
            Frequency::Hourly => minutes * seconds,
            Frequency::Minutely => seconds,
            Frequency::Secondly => 1,
            _ => hours * minutes * seconds,
        };
        let candidates = if rule.get_by_set_pos().is_empty() {
            days * times
        } else {
            // Native BYSETPOS also scans already selected dates for duplicate
            // removal and sorts them; charge a conservative quadratic bound.
            let positions = u64::try_from(rule.get_by_set_pos().len()).unwrap();
            2 * positions * positions
        };
        // The dependency's period counter does not cover nested clock-filter
        // searches. Their cycle guards visit at most 24 hours, 1440 minute
        // pairs, or 86400 second triples; include the repeated state that
        // terminates an unreachable search and the nested increment calls.
        let hour_filter = hours != 0 && hours != 24;
        let minute_filter = minutes != 0 && minutes != 60;
        let second_filter = seconds != 0 && seconds != 60;
        let hourly_work = if hour_filter { 25 } else { 1 };
        let minutely_work = match (hour_filter, minute_filter) {
            (false, false) => 2,
            (true, false) => 61 + hourly_work,
            (false, true) => 61 * 2,
            (true, true) => 1441 * (1 + hourly_work),
        };
        let secondly_work = match (hour_filter || minute_filter, second_filter) {
            (false, false) => 3,
            (true, false) => 61 + minutely_work,
            (false, true) => 61 * 3,
            (true, true) => 86_401 * (1 + minutely_work),
        };
        let clock_work = match rule.get_freq() {
            Frequency::Hourly => hourly_work,
            Frequency::Minutely => minutely_work,
            Frequency::Secondly => secondly_work,
            _ => 0,
        };
        Self {
            task,
            rule,
            start: *set.get_dt_start(),
            iter: set.into_iter(),
            yielded: 0,
            observed_periods: 0,
            work_per_period: 1 + days + times + candidates + clock_work,
        }
    }

    fn limit_error(&self, limit: u64, unit: &'static str) -> eyre::Report {
        eyre!(SearchLimitError {
            task_id: self.task.id.clone(),
            limit,
            unit,
        })
    }

    /// A conservative upper bound on periods through this local datetime.
    /// The two extra periods cover partial first/last frequency periods and
    /// the native cursor already advanced while filling its output buffer.
    fn periods_through(&self, date: DateTime<RRuleTz>) -> u64 {
        let interval = i64::from(self.rule.get_interval());
        if interval == 0 {
            return u64::MAX;
        }
        let start = self.start.naive_local();
        let end = date.with_timezone(&self.start.timezone()).naive_local();
        let elapsed = end.signed_duration_since(start);
        let units = match self.rule.get_freq() {
            Frequency::Yearly => i64::from(end.year()) - i64::from(start.year()),
            Frequency::Monthly => {
                (i64::from(end.year()) - i64::from(start.year())) * 12 + i64::from(end.month())
                    - i64::from(start.month())
            }
            Frequency::Weekly => end.date().signed_duration_since(start.date()).num_days() / 7,
            Frequency::Daily => end.date().signed_duration_since(start.date()).num_days(),
            Frequency::Hourly => elapsed.num_hours(),
            Frequency::Minutely => elapsed.num_minutes(),
            Frequency::Secondly => elapsed.num_seconds(),
        };
        u64::try_from(units.max(0) / interval).unwrap() + 2
    }

    fn until_proves_exhaustion(&self) -> bool {
        // Native monthly increments narrow (month + INTERVAL) back to u16.
        // An arithmetic stop must not be mistaken for a finite UNTIL ending.
        let safe_interval =
            self.rule.get_freq() != Frequency::Monthly || self.rule.get_interval() <= u16::MAX - 12;
        self.rule.get_until().is_some_and(|until| {
            let local = until.with_timezone(&self.start.timezone());
            // The native iterator also stops at its supported year boundary.
            // Do not misidentify that stop as exhaustion of an out-of-range
            // UNTIL, even if its frequency-period span happens to be small.
            safe_interval
                && (-10_000..10_000).contains(&self.start.year())
                && (-10_000..10_000).contains(&local.year())
                && self.periods_through(*until) < NATIVE_PERIOD_LIMIT
        })
    }

    fn next(&mut self) -> Result<Option<DateTime<Utc>>> {
        if self
            .rule
            .get_count()
            .is_some_and(|count| u64::from(count) == self.yielded as u64)
        {
            return Ok(None);
        }
        if self.yielded == OCCURRENCE_LIMIT {
            return Err(self.limit_error(OCCURRENCE_LIMIT as u64, "consumed occurrences"));
        }

        // The native frequency cursor is monotone. Previous work is bounded
        // by its observed calendar span, and only the next call can add an
        // unobserved 100k-period scan. Reserving that scan prevents a fresh
        // per-occurrence counter from multiplying the whole-query budget.
        let periods = self.observed_periods.saturating_add(NATIVE_PERIOD_LIMIT);
        if periods.saturating_mul(self.work_per_period) > SCAN_WORK_LIMIT {
            return Err(self.limit_error(SCAN_WORK_LIMIT, "candidate/day/clock examinations"));
        }

        match self.iter.next() {
            Some(date) => {
                self.yielded += 1;
                self.observed_periods = self.observed_periods.max(self.periods_through(date));
                Ok(Some(date.with_timezone(&Utc)))
            }
            None if self.until_proves_exhaustion() => Ok(None),
            // rrule's private WasLimited flag is not available here, and its
            // set iterator even drops the inner rule's limit flag. A bare
            // None cannot establish exhaustion of an unbounded recurrence.
            None => Err(self.limit_error(
                NATIVE_PERIOD_LIMIT,
                "native periods without provable COUNT/UNTIL exhaustion",
            )),
        }
    }
}

/// First occurrence strictly after `after`, or `None` when the task has no
/// schedule or the rule is exhausted (COUNT/UNTIL reached) before that point.
///
/// Errors when the bounded prefix cannot establish an answer.
pub fn next_after(task: &Task, after: DateTime<Utc>) -> Result<Option<DateTime<Utc>>> {
    scan_after(task, after, ControlFlow::Break)
}

/// Visit strictly future occurrences in order, seeking and bounding the
/// recurrence once for the whole scan. Stop as soon as the caller has enough.
pub(crate) fn scan_after<T>(
    task: &Task,
    after: DateTime<Utc>,
    mut visit: impl FnMut(DateTime<Utc>) -> ControlFlow<T>,
) -> Result<Option<T>> {
    if !task.has_schedule() {
        return Ok(None);
    }
    let set = recurrence_set(task)?.limit();
    if set.get_rrule()[0]
        .get_until()
        .is_some_and(|until| after >= until.with_timezone(&Utc))
    {
        return Ok(None);
    }
    let set = seek_simple_subdaily(task, set, after)?;
    let mut search = BoundedRecurrence::new(task, &set);
    while let Some(date) = search.next()? {
        if date > after
            && let ControlFlow::Break(value) = visit(date)
        {
            return Ok(Some(value));
        }
    }
    Ok(None)
}

/// Occurrences in `(after, through]` — exclusive `after`, inclusive `through`.
///
/// Returns the complete window or an explicit bounded-search error.
pub fn due_between(
    task: &Task,
    after: DateTime<Utc>,
    through: DateTime<Utc>,
) -> Result<Vec<DateTime<Utc>>> {
    if through <= after {
        return Ok(Vec::new());
    }
    let mut dates = Vec::new();
    scan_after(task, after, |date| {
        if date > through {
            return ControlFlow::Break(());
        }
        dates.push(date);
        ControlFlow::Continue(())
    })?;
    Ok(dates)
}

fn seek_simple_subdaily(task: &Task, set: RRuleSet, after: DateTime<Utc>) -> Result<RRuleSet> {
    let rule = &set.get_rrule()[0];
    if rule.get_count().is_some()
        || task.rrule.split(';').any(|part| {
            let key = part
                .split('=')
                .next()
                .unwrap()
                .rsplit(':')
                .next()
                .unwrap()
                .trim();
            !["FREQ", "INTERVAL", "UNTIL", "WKST"]
                .iter()
                .any(|allowed| key.eq_ignore_ascii_case(allowed))
        })
    {
        return Ok(set);
    }
    let unit = match rule.get_freq() {
        Frequency::Secondly => 1,
        Frequency::Minutely => 60,
        Frequency::Hourly => 3600,
        _ => return Ok(set),
    };
    let seconds = unit * i64::from(rule.get_interval());
    let original = *set.get_dt_start();
    let elapsed = after
        .with_timezone(&original.timezone())
        .naive_local()
        .signed_duration_since(original.naive_local())
        .num_seconds();
    let periods = elapsed / seconds;
    if periods <= 2 {
        return Ok(set);
    }
    // Keep two complete native periods before the query. Reuse the validated
    // rule, whose default BY fields came from the original DTSTART; never
    // revalidate it against this cursor. COUNT and filters cannot be skipped.
    for margin in 2..(OCCURRENCE_LIMIT as i64).min(periods) {
        let local =
            original.naive_local() + chrono::TimeDelta::seconds((periods - margin) * seconds);
        if let Some(cursor) = original.timezone().from_local_datetime(&local).earliest() {
            return Ok(RRuleSet::new(cursor).rrule(rule.clone()).limit());
        }
    }
    Err(eyre!(SearchLimitError {
        task_id: task.id.clone(),
        limit: OCCURRENCE_LIMIT as u64,
        unit: "clock-aligned cursor candidates",
    }))
}

/// Check that a schedule triple parses and validates together (UNTIL vs
/// DTSTART timezone rules, BY* ranges). Used by config validation.
pub(crate) fn validate_task_schedule(timezone: &str, dtstart: &str, rrule: &str) -> Result<()> {
    recurrence_set_for(timezone, dtstart, rrule).map(|_| ())
}

/// Build the validated `RRuleSet` for a task's schedule.
pub(crate) fn recurrence_set(task: &Task) -> Result<RRuleSet> {
    recurrence_set_for(&task.timezone, &task.dtstart, &task.rrule)
        .wrap_err_with(|| format!("invalid schedule for task '{}'", task.id))
}

/// Resolve `(timezone, dtstart, rrule)` into a validated `RRuleSet` anchored
/// at the fixed `dtstart` in `timezone`.
fn recurrence_set_for(timezone: &str, dtstart: &str, rrule: &str) -> Result<RRuleSet> {
    let tz = chrono_tz::Tz::from_str(timezone).map_err(|_| {
        eyre!("unknown timezone '{timezone}' (expected an IANA name like Asia/Tokyo)")
    })?;

    let local = check_dtstart(dtstart)?;
    let start = match tz.from_local_datetime(&local) {
        chrono::LocalResult::Single(dt) => dt,
        chrono::LocalResult::Ambiguous(..) => {
            return Err(eyre!(
                "dtstart '{dtstart}' is ambiguous in timezone '{timezone}'"
            ));
        }
        chrono::LocalResult::None => {
            return Err(eyre!(
                "dtstart '{dtstart}' does not exist in timezone '{timezone}'"
            ));
        }
    };

    let body = normalize_rrule(rrule)?;
    // `build` validates the RRULE against the DTSTART anchor (RFC checks plus
    // timezone sync rules such as UNTIL must be UTC when DTSTART is zoned).
    let rule: RRule<Unvalidated> =
        RRule::from_str(&body).wrap_err_with(|| format!("invalid rrule '{rrule}'"))?;
    if rule.get_interval() == 0 || rule.get_count() == Some(0) {
        return Err(eyre!("rrule INTERVAL and COUNT must be positive"));
    }
    let set = rule
        .build(start.with_timezone(&RRuleTz::from(tz)))
        .wrap_err_with(|| format!("invalid rrule '{rrule}' for dtstart '{dtstart}'"))?;
    Ok(set)
}

/// Seconds-exact `dtstart` parse: `YYYY-MM-DDTHH:MM:SS`, never rounded.
pub(crate) fn check_dtstart(dtstart: &str) -> Result<NaiveDateTime> {
    NaiveDateTime::parse_from_str(dtstart, "%Y-%m-%dT%H:%M:%S")
        .map_err(|_| eyre!("dtstart '{dtstart}' must be a local datetime like 2025-10-01T08:00:04"))
}

/// The stored rrule field is a single-line RRULE body. A `RRULE:` prefix is
/// tolerated for paste convenience; multi-line content (RDATE/EXDATE/second
/// RRULE) is rejected.
fn normalize_rrule(rrule: &str) -> Result<String> {
    let trimmed = rrule.trim();
    if trimmed.lines().count() != 1 {
        return Err(eyre!(
            "rrule must be a single RRULE body, e.g. FREQ=DAILY;INTERVAL=2"
        ));
    }
    let body = trimmed
        .strip_prefix("RRULE:")
        .or_else(|| trimmed.strip_prefix("rrule:"))
        .unwrap_or(trimmed)
        .trim();
    if body.is_empty() {
        return Err(eyre!("rrule must not be empty, e.g. FREQ=DAILY"));
    }
    Ok(body.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Timelike};
    use std::path::PathBuf;

    fn task(timezone: &str, dtstart: &str, rrule: &str) -> Task {
        Task {
            id: "t".into(),
            description: String::new(),
            enabled: true,
            prompt: "p".into(),
            repo: PathBuf::from("/tmp/repo"),
            base_remote: "origin".into(),
            base_branch: "main".into(),
            timezone: timezone.into(),
            timeout_secs: 7200,
            max_unchecked_secs: None,
            max_start_delay_secs: None,
            model: None,
            thinking: None,
            advisor_model: None,
            advisor_enabled: None,
            advisor_review_mode: None,
            advisor_review_interval: None,
            advisor_sync_backlog: None,
            fallback_chains: None,
            rrule: rrule.into(),
            dtstart: dtstart.into(),
            poll_interval_secs: None,
            max_poll_failures: None,
            max_poll_unchecked_secs: None,
            poll_windows: None,
            loop_interval_secs: 0,
            loop_windows: None,
            preflight: Vec::new(),
            probe: Vec::new(),
            worktree_preflight: Vec::new(),
            sources: Vec::new(),
            inputs: Vec::new(),
            budget: None,
            reschedule: None,
            follow_up: false,
            loop_limit: Default::default(),
            usage_defer: true,
            pull: true,
            resources: Vec::new(),
            auto_clear_merged_pr: false,
            workers: Vec::new(),
            reclaim_checks: Vec::new(),
        }
    }

    #[test]
    fn polling_never_creates_calendar_occurrences_or_honors_overrides() {
        let mut t = task("UTC", "", "");
        t.poll_interval_secs = Some(60);
        t.probe.push("check".into());
        let start = Utc.with_ymd_and_hms(2025, 1, 1, 0, 0, 0).unwrap();
        let end = start + chrono::TimeDelta::days(1);
        assert_eq!(next_after(&t, start).unwrap(), None);
        assert!(due_between(&t, start, end).unwrap().is_empty());

        let saved = crate::model::Override {
            task_id: t.id.clone(),
            due_at: end,
            source_run: None,
            usage_deferred: false,
            reason: None,
            created_at: start,
            schedule: t.schedule_fingerprint(),
        };
        assert!(saved.invalid_for(Some(&t)).is_some());
    }

    #[test]
    fn daily_preserves_anchor_seconds() {
        // 08:00:04 JST == 23:00:04 UTC of the previous day.
        let t = task("Asia/Tokyo", "2025-01-05T08:00:04", "FREQ=DAILY");
        let after = Utc.with_ymd_and_hms(2025, 1, 7, 23, 0, 4).unwrap();
        // `after` lands exactly on the Jan 8 occurrence; the answer is Jan 9.
        let next = next_after(&t, after).unwrap().unwrap();
        assert_eq!(next, Utc.with_ymd_and_hms(2025, 1, 8, 23, 0, 4).unwrap());
        assert_eq!(next.second(), 4);
    }

    #[test]
    fn next_after_is_strictly_exclusive() {
        let t = task("Asia/Tokyo", "2025-01-05T08:00:00", "FREQ=DAILY");
        let on_occurrence = Utc.with_ymd_and_hms(2025, 1, 5, 23, 0, 0).unwrap();
        let next = next_after(&t, on_occurrence).unwrap().unwrap();
        assert_eq!(next, Utc.with_ymd_and_hms(2025, 1, 6, 23, 0, 0).unwrap());
    }

    #[test]
    fn next_after_none_when_count_exhausted() {
        let t = task("Asia/Tokyo", "2025-01-01T08:00:00", "FREQ=DAILY;COUNT=2");
        let after = Utc.with_ymd_and_hms(2025, 1, 10, 0, 0, 0).unwrap();
        assert_eq!(next_after(&t, after).unwrap(), None);
    }

    #[test]
    fn next_after_none_when_until_passed() {
        let t = task(
            "Asia/Tokyo",
            "2025-01-01T08:00:00",
            "FREQ=DAILY;UNTIL=20250103T000000Z",
        );
        let after = Utc.with_ymd_and_hms(2025, 2, 1, 0, 0, 0).unwrap();
        assert_eq!(next_after(&t, after).unwrap(), None);
    }

    #[test]
    fn due_between_exclusive_after_inclusive_through() {
        let t = task("UTC", "2025-01-01T00:00:00", "FREQ=DAILY");
        // Occurrences: Jan 1, 2, 3, 4, ... UTC.
        let after = Utc.with_ymd_and_hms(2025, 1, 1, 0, 0, 0).unwrap();
        let through = Utc.with_ymd_and_hms(2025, 1, 3, 0, 0, 0).unwrap();
        let dates = due_between(&t, after, through).unwrap();
        assert_eq!(
            dates,
            vec![
                Utc.with_ymd_and_hms(2025, 1, 2, 0, 0, 0).unwrap(),
                Utc.with_ymd_and_hms(2025, 1, 3, 0, 0, 0).unwrap(),
            ]
        );
    }

    #[test]
    fn due_between_includes_first_when_after_earlier() {
        let t = task(
            "UTC",
            "2025-01-01T12:30:15",
            "FREQ=DAILY;INTERVAL=2;COUNT=3",
        );
        let after = Utc.with_ymd_and_hms(2024, 12, 31, 0, 0, 0).unwrap();
        let through = Utc.with_ymd_and_hms(2025, 1, 10, 0, 0, 0).unwrap();
        let dates = due_between(&t, after, through).unwrap();
        assert_eq!(dates.len(), 3);
        assert_eq!(
            dates[0],
            Utc.with_ymd_and_hms(2025, 1, 1, 12, 30, 15).unwrap()
        );
        assert_eq!(
            dates[2],
            Utc.with_ymd_and_hms(2025, 1, 5, 12, 30, 15).unwrap()
        );
    }

    #[test]
    fn due_between_empty_window() {
        let t = task("UTC", "2025-01-01T00:00:00", "FREQ=DAILY");
        let after = Utc.with_ymd_and_hms(2025, 6, 1, 0, 0, 0).unwrap();
        let through = Utc.with_ymd_and_hms(2025, 6, 1, 0, 0, 0).unwrap();
        assert!(due_between(&t, after, through).unwrap().is_empty());
    }

    #[test]
    fn weekly_interval_and_dst_anchored_local_time() {
        // DST jump in America/New_York on 2025-03-09: local time stays 09:00,
        // UTC offset shifts by an hour.
        let t = task(
            "America/New_York",
            "2025-03-07T09:00:30",
            "FREQ=DAILY;COUNT=3",
        );
        let after = Utc.with_ymd_and_hms(2025, 3, 1, 0, 0, 0).unwrap();
        let through = Utc.with_ymd_and_hms(2025, 3, 12, 0, 0, 0).unwrap();
        let dates = due_between(&t, after, through).unwrap();
        assert_eq!(dates.len(), 3);
        assert_eq!(
            dates[0],
            Utc.with_ymd_and_hms(2025, 3, 7, 14, 0, 30).unwrap()
        );
        assert_eq!(
            dates[2],
            Utc.with_ymd_and_hms(2025, 3, 9, 13, 0, 30).unwrap()
        );
    }

    #[test]
    fn invalid_schedule_inputs_error() {
        for (tz, dtstart, rrule) in [
            ("UTC", "2025-01-01T08:00:00", "FREQ=SECONDLY;INTERVAL=0"),
            ("UTC", "2025-01-01T08:00:00", "FREQ=DAILY;COUNT=0"),
            ("Mars/Olympus", "2025-01-01T08:00:00", "FREQ=DAILY"),
            ("Asia/Tokyo", "2025-01-01 08:00:00", "FREQ=DAILY"),
            ("Asia/Tokyo", "2025-01-01T08:00:00", "FREQ=NOPE"),
            ("Asia/Tokyo", "2025-01-01T08:00:00", "FREQ=DAILY;COUNT=-1"),
            (
                "Asia/Tokyo",
                "2025-01-01T08:00:00",
                "FREQ=DAILY\nRDATE:20250102T000000Z",
            ),
            ("Asia/Tokyo", "2025-01-01T08:00:00", ""),
        ] {
            assert!(
                validate_task_schedule(tz, dtstart, rrule).is_err(),
                "expected error for {tz} {dtstart} {rrule}"
            );
        }
    }

    #[test]
    fn old_unfiltered_subdaily_anchors_do_not_expire() {
        let t = task("UTC", "2000-01-01T00:00:04", "FREQ=SECONDLY");
        let after = Utc.with_ymd_and_hms(2025, 1, 1, 0, 0, 0).unwrap();
        let first = after + chrono::TimeDelta::seconds(1);
        let second = after + chrono::TimeDelta::seconds(2);
        assert_eq!(next_after(&t, after).unwrap(), Some(first));
        assert_eq!(due_between(&t, after, second).unwrap(), [first, second]);
        for (frequency, unit) in [("MINUTELY", 60), ("HOURLY", 3600)] {
            let t = task(
                "Asia/Tokyo",
                "2000-01-01T08:03:04",
                &format!("FREQ={frequency};INTERVAL=7"),
            );
            let next = next_after(&t, after).unwrap().unwrap();
            let original = recurrence_set(&t)
                .unwrap()
                .get_dt_start()
                .with_timezone(&Utc);
            assert!(next > after && next <= after + chrono::TimeDelta::seconds(7 * unit));
            assert_eq!((next - original).num_seconds() % (7 * unit), 0);
        }
    }

    #[test]
    fn seeking_subdaily_rules_preserves_native_dst_behavior() {
        for (start, after) in [
            (
                "2025-03-08T00:00:04",
                Utc.with_ymd_and_hms(2025, 3, 9, 7, 0, 3).unwrap(),
            ),
            (
                "2025-11-01T00:00:04",
                Utc.with_ymd_and_hms(2025, 11, 2, 6, 15, 3).unwrap(),
            ),
        ] {
            let t = task("America/New_York", start, "FREQ=MINUTELY;INTERVAL=7");
            let set = recurrence_set(&t).unwrap();
            let expected = set
                .into_iter()
                .take(600)
                .map(|date| date.with_timezone(&Utc))
                .find(|date| *date > after)
                .unwrap();
            assert_eq!(next_after(&t, after).unwrap(), Some(expected));
        }
    }

    #[test]
    fn count_exhaustion_requires_the_entire_count_not_a_partial_prefix() {
        let after = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let complete = task(
            "UTC",
            "2025-01-01T00:00:04",
            &format!("FREQ=SECONDLY;COUNT={OCCURRENCE_LIMIT}"),
        );
        assert_eq!(next_after(&complete, after).unwrap(), None);
        assert!(
            due_between(&complete, after, after + chrono::TimeDelta::seconds(1))
                .unwrap()
                .is_empty()
        );

        let incomplete = task(
            "UTC",
            "2025-01-01T00:00:04",
            &format!("FREQ=SECONDLY;COUNT={}", OCCURRENCE_LIMIT + 1),
        );
        assert!(
            next_after(&incomplete, after)
                .unwrap_err()
                .downcast_ref::<SearchLimitError>()
                .is_some()
        );
    }

    #[test]
    fn a_dense_window_is_never_returned_as_a_truncated_prefix() {
        let t = task("UTC", "2025-01-01T00:00:04", "FREQ=SECONDLY");
        let start = Utc.with_ymd_and_hms(2025, 1, 1, 0, 0, 4).unwrap();
        let after = start - chrono::TimeDelta::seconds(1);
        let through = start + chrono::TimeDelta::seconds(OCCURRENCE_LIMIT as i64);
        assert!(
            due_between(&t, after, through)
                .unwrap_err()
                .downcast_ref::<SearchLimitError>()
                .is_some()
        );
    }

    #[test]
    fn candidate_product_is_bounded_before_native_generation() {
        let hours = (0..24).map(|n| n.to_string()).collect::<Vec<_>>().join(",");
        let minutes = (0..60).map(|n| n.to_string()).collect::<Vec<_>>().join(",");
        let t = task(
            "UTC",
            "2025-01-01T00:00:04",
            &format!("FREQ=DAILY;BYHOUR={hours};BYMINUTE={minutes};BYSECOND={minutes}"),
        );
        let after = Utc.with_ymd_and_hms(2025, 1, 1, 0, 0, 4).unwrap();
        for error in [
            next_after(&t, after).unwrap_err(),
            due_between(&t, after, after + chrono::TimeDelta::seconds(1)).unwrap_err(),
        ] {
            assert!(error.downcast_ref::<SearchLimitError>().is_some());
        }
    }

    #[test]
    fn impossible_rules_finish_one_native_next_with_an_explicit_error() {
        use std::sync::mpsc;
        use std::time::Duration;

        let (tx, rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let after = Utc.with_ymd_and_hms(2025, 1, 1, 0, 0, 4).unwrap();
            for rrule in [
                "FREQ=MONTHLY;BYMONTH=2;BYMONTHDAY=30",
                "FREQ=SECONDLY;INTERVAL=2;BYSECOND=1",
            ] {
                let t = task("UTC", "2025-01-01T00:00:04", rrule);
                for error in [
                    next_after(&t, after).unwrap_err(),
                    due_between(&t, after, after + chrono::TimeDelta::days(1)).unwrap_err(),
                ] {
                    assert!(error.downcast_ref::<SearchLimitError>().is_some());
                }
            }
            tx.send(()).unwrap();
        });
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        worker.join().unwrap();
    }

    #[test]
    fn finite_until_and_interval_keep_the_original_seconds_and_phase() {
        let start = Utc.with_ymd_and_hms(2025, 1, 1, 0, 0, 4).unwrap();
        for ending in ["COUNT=4", "UNTIL=20250101T000025Z"] {
            let t = task(
                "UTC",
                "2025-01-01T00:00:04",
                &format!("FREQ=SECONDLY;INTERVAL=7;{ending}"),
            );
            assert_eq!(
                next_after(&t, start).unwrap(),
                Some(start + chrono::TimeDelta::seconds(7))
            );
            assert_eq!(
                due_between(
                    &t,
                    start - chrono::TimeDelta::seconds(1),
                    start + chrono::TimeDelta::seconds(30),
                )
                .unwrap(),
                [0, 7, 14, 21]
                    .into_iter()
                    .map(|seconds| start + chrono::TimeDelta::seconds(seconds))
                    .collect::<Vec<_>>()
            );
            assert_eq!(
                next_after(&t, start + chrono::TimeDelta::seconds(30)).unwrap(),
                None
            );
        }
    }

    #[test]
    fn finite_until_can_prove_exhaustion_without_an_in_range_occurrence() {
        let t = task(
            "UTC",
            "2025-01-01T00:00:04",
            "FREQ=DAILY;BYMONTH=2;UNTIL=20250110T000004Z",
        );
        let after = Utc.with_ymd_and_hms(2025, 1, 1, 0, 0, 4).unwrap();
        assert_eq!(next_after(&t, after).unwrap(), None);
        assert!(
            due_between(
                &t,
                after,
                Utc.with_ymd_and_hms(2025, 1, 10, 0, 0, 4).unwrap()
            )
            .unwrap()
            .is_empty()
        );
        let past_until = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        assert_eq!(next_after(&t, past_until).unwrap(), None);
    }

    #[test]
    fn native_by_parts_and_all_frequencies_remain_available() {
        for (rrule, expected) in [
            (
                "FREQ=YEARLY;BYMONTH=2;BYMONTHDAY=-1;COUNT=2",
                vec![(2025, 2, 28, 12, 30, 4), (2026, 2, 28, 12, 30, 4)],
            ),
            (
                "FREQ=YEARLY;BYWEEKNO=2;BYDAY=MO;WKST=SU;COUNT=2",
                vec![(2025, 1, 6, 12, 30, 4), (2026, 1, 12, 12, 30, 4)],
            ),
            (
                "FREQ=YEARLY;BYYEARDAY=-1;COUNT=2",
                vec![(2025, 12, 31, 12, 30, 4), (2026, 12, 31, 12, 30, 4)],
            ),
            (
                "FREQ=YEARLY;BYMONTH=3;BYDAY=2SU;COUNT=2",
                vec![(2025, 3, 9, 12, 30, 4), (2026, 3, 8, 12, 30, 4)],
            ),
            (
                "FREQ=MONTHLY;BYDAY=MO,TU,WE,TH,FR;BYSETPOS=-1;COUNT=3",
                vec![
                    (2025, 1, 31, 12, 30, 4),
                    (2025, 2, 28, 12, 30, 4),
                    (2025, 3, 31, 12, 30, 4),
                ],
            ),
            (
                "FREQ=WEEKLY;INTERVAL=2;BYDAY=TU,TH;WKST=SU;COUNT=4",
                vec![
                    (2025, 1, 2, 12, 30, 4),
                    (2025, 1, 14, 12, 30, 4),
                    (2025, 1, 16, 12, 30, 4),
                    (2025, 1, 28, 12, 30, 4),
                ],
            ),
            (
                "FREQ=HOURLY;INTERVAL=2;BYMINUTE=15,45;COUNT=4",
                vec![
                    (2025, 1, 1, 12, 45, 4),
                    (2025, 1, 1, 14, 15, 4),
                    (2025, 1, 1, 14, 45, 4),
                    (2025, 1, 1, 16, 15, 4),
                ],
            ),
            (
                "FREQ=MINUTELY;INTERVAL=3;BYSECOND=4,34;COUNT=4",
                vec![
                    (2025, 1, 1, 12, 30, 4),
                    (2025, 1, 1, 12, 30, 34),
                    (2025, 1, 1, 12, 33, 4),
                    (2025, 1, 1, 12, 33, 34),
                ],
            ),
        ] {
            let t = task("UTC", "2025-01-01T12:30:04", rrule);
            let after = Utc.with_ymd_and_hms(2024, 12, 31, 0, 0, 0).unwrap();
            let through = Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap();
            let expected = expected
                .into_iter()
                .map(|(year, month, day, hour, minute, second)| {
                    Utc.with_ymd_and_hms(year, month, day, hour, minute, second)
                        .unwrap()
                })
                .collect::<Vec<_>>();
            assert_eq!(
                due_between(&t, after, through).unwrap(),
                expected,
                "{rrule}"
            );
        }
    }

    #[test]
    fn daily_anchors_remain_usable_decades_after_dtstart() {
        let t = task("Asia/Tokyo", "2000-01-01T08:00:04", "FREQ=DAILY");
        let after = Utc.with_ymd_and_hms(2030, 1, 1, 23, 0, 4).unwrap();
        assert_eq!(
            next_after(&t, after).unwrap(),
            Some(Utc.with_ymd_and_hms(2030, 1, 2, 23, 0, 4).unwrap())
        );
    }

    #[test]
    fn native_arithmetic_stops_do_not_prove_finite_until_exhaustion() {
        let t = task(
            "UTC",
            "2025-01-01T00:00:04",
            "FREQ=MONTHLY;INTERVAL=65535;UNTIL=80000101T000004Z",
        );
        let after = Utc.with_ymd_and_hms(2025, 1, 2, 0, 0, 0).unwrap();
        assert!(
            next_after(&t, after)
                .unwrap_err()
                .downcast_ref::<SearchLimitError>()
                .is_some()
        );
    }

    #[test]
    fn nested_clock_searches_share_the_total_work_budget() {
        use std::sync::mpsc;
        use std::time::Duration;

        let (tx, rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let t = task(
                "UTC",
                "2025-01-01T00:00:04",
                "FREQ=SECONDLY;INTERVAL=65521;BYMONTH=2;BYMONTHDAY=30;\
                 BYHOUR=1;BYMINUTE=1;BYSECOND=1",
            );
            validate_task_schedule(&t.timezone, &t.dtstart, &t.rrule).unwrap();
            let after = Utc.with_ymd_and_hms(2025, 1, 1, 0, 0, 4).unwrap();
            for error in [
                next_after(&t, after).unwrap_err(),
                due_between(&t, after, after + chrono::TimeDelta::days(1)).unwrap_err(),
            ] {
                assert!(error.downcast_ref::<SearchLimitError>().is_some());
            }
            tx.send(()).unwrap();
        });
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        worker.join().unwrap();
    }
}
