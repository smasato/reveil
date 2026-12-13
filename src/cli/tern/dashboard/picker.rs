use super::{Dashboard, Event, Filters, Input, Paths, cli, field, items, selection};
use crate::{
    cli::tern::{dashboard_config, relative, run_tone, status_label, timestamp},
    store::history::HistoryQuery,
};
use chrono::{DateTime, Utc};
use eyre::Result;
use serde_json::Value;
use std::collections::HashSet;
use tern_sdk::ui::{self, Icon, PickerItem};

struct Entry {
    key: String,
    label: String,
    detail: String,
    status: Option<String>,
}

#[derive(Default)]
pub(super) struct Picker {
    filter: Filters,
    entries: Vec<Entry>,
    warning: Option<String>,
}

fn recent(paths: &Paths) -> Result<Value> {
    let Some(store) = cli::task_store(paths)? else {
        return Ok(Value::Null);
    };
    store.history_page(
        &HistoryQuery {
            fields: Some(
                [
                    "id",
                    "task_id",
                    "status",
                    "started_at",
                    "created_at",
                    "summary",
                ]
                .map(String::from)
                .into(),
            ),
            limit: 100,
            ..Default::default()
        },
        |run| Ok(serde_json::to_value(run)?),
    )
}

fn run_detail(run: &Value, status: &str, id: &str, now: DateTime<Utc>) -> String {
    let mut detail = status_label(status);
    if let Some(at) = timestamp(&run["started_at"]).or_else(|| timestamp(&run["created_at"])) {
        detail.push_str(" · ");
        detail.push_str(&relative(at, now));
    }
    if let Some(line) = run["summary"]
        .as_str()
        .and_then(|s| s.trim().lines().next())
    {
        let line = line.trim_end();
        detail.push_str(" · ");
        if let Some((end, _)) = line.char_indices().nth(44) {
            detail.push_str(&line[..end]);
            detail.push('…');
        } else {
            detail.push_str(line);
        }
    }
    detail.push_str(" · ");
    match id.char_indices().rev().nth(7) {
        Some((start, _)) if start > 0 => {
            detail.push('…');
            detail.push_str(&id[start..]);
        }
        _ => detail.push_str(id),
    }
    detail
}

impl Picker {
    pub(super) fn load(paths: &Paths, status: &Value) -> Self {
        let mut picker = Self::default();
        let mut warnings = Vec::new();
        match dashboard_config(paths) {
            Ok((config, _)) => picker
                .entries
                .extend(config.tasks.into_values().map(|task| {
                    let repo = cli::repo_label(&task.repo);
                    let description = task.description.trim();
                    Entry {
                        key: format!("task:{}", task.id),
                        label: task.id,
                        detail: if description.is_empty() {
                            repo
                        } else {
                            format!("{repo} · {description}")
                        },
                        status: None,
                    }
                })),
            Err(error) => warnings.push(format!("Tasks unavailable: {error}")),
        }
        let history = recent(paths).unwrap_or_else(|error| {
            warnings.push(format!("History unavailable: {error}"));
            Value::Null
        });
        let mut ids = HashSet::new();
        let now = Utc::now();
        for run in items(&status["runs"]).iter().chain(items(&history["runs"])) {
            let Some(id) = run["id"].as_str() else {
                continue;
            };
            if ids.insert(id) {
                let status = field(run, "status");
                picker.entries.push(Entry {
                    key: format!("run:{id}"),
                    label: field(run, "task_id"),
                    detail: run_detail(run, &status, id, now),
                    status: Some(status),
                });
            }
        }
        if !warnings.is_empty() {
            picker.warning = Some(warnings.join(" · "));
        }
        picker.move_by(0);
        picker
    }

    fn visible(&self) -> impl Iterator<Item = &Entry> {
        self.entries.iter().filter(|row| {
            self.filter
                .matches([row.label.as_str(), &row.detail, &row.key])
        })
    }

    fn move_by(&mut self, step: isize) {
        let id = selection(
            self.visible().map(|r| r.key.as_str()),
            &self.filter.selected,
            step,
        );
        if id != self.filter.selected {
            self.filter.selected = id.to_owned();
        }
    }

    pub(super) fn view(&self) -> ui::Picker<()> {
        let rows = self
            .visible()
            .map(|row| PickerItem {
                icon: Some(if row.status.is_some() {
                    Icon::Activity
                } else {
                    Icon::ListChecks
                }),
                dot: row.status.as_deref().map(run_tone),
                detail: Some(row.detail.as_str().into()),
                ..PickerItem::new(&row.key, row.label.as_str())
            })
            .collect::<Vec<_>>();
        ui::picker()
            .key("jump")
            .size("md")
            .title("Quick open")
            .icon(Icon::Search)
            .subtitle(
                self.warning
                    .as_deref()
                    .unwrap_or("Tasks, live runs and 100 recent runs"),
            )
            .query(self.filter.text())
            .cursor(self.filter.caret())
            .placeholder("Search task, repository, status or run ID")
            .empty(if self.entries.is_empty() {
                "No tasks or runs available"
            } else {
                "No matching tasks or runs"
            })
            .items(rows)
            .selected(&self.filter.selected)
    }
}

