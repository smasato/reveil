//! Read dashboard data without lending the worker any UI state.

use super::{
    ANALYSIS_REFRESH, Action, Dashboard, Overview, Paths, Tab, TaskDetail, Tasks, cleanup, cli,
    dashboard_config, detail, field, history, operations, run_detail,
};
use crate::{
    cli::tern::freshness::Reported,
    config::Config,
    ipc,
    model::{Command, CommandError, ModelSettings, Override},
};
use chrono::{DateTime, Local, Utc};
use eyre::{Result, eyre};
use serde_json::Value;
use std::{collections::BTreeMap, future::Future, time::Instant};
use tern_sdk::{Waker, ui::Tone};
use tokio::{sync::oneshot, task::JoinHandle};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Automatic,
    Refresh,
    History,
    Open,
    Preview,
}

impl Kind {
    fn is_refresh(self) -> bool {
        matches!(self, Self::Automatic | Self::Refresh | Self::History)
    }
}

struct Work {
    kind: Kind,
    task: JoinHandle<()>,
    reply: oneshot::Receiver<Result<Update>>,
}

impl Drop for Work {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Default)]
pub(super) struct Reads {
    wake: Option<Waker>,
    work: Option<Work>,
    sequence: u64,
}

impl Reads {
    pub(super) fn set_waker(&mut self, wake: Option<Waker>) {
        self.wake = wake;
    }

    pub(super) fn needs_polling(&self, writing: bool) -> bool {
        (self.work.is_some() || writing) && self.wake.is_none()
    }

    pub(super) fn checking(&self) -> bool {
        self.work
            .as_ref()
            .is_some_and(|work| work.kind == Kind::Preview)
    }

    pub(super) fn cancel_preview(&mut self) -> bool {
        if self.checking() {
            self.cancel();
            return true;
        }
        false
    }

    pub(super) fn label(&self) -> Option<&'static str> {
        Some(match self.work.as_ref()?.kind {
            Kind::Automatic | Kind::Refresh | Kind::History => "Refreshing…",
            Kind::Open => "Loading…",
            Kind::Preview => "Checking…",
        })
    }

    pub(super) fn sequence(&self) -> u64 {
        self.sequence
    }

    pub(super) fn cancel(&mut self) {
        self.work = None;
    }

    pub(super) fn cancel_automatic(&mut self) {
        if self
            .work
            .as_ref()
            .is_some_and(|work| work.kind == Kind::Automatic)
        {
            self.cancel();
        }
    }

    pub(super) fn cancel_target(&mut self) {
        if self
            .work
            .as_ref()
            .is_some_and(|work| matches!(work.kind, Kind::Open | Kind::Preview))
        {
            self.cancel();
        }
    }

    pub(super) fn spawn<T: Send + 'static>(
        &self,
        job: impl Future<Output = T> + Send + 'static,
    ) -> (JoinHandle<()>, oneshot::Receiver<T>) {
        let (send, reply) = oneshot::channel();
        let wake = self.wake.clone();
        let task = tokio::spawn(async move {
            let result = job.await;
            if send.send(result).is_ok()
                && let Some(wake) = wake
            {
                wake.wake();
            }
        });
        (task, reply)
    }

    fn start<F>(
        &mut self,
        paths: &Paths,
        kind: Kind,
        load: impl FnOnce(Paths) -> F + Send + 'static,
    ) where
        F: Future<Output = Result<Update>> + Send + 'static,
    {
        self.cancel();
        let (task, reply) = self.spawn(load(paths.clone()));
        self.sequence += 1;
        self.work = Some(Work { kind, task, reply });
    }

    fn poll(&mut self) -> Option<(Kind, Result<Update>)> {
        let work = self.work.as_mut()?;
        let result = match work.reply.try_recv() {
            Ok(result) => result,
            Err(oneshot::error::TryRecvError::Empty) => return None,
            Err(oneshot::error::TryRecvError::Closed) => {
                Err(eyre!("Background read ended unexpectedly"))
            }
        };
        let kind = work.kind;
        self.cancel();
        Some((kind, result))
    }
}

enum Status {
    Online(Value, DateTime<Local>),
    Offline,
    Unavailable(String),
}

impl Status {
    async fn load(paths: &Paths, include_freshness_inputs: bool) -> Self {
        let result = if include_freshness_inputs {
            ipc::status_with_freshness_inputs(paths).await
        } else {
            ipc::call_opt(paths, Command::Status).await
        };
        match result {
            Ok(Some(mut status)) => {
                operations::hide_brief_observation(&mut status, Utc::now());
                Self::Online(status, Local::now())
            }
            Ok(None) => Self::Offline,
            Err(error) => Self::Unavailable(format!("Daemon unavailable: {error:#}")),
        }
    }

