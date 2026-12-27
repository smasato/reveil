//! Commands shared by the keyboard, visible controls and Quick open. Eligibility
//! is checked again on dispatch; picking a command never confirms a mutation.
use super::actions::timing::{CHANGE_MODE, EDIT_INTERVAL, EDIT_SCHEDULE, Mode};
use super::{
    Action, Dashboard, Dialog, Paths, TABS, Tab, Tone, actions, detail, items, operations,
    run_detail,
};
use eyre::Result;
use serde_json::Value;
use tern_sdk::Key;

impl Dashboard {
    pub(super) fn active_task(&self) -> Option<(&str, bool)> {
        if let Some(detail) = &self.task {
            let task = &detail.value["task"];
            return Some((task["id"].as_str()?, task["enabled"] == true));
        }
        if self.tab != Tab::Tasks || !self.browsing() {
            return None;
        }
        let id = self.selected();
        self.tasks
            .rows
            .iter()
            .find(|row| row.id == id)
            .map(|row| (id, row.enabled))
    }

    fn command_run(&self) -> Option<&Value> {
        if let Some(shown) = &self.run {
            return Some(&shown["run"]);
        }
        if !self.browsing() || self.reports_open() {
            return None;
        }
        let id = self.run_row(self.selected())?;
        let runs = if self.tab == Tab::Locks {
            items(&self.status["runs"])
        } else {
            self.runs()
        };
        runs.iter().find(|run| run["id"] == id)
    }

