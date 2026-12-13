use super::*;
use crate::store::cleanup::{CleanupGate, INTERRUPTED, PENDING, TAB_CLOSED, file_id};
use crate::worktree::{Cleanup, CleanupLease, CleanupOwner};

impl Engine {
    pub(super) fn recover_cleanup(&mut self) -> Result<()> {
        for mut run in self.store.pending_cleanups()? {
            run.cleanup = Some(INTERRUPTED.into());
            // Do not replay a mutation. It could have finished after the daemon stopped.
            self.persist(
                &mut run,
                "worktree cleanup outcome was not confirmed before restart",
            )?;
        }
        Ok(())
    }

    pub(super) async fn retry_cleanup(&mut self, id: &str) -> Result<Value> {
        let mut run = self.record(id)?;
        let close_tab = match self.store.cleanup_gate(&run)? {
            CleanupGate::Ready => false,
            CleanupGate::CloseTab => true,
            CleanupGate::Blocked(reason) => bail!("cannot retry cleanup for run {id}: {reason}"),
        };
        let Some(path) = &run.worktree else {
            bail!("run {id} has no recorded worktree");
        };
        let Some(owner) = self.store.cleanup_owner(&run)? else {
            bail!("worktree ownership for run {id} was not recorded; inspect it manually");
        };
        self.check_cleanup_collision(&run)?;
        let directory = self.paths.run_dir(id);
        let lease = CleanupLease::acquire(&directory)?;
        let tools = self.tools.clone();
        let cleanup = Cleanup {
            repo: &run.repo,
            worktree: path,
            branch: &run.branch,
            owner,
            protect_ignored: true,
        };
        let log = directory.join("cleanup.log");
        self.while_waiting(cleanup.check(&tools, &log)).await??;
        // Check before touching Tern so a Git refusal does not close the user's tab.
        self.check_cleanup_snapshot(&run)?;
        if close_tab {
            let (Some(target), Some(native)) = (&run.target, &run.native_session) else {
                bail!("the run's tab or native conversation is not recorded");
            };
            let tern = self.tern()?;
            self.during_tern(tern.close_idle_tab_for_cleanup(target, native))
                .await?
                .wrap_err("could not safely close the run's Tern tab; worktree retained")?;
            self.check_cleanup_snapshot(&run)?;
            run.tab_closed = true;
            self.persist(&mut run, TAB_CLOSED)?;
        }
        self.spawn_cleanup(&mut run, Some(owner), Some(lease))?;
        Ok(json!({"id": id, "cleanup": PENDING}))
    }

    fn check_cleanup_snapshot(&self, run: &RunRecord) -> Result<()> {
        if self.record(&run.id)?.updated_at != run.updated_at {
            return Err(CommandError::new(
                ErrorCode::StateChanged,
                format!(
                    "run {} changed; inspect it again before retrying cleanup",
                    run.id
                ),
            )
            .into());
        }
        self.check_cleanup_collision(run)
    }

    fn check_cleanup_collision(&self, run: &RunRecord) -> Result<()> {
        if self.workers.contains_key(&run.id) {
            bail!(
                "cannot retry cleanup for run {}: a worker still owns this run",
                run.id
            );
        }
        if let Some(reason) = self.cleanup_overlap(run)? {
            bail!("cannot retry cleanup for run {}: {reason}", run.id);
        }
        Ok(())
    }

    fn cleanup_overlap(&self, run: &RunRecord) -> Result<Option<String>> {
        if let Some(other) = self.store.cleanup_conflict(run)? {
            return Ok(Some(format!(
                "run {other} also uses the recorded worktree path; inspect both runs"
            )));
        }
        if let Some(path) = &run.worktree {
            let checkout = file_id(path);
            if let Some(task) = self.config.tasks.values().find(|task| {
                &task.repo == path || checkout.is_some_and(|id| file_id(&task.repo) == Some(id))
            }) {
                return Ok(Some(format!(
                    "the worktree is configured as task {}'s repository",
                    task.id
                )));
            }
        }
        Ok(None)
    }

    /// Normal cleanup starts only after a proven safe close or when no tab
    /// ever existed. The worker performs Git checks without occupying a slot.
    pub(super) fn start_cleanup(&mut self, run: &mut RunRecord) -> Result<()> {
        if self.workers.contains_key(&run.id)
            || !matches!(self.store.cleanup_gate(run)?, CleanupGate::Ready)
        {
            return Ok(());
        }
        if let Some(reason) = self.cleanup_overlap(run)? {
            run.cleanup = Some(format!("skipped: {reason}"));
            return self.persist(
                run,
                "worktree cleanup skipped because of overlapping ownership",
            );
        }
        let owner = self.store.cleanup_owner(run)?;
        self.spawn_cleanup(run, owner, None)
    }

