use super::{Paths, button};
use crate::cli::{
    self,
    tern::{
        EMPTY, Filters,
        actions::OFFLINE,
        attention, field, format_duration, layout, local_time_tz,
        operations::{action_key, text, when},
        timestamp,
    },
};
use chrono::{DateTime, Utc};
use eyre::{Result, bail};
use serde_json::Value;
use tern_sdk::ui::{self, Column, Icon, TableRow, TextCell, Tone};

pub(super) const BACK: &str = "cleanup-back";
pub(super) const OPEN_RUN: &str = "cleanup-open-run-";
pub(super) const RETRY: &str = "cleanup-retry-";
const TABLE: &str = "cleanup-runs";

#[derive(Default)]
pub(super) struct Cleanup {
    rows: Vec<Value>,
    inspected: Option<String>,
}

fn id(row: &Value) -> &str {
    row["id"].as_str().unwrap_or_default()
}

/// List only while Cleanup is visible. Inspection is requested on demand,
/// not when moving selection or refreshing the table.
pub(super) async fn inventory(paths: &Paths) -> Result<Vec<Value>> {
    let Value::Array(mut rows) = cli::cleanup_inventory(paths, None).await? else {
        bail!("Cleanup list did not return an inventory");
    };
    rows.retain(|row| !id(row).is_empty());
    Ok(rows)
}

pub(super) async fn inspect(paths: &Paths, run_id: &str) -> Result<Value> {
    let inspected = cli::cleanup_inventory(paths, Some(run_id)).await?;
    if id(&inspected) != run_id {
        bail!("Cleanup inspection did not return run {run_id}");
    }
    Ok(inspected)
}

impl Cleanup {
    pub(super) fn replace(&mut self, rows: Vec<Value>) {
        self.rows = rows;
        if self
            .inspected
            .as_ref()
            .is_some_and(|id| self.row(id).is_none())
        {
            self.inspected = None;
        }
    }

    pub(super) fn row(&self, run_id: &str) -> Option<&Value> {
        self.rows.iter().find(|row| id(row) == run_id)
    }

    fn visible<'a>(&'a self, filters: &'a Filters) -> impl Iterator<Item = &'a Value> {
        self.rows.iter().filter(move |row| {
            filters.matches(
                [
                    "id", "task_id", "branch", "repo", "worktree", "reason", "cleanup",
                ]
                .into_iter()
                .filter_map(|key| text(&row[key]))
                .chain(attention::pull_requests(row).map(|pr| pr.url)),
            )
        })
    }

    pub(super) fn ids<'a>(&'a self, filters: &'a Filters) -> impl Iterator<Item = &'a str> {
        self.visible(filters).map(id)
    }

    pub(super) fn inspected(&self) -> Option<&Value> {
        self.row(self.inspected.as_deref()?)
    }

    pub(super) fn close(&mut self) -> bool {
        self.inspected.take().is_some()
    }

    pub(super) fn set_inspected(&mut self, run_id: String, inspected: Value) {
        let row = self
            .rows
            .iter_mut()
            .find(|row| id(row) == run_id)
            .expect("inspection belongs to the current inventory");
        *row = inspected;
        self.inspected = Some(run_id);
    }

    pub(super) fn view(
        &self,
        page: ui::Col<()>,
        filters: &Filters,
        online: bool,
        fresh: bool,
        now: DateTime<Utc>,
    ) -> ui::Col<()> {
        if let Some(row) = self.inspected() {
            return page
                .child(layout::toolbar().child(button("Back to cleanup", BACK).icon(Icon::Back)))
                .child(details(row, online, fresh, false, now));
        }
        let rows: Vec<_> = self
            .visible(filters)
            .map(|row| table_row(row, now))
            .collect();
        let shown = rows.len();
        let total = self.rows.len();
        let page = filters.toolbar(
            page.child(
                ui::text("Retained worktrees and failed or pending cleanup").tone(Tone::Muted),
            ),
            "Search runs, tasks, paths, branches or reasons",
            shown,
            total,
            None,
            Vec::new(),
        );
        let table = filters.table(
            ui::table()
                .key(TABLE)
                .selectable(true)
                .selected(&filters.selected)
                .col(
                    Column::new("task", "Task")
                        .grow(1.)
                        .priority(6.)
                        .truncate(ui::Truncate::End),
                )
                .col(
                    Column::new("reason", "Cleanup reason")
                        .grow(2.)
                        .priority(7.)
                        .truncate(ui::Truncate::End),
                )
                .col(Column::new("age", "Age").priority(5.))
                .col(
                    Column::new("branch", "Branch")
                        .priority(4.)
                        .truncate(ui::Truncate::End),
                )
                .col(
                    Column::new("path", "Worktree")
                        .grow(1.)
                        .priority(2.)
                        .truncate(ui::Truncate::End),
                )
                .col(Column::new("pr", "PR").priority(3.))
                .rows(rows),
        );
        layout::results(
            page,
            table,
            shown,
            total,
            "No worktrees need cleanup",
            "No matching cleanup records",
            Icon::Trash,
        )
    }
}

fn age_at(row: &Value) -> Option<DateTime<Utc>> {
    timestamp(&row["finished_at"]).or_else(|| timestamp(&row["created_at"]))
}

