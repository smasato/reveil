//! A selection preview. Never fetch the run's event stream to draw a row.
use super::{
    Dashboard, Paths, Tab, View, button, cleanup, detail, field, items, operations, resources,
};
use crate::cli::tern::{
    attention::{Category, pull_request_links},
    calendar_time, checks, layout, local_time, model_label, relative, run_tone, status_label,
    timestamp,
};
use chrono::{DateTime, Utc};
use serde_json::Value;
use tern_sdk::ui::{self, Icon, Tone};

const SPLIT_COLS: u32 = 132;

#[derive(Default)]
pub(super) struct Inspector {
    pub(super) cols: u32,
    pub(super) share: Option<f64>,
    task: Option<(String, Result<Value, String>)>,
}

impl Inspector {
    pub(super) fn invalidate(&mut self) {
        self.task = None;
    }

    pub(super) fn snapshot(&self, id: &str) -> Option<&Value> {
        let (name, snapshot) = self.task.as_ref()?;
        if name == id {
            snapshot.as_ref().ok()
        } else {
            None
        }
    }

    pub(super) fn load_task(&mut self, paths: &Paths, id: String) -> eyre::Result<&Value> {
        let value = detail::task_snapshot(paths, &id).map_err(|error| format!("{error:#}"));
        let (_, snapshot) = self.task.insert((id, value));
        snapshot.as_ref().map_err(|error| eyre::eyre!("{error}"))
    }

    fn list_share(&self) -> f64 {
        self.share.unwrap_or(0.66)
    }
}

impl Dashboard {
    pub(super) fn split(&self, cols: u32) -> bool {
        cols >= SPLIT_COLS
            && self.browsing()
            && match self.tab {
                Tab::Overview | Tab::Tasks | Tab::History => true,
                Tab::Runs => !self.status.is_null(),
                Tab::Cleanup => self.cleanup.inspected().is_none(),
                Tab::Locks => !self.locks.is_null(),
                Tab::Insights => self.insight_task.is_some(),
                Tab::Schedule => self.upcoming.searchable() && self.upcoming.calendar().is_none(),
            }
    }

    pub(super) fn list_cols(&self, cols: u32) -> u32 {
        if self.split(cols) {
            (cols as f64 * self.inspector.list_share()) as u32
        } else {
            cols
        }
    }

    pub(super) fn prepare_inspector(&mut self, paths: &Paths, cols: u32) {
        self.inspector.cols = cols;
        if !self.split(cols) || self.selected().is_empty() {
            return;
        }
        let Some((task, _)) = self.task_row(self.selected()) else {
            return;
        };
        if self
            .inspector
            .task
            .as_ref()
            .is_some_and(|(loaded, _)| loaded == task)
        {
            return;
        }
        let task = task.to_owned();
        // The preview pane renders the stored error in place of the snapshot.
        let _ = self.inspector.load_task(paths, task);
    }

    pub(super) fn list_view(
        &self,
        page: ui::Col<()>,
        list: ui::Col<()>,
        cols: u32,
        now: DateTime<Utc>,
    ) -> View {
        let page = if self.split(cols) {
            let share = self.inspector.list_share();
            page.child(
                ui::split()
                    .key("browser")
                    .role("dashboard-body")
                    .grow(1.)
                    .shrink(1.)
                    .sizes(vec![share, 1. - share])
                    .min(vec![Some(ui::Extent::Ch(58.)), Some(ui::Extent::Ch(33.))])
                    .child(list.key("list"))
                    .child(self.preview_pane(now).key("inspector")),
            )
        } else {
            return layout::screen(page, list);
        };
        View::new().main(page)
    }

