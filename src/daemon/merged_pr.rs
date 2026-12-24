use super::*;
use crate::store::pr_watch::{PrCheck, PrCheckState, Reading, Watch, eligible_pr};
use std::process::Stdio;

const SESSION_UNAVAILABLE: &str = "Cannot verify the run's Tern session";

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
    async fn fetch(repo: &Path, number: u64) -> Result<Self, &'static str> {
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
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let child = gh.spawn().map_err(|_| "Cannot run GitHub CLI")?;
        let output = tokio::time::timeout(Duration::from_secs(20), child.wait_with_output())
            .await
            .map_err(|_| "GitHub CLI check timed out")?
            .map_err(|_| "GitHub CLI check failed")?;
        if !output.status.success() {
            return Err("GitHub CLI check failed");
        }
        serde_json::from_slice(&output.stdout).map_err(|_| "Invalid GitHub PR response")
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Change {
    Close,
    Reopen,
    Release,
}

impl Change {
    fn event(self) -> (RunEvent<'static>, &'static str) {
        match self {
            Self::Close => (
                RunEvent::PrClosed,
                "PR closed without merging; task remains locked",
            ),
            Self::Reopen => (RunEvent::PrReopened, "PR reopened; waiting for merge"),
            Self::Release => (RunEvent::State, "task lock released after verified merge"),
        }
    }
}

#[derive(Clone, Copy)]
enum Checked {
    Health(Reading),
    Change(Change),
}

pub(super) struct Check {
    pub(super) id: String,
    updated_at: DateTime<Utc>,
    report_stamp: Option<String>,
    segment: u32,
    config: Arc<Config>,
    at: DateTime<Utc>,
    result: Checked,
}

impl Check {
    fn new(run: RunRecord, config: Arc<Config>, result: Checked) -> Self {
        Self {
            id: run.id,
            updated_at: run.updated_at,
            report_stamp: run.report_stamp,
            segment: run.segment,
            config,
            at: Utc::now(),
            result,
        }
    }
}

fn session_of(run: &RunRecord) -> Option<(&TernTarget, &NativeSession)> {
    run.target.as_ref().zip(run.native_session.as_ref())
}

fn idle(observation: Observation) -> bool {
    matches!(observation, Observation::Live(agent) if agent.status == "idle")
}

async fn observe_pr(
    run: &RunRecord,
    base_branch: &str,
    closed: bool,
    tern: Option<&Tern>,
    result: Result<PullRequest, &'static str>,
) -> Checked {
    let pr = match result {
        Ok(pr) => pr,
        Err(reason) => return Checked::Health(Reading::Failed(reason)),
    };
    let change = match (pr.state.as_str(), pr.merged_at) {
        ("OPEN", None) => closed.then_some(Change::Reopen),
        ("CLOSED", None) => (!closed).then_some(Change::Close),
        ("MERGED", Some(_)) => Some(Change::Release),
        _ => return Checked::Health(Reading::Failed("Invalid GitHub PR state")),
    };
    let mismatch = if pr.url != run.artifacts[0] {
        Some("Pull request URL does not match")
    } else if pr.is_cross_repository {
        Some("Pull request is from a fork")
    } else if pr.head_ref_name != run.branch {
        Some("Pull request head branch does not match")
    } else if pr.base_ref_name != base_branch {
        Some("Pull request base branch does not match")
    } else if pr
        .merged_at
        .zip(run.finished_at)
        .is_some_and(|(merged, reported)| merged < reported)
    {
        Some("Pull request was merged before this report")
    } else {
        None
    };
    if let Some(reason) = mismatch {
        return Checked::Health(Reading::Manual(reason));
    }
    let Some(change) = change else {
        return Checked::Health(Reading::Confirmed);
    };
    // The tab of a lent run is on its worker, which may be offline. The
    // merge ends the wait here either way.
    if run.target.is_none() {
        return Checked::Change(change);
    }
    let (Some(tern), Some((target, session))) = (tern, session_of(run)) else {
        return Checked::Health(Reading::Failed(SESSION_UNAVAILABLE));
    };
    // A human can resume directly in Tern while gh is waiting on the network.
    match tern.observe(target, Some(session)).await {
        Ok(Observation::Live(agent)) => match agent.status.as_str() {
            "idle" => Checked::Change(change),
            "working" | "blocked" => Checked::Health(Reading::Confirmed),
            _ => Checked::Health(Reading::Failed(SESSION_UNAVAILABLE)),
        },
        _ => Checked::Health(Reading::Failed(SESSION_UNAVAILABLE)),
    }
}

