use super::attention::waiting_for_merge;
use super::{
    EMPTY, Filters, items, lists, model_label, needs_action, relative, run_tone, status_label,
    time_cell, timestamp,
    upcoming::{Occurrence, Upcoming},
};
use crate::{cli, paths::Paths, store::Store};
use chrono::{DateTime, TimeDelta, Utc};
use eyre::Result;
use serde_json::Value;
use std::collections::HashMap;
use tern_sdk::{
    View,
    ui::{self, Column, StatItem, TableRow, TextCell, Tone},
};

#[derive(Default)]
pub(super) struct Overview {
    schedule: Upcoming,
    models: HashMap<String, String>,
    enabled: usize,
    total: usize,
    config_error: Option<String>,
    counts: HashMap<String, i64>,
    history_error: Option<String>,
}

fn recent(paths: &Paths, now: DateTime<Utc>) -> Result<HashMap<String, i64>> {
    if !paths.database.try_exists()? {
        return Ok(HashMap::new());
    }
    Store::open_readonly(&paths.database)?.outcome_counts(now - TimeDelta::days(1), now)
}

fn live(run: &Value) -> bool {
    run["awaiting_stop"] == true
        || matches!(
            run["status"].as_str(),
            Some("working" | "starting" | "queued")
        )
}

impl Overview {
    pub fn load(paths: &Paths, status: &Value, now: DateTime<Utc>) -> Self {
        // A broken task file must not hide runs that still need a reply.
        let mut data = Self::default();
        match cli::task_data(paths) {
            Ok((config, overrides)) => {
                data.enabled = config.tasks.values().filter(|t| t.enabled).count();
                data.total = config.tasks.len();
                data.schedule = Upcoming::new(&config, &overrides, now);
                for run in items(&status["runs"]).iter().filter(|r| live(r)) {
                    if let Some(task) = run["task_id"].as_str().and_then(|id| config.tasks.get(id))
                    {
                        data.models.insert(
                            task.id.clone(),
                            model_label(task.model.as_deref(), task.thinking.as_deref()),
                        );
                    }
                }
            }
            Err(e) => data.config_error = Some(format!("Schedule unavailable: {e:#}")),
        }
        match recent(paths, now) {
            Ok(counts) => data.counts = counts,
            Err(e) => data.history_error = Some(format!("History unavailable: {e:#}")),
        }
        data
    }

    pub fn upcoming(&self, f: &Filters) -> impl Iterator<Item = &Occurrence> {
        self.schedule.visible(f).take(3)
    }

