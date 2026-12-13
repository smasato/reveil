//! Clock-aligned time buckets over a schedule range.

use chrono::{DateTime, LocalResult, NaiveDate, Offset, TimeDelta, TimeZone, Timelike, Utc};

const HOUR: i64 = 3600;
const DAY: i64 = 24 * HOUR;

pub(super) struct Bucket {
    /// Stable while the bucket stays in the range: an hour's start as a Unix
    /// time, or a day's date.
    pub id: String,
    pub label: String,
    pub title: String,
}

#[derive(Default)]
enum Grid {
    #[default]
    None,
    /// The start of each clock hour, including partial hours at offset changes.
    Hours(Vec<DateTime<Utc>>),
    /// Calendar days counted from this date.
    Days(NaiveDate),
}

#[derive(Default)]
pub(super) struct Buckets {
    grid: Grid,
    pub list: Vec<Bucket>,
}

impl Buckets {
    /// Clock hours in `tz`; a change of offset can repeat, skip or shorten
    /// an hour. The ID identifies a UTC instant even when the clock repeats.
    pub fn hourly<Tz: TimeZone>(now: DateTime<Utc>, until: DateTime<Utc>, tz: &Tz) -> Self
    where
        Tz::Offset: std::fmt::Display,
    {
        let into_hour = |at: DateTime<Utc>| {
            let shown = at.with_timezone(tz);
            TimeDelta::seconds(i64::from(shown.minute() * 60 + shown.second()))
                + TimeDelta::nanoseconds(i64::from(at.timestamp_subsec_nanos()))
        };
        let nominal_start = now - into_hour(now);
        let mut start = clock_change(nominal_start, now, tz).unwrap_or(nominal_start);
        let mut starts = Vec::new();
        let mut list = Vec::new();
        while start <= until {
            let nominal_end = start + TimeDelta::hours(1) - into_hour(start);
            let end = clock_change(start, nominal_end, tz).unwrap_or(nominal_end);
            let shown = start.with_timezone(tz);
            let until = end.with_timezone(tz);
            let repeated = matches!(
                tz.from_local_datetime(&shown.naive_local()),
                LocalResult::Ambiguous(..)
            );
            let changes_offset = shown.offset().fix() != until.offset().fix();
            starts.push(start);
            list.push(Bucket {
                id: start.timestamp().to_string(),
                label: shown
                    .format(if repeated { "%a %H:%M %:z" } else { "%a %H:%M" })
                    .to_string(),
                title: if repeated || changes_offset {
                    format!(
                        "{} – {}",
                        shown.format("%Y-%m-%d %H:%M %:z"),
                        until.format("%Y-%m-%d %H:%M %:z")
                    )
                } else {
                    format!(
                        "{} – {}",
                        shown.format("%Y-%m-%d %H:%M"),
                        until.format("%H:%M")
                    )
                },
            });
            start = end;
        }
        Self {
            grid: Grid::Hours(starts),
            list,
        }
    }

    /// Calendar days of `tz` from the one holding `now` through the one
    /// holding `until`.
    pub fn daily<Tz: TimeZone>(now: DateTime<Utc>, until: DateTime<Utc>, tz: &Tz) -> Self {
        let today = now.with_timezone(tz).date_naive();
        let last = (until.with_timezone(tz).date_naive() - today).num_days();
        let list = (0..=last)
            .map(|day| {
                let date = today + TimeDelta::days(day);
                Bucket {
                    id: date.to_string(),
                    label: date.format("%a %m/%d").to_string(),
                    title: date.format("%A %Y-%m-%d").to_string(),
                }
            })
            .collect();
        Self {
            grid: Grid::Days(today),
            list,
        }
    }

    /// The bucket holding `at`, clamped to the range's first or last bucket.
    pub fn index<Tz: TimeZone>(&self, at: DateTime<Utc>, tz: &Tz) -> usize {
        match &self.grid {
            Grid::None => 0,
            Grid::Hours(starts) => starts
                .partition_point(|start| *start <= at)
                .saturating_sub(1),
            Grid::Days(today) => {
                let index = (at.with_timezone(tz).date_naive() - *today).num_days();
                usize::try_from(index)
                    .unwrap_or(0)
                    .min(self.list.len().saturating_sub(1))
            }
        }
    }

