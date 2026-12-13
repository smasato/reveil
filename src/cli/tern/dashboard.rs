use super::{
    EMPTY, Filters,
    actions::{self, Action},
    detail, field,
    insights::Insights,
    items, lists, needs_action,
    overview::Overview,
    resources, run_detail,
    tasks::Tasks,
    upcoming::{Effect, Upcoming},
};
use crate::{cli, ipc, model::Command, paths::Paths};
use chrono::{DateTime, Local, Utc};
use eyre::{Result, eyre};
use serde_json::Value;
use std::time::{Duration, Instant};
use tern_sdk::{
    Event, Font, Input, Options, Session, SurfaceOptions, View,
    ui::{self, Tone},
};

const REFRESH: Duration = Duration::from_secs(5);
const SEARCH: &str = "main.filters.search";

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Tab {
    #[default]
    Overview,
    Tasks,
    Schedule,
    Runs,
    History,
    Locks,
    Insights,
}

const TABS: [(Tab, &str); 7] = [
    (Tab::Overview, "Overview"),
    (Tab::Tasks, "Tasks"),
    (Tab::Schedule, "Schedule"),
    (Tab::Runs, "Runs"),
    (Tab::History, "History"),
    (Tab::Locks, "Locks"),
    (Tab::Insights, "Insights"),
];

struct TaskDetail {
    value: Value,
    next_run: detail::NextRun,
    occurrence: Option<DateTime<Utc>>,
    selected: String,
}

#[derive(Default)]
struct Dashboard {
    tab: Tab,
    filters: [Filters; TABS.len()],
    searching: bool,
    overview: Overview,
    insights: Insights,
    insight_task: Option<String>,
    insight_filter: Filters,
    tasks: Tasks,
    upcoming: Upcoming,
    status: Value,
    status_error: Option<String>,
    updated: Option<DateTime<Local>>,
    history: Value,
    history_filter: Option<(Option<String>, usize)>,
    locks: Value,
    task: Option<TaskDetail>,
    run: Option<Value>,
    pending: Option<Action>,
    notice: Option<(Tone, String)>,
    error: Option<String>,
}

// Selection follows the row ID, never its position in a refreshed/sorted table.
fn selection<'a>(mut ids: impl Iterator<Item = &'a str>, current: &str, step: isize) -> &'a str {
    let Some(first) = ids.next() else { return "" };
    let mut previous = first;
    let mut id = first;
    loop {
        if id == current {
            return match step {
                -1 => previous,
                1 => ids.next().unwrap_or(id),
                _ => id,
            };
        }
        previous = id;
        let Some(next) = ids.next() else { return first };
        id = next;
    }
}

impl Dashboard {
    fn browsing(&self) -> bool {
        self.task.is_none() && self.run.is_none()
    }

    fn filter(&self) -> &Filters {
        if self.insight_task.is_some() {
            &self.insight_filter
        } else {
            &self.filters[self.tab as usize]
        }
    }

    fn filter_mut(&mut self) -> &mut Filters {
        if self.insight_task.is_some() {
            &mut self.insight_filter
        } else {
            &mut self.filters[self.tab as usize]
        }
    }

    fn selected(&self) -> &str {
        self.task
            .as_ref()
            .map_or(&self.filter().selected, |task| &task.selected)
    }

    fn runs(&self) -> &[Value] {
        if let Some(task) = &self.task {
            items(&task.value["history"])
        } else if matches!(self.tab, Tab::Runs | Tab::Overview) {
            items(&self.status["runs"])
        } else {
            items(&self.history)
        }
    }

    fn locks(&self) -> &[Value] {
        items(&self.locks["locks"])
    }

