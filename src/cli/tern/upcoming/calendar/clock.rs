//! A local calendar week partitioned at midnights and offset changes.

use super::super::buckets::clock_change;
use chrono::{DateTime, NaiveDate, NaiveTime, TimeDelta, TimeZone, Utc};

const DAY: TimeDelta = TimeDelta::days(1);

pub(super) struct Week {
    pub first: NaiveDate,
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    spans: Vec<Span>,
    duration: TimeDelta,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Slice {
    pub date: NaiveDate,
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub top: f64,
    pub bottom: f64,
}

struct Span {
    date: NaiveDate,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    /// Start of the displayed hours projected using this span's offset.
    origin: DateTime<Utc>,
}

impl Span {
    fn position(&self, at: DateTime<Utc>, duration: TimeDelta) -> f64 {
        ((at - self.origin).as_seconds_f64() / duration.as_seconds_f64()).clamp(0.0, 1.0)
    }
}

impl Week {
    #[cfg(test)]
    pub fn new<Tz: TimeZone>(day: NaiveDate, tz: &Tz) -> Self {
        let first = day - TimeDelta::days(super::weekday(day) as i64);
        Self::starting(first, 7, tz)
    }

    pub fn starting<Tz: TimeZone>(first: NaiveDate, days: i64, tz: &Tz) -> Self {
        let next = first + TimeDelta::days(days);
        let mut spans = Vec::with_capacity(days as usize + 1);
        let midnight_utc = first.and_time(NaiveTime::MIN).and_utc();
        // Walk in UTC past both civil boundaries. A rollback after the
        // first midnight can revisit the date outside either edge.
        let mut at = midnight_utc - DAY;
        let stop = next.and_time(NaiveTime::MIN).and_utc() + DAY;
        while at < stop {
            let local = at.with_timezone(tz).naive_local();
            let date = local.date();
            let midnight = at - (local - date.and_time(NaiveTime::MIN));
            let next_midnight = midnight + DAY;
            let until = clock_change(at, next_midnight, tz).unwrap_or(next_midnight);
            if (first..next).contains(&date) {
                spans.push(Span {
                    date,
                    start: at,
                    end: until,
                    origin: midnight,
                });
            }
            at = until;
        }
        Self {
            first,
            start: spans.first().map_or(midnight_utc, |span| span.start),
            end: spans.last().map_or(midnight_utc, |span| span.end),
            spans,
            duration: DAY,
        }
    }

    /// Each side of a clock transition has its own offset. Clip both, not just
    /// the day's first occurrence of a repeated wall time.
    pub fn during(mut self, from: u32, until: u32) -> Self {
        self.duration = TimeDelta::minutes(i64::from(until - from));
        self.spans.retain_mut(|span| {
            span.origin += TimeDelta::minutes(i64::from(from));
            span.start = span.start.max(span.origin);
            span.end = span.end.min(span.origin + self.duration);
            span.start < span.end
        });
        self
    }