    pub fn position(&self, id: &str) -> Option<usize> {
        self.list.iter().position(|bucket| bucket.id == id)
    }

    /// The instant hour bucket `index` starts at. A day has none to give:
    /// it is a date of the local calendar, whose midnight a clock change
    /// can skip or repeat.
    pub fn hour(&self, index: usize) -> Option<DateTime<Utc>> {
        match &self.grid {
            Grid::Hours(starts) => starts.get(index).copied(),
            Grid::None | Grid::Days(_) => None,
        }
    }

    /// The instants that part the range's time among its buckets: `now`,
    /// where each bucket after the first begins, and `until`. An hour
    /// begins on the clock hour. A day begins with the first instant of its
    /// date or of a later one, wherever a clock change puts that, so a date
    /// the clock skips holds no time. Without a grid the range is one span.
    pub fn edges<Tz: TimeZone>(
        &self,
        now: DateTime<Utc>,
        until: DateTime<Utc>,
        tz: &Tz,
    ) -> Vec<DateTime<Utc>> {
        let mut edges = Vec::with_capacity(self.list.len() + 1);
        edges.push(now);
        for index in 1..self.list.len() {
            let last = edges[index - 1];
            let edge = match &self.grid {
                Grid::None => until,
                Grid::Hours(starts) => starts[index],
                Grid::Days(today) => {
                    let date = *today + TimeDelta::days(index as i64);
                    let reached = |at: DateTime<Utc>| at.with_timezone(tz).date_naive() >= date;
                    if reached(last) {
                        last
                    } else {
                        // Clock changes fall on whole seconds: halve the
                        // span between one before the date and one in it.
                        let (mut before, mut from) = (last.timestamp(), until.timestamp());
                        while from - before > 1 {
                            let middle = before + (from - before) / 2;
                            if DateTime::from_timestamp(middle, 0).is_some_and(reached) {
                                from = middle;
                            } else {
                                before = middle;
                            }
                        }
                        DateTime::from_timestamp(from, 0).unwrap_or(until)
                    }
                }
            };
            edges.push(edge.clamp(last, until));
        }
        edges.push(until);
        edges
    }

    /// Nominal seconds for comparing due load. Actual elapsed time,
    /// including partial buckets and clock changes, comes from `edges`.
    pub fn secs(&self) -> i64 {
        match self.grid {
            Grid::None => 0,
            Grid::Hours(_) => HOUR,
            Grid::Days(_) => DAY,
        }
    }
}