    fn move_by(&mut self, step: isize) {
        if self.run.is_some() {
            return;
        }
        let f = self.filter();
        fn ids(r: &Value) -> Option<&str> {
            r["id"].as_str()
        }
        let id = if self.task.is_some() {
            selection(self.runs().iter().filter_map(ids), self.selected(), step)
        } else {
            match self.tab {
                Tab::Overview => selection(self.overview.ids(&self.status, f), &f.selected, step),
                Tab::Insights if self.insight_task.is_none() => {
                    selection(self.insights.visible(f), &f.selected, step)
                }
                Tab::Tasks => selection(
                    self.tasks.visible(f).into_iter().map(|r| r.id.as_str()),
                    &f.selected,
                    step,
                ),
                Tab::Schedule => selection(
                    self.upcoming.visible(f).map(|r| r.id.as_str()),
                    &f.selected,
                    step,
                ),
                Tab::Runs | Tab::History | Tab::Insights => selection(
                    lists::visible_runs(self.runs(), f).filter_map(ids),
                    &f.selected,
                    step,
                ),
                Tab::Locks => selection(
                    lists::visible_locks(self.locks(), f).filter_map(|l| l["name"].as_str()),
                    &f.selected,
                    step,
                ),
            }
        };
        if id != self.selected() {
            let id = id.to_owned();
            if let Some(task) = &mut self.task {
                task.selected = id;
            } else {
                self.filter_mut().selected = id;
            }
        }
    }

    fn history_scope(&self) -> (Option<&str>, usize) {
        if let Some(task) = self.insight_task.as_deref() {
            return (Some(task), 20);
        }
        self.history_filter
            .as_ref()
            .map_or((None, 20), |(task, limit)| (task.as_deref(), *limit))
    }

    async fn refresh(&mut self, paths: &Paths) -> Result<()> {
        if let Some(run) = &self.run {
            self.run = Some(cli::load_run(&field(&run["run"], "id"), paths).await?);
        } else if let Some(task) = &mut self.task {
            task.value = detail::load(paths, &field(&task.value["task"], "id")).await?;
        } else {
            match self.tab {
                Tab::Overview => self.overview = Overview::load(paths, &self.status, Utc::now()),
                Tab::Insights if self.insight_task.is_none() => {
                    self.insights.refresh(paths, Utc::now())?
                }
                Tab::Tasks | Tab::Schedule => {
                    let (config, overrides) = cli::task_data(paths)?;
                    if self.tab == Tab::Schedule {
                        self.upcoming.reload(paths, &config, &overrides, Utc::now());
                    } else {
                        self.tasks
                            .load(cli::task_rows(config.tasks, &overrides), paths)?;
                        if !self.tasks.rows.iter().any(|r| r.repo == self.filter().repo) {
                            self.filter_mut().repo.clear();
                        }
                    }
                }
                Tab::Runs => (), // The common header already loaded the tracked runs.
                Tab::History | Tab::Insights => {
                    let (task, limit) = self.history_scope();
                    self.history = cli::load_history(paths, task, limit).await?;
                }
                Tab::Locks => {
                    self.locks = Value::Null;
                    if !self.status.is_null() {
                        self.locks = ipc::call(paths, Command::LockList).await?;
                    }
                }
            }
        }
        Ok(())
    }

    async fn reload(&mut self, paths: &Paths) {
        // Never trust a cached online state when the status request fails.
        let status = ipc::call_opt(paths, Command::Status).await;
        self.status_error = status
            .as_ref()
            .err()
            .map(|e| format!("Daemon unavailable: {e:#}"));
        self.status = status.ok().flatten().unwrap_or_default();
        self.error = self
            .refresh(paths)
            .await
            .err()
            .map(|e| format!("Refresh failed: {e:#}"));
        if !self.searchable() {
            self.searching = false;
        }
        if self.error.is_none() {
            self.updated = Some(Local::now());
            if self.searchable() || self.task.is_some() {
                self.move_by(0);
            }
        }
    }