    pub fn slices(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> impl Iterator<Item = Slice> + '_ {
        let marker = start == end;
        let start = start.max(self.start);
        let end = end.min(self.end);
        let first = self.spans.partition_point(|span| span.end <= start);
        self.spans[first..].iter().map_while(move |span| {
            let start = start.max(span.start);
            let end = end.min(span.end);
            (start < end || marker && start == end).then(|| Slice {
                date: span.date,
                start,
                end,
                top: span.position(start, self.duration),
                bottom: span.position(end, self.duration),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono_tz::{
        America::{New_York, St_Johns},
        Asia::{Tehran, Tokyo},
        Australia::Lord_Howe,
        Pacific::Apia,
        Tz,
    };

    fn at(text: &str) -> DateTime<Utc> {
        text.parse().unwrap()
    }

    fn date(text: &str) -> NaiveDate {
        text.parse().unwrap()
    }

    /// The expected slices specify each date, UTC end, and local clock minutes.
    fn assert_slices(tz: Tz, start: &str, end: &str, expected: &[(&str, &str, u32, u32)]) {
        let (start, end) = (at(start), at(end));
        let week = Week::new(start.with_timezone(&tz).date_naive(), &tz);
        let mut slices = week.slices(start, end);
        let mut from = start;
        for &(day, until, top, bottom) in expected {
            let slice = slices.next().unwrap();
            let until = at(until);
            assert_eq!(slice.date, date(day));
            assert_eq!((slice.start, slice.end), (from, until));
            assert_eq!(slice.top, f64::from(top) / 1440.0);
            assert_eq!(slice.bottom, f64::from(bottom) / 1440.0);
            from = until;
        }
        assert!(slices.next().is_none());
        assert_eq!(from, end);
    }

    #[test]
    fn selected_hours_clip_intervals_and_exclude_the_end_marker_in_both_folds() {
        let week = Week::new(date("2026-11-01"), &New_York).during(75, 105);
        let from = at("2026-11-01T05:00:00Z");
        let end = at("2026-11-01T07:00:00Z");
        let twice: Vec<_> = week.slices(from, end).collect();
        assert_eq!(twice.len(), 2);
        for (i, slice) in twice.iter().enumerate() {
            let hour = from + TimeDelta::hours(i as i64);
            assert_eq!(slice.start, hour + TimeDelta::minutes(15));
            assert_eq!(slice.end, hour + TimeDelta::minutes(45));
            assert_eq!((slice.top, slice.bottom), (0., 1.));
            assert_eq!(week.slices(slice.start, slice.start).count(), 1);
            assert_eq!(week.slices(slice.end, slice.end).count(), 0);
        }
    }

    #[test]
    fn monday_boundaries_clip_the_week_and_exclude_the_next_one() {
        let week = Week::new(date("2026-12-13"), &Tokyo);
        assert_eq!(week.first, date("2026-12-07"));
        assert_eq!(week.start, at("2026-12-06T15:00:00Z"));
        assert_eq!(week.end, at("2026-12-13T15:00:00Z"));

        let before = week.start - TimeDelta::hours(1);
        let after = week.end + TimeDelta::hours(1);
        let mut slices = week.slices(before, after);
        let first = slices.next().unwrap();
        let last = slices.last().unwrap();
        assert_eq!(
            (first.date, first.start, first.top),
            (week.first, week.start, 0.0)
        );
        assert_eq!(
            (last.date, last.end, last.bottom),
            (date("2026-12-13"), week.end, 1.0)
        );
        assert!(week.slices(before, week.start).next().is_none());
        assert!(week.slices(week.end, after).next().is_none());
        assert!(week.slices(before, before).next().is_none());
        assert!(week.slices(week.end, week.end).next().is_none());

        let noon = week.start + TimeDelta::hours(12);
        for (point, position) in [(week.start, 0.0), (noon, 0.5)] {
            let mut slices = week.slices(point, point);
            let marker = slices.next().unwrap();
            assert_eq!(marker.date, week.first);
            assert_eq!((marker.start, marker.end), (point, point));
            assert_eq!((marker.top, marker.bottom), (position, position));
            assert!(slices.next().is_none());
        }
    }

    #[test]
    fn intervals_split_at_local_midnight() {
        assert_slices(
            Tokyo,
            "2026-12-07T14:30:00Z",
            "2026-12-07T15:15:00Z",
            &[
                ("2026-12-07", "2026-12-07T15:00:00Z", 1410, 1440),
                ("2026-12-08", "2026-12-07T15:15:00Z", 0, 15),
            ],
        );
    }

    #[test]
    fn spring_forward_leaves_a_gap_on_the_clock() {
        assert_slices(
            New_York,
            "2026-03-08T06:30:00Z",
            "2026-03-08T07:30:00Z",
            &[
                ("2026-03-08", "2026-03-08T07:00:00Z", 90, 120),
                ("2026-03-08", "2026-03-08T07:30:00Z", 180, 210),
            ],
        );
    }

    #[test]
    fn repeated_clock_times_have_distinct_utc_intervals() {
        assert_slices(
            New_York,
            "2026-11-01T05:00:00Z",
            "2026-11-01T07:00:00Z",
            &[
                ("2026-11-01", "2026-11-01T06:00:00Z", 60, 120),
                ("2026-11-01", "2026-11-01T07:00:00Z", 60, 120),
            ],
        );
    }

    #[test]
    fn a_half_hour_change_splits_at_the_transition() {
        assert_slices(
            Lord_Howe,
            "2026-04-04T14:45:00Z",
            "2026-04-04T15:45:00Z",
            &[
                ("2026-04-05", "2026-04-04T15:00:00Z", 105, 120),
                ("2026-04-05", "2026-04-04T15:45:00Z", 90, 135),
            ],
        );
    }

    #[test]
    fn a_skipped_date_has_no_slice() {
        assert_slices(
            Apia,
            "2011-12-30T09:30:00Z",
            "2011-12-30T10:30:00Z",
            &[
                ("2011-12-29", "2011-12-30T10:00:00Z", 1410, 1440),
                ("2011-12-31", "2011-12-30T10:30:00Z", 0, 30),
            ],
        );
    }

    #[test]
    fn a_midnight_rollback_revisits_the_previous_date() {
        assert_slices(
            St_Johns,
            "2009-11-01T02:29:00Z",
            "2009-11-01T03:31:00Z",
            &[
                ("2009-10-31", "2009-11-01T02:30:00Z", 1439, 1440),
                ("2009-11-01", "2009-11-01T02:31:00Z", 0, 1),
                ("2009-10-31", "2009-11-01T03:30:00Z", 1381, 1440),
                ("2009-11-01", "2009-11-01T03:31:00Z", 0, 1),
            ],
        );
    }

    #[test]
    fn a_midnight_rollback_keeps_only_the_requested_date_at_each_edge() {
        let from = at("2009-11-01T02:29:00Z");
        let until = at("2009-11-01T03:31:00Z");
        for (day, expected) in [
            (
                "2009-10-31",
                [
                    ("2009-11-01T02:29:00Z", "2009-11-01T02:30:00Z"),
                    ("2009-11-01T02:31:00Z", "2009-11-01T03:30:00Z"),
                ],
            ),
            (
                "2009-11-01",
                [
                    ("2009-11-01T02:30:00Z", "2009-11-01T02:31:00Z"),
                    ("2009-11-01T03:30:00Z", "2009-11-01T03:31:00Z"),
                ],
            ),
        ] {
            let week = Week::starting(date(day), 1, &St_Johns);
            assert!(
                week.slices(from, until)
                    .map(|s| (s.date, s.start, s.end))
                    .eq(expected.map(|(start, end)| (date(day), at(start), at(end))))
            );
        }
    }

    #[test]
    fn a_missing_monday_midnight_starts_the_week_at_its_first_valid_time() {
        let week = Week::new(date("2021-03-22"), &Tehran);
        let preceding = Week::new(date("2021-03-21"), &Tehran);
        let start = at("2021-03-21T20:30:00Z");
        assert_eq!(week.start, start);
        assert_eq!(preceding.end, start);
        assert!(preceding.slices(start, start).next().is_none());
        let marker = week.slices(start, start).next().unwrap();
        assert_eq!(marker.date, date("2021-03-22"));
        assert_eq!(marker.top, 1.0 / 24.0);
    }
}
