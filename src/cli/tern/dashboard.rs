use super::{
    actions::{self, Action},
    detail, field, items, run_table, show, status_view,
    tasks::Tasks,
    upcoming::Upcoming,
};
use crate::{
    cli::{self, HistoryCmd},
    ipc,
    model::Command,
    paths::Paths,
};
use eyre::{Result, eyre};
use serde_json::Value;
use std::time::{Duration, Instant};
use tern_sdk::{
    Event, Font, Input, Options, Session, SurfaceOptions, View,
    ui::{self, Column, TableRow, Tone},
};

const REFRESH: Duration = Duration::from_secs(5);
const SEARCH: &str = "main.filters.search";

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Tab {
    #[default]
    Tasks,
    Schedule,
    Runs,
    History,
    Locks,
}

const TABS: [(Tab, &str); 5] = [
    (Tab::Tasks, "Tasks"),
    (Tab::Schedule, "Schedule"),
    (Tab::Runs, "Runs"),
    (Tab::History, "History"),
    (Tab::Locks, "Locks"),
];

#[derive(Default)]
struct Dashboard {
    tab: Tab,
    tasks: Tasks,
    upcoming: Upcoming,
    status: Value,
    history: Value,
    history_filter: Option<HistoryCmd>,
    locks: Value,
    selected: String,
    task_selection: String,
    task: Option<Value>,
    run: Option<Value>,
    pending: Option<Action>,
    notice: Option<String>,
    error: Option<String>,
}

impl Dashboard {
    fn browsing_tasks(&self) -> bool {
        self.tab == Tab::Tasks && self.task.is_none() && self.run.is_none()
    }

    fn browsing_schedule(&self) -> bool {
        self.tab == Tab::Schedule && self.task.is_none() && self.run.is_none()
    }

    fn runs(&self) -> &[Value] {
        if let Some(task) = &self.task {
            items(&task["history"])
        } else if self.tab == Tab::Runs {
            items(&self.status["runs"])
        } else if self.tab == Tab::History {
            items(&self.history)
        } else {
            &[]
        }
    }

    fn move_by(&mut self, step: isize) {
        let ids: Vec<_> = if self.browsing_tasks() {
            self.tasks
                .visible()
                .into_iter()
                .map(|r| r.id.as_str())
                .collect()
        } else if self.browsing_schedule() {
            self.upcoming.rows.iter().map(|r| r.id.as_str()).collect()
        } else {
            self.runs()
                .iter()
                .filter_map(|r| r["id"].as_str())
                .collect()
        };
        let index = ids
            .iter()
            .position(|id| *id == self.selected)
            .map_or(0, |i| i.saturating_add_signed(step).min(ids.len() - 1));
        self.selected = ids.get(index).copied().unwrap_or_default().to_owned();
    }

    async fn refresh(&mut self, paths: &Paths) -> Result<()> {
        if let Some(run) = &self.run {
            self.run = Some(cli::load_run(&field(&run["run"], "id"), paths).await?);
        } else if let Some(task) = &self.task {
            self.task = Some(detail::load(paths, &field(&task["task"], "id")).await?);
        } else {
            match self.tab {
                Tab::Tasks | Tab::Schedule => {
                    let (config, overrides) = cli::task_data(paths)?;
                    if self.browsing_schedule() {
                        self.upcoming = Upcoming::new(&config, &overrides, chrono::Utc::now());
                    } else {
                        self.tasks.rows = cli::task_rows(config.tasks, &overrides);
                        if !self.tasks.rows.iter().any(|r| r.repo == self.tasks.repo) {
                            self.tasks.repo.clear();
                        }
                    }
                    self.status = Value::Null;
                    self.status = ipc::call_opt(paths, Command::Status)
                        .await?
                        .unwrap_or_default();
                }
                Tab::Runs => self.status = ipc::call(paths, Command::Status).await?,
                Tab::History => {
                    let (task, limit) = self
                        .history_filter
                        .as_ref()
                        .map_or((None, 20), |cmd| (cmd.task.as_deref(), cmd.limit));
                    self.history = cli::load_history(paths, task, limit).await?;
                }
                Tab::Locks => self.locks = ipc::call(paths, Command::LockList).await?,
            }
        }
        self.move_by(0);
        Ok(())
    }

    async fn reload(&mut self, paths: &Paths) {
        self.error = self
            .refresh(paths)
            .await
            .err()
            .map(|e| format!("Refresh failed: {e:#}"));
    }

