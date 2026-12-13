use super::*;

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PullRequest {
    url: String,
    state: String,
    merged_at: Option<DateTime<Utc>>,
    head_ref_name: String,
    base_ref_name: String,
    is_cross_repository: bool,
}

impl PullRequest {
    async fn fetch(repo: &Path, number: u64) -> Result<Self> {
        // Resolve the repository from the checkout, never from the agent's URL.
        let mut gh = tokio::process::Command::new("gh");
        gh.current_dir(repo)
            .env_remove("GH_REPO")
            .env("GH_PROMPT_DISABLED", "1")
            .args([
                "pr",
                "view",
                &number.to_string(),
                "--json",
                "url,state,mergedAt,headRefName,baseRefName,isCrossRepository",
            ])
            .kill_on_drop(true);
        let output = tokio::time::timeout(Duration::from_secs(20), gh.output()).await??;
        if !output.status.success() {
            bail!("gh pr view exited with {}", output.status);
        }
        Ok(serde_json::from_slice(&output.stdout)?)
    }
}

type Check = (String, DateTime<Utc>, Result<PullRequest>);

impl Engine {
    /// The pull request whose merge releases `run`, with its number, when
    /// the run is one this module watches.
    pub(super) fn pending_pr<'a>(&self, run: &'a RunRecord) -> Option<(&'a str, u64)> {
        let task = self.config.tasks.get(&run.task_id)?;
        if !task.auto_clear_merged_pr
            || task.repo != run.repo
            || run.status != RunStatus::Attention
            || run.released
            || run.awaiting_stop
            || run.tab_closed
            || run.finished_at.is_none()
            || run.report_stamp.is_none()
            || run.branch.is_empty()
        {
            return None;
        }
        // Other artifacts could represent outstanding work unrelated to the merge.
        let [url] = run.artifacts.as_slice() else {
            return None;
        };
        let (_, number) = url
            .strip_prefix("https://github.com/")?
            .rsplit_once("/pull/")?;
        Some((url, number.parse().ok()?))
    }

    pub(super) fn check_pending_prs(&self, checks: &mut JoinSet<Check>) -> Result<()> {
        if self.config_error.is_some() || self.backend_uncertain || !checks.is_empty() {
            return Ok(());
        }
        for run in self.store.tracked()? {
            if let Some((_, number)) = self.pending_pr(&run) {
                checks.spawn(async move {
                    (
                        run.id,
                        run.updated_at,
                        PullRequest::fetch(&run.repo, number).await,
                    )
                });
            }
        }
        Ok(())
    }

    pub(super) async fn reconcile_pr(
        &mut self,
        id: &str,
        updated_at: DateTime<Utc>,
        result: Result<PullRequest>,
    ) -> Result<()> {
        let pr = result?;
        if self.config_error.is_some() || self.backend_uncertain || pr.is_cross_repository {
            return Ok(());
        }
        let mut run = self.record(id)?;
        let Some((url, _)) = self.pending_pr(&run) else {
            return Ok(());
        };
        if run.updated_at != updated_at
            || pr.url != url
            || pr.head_ref_name != run.branch
            || pr.base_ref_name != self.config.tasks[&run.task_id].base_branch
        {
            return Ok(());
        }
        let (event, reason) = match (pr.state.as_str(), pr.merged_at) {
            // A merge predating the request cannot resolve it.
            ("MERGED", Some(at)) if run.finished_at.is_some_and(|reported| reported <= at) => {
                (RunEvent::State, "task lock released after verified merge")
            }
            ("CLOSED", None) if !self.store.pr_closed_unmerged(&run)? => (
                RunEvent::PrClosed,
                "PR closed without merging; task remains locked",
            ),
            ("OPEN", None) if self.store.pr_closed_unmerged(&run)? => {
                (RunEvent::PrReopened, "PR reopened; waiting for merge")
            }
            _ => return Ok(()),
        };
        // A human can resume directly in Tern while gh is waiting on the network.
        let (Some(target), Some(session)) = (&run.target, &run.native_session) else {
            return Ok(());
        };
        let observation = self.tern()?.observe(target, Some(session)).await?;
        if matches!(observation, Observation::Live(agent) if agent.status == "idle")
            && file_stamp(&run.result_path)? == run.report_stamp
        {
            run.released = pr.state == "MERGED";
            self.atomically(|engine| {
                engine.persist_event(&mut run, &format!("{reason}: {}", pr.url), event)?;
                if pr.state == "CLOSED" {
                    engine.store.enqueue_notice(&Notice::ClosedPr {
                        id: id.to_owned(),
                        segment: run.segment,
                    })?;
                }
                Ok(())
            })?;
        }
        Ok(())
    }
}
