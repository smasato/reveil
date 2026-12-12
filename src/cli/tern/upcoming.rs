//! A chronological preview of scheduled occurrences, not a dispatch queue.

use super::{EMPTY, Filters, local_time, model_label, relative, short_time, time_cell};
use crate::{config::Config, model::Override, schedule};
use chrono::{DateTime, Local, Utc};
use std::collections::BTreeMap;
use std::ops::ControlFlow;
use tern_sdk::View;
use tern_sdk::ui::{self, Column, SelectOption, StatItem, TableRow, TextCell, Tone};

const LIMIT: usize = 20;

#[derive(Default)]
pub(super) struct Upcoming {
    pub rows: Vec<Occurrence>,
    errors: Vec<String>,
}

pub(super) struct Occurrence {
    pub id: String,
    pub task: String,
    pub at: DateTime<Utc>,
    rescheduled: bool,
    model: String,
    advisor: String,
}

impl Occurrence {
    fn kind(&self) -> (&'static str, Tone) {
        if self.rescheduled {
            ("Rescheduled", Tone::Warning)
        } else {
            ("Regular", Tone::Neutral)
        }
    }
}

impl Upcoming {
    pub fn new(
        config: &Config,
        overrides: &BTreeMap<String, Override>,
        now: DateTime<Utc>,
    ) -> Self {
        let mut slots = BTreeMap::new();
        let mut errors = Vec::new();
        for task in config.tasks.values().filter(|task| task.enabled) {
            // Keep only the earliest LIMIT slots across all tasks. Once this
            // task reaches the cutoff, none of its later dates can enter.
            let mut insert = |at, rescheduled| {
                let key = (at, task.id.as_str());
                slots.insert(key, (task, rescheduled));
                if slots.len() > LIMIT {
                    slots.pop_last();
                }
                if slots.len() == LIMIT && key >= *slots.last_key_value().unwrap().0 {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            };
            let mut after = now;
            if let Some(replacement) = overrides.get(&task.id) {
                if insert(replacement.due_at, true).is_break() {
                    continue;
                }
                // An override replaces all regular occurrences through its
                // due time. An overdue one does not replay missed ticks.
                after = now.max(replacement.due_at);
            }
            if let Err(error) = schedule::scan_after(task, after, |at| insert(at, false)) {
                errors.push(format!("{error:#}"));
            }
        }
        let rows = slots
            .into_iter()
            .map(|((at, id), (task, rescheduled))| Occurrence {
                id: format!("{id}@{}", at.timestamp()),
                task: id.to_owned(),
                at,
                rescheduled,
                model: model_label(task.model.as_deref(), task.thinking.as_deref()),
                advisor: model_label(task.advisor_model.as_deref(), None),
            })
            .collect();
        Self { rows, errors }
    }

    pub fn visible(&self, f: &Filters) -> impl Iterator<Item = &Occurrence> {
        self.rows.iter().filter(move |row| {
            let (kind, _) = row.kind();
            (f.status.is_empty() || f.status == kind)
                && f.matches([
                    row.task.as_str(),
                    row.model.as_str(),
                    row.advisor.as_str(),
                    kind,
                ])
        })
    }

    fn stats(&self, now: DateTime<Utc>) -> ui::Stats<()> {
        let today = now.with_timezone(&Local).date_naive();
        let mut today_count = 0;
        let mut rescheduled = 0;
        for row in &self.rows {
            today_count += usize::from(row.at.with_timezone(&Local).date_naive() == today);
            rescheduled += usize::from(row.rescheduled);
        }
        let next = self.rows.first().map_or_else(
            || StatItem::new("Next run", EMPTY),
            |row| {
                StatItem::new("Next run", short_time(row.at))
                    .sub(relative(row.at, now))
                    .title(local_time(row.at))
            },
        );
        ui::stats([
            StatItem::new("Upcoming", self.rows.len().to_string())
                .sub(format!("Next {LIMIT} · Local time")),
            StatItem::new("Today", today_count.to_string()),
            StatItem::new("Rescheduled", rescheduled.to_string()).tone(if rescheduled > 0 {
                Tone::Warning
            } else {
                Tone::Neutral
            }),
            next,
        ])
    }

    pub fn view(&self, page: ui::Col<()>, f: &Filters, now: DateTime<Utc>) -> View {
        let mut page = page.child(self.stats(now));
        for error in &self.errors {
            page = page.child(ui::text(error.as_str()).tone(Tone::Error));
        }
        let rows: Vec<_> = self
            .visible(f)
            .map(|row| {
                let (kind, tone) = row.kind();
                TableRow::new(&row.id)
                    .cell("at", time_cell(row.at, now))
                    .cell("task", row.task.as_str())
                    .cell("kind", TextCell::new(kind).dot(tone))
                    .cell("model", row.model.as_str())
                    .cell("advisor", row.advisor.as_str())
            })
            .collect();
        let filters = f
            .bar("Search tasks and models", rows.len(), self.rows.len())
            .child(ui::select().key("status").value(&f.status).options(vec![
                SelectOption::new("", "All schedules"),
                SelectOption::new("Regular", "Regular"),
                SelectOption::new("Rescheduled", "Rescheduled"),
            ]));
        View::new().main(
            page.child(filters).child(
                ui::table()
                    .key("upcoming")
                    .selectable(true)
                    .selected(&f.selected)
                    .col(Column::new("at", "Scheduled").priority(5.))
                    .col(Column::new("task", "Task").priority(4.).grow(1.))
                    .col(Column::new("kind", "Schedule").priority(3.))
                    .col(Column::new("model", "Model · effort").priority(2.))
                    .col(Column::new("advisor", "Advisor · effort").priority(1.))
                    .empty(if self.rows.is_empty() {
                        "No upcoming runs"
                    } else {
                        "No matching scheduled runs"
                    })
                    .rows(rows),
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeDelta;

    #[test]
    fn replacement_suppresses_regular_dates_through_its_due_time_only() {
        let config = crate::config::parse(
            r#"
[defaults]
repo = "/tmp"
base_branch = "main"
timezone = "Asia/Tokyo"
model = "provider/main"
thinking = "medium"
advisor_model = "provider/reviewer:high"
[tasks.daily]
enabled = true
prompt = "Check"
dtstart = "2026-01-01T09:00:00"
rrule = "FREQ=DAILY;COUNT=4"
[tasks.disabled]
prompt = "Skip"
dtstart = "2026-01-01T09:00:00"
rrule = "FREQ=HOURLY"
"#,
        )
        .unwrap();
        let now = "2026-01-01T00:00:00Z".parse::<DateTime<Utc>>().unwrap();
        let replacement = Override {
            task_id: "daily".into(),
            due_at: now + TimeDelta::days(2),
            source_run: None,
            reason: None,
            created_at: now,
            schedule: config.tasks["daily"].schedule_fingerprint(),
        };
        let overrides = BTreeMap::from([("daily".into(), replacement)]);
        let schedule = Upcoming::new(&config, &overrides, now);
        let dates: Vec<_> = schedule
            .rows
            .iter()
            .map(|r| (r.at, r.rescheduled))
            .collect();
        assert_eq!(
            dates,
            [
                (now + TimeDelta::days(2), true),
                (now + TimeDelta::days(3), false)
            ]
        );
        let mut filters = Filters::default();
        filters.status = "Rescheduled".into();
        let dates: Vec<_> = schedule.visible(&filters).map(|row| row.at).collect();
        assert_eq!(dates, [now + TimeDelta::days(2)]);

        let text = schedule.view(ui::col(), &filters, now).plain(180);
        assert!(text.contains("provider/main · medium"));
        assert!(text.contains("provider/reviewer:high"));
        assert!(
            text.lines()
                .any(|line| line.contains("daily") && line.contains("Rescheduled"))
        );
    }

    #[test]
    fn later_tasks_can_displace_dates_from_a_frequent_task_and_share_a_time() {
        let config = crate::config::parse(
            r#"
[defaults]
repo = "/tmp"
base_branch = "main"
timezone = "UTC"
[tasks.frequent]
enabled = true
prompt = "Check"
dtstart = "2026-01-01T00:00:00"
rrule = "FREQ=MINUTELY"
[tasks.once]
enabled = true
prompt = "Check"
dtstart = "2026-01-01T00:02:00"
rrule = "FREQ=DAILY;COUNT=1"
"#,
        )
        .unwrap();
        let now = "2026-01-01T00:00:00Z".parse::<DateTime<Utc>>().unwrap();
        let schedule = Upcoming::new(&config, &BTreeMap::new(), now);
        let rows = schedule.rows;
        assert_eq!(rows.len(), LIMIT);
        assert_eq!(rows[0].at, now + TimeDelta::minutes(1));
        assert_eq!(rows[1].at, rows[2].at);
        assert_eq!(rows[1].task, "frequent");
        assert_eq!(rows[2].task, "once");
        assert_eq!(
            rows.last().unwrap().at,
            now + TimeDelta::minutes(LIMIT as i64 - 1)
        );
    }
}
