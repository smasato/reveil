use super::{Dashboard, Event, Filters, Input, Paths, cli, field, items, selection};
use crate::{
    cli::tern::{run_tone, status_label},
    store::history::HistoryQuery,
};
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
            fields: Some(["id", "task_id", "status"].map(String::from).into()),
            limit: 100,
            ..Default::default()
        },
        |run| Ok(serde_json::to_value(run)?),
    )
}

impl Picker {
    pub(super) fn load(paths: &Paths, status: &Value) -> Self {
        let mut picker = Self::default();
        let mut warnings = Vec::new();
        match cli::task_config(paths) {
            Ok(config) => picker
                .entries
                .extend(config.tasks.into_values().map(|task| Entry {
                    key: format!("task:{}", task.id),
                    label: task.id,
                    detail: format!("{} · {}", cli::repo_label(&task.repo), task.description),
                    status: None,
                })),
            Err(error) => warnings.push(format!("Tasks unavailable: {error}")),
        }
        let history = recent(paths).unwrap_or_else(|error| {
            warnings.push(format!("History unavailable: {error}"));
            Value::Null
        });
        let mut ids = HashSet::new();
        for run in items(&status["runs"]).iter().chain(items(&history["runs"])) {
            let Some(id) = run["id"].as_str() else {
                continue;
            };
            if ids.insert(id) {
                let status = field(run, "status");
                picker.entries.push(Entry {
                    key: format!("run:{id}"),
                    label: field(run, "task_id"),
                    detail: format!("{} · {id}", status_label(&status)),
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