    fn preview_pane(&self, now: DateTime<Utc>) -> ui::Col<()> {
        let mut pane = ui::col().gap("md");
        let id = self.selected();
        if id.is_empty() {
            return pane.child(layout::empty(
                "No item selected",
                Icon::Search,
                "Adjust your search or filters to inspect an item.",
            ));
        }
        if self.tab == Tab::Cleanup {
            return self.cleanup.row(id).map_or(pane, |row| {
                cleanup::details(row, self.online(), self.refresh_error.is_none(), true, now)
            });
        }
        if self.tab == Tab::Overview
            && let Some(check) = self.overview.selected_check(&self.status, id)
        {
            let task = field(check, "task_id");
            let source = field(check, "source_run");
            let mut info = ui::kv()
                .item("Task", &task)
                .item(checks::REQUESTED_BECAUSE, field(check, "reason"))
                .item("Source run", &source);
            info = checks::wait_details(info, &check["wait"], self.online());
            pane = pane
                .child(title(
                    Icon::Clock,
                    &format!("Follow-up · {}", field(check, "key")),
                ))
                .child(
                    button("Open source run", "open-selected")
                        .keys(["enter"])
                        .variant("primary"),
                )
                .child(checks::links(
                    Some(&task),
                    &source,
                    &check["wait"],
                    Some(&source),
                ))
                .child(info);
            if let Some(at) = timestamp(&check["due_at"]) {
                pane = pane.child(when("Due", at, now));
            }
            if let Some(at) = timestamp(&check["expires_at"]) {
                pane = pane.child(when("Expires", at, now));
            }
            return pane;
        }
        let open = button("Open details", "open-selected")
            .variant("primary")
            .keys(["enter"])
            .icon(Icon::Expand);
        if let Some((task_id, occurrence)) = self.task_row(id)
            && let Some((name, snapshot)) = &self.inspector.task
            && name == task_id
        {
            let task = match snapshot {
                Ok(task) => task,
                Err(error) => {
                    return pane.child(
                        layout::empty("Task unavailable", Icon::Warn, error).tone(Tone::Error),
                    );
                }
            };
            let mut actions = layout::toolbar().child(open);
            let config = &task["task"];
            if self.mutation.is_none() {
                if self.online() {
                    let run = button("Run now", "run-selected").icon(Icon::Play);
                    actions = actions.child(if self.tab == Tab::Tasks {
                        run.keys(["r"])
                    } else {
                        run
                    });
                }
                if self.tab == Tab::Tasks {
                    let toggle = if config["enabled"] == true {
                        "Disable"
                    } else {
                        "Enable"
                    };
                    actions = actions
                        .child(
                            button("Model & effort", super::actions::EDIT_MODELS)
                                .icon(Icon::Sliders)
                                .keys(["m"]),
                        )
                        .child(button(toggle, toggle).keys(["e"]));
                }
            }
            let (label, tone) = if config["enabled"] == true {
                ("Enabled", Tone::Success)
            } else {
                ("Disabled", Tone::Neutral)
            };
            pane = pane
                .child(title(Icon::ListChecks, name).child(ui::badge(label).tone(tone)))
                .child(actions);
            if let Some(desc) = config["description"].as_str().filter(|s| !s.is_empty()) {
                pane = pane.child(ui::text(desc).lines(3u32));
            }
            pane = pane.children(operations::task_dispatch_notice(
                &self.status,
                name,
                config["repo"].as_str().unwrap_or_default(),
            ));
            if let Some(state) = resources::task_state(&self.status, name) {
                pane = pane.child(state);
            }
            if let Some(at) = occurrence {
                pane = pane.child(when("Selected occurrence", at, now));
            } else if let Some(at) = timestamp(&task["next_run"]["at"]) {
                pane = pane.child(when(layout::NEXT_RUN, at, now));
            }
            let mut info = ui::kv()
                .item(
                    "Model",
                    model_label(config["model"].as_str(), config["thinking"].as_str()),
                )
                .item("Repository", field(config, "repo"))
                .item("Branch", field(config, "base_branch"))
                .item("Timezone", field(config, "timezone"));
            if let Some(follow) = task["follow_ups"].as_array()
                && !follow.is_empty()
            {
                info = info.item("Follow-ups", follow.len().to_string());
            }
            pane = pane.child(info);
            for (key, label) in [("hold", "Hold"), ("memory", "Memory")] {
                if let Some(source) = task[key]["source_run"].as_str() {
                    pane = pane.child(
                        ui::row().key(key).child(
                            ui::button(format!("{label} · {source}"))
                                .key(format!("jump-run-{source}"))
                                .icon(Icon::History)
                                .on_click(()),
                        ),
                    );
                }
            }
            return pane;
        }
        let run_id = if self.tab == Tab::Locks {
            let Some(lock) = self.locks().iter().find(|lock| lock["name"] == id) else {
                return pane;
            };
            pane = pane.child(title(Icon::Lock, id));
            if let Some(at) = timestamp(&lock["acquired_at"]) {
                pane = pane.child(when("Acquired", at, now));
            }
            lock["run_id"].as_str().unwrap_or_default()
        } else {
            id
        };
        let runs = if self.tab == Tab::Locks {
            items(&self.status["runs"])
        } else {
            self.runs()
        };
        let Some(run) = runs.iter().find(|r| r["id"] == run_id) else {
            return pane.child(ui::text(run_id)).child(open);
        };
        let status = run["status"].as_str().unwrap_or_default();
        let mut actions = layout::toolbar().child(open);
        if let Some(task) = run["task_id"].as_str() {
            actions = actions.child(
                ui::button("Open task")
                    .icon(Icon::ListChecks)
                    .key(format!("jump-task-{task}"))
                    .on_click(()),
            );
        }
        pane = pane
            .child(
                title(Icon::Activity, &field(run, "task_id"))
                    .child(ui::badge(status_label(status)).tone(run_tone(status)))
                    .children(resources::preflight_badge(run["preflight"].as_str())),
            )
            .child(actions)
            .child(ui::text(run_id).tone(Tone::Muted));
        let category = Category::of(run);
        if let Some(category) = category {
            pane = pane
                .child(ui::badge(category.label()).tone(category.tone()))
                .child(ui::text(category.hint()));
        }
        let pr_check = &run["pr_check"];
        if let Some(reason) = operations::text(&pr_check["reason"]) {
            pane = pane.child(ui::text(reason).tone(Tone::Muted));
        }
        for (key, label) in [
            ("checked_at", "Last PR check"),
            ("last_success_at", "Last successful PR check"),
        ] {
            if let Some(at) = timestamp(&pr_check[key]) {
                pane = pane.child(when(label, at, now));
            }
        }
        let mut constraints = resources::run_constraints(&self.status, run)
            .iter()
            .filter(|constraint| {
                !matches!(constraint, resources::Constraint::Run(c) if Some(*c) == category)
            })
            .peekable();
        if constraints.peek().is_some() {
            pane =
                pane.child(layout::toolbar().children(constraints.map(|c| ui::badge(c.label()))));
        }
        for reason in items(&run["waiting"])
            .iter()
            .filter_map(|wait| wait["reason"].as_str().filter(|s| !s.is_empty()))
        {
            pane = pane.child(ui::text(reason).tone(Tone::Muted));
        }
        let links = pull_request_links(run);
        if !links.is_empty() {
            pane = pane.child(
                layout::toolbar()
                    .child(ui::icon(Icon::Link))
                    .child(ui::text(links)),
            );
        }
        if let Some(summary) = run["summary"].as_str().filter(|s| !s.is_empty()) {
            pane = pane.child(ui::text(summary).lines(8u32));
        }
        for (key, label) in [
            ("created_at", "Queued"),
            ("started_at", "Started"),
            ("finished_at", "Finished"),
        ] {
            if let Some(at) = timestamp(&run[key]) {
                pane = pane.child(when(label, at, now));
            }
        }
        pane
    }
}

fn title(icon: Icon, label: &str) -> ui::Row<()> {
    layout::toolbar()
        .child(ui::icon(icon))
        .child(ui::text(ui::Span::new(label).style("bold")))
}

fn when(label: &str, at: DateTime<Utc>, now: DateTime<Utc>) -> ui::TextNode<()> {
    ui::text(format!(
        "{label} · {} · {}",
        calendar_time(at, now),
        relative(at, now)
    ))
    .title(local_time(at))
}