    async fn open_row(&mut self, paths: &Paths, clicked: Option<&str>) -> Result<()> {
        let id = clicked.unwrap_or_else(|| self.selected());
        if self.run.is_some() || id.is_empty() {
            return Ok(());
        }
        let f = self.filter();
        let task_row = if self.browsing() {
            match self.tab {
                Tab::Tasks => self
                    .tasks
                    .visible(f)
                    .iter()
                    .any(|r| r.id == id)
                    .then_some((id, None)),
                Tab::Insights if self.insight_task.is_none() => {
                    if self.insights.visible(f).any(|task| task == id) {
                        let task = id.to_owned();
                        let history = cli::load_history(paths, Some(&task), 20).await?;
                        self.filter_mut().selected = task.clone();
                        self.insight_task = Some(task);
                        self.insight_filter = Filters::default();
                        self.history = history;
                        self.searching = false;
                        self.notice = None;
                        self.error = None;
                        self.move_by(0);
                    }
                    return Ok(());
                }
                Tab::Schedule => self
                    .upcoming
                    .visible(f)
                    .find(|r| r.id == id)
                    .map(|r| (r.task.as_str(), Some(r.at))),
                Tab::Overview => self
                    .overview
                    .upcoming(f)
                    .find(|r| r.id == id)
                    .map(|r| (r.task.as_str(), Some(r.at))),
                _ => None,
            }
        } else {
            None
        };
        if let Some((task_id, occurrence)) = task_row {
            let value = detail::load(paths, task_id).await?;
            self.task = Some(TaskDetail {
                value,
                next_run: detail::NextRun::default(),
                occurrence,
                selected: String::new(),
            });
            self.move_by(0);
        } else {
            let run_id = if self.browsing() && self.tab == Tab::Locks {
                lists::visible_locks(self.locks(), f)
                    .find(|lock| lock["name"] == id)
                    .and_then(|lock| lock["run_id"].as_str())
            } else if self.task.is_some() {
                self.runs().iter().any(|r| r["id"] == id).then_some(id)
            } else if self.tab == Tab::Overview {
                self.overview.ids(&self.status, f).find(|row| *row == id)
            } else if matches!(self.tab, Tab::Runs | Tab::History | Tab::Insights) {
                lists::visible_runs(self.runs(), f)
                    .any(|r| r["id"] == id)
                    .then_some(id)
            } else {
                None
            };
            let Some(run_id) = run_id else { return Ok(()) };
            self.run = Some(cli::load_run(run_id, paths).await?);
        }
        if let Some(clicked) = clicked {
            if self.run.is_some()
                && let Some(task) = &mut self.task
            {
                clicked.clone_into(&mut task.selected);
            } else {
                clicked.clone_into(&mut self.filter_mut().selected);
            }
        }
        self.searching = false;
        self.notice = None;
        self.error = None;
        Ok(())
    }

    fn header(&self) -> ui::Col<()> {
        let status = &self.status;
        let mut header = ui::row().key("header").gap("sm").wrap(true);
        if status.is_null() {
            let state = if self.status_error.is_some() {
                "Daemon unavailable"
            } else {
                "Daemon offline"
            };
            header = header.child(ui::badge(state).tone(Tone::Warning)).child(
                ui::text(format!(
                    "Slots {EMPTY}   Working {EMPTY}   Queued {EMPTY}   Needs action {EMPTY}"
                ))
                .tone(Tone::Muted),
            );
        } else {
            let mut working = 0;
            let mut queued = 0;
            let mut action = 0;
            for run in items(&status["runs"]) {
                working += usize::from(run["status"] == "working");
                queued += usize::from(run["status"] == "queued");
                action += usize::from(needs_action(run));
            }
            header = header
                .child(ui::badge("Daemon online").tone(Tone::Success))
                .child(ui::text(format!(
                    "Slots {} / {}",
                    status["occupied_slots"], status["max_concurrent"]
                )))
                .child(ui::text(format!("Working {working}")))
                .child(ui::text(format!("Queued {queued}")))
                .child(
                    ui::badge(format!("Needs action {action}")).tone(if action > 0 {
                        Tone::Warning
                    } else {
                        Tone::Neutral
                    }),
                );
        }
        let at = self
            .updated
            .map_or_else(|| EMPTY.to_owned(), |t| t.format("%H:%M:%S").to_string());
        let mut page =
            ui::col().child(header.child(ui::text(format!("Updated {at}")).tone(Tone::Muted)));
        if let Some(message) = &self.status_error {
            page = page.child(ui::text(message).tone(Tone::Error));
        } else if (!self.browsing() || self.tab != Tab::Runs)
            && (!status["dispatch_suspended"].is_null()
                || !status["config_error"].is_null()
                || status["backend_uncertain"] == true
                || !status["usage"]["error"].is_null())
        {
            page = page.child(ui::text("Check scheduler health in Runs").tone(Tone::Warning));
        }
        page
    }

