use super::{
    EMPTY, Filters, local_time, model_label, model_name, relative, run_tone, short_time,
    status_label, time_cell,
};
use crate::{
    cli::TaskRow,
    paths::Paths,
    store::{LatestRun, Store},
};
use chrono::{DateTime, Utc};
use eyre::Result;
use std::{
    cmp::Ordering,
    collections::{BTreeSet, HashMap},
};
use tern_sdk::{
    View,
    ui::{self, Column, SelectOption, Sort, StatItem, TableRow, TextCell, Tone},
};

impl TaskRow {
    fn status(&self) -> (&'static str, Tone) {
        if self.enabled {
            ("Enabled", Tone::Success)
        } else {
            ("Disabled", Tone::Neutral)
        }
    }

    fn table_row(&self) -> TableRow {
        let (status, tone) = self.status();
        TableRow::new(&self.id)
            .cell("task", self.id.as_str())
            .cell("status", TextCell::new(status).dot(tone))
            .cell(
                "description",
                if self.description.is_empty() {
                    EMPTY
                } else {
                    self.description.as_str()
                },
            )
            .cell("repo", self.repo.as_str())
            .cell("timeout", self.timeout.as_str())
    }

    fn next_cell(&self, now: DateTime<Utc>, compact: bool) -> TextCell {
        let Some(at) = self.next else {
            return TextCell::new(if self.enabled {
                self.label.as_str()
            } else {
                EMPTY
            });
        };
        if !compact && !self.rescheduled {
            return time_cell(at, now);
        }
        let mut text = short_time(at);
        let wait = relative(at, now);
        let title = if compact {
            format!("{} · {wait}", self.label)
        } else {
            text.push_str(" · ");
            text.push_str(&wait);
            self.label.clone()
        };
        if self.rescheduled {
            text.push_str(" · Rescheduled");
            TextCell::new(text).dot(Tone::Warning).title(title)
        } else {
            TextCell::new(text).title(title)
        }
    }
}

fn stats(rows: &[TaskRow], schedule: StatItem) -> ui::Stats<()> {
    let enabled = rows.iter().filter(|r| r.enabled).count();
    ui::stats([
        StatItem::new("Tasks", rows.len().to_string()),
        StatItem::new("Enabled", enabled.to_string()).tone(Tone::Success),
        StatItem::new("Disabled", (rows.len() - enabled).to_string()),
        schedule,
    ])
}

fn table(interactive: bool) -> ui::Table<()> {
    let columns = [
        ("task", "Task", 9.),
        ("status", "Status", 8.),
        ("next", "Next run", if interactive { 7. } else { 3. }),
        ("last", "Last run", 6.),
        ("model", "Model · effort", 5.),
        ("advisor", "Advisor · effort", 4.),
        (
            "description",
            "Description",
            if interactive { 3. } else { 7. },
        ),
        ("repo", "Repo", 2.),
        ("timeout", "Timeout", 1.),
    ];
    ui::table().key("tasks").selectable(interactive).cols(
        columns
            .into_iter()
            .filter(|(id, _, _)| interactive || !matches!(*id, "last" | "model" | "advisor"))
            .map(|(id, name, priority)| {
                let col = Column::new(id, name)
                    .priority(priority)
                    .sortable(interactive);
                if id == "description" {
                    col.grow(1.)
                } else {
                    col
                }
            })
            .collect::<Vec<_>>(),
    )
}

fn last_run_time(run: &LatestRun) -> DateTime<Utc> {
    run.started_at.unwrap_or(run.created_at)
}

fn last_cell(run: Option<&LatestRun>, now: DateTime<Utc>, compact: bool) -> TextCell {
    let Some(run) = run else {
        return TextCell::new(EMPTY);
    };
    let status = status_label(&run.status);
    let at = last_run_time(run);
    let cell = if compact {
        TextCell::new(status).title(format!("{} · {}", local_time(at), relative(at, now)))
    } else {
        TextCell::new(format!("{status} · {}", relative(at, now))).title(local_time(at))
    };
    cell.dot(run_tone(&run.status))
}

pub(crate) fn tasks_view(rows: &[TaskRow]) -> View {
    let table = table(false).empty("No matching tasks").rows(
        rows.iter()
            .map(|row| row.table_row().cell("next", row.label.as_str()))
            .collect::<Vec<_>>(),
    );
    let next = rows
        .first()
        .and_then(|r| r.next)
        .map_or_else(|| EMPTY.to_owned(), local_time);
    let summary = stats(rows, StatItem::new("Next run", next));
    View::new().main(tern_sdk::nodes![summary, table])
}