    fn freshness(&self, paths: &Paths) -> Option<Reported<'_>> {
        match self {
            Self::Online(status, _) => Reported::from_status(paths, status),
            Self::Offline | Self::Unavailable(_) => None,
        }
    }
}

enum Page {
    Overview { cached: bool, had_daemon: bool },
    Tasks,
    Schedule,
    Runs,
    History(Option<Box<history::Request>>),
    Cleanup,
    Locks,
    Analytics,
    Report,
    Task(String),
    Run(run_detail::TimelineRead),
}

enum LoadedPage {
    Overview(Option<Overview>),
    Tasks(Tasks),
    Schedule(Box<Config>, BTreeMap<String, Override>),
    Runs,
    History(Option<history::Update>),
    Cleanup(Vec<Value>),
    Locks(Option<Value>),
    Analytics,
    Report,
    Task(Value),
    Run(Box<run_detail::TimelineUpdate>),
}

impl Page {
    fn capture(app: &Dashboard) -> Result<Self> {
        Ok(if let Some(run) = &app.run {
            Self::Run(app.timeline.refresh_request(run)?)
        } else if let Some(task) = &app.task {
            Self::Task(field(&task.value["task"], "id"))
        } else {
            match app.tab {
                Tab::Overview => Self::Overview {
                    cached: app.updated.is_some(),
                    had_daemon: !app.status.is_null(),
                },
                Tab::Tasks => Self::Tasks,
                Tab::Schedule => Self::Schedule,
                Tab::Runs => Self::Runs,
                Tab::Insights if app.insight_task.is_some() => {
                    Self::History(app.history_refresh().map(Box::new))
                }
                Tab::Insights if app.reports.analytics() => Self::Analytics,
                Tab::Insights => Self::Report,
                Tab::Cleanup => Self::Cleanup,
                Tab::Locks => Self::Locks,
                Tab::History => Self::History(app.history_refresh().map(Box::new)),
            }
        })
    }

    async fn load(self, paths: &Paths, status: &Status) -> Result<LoadedPage> {
        Ok(match self {
            Self::Overview { cached, had_daemon } => {
                let data = match status {
                    Status::Online(value, _) => Some(value),
                    // A local-only dashboard still reads task configuration offline.
                    Status::Offline if !had_daemon => Some(&Value::Null),
                    _ if cached => None,
                    _ => Some(&Value::Null),
                };
                LoadedPage::Overview(data.map(|data| Overview::load(paths, data, Utc::now())))
            }
            Self::Tasks => {
                let (config, _) = dashboard_config(paths)?;
                let overrides = cli::task_overrides(paths, &config);
                let rows =
                    cli::task_rows(config.tasks, &overrides, |path| path.display().to_string());
                let mut tasks = Tasks::default();
                tasks.load(rows, paths, status.freshness(paths))?;
                LoadedPage::Tasks(tasks)
            }
            Self::Schedule => {
                let (config, _) = dashboard_config(paths)?;
                let overrides = cli::task_overrides(paths, &config);
                LoadedPage::Schedule(Box::new(config), overrides)
            }
            Self::Runs => LoadedPage::Runs,
            Self::History(read) => LoadedPage::History(match read {
                Some(read) => Some(read.load(paths).await?),
                None => None,
            }),
            Self::Cleanup => LoadedPage::Cleanup(cleanup::inventory(paths).await?),
            Self::Locks => LoadedPage::Locks(if matches!(status, Status::Online(..)) {
                Some(ipc::call(paths, Command::LockList).await?)
            } else {
                None
            }),
            Self::Analytics => LoadedPage::Analytics,
            Self::Report => LoadedPage::Report,
            Self::Task(id) => LoadedPage::Task(
                detail::load_dashboard(
                    paths,
                    &id,
                    matches!(status, Status::Online(..)),
                    status.freshness(paths),
                )
                .await?,
            ),
            Self::Run(read) => LoadedPage::Run(Box::new(read.load(paths).await?)),
        })
    }
}

pub(super) enum Open {
    Task(String, Option<DateTime<Utc>>),
    Run(String),
    Adjacent(String),
    Cleanup(String),
}