    fn spawn_cleanup(
        &mut self,
        run: &mut RunRecord,
        owner: Option<CleanupOwner>,
        retry_lease: Option<CleanupLease>,
    ) -> Result<()> {
        let Some(path) = run.worktree.clone() else {
            return Ok(());
        };
        let retry = retry_lease.is_some();
        let reason = if retry {
            "worktree cleanup retry accepted"
        } else {
            "worktree cleanup started after confirmed run completion"
        };
        run.cleanup = Some(PENDING.into());
        self.persist(run, reason)?;
        let tools = self.tools.clone();
        let repo = run.repo.clone();
        let branch = run.branch.clone();
        // The base is configuration, not run state; refresh it only while the
        // task still points at this repository.
        let base = self
            .config
            .tasks
            .get(&run.task_id)
            .filter(|task| task.repo == run.repo)
            .map(|task| (task.base_remote.clone(), task.base_branch.clone()));
        let directory = self.paths.run_dir(&run.id);
        let sender = self.worker_tx.clone();
        let id = run.id.clone();
        let worker_id = id.clone();
        self.workers.insert(
            id,
            tokio::spawn(async move {
                let result = async {
                    let owner = owner.ok_or_else(|| {
                        eyre!("worktree ownership was not recorded; inspect it manually")
                    })?;
                    let lease = match retry_lease {
                        Some(lease) => lease,
                        None => CleanupLease::acquire(&directory)?,
                    };
                    let log = directory.join("cleanup.log");
                    let wt_output = directory.join("wt-remove.json");
                    let files = CommandFiles {
                        log: &log,
                        wt_output: &wt_output,
                    };
                    let base = base.as_ref().map(|(remote, branch)| worktree::Base {
                        repo: &repo,
                        remote,
                        branch,
                    });
                    let cleanup = Cleanup {
                        repo: &repo,
                        worktree: &path,
                        branch: &branch,
                        owner,
                        protect_ignored: retry,
                    };
                    let authorize = async {
                        let (ack, ready) = oneshot::channel();
                        sender
                            .send(WorkerEvent::CleanupReady {
                                run_id: worker_id.clone(),
                                ack,
                            })
                            .await
                            .map_err(|_| eyre!("daemon stopped before authorizing cleanup"))?;
                        ready.await?.map_err(|error| eyre!(error))
                    };
                    worktree::remove(&tools, &cleanup, base.as_ref(), &files, lease, authorize)
                        .await
                }
                .await
                .map_err(|error| format!("{error:#}"));
                let _ = sender
                    .send(WorkerEvent::Cleaned {
                        run_id: worker_id,
                        result,
                    })
                    .await;
            }),
        );
        Ok(())
    }

    /// The async base fetch may have been waiting while scheduling and config
    /// changed. Recheck the reservation right before the worker removes it.
    pub(super) async fn cleanup_ready(&mut self, id: &str) -> Result<()> {
        let mut run = self.record(id)?;
        if run.cleanup.as_deref() != Some(PENDING) || !self.workers.contains_key(id) {
            bail!("cleanup is no longer pending for run {id}; inspect the run before retrying");
        }
        run.cleanup = None;
        if !matches!(self.store.cleanup_gate(&run)?, CleanupGate::Ready) {
            bail!("run {id} no longer permits cleanup; inspect the run before retrying");
        }
        if let Some(native) = &run.native_session {
            let tern = self.tern()?;
            self.during_tern(tern.verify_cleanup_unclaimed(native))
                .await?
                .wrap_err("cannot confirm that the run's conversation is unused in Tern")?;
        }
        if let Some(reason) = self.cleanup_overlap(&run)? {
            bail!("cannot remove the worktree for run {id}: {reason}");
        }
        Ok(())
    }

    pub(super) fn cleanup_finished(
        &mut self,
        id: &str,
        result: Result<String, String>,
    ) -> Result<()> {
        let mut run = self.record(id)?;
        if run.cleanup.as_deref() != Some(PENDING) {
            return Ok(());
        }
        self.workers.remove(id);
        match result {
            Ok(cleanup) => {
                run.cleanup = Some(cleanup);
                self.persist(&mut run, "worktree cleanup finished")
            }
            Err(error) => {
                run.cleanup = Some(format!("failed: {error}"));
                self.atomically(|engine| {
                    engine.persist(
                        &mut run,
                        "worktree cleanup failed without blocking the task",
                    )?;
                    engine.store.enqueue_notice(&Notice::Cleanup {
                        id: id.into(),
                        segment: run.segment,
                    })
                })
            }
        }
    }
}
