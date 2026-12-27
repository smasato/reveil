use super::{Engine, Task, schedule, shorten};
use crate::ipc::FreshnessInputs;
use crate::store::freshness::{self, Stretch};
use chrono::{DateTime, TimeDelta, Utc};
use eyre::Result;
use serde_json::{Map, Value};
use std::{ops::ControlFlow, time::Duration};

/// The history row still marks the first missed instant. Find the last actual
/// occurrence, not the wake time. Bound the forward scan even for a secondly
/// task; an UNTIL long before waking can make the last occurrence much older.
pub(super) fn last_missed(
    task: &Task,
    first: DateTime<Utc>,
    through: DateTime<Utc>,
) -> Result<DateTime<Utc>> {
    let near = (through - TimeDelta::minutes(1)).max(first);
    let mut last = first;
    schedule::scan_after(task, near, |at| {
        if at > through {
            return ControlFlow::Break(());
        }
        last = at;
        ControlFlow::Continue(())
    })?;
    if last > first || near == first {
        return Ok(last);
    }
    let Some(second) = schedule::next_after(task, first)?.filter(|at| *at <= near) else {
        return Ok(first);
    };
    last = second;
    // RRULE instants have whole-second precision. If no occurrence exists at
    // or above the pivot, it cannot exist above any later pivot either.
    let mut upper = near.timestamp();
    while upper > last.timestamp() {
        let span = upper - last.timestamp();
        let pivot = last + TimeDelta::seconds(span / 2 + span % 2);
        match schedule::next_after(task, pivot - TimeDelta::seconds(1))? {
            Some(at) if at.timestamp() <= upper => last = at,
            _ => upper = pivot.timestamp() - 1,
        }
    }
    Ok(last)
}

impl Engine {
    pub(super) fn refresh_freshness(&mut self, now: DateTime<Utc>) -> Result<()> {
        let mut pending = self.store.freshness_alerts()?;
        for task in self.config.tasks.values().filter(|task| task.enabled) {
            let Some(limit) = task.max_unchecked_secs else {
                continue;
            };
            let previous = pending.remove(&task.id);
            let stretch = self.store.freshness_stretch(&task.id, now)?;
            let next = stretch.filter(|stretch| {
                stretch
                    .deadline(limit)
                    .is_some_and(|deadline| deadline <= now)
            });
            self.store
                .reconcile_freshness_alert(&task.id, previous, next)?;
        }
        // Removed or disabled tasks and removed limits have no pending alert.
        for (task, stretch) in pending {
            self.store
                .reconcile_freshness_alert(&task, Some(stretch), None)?;
        }
        Ok(())
    }

    pub(super) fn freshness_inputs(&self) -> impl Iterator<Item = (&str, FreshnessInputs)> {
        self.config.tasks.values().map(|task| {
            (
                task.id.as_str(),
                FreshnessInputs {
                    enabled: task.enabled,
                    max_unchecked_secs: task.max_unchecked_secs,
                    next: self.next_due.get(&task.id).copied().flatten(),
                },
            )
        })
    }

    pub(super) fn task_freshness(&self, now: DateTime<Utc>) -> Result<Value> {
        let mut tasks = Map::new();
        for (id, inputs) in self.freshness_inputs() {
            let data = freshness::snapshot(
                Some(&self.store),
                id,
                inputs.enabled,
                inputs.max_unchecked_secs,
                inputs.next,
                now,
            )?;
            tasks.insert(id.to_owned(), serde_json::to_value(data)?);
        }
        Ok(Value::Object(tasks))
    }

    pub(super) fn freshness_notice_deadline(
        &self,
        task: &str,
        stretch: Stretch,
        now: DateTime<Utc>,
    ) -> Result<Option<DateTime<Utc>>> {
        let Some(limit) = self
            .config
            .tasks
            .get(task)
            .filter(|task| task.enabled)
            .and_then(|task| task.max_unchecked_secs)
        else {
            return Ok(None);
        };
        if self.store.freshness_stretch(task, now)? != Some(stretch) {
            return Ok(None);
        }
        Ok(stretch.deadline(limit))
    }

    pub(super) fn freshness_message(
        &self,
        task: &str,
        stretch: Stretch,
        now: DateTime<Utc>,
    ) -> Result<String> {
        let age = humantime::format_duration(Duration::from_secs(
            (now - stretch.since).num_seconds().max(0) as u64,
        ));
        let mut message = if stretch.checked {
            format!("reveil {task}: no successful task check for {age}.")
        } else {
            format!("reveil {task}: never checked, first due {age} ago.")
        };
        let data = freshness::snapshot(
            Some(&self.store),
            task,
            true,
            None,
            self.next_due.get(task).copied().flatten(),
            now,
        )?;
        if let Some(issue) = data.not_checked.first() {
            message.push(' ');
            message.push_str(&shorten(issue.explanation()));
        }
        message.push_str(&format!(" Inspect with `reveil task show {task}`."));
        Ok(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn task(rule: &str) -> Task {
        serde_json::from_value(json!({
            "id": "review", "enabled": true, "description": "", "prompt": "Inspect",
            "repo": "/repo", "base_remote": "origin", "base_branch": "main", "timezone": "UTC",
            "timeout_secs": 60, "rrule": rule, "dtstart": "2026-01-01T00:00:00",
        }))
        .unwrap()
    }

    fn first() -> DateTime<Utc> {
        "2026-01-01T00:00:00Z".parse().unwrap()
    }

    #[test]
    fn a_long_dense_gap_keeps_its_latest_due_without_replaying_occurrences() {
        let first = first();
        let last = first + TimeDelta::days(900);
        let through = last + TimeDelta::milliseconds(900);
        assert_eq!(
            last_missed(&task("FREQ=SECONDLY"), first, through).unwrap(),
            last
        );
    }

    #[test]
    fn a_gap_after_the_schedule_ends_does_not_use_the_wake_time() {
        let first = first();
        let through = first + TimeDelta::days(900);
        assert_eq!(
            last_missed(&task("FREQ=DAILY;COUNT=1"), first, through).unwrap(),
            first
        );
        assert_eq!(
            last_missed(&task("FREQ=MONTHLY;COUNT=4;BYMONTHDAY=1"), first, through).unwrap(),
            "2026-04-01T00:00:00Z".parse::<DateTime<Utc>>().unwrap()
        );
        assert_eq!(
            last_missed(
                &task("FREQ=SECONDLY;UNTIL=20260101T000005Z"),
                first,
                through
            )
            .unwrap(),
            first + TimeDelta::seconds(5)
        );
    }
}