#[derive(Default)]
pub(super) struct Tasks {
    pub rows: Vec<TaskRow>,
    pub column: String,
    pub descending: bool,
    last_runs: HashMap<String, LatestRun>,
}

impl Tasks {
    pub fn load(&mut self, rows: Vec<TaskRow>, paths: &Paths) -> Result<()> {
        self.rows = rows;
        self.last_runs.clear();
        if !self.rows.is_empty() && paths.database.try_exists()? {
            self.last_runs = Store::open_readonly(&paths.database)?
                .latest_runs(self.rows.iter().map(|row| row.id.as_str()))?;
        }
        Ok(())
    }

    pub fn visible(&self, f: &Filters) -> Vec<&TaskRow> {
        let mut rows: Vec<_> = self
            .rows
            .iter()
            .filter(|r| {
                (f.repo.is_empty() || f.repo == r.repo)
                    && match f.status.as_str() {
                        "Enabled" => r.enabled,
                        "Disabled" => !r.enabled,
                        "Rescheduled" => r.rescheduled,
                        _ => true,
                    }
                    && f.matches(
                        [
                            Some(r.id.as_str()),
                            Some(r.description.as_str()),
                            Some(r.repo.as_str()),
                            Some(model_name(r.model.as_deref())),
                            r.thinking.as_deref(),
                            Some(model_name(r.advisor.as_deref())),
                            Some(r.status().0),
                            r.rescheduled.then_some("Rescheduled"),
                        ]
                        .into_iter()
                        .flatten(),
                    )
            })
            .collect();
        // The CLI projection is already in ascending next-run order.
        let column = self.sort_column();
        if self.descending || column != "next" {
            let direction = |order: Ordering| {
                if self.descending {
                    order.reverse()
                } else {
                    order
                }
            };
            let by_date = |a: Option<DateTime<Utc>>, b: Option<DateTime<Utc>>| {
                a.is_none()
                    .cmp(&b.is_none())
                    .then_with(|| direction(a.cmp(&b)))
            };
            let last_at = |row: &TaskRow| self.last_runs.get(&row.id).map(last_run_time);
            rows.sort_by(|a, b| {
                direction(match column {
                    "task" => a.id.cmp(&b.id),
                    "description" => a.description.cmp(&b.description),
                    "model" => model_name(a.model.as_deref())
                        .cmp(model_name(b.model.as_deref()))
                        .then_with(|| a.thinking.cmp(&b.thinking)),
                    "advisor" => {
                        model_name(a.advisor.as_deref()).cmp(model_name(b.advisor.as_deref()))
                    }
                    "repo" => a.repo.cmp(&b.repo),
                    "timeout" => a.timeout_secs.cmp(&b.timeout_secs),
                    "status" => a.status().0.cmp(b.status().0),
                    "last" => return by_date(last_at(a), last_at(b)),
                    _ => return by_date(a.next, b.next),
                })
            });
        }
        rows
    }

    fn sort_column(&self) -> &str {
        if self.column.is_empty() {
            "next"
        } else {
            &self.column
        }
    }