    fn rescheduled(&self) -> bool {
        self.task
            .as_ref()
            .is_some_and(|task| task.value["next_run"]["rescheduled"] == true)
    }

    fn view(&self, cols: u32) -> View {
        let mut dock = ui::col();
        let online = !self.status.is_null();
        let page = self.header();
        let f = self.filter();
        let now = Utc::now();
        let view = if let Some(value) = &self.run {
            dock = dock.child(actions::run_buttons(&value["run"], online));
            run_detail::page(page, value)
        } else if let Some(task) = &self.task {
            dock = dock.child(actions::task_buttons(
                &task.value["task"],
                self.rescheduled(),
                online,
            ));
            detail::page(
                page,
                &task.value,
                Some(&task.selected),
                task.occurrence,
                &task.next_run,
                online,
            )
        } else {
            match self.tab {
                Tab::Overview => self.overview.view(page, &self.status, f, now),
                Tab::Insights if self.insight_task.is_none() => self.insights.view(page, f, now),
                Tab::Tasks => self.tasks.view(page, f, now, cols),
                Tab::Schedule => self.upcoming.view(page, f, now),
                Tab::Runs if online => lists::runs(
                    resources::panel(page, &self.status),
                    &self.status,
                    Some(f),
                    now,
                ),
                Tab::History | Tab::Insights => {
                    let (task, limit) = self.history_scope();
                    lists::history(page, self.runs(), f, task, limit, now)
                }
                Tab::Locks if !self.locks.is_null() => lists::locks(page, self.locks(), f, now),
                _ => View::new().main(page.child(ui::text(
                    "Live data unavailable. Refresh after the daemon is online.",
                ))),
            }
        };
        if let Some(action) = &self.pending {
            let danger = action.dangerous();
            return view.dock(
                ui::card()
                    .child(ui::text(
                        action.prompt(self.task.as_ref().map(|task| &task.value)),
                    ))
                    .tone(if danger { Tone::Warning } else { Tone::Neutral })
                    .child(
                        ui::row()
                            .child(button("Cancel", "cancel").keys(["esc"]))
                            .child(button("Confirm", "confirm").variant(if danger {
                                "danger"
                            } else {
                                "primary"
                            })),
                    ),
            );
        }
        if let Some((tone, message)) = &self.notice {
            dock = dock.child(feedback(tone, message));
        }
        if let Some(error) = &self.error {
            dock = dock.child(feedback(&Tone::Error, error));
        }
        let mut nav = ui::row().gap("sm").wrap(true).key("nav");
        if self.browsing() && self.insight_task.is_none() {
            let mut tabs = ui::tabs().key("tabs");
            for (tab, label) in TABS {
                tabs = tabs.tab(label, label);
                if self.tab == tab {
                    tabs = tabs.active(label);
                }
            }
            nav = nav.child(tabs);
        } else {
            nav = nav.child(button("Back", "back").keys(["esc"]));
            if !online && !self.browsing() && self.notice.is_none() {
                dock = dock.child(ui::text("Run controls require the daemon.").tone(Tone::Muted));
            }
        }
        nav = nav
            .child(button("Refresh", "refresh"))
            .child(button("Quit", "quit"));
        let hint = if self.searching {
            "Enter / Esc Finish search   Ctrl+U Clear"
        } else if let Some(shown) = &self.run {
            if run_detail::has_tab(&shown["run"]) {
                "o Open tab   Esc Back   q Quit"
            } else {
                "Esc Back   q Quit"
            }
        } else if self.task.is_some() {
            if online {
                "↑↓ Select   Enter Details   r Run now   e Enable / Disable   Esc Back   q Quit"
            } else {
                "↑↓ Select   Enter Details   e Enable / Disable   Esc Back   q Quit"
            }
        } else if self.insight_task.is_some() {
            "/ Search   ↑↓ Select   Enter Details   Esc Insights   q Quit"
        } else if self.tab == Tab::Insights {
            "/ Search   ↑↓ Select   Enter Recent runs   Tab / Shift+Tab Switch   q Quit"
        } else if self.tab == Tab::Schedule {
            Upcoming::KEYS
        } else if self.searchable() {
            "/ Search   ↑↓ Select   Enter Details   Tab / Shift+Tab Switch   q Quit"
        } else {
            "Tab / Shift+Tab Switch   q Quit"
        };
        view.dock(dock.child(nav).child(ui::text(hint).tone(Tone::Muted)))
    }

