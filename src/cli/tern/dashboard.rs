mod chrome;
mod cleanup;
mod history;
mod inspector;
mod navigation;
mod picker;
mod preferences;
mod reports;

use preferences::Dialog;

use super::{
    EMPTY, Filters,
    actions::{self, Action},
    attention::ActionFilter,
    dashboard_config, detail, field,
    insights::Insights,
    items, lists, needs_action, operations,
    overview::Overview,
    resources, run_detail,
    tasks::Tasks,
    upcoming::{Effect, Upcoming},
};
use crate::{
    cli, ipc,
    model::{Command, CommandError},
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
const ANALYSIS_REFRESH: Duration = Duration::from_secs(60);
const SEARCH: &str = "main.body.filters.search";
const SPLIT_SEARCH: &str = "main.browser.list.filters.search";

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Tab {
    #[default]
    Overview,
    Tasks,
    Schedule,
    Runs,
    History,
    Cleanup,
    Locks,
    Insights,
}

const TABS: [(Tab, &str); 8] = [
    (Tab::Overview, "Overview"),
    (Tab::Tasks, "Tasks"),
    (Tab::Schedule, "Schedule"),
    (Tab::Runs, "Runs"),
    (Tab::History, "History"),
    (Tab::Cleanup, "Cleanup"),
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
    refresh_failed: bool,
    paused_at: Option<DateTime<Utc>>,
    last_analysis: Option<Instant>,
    settings: preferences::Settings,
    dialog: Option<Dialog>,
    links: Vec<navigation::Link>,
    loaded_filter: Option<Filters>,
    history: Value,
    history_filter: Option<(Option<String>, usize)>,
    history_task: Option<String>,
    history_ui: history::HistoryUi,
    reports: reports::Reports,
    inspector: inspector::Inspector,
    picker: Option<picker::Picker>,
    timeline: run_detail::Timeline,
    cleanup: cleanup::Cleanup,
    locks: Value,
    task: Option<TaskDetail>,
    run: Option<Value>,
    more_menu_open: bool,
    pending: Option<Action>,
    preview: Option<Value>,
    blocker: Option<String>,
    notice: Option<(Tone, String)>,
    clipboard: Option<String>,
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
        } else if self.tab == Tab::Schedule
            && let Some(calendar) = self.upcoming.calendar()
        {
            &calendar.filters
        } else {
            &self.filters[self.tab as usize]
        }
    }

    fn filter_mut(&mut self) -> &mut Filters {
        if self.insight_task.is_some() {
            &mut self.insight_filter
        } else if self.tab == Tab::Schedule
            && let Some(calendar) = self.upcoming.calendar_mut()
        {
            &mut calendar.filters
        } else {
            &mut self.filters[self.tab as usize]
        }
    }

    fn has_active_filters(&self) -> bool {
        let filter = self.filter();
        !filter.text().is_empty()
            || !filter.status.is_empty()
            || filter.statuses.is_active()
            || !filter.repo.is_empty()
            || filter.action != ActionFilter::All
            || (self.tab == Tab::Tasks && !self.tasks.constraint_filter().is_empty())
            || (self.tab == Tab::Schedule
                && (self.upcoming.has_bucket()
                    || self.upcoming.calendar().is_some_and(|c| c.has_filters())))
            || (self.tab == Tab::History && self.history_task.is_some())
            || ((self.tab == Tab::History || self.insight_task.is_some())
                && self.history_scope_active())
    }

    async fn clear_list_filters(&mut self, paths: &Paths) {
        // Capacity and Waits share a bucket, not the list's search and filters.
        if self.tab == Tab::Schedule && !self.upcoming.searchable() {
            self.upcoming.clear_bucket();
            self.clear_feedback();
            return;
        }
        let changed = self.has_active_filters();
        if changed
            && self.tab == Tab::Schedule
            && let Some(calendar) = self.upcoming.calendar_mut()
        {
            let effect = calendar.clear_filters();
            self.clear_feedback();
            if effect == Effect::Reload {
                self.reload(paths).await;
            } else {
                self.move_by(0);
            }
            return;
        }
        let history = self.tab == Tab::History || self.insight_task.is_some();
        let loaded = self.exit_loaded();
        let filter = self.filter_mut();
        let mut reload_history = filter.statuses.is_active()
            || !filter.repo.is_empty()
            || filter.action != ActionFilter::All;
        filter.clear();
        filter.status.clear();
        filter.statuses = Default::default();
        filter.repo.clear();
        filter.action = ActionFilter::All;
        if self.tab == Tab::Tasks {
            self.tasks.set_constraint_filter("");
        } else if self.tab == Tab::Schedule {
            self.upcoming.clear_bucket();
        } else if self.tab == Tab::History {
            reload_history |= self.history_task.take().is_some();
        }
        self.clear_feedback();
        if history && (self.clear_history_scope() || reload_history) {
            self.restart_history();
            self.reload(paths).await;
        } else if changed || loaded {
            self.move_by(0);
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
        if self.run.is_some()
            || (self.tab == Tab::Cleanup && self.cleanup.inspected().is_some())
            || self
                .task
                .as_ref()
                .is_some_and(|task| !task.next_run.shows_runs())
        {
            return;
        }
        if self.tab == Tab::Schedule && self.browsing() {
            if let Some(calendar) = self.upcoming.calendar_mut() {
                calendar.move_by(step);
                return;
            }
            if step == 0 {
                self.upcoming
                    .sync_filters(&self.filters[Tab::Schedule as usize]);
            }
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
                Tab::Cleanup => selection(self.cleanup.ids(f), &f.selected, step),
                Tab::Locks => selection(
                    lists::visible_locks(self.locks(), items(&self.status["runs"]), f)
                        .filter_map(|l| l["name"].as_str()),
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

    async fn refresh(&mut self, paths: &Paths) -> Result<()> {
        if let Some(run) = &mut self.run {
            self.timeline.refresh(paths, run).await?;
        } else if let Some(task) = &mut self.task {
            task.value = detail::load_dashboard(paths, &field(&task.value["task"], "id")).await?;
        } else {
            match self.tab {
                Tab::Overview => self.overview = Overview::load(paths, &self.status, Utc::now()),
                Tab::Insights if self.insight_task.is_none() => {
                    if self.reports.analytics() {
                        self.insights.refresh(paths, Utc::now())?;
                    }
                }
                Tab::Tasks | Tab::Schedule => {
                    let (config, _) = dashboard_config(paths)?;
                    let overrides = cli::task_overrides(paths, &config);
                    if self.tab == Tab::Schedule {
                        self.upcoming.reload(paths, &config, &overrides, Utc::now());
                    } else {
                        self.tasks.load(
                            cli::task_rows(config.tasks, &overrides, |path| {
                                path.display().to_string()
                            }),
                            paths,
                        )?;
                        self.tasks.update_status(&self.status);
                    }
                }
                Tab::Runs => (), // The common header already loaded the tracked runs.
                Tab::History | Tab::Insights => self.refresh_history(paths).await?,
                Tab::Cleanup => self.cleanup.refresh(paths).await?,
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

    async fn refresh_status(&mut self, paths: &Paths) {
        // Never trust a cached online state when the status request fails.
        let status = ipc::call_opt(paths, Command::Status).await;
        self.status_error = status
            .as_ref()
            .err()
            .map(|e| format!("Daemon unavailable: {e:#}"));
        self.status = status.ok().flatten().unwrap_or_default();
        operations::hide_brief_observation(&mut self.status, Utc::now());
    }

    fn reading_older(&self) -> bool {
        self.browsing()
            && (self.tab == Tab::History || self.insight_task.is_some())
            && (self.loaded_filter.is_some() || self.history_reading_older())
    }

    async fn tick(&mut self, paths: &Paths) {
        if self.paused_at.is_some()
            || self.dialog.is_some()
            || self.pending.is_some()
            || self.picker.is_some()
        {
            return;
        }
        // Retain the figures' own timestamp while the live status keeps moving.
        let forecast = self.browsing() && self.tab == Tab::Schedule && !self.upcoming.searchable();
        if self.reading_older() || (self.reports_open() && !self.reports.analytics()) {
            self.refresh_status(paths).await;
        } else if (self.reports_open() || forecast)
            && self
                .last_analysis
                .is_some_and(|t| t.elapsed() < ANALYSIS_REFRESH)
        {
            self.refresh_status(paths).await;
            if self.reports_open() && self.reports.analytics() {
                self.insights.refresh_usage();
            }
        } else {
            self.reload(paths).await;
        }
    }

    async fn reload(&mut self, paths: &Paths) {
        self.refresh_status(paths).await;
        self.inspector.invalidate();
        self.error = self
            .refresh(paths)
            .await
            .err()
            .map(|e| format!("Refresh failed: {e:#}"));
        self.refresh_failed = self.error.is_some();
        if !self.searchable() {
            self.searching = false;
        }
        if !self.refresh_failed {
            self.updated = Some(Local::now());
            if self.paused_at.is_some() {
                self.paused_at = Some(Utc::now());
            }
            if self.reports_open() || (self.browsing() && self.tab == Tab::Schedule) {
                self.last_analysis = Some(Instant::now());
            }
            if self.searchable() || self.task.is_some() {
                self.move_by(0);
            }
        }
    }

    async fn show_task(
        &mut self,
        paths: &Paths,
        task_id: &str,
        occurrence: Option<DateTime<Utc>>,
    ) -> Result<()> {
        let value = detail::load_dashboard(paths, task_id).await?;
        self.run = None;
        self.task = Some(TaskDetail {
            value,
            next_run: detail::NextRun::default(),
            occurrence,
            selected: String::new(),
        });
        self.move_by(0);
        self.clear_feedback();
        Ok(())
    }

    async fn show_run(&mut self, paths: &Paths, id: &str) -> Result<()> {
        self.run = Some(self.timeline.open(paths, id).await?);
        self.clear_feedback();
        Ok(())
    }

    fn take_clipboard(&mut self) -> Option<String> {
        self.clipboard.take()
    }

    fn clear_feedback(&mut self) {
        self.more_menu_open = false;
        self.searching = false;
        self.notice = None;
        self.error = None;
        self.blocker = None;
    }

    fn task_row<'a>(&'a self, id: &'a str) -> Option<(&'a str, Option<DateTime<Utc>>)> {
        if !self.browsing() {
            return None;
        }
        let f = self.filter();
        match self.tab {
            Tab::Tasks => self
                .tasks
                .rows
                .iter()
                .any(|r| r.id == id)
                .then_some((id, None)),
            Tab::Overview if self.overview.constrained_task(&self.status, f, id) => {
                Some((id, None))
            }
            Tab::Overview => self
                .overview
                .upcoming(f)
                .find(|r| r.id == id)
                .map(|r| (r.task.as_str(), Some(r.at))),
            Tab::Schedule => {
                if let Some(calendar) = self.upcoming.calendar() {
                    return calendar.task_row(id);
                }
                self.upcoming
                    .visible(f)
                    .find(|r| r.id == id)
                    .map(|r| (r.task.as_str(), Some(r.at)))
            }
            _ => None,
        }
    }

    fn run_row<'a>(&'a self, id: &'a str) -> Option<&'a str> {
        if let Some(task) = &self.task {
            return (task.next_run.shows_runs() && self.runs().iter().any(|r| r["id"] == id))
                .then_some(id);
        }
        let f = self.filter();
        match self.tab {
            Tab::Locks => lists::visible_locks(self.locks(), items(&self.status["runs"]), f)
                .find(|lock| lock["name"] == id)
                .and_then(|lock| lock["run_id"].as_str()),
            Tab::Overview => self.overview.ids(&self.status, f).find(|row| *row == id),
            Tab::Schedule => self.upcoming.calendar()?.run_row(id),
            Tab::Runs | Tab::History | Tab::Insights => lists::visible_runs(self.runs(), f)
                .any(|r| r["id"] == id)
                .then_some(id),
            _ => None,
        }
    }

    async fn open_row(&mut self, paths: &Paths, clicked: Option<&str>) -> Result<()> {
        let id = clicked.unwrap_or_else(|| self.selected());
        if self.run.is_some() || id.is_empty() {
            return Ok(());
        }
        if self.tab == Tab::Cleanup && self.browsing() {
            if self.cleanup.inspected().is_none()
                && self.cleanup.ids(self.filter()).any(|row| row == id)
            {
                let id = id.to_owned();
                self.cleanup.inspect(paths, &id).await?;
                self.filter_mut().selected = id;
                self.clear_feedback();
            }
            return Ok(());
        }
        if self.reports_open() {
            if self.reports.analytics()
                && self.insights.visible(self.filter()).any(|task| task == id)
            {
                let task = id.to_owned();
                self.insight_history(paths, &task).await?;
            }
            return Ok(());
        }
        if let Some((task_id, at)) = self.task_row(id) {
            let task = task_id.to_owned();
            self.show_task(paths, &task, at).await?;
        } else if let Some(run_id) = self.run_row(id) {
            let run = run_id.to_owned();
            self.show_run(paths, &run).await?;
        } else {
            return Ok(());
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
        Ok(())
    }

    fn rescheduled(&self) -> bool {
        self.task
            .as_ref()
            .is_some_and(|task| task.value["next_run"]["rescheduled"] == true)
    }

    fn reports_open(&self) -> bool {
        self.browsing() && self.tab == Tab::Insights && self.insight_task.is_none()
    }

    fn searchable(&self) -> bool {
        self.browsing()
            && match self.tab {
                Tab::Runs => !self.status.is_null(),
                Tab::Cleanup => self.cleanup.inspected().is_none(),
                Tab::Locks => !self.locks.is_null(),
                Tab::Schedule => self.upcoming.searchable(),
                Tab::Insights => self.insight_task.is_some() || self.reports.analytics(),
                _ => true,
            }
    }

    fn focus(&self) -> Option<&'static str> {
        if let Some(dialog) = &self.dialog {
            dialog.focus()
        } else if self.pending.is_some() || self.picker.is_some() {
            None
        } else if self.reports_open() && !self.reports.analytics() {
            self.reports.focus()
        } else if self.searching {
            Some(if self.split(self.inspector.cols) {
                SPLIT_SEARCH
            } else {
                SEARCH
            })
        } else {
            None
        }
    }

    async fn begin_action(&mut self, paths: &Paths, action: Action) {
        self.clear_feedback();
        self.preview = None;
        if let Some(task) = action.manual_task() {
            let request = Command::RunPreview {
                task_id: task.to_owned(),
            };
            match ipc::call(paths, request).await {
                Ok(value) if value["would_enqueue"] == true => self.preview = Some(value),
                Ok(_) => {
                    self.notice = Some((
                        Tone::Error,
                        "The daemon did not confirm this run can queue.".into(),
                    ));
                    return;
                }
                Err(error) => {
                    let message = if let Some(cmd_err) = error.downcast_ref::<CommandError>() {
                        self.blocker.clone_from(&cmd_err.blocking_run_id);
                        // IPC adds CLI command context to daemon rejections.
                        let reason = cmd_err
                            .message
                            .strip_prefix("daemon rejected run --dry-run: ")
                            .unwrap_or(&cmd_err.message);
                        format!("Cannot queue {task}: {reason}")
                    } else {
                        format!("Cannot queue {task}: {error:#}")
                    };
                    self.notice = Some((Tone::Error, message));
                    return;
                }
            }
        }
        self.pending = Some(action);
    }

    async fn run_selected(&mut self, paths: &Paths, row: Option<&str>) -> Result<()> {
        if self.status.is_null() {
            self.notice = Some((
                Tone::Warning,
                "Start the daemon before queuing a run.".into(),
            ));
            return Ok(());
        }
        let Some((task, _)) = self.task_row(row.unwrap_or_else(|| self.selected())) else {
            return Ok(());
        };
        let snapshot = detail::task_snapshot(paths, task)?;
        if let Some(action) =
            Action::from_event("Run-now", Some(&snapshot["task"]), None, false, true)
        {
            self.begin_action(paths, action).await;
        }
        Ok(())
    }

    async fn navigate(&mut self, paths: &Paths, tab: Tab) {
        self.exit_loaded();
        while self.restore_link() {
            self.exit_loaded();
        }
        self.tab = tab;
        self.run = None;
        self.task = None;
        self.cleanup.close();
        self.clear_insight_history();
        self.clear_feedback();
        self.updated = None;
        self.reload(paths).await;
    }

    async fn handle(&mut self, paths: &Paths, input: Input<()>) -> Result<bool> {
        if matches!(&input, Input::Key(k) if k.is("ctrl+c")) {
            return Ok(false);
        }
        let input = match input {
            Input::Msg(_, event) => Input::Event(event),
            other => other,
        };
        if self.dialog.is_some() {
            self.dialog_input(paths, &input).await?;
            return Ok(true);
        }
        match &input {
            Input::Event(Event::Toggle(t)) if t.id.ends_with(".more-actions") => {
                self.more_menu_open = t.open.unwrap_or(false);
                return Ok(true);
            }
            Input::Event(Event::Action(a)) if a.id.ends_with(".more-actions") => {
                self.more_menu_open = false;
            }
            Input::Key(k) if self.more_menu_open && k.is("escape") => {
                self.more_menu_open = false;
                return Ok(true);
            }
            _ => (),
        }
        if self.picker.is_some() {
            self.picker_input(paths, &input).await?;
            return Ok(true);
        }
        let control = match &input {
            Input::Event(Event::Action(a)) if a.act == "click" => {
                a.id.rsplit('.').next().unwrap_or_default()
            }
            Input::Event(Event::Action(a)) => &a.act,
            Input::Key(k) if k.is("ctrl+r") => "refresh",
            Input::Key(k)
                if self.focus().is_none()
                    && (k.is("?") || k.typed() == Some("?") || k.is("shift+/")) =>
            {
                "help"
            }
            Input::Key(k) if self.focus().is_none() && k.is("p") => "pause",
            Input::Key(k) if k.is("o") && self.run.is_some() => "open-tab",
            Input::Key(k)
                if self.run.is_some()
                    && matches!(k.name.as_str(), "r" | "x" | "u")
                    && k.is(&k.name) =>
            {
                self.run
                    .as_ref()
                    .and_then(|shown| {
                        actions::run_shortcut_key(&shown["run"], &k.name, !self.status.is_null())
                    })
                    .unwrap_or_default()
            }
            Input::Key(k) if k.is("r") && self.run.is_none() => "Run-now",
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
            let clicked = match &input {
                Input::Event(Event::Action(a)) if a.act == "click" => a.id.as_str(),
                _ => "",
            };
            if clicked == "layer.confirm-sheet.foot.confirm"
                || matches!(&input, Input::Key(k) if k.is("ctrl+enter"))
            {
                let action = self.pending.take().unwrap();
                self.preview = None;
                self.notice = Some(
                    action
                        .execute(paths)
                        .await
                        .unwrap_or_else(|e| (Tone::Error, format!("Action failed: {e:#}"))),
                );
                self.reload(paths).await;
            } else if clicked == "layer.confirm-sheet.foot.cancel"
                || matches!(&input, Input::Key(k) if k.is("escape"))
            {
                self.pending = None;
                self.preview = None;
            }
            return Ok(true);
        }
        if self.browsing()
            && let Input::Event(Event::Action(a)) = &input
            && a.act == "click"
        {
            if matches!(self.tab, Tab::Overview | Tab::Runs) {
                if control == operations::TEST_NOTIFICATION {
                    if !self.status.is_null() {
                        self.begin_action(paths, Action::test_notification()).await;
                    }
                    return Ok(true);
                }
                if control.starts_with(operations::RESUME_PREFIX) {
                    if let Some(recovery) = operations::Recovery::from_click(&self.status, control)
                    {
                        self.begin_action(paths, Action::resume_dispatch(recovery))
                            .await;
                    }
                    return Ok(true);
                }
            } else if self.tab == Tab::Cleanup
                && (control.starts_with(cleanup::OPEN_RUN) || control.starts_with(cleanup::RETRY))
            {
                let row = self.cleanup.inspected().or_else(|| {
                    if self.split(self.inspector.cols) {
                        self.cleanup.row(self.selected())
                    } else {
                        None
                    }
                });
                if let Some(row) = row
                    && let Some(id) = row["id"].as_str()
                {
                    if control == operations::action_key(cleanup::OPEN_RUN, id) {
                        let id = id.to_owned();
                        self.show_run(paths, &id).await?;
                    } else if control == operations::action_key(cleanup::RETRY, id)
                        && cleanup::can_retry(row, !self.status.is_null(), !self.refresh_failed)
                        && let Some(action) = Action::retry_cleanup(row)
                    {
                        self.begin_action(paths, action).await;
                    }
                }
                return Ok(true);
            }
        }
        match control {
            "help" => self.dialog = Some(Dialog::Help),
            "saved-views" if self.can_save_view() => {
                self.dialog = Some(Dialog::Views(Default::default()))
            }
            "display" if self.configurable() => self.open_display(),
            "pause" => {
                if self.paused_at.take().is_none() {
                    self.paused_at = Some(Utc::now());
                } else {
                    self.tick(paths).await;
                }
                return Ok(true);
            }
            "refresh" => {
                if self.reports_open() && !self.reports.analytics() {
                    self.reports.refresh(paths);
                }
                if self.browsing() {
                    self.loaded_filter = None;
                }
                self.reload(paths).await;
                return Ok(true);
            }
            "clear-history-task" if self.browsing() && self.tab == Tab::History => {
                self.history_task = None;
                self.restart_history();
                self.searching = false;
                self.reload(paths).await;
                return Ok(true);
            }
            "reset-filters" if self.browsing() => {
                self.clear_list_filters(paths).await;
                return Ok(true);
            }
            "filters-more" if self.browsing() => {
                self.searching = false;
                self.filter_mut().expanded = !self.filter().expanded;
                return Ok(true);
            }
            _ => (),
        }
        if self.dialog.is_some() {
            self.searching = false;
            self.more_menu_open = false;
            return Ok(true);
        }
        if (control.starts_with("summary-")
            || matches!(control, "all-schedule" | "all-attention" | "task-history"))
            && self.follow_link(paths, control).await
        {
            return Ok(true);
        }
        if matches!(&input, Input::Key(k) if k.is("ctrl+k"))
            || matches!(&input, Input::Event(Event::Action(a)) if a.id == "main.nav.jump" && a.act == "click")
        {
            self.more_menu_open = false;
            self.searching = false;
            self.picker = Some(picker::Picker::load(paths, &self.status));
            return Ok(true);
        }
        if self.reports_open()
            && !(self.searching && matches!(input, Input::Key(_)))
            && self.reports.handle(paths, &input)
        {
            if let Some(text) = self.reports.take_clipboard() {
                self.clipboard = Some(text);
                self.notice = Some((
                    Tone::Success,
                    "Copied Japanese Markdown to clipboard".into(),
                ));
            }
            self.searching = false;
            if self.reports.analytics() {
                self.reload(paths).await;
            }
            return Ok(true);
        }
        if let Input::Event(event) = &input {
            if let Event::Action(a) = event {
                if let Some((_, target)) = a.id.split_once(".jump-") {
                    if let Some(id) = target.strip_prefix("run-") {
                        self.show_run(paths, id).await?;
                        return Ok(true);
                    }
                    if let Some(id) = target.strip_prefix("task-") {
                        self.show_task(paths, id, None).await?;
                        return Ok(true);
                    }
                }
                if let Some(row) = &a.item {
                    match a.act.as_str() {
                        "Open details" => {
                            self.open_row(paths, Some(row)).await?;
                            return Ok(true);
                        }
                        "Run now…" => {
                            self.run_selected(paths, Some(row)).await?;
                            return Ok(true);
                        }
                        _ => (),
                    }
                }
            }
            if let Some(run) = &mut self.run
                && self.timeline.event(paths, run, event).await?
            {
                return Ok(true);
            }
            if self.browsing()
                && self.tab == Tab::Runs
                && lists::run_filter_event(self.filter_mut(), event)
            {
                self.searching = false;
                self.move_by(0);
                return Ok(true);
            }
            if self.browsing()
                && matches!(self.tab, Tab::History | Tab::Insights)
                && (!self.reports_open() || self.reports.analytics())
                && self.history_event(paths, event).await?
            {
                return Ok(true);
            }
        }
        if self.run.is_none()
            && let Some(task) = &mut self.task
            && let Input::Event(event) = &input
        {
            match task
                .next_run
                .event(event, &task.value, !self.status.is_null(), Utc::now())
            {
                detail::Step::Ignored => (),
                detail::Step::Edited => {
                    self.move_by(0);
                    return Ok(true);
                }
                detail::Step::Confirm(action) => {
                    self.begin_action(paths, action).await;
                    return Ok(true);
                }
            }
        }
        if self.tab == Tab::Schedule && self.browsing() {
            let effect = match &input {
                Input::Event(e) => self.upcoming.event(e),
                Input::Key(k) if !self.searching => self.upcoming.key(k),
                _ => Effect::None,
            };
            match effect {
                Effect::None => (),
                Effect::Open => {
                    self.searching = false;
                    self.open_row(paths, None).await?;
                    return Ok(true);
                }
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
        if self.browsing() && control.starts_with("clear-") {
            match control {
                "clear-status" => self.filter_mut().status.clear(),
                "clear-repo" => self.filter_mut().repo.clear(),
                "clear-action" => self.filter_mut().action = ActionFilter::All,
                "clear-constraint" => self.tasks.set_constraint_filter(""),
                "clear-bucket" => self.upcoming.clear_bucket(),
                _ => return Ok(true),
            }
            self.searching = false;
            self.move_by(0);
            return Ok(true);
        }
        let mut tab = None;
        let mut back = control == "back"
            || (control == cleanup::BACK && self.browsing() && self.tab == Tab::Cleanup);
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
            Input::Key(k) if !self.browsing() && (k.is("tab") || k.is("shift+tab")) => {
                if let Some(run) = &mut self.run {
                    self.timeline.switch(paths, run, k.shift).await?;
                } else if let Some(task) = &mut self.task {
                    task.next_run.switch(k.shift);
                    self.move_by(0);
                }
            }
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
            Input::Event(Event::Change(e)) if e.id == "main.browser" => {
                self.inspector.share = e.value[0].as_f64();
            }
            Input::Event(Event::Change(e)) if e.id.ends_with(".switch-tab") => {
                tab = TABS
                    .iter()
                    .find(|(_, label)| e.value == *label)
                    .map(|(tab, _)| *tab);
            }
            Input::Event(Event::Select(e)) if e.id.ends_with(".trail") => match e.item.as_str() {
                "root" => tab = Some(self.tab),
                "drill" => {
                    self.task = None;
                    self.run = None;
                    self.clear_feedback();
                    self.reload(paths).await;
                }
                "task" if self.run.is_some() => back = true,
                _ => (),
            },
            Input::Event(Event::Select(e)) if e.id == "main.nav.tabs" && self.browsing() => {
                tab = TABS
                    .iter()
                    .find(|(_, label)| *label == e.item)
                    .map(|(tab, _)| *tab)
            }
            Input::Event(Event::Select(e) | Event::Activate(e))
                if e.id.ends_with(".queue-runs") =>
            {
                self.show_run(paths, &e.item).await?;
            }
            Input::Event(Event::Select(e) | Event::Activate(e))
                if e.id.ends_with(".forecast-tasks") =>
            {
                self.show_task(paths, &e.item, None).await?;
            }
            Input::Event(event @ (Event::Select(e) | Event::Activate(e)))
                if (e.id.ends_with(".cleanup-runs")
                    && self.browsing()
                    && self.tab == Tab::Cleanup
                    && self.cleanup.inspected().is_none())
                    || matches!(
                        e.id.rsplit('.').next(),
                        Some(
                            "tasks"
                                | "overview-tasks"
                                | "overview-upcoming-rows"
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
                if matches!(event, Event::Select(_)) && self.split(self.inspector.cols) {
                    self.searching = false;
                    self.filter_mut().selected.clone_from(&e.item);
                    self.move_by(0);
                } else {
                    self.open_row(paths, Some(&e.item)).await?;
                }
            }
            Input::Event(Event::Focus(e)) if search_field(&e.id) && self.searchable() => {
                self.searching = true
            }
            Input::Event(Event::Edit(e)) if search_field(&e.id) && self.searchable() => {
                self.filter_mut().edit(e);
                changed = true;
            }
            Input::Event(Event::Change(e)) if self.searchable() => {
                if let Some(value) = e.value.as_str() {
                    if self.tab == Tab::Insights && self.insight_task.is_none() {
                        self.insights
                            .change(e.id.rsplit('.').next().unwrap_or_default(), value);
                    } else if self.tab == Tab::Tasks && e.id.ends_with(".constraint") {
                        self.tasks.set_constraint_filter(value);
                    } else if self.tab == Tab::Runs && e.id.ends_with(".action") {
                        if let Some(action) = ActionFilter::from_key(value) {
                            self.filter_mut().action = action;
                        }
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
                if search_field(&e.id) && e.act == "clear" && self.searchable() =>
            {
                self.filter_mut().clear();
                changed = true;
            }
            _ => match control {
                "quit" => return Ok(false),
                "scheduler-health" => tab = Some(Tab::Runs),
                "open-selected" => self.open_row(paths, None).await?,
                "run-selected" => self.run_selected(paths, None).await?,
                "open-tab" => {
                    if let Some(shown) = &self.run {
                        self.notice = Some(run_detail::open_tab(paths, &shown["run"]).await);
                    }
                }
                "" | "back" | cleanup::BACK => (),
                act => {
                    let task = self.task.as_ref().filter(|_| self.run.is_none());
                    let online = !self.status.is_null();
                    let action = if act == detail::CLEAR_MEMORY {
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
                    if let Some(action) = action {
                        self.begin_action(paths, action).await;
                    }
                }
            },
        }
        if let Some(tab) = tab {
            self.navigate(paths, tab).await;
        } else if back {
            if self.run.take().is_none() && self.task.take().is_none() {
                if self.tab == Tab::Cleanup && self.cleanup.close() {
                    self.clear_feedback();
                    self.move_by(0);
                    return Ok(true);
                }
                if self.exit_loaded() {
                    self.clear_feedback();
                    self.move_by(0);
                    return Ok(true);
                }
                if self.insight_task.is_some() {
                    self.clear_insight_history();
                } else if !self.restore_link() {
                    self.filter_mut().expanded = false;
                    return Ok(true);
                }
            }
            self.clear_feedback();
            if self.paused_at.is_some() || self.reading_older() {
                self.move_by(0);
            } else {
                self.reload(paths).await;
            }
        } else if changed {
            self.move_by(0);
        }
        Ok(true)
    }
}

fn search_field(id: &str) -> bool {
    matches!(id, SEARCH | SPLIT_SEARCH)
}

fn feedback(tone: &Tone, message: &str) -> ui::Row<()> {
    let label = match tone {
        Tone::Success => "Success",
        Tone::Warning => "Warning",
        _ => "Error",
    };
    ui::row()
        .gap("sm")
        .align("center")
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
            .feature(tern_sdk::wire::feature::EDIT)
            .feature(tern_sdk::wire::feature::STYLES),
    )?
    .ok_or_else(|| eyre!("interactive mode requires a Tern terminal"))?;
    let surface = session.open(SurfaceOptions::screen().title("reveil").font(Font::Sans))?;
    let styles = session.caps().has_feature(tern_sdk::wire::feature::STYLES);
    if styles {
        session.stylesheet(
            surface,
            "calendar",
            Some(include_str!("upcoming/calendar/calendar.css")),
        )?;
        // Tern's invisible column measurement row can widen the enclosing scroll pane.
        session.stylesheet(
            surface,
            "layout",
            Some(
                ".sf-table { overflow-x: clip; }
                 [data-role='dashboard-body'] { height: 0; min-height: 0; overflow-y: auto; }
                 [data-role='summary-link'] { cursor: pointer; border-radius: 5px; }
                 [data-role='summary-link']:hover { background: color-mix(in srgb, currentColor 8%, transparent); }",
            ),
        )?;
    }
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
    if styles {
        app.upcoming.enable_calendar();
    }
    app.load_settings(paths);
    app.reload(paths).await;
    let mut refresh = Instant::now() + REFRESH;
    let mut density = "";
    let mut focused = None;
    let mut anchor = None;
    let mut dimensions = None;
    loop {
        let cols = session.caps().cols;
        if app.tab == Tab::Schedule
            && app.browsing()
            && let Some(calendar) = app.upcoming.calendar_mut()
        {
            calendar.viewport(cols);
            let size = calendar.dimensions(cols);
            if dimensions != Some(size) {
                let (height, tick, minutes) = size;
                let height = height.map_or_else(|| "100%".to_owned(), |px| format!("{px}px"));
                let step = 100. * f64::from(tick) / f64::from(minutes);
                session.stylesheet(
                    surface,
                    "calendar-scale",
                    Some(&format!(
                        ".cal-grid {{ height: {height}; --cal-step: {step:.6}%; }}"
                    )),
                )?;
                dimensions = Some(size);
            }
        }
        app.prepare_inspector(paths, cols);
        app.prepare_screen(cols);
        let css = if app.browsing() {
            app.filter().display.css()
        } else {
            ""
        };
        if styles && density != css {
            session.stylesheet(surface, "density", (!css.is_empty()).then_some(css))?;
            density = css;
        }
        session.render(surface, app.view(cols))?;
        let target = if app.tab == Tab::Schedule && app.browsing() {
            app.upcoming.calendar_mut().and_then(|calendar| {
                if calendar.take_recenter() {
                    anchor = None;
                }
                calendar.anchor(cols)
            })
        } else {
            None
        };
        if target != anchor {
            anchor = target;
            if let Some((_, _, _, tick)) = target {
                session.reveal(
                    surface,
                    &format!("main.body.cal.scroll.grid.axis.t{tick}"),
                    tern_sdk::wire::RevealAt::Start,
                )?;
            }
        }
        let focus = app.focus();
        if focused != focus {
            focused = focus;
            session.focus(surface, focused)?;
        }
        let input = loop {
            if app.reports.poll() {
                break None;
            }
            let remaining = refresh.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let previous = app.update_label().0;
                let tick = app.tick(paths);
                tokio::pin!(tick);
                tokio::select! {
                    biased;
                    () = &mut tick => (),
                    () = tokio::time::sleep(Duration::from_millis(150)) => {
                        update_indicator(&mut session, surface, "Refreshing…".into())?;
                        tick.await;
                        update_indicator(&mut session, surface, previous)?;
                    }
                }
                refresh = Instant::now() + REFRESH;
                break None;
            }
            let wait = if app.reports.busy() {
                remaining.min(Duration::from_millis(80))
            } else {
                remaining
            };
            if let Some(input) = session.next(Some(wait))? {
                break Some(input);
            }
        };
        match input {
            None => (),
            Some(Input::Event(Event::Gone(_))) => break,
            Some(Input::Event(Event::Error(e)))
                if matches!(e.sheet.as_deref(), Some("calendar" | "calendar-scale")) =>
            {
                if app.upcoming.disable_calendar() && app.tab == Tab::Schedule && app.browsing() {
                    app.reload(paths).await;
                }
            }
            Some(input) => {
                let manual = match &input {
                    Input::Key(k) => {
                        k.is("ctrl+r")
                            || (app.paused_at.is_some() && k.is("p") && app.focus().is_none())
                    }
                    Input::Event(Event::Action(a)) | Input::Msg(_, Event::Action(a)) => {
                        a.id == "main.nav.refresh"
                            || (app.paused_at.is_some() && a.id == "main.nav.pause")
                    }
                    _ => false,
                } && app.pending.is_none()
                    && app.dialog.is_none()
                    && app.picker.is_none();
                if manual {
                    update_indicator(&mut session, surface, "Refreshing…".into())?;
                }
                match app.handle(paths, input).await {
                    Ok(false) => break,
                    Err(e) => app.error = Some(format!("{e:#}")),
                    Ok(true) => (),
                }
                if manual {
                    update_indicator(&mut session, surface, app.update_label().0)?;
                    refresh = Instant::now() + REFRESH;
                }
            }
        }
        if let Some(text) = app.take_clipboard()
            && let Err(e) = session.write_raw(&super::osc52_clipboard(&text))
        {
            app.notice = Some((Tone::Error, format!("Clipboard copy failed: {e}")));
        }
    }
    session.close()?;
    Ok(())
}

// Avoid building a second full calendar just to change one status segment.
// Always restore the text before returning to the diff-based renderer.
fn update_indicator(session: &mut Session, surface: tern_sdk::Surface, text: String) -> Result<()> {
    use tern_sdk::wire::{Op, TextMode};
    session.send(
        surface,
        vec![Op::Text {
            id: "dock.health.updated".into(),
            mode: TextMode::Replace,
            text,
        }],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tern_sdk::Key;

    fn keyboard_hints(app: &Dashboard) -> Vec<(String, String)> {
        let view = app.view(180);
        view.regions()[1]
            .unwrap()
            .child_nodes()
            .iter()
            .flat_map(|row| row.child_nodes())
            .filter_map(|hint| {
                let [key, label] = hint.child_nodes() else {
                    return None;
                };
                (key.kind() == "kbd").then_some(())?;
                Some((
                    key.props()["keys"][0].as_str()?.to_owned(),
                    label.props()["text"].as_str()?.to_owned(),
                ))
            })
            .collect()
    }

    #[test]
    fn dashboard_tab_icon_only_appears_beside_the_narrow_tab_picker() {
        let app = Dashboard::default();
        for cols in [91, 92] {
            let doc = tern_sdk::reconcile::Doc::from_view(app.view(cols)).unwrap();
            let nav = doc.regions()[0]
                .as_ref()
                .unwrap()
                .children()
                .iter()
                .find(|node| node.id() == "main.nav")
                .unwrap();
            let controls = nav.children();
            if cols < 92 {
                assert_eq!(controls[0].kind(), "icon");
                assert_eq!(controls[1].id(), "main.nav.switch-tab");
            } else {
                assert_eq!(controls[0].id(), "main.nav.tabs");
                assert!(controls.iter().all(|node| node.kind() != "icon"));
            }
        }
    }

    #[tokio::test]
    async fn copying_a_loaded_report_queues_japanese_markdown_and_shows_a_success_toast() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(
            Some(dir.path().join("config.toml")),
            Some(dir.path().into()),
        )
        .unwrap();
        let mut app = Dashboard {
            tab: Tab::Insights,
            ..Default::default()
        };
        app.handle(&paths, Input::Key(Key::named("2")))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while app.reports.busy() && !app.reports.poll() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("daily report should finish loading");

        let click = |button| {
            Input::Event(Event::Action(tern_sdk::wire::Action {
                id: format!("main.body.report-summary.{button}"),
                act: "click".into(),
                ..Default::default()
            }))
        };
        app.handle(&paths, click("report-markdown")).await.unwrap();
        assert!(app.view(160).plain(160).contains("Copy Markdown"));
        app.handle(&paths, click("report-copy-markdown"))
            .await
            .unwrap();

        let markdown = app.take_clipboard().expect("a copy should be queued");
        assert!(markdown.starts_with("# reveil 日次レポート\n"));
        assert!(app.take_clipboard().is_none());
        let view = app.view(160);
        let toast = &view.regions()[2].unwrap().child_nodes()[0];
        assert_eq!(toast.kind(), "toast");
        assert_eq!(toast.props()["tone"], "success");
        assert_eq!(
            toast.props()["text"],
            "Copied Japanese Markdown to clipboard"
        );
    }

    #[test]
    fn open_layers_replace_background_keyboard_hints() {
        let mut app = Dashboard {
            searching: true,
            picker: Some(picker::Picker::default()),
            ..Default::default()
        };
        let check = |app: &Dashboard, expected: &[(&str, &str)]| {
            let hints = keyboard_hints(app);
            assert_eq!(
                hints
                    .iter()
                    .map(|(k, l)| (k.as_str(), l.as_str()))
                    .collect::<Vec<_>>(),
                expected
            );
        };
        check(
            &app,
            &[("↑↓", "Select"), ("enter", "Open"), ("esc", "Close")],
        );
        app.pending =
            Action::from_event("Enable", Some(&json!({"id":"build"})), None, false, false);
        check(&app, &[("ctrl+enter", "Confirm"), ("esc", "Cancel")]);
    }

    #[tokio::test]
    async fn run_shortcuts_advertise_and_confirm_only_available_actions() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(
            Some(dir.path().join("config.toml")),
            Some(dir.path().into()),
        )
        .unwrap();
        let mut app = Dashboard {
            status: json!({"runs":[]}),
            ..Default::default()
        };
        for (key, status, label) in [
            ("r", "failed", "Resume"),
            ("u", "failed", "Unblock task"),
            ("x", "working", "Interrupt"),
            ("x", "queued", "Cancel run"),
        ] {
            app.run = Some(json!({"run":{
                "id":"build-1", "task_id":"build", "status":status, "segment":0,
                "native_session":{}, "worktree":"/tmp/build"
            }}));
            assert!(
                keyboard_hints(&app)
                    .iter()
                    .any(|(k, l)| k == key && l == label)
            );

            app.handle(&paths, Input::Key(Key::named(key)))
                .await
                .unwrap();
            assert_eq!(app.pending.take().unwrap().label(), label);
        }

        for status in [json!({"runs":[]}), Value::Null] {
            app.status = status;
            assert!(!keyboard_hints(&app).iter().any(|(k, _)| k == "r"));
            app.handle(&paths, Input::Key(Key::named("r")))
                .await
                .unwrap();
            assert!(app.pending.is_none());
        }
        assert!(!keyboard_hints(&app).iter().any(|(k, _)| k == "x"));
        app.handle(&paths, Input::Key(Key::named("x")))
            .await
            .unwrap();
        assert!(app.pending.is_none());
    }

    fn click(id: &str) -> Input<()> {
        Input::Event(Event::Action(tern_sdk::wire::Action {
            id: id.into(),
            act: "click".into(),
            ..Default::default()
        }))
    }

    #[tokio::test]
    async fn test_notification_requires_online_and_confirming_its_own_sheet() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(
            Some(dir.path().join("config.toml")),
            Some(dir.path().to_path_buf()),
        )
        .unwrap();
        let mut app = Dashboard::default();
        let test_button = "main.browser.list.notification-delivery.end.test-notification";
        app.handle(&paths, click(test_button)).await.unwrap();
        assert!(app.pending.is_none());

        app.status = json!({"runs":[]});
        app.handle(&paths, click(test_button)).await.unwrap();
        let view = app.view(160);
        assert!(view.plain(160).contains("Send one sample notification"));
        drop(view);
        app.handle(&paths, click("main.nav.confirm")).await.unwrap();
        app.handle(&paths, Input::Key(Key::named("enter")))
            .await
            .unwrap();
        assert!(app.pending.is_some());

        app.handle(&paths, click("layer.confirm-sheet.foot.cancel"))
            .await
            .unwrap();
        assert!(app.pending.is_none());
        assert!(app.notice.is_none());
    }

    #[tokio::test]
    async fn cleanup_retries_only_the_inspected_target_and_refreshes_on_rejection() {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::UnixListener,
        };

        async fn reply(listener: &UnixListener, command: Value, body: Value) {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut line = String::new();
            stream.read_to_string(&mut line).await.unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["command"], command);
            let mut response = body;
            response["id"] = request["id"].clone();
            stream
                .write_all(format!("{response}\n").as_bytes())
                .await
                .unwrap();
        }

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(
            Some(dir.path().join("config.toml")),
            Some(dir.path().to_path_buf()),
        )
        .unwrap();
        let listener = UnixListener::bind(&paths.socket).unwrap();
        let first = json!({
            "id":"first.repo", "task_id":"first", "worktree":"/work/first", "retryable":true,
            "reason":"Cleanup failed"
        });
        let other = json!({
            "id":"other", "task_id":"other", "worktree":"/work/other", "retryable":true,
            "reason":"Cleanup failed"
        });
        let mut app = Dashboard {
            tab: Tab::Cleanup,
            ..Default::default()
        };
        let status = json!({"result":{"runs":[]}});
        let inspect = json!({"method":"cleanup_inspect", "run_id":"first.repo"});
        tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(
                async {
                    reply(&listener, json!({"method":"status"}), status.clone()).await;
                    reply(
                        &listener,
                        json!({"method":"cleanup_list"}),
                        json!({"result":[first, other]}),
                    )
                    .await;
                    reply(&listener, inspect.clone(), json!({"result":first})).await;
                },
                async {
                    app.reload(&paths).await;
                    assert_eq!(app.selected(), "first.repo");
                    app.handle(&paths, Input::Key(Key::named("enter")))
                        .await
                        .unwrap();
                    assert_eq!(app.cleanup.inspected().unwrap()["id"], "first.repo");
                },
            );
        })
        .await
        .unwrap();

        let retry = |key| {
            format!(
                "main.body.1.1.{}",
                operations::action_key(cleanup::RETRY, key)
            )
        };
        app.handle(&paths, click(&retry("other"))).await.unwrap();
        assert!(app.pending.is_none());
        app.handle(&paths, click(&retry("first.repo")))
            .await
            .unwrap();
        let view = app.view(160);
        assert!(
            view.plain(160)
                .contains("Retry cleanup of /work/first for first.repo?")
        );
        drop(view);

        tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(
                async {
                    reply(&listener, inspect, json!({"result":first})).await;
                    reply(
                        &listener,
                        json!({"method":"cleanup_retry", "run_id":"first.repo"}),
                        json!({"error":"Worktree ownership changed"}),
                    )
                    .await;
                    reply(&listener, json!({"method":"status"}), status).await;
                    reply(
                        &listener,
                        json!({"method":"cleanup_list"}),
                        json!({"result":[other]}),
                    )
                    .await;
                },
                async {
                    app.handle(&paths, click("layer.confirm-sheet.foot.confirm"))
                        .await
                        .unwrap();
                },
            );
        })
        .await
        .unwrap();
        let (tone, message) = app.notice.as_ref().unwrap();
        assert_eq!(*tone, Tone::Error);
        assert!(message.contains("Worktree ownership changed"));
        assert!(app.cleanup.inspected().is_none());
        assert_eq!(app.filter().selected, "other");
    }

    #[test]
    fn run_inspector_shows_waiting_reason_and_clickable_pull_request() {
        let reason = "Waiting for the shared GPU";
        let url = "https://github.com/example/repo/pull/42";
        let mut app = Dashboard {
            tab: Tab::Runs,
            status: json!({"runs":[{
                "id":"build-1", "task_id":"build", "status":"queued",
                "waiting":[{"kind":"usage", "reason":reason}],
                "artifacts":[url]
            }]}),
            ..Default::default()
        };
        app.move_by(0);

        let view = app.view(180);
        fn child<'a>(nodes: &'a [tern_sdk::Node<()>], key: &str) -> &'a tern_sdk::Node<()> {
            nodes
                .iter()
                .find(|node| node.props().get("key").and_then(Value::as_str) == Some(key))
                .unwrap()
        }
        let main = view.regions()[0].unwrap();
        let browser = child(main.child_nodes(), "browser");
        let inspector = child(browser.child_nodes(), "inspector");
        let text = inspector.to_json().to_string();
        assert!(text.contains(reason) && text.contains("Usage low"));
        assert!(
            inspector
                .child_nodes()
                .iter()
                .flat_map(|row| row.child_nodes())
                .filter_map(|node| node.props().get("spans"))
                .any(|spans| spans[0]["t"] == "#42" && spans[0]["href"] == url)
        );
    }

    #[test]
    fn manual_pr_review_shows_the_reason_and_check_in_the_inspector() {
        let mut app = Dashboard {
            tab: Tab::Overview,
            status: json!({"runs":[{
                "id":"build-1", "task_id":"build", "status":"attention",
                "finished_at":"2026-12-13T11:55:00Z",
                "pr_check":{
                    "state":"manual", "reason":"Multiple pull requests",
                    "checked_at":"2026-12-13T11:59:00Z"
                },
                "artifacts":["https://github.com/example/repo/pull/42", "https://github.com/example/repo/pull/43"]
            }]}),
            ..Default::default()
        };
        app.move_by(0);
        let text = app.view(180).plain(180);
        assert!(
            text.contains("Multiple pull requests") && text.contains("Last PR check"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn wide_selection_survives_resize_and_quick_open_preserves_the_filter() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(
            Some(dir.path().join("config.toml")),
            Some(dir.path().into()),
        )
        .unwrap();
        std::fs::write(
            &paths.config,
            r#"
[tasks.first]
repo = "/tmp"
base_branch = "main"
prompt = "One"
enabled = false
dtstart = "2026-01-01T09:00:00"
rrule = "FREQ=DAILY"
[tasks."second.task"]
repo = "/tmp"
base_branch = "main"
prompt = "Two"
enabled = false
dtstart = "2026-01-01T09:00:00"
rrule = "FREQ=DAILY"
"#,
        )
        .unwrap();
        let mut app = Dashboard {
            tab: Tab::Tasks,
            ..Default::default()
        };
        app.reload(&paths).await;
        app.prepare_inspector(&paths, 160);
        let select = || {
            Input::Event(Event::Select(tern_sdk::wire::Select {
                id: "main.browser.list.tasks".into(),
                item: "second.task".into(),
                ..Default::default()
            }))
        };
        app.handle(&paths, select()).await.unwrap();
        app.prepare_inspector(&paths, 160);
        assert_eq!(app.selected(), "second.task");
        assert!(app.browsing());
        app.handle(&paths, Input::Key(Key::named("/")))
            .await
            .unwrap();
        assert_eq!(app.focus(), Some(SPLIT_SEARCH));
        app.prepare_inspector(&paths, 72);
        assert_eq!(app.focus(), Some(SEARCH));
        app.handle(
            &paths,
            Input::Key(Key {
                text: Some("second".into()),
                ..Key::named("paste")
            }),
        )
        .await
        .unwrap();
        app.handle(
            &paths,
            Input::Event(Event::Action(tern_sdk::wire::Action {
                id: "main.nav.jump".into(),
                act: "click".into(),
                ..Default::default()
            })),
        )
        .await
        .unwrap();
        app.handle(
            &paths,
            Input::Key(Key {
                text: Some("first".into()),
                ..Key::named("paste")
            }),
        )
        .await
        .unwrap();
        app.handle(&paths, Input::Key(Key::named("enter")))
            .await
            .unwrap();
        assert_eq!(app.task.as_ref().unwrap().value["task"]["id"], "first");
        app.handle(&paths, Input::Key(Key::named("escape")))
            .await
            .unwrap();
        assert_eq!(app.filter().text(), "second");
        assert_eq!(app.selected(), "second.task");
        app.handle(&paths, Input::Key(Key::named("enter")))
            .await
            .unwrap();
        assert_eq!(
            app.task.as_ref().unwrap().value["task"]["id"],
            "second.task"
        );

        app.run = Some(json!({"run":{"id":"first-1","task_id":"first","status":"success"}}));
        app.handle(
            &paths,
            Input::Event(Event::Action(tern_sdk::wire::Action {
                id: "main.body.run-identity.end.jump-task-first".into(),
                act: "click".into(),
                ..Default::default()
            })),
        )
        .await
        .unwrap();
        assert!(app.run.is_none());
        assert_eq!(app.task.unwrap().value["task"]["id"], "first");
    }

    #[tokio::test]
    async fn escape_finishes_search_and_only_reset_clears_the_list() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(
            Some(dir.path().join("config.toml")),
            Some(dir.path().into()),
        )
        .unwrap();
        let mut app = Dashboard {
            tab: Tab::Tasks,
            searching: true,
            notice: Some((Tone::Warning, "Old feedback".into())),
            ..Default::default()
        };
        app.handle(
            &paths,
            Input::Key(Key {
                text: Some("build".into()),
                ..Key::named("paste")
            }),
        )
        .await
        .unwrap();
        let filter = app.filter_mut();
        filter.status = "Enabled".into();
        filter.repo = "/work/build".into();
        filter.action = ActionFilter::NeedsAction;
        app.tasks.set_constraint_filter("locked");
        assert!(app.view(150).plain(150).contains("Reset"));

        for _ in 0..2 {
            assert!(
                app.handle(&paths, Input::Key(Key::named("escape")))
                    .await
                    .unwrap()
            );
            assert!(!app.searching);
            assert_eq!(app.filter().text(), "build");
            assert_eq!(app.filter().status, "Enabled");
            assert_eq!(app.filter().repo, "/work/build");
            assert!(app.filter().action == ActionFilter::NeedsAction);
            assert_eq!(app.tasks.constraint_filter(), "locked");
        }
        app.handle(
            &paths,
            Input::Event(Event::Action(tern_sdk::wire::Action {
                id: "main.body.filters.reset-filters".into(),
                act: "click".into(),
                ..Default::default()
            })),
        )
        .await
        .unwrap();
        assert!(app.filter().text().is_empty());
        assert!(app.filter().status.is_empty());
        assert!(app.filter().repo.is_empty());
        assert!(app.filter().action == ActionFilter::All);
        assert!(app.tasks.constraint_filter().is_empty());
        assert!(app.notice.is_none());
        assert!(
            !app.handle(&paths, Input::Key(Key::named("q")))
                .await
                .unwrap()
        );
    }

    fn click_control(key: &str) -> Input<()> {
        Input::Event(Event::Action(tern_sdk::wire::Action {
            id: format!("main.body.{key}"),
            act: "click".into(),
            ..Default::default()
        }))
    }

    #[tokio::test]
    async fn loaded_counts_keep_their_rows_and_back_restores_the_previous_search() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(
            Some(dir.path().join("config.toml")),
            Some(dir.path().into()),
        )
        .unwrap();
        let mut app = Dashboard {
            tab: Tab::History,
            history: json!([
                {"id":"original","status":"success","task_id":"build"},
                {"id":"error","status":"failed","task_id":"lint"},
                {"id":"slow","status":"timed_out","task_id":"tests"},
                {"id":"miss","status":"missed","task_id":"deploy"}
            ]),
            ..Default::default()
        };
        app.filter_mut().set_text("build");
        app.move_by(0);
        assert_eq!(app.selected(), "original");
        app.handle(&paths, click_control("summary-history-failures"))
            .await
            .unwrap();
        app.tick(&paths).await;
        let ids = lists::visible_runs(app.runs(), app.filter())
            .map(|r| r["id"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["error", "slow"]);
        app.handle(&paths, Input::Key(Key::named("escape")))
            .await
            .unwrap();
        assert_eq!(app.filter().text(), "build");
        assert_eq!(app.selected(), "original");
        assert!(!app.filter().statuses.is_active());
        assert_eq!(app.runs().len(), 4);
    }

    #[tokio::test]
    async fn overview_links_borrow_the_target_without_overwriting_its_view() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(
            Some(dir.path().join("config.toml")),
            Some(dir.path().into()),
        )
        .unwrap();
        std::fs::write(&paths.config, "").unwrap();
        let mut app = Dashboard {
            status: json!({"runs": [
                {"id":"r1","task_id":"lint","status":"failed"},
                {"id":"r2","task_id":"test","status":"working"}
            ]}),
            paused_at: Some(Utc::now()),
            ..Default::default()
        };
        app.filters[Tab::Runs as usize].set_text("test");
        app.filters[Tab::Runs as usize].repo = "/work/tests".into();
        app.filter_mut().set_text("lint");
        app.move_by(0);
        app.handle(&paths, click_control("all-attention"))
            .await
            .unwrap();
        assert!(app.tab == Tab::Runs);
        assert_eq!(app.selected(), "r1");
        assert!(app.filter().action == ActionFilter::NeedsAction);
        app.handle(&paths, click_control("back")).await.unwrap();
        assert!(app.tab == Tab::Overview);
        assert_eq!(app.filter().text(), "lint");
        assert_eq!(app.selected(), "r1");
        assert_eq!(app.filters[Tab::Runs as usize].repo, "/work/tests");
        assert_eq!(app.filters[Tab::Runs as usize].text(), "test");

        app.upcoming.enable_calendar();
        app.upcoming.key(&Key::named("v"));
        app.upcoming
            .calendar_mut()
            .unwrap()
            .filters
            .set_text("deploy");
        app.handle(&paths, click_control("all-schedule"))
            .await
            .unwrap();
        assert!(app.tab == Tab::Schedule);
        assert_eq!(app.upcoming.mode_key(), "schedule");
        assert!(app.filter().text().is_empty());
        app.navigate(&paths, Tab::Schedule).await;
        assert!(app.upcoming.calendar().is_some());
        assert_eq!(app.filter().text(), "deploy");
    }

    #[tokio::test]
    async fn full_task_history_can_open_over_an_existing_history_page_and_return() {
        use crate::{
            model::RunStatus,
            store::{Store, timeline::testing::run},
        };
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(
            Some(dir.path().join("config.toml")),
            Some(dir.path().into()),
        )
        .unwrap();
        std::fs::write(
            &paths.config,
            r#"
[tasks.build]
repo = "/tmp"
base_branch = "main"
enabled = false
prompt = "Check"
dtstart = "2026-01-01T09:00:00"
rrule = "FREQ=DAILY"
"#,
        )
        .unwrap();
        let mut store = Store::open(&paths.database).unwrap();
        let at = "2026-11-30T02:00:00Z".parse().unwrap();
        for id in ["build", "other"] {
            store
                .save(&run(id, id, at, RunStatus::Success), "finished")
                .unwrap();
        }
        let mut app = Dashboard {
            tab: Tab::History,
            ..Default::default()
        };
        app.filter_mut().set_text("other");
        app.reload(&paths).await;
        assert_eq!(app.selected(), "other");
        app.show_task(&paths, "build", None).await.unwrap();
        app.handle(&paths, click_control("task-history"))
            .await
            .unwrap();
        assert_eq!(app.selected(), "build");
        assert_eq!(app.runs().len(), 1);
        app.handle(&paths, click_control("clear-history-task"))
            .await
            .unwrap();
        assert_eq!(app.runs().len(), 2);
        app.handle(&paths, click_control("back")).await.unwrap();
        assert_eq!(app.task.as_ref().unwrap().value["task"]["id"], "build");
        app.handle(&paths, click_control("back")).await.unwrap();
        assert_eq!(app.filter().text(), "other");
        assert_eq!(app.selected(), "other");
    }

    #[tokio::test]
    async fn pausing_freezes_automatic_reads_but_allows_manual_refresh_and_typing() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(
            Some(dir.path().join("config.toml")),
            Some(dir.path().into()),
        )
        .unwrap();
        let mut app = Dashboard {
            tab: Tab::History,
            updated: Some(Local::now() - chrono::TimeDelta::minutes(3)),
            history: json!([{"id":"old"}]),
            ..Default::default()
        };
        assert!(app.update_label().0.starts_with("Stale"));
        app.handle(&paths, Input::Key(Key::named("p")))
            .await
            .unwrap();
        app.tick(&paths).await;
        assert_eq!(app.runs()[0]["id"], "old");
        assert!(app.update_label().0.starts_with("Paused"));
        app.handle(&paths, click_control("refresh")).await.unwrap();
        assert!(app.runs().is_empty());
        assert!(app.paused_at.is_some());
        app.handle(&paths, Input::Key(Key::named("/")))
            .await
            .unwrap();
        for text in ["p", "?"] {
            app.handle(
                &paths,
                Input::Key(Key {
                    text: Some(text.into()),
                    ..Key::named(text)
                }),
            )
            .await
            .unwrap();
        }
        assert_eq!(app.filter().text(), "p?");
        assert!(app.dialog.is_none());
        app.handle(&paths, Input::Key(Key::named("escape")))
            .await
            .unwrap();
        app.handle(&paths, Input::Key(Key::named("?")))
            .await
            .unwrap();
        assert!(app.view(160).plain(160).contains("Keyboard shortcuts"));
        app.handle(&paths, Input::Key(Key::named("escape")))
            .await
            .unwrap();
        app.handle(&paths, Input::Key(Key::named("p")))
            .await
            .unwrap();
        assert!(app.paused_at.is_none());
        assert!(app.update_label().0.starts_with("Updated"));
    }

    #[tokio::test]
    async fn named_views_survive_restart_and_match_full_repo_paths_without_crossing_tabs() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(
            Some(dir.path().join("config.toml")),
            Some(dir.path().into()),
        )
        .unwrap();
        let config = ["one", "two"]
            .map(|root| {
                format!(
                    r#"
[tasks.build_{root}]
repo = "/tmp/{root}/org/check"
base_branch = "main"
enabled = false
prompt = "Check"
dtstart = "2026-01-01T09:00:00"
rrule = "FREQ=DAILY"
"#
                )
            })
            .join("");
        std::fs::write(&paths.config, config).unwrap();
        let mut app = Dashboard {
            tab: Tab::Tasks,
            ..Default::default()
        };
        app.reload(&paths).await;
        app.filter_mut().set_text("build");
        app.filter_mut().repo = "/tmp/two/org/check".into();
        app.filter_mut().status = "Disabled".into();
        app.tasks.column = "task".into();
        app.tasks.descending = true;
        app.handle(&paths, click_control("saved-views"))
            .await
            .unwrap();
        app.handle(
            &paths,
            Input::Key(Key {
                text: Some("確認用".into()),
                ..Key::named("paste")
            }),
        )
        .await
        .unwrap();
        app.handle(&paths, click_control("views-save"))
            .await
            .unwrap();

        let mut app = Dashboard::default();
        app.load_settings(&paths);
        app.handle(&paths, click_control("saved-views"))
            .await
            .unwrap();
        assert!(!app.view(160).plain(160).contains("確認用"));
        app.handle(&paths, click_control("views-close"))
            .await
            .unwrap();
        app.navigate(&paths, Tab::Tasks).await;
        app.handle(&paths, click_control("saved-views"))
            .await
            .unwrap();
        app.handle(&paths, click_control("views-open-0"))
            .await
            .unwrap();
        assert_eq!(app.selected(), "build_two");
        assert_eq!(app.tasks.visible(app.filter()).len(), 1);
        assert_eq!(app.filter().text(), "build");
        assert_eq!(app.filter().status, "Disabled");
        assert_eq!(app.tasks.column, "task");
        assert!(app.tasks.descending);

        app.handle(&paths, click_control("saved-views"))
            .await
            .unwrap();
        app.handle(&paths, click_control("views-remove-0"))
            .await
            .unwrap();
        app.handle(&paths, click_control("views-confirm"))
            .await
            .unwrap();
        app.handle(&paths, click_control("views-close"))
            .await
            .unwrap();
        app.filter_mut().clear();
        app.load_settings(&paths);
        app.handle(&paths, click_control("saved-views"))
            .await
            .unwrap();
        app.handle(&paths, click_control("views-open-0"))
            .await
            .unwrap();
        assert!(app.filter().text().is_empty());
    }

    #[tokio::test]
    async fn escape_closes_open_more_actions_menu_without_leaving_detail() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(
            Some(dir.path().join("config.toml")),
            Some(dir.path().into()),
        )
        .unwrap();
        let mut app = Dashboard {
            task: Some(TaskDetail {
                value: json!({"task":{"id":"build","enabled":true}}),
                next_run: detail::NextRun::default(),
                occurrence: None,
                selected: String::new(),
            }),
            ..Default::default()
        };
        app.handle(
            &paths,
            Input::Event(Event::Toggle(tern_sdk::wire::Toggle {
                id: "dock.0.more-actions".into(),
                open: Some(true),
                ..Default::default()
            })),
        )
        .await
        .unwrap();
        assert!(app.more_menu_open);

        assert!(
            app.handle(&paths, Input::Key(Key::named("escape")))
                .await
                .unwrap()
        );
        assert!(!app.more_menu_open);
        assert!(app.task.is_some());
    }

    #[tokio::test]
    async fn blocked_manual_run_offers_the_blocker_instead_of_confirmation() {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::UnixListener,
        };
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(
            Some(dir.path().join("config.toml")),
            Some(dir.path().into()),
        )
        .unwrap();
        let listener = UnixListener::bind(&paths.socket).unwrap();
        let mut app = Dashboard {
            status: json!({"runs":[]}),
            task: Some(TaskDetail {
                value: json!({"task":{"id":"build","enabled":true}}),
                next_run: detail::NextRun::default(),
                occurrence: None,
                selected: String::new(),
            }),
            ..Default::default()
        };
        for blocked in [true, false] {
            let daemon = async {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut line = String::new();
                stream.read_to_string(&mut line).await.unwrap();
                let req: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(
                    req["command"],
                    json!({"method":"run_preview","task_id":"build"})
                );
                let response = if blocked {
                    json!({"id":req["id"],"error":"Task is locked","blocking_run_id":"build.1"})
                } else {
                    json!({"id":req["id"],"result":{"would_enqueue":true,"repo":"/work/checked","resources":["gpu"],"timeout_secs":1800}})
                };
                stream
                    .write_all(format!("{response}\n").as_bytes())
                    .await
                    .unwrap();
            };
            let (_, result) = tokio::join!(daemon, app.handle(&paths, Input::Key(Key::named("r"))));
            result.unwrap();
            let view = app.view(150);
            if blocked {
                assert!(view.regions()[2].is_none());
                let dock = view.regions()[1].unwrap();
                let text = dock.to_json().to_string();
                assert!(text.contains("Task is locked"));
                assert!(!text.contains("run --dry-run"));
                assert!(dock.child_nodes().iter().any(|row| {
                    row.kind() == "row"
                        && row.child_nodes().iter().any(|node| {
                            node.kind() == "button"
                                && node.props().get("key").and_then(Value::as_str)
                                    == Some("jump-run-build.1")
                        })
                }));
            } else {
                let sheet = view.regions()[2].unwrap().to_json().to_string();
                assert!(sheet.contains("/work/checked") && sheet.contains("gpu"));
                assert!(
                    view.plain(150)
                        .lines()
                        .any(|line| line.split_whitespace().eq(["Timeout", "30m"]))
                );
                app.handle(&paths, Input::Key(Key::named("escape")))
                    .await
                    .unwrap();
                assert!(app.pending.is_none() && app.preview.is_none());
            }
        }
    }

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
    async fn calendar_opens_the_original_run_or_occurrence_and_returns_to_the_selection() {
        use crate::store::{Store, timeline::testing::launched};
        use chrono::{TimeDelta, TimeZone};
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(
            Some(dir.path().join("config.toml")),
            Some(dir.path().into()),
        )
        .unwrap();
        let now = Local
            .with_ymd_and_hms(2026, 12, 9, 10, 0, 0)
            .unwrap()
            .to_utc();
        std::fs::write(
            &paths.config,
            format!(
                r#"
[tasks.daily]
repo = "/tmp"
base_branch = "main"
enabled = true
timezone = "UTC"
prompt = "Check"
dtstart = "{}"
rrule = "FREQ=DAILY"
"#,
                (now + TimeDelta::hours(1)).format("%Y-%m-%dT%H:%M:%S")
            ),
        )
        .unwrap();
        let run = launched("earlier", "daily", now - TimeDelta::hours(2), 1800);
        Store::open(&paths.database)
            .unwrap()
            .save(&run, "finished")
            .unwrap();
        let mut app = Dashboard {
            tab: Tab::Schedule,
            ..Default::default()
        };
        app.upcoming.enable_calendar();
        let (config, overrides) = cli::task_data(&paths).unwrap();
        app.upcoming.key(&Key::named("v"));
        app.upcoming.reload(&paths, &config, &overrides, now);
        app.move_by(0);
        assert!(!app.split(200));
        let plan = app.selected().to_owned();
        app.handle(&paths, Input::Key(Key::named("enter")))
            .await
            .unwrap();
        assert_eq!(
            app.task.as_ref().unwrap().occurrence,
            Some(now + TimeDelta::hours(1))
        );
        app.handle(&paths, Input::Key(Key::named("escape")))
            .await
            .unwrap();
        // Reapply the fixed clock after navigating back from the live dashboard.
        app.upcoming.reload(&paths, &config, &overrides, now);
        app.move_by(0);
        assert_eq!(app.selected(), plan);
        app.move_by(-1);
        let saved = app.selected().to_owned();
        app.move_by(1);
        app.handle(
            &paths,
            Input::Event(Event::Action(tern_sdk::wire::Action {
                act: format!("calendar-open:{saved}"),
                ..Default::default()
            })),
        )
        .await
        .unwrap();
        assert_eq!(app.run.as_ref().unwrap()["run"]["id"], "earlier");
        assert_eq!(app.selected(), saved);
    }

    #[tokio::test]
    async fn schedule_previews_the_selected_occurrence_and_keeps_search_across_empty_results() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(
            Some(dir.path().join("config.toml")),
            Some(dir.path().into()),
        )
        .unwrap();
        std::fs::write(
            &paths.config,
            r#"
[tasks.daily]
repo = "/tmp"
base_branch = "main"
enabled = true
prompt = "Check"
dtstart = "2026-01-01T09:00:00"
rrule = "FREQ=DAILY"
"#,
        )
        .unwrap();
        let mut app = Dashboard {
            tab: Tab::Schedule,
            ..Default::default()
        };
        app.reload(&paths).await;
        app.prepare_inspector(&paths, 120);
        let (id, at) = app
            .upcoming
            .visible(app.filter())
            .nth(1)
            .map(|row| (row.id.clone(), row.at))
            .unwrap();
        let select = |table: &str| {
            Input::Event(Event::Select(tern_sdk::wire::Select {
                id: table.into(),
                item: id.clone(),
                ..Default::default()
            }))
        };
        app.handle(&paths, select("main.browser.list.upcoming"))
            .await
            .unwrap();
        app.prepare_inspector(&paths, 120);
        assert!(app.browsing());
        assert_eq!(app.selected(), id);
        assert!(app.view(120).plain(120).contains("Selected occurrence"));
        app.handle(&paths, Input::Key(Key::named("enter")))
            .await
            .unwrap();
        assert_eq!(app.task.as_ref().unwrap().occurrence, Some(at));
        app.handle(&paths, Input::Key(Key::named("escape")))
            .await
            .unwrap();
        app.handle(&paths, Input::Key(Key::named("/")))
            .await
            .unwrap();
        assert_eq!(app.focus(), Some(SPLIT_SEARCH));
        app.handle(
            &paths,
            Input::Key(Key {
                text: Some("absent".into()),
                ..Key::named("paste")
            }),
        )
        .await
        .unwrap();
        assert_eq!(app.selected(), "");
        assert_eq!(app.focus(), Some(SPLIT_SEARCH));
        app.handle(
            &paths,
            Input::Key(Key {
                ctrl: true,
                ..Key::named("u")
            }),
        )
        .await
        .unwrap();
        assert_eq!(app.focus(), Some(SPLIT_SEARCH));
        app.handle(&paths, Input::Key(Key::named("escape")))
            .await
            .unwrap();
        app.prepare_inspector(&paths, 119);
        app.handle(&paths, select("main.body.upcoming"))
            .await
            .unwrap();
        assert_eq!(app.task.as_ref().unwrap().occurrence, Some(at));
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
        let view = app.view(200);
        let text = view.regions()[2].unwrap().to_json().to_string();
        assert!(text.contains("Disable report?") && text.contains("Task memory is kept"));
        assert!(text.contains("Follow-ups: ci:42, issue:17"));
        app.handle(&paths, Input::Key(Key::named("escape")))
            .await
            .unwrap();
        assert!(app.view(200).regions()[2].is_none());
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
            .find(|node| node.id() == "main.body")
            .unwrap()
            .children()
            .iter()
            .find(|node| node.id() == "main.body.memory")
            .unwrap()
            .children()
            .iter()
            .flat_map(|row| row.children())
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
        let view = app.view(180);
        let text = view.regions()[2].unwrap().to_json().to_string();
        assert!(text.contains("Clear task memory for report?") && text.contains("Clear memory"));

        app.handle(&paths, Input::Key(Key::named("escape")))
            .await
            .unwrap();
        let view = app.view(180);
        assert!(view.regions()[2].is_none() && view.plain(180).contains("Wait for CI"));

        app.status = Value::Null;
        app.handle(&paths, clear()).await.unwrap();
        let view = app.view(180);
        assert!(view.regions()[2].is_none() && view.plain(180).contains("Wait for CI"));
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
        let (groups, preview) = screen.split_once("Recent outcomes").unwrap();
        let (_, cards) = groups.rsplit_once("Needs action").unwrap();
        let (actions, merge_group) = cards.split_once("Waiting for merge").unwrap();
        assert!(actions.contains("[PR closed]"));
        assert!(actions.contains("#42") && !actions.contains("[Waiting for merge]"));
        assert!(
            merge_group.contains("[Waiting for merge]") && !merge_group.contains("[PR closed]")
        );
        assert!(preview.contains("[PR closed]") && !preview.contains("[Waiting for merge]"));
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
        app.filter_mut().action = ActionFilter::NeedsAction;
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
        app.filter_mut().statuses =
            super::super::facets::StatusFilter::from_key("working").unwrap();
        app.move_by(0);
        assert_eq!(app.selected(), "");
    }
}