fn age(row: &Value, now: DateTime<Utc>) -> TextCell {
    if let Some(at) = age_at(row) {
        TextCell::new(format_duration((now - at).num_seconds().max(0) as u64))
            .title(local_time_tz(at))
    } else if let Some(seconds) = row["age_seconds"].as_u64() {
        TextCell::new(format_duration(seconds))
    } else {
        TextCell::new(EMPTY)
    }
}

fn reason(row: &Value) -> &str {
    text(&row["reason"])
        .or_else(|| text(&row["cleanup"]))
        .unwrap_or(EMPTY)
}

fn table_row(row: &Value, now: DateTime<Utc>) -> TableRow {
    let worktree = text(&row["worktree"]).unwrap_or(EMPTY);
    let links = attention::pull_request_links(row);
    let table = TableRow::new(id(row))
        .menu("Open details")
        .cell("task", TextCell::new(field(row, "task_id")).title(id(row)))
        .cell("reason", TextCell::new(reason(row)).title(reason(row)))
        .cell("age", age(row, now))
        .cell("branch", field(row, "branch"))
        .cell("path", TextCell::new(worktree).title(worktree));
    if links.is_empty() {
        table.cell("pr", EMPTY)
    } else {
        table.cell("pr", links)
    }
}

fn retry_problem(row: &Value, online: bool, fresh: bool) -> Option<&str> {
    if !online {
        Some(OFFLINE)
    } else if !fresh {
        Some("Refresh the cleanup inventory before retrying.")
    } else if row["retryable"] != true {
        Some(text(&row["reason"]).unwrap_or("This record cannot be retried."))
    } else if text(&row["worktree"]).is_none() {
        Some("This record has no worktree path.")
    } else {
        None
    }
}

pub(super) fn can_retry(row: &Value, online: bool, fresh: bool) -> bool {
    retry_problem(row, online, fresh).is_none()
}

pub(super) fn details(
    row: &Value,
    online: bool,
    fresh: bool,
    preview: bool,
    now: DateTime<Utc>,
) -> ui::Col<()> {
    let run_id = id(row);
    let mut controls = layout::toolbar();
    if preview {
        controls = controls.child(
            button("Inspect cleanup", "open-selected")
                .icon(Icon::Expand)
                .variant("primary")
                .keys(["enter"]),
        );
    }
    controls =
        controls.child(button("Open run", &action_key(OPEN_RUN, run_id)).icon(Icon::History));
    let retry = ui::button("Retry cleanup")
        .key(action_key(RETRY, run_id))
        .icon(Icon::Repeat);
    controls = controls.child(match retry_problem(row, online, fresh) {
        Some(reason) => retry.disabled(reason),
        None => retry
            .title("Review before queuing cleanup again")
            .on_click(()),
    });
    let links = attention::pull_request_links(row);
    let age = if let Some(at) = timestamp(&row["finished_at"]) {
        Some(when("Finished", at, now))
    } else if let Some(at) = timestamp(&row["created_at"]) {
        Some(when("Recorded", at, now))
    } else {
        row["age_seconds"]
            .as_u64()
            .map(|seconds| ui::text(format!("Age: {}", format_duration(seconds))))
    };
    ui::col()
        .gap("md")
        .child(
            layout::toolbar()
                .child(ui::icon(Icon::Trash))
                .child(ui::text(ui::Span::new(field(row, "task_id")).style("bold")))
                .child(if row["cleanup"] == "pending" {
                    ui::badge("Cleanup pending").tone(Tone::Pending)
                } else if row["retryable"] == true {
                    ui::badge("Retry candidate").tone(Tone::Warning)
                } else {
                    ui::badge("Not retryable").tone(Tone::Neutral)
                }),
        )
        .child(controls)
        .child(ui::text(reason(row)))
        .child(
            ui::kv()
                .item("Run", run_id)
                .item("Repository", field(row, "repo"))
                .item("Worktree", field(row, "worktree"))
                .item("Branch", field(row, "branch")),
        )
        .children(age)
        .children((!links.is_empty()).then(|| {
            layout::toolbar()
                .child(ui::text("Pull requests").tone(Tone::Muted))
                .child(ui::text(links))
        }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tern_sdk::View;

    #[test]
    fn missing_finish_uses_creation_time_and_idle_candidates_need_daemon() {
        let now = "2026-12-13T12:00:00Z".parse().unwrap();
        let row = json!({
            "id":"build.repo-1", "task_id":"build", "created_at":"2026-12-13T11:45:00Z",
            "repo":"/work/project", "worktree":"/work/dirty checkout", "branch":"agent/feature",
            "cleanup":"failed", "retryable":true, "reason":"Uncommitted changes",
            "artifacts":["https://github.com/acme/project/pull/123"]
        });
        let view = View::new().main(details(&row, false, true, true, now));
        let text = view.plain(160);
        for label in [
            "Open run",
            "Inspect cleanup",
            "Uncommitted changes",
            "/work/dirty checkout",
            "agent/feature",
            "15m ago",
            "#123",
        ] {
            assert!(text.contains(label), "{label}: {text}");
        }
        assert!(
            view.regions()[0]
                .unwrap()
                .to_json()
                .to_string()
                .contains(OFFLINE)
        );
        assert!(!can_retry(&row, true, false));
        assert!(can_retry(&row, true, true));
    }
}
