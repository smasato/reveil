//! Weekly execution windows.
//!
//! A window list is written as `[{days = ["MO", ...], start = "09:00",
//! end = "18:00"}]`. `start` is inclusive and `end` exclusive; `24:00` is
//! valid only as an end. An `end` before `start` runs overnight into
//! the following day, and `days` (default: every day) names the day a window
//! *starts* on. Overlapping and adjacent windows, including across midnight
//! and the Sunday/Monday wrap, are merged into one.
//!
//! Membership is decided by the wall clock actually shown in the task's
//! timezone. A local time skipped by a DST gap never occurs, so a window
//! starting inside the gap opens at the first real instant after it. A local
//! time repeated by a DST fold is a member on both occurrences. Boundaries
//! are located by jumping between weekly edges and bisecting offset
//! transitions; nothing scans minute by minute. Offset transitions are
//! assumed to be at least 24 hours apart.

use std::fmt;

use chrono::{DateTime, Datelike, Offset, TimeDelta, TimeZone, Timelike, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};

const DAY_MIN: u32 = 24 * 60;
const WEEK_MIN: u32 = 7 * DAY_MIN;
const SEC_NS: i64 = 1_000_000_000;
const MIN_NS: i64 = 60 * SEC_NS;
const WEEK_NS: i64 = WEEK_MIN as i64 * MIN_NS;
const DAY_SECS: i64 = 86_400;
const ALL_DAYS: u8 = 0b111_1111;

/// One contiguous allowed interval. A list covering the whole week yields
/// `DateTime::<Utc>::MIN_UTC..DateTime::<Utc>::MAX_UTC`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Window {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
enum Day {
    Mo,
    Tu,
    We,
    Th,
    Fr,
    Sa,
    Su,
}

const DAYS: [(Day, &str); 7] = [
    (Day::Mo, "MO"),
    (Day::Tu, "TU"),
    (Day::We, "WE"),
    (Day::Th, "TH"),
    (Day::Fr, "FR"),
    (Day::Sa, "SA"),
    (Day::Su, "SU"),
];

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRule {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    days: Option<Vec<Day>>,
    start: String,
    end: String,
}

/// One window as written: start-day bit mask (bit 0 = Monday) and minutes of
/// day, `end` in `0..=DAY_MIN`.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Rule {
    days: Option<u8>,
    start: u16,
    end: u16,
}

/// A validated, normalized weekly set of execution windows.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize)]
#[serde(try_from = "Vec<RawRule>")]
pub struct ExecutionWindows {
    /// The windows as written, kept for serialization and display.
    rules: Vec<Rule>,
    /// Sorted, disjoint, non-adjacent `[start, end)` minutes of the week
    /// (Monday 00:00 = 0) within `0..=WEEK_MIN`.
    spans: Vec<(u32, u32)>,
}

fn parse_clock(text: &str, is_end: bool) -> Result<u16, String> {
    let bytes = text.as_bytes();
    let shaped = bytes.len() == 5
        && bytes[2] == b':'
        && [0usize, 1, 3, 4]
            .iter()
            .all(|&at| bytes[at].is_ascii_digit());
    if !shaped {
        return Err(format!("time '{text}' must be written as HH:MM"));
    }
    let digit = |at: usize| u16::from(bytes[at] - b'0');
    match (digit(0) * 10 + digit(1), digit(3) * 10 + digit(4)) {
        (hour @ 0..=23, minute @ 0..=59) => Ok(hour * 60 + minute),
        (24, 0) if is_end => Ok(DAY_MIN as u16),
        (24, 0) => Err("24:00 is only valid as a window end".to_string()),
        _ => Err(format!("time '{text}' is out of range")),
    }
}

fn write_clock(f: &mut impl fmt::Write, minutes: u16) -> fmt::Result {
    write!(f, "{:02}:{:02}", minutes / 60, minutes % 60)
}

impl TryFrom<Vec<RawRule>> for ExecutionWindows {
    type Error = String;