enum Opened {
    Task(Value, Option<DateTime<Utc>>),
    Run {
        value: Value,
        timeline: Box<run_detail::Timeline>,
        adjacent: bool,
    },
    Cleanup(String, Value),
}

struct Snapshot {
    status: Status,
    page: Option<Result<LoadedPage>>,
    usage: bool,
}

enum Preview {
    Ready(Action),
    Blocked(String, Option<String>),
}

enum Update {
    Refresh(Snapshot),
    Open(Opened, Option<String>),
    History(history::Update),
    Timeline(Box<run_detail::TimelineUpdate>),
    Preview(Preview),
}

impl Dashboard {
    pub(super) fn online(&self) -> bool {
        !self.offline && self.status_error.is_none() && !self.status.is_null()
    }

    pub(super) fn tick(&mut self, paths: &Paths) -> bool {
        if self.paused_at.is_some()
            || self.dialog.is_some()
            || self.pending.is_some()
            || self.conflict.is_some()
            || self.mutation.is_some()
            || self.picker.is_some()
            || self.reads.work.is_some()
        {
            return false;
        }
        // The common status can move without replacing a paged or reporting snapshot.
        let reports = self.reports_open();
        let forecast = self.browsing() && self.tab == Tab::Schedule && !self.upcoming.searchable();
        let status_only = self.reading_older()
            || (reports && !self.reports.analytics())
            || ((reports || forecast)
                && self
                    .last_analysis
                    .is_some_and(|t| t.elapsed() < ANALYSIS_REFRESH));
        if status_only {
            let usage = reports && self.reports.analytics();
            self.reads
                .start(paths, Kind::Automatic, move |paths| async move {
                    Ok(Update::Refresh(Snapshot {
                        status: Status::load(&paths, false).await,
                        page: None,
                        usage,
                    }))
                });
        } else {
            self.start_refresh(paths, Kind::Automatic);
        }
        true
    }

    pub(super) fn reload(&mut self, paths: &Paths) {
        self.start_refresh(paths, Kind::Refresh);
    }

    fn start_refresh(&mut self, paths: &Paths, kind: Kind) {
        match Page::capture(self) {
            Ok(page) => self.reads.start(paths, kind, move |paths| async move {
                let with_inputs = matches!(page, Page::Tasks | Page::Task(_));
                let mut status = Status::load(&paths, with_inputs).await;
                let page = page.load(&paths, &status).await;
                if with_inputs && let Status::Online(Value::Object(value), _) = &mut status {
                    value.remove("freshness_inputs");
                }
                Ok(Update::Refresh(Snapshot {
                    status,
                    page: Some(page),
                    usage: false,
                }))
            }),
            Err(error) => {
                self.reads.cancel();
                self.refresh_error = Some(format!("Refresh failed: {error:#}"));
            }
        }
    }

    fn start_confirmation(&mut self) -> bool {
        if self.mutation.is_some() || self.conflict.is_some() {
            return false;
        }
        self.reads.cancel();
        self.clear_feedback();
        self.reason.clear();
        self.more_menu_open = false;
        true
    }

    pub(super) fn begin_model_edit(&mut self, paths: &Paths) {
        let Some((id, _)) = self.active_task() else {
            return;
        };
        let id = id.to_owned();
        if self.start_confirmation() {
            self.reads
                .start(paths, Kind::Preview, move |paths| async move {
                    let action = Action::edit_models(&paths, id)?;
                    Ok(Update::Preview(Preview::Ready(action)))
                });
        }
    }

    pub(super) fn preview_timing(
        &mut self,
        paths: &Paths,
        edit: std::sync::Arc<super::actions::timing::Edit>,
    ) {
        self.notice = None;
        self.reads
            .start(paths, Kind::Preview, move |paths| async move {
                let preview = match Action::reviewed_timing(edit, &paths) {
                    Ok(action) => Preview::Ready(action),
                    Err(error) => Preview::Blocked(format!("Cannot save timing: {error:#}"), None),
                };
                Ok(Update::Preview(preview))
            });
    }

    pub(super) fn begin_action(&mut self, paths: &Paths, action: Action) {
        self.prepare_action(paths, action, None);
    }

    pub(super) fn run_with(&mut self, paths: &Paths, id: String, settings: ModelSettings) {
        if self.online() {
            self.prepare_action(paths, Action::manual_run(id), Some(settings));
        }
    }