    fn searchable(&self) -> bool {
        self.browsing()
            && match self.tab {
                Tab::Runs => !self.status.is_null(),
                Tab::Locks => !self.locks.is_null(),
                _ => true,
            }
    }

    async fn handle(&mut self, paths: &Paths, input: Input<()>) -> Result<bool> {
        if matches!(&input, Input::Key(k) if k.is("ctrl+c")) {
            return Ok(false);
        }
        let control = match &input {
            Input::Event(Event::Action(a)) | Input::Msg(_, Event::Action(a))
                if a.act == "click" =>
            {
                a.id.rsplit('.').next().unwrap_or_default()
            }
            Input::Key(k) if k.is("o") && self.run.is_some() => "open-tab",
            Input::Key(k) if k.is("r") => "Run-now",
            Input::Key(k) if k.is("e") => {
                if self
                    .task
                    .as_ref()
                    .is_some_and(|t| t.value["task"]["enabled"] == true)
                {
                    "Disable"
                } else {
                    "Enable"
                }
            }
            _ => "",
        };
        if self.pending.is_some() {
            if control == "confirm" {
                let action = self.pending.take().unwrap();
                self.notice = Some(
                    action
                        .execute(paths)
                        .await
                        .unwrap_or_else(|e| (Tone::Error, format!("Action failed: {e:#}"))),
                );
                self.reload(paths).await;
            } else if control == "cancel" || matches!(&input, Input::Key(k) if k.is("escape")) {
                self.pending = None;
            }
            return Ok(true);
        }
        if self.run.is_none()
            && let Some(task) = &mut self.task
            && let Input::Event(event) | Input::Msg(_, event) = &input
        {
            match task
                .next_run
                .event(event, &task.value, !self.status.is_null(), Utc::now())
            {
                detail::Step::Ignored => (),
                detail::Step::Edited => return Ok(true),
                detail::Step::Confirm(action) => {
                    self.pending = Some(action);
                    self.notice = None;
                    return Ok(true);
                }
            }
        }
        if self.tab == Tab::Schedule && self.browsing() {
            let effect = match &input {
                Input::Event(e) | Input::Msg(_, e) => self.upcoming.event(e),
                Input::Key(k) if !self.searching => self.upcoming.key(k),
                _ => Effect::None,
            };
            match effect {
                Effect::None => (),
                Effect::Redraw => {
                    self.searching = false;
                    self.move_by(0);
                    return Ok(true);
                }
                Effect::Reload => {
                    self.searching = false;
                    self.reload(paths).await;
                    return Ok(true);
                }
            }
        }
        let mut tab = None;
        let mut back = control == "back";
        let mut changed = false;
        match &input {
            Input::Key(k) if self.searching => {
                if matches!(k.name.as_str(), "escape" | "enter" | "down") {
                    self.searching = false;
                } else {
                    self.filter_mut().key(k);
                    changed = true;
                }
            }
            Input::Key(k) if k.is("q") => return Ok(false),
            Input::Key(k) if k.is("escape") => back = true,
            Input::Key(k) if k.is("/") && self.searchable() => self.searching = true,
            Input::Key(k)
                if self.browsing()
                    && self.insight_task.is_none()
                    && (k.is("tab") || k.is("shift+tab")) =>
            {
                let step = if k.shift { TABS.len() - 1 } else { 1 };
                tab = Some(TABS[(self.tab as usize + step) % TABS.len()].0)
            }
            Input::Key(k) if k.is("down") || k.is("up") => {
                self.move_by(if k.is("down") { 1 } else { -1 })
            }
            Input::Key(k) if k.is("enter") && self.run.is_none() => {
                self.open_row(paths, None).await?
            }
            Input::Event(Event::Select(e)) if e.id.ends_with(".tabs") && self.browsing() => {
                tab = TABS
                    .iter()
                    .find(|(_, label)| *label == e.item)
                    .map(|(tab, _)| *tab)
            }
            Input::Event(Event::Select(e))
                if matches!(
                    e.id.rsplit('.').next(),
                    Some(
                        "tasks"
                            | "runs"
                            | "upcoming"
                            | "locks"
                            | "attention"
                            | "active"
                            | "merging"
                            | "insights"
                    )
                ) =>
            {
                self.open_row(paths, Some(&e.item)).await?
            }
            Input::Event(Event::Focus(e)) if e.id == SEARCH && self.searchable() => {
                self.searching = true
            }
            Input::Event(Event::Edit(e)) if e.id == SEARCH && self.searchable() => {
                self.filter_mut().edit(e);
                changed = true;
            }
            Input::Event(Event::Change(e)) if self.searchable() => {
                if let Some(value) = e.value.as_str() {
                    if self.tab == Tab::Insights && self.insight_task.is_none() {
                        self.insights
                            .change(e.id.rsplit('.').next().unwrap_or_default(), value);
                    } else if e.id.ends_with(".repo") {
                        self.filter_mut().repo = value.to_owned();
                    } else if e.id.ends_with(".status") {
                        self.filter_mut().status = value.to_owned();
                    }
                    changed = true;
                }
                self.searching = false;
            }
            Input::Event(Event::Action(e))
                if e.act == "sort" && self.browsing() && self.insight_task.is_none() =>
            {
                if let Some(value) = &e.value {
                    let (column, descending) = match self.tab {
                        Tab::Tasks => (&mut self.tasks.column, &mut self.tasks.descending),
                        Tab::Insights => (&mut self.insights.column, &mut self.insights.descending),
                        _ => return Ok(true),
                    };
                    *column = field(value, "col");
                    *descending = value["dir"] == "desc";
                    changed = true;
                }
            }
            Input::Event(Event::Action(e))
                if e.id == SEARCH && e.act == "clear" && self.searchable() =>
            {
                self.filter_mut().clear();
                changed = true;
            }
            _ => match control {
                "quit" => return Ok(false),
                "refresh" => self.reload(paths).await,
                "all-attention" if self.browsing() && self.tab == Tab::Overview => {
                    let runs = &mut self.filters[Tab::Runs as usize];
                    runs.clear();
                    runs.status = "needs_action".into();
                    tab = Some(Tab::Runs);
                }
                "all-schedule" if self.browsing() && self.tab == Tab::Overview => {
                    tab = Some(Tab::Schedule);
                }
                "open-tab" => {
                    if let Some(shown) = &self.run {
                        self.notice = Some(run_detail::open_tab(paths, &shown["run"]).await);
                    }
                }
                "" | "back" => (),
                act => {
                    let task = self.task.as_ref().filter(|_| self.run.is_none());
                    let online = !self.status.is_null();
                    self.pending = if act == detail::CLEAR_MEMORY {
                        task.and_then(|task| Action::clear_memory(&task.value, online))
                    } else {
                        Action::from_event(
                            act,
                            task.map(|task| &task.value["task"]),
                            self.run.as_ref().map(|v| &v["run"]),
                            self.rescheduled(),
                            online,
                        )
                    };
                    if self.pending.is_some() {
                        self.notice = None;
                    }
                }
            },
        }
        if let Some(tab) = tab {
            self.tab = tab;
            self.insight_task = None;
            self.searching = false;
            self.notice = None;
            self.updated = None;
            self.reload(paths).await;
        } else if back {
            if self.run.take().is_none()
                && self.task.take().is_none()
                && self.insight_task.take().is_none()
            {
                return Ok(false);
            }
            self.notice = None;
            self.reload(paths).await;
        } else if changed {
            self.move_by(0);
        }
        Ok(true)
    }
}

