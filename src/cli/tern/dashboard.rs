use super::{
    EMPTY, Filters,
    actions::{self, Action},
    detail, field, items, lists, needs_action, run_detail,
    tasks::Tasks,
    upcoming::Upcoming,
};
use crate::{
    cli::{self, HistoryCmd},
    ipc,
    model::Command,
    paths::Paths,
};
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

struct TaskDetail {
    value: Value,
    occurrence: Option<DateTime<Utc>>,
    selected: String,
}

#[derive(Default)]
struct Dashboard {
    tab: Tab,
    filters: [Filters; TABS.len()],
    searching: bool,
    tasks: Tasks,
    upcoming: Upcoming,
    status: Value,
    status_error: Option<String>,
    updated: Option<DateTime<Local>>,
    history: Value,
    history_filter: Option<HistoryCmd>,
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
        &self.filters[self.tab as usize]
    }

    fn filter_mut(&mut self) -> &mut Filters {
        &mut self.filters[self.tab as usize]
    }

    fn selected(&self) -> &str {
        self.task
            .as_ref()
            .map_or(&self.filter().selected, |task| &task.selected)
    }

    fn runs(&self) -> &[Value] {
        if let Some(task) = &self.task {
            items(&task.value["history"])
        } else if self.tab == Tab::Runs {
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
                Tab::Runs | Tab::History => selection(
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
        self.history_filter
            .as_ref()
            .map_or((None, 20), |cmd| (cmd.task.as_deref(), cmd.limit))
    }

    async fn refresh(&mut self, paths: &Paths) -> Result<()> {
        if let Some(run) = &self.run {
            self.run = Some(cli::load_run(&field(&run["run"], "id"), paths).await?);
        } else if let Some(task) = &mut self.task {
            task.value = detail::load(paths, &field(&task.value["task"], "id")).await?;
        } else {
            match self.tab {
                Tab::Tasks | Tab::Schedule => {
                    let (config, overrides) = cli::task_data(paths)?;
                    if self.tab == Tab::Schedule {
                        self.upcoming = Upcoming::new(&config, &overrides, Utc::now());
                    } else {
                        self.tasks
                            .load(cli::task_rows(config.tasks, &overrides), paths)?;
                        if !self.tasks.rows.iter().any(|r| r.repo == self.filter().repo) {
                            self.filter_mut().repo.clear();
                        }
                    }
                }
                Tab::Runs => (), // The common header already loaded the tracked runs.
                Tab::History => {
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
        if self.browsing() && matches!(self.tab, Tab::Tasks | Tab::Schedule) {
            let (task_id, occurrence) = if self.tab == Tab::Schedule {
                let Some(row) = self.upcoming.visible(f).find(|r| r.id == id) else {
                    return Ok(());
                };
                (row.task.as_str(), Some(row.at))
            } else {
                if !self.tasks.visible(f).iter().any(|r| r.id == id) {
                    return Ok(());
                }
                (id, None)
            };
            let value = detail::load(paths, task_id).await?;
            self.task = Some(TaskDetail {
                value,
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
            } else {
                lists::visible_runs(self.runs(), f)
                    .any(|r| r["id"] == id)
                    .then_some(id)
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
            detail::page(page, &task.value, Some(&task.selected), task.occurrence)
        } else {
            match self.tab {
                Tab::Tasks => self.tasks.view(page, f, now, cols),
                Tab::Schedule => self.upcoming.view(page, f, now),
                Tab::Runs if online => lists::runs(page, &self.status, Some(f), now),
                Tab::History => {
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
                    .child(ui::text(action.prompt()))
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
        if self.browsing() {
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
            if !online && self.notice.is_none() {
                dock = dock.child(ui::text("Run controls require the daemon.").tone(Tone::Muted));
            }
        }
        nav = nav
            .child(button("Refresh", "refresh"))
            .child(button("Quit", "quit"));
        let hint = if self.searching {
            "Enter / Esc Finish search   Ctrl+U Clear"
        } else if self.run.is_some() {
            "Esc Back   q Quit"
        } else if self.task.is_some() {
            if online {
                "↑↓ Select   Enter Details   r Run now   e Enable / Disable   Esc Back   q Quit"
            } else {
                "↑↓ Select   Enter Details   e Enable / Disable   Esc Back   q Quit"
            }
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
            Input::Key(k) if self.browsing() && (k.is("tab") || k.is("shift+tab")) => {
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
                    Some("tasks" | "runs" | "upcoming" | "locks")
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
                    if e.id.ends_with(".repo") {
                        self.filter_mut().repo = value.to_owned();
                    } else if e.id.ends_with(".status") {
                        self.filter_mut().status = value.to_owned();
                    }
                    changed = true;
                }
                self.searching = false;
            }
            Input::Event(Event::Action(e))
                if e.act == "sort" && self.tab == Tab::Tasks && self.browsing() =>
            {
                if let Some(value) = &e.value {
                    self.tasks.column = field(value, "col");
                    self.tasks.descending = value["dir"] == "desc";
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
                "" | "back" => (),
                act => {
                    self.pending = Action::from_event(
                        act,
                        self.task
                            .as_ref()
                            .filter(|_| self.run.is_none())
                            .map(|v| &v.value["task"]),
                        self.run.as_ref().map(|v| &v["run"]),
                        self.rescheduled(),
                        !self.status.is_null(),
                    );
                    if self.pending.is_some() {
                        self.notice = None;
                    }
                }
            },
        }
        if let Some(tab) = tab {
            self.tab = tab;
            self.searching = false;
            self.notice = None;
            self.updated = None;
            self.reload(paths).await;
        } else if back {
            if self.run.take().is_none() && self.task.take().is_none() {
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

pub(crate) async fn open(paths: &Paths, history_filter: Option<HistoryCmd>) -> Result<()> {
    let mut session = Session::connect(
        Options::new()
            .app("reveil")
            .feature(tern_sdk::wire::feature::EDIT),
    )?
    .ok_or_else(|| eyre!("interactive mode requires a Tern terminal"))?;
    let surface = session.open(SurfaceOptions::screen().title("reveil").font(Font::Sans))?;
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