    async fn open_row(&mut self, paths: &Paths, id: &str) -> Result<()> {
        if self.run.is_some() || id.is_empty() {
            return Ok(());
        }
        if self.browsing_tasks() || self.browsing_schedule() {
            let task_id = if self.browsing_schedule() {
                self.upcoming
                    .rows
                    .iter()
                    .find(|r| r.id == id)
                    .map(|r| r.task.as_str())
            } else {
                self.tasks
                    .rows
                    .iter()
                    .find(|r| r.id == id)
                    .map(|r| r.id.as_str())
            };
            let Some(task_id) = task_id else {
                return Ok(());
            };
            self.task = Some(detail::load(paths, task_id).await?);
            self.task_selection = id.to_owned();
            self.move_by(0);
        } else if self.runs().iter().any(|r| r["id"] == id) {
            self.run = Some(cli::load_run(id, paths).await?);
            self.selected = id.to_owned();
        }
        self.tasks.searching = false;
        self.notice = None;
        Ok(())
    }

    fn view(&self) -> View {
        let mut dock = ui::col();
        let view = if let Some(value) = &self.run {
            dock = dock.child(actions::run_buttons(&value["run"]));
            show(value)
        } else if let Some(value) = &self.task {
            dock = dock.child(actions::task_buttons(&value["task"]));
            detail::view(value, Some(&self.selected))
        } else {
            match self.tab {
                Tab::Tasks => self.tasks.view(&self.selected, &self.status),
                Tab::Schedule => self.upcoming.view(&self.selected, &self.status),
                Tab::Runs if !self.status.is_null() => {
                    status_view(&self.status, Some(&self.selected))
                }
                Tab::History => {
                    let mut page = ui::col();
                    if let Some(task) = self
                        .history_filter
                        .as_ref()
                        .and_then(|cmd| cmd.task.as_deref())
                    {
                        page = page.child(ui::text(format!("History · {task}")));
                    }
                    View::new().main(
                        page.child(
                            run_table(self.runs(), "No runs recorded")
                                .key("runs")
                                .selectable(true)
                                .selected(&self.selected),
                        ),
                    )
                }
                Tab::Locks if !self.locks.is_null() => {
                    let rows = items(&self.locks["locks"]).iter().map(|lock| {
                        TableRow::new(field(lock, "name"))
                            .cell("name", field(lock, "name"))
                            .cell("run", field(lock, "run_id"))
                            .cell("at", super::run_field(lock, "acquired_at"))
                    });
                    View::new().main(
                        ui::col().child(
                            ui::table()
                                .col(Column::new("name", "Lock").grow(1.))
                                .col(Column::new("run", "Run ID"))
                                .col(Column::new("at", "Acquired"))
                                .rows(rows.collect::<Vec<_>>())
                                .empty("No locks held"),
                        ),
                    )
                }
                _ => View::new().main(ui::col().child(ui::text("Daemon unavailable"))),
            }
        };
        if let Some(action) = &self.pending {
            return view.dock(
                ui::card()
                    .child(ui::text(action.prompt()))
                    .tone(Tone::Warning)
                    .child(
                        ui::row()
                            .child(button("Cancel", "cancel"))
                            .child(button("Confirm", "confirm").variant("danger")),
                    ),
            );
        }
        if let Some(message) = &self.notice {
            dock = dock.child(ui::text(message));
        }
        if let Some(error) = &self.error {
            dock = dock.child(ui::text(error).tone(Tone::Error));
        }
        let mut nav = ui::row().gap("sm").wrap(true).key("nav");
        if self.task.is_some() || self.run.is_some() {
            nav = nav.child(button("Back", "back").keys(["esc"]));
        } else {
            let mut tabs = ui::tabs().key("tabs");
            for (tab, label) in TABS {
                tabs = tabs.tab(label, label);
                if self.tab == tab {
                    tabs = tabs.active(label);
                }
            }
            nav = nav.child(tabs);
        }
        nav = nav
            .child(button("Refresh", "refresh"))
            .child(button("Quit", "quit"));
        dock = dock.child(nav);
        let hint = if self.tasks.searching {
            "Enter · Finish search   Ctrl+U · Clear"
        } else if self.browsing_tasks() {
            "/ Search   ↑↓ Select   Enter Details   Tab Switch   q Quit"
        } else if self.browsing_schedule() {
            "↑↓ Select   Enter Details   Tab Switch   q Quit"
        } else if self.run.is_some() {
            "Esc Back   q Quit"
        } else if self.task.is_some() {
            "r Run   e Enable / Disable   Esc Back   q Quit"
        } else {
            "Tab Switch   q Quit"
        };
        view.dock(dock.child(ui::text(hint).tone(Tone::Muted)))
    }