    pub fn view(&self, page: ui::Col<()>, f: &Filters, now: DateTime<Utc>, cols: u32) -> View {
        // Leave room for Last run before Tern hides lower-priority columns.
        let compact = (1..100).contains(&cols);
        let rows = self.visible(f);
        let repos: BTreeSet<_> = self.rows.iter().map(|r| r.repo.as_str()).collect();
        let filters = f
            .bar(
                "Search tasks, repos, and models",
                rows.len(),
                self.rows.len(),
            )
            .child(ui::select().key("status").value(&f.status).options(vec![
                SelectOption::new("", "All statuses"),
                SelectOption::new("Enabled", "Enabled"),
                SelectOption::new("Disabled", "Disabled"),
                SelectOption::new("Rescheduled", "Rescheduled"),
            ]))
            .child(
                ui::select().key("repo").value(&f.repo).options(
                    std::iter::once(SelectOption::new("", "All repos"))
                        .chain(repos.into_iter().map(|s| SelectOption::new(s, s)))
                        .collect::<Vec<_>>(),
                ),
            );
        let sort = if self.descending {
            Sort::desc(self.sort_column())
        } else {
            Sort::asc(self.sort_column())
        };
        let table = table(true)
            .empty(if self.rows.is_empty() {
                "No tasks configured"
            } else {
                "No matching tasks"
            })
            .sort(sort)
            .selected(&f.selected)
            .rows(
                rows.into_iter()
                    .map(|row| {
                        row.table_row()
                            .cell("next", row.next_cell(now, compact))
                            .cell("last", last_cell(self.last_runs.get(&row.id), now, compact))
                            .cell(
                                "model",
                                model_label(row.model.as_deref(), row.thinking.as_deref()),
                            )
                            .cell("advisor", model_name(row.advisor.as_deref()))
                    })
                    .collect::<Vec<_>>(),
            );
        let changed = self.rows.iter().filter(|r| r.rescheduled).count();
        let schedule = StatItem::new("Rescheduled", changed.to_string()).tone(if changed > 0 {
            Tone::Warning
        } else {
            Tone::Neutral
        });
        View::new().main(
            page.child(stats(&self.rows, schedule))
                .child(filters)
                .child(table),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeDelta;

    fn row(id: &str) -> TaskRow {
        TaskRow {
            id: id.into(),
            description: String::new(),
            enabled: true,
            timeout_secs: 60,
            next: None,
            label: "never".into(),
            rescheduled: false,
            model: None,
            thinking: None,
            advisor: None,
            repo: "/repo".into(),
            timeout: "1m".into(),
        }
    }

    #[test]
    fn tasks_are_available_before_the_database_has_been_created() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths {
            config: dir.path().join("config.toml"),
            state_dir: dir.path().to_owned(),
            socket: dir.path().join("daemon.sock"),
            database: dir.path().join("state.sqlite3"),
            runs_dir: dir.path().join("runs"),
        };
        let mut tasks = Tasks::default();
        tasks.load(vec![row("before-first-run")], &paths).unwrap();

        assert!(!paths.database.exists());
        assert_eq!(tasks.visible(&Filters::default())[0].id, "before-first-run");
    }

    #[test]
    fn a_rescheduled_task_is_still_enabled_and_can_be_filtered_separately() {
        let now = "2026-12-01T00:00:00Z".parse::<DateTime<Utc>>().unwrap();
        let mut retry = row("retry-task");
        retry.next = Some(now + TimeDelta::minutes(30));
        retry.rescheduled = true;
        retry.label = "2026-12-01T00:30:00Z (rescheduled)".into();
        let tasks = Tasks {
            rows: vec![retry, row("regular-task")],
            ..Tasks::default()
        };
        let mut f = Filters::default();

        f.status = "Enabled".into();
        assert!(tasks.visible(&f).iter().any(|r| r.id == "retry-task"));

        f.status = "Rescheduled".into();
        let visible = tasks.visible(&f);
        assert_eq!(
            visible.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            ["retry-task"]
        );
        let text = tasks.view(ui::col(), &f, now, 180).plain(180);
        assert!(text.lines().any(|line| {
            line.contains("retry-task") && line.contains("Enabled") && line.contains("Rescheduled")
        }));
    }

    #[test]
    fn last_run_sort_follows_displayed_segment_time_and_keeps_missing_runs_last() {
        let at = "2026-12-01T00:00:00Z".parse::<DateTime<Utc>>().unwrap();
        let mut tasks = Tasks {
            rows: vec![row("unrun"), row("newer"), row("resumed")],
            column: "last".into(),
            last_runs: HashMap::from([
                (
                    "resumed".into(),
                    LatestRun {
                        created_at: at,
                        started_at: Some(at + TimeDelta::hours(2)),
                        status: "working".into(),
                    },
                ),
                (
                    "newer".into(),
                    LatestRun {
                        created_at: at + TimeDelta::hours(1),
                        started_at: None,
                        status: "queued".into(),
                    },
                ),
            ]),
            ..Tasks::default()
        };
        let f = Filters::default();

        for (descending, expected) in [
            (false, ["newer", "resumed", "unrun"]),
            (true, ["resumed", "newer", "unrun"]),
        ] {
            tasks.descending = descending;
            let ids: Vec<_> = tasks
                .visible(&f)
                .into_iter()
                .map(|row| row.id.as_str())
                .collect();
            assert_eq!(ids, expected);
        }
    }
}