/// First offset change in `(start, end]`. Probe by the hour, then locate
/// the exact second: a transition need not fall on a clock hour.
pub(super) fn clock_change<Tz: TimeZone>(
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    tz: &Tz,
) -> Option<DateTime<Utc>> {
    let offset = |at: DateTime<Utc>| tz.offset_from_utc_datetime(&at.naive_utc()).fix();
    let original = offset(start);
    let mut before = start;
    while before < end {
        let after = (before + TimeDelta::hours(1)).min(end);
        if offset(after) == original {
            before = after;
            continue;
        }
        let (mut before, mut after) = (before.timestamp(), after.timestamp());
        while after - before > 1 {
            let middle = before + (after - before) / 2;
            let at = DateTime::from_timestamp(middle, 0).unwrap();
            if offset(at) == original {
                before = middle;
            } else {
                after = middle;
            }
        }
        return DateTime::from_timestamp(after, 0);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono_tz::{
        America::New_York, Asia::Kolkata, Asia::Tokyo, Australia::Lord_Howe, Pacific::Apia,
    };

    fn at(text: &str) -> DateTime<Utc> {
        text.parse().unwrap()
    }

    fn labels(buckets: &Buckets) -> Vec<&str> {
        buckets.list.iter().map(|b| b.label.as_str()).collect()
    }

    #[test]
    fn a_day_of_hours_starts_and_ends_inside_a_clock_hour() {
        // 20:17:30 in Tokyo.
        let now = at("2026-12-13T11:17:30.25Z");
        let until = now + TimeDelta::hours(24);
        let buckets = Buckets::hourly(now, until, &Tokyo);

        assert_eq!(buckets.list.len(), 25);
        assert_eq!(labels(&buckets)[..2], ["Sun 20:00", "Sun 21:00"]);
        assert_eq!(buckets.list[24].label, "Mon 20:00");
        assert_eq!(buckets.list[0].title, "2026-12-13 20:00 – 21:00");
        assert_eq!(buckets.secs(), 3600);
        assert_eq!(buckets.hour(0), Some(at("2026-12-13T11:00:00Z")));
        assert_eq!(buckets.hour(24), Some(at("2026-12-14T11:00:00Z")));

        // The first instant after now, both edges of an hour, and the end.
        assert_eq!(buckets.index(now, &Tokyo), 0);
        assert_eq!(buckets.index(at("2026-12-13T11:59:59Z"), &Tokyo), 0);
        assert_eq!(buckets.index(at("2026-12-13T12:00:00Z"), &Tokyo), 1);
        assert_eq!(buckets.index(until, &Tokyo), 24);
        // Before or after the range: never out of bounds.
        assert_eq!(buckets.index(now - TimeDelta::days(3), &Tokyo), 0);
        assert_eq!(buckets.index(until + TimeDelta::days(3), &Tokyo), 24);
        assert_eq!(buckets.position(&buckets.list[7].id), Some(7));
        assert_eq!(buckets.position("2026-12-13"), None);
    }

    #[test]
    fn now_on_the_hour_still_leaves_a_bucket_for_the_inclusive_end() {
        let now = at("2026-12-13T11:00:00Z");
        let until = now + TimeDelta::hours(24);
        let buckets = Buckets::hourly(now, until, &Tokyo);
        assert_eq!(buckets.list.len(), 25);
        assert_eq!(buckets.index(until - TimeDelta::seconds(1), &Tokyo), 23);
        assert_eq!(buckets.index(until, &Tokyo), 24);
    }

    #[test]
    fn clock_changes_repeat_or_skip_a_label_without_merging_hours() {
        // New York falls back at 06:00 UTC: 01:00 EDT is followed by 01:00 EST.
        let now = at("2026-11-01T04:30:00Z");
        let back = Buckets::hourly(now, now + TimeDelta::hours(24), &New_York);
        assert_eq!(
            labels(&back)[..4],
            [
                "Sun 00:00",
                "Sun 01:00 -04:00",
                "Sun 01:00 -05:00",
                "Sun 02:00"
            ]
        );
        assert_ne!(back.list[1].id, back.list[2].id);
        assert_eq!(back.index(at("2026-11-01T05:45:00Z"), &New_York), 1);
        assert_eq!(back.index(at("2026-11-01T06:15:00Z"), &New_York), 2);
        assert_eq!(back.list.len(), 25);

        // It springs forward at 07:00 UTC: 02:00 never shows on the clock.
        let now = at("2026-03-08T05:30:00Z");
        let forward = Buckets::hourly(now, now + TimeDelta::hours(24), &New_York);
        assert_eq!(
            labels(&forward)[..4],
            ["Sun 00:00", "Sun 01:00", "Sun 03:00", "Sun 04:00"]
        );
        assert_eq!(forward.list.len(), 25);
    }

    #[test]
    fn a_half_hour_clock_change_keeps_the_same_bucket_after_refresh() {
        // 02:00 daylight time becomes 01:30 standard time.
        let now = at("2026-04-04T14:20:00Z");
        let after = at("2026-04-04T15:00:00Z");
        let during = after + TimeDelta::minutes(15);
        let end = after + TimeDelta::hours(1);
        let grid = Buckets::hourly(now, end, &Lord_Howe);
        let refreshed = Buckets::hourly(during, end, &Lord_Howe);

        assert_eq!(grid.hour(grid.index(during, &Lord_Howe)), Some(after));
        assert_eq!(refreshed.hour(0), Some(after));
        assert_eq!(
            grid.edges(now, end, &Lord_Howe),
            [now, after, after + TimeDelta::minutes(30), end]
        );
    }

    #[test]
    fn hours_follow_the_local_clock_where_the_offset_is_not_whole() {
        // 16:50 in Kolkata (+05:30): the clock hour starts at 10:30 UTC.
        let now = at("2026-12-13T11:20:00Z");
        let buckets = Buckets::hourly(now, now + TimeDelta::hours(24), &Kolkata);
        assert_eq!(buckets.list[0].label, "Sun 16:00");
        assert_eq!(
            buckets.list[0].id,
            at("2026-12-13T10:30:00Z").timestamp().to_string()
        );
        assert_eq!(buckets.hour(1), Some(at("2026-12-13T11:30:00Z")));
        assert_eq!(buckets.index(at("2026-12-13T11:29:59Z"), &Kolkata), 0);
        assert_eq!(buckets.index(at("2026-12-13T11:30:00Z"), &Kolkata), 1);
    }

    #[test]
    fn a_week_of_days_assigns_by_local_date() {
        // Sunday 20:17 in Tokyo.
        let now = at("2026-12-13T11:17:00Z");
        let until = now + TimeDelta::days(7);
        let buckets = Buckets::daily(now, until, &Tokyo);

        assert_eq!(buckets.list.len(), 8);
        assert_eq!(labels(&buckets)[..2], ["Sun 12/13", "Mon 12/14"]);
        assert_eq!(buckets.list[7].label, "Sun 12/20");
        assert_eq!(buckets.list[7].id, "2026-12-20");
        assert_eq!(buckets.list[1].title, "Monday 2026-12-14");
        assert_eq!(buckets.secs(), 86_400);
        assert_eq!(buckets.hour(0), None);

        // 23:59:59 and 00:00:00 in Tokyo are different days, not one UTC day.
        assert_eq!(buckets.index(at("2026-12-13T14:59:59Z"), &Tokyo), 0);
        assert_eq!(buckets.index(at("2026-12-13T15:00:00Z"), &Tokyo), 1);
        assert_eq!(buckets.index(until, &Tokyo), 7);
        assert_eq!(buckets.index(now - TimeDelta::days(2), &Tokyo), 0);
        assert_eq!(buckets.position("2026-12-15"), Some(2));
    }

    #[test]
    fn a_skipped_calendar_day_keeps_an_empty_bucket_for_its_date() {
        // Samoa crossed the date line: Thursday 2011-12-29 ran into Saturday.
        let now = at("2011-12-29T22:00:00Z");
        let buckets = Buckets::daily(now, now + TimeDelta::days(2), &Apia);
        assert_eq!(
            labels(&buckets),
            ["Thu 12/29", "Fri 12/30", "Sat 12/31", "Sun 01/01"]
        );
        // One second after the 29th's last second is already the 31st.
        assert_eq!(buckets.index(at("2011-12-30T09:59:59Z"), &Apia), 0);
        assert_eq!(buckets.index(at("2011-12-30T10:00:00Z"), &Apia), 2);
    }

    #[test]
    fn edges_part_a_range_where_one_bucket_ends_and_the_next_begins() {
        // 20:17:30 in Tokyo: the first and the last hour are cut.
        let now = at("2026-12-13T11:17:30.25Z");
        let until = now + TimeDelta::hours(2);
        let hours = Buckets::hourly(now, until, &Tokyo);
        assert_eq!(
            hours.edges(now, until, &Tokyo),
            [
                now,
                at("2026-12-13T12:00:00Z"),
                at("2026-12-13T13:00:00Z"),
                until
            ]
        );

        // New York falls back on 2026-11-01: that local day lasts 25 hours.
        let now = at("2026-10-31T12:00:00Z");
        let until = now + TimeDelta::days(2);
        let days = Buckets::daily(now, until, &New_York);
        assert_eq!(
            days.edges(now, until, &New_York),
            [
                now,
                at("2026-11-01T04:00:00Z"),
                at("2026-11-02T05:00:00Z"),
                until
            ]
        );

        // Samoa skipped 2011-12-30: the bucket of that date holds no time.
        let now = at("2011-12-29T22:00:00Z");
        let until = now + TimeDelta::days(2);
        let skipped = Buckets::daily(now, until, &Apia);
        assert_eq!(
            skipped.edges(now, until, &Apia),
            [
                now,
                at("2011-12-30T10:00:00Z"),
                at("2011-12-30T10:00:00Z"),
                at("2011-12-31T10:00:00Z"),
                until
            ]
        );
        assert_eq!(Buckets::default().edges(now, until, &Apia), [now, until]);
    }

    #[test]
    fn without_a_grid_every_occurrence_is_in_bucket_zero() {
        let buckets = Buckets::default();
        assert!(buckets.list.is_empty());
        assert_eq!(buckets.secs(), 0);
        assert_eq!(buckets.index(at("2026-12-13T11:17:00Z"), &Tokyo), 0);
    }
}