    pub(super) fn shortcut(&self, key: &Key) -> Option<&'static str> {
        if key.is("shift+n") || key.typed() == Some("N") {
            return self.can_step_action().then_some("previous-action");
        }
        if key.is("n") {
            return self.can_step_action().then_some("next-action");
        }
        if let Some(shown) = &self.run {
            if key.is("o") {
                return Some("open-tab");
            }
            return if matches!(key.name.as_str(), "r" | "x" | "u") && key.is(&key.name) {
                actions::run_shortcut_key(&shown["run"], &key.name, self.online())
            } else {
                None
            };
        }
        if self.task.is_none() && self.tab != Tab::Tasks {
            return None;
        }
        if key.is("m") {
            Some(actions::EDIT_MODELS)
        } else if key.is("r") {
            Some("Run-now")
        } else if key.is("e") {
            Some(if self.active_task()?.1 {
                "Disable"
            } else {
                "Enable"
            })
        } else {
            None
        }
    }

    pub(super) fn palette_commands(&self) -> Vec<(&'static str, &'static str)> {
        let mut choices = Vec::new();
        let ready = self.mutation.is_none() && self.conflict.is_none();
        let online = self.online();
        if let Some((_, enabled)) = self.active_task() {
            if ready {
                if online {
                    choices.push(("Run-now", "Run now"));
                }
                choices.push((actions::EDIT_MODELS, "Model & effort"));
                let polls = self
                    .task
                    .as_ref()
                    .is_some_and(|task| Mode::of(&task.value["task"]) != Mode::Scheduled);
                choices.push(match (enabled, polls) {
                    (true, true) => ("Disable", "Disable task"),
                    (false, true) => ("Enable", "Enable task"),
                    (true, false) => ("Disable", "Disable schedule"),
                    (false, false) => ("Enable", "Enable schedule"),
                });
                if let Some(task) = &self.task {
                    let config = &task.value["task"];
                    choices.extend(Mode::of(config).commands());
                    if online && detail::detector(config).is_some() {
                        choices.push((detail::CHECK_NOW, "Check now"));
                    }
                }
                if let Some(task) = &self.task
                    && online
                {
                    choices.extend(actions::schedule_commands(
                        &task.value["task"],
                        self.rescheduled(),
                    ));
                    if task.value["memory"]["revision"].is_number() {
                        choices.push((detail::CLEAR_MEMORY, "Clear memory"));
                    }
                }
            }
            if self.task.is_some() {
                choices.push(("task-history", "View full history"));
            }
        }
        if let Some(run) = self.command_run() {
            if self.run.is_some() && ready && run_detail::has_tab(run) {
                choices.push(("open-tab", "Open Tern tab"));
            }
            if run["task_id"].is_string() {
                choices.push(("open-task", "Open task"));
            }
            choices.push(("copy-run-id", "Copy run ID"));
            if ready && online {
                choices.extend(actions::run_commands(run));
            }
        }
        if self.queued_run.is_some() {
            choices.extend([
                ("open-queued", "Open queued run"),
                ("copy-queued", "Copy queued run ID"),
            ]);
        }
        if self.can_step_action() {
            choices.extend([
                ("next-action", "Next run needing action"),
                ("previous-action", "Previous run needing action"),
            ]);
        }
        if self.searchable() && !self.selected().is_empty() {
            choices.push(("open-selected", "Open details"));
        }
        if self.browsing() && self.has_active_filters() {
            choices.push(("reset-filters", "Reset filters"));
        }
        if self.can_save_view() {
            choices.push(("saved-views", "Saved views"));
        }
        if self.configurable() {
            choices.push(("display", "Display options"));
        }
        if ready && online && self.browsing() && matches!(self.tab, Tab::Overview | Tab::Runs) {
            choices.push((operations::TEST_NOTIFICATION, "Send test notification"));
        }
        choices.extend([
            ("refresh", "Refresh"),
            (
                "pause",
                if self.paused_at.is_some() {
                    "Resume auto-refresh"
                } else {
                    "Pause auto-refresh"
                },
            ),
            ("help", "Keyboard shortcuts"),
        ]);
        choices.extend(TABS.map(|(_, name)| (name, name)));
        choices
    }

    pub(super) fn palette_action(&mut self, paths: &Paths, key: &str) -> Result<()> {
        if let Some((tab, _)) = TABS.iter().find(|(_, name)| *name == key) {
            self.navigate(paths, *tab);
        } else if key == "task-history" {
            self.follow_link(paths, key);
        } else {
            self.dispatch_command(paths, key)?;
        }
        Ok(())
    }

    pub(super) fn run_selected(&mut self, paths: &Paths, row: Option<&str>) {
        if !self.online() {
            self.notice = Some((Tone::Warning, actions::OFFLINE.into()));
        } else if let Some((id, _)) = self.task_row(row.unwrap_or_else(|| self.selected())) {
            self.begin_action(paths, Action::manual_run(id.to_owned()));
        }
    }

    fn toggle_schedule(&mut self, paths: &Paths, key: &str) -> Result<()> {
        let Some((id, enabled)) = self.active_task() else {
            return Ok(());
        };
        if (key == "Disable") != enabled {
            return Ok(());
        }
        let online = self.online();
        let value = if let Some(task) = &self.task {
            &task.value
        } else {
            let id = id.to_owned();
            self.inspector.load_task(paths, id)?
        };
        if let Some(action) = Action::from_event(key, Some(&value["task"]), None, false, online) {
            self.begin_action(paths, action);
        } else {
            self.notice = Some((
                Tone::Warning,
                "Schedule changed. Refresh and review the task again.".into(),
            ));
        }
        Ok(())
    }

    pub(super) fn dispatch_command(&mut self, paths: &Paths, key: &str) -> Result<bool> {
        match key {
            "" => return Ok(false),
            "help" => self.dialog = Some(Dialog::Help),
            "saved-views" if self.can_save_view() => {
                self.dialog = Some(Dialog::Views(Default::default()))
            }
            "display" if self.configurable() => self.open_display(),
            "pause" => {
                if self.paused_at.take().is_none() {
                    self.paused_at = Some(chrono::Utc::now());
                    self.reads.cancel_automatic();
                } else {
                    self.tick(paths);
                }
            }
            "refresh" => {
                if self.reports_open() && !self.reports.analytics() {
                    self.reports.refresh(paths);
                }
                if self.browsing() {
                    self.loaded_filter = None;
                }
                self.reload(paths);
            }
            "reset-filters" if self.browsing() => {
                self.reads.cancel_target();
                self.clear_list_filters(paths);
            }
            "open-selected" => self.open_row(paths, None),
            "run-selected" => self.run_selected(paths, None),
            "open-task" => {
                if let Some(task) = self.command_run().and_then(|run| run["task_id"].as_str()) {
                    self.request_open(
                        paths,
                        super::refresh::Open::Task(task.to_owned(), None),
                        None,
                    );
                }
            }
            "open-tab" => self.open_tab(paths),
            "open-queued" => {
                if let Some(id) = &self.queued_run {
                    self.request_open(paths, super::refresh::Open::Run(id.clone()), None);
                }
            }
            "dismiss-queued" => self.queued_run = None,
            "copy-queued" | "copy-run-id" => {
                let id = if key == "copy-queued" {
                    self.queued_run.as_deref()
                } else {
                    self.command_run().and_then(|run| run["id"].as_str())
                };
                if let Some(id) = id {
                    self.clipboard = Some(id.to_owned());
                    self.notice = Some((Tone::Success, "Copied run ID".into()));
                }
            }
            "next-action" | "previous-action" => self.step_action(paths, key == "previous-action"),
            operations::TEST_NOTIFICATION
                if self.browsing() && matches!(self.tab, Tab::Overview | Tab::Runs) =>
            {
                if self.online() {
                    self.begin_action(paths, Action::test_notification());
                }
            }
            "Run-now" => {
                if self.online()
                    && let Some((id, _)) = self.active_task()
                {
                    self.begin_action(paths, Action::manual_run(id.to_owned()));
                }
            }
            actions::EDIT_MODELS => self.begin_model_edit(paths),
            detail::CHECK_NOW => self.check_now(paths),
            CHANGE_MODE | EDIT_INTERVAL | EDIT_SCHEDULE => {
                if let Some(task) = &self.task {
                    let task = &task.value["task"];
                    if Mode::of(task).commands().any(|(command, _)| command == key) {
                        self.begin_action(paths, Action::edit_timing(task, key)?);
                    }
                }
            }
            "Enable" | "Disable" => self.toggle_schedule(paths, key)?,
            detail::CLEAR_MEMORY => {
                if let Some(task) = &self.task
                    && let Some(action) = Action::clear_memory(&task.value, self.online())
                {
                    self.begin_action(paths, action);
                }
            }
            _ => {
                let run = match key {
                    "Resume" | "Cancel-run" | "Interrupt" | "Unblock-task" => self.command_run(),
                    _ => None,
                };
                let task = self.task.as_ref().map(|detail| &detail.value["task"]);
                let Some(action) =
                    Action::from_event(key, task, run, self.rescheduled(), self.online())
                else {
                    return Ok(false);
                };
                self.begin_action(paths, action);
            }
        }
        if self.dialog.is_some() {
            self.reads.cancel();
            self.searching = false;
            self.more_menu_open = false;
        }
        Ok(true)
    }
}