    fn try_from(raw: Vec<RawRule>) -> Result<Self, String> {
        if raw.is_empty() {
            return Err("at least one window is required".to_string());
        }
        let mut rules = Vec::with_capacity(raw.len());
        let mut spans = Vec::new();
        for rule in raw {
            let days = match &rule.days {
                None => None,
                Some(days) if days.is_empty() => {
                    return Err("window days must not be empty; omit days for every day".into());
                }
                Some(days) => Some(days.iter().fold(0u8, |mask, &day| mask | 1 << day as u8)),
            };
            let start = parse_clock(&rule.start, false)?;
            let end = parse_clock(&rule.end, true)?;
            if start == end {
                return Err(format!(
                    "window start and end are both {}; use 00:00 to 24:00 for a whole day",
                    rule.start
                ));
            }
            let length = if end > start {
                u32::from(end - start)
            } else {
                u32::from(end) + DAY_MIN - u32::from(start)
            };
            for day in (0..7u32).filter(|day| days.unwrap_or(ALL_DAYS) & 1 << day != 0) {
                let from = day * DAY_MIN + u32::from(start);
                let until = from + length;
                if until > WEEK_MIN {
                    spans.push((from, WEEK_MIN));
                    spans.push((0, until - WEEK_MIN));
                } else {
                    spans.push((from, until));
                }
            }
            rules.push(Rule { days, start, end });
        }
        spans.sort_unstable();
        let mut merged: Vec<(u32, u32)> = Vec::with_capacity(spans.len());
        for (from, until) in spans {
            match merged.last_mut() {
                Some(last) if from <= last.1 => last.1 = last.1.max(until),
                _ => merged.push((from, until)),
            }
        }
        Ok(Self {
            rules,
            spans: merged,
        })
    }
}

impl Serialize for ExecutionWindows {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.rules.iter().map(|rule| {
            let mut start = String::with_capacity(5);
            let mut end = String::with_capacity(5);
            let _ = write_clock(&mut start, rule.start);
            let _ = write_clock(&mut end, rule.end);
            RawRule {
                days: rule.days.map(|mask| {
                    DAYS.iter()
                        .filter(|(day, _)| mask & 1 << *day as u8 != 0)
                        .map(|(day, _)| *day)
                        .collect()
                }),
                start,
                end,
            }
        }))
    }
}

/// `MO-FR 09:00-18:00; SA,SU 22:00-06:00`; the day list is omitted for
/// windows that start every day.
impl fmt::Display for ExecutionWindows {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, rule) in self.rules.iter().enumerate() {
            if index > 0 {
                f.write_str("; ")?;
            }
            let mask = rule.days.unwrap_or(ALL_DAYS);
            if mask != ALL_DAYS {
                let mut day = 0;
                let mut first = true;
                while day < 7 {
                    if mask & 1 << day == 0 {
                        day += 1;
                        continue;
                    }
                    let mut last = day;
                    while last + 1 < 7 && mask & 1 << (last + 1) != 0 {
                        last += 1;
                    }
                    if !first {
                        f.write_str(",")?;
                    }
                    first = false;
                    f.write_str(DAYS[day].1)?;
                    if last > day {
                        f.write_str(if last - day > 1 { "-" } else { "," })?;
                        f.write_str(DAYS[last].1)?;
                    }
                    day = last + 1;
                }
                f.write_str(" ")?;
            }
            write_clock(f, rule.start)?;
            f.write_str("-")?;
            write_clock(f, rule.end)?;
        }
        Ok(())
    }
}

fn offset_secs(timestamp: i64, timezone: Tz) -> i32 {
    let at = DateTime::from_timestamp(timestamp, 0).unwrap_or(if timestamp < 0 {
        DateTime::<Utc>::MIN_UTC
    } else {
        DateTime::<Utc>::MAX_UTC
    });
    timezone
        .offset_from_utc_datetime(&at.naive_utc())
        .fix()
        .local_minus_utc()
}

/// The transition in `(low, high]` (whole seconds, at most 24 hours apart),
/// given as the first second of the new offset.
fn bisect_transition(mut low: i64, mut high: i64, timezone: Tz) -> Option<i64> {
    let before = offset_secs(low, timezone);
    if before == offset_secs(high, timezone) {
        return None;
    }
    while high - low > 1 {
        let middle = low + (high - low) / 2;
        if offset_secs(middle, timezone) == before {
            low = middle;
        } else {
            high = middle;
        }
    }
    Some(high)
}