fn feedback(tone: &Tone, message: &str) -> ui::Row<()> {
    let label = match tone {
        Tone::Success => "Success",
        Tone::Warning => "Warning",
        _ => "Error",
    };
    ui::row()
        .gap("sm")
        .wrap(true)
        .child(ui::badge(label).tone(tone.clone()))
        .child(ui::text(message).grow(1.))
}

fn button(text: &str, key: &str) -> ui::Button<()> {
    ui::button(text).key(key).on_click(())
}

pub(in crate::cli) enum Start {
    Overview,
    Tasks,
    History { task: Option<String>, limit: usize },
}

pub(in crate::cli) async fn open(paths: &Paths, start: Start) -> Result<()> {
    let mut session = Session::connect(
        Options::new()
            .app("reveil")
            .feature(tern_sdk::wire::feature::EDIT),
    )?
    .ok_or_else(|| eyre!("interactive mode requires a Tern terminal"))?;
    let surface = session.open(SurfaceOptions::screen().title("reveil").font(Font::Sans))?;
    let (tab, history_filter) = match start {
        Start::Overview => (Tab::Overview, None),
        Start::Tasks => (Tab::Tasks, None),
        Start::History { task, limit } => (Tab::History, Some((task, limit))),
    };
    let mut app = Dashboard {
        tab,
        history_filter,
        ..Default::default()
    };
    app.reload(paths).await;
    let mut refresh = Instant::now() + REFRESH;
    let mut focused = false;
    loop {
        session.render(surface, app.view(session.caps().cols))?;
        if focused != app.searching {
            focused = app.searching;
            session.focus(surface, focused.then_some(SEARCH))?;
        }
        match session.next(Some(refresh.saturating_duration_since(Instant::now())))? {
            None => {
                if app.pending.is_none() {
                    app.reload(paths).await;
                }
                refresh = Instant::now() + REFRESH;
            }
            Some(Input::Event(Event::Gone(_))) => break,
            Some(input) => match app.handle(paths, input).await {
                Ok(false) => break,
                Err(e) => app.error = Some(format!("{e:#}")),
                Ok(true) => (),
            },
        }
    }
    session.close()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tern_sdk::Key;

    #[tokio::test]
    async fn overview_selection_tracks_runs_then_opens_the_scheduled_occurrence_offline() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        std::fs::write(
            &config,
            r#"
[tasks.daily]
repo = "/tmp"
base_branch = "main"
timezone = "UTC"
enabled = true
prompt = "Check"
dtstart = "2026-01-01T09:00:00"
rrule = "FREQ=DAILY"
"#,
        )
        .unwrap();
        let paths = Paths::new(Some(config), Some(dir.path().to_owned())).unwrap();
        let mut app = Dashboard {
            status: json!({"runs":[
                {"id":"running","status":"working"},
                {"id":"pr","status":"attention","auto_clear_candidate":true,"released":false},
                {"id":"done","status":"failed","released":true},
                {"id":"failed","status":"failed"}
            ]}),
            ..Default::default()
        };
        app.refresh(&paths).await.unwrap();
        app.move_by(0);
        assert_eq!(app.selected(), "failed");
        app.move_by(1);
        assert_eq!(app.selected(), "running");
        app.move_by(1);
        assert_eq!(app.selected(), "pr");
        app.move_by(1);
        let occurrence = app.overview.upcoming(app.filter()).next().unwrap().at;
        app.reload(&paths).await;
        app.open_row(&paths, None).await.unwrap();
        let detail = app.task.unwrap();
        assert_eq!(detail.value["task"]["id"], "daily");
        assert_eq!(detail.occurrence, Some(occurrence));
    }

    #[tokio::test]
    async fn disabling_lists_cancelled_checks_but_keeps_memory() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(
            Some(dir.path().join("config.toml")),
            Some(dir.path().into()),
        )
        .unwrap();
        let mut app = Dashboard {
            task: Some(TaskDetail {
                value: json!({
                    "task": {"id": "report", "enabled": true},
                    "memory": {"source_run": "report-1", "decision": "Keep v2"},
                    "follow_ups": [{"key":"ci:42"}, {"key":"issue:17"}],
                }),
                next_run: detail::NextRun::default(),
                occurrence: None,
                selected: String::new(),
            }),
            ..Default::default()
        };
        app.handle(&paths, Input::Key(Key::named("e")))
            .await
            .unwrap();
        let text = app.view(200).plain(200);
        assert!(text.contains("Disable report?") && text.contains("Task memory is kept"));
        assert!(text.contains("Follow-ups: ci:42, issue:17"));
        app.handle(&paths, Input::Key(Key::named("escape")))
            .await
            .unwrap();
        assert!(!app.view(200).plain(200).contains("[Confirm]"));
    }

    #[tokio::test]
    async fn clearing_task_memory_requires_confirmation_and_can_be_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(
            Some(dir.path().join("config.toml")),
            Some(dir.path().to_owned()),
        )
        .unwrap();
        let mut app = Dashboard {
            status: json!({"runs": []}),
            task: Some(TaskDetail {
                value: json!({
                    "task": {"id": "report", "enabled": true},
                    "memory": {"source_run": "report-1", "decision": "Wait for CI"},
                }),
                next_run: detail::NextRun::default(),
                occurrence: None,
                selected: String::new(),
            }),
            ..Default::default()
        };
        let doc = tern_sdk::reconcile::Doc::from_view(app.view(180)).unwrap();
        let button = doc.regions()[0]
            .as_ref()
            .unwrap()
            .children()
            .iter()
            .find(|node| node.id() == "main.memory")
            .unwrap()
            .children()
            .iter()
            .find(|node| node.props().get("text").and_then(Value::as_str) == Some("Clear memory"))
            .unwrap();
        let clear = || {
            Input::Event(Event::Action(tern_sdk::wire::Action {
                id: button.id().into(),
                act: "click".into(),
                ..Default::default()
            }))
        };

        app.handle(&paths, clear()).await.unwrap();
        let text = app.view(180).plain(180);
        assert!(text.contains("Clear task memory for report?") && text.contains("[Confirm]"));

        app.handle(&paths, Input::Key(Key::named("escape")))
            .await
            .unwrap();
        let text = app.view(180).plain(180);
        assert!(!text.contains("[Confirm]") && text.contains("Wait for CI"));

        app.status = Value::Null;
        app.handle(&paths, clear()).await.unwrap();
        let text = app.view(180).plain(180);
        assert!(!text.contains("[Confirm]") && text.contains("Wait for CI"));
    }

    #[test]
    fn a_closed_pr_moves_from_merge_waits_to_actionable_runs() {
        let mut app = Dashboard {
            status: json!({"runs":[
                {"id":"open","task_id":"build","status":"attention","auto_clear_candidate":true},
                {"id":"closed","task_id":"deps","status":"attention","auto_clear_candidate":false,
                 "pr_closed_unmerged":true,"artifacts":["https://github.com/example/repo/pull/42"]}
            ]}),
            ..Default::default()
        };
        app.move_by(0);
        assert_eq!(app.selected(), "closed");
        let screen = app.view(200).plain(200);
        let (actions, rest) = screen.split_once("Running & queued").unwrap();
        assert!(actions.contains("Needs action") && actions.contains("[PR closed]"));
        assert!(actions.contains("#42") && !actions.contains("[Waiting for merge]"));
        assert!(rest.contains("[Waiting for merge]") && !rest.contains("[PR closed]"));
        app.move_by(1);
        assert_eq!(app.selected(), "open");
    }

    #[test]
    fn changing_a_filter_keeps_the_selected_run_only_if_it_is_still_visible() {
        let mut app = Dashboard {
            tab: Tab::History,
            history: json!([
                {"id":"r1", "task_id":"build", "status":"working"},
                {"id":"r2", "task_id":"review", "status":"timed_out"},
                {"id":"r3", "task_id":"cleanup", "status":"failed"}
            ]),
            ..Default::default()
        };
        app.move_by(0);
        app.move_by(1);
        app.filter_mut().status = "needs_action".into();
        app.move_by(0);
        assert_eq!(app.selected(), "r2");
        app.filter_mut().key(&Key {
            text: Some("CLEAN".into()),
            ..Key::named("paste")
        });
        app.move_by(0);
        assert_eq!(app.selected(), "r3");
        app.tab = Tab::Locks;
        app.locks = json!({"locks": [
            {"name":"a","run_id":"r1"}, {"name":"b","run_id":"r1"}
        ]});
        app.move_by(0);
        app.move_by(1);
        assert_eq!(app.selected(), "b");
        app.tab = Tab::History;
        app.move_by(0);
        assert_eq!(app.selected(), "r3");
        app.filter_mut().status = "working".into();
        app.move_by(0);
        assert_eq!(app.selected(), "");
    }
}
