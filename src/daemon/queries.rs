//! Queries that can run on the daemon thread while its writer awaits Tern.
use super::*;
use crate::store::history::{HistoryQuery, ShowQuery};

enum Query<'a> {
    Status,
    CleanupList,
    CleanupInspect(&'a str),
    HistoryPage(&'a HistoryQuery),
    ShowPage(&'a ShowQuery),
    RunState(&'a str),
    History(Option<&'a str>, usize),
    LockList,
    ClaimList,
    RunPreview { task_id: &'a str, start_loop: bool },
    PreviewReschedule(&'a str, Option<DateTime<Utc>>),
}

impl Command {
    pub(super) fn is_query(&self) -> bool {
        self.as_query().is_some()
    }

    /// Only operations safe to interleave with a suspended writer belong here.
    fn as_query(&self) -> Option<Query<'_>> {
        Some(match self {
            Self::Status => Query::Status,
            Self::CleanupList => Query::CleanupList,
            Self::CleanupInspect { run_id } => Query::CleanupInspect(run_id),
            Self::HistoryPage(query) => Query::HistoryPage(query),
            Self::ShowPage(query) => Query::ShowPage(query),
            Self::RunState { run_id } => Query::RunState(run_id),
            Self::History { task_id, limit } => Query::History(task_id.as_deref(), *limit),
            Self::LockList => Query::LockList,
            Self::ClaimList => Query::ClaimList,
            Self::RunPreview { task_id } => Query::RunPreview {
                task_id,
                start_loop: false,
            },
            Self::RunLoopPreview { task_id } => Query::RunPreview {
                task_id,
                start_loop: true,
            },
            Self::PreviewReschedule { task_id, due_at } => {
                Query::PreviewReschedule(task_id, *due_at)
            }
            Self::Doctor
            | Self::TestNotification
            | Self::CleanupRetry { .. }
            | Self::Check { .. }
            | Self::Run { .. }
            | Self::RunIfCurrent { .. }
            | Self::RunWithSettings { .. }
            | Self::RunOnce { .. }
            | Self::RunOn { .. }
            | Self::RunLoop { .. }
            | Self::WorkerSync(_)
            | Self::InstallWorkerSessions { .. }
            | Self::Resume { .. }
            | Self::ResumeWithMessage { .. }
            | Self::Interrupt { .. }
            | Self::Clear { .. }
            | Self::ConfirmStopped { .. }
            | Self::Reload
            | Self::Stop
            | Self::ResumeDispatch
            | Self::ResumeScope { .. }
            | Self::LockAcquire { .. }
            | Self::LockRelease { .. }
            | Self::ClaimAcquire { .. }
            | Self::ClaimRelease { .. }
            | Self::ClearMemory { .. }
            | Self::CancelFollowUp { .. }
            | Self::CancelFollowUpIfCurrent { .. }
            | Self::Reschedule { .. }
            | Self::RescheduleIfCurrent { .. } => return None,
        })
    }
}

impl Engine {
    pub(super) fn reply_query(&self, request: Incoming) {
        let mut result = self
            .query(request.command)
            .map_err(|error| CommandError::from_report(error, ErrorCode::DaemonRejected));
        if request.include_freshness_inputs
            && let Ok(status) = &mut result
        {
            status["freshness_inputs"] = self
                .freshness_inputs()
                .map(|(id, inputs)| (id.to_owned(), json!(inputs)))
                .collect();
        }
        let _ = request.reply.send(result);
    }

    pub(super) fn query(&self, command: Command) -> Result<Value> {
        let render = |run: &RunRecord| Ok(serde_json::to_value(self.flagged(run)?)?);
        let Some(query) = command.as_query() else {
            bail!("request requires the daemon command loop");
        };
        match query {
            Query::Status => self.status(),
            Query::CleanupList => self.store.cleanup_list(),
            Query::CleanupInspect(run_id) => self.store.cleanup_inspect(run_id),
            Query::HistoryPage(query) => self.store.history_page(query, render),
            Query::ShowPage(query) => self.store.show_page(query, render),
            Query::RunState(run_id) => render(&self.record(run_id)?),
            Query::History(task_id, limit) => self
                .store
                .history(task_id, limit)?
                .iter()
                .map(render)
                .collect::<Result<Vec<_>>>()
                .map(Value::Array),
            Query::LockList => Ok(json!({"locks": self.store.locks()?})),
            Query::ClaimList => Ok(json!({"claims": self.store.claims()?})),
            Query::RunPreview {
                task_id,
                start_loop,
            } => self.preview_run(task_id, start_loop),
            Query::PreviewReschedule(task_id, due_at) => Ok(serde_json::to_value(
                self.preview_reschedule(task_id, due_at, Utc::now)?,
            )?),
        }
    }

    fn preview_run(&self, id: &str, start_loop: bool) -> Result<Value> {
        // A reload would also update cursors and discard overrides. Validate
        // the same on-disk inputs without changing any daemon state.
        let (config, invalid) = config::load_for_scheduler(&self.paths.config)
            .map_err(|e| CommandError::from_report(e, ErrorCode::ConfigInvalid))?;
        let task = self.manual_task(&config, &invalid, id)?;
        self.check_unlocked(id, None)?;
        Ok(json!({
            "task_id": task.id, "dry_run": true, "would_enqueue": true,
            "enabled": task.enabled, "repo": task.repo, "base_branch": task.base_branch,
            "base_remote": task.base_remote, "tern_session": config.settings.tern_session,
            "model": task.model, "thinking": task.thinking, "advisor_model": task.advisor_model,
            "advisor_enabled": task.advisor_enabled,
            "advisor_review_mode": task.advisor_review_mode,
            "advisor_review_interval": task.advisor_review_interval,
            "advisor_sync_backlog": task.advisor_sync_backlog,
            "fallback_chains": task.fallback_chains,
            "timeout_secs": task.timeout_secs,
            "probe_checks": task.probe.len(),
            "preflight_checks": task.preflight.len(),
            "worktree_preflight_checks": task.worktree_preflight.len(),
            "resources": task.resources, "occupied_slots": self.slots()?,
            "max_concurrent": config.settings.max_concurrent,
            "occupied_preflight_slots": self.running_screenings(),
            "max_preflight_concurrent": config.settings.max_preflight_concurrent,
            "backend_uncertain": self.backend_uncertain(),
            "worker_id": config.settings.worker_id,
            "workers": self.worker_choices(&config, task, Utc::now()),
            "placement": config.settings.delegation.placement,
            "preferred_workers": task.workers,
            "loop_limit": if start_loop { task.loop_limit } else { LoopLimit::default() },
            "loop_interval_secs": if start_loop { task.loop_interval_secs } else { 0 },
            "loop_windows": if start_loop { task.loop_windows.as_ref() } else { None },
            "guard": task.request_guard(&config.settings, start_loop)?,
        }))
    }
}