    fn prepare_action(&mut self, paths: &Paths, action: Action, initial: Option<ModelSettings>) {
        if !self.start_confirmation() {
            return;
        }
        let Some(request) = action.preview_request() else {
            self.pending = Some(action);
            return;
        };
        self.reads
            .start(paths, Kind::Preview, move |paths| async move {
                let result = ipc::call(&paths, request).await;
                let preview = match result.and_then(|value| action.reviewed(value)) {
                    Ok(mut action) => {
                        if action.manual_preview().is_some() {
                            action.prepare_models(&paths, initial);
                        }
                        Preview::Ready(action)
                    }
                    Err(error) => {
                        let command = error.downcast_ref::<CommandError>();
                        let reason = command
                            .and_then(|e| e.message.strip_prefix("daemon rejected run --dry-run: "))
                            .map_or_else(|| format!("{error:#}"), str::to_owned);
                        Preview::Blocked(
                            format!("Cannot prepare confirmation: {reason}"),
                            command.and_then(|e| e.blocking_run_id.clone()),
                        )
                    }
                };
                Ok(Update::Preview(preview))
            });
    }

    pub(super) fn request_history(&mut self, paths: &Paths, read: history::Request, opening: bool) {
        let kind = if opening { Kind::Open } else { Kind::History };
        self.reads.start(paths, kind, move |paths| async move {
            Ok(Update::History(read.load(&paths).await?))
        });
    }

    pub(super) fn request_open(&mut self, paths: &Paths, open: Open, selected: Option<String>) {
        let online = self.online();
        self.reads
            .start(paths, Kind::Open, move |paths| async move {
                let adjacent = matches!(open, Open::Adjacent(_));
                let opened = match open {
                    Open::Task(id, occurrence) => Opened::Task(
                        detail::load_dashboard(&paths, &id, online, None).await?,
                        occurrence,
                    ),
                    Open::Run(id) | Open::Adjacent(id) => {
                        let mut timeline = Box::<run_detail::Timeline>::default();
                        let value = timeline.open(&paths, &id).await?;
                        Opened::Run {
                            value,
                            timeline,
                            adjacent,
                        }
                    }
                    Open::Cleanup(id) => {
                        let row = cleanup::inspect(&paths, &id).await?;
                        Opened::Cleanup(id, row)
                    }
                };
                Ok(Update::Open(opened, selected))
            });
    }

    pub(super) fn timeline_input(
        &mut self,
        paths: &Paths,
        input: run_detail::TimelineInput,
    ) -> bool {
        match input {
            run_detail::TimelineInput::Ignored => return false,
            run_detail::TimelineInput::Changed => self.reads.cancel(),
            run_detail::TimelineInput::Reuse(settings) => {
                if let Some(id) = self
                    .run
                    .as_ref()
                    .and_then(|shown| shown["run"]["task_id"].as_str())
                {
                    self.run_with(paths, id.to_owned(), settings);
                }
            }
            run_detail::TimelineInput::Read(read) => {
                self.error = None;
                self.reads
                    .start(paths, Kind::Open, move |paths| async move {
                        Ok(Update::Timeline(Box::new(read.load(&paths).await?)))
                    });
            }
        }
        true
    }

    pub(super) fn poll_read(&mut self, paths: &Paths) -> bool {
        let Some((kind, result)) = self.reads.poll() else {
            return false;
        };
        self.apply_read(paths, kind, result);
        true
    }

    fn apply_read(&mut self, paths: &Paths, kind: Kind, result: Result<Update>) {
        match result {
            Ok(Update::Refresh(snapshot)) => self.apply_snapshot(paths, snapshot),
            Ok(Update::History(update)) => {
                if self.apply_history(update) {
                    self.mark_updated();
                }
                self.refresh_error = None;
            }
            Ok(Update::Open(opened, selected)) => self.apply_open(opened, selected),
            Ok(Update::Timeline(update)) => {
                self.timeline
                    .apply_read(self.run.as_mut().expect("reading the open run"), *update);
            }
            Ok(Update::Preview(Preview::Ready(action))) => self.pending = Some(action),
            Ok(Update::Preview(Preview::Blocked(message, blocker))) => {
                self.notice = Some((Tone::Error, message));
                self.blocker = blocker;
            }
            Err(error) if kind.is_refresh() => {
                self.refresh_error = Some(format!("Refresh failed: {error:#}"))
            }
            Err(error) => self.error = Some(format!("{error:#}")),
        }
    }