impl Dashboard {
    pub(super) async fn picker_input(&mut self, paths: &Paths, input: &Input<()>) -> Result<()> {
        let Some(picker) = &mut self.picker else {
            return Ok(());
        };
        let target = match input {
            Input::Key(k) if k.is("escape") => None,
            Input::Key(k) if k.is("enter") => Some(picker.filter.selected.clone()),
            Input::Key(k) => {
                match k.name.as_str() {
                    "down" => picker.move_by(1),
                    "up" => picker.move_by(-1),
                    _ => {
                        picker.filter.key(k);
                        picker.move_by(0);
                    }
                }
                return Ok(());
            }
            Input::Event(Event::Select(e)) if e.id == "layer.jump" => {
                picker.filter.selected.clone_from(&e.item);
                return Ok(());
            }
            Input::Event(Event::Edit(e)) if e.id == "layer.jump" => {
                picker.filter.edit(e);
                picker.move_by(0);
                return Ok(());
            }
            Input::Event(Event::Activate(e)) if e.id == "layer.jump" => Some(e.item.clone()),
            Input::Event(Event::Action(e)) if e.id == "layer.jump" && e.act == "close" => None,
            Input::Event(Event::Action(e)) if e.id == "layer.jump" && e.act == "clear" => {
                picker.filter.clear();
                picker.move_by(0);
                return Ok(());
            }
            _ => return Ok(()),
        };
        if let Some(key) = target {
            if !picker.visible().any(|row| row.key == key) {
                return Ok(());
            }
            self.picker = None;
            if let Some(id) = key.strip_prefix("task:") {
                self.show_task(paths, id, None).await?;
            } else if let Some(id) = key.strip_prefix("run:") {
                self.show_run(paths, id).await?;
            }
        } else {
            self.picker = None;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::RunStatus,
        store::{Store, timeline::testing::run},
    };
    use chrono::TimeDelta;
    use serde_json::json;
    use tern_sdk::{Key, wire::Edit};

    fn paths(dir: &tempfile::TempDir) -> Paths {
        Paths::new(
            Some(dir.path().join("config.toml")),
            Some(dir.path().into()),
        )
        .unwrap()
    }

    #[test]
    fn quick_open_labels_tasks_and_finds_saved_runs_by_their_full_id() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);
        std::fs::write(
            &paths.config,
            r#"
[tasks.build]
repo = "/tmp"
base_branch = "main"
prompt = "Check"
description = "   "
enabled = false
dtstart = "2026-01-01T09:00:00"
rrule = "FREQ=DAILY"
"#,
        )
        .unwrap();
        let id = "build-run-0123456789";
        let at = Utc::now() - TimeDelta::minutes(90);
        let mut saved = run(id, "build", at, RunStatus::Success);
        saved.summary = Some("Checked the dependencies\nSecond line is not shown".into());
        Store::open(&paths.database)
            .unwrap()
            .save(&saved, "Finished")
            .unwrap();

        let mut picker = Picker::load(&paths, &Value::Null);
        let task = picker
            .entries
            .iter()
            .find(|row| row.key == "task:build")
            .unwrap();
        assert_eq!(task.detail, cli::repo_label(std::path::Path::new("/tmp")));
        picker.filter.key(&Key {
            text: Some(id.into()),
            ..Key::named("paste")
        });
        let mut matching = picker.visible();
        let saved = matching.next().unwrap();
        assert!(saved.detail.starts_with("Success · ") && saved.detail.contains(" ago · "));
        assert!(
            saved
                .detail
                .ends_with(" · Checked the dependencies · …23456789")
        );
        assert!(matching.next().is_none());
    }

    #[test]
    fn run_details_prefer_start_time_and_clip_the_first_summary_line() {
        let now = "2026-01-01T09:00:00Z".parse().unwrap();
        let summary = "界".repeat(45);
        let mut run = json!({
            "created_at": "2026-01-01T08:30:00Z",
            "started_at": "2026-01-01T08:55:00Z",
            "summary": format!("{summary}\nMore"),
        });
        assert_eq!(
            run_detail(&run, "working", "test", now),
            format!("Working · 5m ago · {}… · test", "界".repeat(44))
        );
        run["started_at"] = Value::Null;
        run["summary"] = json!("  ");
        assert_eq!(
            run_detail(&run, "queued", "test", now),
            "Queued · 30m ago · test"
        );
    }

    #[tokio::test]
    async fn native_picker_edit_filters_and_reselects_the_matching_run() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);
        let picker = Picker::load(
            &paths,
            &json!({"runs":[
                {"id":"first", "task_id":"build", "status":"queued"},
                {"id":"second", "task_id":"𠮷野", "status":"queued"}
            ]}),
        );
        assert_eq!(picker.filter.selected, "run:first");
        let mut app = Dashboard {
            picker: Some(picker),
            ..Default::default()
        };
        app.handle(
            &paths,
            Input::Event(Event::Edit(Edit {
                id: "layer.jump".into(),
                text: "𠮷野".into(),
                cursor: 3,
                ..Default::default()
            })),
        )
        .await
        .unwrap();

        let picker = app.picker.unwrap();
        assert_eq!(picker.filter.text(), "𠮷野");
        assert_eq!(picker.filter.caret(), 3);
        assert_eq!(picker.filter.selected, "run:second");
        assert_eq!(
            picker
                .visible()
                .map(|row| row.key.as_str())
                .collect::<Vec<_>>(),
            ["run:second"]
        );
    }
}