    async fn handle(&mut self, paths: &Paths, input: Input<()>) -> Result<bool> {
        if matches!(&input, Input::Key(k) if k.is("ctrl+c")) {
            return Ok(false);
        }
        let event = match &input {
            Input::Event(e) | Input::Msg(_, e) => Some(e),
            _ => None,
        };
        let control = match (&input, event) {
            (_, Some(Event::Action(a))) if a.act == "click" => {
                a.id.rsplit('.').next().unwrap_or_default()
            }
            (Input::Key(k), _) if k.is("r") => "Run-now",
            (Input::Key(k), _) if k.is("e") => {
                if self
                    .task
                    .as_ref()
                    .is_some_and(|v| v["task"]["enabled"] == true)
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
                self.notice = Some(match action.execute(paths).await {
                    Ok(msg) => msg,
                    Err(e) => format!("{e:#}"),
                });
                self.reload(paths).await;
            } else if control == "cancel" || matches!(&input, Input::Key(k) if k.is("escape")) {
                self.pending = None;
            }
            return Ok(true);
        }
        let mut tab = None;
        let mut back = control == "back";
        match &input {
            Input::Key(k) if self.tasks.searching => self.tasks.key(k),
            Input::Key(k) if k.is("q") => return Ok(false),
            Input::Key(k) if k.is("escape") => back = true,
            Input::Key(k) if k.is("/") && self.browsing_tasks() => self.tasks.searching = true,
            Input::Key(k) if k.is("tab") || k.is("shift+tab") => {
                let current = TABS.iter().position(|(tab, _)| *tab == self.tab).unwrap();
                let step = if k.shift { TABS.len() - 1 } else { 1 };
                tab = Some(TABS[(current + step) % TABS.len()].0)
            }
            Input::Key(k) if k.is("down") || k.is("up") => {
                self.move_by(if k.is("down") { 1 } else { -1 })
            }
            Input::Key(k) if k.is("enter") => self.open_row(paths, &self.selected.clone()).await?,
            Input::Event(Event::Select(e)) if e.id.ends_with(".tabs") => {
                tab = TABS
                    .iter()
                    .find(|(_, label)| *label == e.item)
                    .map(|(tab, _)| *tab)
            }
            Input::Event(Event::Select(e))
                if e.id.ends_with(".tasks")
                    || e.id.ends_with(".runs")
                    || e.id.ends_with(".upcoming") =>
            {
                self.open_row(paths, &e.item).await?
            }
            Input::Event(Event::Focus(e)) if e.id == SEARCH => self.tasks.searching = true,
            Input::Event(Event::Edit(e)) if e.id == SEARCH => self.tasks.edit(e),
            Input::Event(Event::Change(e)) => {
                if let Some(value) = e.value.as_str() {
                    if e.id.ends_with(".repo") {
                        self.tasks.repo = value.to_owned();
                    }
                    if e.id.ends_with(".status") {
                        self.tasks.status = value.to_owned();
                    }
                }
                self.tasks.searching = false;
            }
            Input::Event(Event::Action(e)) if e.act == "sort" => {
                if let Some(value) = &e.value {
                    self.tasks.column = field(value, "col");
                    self.tasks.descending = value["dir"] == "desc";
                }
            }
            Input::Event(Event::Action(e)) if e.id == SEARCH && e.act == "clear" => {
                self.tasks.clear()
            }
            _ => match control {
                "quit" => return Ok(false),
                "refresh" => self.reload(paths).await,
                "" | "back" => (),
                act => {
                    self.pending = Action::from_event(
                        act,
                        self.task
                            .as_ref()
                            .filter(|_| self.run.is_none())
                            .map(|v| &v["task"]),
                        self.run.as_ref().map(|v| &v["run"]),
                    )
                }
            },
        }
        if let Some(tab) = tab {
            self.tab = tab;
            self.tasks.searching = false;
            self.task = None;
            self.run = None;
            self.selected.clear();
            self.notice = None;
            self.reload(paths).await;
        } else if back {
            if self.run.take().is_none() {
                if self.task.take().is_none() {
                    return Ok(false);
                }
                self.selected = std::mem::take(&mut self.task_selection);
            }
            self.notice = None;
            self.reload(paths).await;
        } else if self.browsing_tasks() {
            self.move_by(0);
        }
        Ok(true)
    }
}

fn button(text: &str, key: &str) -> ui::Button<()> {
    ui::button(text).key(key).on_click(())
}

pub(crate) async fn open(paths: &Paths, history_filter: Option<HistoryCmd>) -> Result<()> {
    let mut session = Session::connect(
        Options::new()
            .app("reveil")
            .feature(tern_sdk::wire::feature::EDIT),
    )?
    .ok_or_else(|| eyre!("interactive mode requires a Tern terminal"))?;
    let surface = session.open(SurfaceOptions::screen().title("reveil").font(Font::Sans))?;
    if session.caps().has_feature(tern_sdk::wire::feature::STYLES) {
        session.stylesheet(surface, "tasks", Some(super::tasks::TABLE_CSS))?;
    }
    let mut app = Dashboard {
        tab: if history_filter.is_some() {
            Tab::History
        } else {
            Tab::Tasks
        },
        history_filter,
        ..Default::default()
    };
    app.reload(paths).await;
    let mut refresh = Instant::now() + REFRESH;
    let mut focused = false;
    loop {
        session.render(surface, app.view())?;
        if focused != app.tasks.searching {
            focused = app.tasks.searching;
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