/// Earliest offset transition in `(low, high]`.
fn first_transition(mut low: i64, high: i64, timezone: Tz) -> Option<i64> {
    while low < high {
        let step = high.min(low.saturating_add(DAY_SECS));
        if let Some(found) = bisect_transition(low, step, timezone) {
            return Some(found);
        }
        low = step;
    }
    None
}

/// Latest offset transition in `(low, high]`.
fn last_transition(low: i64, mut high: i64, timezone: Tz) -> Option<i64> {
    while low < high {
        let step = low.max(high.saturating_sub(DAY_SECS));
        if let Some(found) = bisect_transition(step, high, timezone) {
            return Some(found);
        }
        high = step;
    }
    None
}

fn from_secs(timestamp: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(timestamp, 0).unwrap_or(DateTime::<Utc>::MAX_UTC)
}

/// Nanoseconds since Monday 00:00 on the wall clock `timezone` shows at `at`.
fn week_position(at: DateTime<Utc>, timezone: Tz) -> i64 {
    // Work modulo a week so applying the offset to a saturated retry time
    // never requires a local date outside chrono's representable range.
    let utc = i64::from(at.weekday().num_days_from_monday()) * DAY_SECS
        + i64::from(at.num_seconds_from_midnight());
    let offset = timezone
        .offset_from_utc_datetime(&at.naive_utc())
        .fix()
        .local_minus_utc();
    (utc + i64::from(offset)).rem_euclid(7 * DAY_SECS) * SEC_NS
        + i64::from(at.nanosecond()).min(SEC_NS - 1)
}

impl ExecutionWindows {
    fn always(&self) -> bool {
        self.spans == [(0, WEEK_MIN)]
    }

    fn covers(&self, position: i64) -> bool {
        self.spans.iter().any(|&(from, until)| {
            i64::from(from) * MIN_NS <= position && position < i64::from(until) * MIN_NS
        })
    }

    fn is_open(&self, at: DateTime<Utc>, timezone: Tz) -> bool {
        self.covers(week_position(at, timezone))
    }