    fn apply_snapshot(&mut self, paths: &Paths, snapshot: Snapshot) {
        match snapshot.status {
            Status::Online(status, at) => {
                self.status = status;
                self.tab_updates[Tab::Runs as usize] = Some(at);
                self.offline = false;
                self.status_error = None;
            }
            Status::Offline => {
                self.offline = true;
                self.status_error = None;
            }
            Status::Unavailable(error) => self.status_error = Some(error),
        }
        if snapshot.usage {
            self.insights.refresh_usage();
        }
        let Some(page) = snapshot.page else { return };
        match page.and_then(|page| self.apply_page(paths, page)) {
            Ok(updated) => {
                self.refresh_error = None;
                if updated {
                    if self.status_error.is_none() && (!self.offline || self.status.is_null()) {
                        self.mark_updated();
                    }
                    self.inspector.invalidate();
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
            Err(e) => self.refresh_error = Some(format!("Refresh failed: {e:#}")),
        }
        self.refresh_triage();
    }

    // Where a view owns interactive state, install data into it rather than
    // replacing the view that was on screen when the read began.
    fn apply_page(&mut self, paths: &Paths, data: LoadedPage) -> Result<bool> {
        match data {
            LoadedPage::Overview(Some(overview)) => self.overview = overview,
            LoadedPage::Overview(None) => return Ok(false),
            LoadedPage::Tasks(mut tasks) => {
                tasks.column = std::mem::take(&mut self.tasks.column);
                tasks.descending = self.tasks.descending;
                tasks.set_constraint_filter(self.tasks.constraint_filter());
                tasks.update_status(&self.status);
                self.tasks = tasks;
            }
            LoadedPage::Schedule(config, overrides) => {
                self.upcoming.reload(paths, &config, &overrides, Utc::now());
                self.upcoming.update_polls(&config, &self.status);
            }
            LoadedPage::Runs => return Ok(self.online()),
            LoadedPage::History(Some(update)) => {
                self.apply_history(update);
            }
            LoadedPage::History(None) | LoadedPage::Report => (),
            LoadedPage::Cleanup(rows) => self.cleanup.replace(rows),
            LoadedPage::Locks(Some(locks)) => self.locks = locks,
            LoadedPage::Locks(None) => return Ok(false),
            LoadedPage::Analytics => self.insights.refresh(paths, Utc::now())?,
            LoadedPage::Task(value) => {
                if let Some(error) = value["history_error"].as_str() {
                    return Err(eyre!("Task history unavailable: {error}"));
                }
                self.task.as_mut().expect("refreshing the open task").value = value;
            }
            LoadedPage::Run(update) => self
                .timeline
                .apply_read(self.run.as_mut().expect("refreshing the open run"), *update),
        }
        Ok(true)
    }

    fn apply_open(&mut self, opened: Opened, selected: Option<String>) {
        if let Some(selected) = selected {
            if let Some(task) = &mut self.task {
                task.selected = selected;
            } else {
                self.filter_mut().selected = selected;
            }
        }
        match opened {
            Opened::Task(value, occurrence) => {
                self.leave_detail();
                self.task = Some(TaskDetail {
                    value,
                    next_run: detail::NextRun::default(),
                    occurrence,
                    selected: String::new(),
                });
                self.move_by(0);
                self.mark_updated();
            }
            Opened::Run {
                value,
                timeline,
                adjacent,
            } => {
                let run = &value["run"];
                if self.queued_run.as_ref().is_some_and(|id| run["id"] == *id) {
                    self.queued_run = None;
                }
                if adjacent {
                    self.triage
                        .as_mut()
                        .expect("stepping within a review")
                        .opened(run);
                    self.filter_mut().selected = field(run, "id");
                } else {
                    let triage = self.start_triage(run);
                    self.leave_detail();
                    self.triage = triage;
                }
                self.run = Some(value);
                self.timeline = *timeline;
                self.mark_updated();
            }
            Opened::Cleanup(id, row) => {
                self.filter_mut().selected.clone_from(&id);
                self.cleanup.set_inspected(id, row);
            }
        }
        self.refresh_error = None;
        self.clear_feedback();
    }

    fn mark_updated(&mut self) {
        self.updated = Some(Local::now());
        if self.browsing() && self.insight_task.is_none() && self.links.is_empty() {
            self.tab_updates[self.tab as usize] = self.updated;
        }
    }

    #[cfg(test)]
    pub(super) async fn finish_read(&mut self, paths: &Paths) {
        if let Some(mut work) = self.reads.work.take() {
            let result = (&mut work.reply)
                .await
                .expect("read worker returned its result");
            self.apply_read(paths, work.kind, result);
        }
    }
}
