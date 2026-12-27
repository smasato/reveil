//! Queries that can run on the daemon thread while its writer awaits Tern.
use super::*;

impl Command {
    pub(super) fn is_query(&self) -> bool {
        matches!(
            self,
            Self::Status
                | Self::HistoryPage(_)
                | Self::History { .. }
                | Self::ShowPage(_)
                | Self::RunState { .. }
                | Self::CleanupList
                | Self::CleanupInspect { .. }
                | Self::LockList
                | Self::RunPreview { .. }
                | Self::RunLoopPreview { .. }
                | Self::PreviewReschedule { .. }
        )
    }
}

impl Engine {
    pub(super) fn reply_query(&self, request: Incoming) {
        let result = self
            .query(request.command)
            .map_err(|error| CommandError::from_report(error, ErrorCode::DaemonRejected));
        let _ = request.reply.send(result);
    }

    pub(super) fn query(&self, command: Command) -> Result<Value> {
        let render = |run: &RunRecord| Ok(serde_json::to_value(self.flagged(run)?)?);
        match command {
            Command::Status => self.status(),
            Command::CleanupList => self.store.cleanup_list(),
            Command::CleanupInspect { run_id } => self.store.cleanup_inspect(&run_id),
            Command::HistoryPage(query) => self.store.history_page(&query, render),
            Command::ShowPage(query) => self.store.show_page(&query, render),
            Command::RunState { run_id } => render(&self.record(&run_id)?),
            Command::History { task_id, limit } => self
                .store
                .history(task_id.as_deref(), limit)?
                .iter()
                .map(render)
                .collect::<Result<Vec<_>>>()
                .map(Value::Array),
            Command::LockList => Ok(json!({"locks": self.store.locks()?})),
            Command::ClaimList => Ok(json!({"claims": self.store.claims()?})),
            Command::RunPreview { task_id } => self.preview_run(&task_id, false),
            Command::RunLoopPreview { task_id } => self.preview_run(&task_id, true),
            Command::PreviewReschedule { task_id, due_at } => Ok(serde_json::to_value(
                self.preview_reschedule(&task_id, due_at, Utc::now)?,
            )?),
            _ => bail!("request requires the daemon command loop"),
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
            "guard": task.request_guard(&config.settings, start_loop)?,
        }))
    }
}