    /// Ascending week positions where membership flips. A span reaching the
    /// end of the week and one starting it are the same window, so that seam
    /// is not an edge. Empty only for an always-open list.
    fn edges(&self) -> impl DoubleEndedIterator<Item = i64> + '_ {
        let seamless = self.spans.first().is_some_and(|span| span.0 == 0)
            && self.spans.last().is_some_and(|span| span.1 == WEEK_MIN);
        self.spans
            .iter()
            .flat_map(|&(from, until)| [from, until])
            .filter(move |&edge| !(seamless && (edge == 0 || edge == WEEK_MIN)))
            .map(|edge| i64::from(edge) * MIN_NS)
    }

    /// First instant after `at` whose membership differs from `at`'s.
    /// Must not be called on an always-open list.
    fn next_flip(&self, at: DateTime<Utc>, timezone: Tz) -> DateTime<Utc> {
        let open = self.is_open(at, timezone);
        let mut cursor = at;
        loop {
            let position = week_position(cursor, timezone);
            let edge = self
                .edges()
                .find(|&edge| edge > position)
                .or_else(|| self.edges().next().map(|edge| edge + WEEK_NS))
                .unwrap_or(i64::MAX);
            // Where the edge falls if the offset holds until then.
            let Some(candidate) =
                cursor.checked_add_signed(TimeDelta::nanoseconds(edge.saturating_sub(position)))
            else {
                return DateTime::<Utc>::MAX_UTC;
            };
            let Some(transition) =
                first_transition(cursor.timestamp(), candidate.timestamp(), timezone)
            else {
                return candidate;
            };
            // The wall clock jumps here: either the jump itself flips
            // membership, or the search resumes on the new offset.
            let transition = from_secs(transition);
            if self.is_open(transition, timezone) != open {
                return transition;
            }
            cursor = transition;
        }
    }

    /// Start of the open stretch containing `at`. `at` must be open and the
    /// list not always open.
    fn opened_at(&self, at: DateTime<Utc>, timezone: Tz) -> DateTime<Utc> {
        let mut cursor = at;
        loop {
            let position = week_position(cursor, timezone);
            let edge = self
                .edges()
                .rev()
                .find(|&edge| edge <= position)
                .or_else(|| self.edges().next_back().map(|edge| edge - WEEK_NS))
                .unwrap_or(i64::MIN);
            let Some(candidate) =
                cursor.checked_sub_signed(TimeDelta::nanoseconds(position.saturating_sub(edge)))
            else {
                return DateTime::<Utc>::MIN_UTC;
            };
            // A transition landing exactly on the candidate counts: what
            // precedes it ran on the older offset.
            let low = candidate.timestamp() - i64::from(candidate.timestamp_subsec_nanos() == 0);
            let Some(transition) = last_transition(low, cursor.timestamp(), timezone) else {
                return candidate;
            };
            // Edges fall on whole minutes and offsets on whole seconds, so
            // one nanosecond earlier is the last instant on the older offset.
            let transition = from_secs(transition);
            let before = transition - TimeDelta::nanoseconds(1);
            if !self.is_open(before, timezone) {
                return transition;
            }
            cursor = before;
        }
    }

    /// The window open at `at`, or `None` when `at` is outside every window.
    pub fn containing(&self, at: DateTime<Utc>, timezone: Tz) -> Option<Window> {
        if self.always() {
            return Some(Window {
                start: DateTime::<Utc>::MIN_UTC,
                end: DateTime::<Utc>::MAX_UTC,
            });
        }
        self.is_open(at, timezone).then(|| Window {
            start: self.opened_at(at, timezone),
            end: self.next_flip(at, timezone),
        })
    }

    /// `at` itself when a window is open, otherwise the next window start.
    pub fn next_allowed(&self, at: DateTime<Utc>, timezone: Tz) -> DateTime<Utc> {
        if self.always() || self.is_open(at, timezone) {
            at
        } else {
            self.next_flip(at, timezone)
        }
    }

    /// Time within `[from, until)` during which a window is open; zero when
    /// `until` is not after `from`.
    pub fn active_duration(
        &self,
        from: DateTime<Utc>,
        until: DateTime<Utc>,
        timezone: Tz,
    ) -> TimeDelta {
        if until <= from {
            return TimeDelta::zero();
        }
        if self.always() {
            return until - from;
        }
        let mut total = TimeDelta::zero();
        let mut open = self.is_open(from, timezone);
        let mut cursor = from;
        while cursor < until {
            let flip = self.next_flip(cursor, timezone).min(until);
            if open {
                total += flip - cursor;
            }
            open = !open;
            cursor = flip;
        }
        total
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono_tz::America::New_York;
    use chrono_tz::UTC;

    fn windows(json: &str) -> ExecutionWindows {
        serde_json::from_str(json).unwrap()
    }

    fn rejected(json: &str) -> String {
        serde_json::from_str::<ExecutionWindows>(json)
            .unwrap_err()
            .to_string()
    }

    fn utc(text: &str) -> DateTime<Utc> {
        format!("{text}Z").parse().unwrap()
    }

    fn window(start: &str, end: &str) -> Option<Window> {
        Some(Window {
            start: utc(start),
            end: utc(end),
        })
    }

    const WEEKDAYS: &str = r#"[{"days":["MO","TU","WE","TH","FR"],"start":"09:00","end":"18:00"}]"#;

    #[test]
    fn rejects_invalid_definitions() {
        for (json, expected) in [
            ("[]", "at least one window"),
            (
                r#"[{"days":[],"start":"09:00","end":"18:00"}]"#,
                "must not be empty",
            ),
            (
                r#"[{"days":["XX"],"start":"09:00","end":"18:00"}]"#,
                "unknown variant",
            ),
            (
                r#"[{"start":"09:00","end":"18:00","zone":"x"}]"#,
                "unknown field",
            ),
            (r#"[{"start":"09:00","end":"09:00"}]"#, "both 09:00"),
            (r#"[{"start":"00:00","end":"00:00"}]"#, "both 00:00"),
            (
                r#"[{"start":"24:00","end":"06:00"}]"#,
                "only valid as a window end",
            ),
            (r#"[{"start":"9:00","end":"18:00"}]"#, "HH:MM"),
            (r#"[{"start":"09:00","end":"18:00:00"}]"#, "HH:MM"),
            (r#"[{"start":"09:60","end":"18:00"}]"#, "out of range"),
            (r#"[{"start":"09:00","end":"24:01"}]"#, "out of range"),
            (r#"[{"start":"09:00"}]"#, "missing field"),
        ] {
            let error = rejected(json);
            assert!(error.contains(expected), "{json}: {error}");
        }
    }

    #[test]
    fn displays_and_round_trips() {
        let parsed = windows(
            r#"[{"days":["MO","TU","WE","TH","FR"],"start":"09:00","end":"18:00"},
                {"days":["SA","MO"],"start":"22:00","end":"24:00"},
                {"days":["SU","TU","SA"],"start":"22:00","end":"06:00"},
                {"start":"00:00","end":"06:30"}]"#,
        );
        assert_eq!(
            parsed.to_string(),
            "MO-FR 09:00-18:00; MO,SA 22:00-24:00; TU,SA,SU 22:00-06:00; 00:00-06:30"
        );
        let json = serde_json::to_string(&parsed).unwrap();
        assert!(
            json.ends_with(r#"{"start":"00:00","end":"06:30"}]"#),
            "{json}"
        );
        assert_eq!(windows(&json), parsed);
    }

    #[test]
    fn start_is_inclusive_and_end_exclusive() {
        let weekdays = windows(WEEKDAYS);
        // 2026-01-05 is a Monday.
        let expected = window("2026-01-05T09:00:00", "2026-01-05T18:00:00");
        assert_eq!(
            weekdays.containing(utc("2026-01-05T08:59:59.999"), UTC),
            None
        );
        assert_eq!(
            weekdays.containing(utc("2026-01-05T09:00:00"), UTC),
            expected
        );
        assert_eq!(
            weekdays.containing(utc("2026-01-05T17:59:59.999"), UTC),
            expected
        );
        assert_eq!(weekdays.containing(utc("2026-01-05T18:00:00"), UTC), None);
        assert_eq!(weekdays.containing(utc("2026-01-10T12:00:00"), UTC), None);
    }

    #[test]
    fn merges_overlapping_and_adjacent_windows() {
        let split = windows(
            r#"[{"days":["MO"],"start":"13:00","end":"18:00"},
                {"days":["MO"],"start":"09:00","end":"12:00"},
                {"days":["MO"],"start":"12:00","end":"14:00"}]"#,
        );
        assert_eq!(
            split.containing(utc("2026-01-05T12:00:00"), UTC),
            window("2026-01-05T09:00:00", "2026-01-05T18:00:00")
        );

        let midnight = windows(
            r#"[{"days":["MO"],"start":"20:00","end":"24:00"},
                {"days":["TU"],"start":"00:00","end":"04:00"}]"#,
        );
        let expected = window("2026-01-05T20:00:00", "2026-01-06T04:00:00");
        assert_eq!(
            midnight.containing(utc("2026-01-05T23:59:59"), UTC),
            expected
        );
        assert_eq!(
            midnight.containing(utc("2026-01-06T00:00:00"), UTC),
            expected
        );

        let week_wrap = windows(
            r#"[{"days":["SU"],"start":"22:00","end":"24:00"},
                {"days":["MO"],"start":"00:00","end":"02:00"}]"#,
        );
        let expected = window("2026-01-04T22:00:00", "2026-01-05T02:00:00");
        assert_eq!(
            week_wrap.containing(utc("2026-01-04T23:00:00"), UTC),
            expected
        );
        assert_eq!(
            week_wrap.containing(utc("2026-01-05T00:00:00"), UTC),
            expected
        );
        assert_eq!(week_wrap.containing(utc("2026-01-05T02:00:00"), UTC), None);
    }

    #[test]
    fn overnight_windows_belong_to_their_start_day() {
        let friday = windows(r#"[{"days":["FR"],"start":"22:00","end":"06:00"}]"#);
        let expected = window("2026-01-09T22:00:00", "2026-01-10T06:00:00");
        assert_eq!(friday.containing(utc("2026-01-09T22:00:00"), UTC), expected);
        assert_eq!(friday.containing(utc("2026-01-10T05:59:59"), UTC), expected);
        assert_eq!(friday.containing(utc("2026-01-10T06:00:00"), UTC), None);
        assert_eq!(friday.containing(utc("2026-01-09T03:00:00"), UTC), None);
        assert_eq!(friday.containing(utc("2026-01-10T23:00:00"), UTC), None);

        let sunday = windows(r#"[{"days":["SU"],"start":"22:00","end":"06:00"}]"#);
        assert_eq!(
            sunday.containing(utc("2026-01-05T03:00:00"), UTC),
            window("2026-01-04T22:00:00", "2026-01-05T06:00:00")
        );

        let to_midnight = windows(r#"[{"days":["FR"],"start":"22:00","end":"00:00"}]"#);
        assert_eq!(
            to_midnight.containing(utc("2026-01-09T23:00:00"), UTC),
            window("2026-01-09T22:00:00", "2026-01-10T00:00:00")
        );
    }

    #[test]
    fn full_week_coverage_never_closes() {
        let sentinel = Some(Window {
            start: DateTime::<Utc>::MIN_UTC,
            end: DateTime::<Utc>::MAX_UTC,
        });
        let at = utc("2026-03-08T06:59:59");
        for json in [
            r#"[{"start":"00:00","end":"24:00"}]"#,
            r#"[{"start":"09:00","end":"21:00"},{"start":"21:00","end":"09:00"}]"#,
            r#"[{"days":["MO","TU","WE","TH","FR"],"start":"00:00","end":"24:00"},
                {"days":["SA"],"start":"00:00","end":"12:00"},
                {"days":["SA"],"start":"12:00","end":"06:00"},
                {"days":["SU"],"start":"06:00","end":"00:00"}]"#,
        ] {
            let all = windows(json);
            assert_eq!(all.containing(at, New_York), sentinel, "{json}");
            assert_eq!(all.next_allowed(at, New_York), at);
            assert_eq!(
                all.active_duration(at, at + TimeDelta::days(400), New_York),
                TimeDelta::days(400)
            );
        }
    }

    #[test]
    fn next_allowed_finds_the_following_start() {
        let weekdays = windows(WEEKDAYS);
        let last = DateTime::<Utc>::MAX_UTC;
        assert_eq!(weekdays.next_allowed(last, chrono_tz::Asia::Tokyo), last);
        let inside = utc("2026-01-05T10:15:30");
        assert_eq!(weekdays.next_allowed(inside, UTC), inside);
        assert_eq!(
            weekdays.next_allowed(utc("2026-01-05T18:00:00"), UTC),
            utc("2026-01-06T09:00:00")
        );
        // Friday evening skips the weekend, across the weekly wrap.
        assert_eq!(
            weekdays.next_allowed(utc("2026-01-09T18:00:00"), UTC),
            utc("2026-01-12T09:00:00")
        );
        // The same wall clock lands on a different instant in another zone.
        assert_eq!(
            weekdays.next_allowed(utc("2026-01-09T23:00:00"), New_York),
            utc("2026-01-12T14:00:00")
        );
    }

    #[test]
    fn active_duration_counts_only_open_time() {
        let weekdays = windows(WEEKDAYS);
        let monday = utc("2026-01-05T00:00:00");
        assert_eq!(
            weekdays.active_duration(monday, monday + TimeDelta::days(7), UTC),
            TimeDelta::hours(45)
        );
        assert_eq!(
            weekdays.active_duration(utc("2026-01-05T17:30:00"), utc("2026-01-06T09:15:00"), UTC),
            TimeDelta::minutes(45)
        );
        assert_eq!(
            weekdays.active_duration(
                utc("2026-01-05T10:00:00"),
                utc("2026-01-05T10:00:01.5"),
                UTC
            ),
            TimeDelta::milliseconds(1500)
        );
        assert_eq!(
            weekdays.active_duration(utc("2026-01-10T00:00:00"), utc("2026-01-11T00:00:00"), UTC),
            TimeDelta::zero()
        );
        assert_eq!(
            weekdays.active_duration(monday + TimeDelta::days(7), monday, UTC),
            TimeDelta::zero()
        );
    }

    // New York skips 02:00-03:00 local on 2026-03-08 at 07:00Z.
    #[test]
    fn dst_gap_uses_the_wall_clock_that_exists() {
        let in_gap = windows(r#"[{"start":"02:30","end":"03:30"}]"#);
        assert_eq!(
            in_gap.containing(utc("2026-03-08T06:59:59"), New_York),
            None
        );
        let expected = window("2026-03-08T07:00:00", "2026-03-08T07:30:00");
        assert_eq!(
            in_gap.containing(utc("2026-03-08T07:00:00"), New_York),
            expected
        );
        assert_eq!(
            in_gap.containing(utc("2026-03-08T07:29:59"), New_York),
            expected
        );
        assert_eq!(
            in_gap.next_allowed(utc("2026-03-08T05:00:00"), New_York),
            utc("2026-03-08T07:00:00")
        );

        let skipped = windows(r#"[{"start":"02:00","end":"03:00"}]"#);
        assert_eq!(
            skipped.next_allowed(utc("2026-03-08T05:00:00"), New_York),
            utc("2026-03-09T06:00:00")
        );
        assert_eq!(
            skipped.active_duration(
                utc("2026-03-08T00:00:00"),
                utc("2026-03-09T00:00:00"),
                New_York
            ),
            TimeDelta::zero()
        );

        let across = windows(r#"[{"start":"01:00","end":"04:00"}]"#);
        let expected = window("2026-03-08T06:00:00", "2026-03-08T08:00:00");
        assert_eq!(
            across.containing(utc("2026-03-08T06:30:00"), New_York),
            expected
        );
        assert_eq!(
            across.containing(utc("2026-03-08T07:30:00"), New_York),
            expected
        );
        assert_eq!(
            across.active_duration(
                utc("2026-03-08T00:00:00"),
                utc("2026-03-09T00:00:00"),
                New_York
            ),
            TimeDelta::hours(2)
        );

        let ends_in_gap = windows(r#"[{"start":"01:00","end":"02:30"}]"#);
        assert_eq!(
            ends_in_gap.containing(utc("2026-03-08T06:30:00"), New_York),
            window("2026-03-08T06:00:00", "2026-03-08T07:00:00")
        );

        // The day after the change opens an hour earlier in UTC.
        let weekdays = windows(WEEKDAYS);
        assert_eq!(
            weekdays.next_allowed(utc("2026-03-06T23:00:00"), New_York),
            utc("2026-03-09T13:00:00")
        );
    }

    // New York repeats 01:00-02:00 local on 2026-11-01 at 06:00Z.
    #[test]
    fn dst_fold_is_open_on_both_occurrences() {
        let straddling = windows(r#"[{"start":"01:30","end":"02:30"}]"#);
        let first = window("2026-11-01T05:30:00", "2026-11-01T06:00:00");
        let second = window("2026-11-01T06:30:00", "2026-11-01T07:30:00");
        assert_eq!(
            straddling.containing(utc("2026-11-01T05:30:00"), New_York),
            first
        );
        assert_eq!(
            straddling.containing(utc("2026-11-01T05:59:59"), New_York),
            first
        );
        assert_eq!(
            straddling.containing(utc("2026-11-01T06:00:00"), New_York),
            None
        );
        assert_eq!(
            straddling.next_allowed(utc("2026-11-01T06:10:00"), New_York),
            utc("2026-11-01T06:30:00")
        );
        assert_eq!(
            straddling.containing(utc("2026-11-01T06:30:00"), New_York),
            second
        );
        assert_eq!(
            straddling.containing(utc("2026-11-01T07:29:59"), New_York),
            second
        );
        assert_eq!(
            straddling.active_duration(
                utc("2026-11-01T00:00:00"),
                utc("2026-11-02T00:00:00"),
                New_York
            ),
            TimeDelta::minutes(90)
        );

        let repeated = windows(r#"[{"start":"01:00","end":"02:00"}]"#);
        let expected = window("2026-11-01T05:00:00", "2026-11-01T07:00:00");
        assert_eq!(
            repeated.containing(utc("2026-11-01T05:30:00"), New_York),
            expected
        );
        assert_eq!(
            repeated.containing(utc("2026-11-01T06:00:00"), New_York),
            expected
        );
        assert_eq!(
            repeated.containing(utc("2026-11-01T06:30:00"), New_York),
            expected
        );
        assert_eq!(
            repeated.containing(utc("2026-11-01T07:00:00"), New_York),
            None
        );

        let overnight = windows(r#"[{"start":"22:00","end":"06:00"}]"#);
        assert_eq!(
            overnight.containing(utc("2026-11-01T08:00:00"), New_York),
            window("2026-11-01T02:00:00", "2026-11-01T11:00:00")
        );
    }
}