    pub fn ids<'a>(&'a self, status: &'a Value, f: &'a Filters) -> impl Iterator<Item = &'a str> {
        let runs = lists::visible_runs(items(&status["runs"]), f);
        runs.clone()
            .filter(|r| needs_action(r))
            .chain(runs.clone().filter(|r| live(r)))
            .chain(runs.filter(|r| waiting_for_merge(r)))
            .filter_map(|r| r["id"].as_str())
            .chain(self.upcoming(f).map(|r| r.id.as_str()))
    }

    pub fn view(
        &self,
        mut page: ui::Col<()>,
        status: &Value,
        f: &Filters,
        now: DateTime<Utc>,
    ) -> View {
        let runs = items(&status["runs"]);
        let visible = lists::visible_runs(runs, f);
        let tracked = |r: &&Value| needs_action(r) || live(r) || waiting_for_merge(r);
        let total = runs.iter().filter(tracked).count() + self.schedule.rows.len().min(3);
        let matches = visible.clone().filter(tracked).count() + self.upcoming(f).count();
        let mut bar = f.bar("Search runs and upcoming tasks", matches, total);
        if self.config_error.is_none() {
            bar = bar.child(ui::text(format!(
                "Enabled {} / {}",
                self.enabled, self.total
            )));
        }
        page = page.child(bar);
        if !status.is_null() {
            let actions = visible.clone().filter(|r| needs_action(r));
            let empty = if runs.iter().any(needs_action) {
                "No matching runs"
            } else {
                "Nothing needs attention"
            };
            page = page
                .child(
                    ui::row()
                        .gap("sm")
                        .child(ui::text("Needs action"))
                        .child(ui::button("View all").key("all-attention").on_click(())),
                )
                .child(
                    lists::run_table(actions, empty, true, now)
                        .key("attention")
                        .selectable(true)
                        .selected(&f.selected),
                );
            let active = visible.clone().filter(|r| live(r)).map(|run| {
                let task = run["task_id"].as_str().unwrap_or(EMPTY);
                let state = run["status"].as_str().unwrap_or(EMPTY);
                let label = if run["awaiting_stop"] == true {
                    "Stopping".into()
                } else {
                    status_label(state)
                };
                let since = timestamp(&run["started_at"]).or_else(|| timestamp(&run["created_at"]));
                TableRow::new(run["id"].as_str().unwrap_or_default())
                    .cell("task", task)
                    .cell("state", TextCell::new(label).dot(run_tone(state)))
                    .cell(
                        "since",
                        since.map_or_else(|| EMPTY.into(), |at| relative(at, now)),
                    )
                    .cell("model", self.models.get(task).map_or(EMPTY, String::as_str))
            });
            page = page.child(ui::text("Running & queued")).child(
                ui::table()
                    .key("active")
                    .selectable(true)
                    .selected(&f.selected)
                    .col(Column::new("task", "Task").grow(1.).priority(4.))
                    .col(Column::new("state", "Status").priority(3.))
                    .col(Column::new("since", "Started / queued").priority(2.))
                    .col(Column::new("model", "Configured model").priority(1.))
                    .empty(if runs.iter().any(live) {
                        "No matching runs"
                    } else {
                        "No active runs"
                    })
                    .rows(active.collect::<Vec<_>>()),
            );
            let merging = visible.filter(|r| waiting_for_merge(r));
            if merging.clone().next().is_some() {
                page = page.child(ui::text("Waiting for merge")).child(
                    lists::run_table(merging, "No pending merges", true, now)
                        .key("merging")
                        .selectable(true)
                        .selected(&f.selected),
                );
            }
        } else {
            page = page.child(ui::text("Live runs unavailable while offline").tone(Tone::Muted));
        }
        if let Some(error) = &self.history_error {
            page = page.child(ui::text(error).tone(Tone::Error));
        } else {
            let count = |key: &str| self.counts.get(key).copied().unwrap_or_default();
            let failed = count("failed") + count("timed_out");
            page = page
                .child(ui::text("Created in the last 24 hours · current outcomes"))
                .child(ui::stats([
                    StatItem::new("Success", count("success").to_string()),
                    StatItem::new("No changes", count("no_changes").to_string()),
                    StatItem::new("Failed", failed.to_string())
                        .sub("Includes timeouts")
                        .tone(if failed > 0 {
                            Tone::Error
                        } else {
                            Tone::Neutral
                        }),
                    StatItem::new("Skipped", count("skipped").to_string()),
                    StatItem::new("Missed", count("missed").to_string()),
                ]));
        }
        for error in self.config_error.iter().chain(&self.schedule.errors) {
            page = page.child(ui::text(error).tone(Tone::Error));
        }
        if self.config_error.is_none() {
            page = page
                .child(
                    ui::row()
                        .gap("sm")
                        .child(ui::text("Upcoming"))
                        .child(ui::button("Schedule").key("all-schedule").on_click(())),
                )
                .child(
                    ui::table()
                        .key("upcoming")
                        .selectable(true)
                        .selected(&f.selected)
                        .col(Column::new("task", "Task").grow(1.).priority(3.))
                        .col(Column::new("at", "Scheduled").priority(2.))
                        .col(Column::new("model", "Model · effort").priority(1.))
                        .empty("No matching scheduled runs")
                        .rows(
                            self.upcoming(f)
                                .map(|r| {
                                    TableRow::new(&r.id)
                                        .cell("task", r.task.as_str())
                                        .cell("at", time_cell(r.at, now))
                                        .cell("model", r.model.as_str())
                                })
                                .collect::<Vec<_>>(),
                        ),
                );
        }
        View::new().main(page)
    }
}
