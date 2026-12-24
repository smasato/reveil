use chrono::{DateTime, Utc};
use eyre::{Context, Result};
use rusqlite::params;
use std::path::PathBuf;

use super::super::{Store, decode_status, decode_time, encode_time, run_column};
use super::{CalendarRun, SEGMENTS, closed_slots};
use crate::model::RunStatus;

// The latest update or finish bounds past releases. A resume overwrites
// started_at, so use the first start (or creation) to bound older segments.
// Keep the SQL bounds inclusive at microsecond precision; filter exactly
// against the caller's window when emitting each interval.
const RUNS: &str = "FROM runs \
     WHERE (status IN ('skipped', 'missed') AND scheduled_at BETWEEN ?1 AND ?2) \
        OR (status NOT IN ('queued', 'skipped', 'missed') \
         AND COALESCE(first_started_at, CASE WHEN segment > 0 THEN created_at ELSE started_at END) <= ?2 \
         AND (updated_at >= ?1 OR finished_at >= ?1 OR awaiting_stop = 1 \
              OR status IN ('starting', 'working')))";

impl Store {
    /// The occupied intervals overlapping `[since, until)`, with their
    /// unclipped bounds and no end for a slot still held. Skipped and missed
    /// occurrences are point markers at their scheduled time.
    pub(crate) fn calendar_runs(
        &self,
        since: DateTime<Utc>,
        until: DateTime<Utc>,
    ) -> Result<Vec<CalendarRun>> {
        if since >= until {
            return Ok(Vec::new());
        }
        let mut runs = self
            .conn
            .prepare_cached(&format!(
                "SELECT id, task_id, repo, status, segment, scheduled_at, started_at, \
                 finished_at, awaiting_stop, {} {RUNS}",
                run_column("worker_id", &self.missing_columns)
            ))
            .wrap_err("prepare calendar runs query")?;
        let mut segments = self
            .conn
            .prepare_cached(SEGMENTS)
            .wrap_err("prepare run segments query")?;
        let mut rows = runs.query(params![encode_time(since), encode_time(until)])?;
        let mut calendar = Vec::new();
        while let Some(row) = rows.next()? {
            let id = row.get_ref(0)?.as_str()?;
            let status = decode_status(row.get_ref(3)?.as_str()?)?;
            let segment: u32 = row.get(4)?;
            let mut push = |segment, status, start, end: Option<i64>| -> Result<()> {
                let start = decode_time(start)?;
                if start >= until {
                    return Ok(());
                }
                let end = end.map(decode_time).transpose()?;
                let overlaps = if matches!(status, RunStatus::Skipped | RunStatus::Missed) {
                    start >= since
                } else {
                    end.is_none_or(|end| end > since.max(start))
                };
                if overlaps {
                    calendar.push(CalendarRun {
                        id: id.to_owned(),
                        task: row.get(1)?,
                        repo: PathBuf::from(row.get_ref(2)?.as_str()?),
                        status,
                        segment,
                        worker: row.get(9)?,
                        start,
                        end,
                    });
                }
                Ok(())
            };
            if matches!(status, RunStatus::Skipped | RunStatus::Missed) {
                let at = row.get(5)?;
                push(segment, status, at, Some(at))?;
                continue;
            }
            let started_at = row.get::<_, Option<i64>>(6)?;
            let active = status.holds_slot() || row.get::<_, bool>(8)?;
            // A first segment still running or finished successfully could
            // not have given up its slot and later acquired it to run again.
            if segment == 0 && (status.holds_slot() || status.is_success()) {
                if let Some(start) = started_at {
                    if active {
                        push(segment, status, start, None)?;
                    } else if let Some(end) = row.get(7)? {
                        push(segment, status, start, Some(end))?;
                    }
                }
                continue;
            }
            let state = closed_slots(&mut segments, id, |slot| {
                let Some(number) = slot.segment else {
                    return Ok(());
                };
                let number =
                    u32::try_from(number).wrap_err("stored event segment is out of range")?;
                // The current segment's status is the action guard; an
                // earlier segment keeps the status at which it let go.
                let status = if number == segment {
                    status
                } else {
                    decode_status(slot.status)?
                };
                push(number, status, slot.start, Some(slot.end))
            })
            .wrap_err_with(|| format!("read calendar slots for {id}"))?;
            if active && let Some(start) = state.open_start(segment, started_at) {
                push(segment, status, start, None)?;
            }
        }
        Ok(calendar)
    }
}