impl Engine {
    /// The pull request whose merge releases `run`, with its number, when
    /// the run is one this module watches.
    pub(super) fn pending_pr<'a>(&self, run: &'a RunRecord) -> Option<(&'a str, u64)> {
        let task = self.config.tasks.get(&run.task_id)?;
        if !task.auto_clear_merged_pr || task.repo != run.repo {
            return None;
        }
        eligible_pr(run)
    }

    fn pr_watch<'a>(&'a self, run: &'a RunRecord) -> Option<(Watch<'a>, u64)> {
        if self.config_error.is_some() {
            return None;
        }
        let (url, number) = self.pending_pr(run)?;
        let task = &self.config.tasks[&run.task_id];
        Some((
            Watch {
                run,
                url,
                base_remote: &task.base_remote,
                base_branch: &task.base_branch,
            },
            number,
        ))
    }

    pub(super) fn pr_check(&self, run: &RunRecord) -> Result<Option<PrCheck>> {
        match self.pr_watch(run) {
            Some((watch, _)) => self.store.watched_pr(&watch),
            None => Ok(None),
        }
    }

    pub(super) fn pr_check_message(&self, run: &RunRecord) -> Result<Option<String>> {
        let Some((watch, number)) = self.pr_watch(run) else {
            return Ok(None);
        };
        let (problem, reason) = match self.store.watched_pr(&watch)?.map(|check| check.state) {
            Some(PrCheckState::Unavailable(reason)) => ("check unavailable", reason),
            Some(PrCheckState::Manual(reason)) => ("needs manual review", reason),
            _ => return Ok(None),
        };
        Ok(Some(format!(
            "reveil {}: PR #{number} {problem}: {reason}. Review the run before unblocking the task: reveil show {}",
            run.task_id, run.id
        )))
    }

    pub(super) fn check_pending_prs(&mut self, checks: &mut JoinSet<Check>) -> Result<()> {
        if self.config_error.is_some() || self.backend_uncertain() || !checks.is_empty() {
            return Ok(());
        }
        let mut tern = None;
        for run in self.store.tracked()? {
            let Some((_, number)) = self.pending_pr(&run) else {
                continue;
            };
            let closed = self.store.pr_closed_unmerged(&run)?;
            let tern = tern.get_or_insert_with(|| self.tern().ok()).clone();
            let config = Arc::clone(&self.config);
            checks.spawn(async move {
                let pr = PullRequest::fetch(&run.repo, number).await;
                let result = observe_pr(
                    &run,
                    &config.tasks[&run.task_id].base_branch,
                    closed,
                    tern.as_ref(),
                    pr,
                )
                .await;
                Check::new(run, config, result)
            });
        }
        Ok(())
    }

    fn current_pr_run(&self, id: &str, updated_at: DateTime<Utc>) -> Result<Option<RunRecord>> {
        if self.config_error.is_some() || self.backend_uncertain() {
            return Ok(None);
        }
        let Some(run) = self.store.get(id)? else {
            return Ok(None);
        };
        Ok((run.updated_at == updated_at && self.pending_pr(&run).is_some()).then_some(run))
    }

    pub(super) fn reconcile_pr_check(&mut self, check: &Check) -> Result<()> {
        // Reloads can change the repository or base branch without changing
        // the run. Never interpret a result against another configuration.
        if !Arc::ptr_eq(&self.config, &check.config) {
            return Ok(());
        }
        let Some(mut run) = self.current_pr_run(&check.id, check.updated_at)? else {
            return Ok(());
        };
        if run.segment != check.segment || run.report_stamp != check.report_stamp {
            return Ok(());
        }
        let (reading, change) = match check.result {
            Checked::Health(reading) => (reading, None),
            Checked::Change(change) if self.is_lent(&run) => (Reading::Confirmed, Some(change)),
            Checked::Change(change) => {
                // The worker checked the pane. Also re-read the local session
                // in case the agent resumed while its result awaited the loop.
                let (target, session) = session_of(&run).expect("checked session");
                match crate::tern::observation(target, Some(session)) {
                    Ok(observation) => {
                        if !idle(observation) {
                            return Ok(());
                        }
                        (Reading::Confirmed, Some(change))
                    }
                    Err(_) => (Reading::Failed(SESSION_UNAVAILABLE), None),
                }
            }
        };
        if file_stamp(&run.result_path)? != run.report_stamp {
            return Ok(());
        }
        self.atomically(|engine| {
            if change != Some(Change::Release) {
                let (watch, _) = engine.pr_watch(&run).expect("current PR watch");
                engine
                    .store
                    .record_pr_check(&watch, reading, check.at, change.is_none())?;
            }
            if let Some(change) = change {
                let (event, reason) = change.event();
                let reason = format!("{reason}: {}", run.artifacts[0]);
                run.released = change == Change::Release;
                engine.persist_event(&mut run, &reason, event)?;
                if change == Change::Close {
                    engine.store.enqueue_notice(&Notice::ClosedPr {
                        id: run.id.clone(),
                        segment: run.segment,
                    })?;
                }
            }
            Ok(())
        })
    }

    #[cfg(test)]
    pub(super) async fn reconcile_pr(
        &mut self,
        id: &str,
        updated_at: DateTime<Utc>,
        result: Result<PullRequest>,
    ) -> Result<()> {
        let Some(run) = self.current_pr_run(id, updated_at)? else {
            return Ok(());
        };
        let closed = self.store.pr_closed_unmerged(&run)?;
        let tern = self.tern().ok();
        let result = observe_pr(
            &run,
            &self.config.tasks[&run.task_id].base_branch,
            closed,
            tern.as_ref(),
            result.map_err(|_| "GitHub CLI check failed"),
        )
        .await;
        self.reconcile_pr_check(&Check::new(run, Arc::clone(&self.config), result))
    }
}
