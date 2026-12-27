//! The worker's side of delegation: take runs from the origin, execute them
//! as runs of this daemon under their own IDs, and report until the origin
//! settles them.
//!
//! Without contact the worker stops its agents after the origin's grace
//! period. The origin waits longer than that before it repeats the work.

use super::*;
use crate::model::delegation::{
    Assignment, INVALID_CONFIG, Link, NO_TERN, NOT_ON_AC, Order, PROTOCOL, Progress, Reply,
    Request, SharedFile,
};
use crate::ssh;
use crate::store::delegation::{Lease, PendingReport};
use std::os::unix::fs::PermissionsExt;
use std::process::Stdio;
use tokio::io::AsyncReadExt;

pub(super) const SYNC_SECS: i64 = 10;
const SYNC_TIMEOUT: Duration = Duration::from_secs(60);
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(600);
/// An upload the origin keeps refusing must not hold a settled run forever.
const UPLOAD_ATTEMPTS: u32 = 5;
const MAX_REPLY_BYTES: u64 = 32 << 20;

pub(super) const PENDING: &str = "pending-candidates.json";

#[derive(Default)]
pub(super) struct Leasing {
    pub leases: HashMap<String, Lease>,
    refused: BTreeMap<String, String>,
    syncing: bool,
    attempted: Option<DateTime<Utc>>,
    contact: Option<DateTime<Utc>>,
    error: Option<String>,
    uploads: HashMap<String, Upload>,
    /// A failed result must leave room for other runs in the next batch.
    retry_after: HashMap<String, DateTime<Utc>>,
}

#[derive(Default)]
struct Upload {
    running: bool,
    failures: u32,
}

/// Whether this Mac draws from the wall. A desktop always does.
async fn on_ac_power() -> bool {
    let output = tokio::process::Command::new("/usr/bin/pmset")
        .args(["-g", "batt"])
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    matches!(
        tokio::time::timeout(Duration::from_secs(5), output).await,
        Ok(Ok(output)) if draws_from_ac(&output.stdout)
    )
}

/// Whether `branch` was pushed from this checkout: a push leaves the
/// remote-tracking ref behind. Reads only local refs.
async fn was_pushed(git: &Path, repo: &Path, remote: &str, branch: &str) -> bool {
    if branch.is_empty() {
        return false;
    }
    let status = tokio::process::Command::new(git)
        .arg("-C")
        .arg(repo)
        .args(["show-ref", "--verify", "--quiet"])
        .arg(format!("refs/remotes/{remote}/{branch}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .status();
    matches!(
        tokio::time::timeout(Duration::from_secs(5), status).await,
        Ok(Ok(status)) if status.success()
    )
}

fn draws_from_ac(report: &[u8]) -> bool {
    String::from_utf8_lossy(report)
        .lines()
        .next()
        .is_some_and(|line| line.contains("'AC Power'"))
}

fn remote(link: &Link, words: &[&str]) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(ssh::program());
    command
        .args(ssh::OPTIONS)
        .args(["--", &link.origin, "exec"])
        .arg(link.binary.as_deref().unwrap_or(ssh::DEFAULT_BINARY))
        .args(["--json", "worker"])
        .args(words)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

/// Run `command`, whose standard input is already attached or written by
/// `input`, and parse what it prints.
async fn answer(
    mut command: tokio::process::Command,
    input: Option<Vec<u8>>,
    limit: Duration,
) -> Result<Value> {
    let exchange = async {
        let mut child = command.spawn().wrap_err("start ssh")?;
        if let Some(input) = input {
            let mut stdin = child.stdin.take().expect("piped standard input");
            stdin
                .write_all(&input)
                .await
                .wrap_err("send to the origin")?;
        }
        let mut stdout = child
            .stdout
            .take()
            .expect("piped output")
            .take(MAX_REPLY_BYTES);
        let mut stderr = child.stderr.take().expect("piped errors").take(8192);
        let (mut reply, mut said) = (Vec::new(), Vec::new());
        let (read, _) = tokio::join!(
            stdout.read_to_end(&mut reply),
            stderr.read_to_end(&mut said)
        );
        read.wrap_err("read the origin's reply")?;
        let status = child.wait().await?;
        if !status.success() {
            let refused = serde_json::from_slice::<Value>(&reply)
                .ok()
                .and_then(|value| value["error"]["message"].as_str().map(str::to_owned));
            bail!(
                "{}",
                refused.unwrap_or_else(|| {
                    let said = String::from_utf8_lossy(&said);
                    let line = said.trim().lines().last().unwrap_or("no reason given");
                    format!("ssh ended with {status}: {line}")
                })
            );
        }
        serde_json::from_slice(&reply).wrap_err("the origin's reply is not valid JSON")
    };
    tokio::time::timeout(limit, exchange)
        .await
        .map_err(|_| eyre!("no answer from the origin within {limit:?}"))?
}

/// Replace the files of `bin/` that differ, each atomically: a script may be
/// running. Files the origin does not have stay.
fn write_shared(config: &Path, files: &[SharedFile]) -> Result<()> {
    let root = config.parent().unwrap_or(Path::new("."));
    for file in files {
        let name = file
            .path
            .strip_prefix("bin/")
            .filter(|name| !name.is_empty() && !name.starts_with('.') && !name.contains('/'))
            .ok_or_else(|| eyre!("the origin sent an unexpected file {:?}", file.path))?;
        let path = root.join("bin").join(name);
        let mode = if file.executable { 0o755 } else { 0o644 };
        let same = std::fs::read(&path).is_ok_and(|bytes| bytes == file.text.as_bytes())
            && std::fs::metadata(&path)
                .is_ok_and(|meta| (meta.permissions().mode() & 0o100 != 0) == file.executable);
        if same {
            continue;
        }
        std::fs::create_dir_all(root.join("bin"))?;
        let partial = root.join("bin").join(format!(".{name}.reveil"));
        std::fs::write(&partial, &file.text)?;
        std::fs::set_permissions(&partial, std::fs::Permissions::from_mode(mode))?;
        std::fs::rename(&partial, &path).wrap_err_with(|| format!("replace {}", path.display()))?;
    }
    Ok(())
}

impl Engine {
    pub(super) fn recover_leases(&mut self) -> Result<()> {
        self.leasing.leases = self.store.leases()?;
        for (id, lease) in &self.leasing.leases {
            if lease.settled {
                continue;
            }
            let run = self.record(id)?;
            if !has_result(&run)
                || lease.reported == Some(run.segment)
                || self
                    .store
                    .pending_report(id)?
                    .is_some_and(|pending| pending.available)
            {
                continue;
            }
            // Protocol 3 kept only a file stamp. Do not transfer a replacement
            // file as the committed result, even if its JSON is valid.
            let original = read_result(&run.result_path).ok().filter(|report| {
                report.status() == run.status
                    && run.summary.as_ref() == Some(&report.result.summary)
                    && run.artifacts == report.result.artifacts
                    && file_stamp(&run.result_path).ok().flatten() == run.report_stamp
            });
            if original.is_none() {
                tracing::warn!(
                    run = id,
                    "original worker result unavailable; delivery remains pending"
                );
            }
            self.store
                .queue_report(&run, original.as_ref().map(|r| r.content.as_str()))?;
        }
        let config = Arc::make_mut(&mut self.config);
        add_leased(config, &self.leasing.leases);
        Ok(())
    }

    /// The assignment of a run taken from the origin, while it is not settled.
    pub(super) fn leased(&self, id: &str) -> Option<&Assignment> {
        self.leasing.leases.get(id).map(|lease| &lease.assignment)
    }

    pub(super) fn executed_elsewhere(&self, run: &RunRecord) -> bool {
        run.worker_id.is_some() && run.worker_id != self.config.settings.worker_id
    }

    pub(super) fn origin_blocks_resume(&self, id: &str) -> bool {
        self.leasing.leases.get(id).map_or_else(
            || ssh::Origin::recorded(&self.paths.run_dir(id)),
            |lease| lease.paused || lease.settled,
        )
    }

    pub(super) fn worker_stop_summary(&self, run: &RunRecord) -> &'static str {
        let paused = self
            .leasing
            .leases
            .get(&run.id)
            .is_some_and(|lease| lease.paused);
        match (paused, run.awaiting_stop) {
            (true, true) => {
                "stop requested after losing contact with the origin; waiting for the agent to stop"
            }
            (true, false) => {
                "stopped after losing contact with the origin; waiting for confirmation to resume"
            }
            (false, true) => "assignment ended; waiting for the agent to stop",
            (false, false) => "agent stopped; the origin ended the assignment",
        }
    }

    pub(super) fn confirm_agent_stop(&self, run: &mut RunRecord) {
        if run.awaiting_stop {
            run.awaiting_stop = false;
            if self.origin_blocks_resume(&run.id) {
                run.summary = Some(self.worker_stop_summary(run).into());
            }
        }
    }

    pub(super) fn link_status(&self) -> Option<Value> {
        let link = self.config.settings.worker.as_ref()?;
        let mut runs: Vec<_> = self.leasing.leases.keys().collect();
        runs.sort_unstable();
        Some(json!({
            "origin": link.origin,
            "last_contact_at": self.leasing.contact,
            "error": self.leasing.error,
            "runs": runs,
        }))
    }

    fn put_lease(&mut self, id: &str, lease: Lease) -> Result<()> {
        self.store.put_lease(id, &lease)?;
        self.leasing.leases.insert(id.to_owned(), lease);
        Ok(())
    }

    fn drop_lease(&mut self, id: &str) -> Result<()> {
        self.store.delete_lease(id)?;
        self.leasing.uploads.remove(id);
        self.leasing.retry_after.remove(id);
        if let Some(lease) = self.leasing.leases.remove(id) {
            Arc::make_mut(&mut self.config)
                .tasks
                .remove(&lease.assignment.task.id);
        }
        Ok(())
    }

    /// Stop agents that lost their origin, then start the next exchange.
    pub(super) async fn link_tick(&mut self, now: DateTime<Utc>) -> Result<()> {
        self.pause_unreachable(now).await?;
        let Some(link) = self.config.settings.worker.clone() else {
            return Ok(());
        };
        let due = self
            .leasing
            .attempted
            .is_none_or(|at| now - at >= TimeDelta::seconds(SYNC_SECS) || at > now);
        if self.leasing.syncing || !due {
            return Ok(());
        }
        let mut request = self.sync_request(&link, now)?;
        let git = self.tools.git.clone();
        let remotes: HashMap<String, (PathBuf, String)> = self
            .leasing
            .leases
            .iter()
            .map(|(id, lease)| {
                let task = &lease.assignment.task;
                (id.clone(), (task.repo.clone(), task.base_remote.clone()))
            })
            .collect();
        self.leasing.syncing = true;
        self.leasing.attempted = Some(now);
        let sender = self.worker_tx.clone();
        tokio::spawn(async move {
            if link.require_ac && request.capacity > 0 && !on_ac_power().await {
                request.capacity = 0;
                request.unavailable = Some(NOT_ON_AC.into());
            }
            for run in &mut request.runs {
                if let Some((repo, remote)) = remotes.get(&run.id) {
                    run.published = was_pushed(&git, repo, remote, &run.branch).await;
                }
            }
            // The origin counts from when it received this, which is later.
            let sent_at = Utc::now();
            let result = async {
                let mut command = remote(&link, &["sync"]);
                command.stdin(Stdio::piped());
                let input = serde_json::to_vec(&request)?;
                let value = answer(command, Some(input), SYNC_TIMEOUT).await?;
                serde_json::from_value::<Reply>(value).wrap_err("unexpected reply")
            }
            .await;
            let _ = sender
                .send(WorkerEvent::Synced {
                    sent_at,
                    result: result.map(Box::new).map_err(|error| format!("{error:#}")),
                })
                .await;
        });
        Ok(())
    }

    async fn pause_unreachable(&mut self, now: DateTime<Utc>) -> Result<()> {
        let overdue: Vec<String> = self
            .leasing
            .leases
            .iter()
            .filter(|(_, lease)| {
                let grace = i64::try_from(lease.grace_secs)
                    .ok()
                    .and_then(TimeDelta::try_seconds)
                    .unwrap_or(TimeDelta::MAX);
                !lease.settled && !lease.paused && now - lease.contact > grace
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in overdue {
            let run = self.record(&id)?;
            // An open approval is still a live agent, unlike a final report.
            if !run.controls().allows(RunAction::Interrupt) {
                continue;
            }
            let mut lease = self.leasing.leases[&id].clone();
            lease.paused = true;
            self.put_lease(&id, lease)?;
            self.enforce_worker_stop(run).await?;
        }
        Ok(())
    }

    /// The offer is a snapshot, not a reservation. Check the same conditions
    /// again when the reply arrives, after processing any resumes it orders.
    fn worker_capacity(
        &self,
        link: &Link,
        tracked: &[RunRecord],
        now: DateTime<Utc>,
    ) -> (usize, Option<String>) {
        let unavailable = if self.config_error.is_some() {
            Some(INVALID_CONFIG.to_owned())
        } else if let Some(stop) = self.global_stop() {
            Some(stop.message())
        } else if self.backend_uncertain() {
            Some(NO_TERN.to_owned())
        } else {
            None
        };
        if unavailable.is_some() {
            return (0, unavailable);
        }
        let mut reserved = 0;
        let mut assigned = 0;
        for run in tracked {
            let active = self.occupies_slot(run);
            if active
                || (run.status == RunStatus::Queued
                    && !run.released
                    && run.loop_wait_until(now).is_none()
                    && (run.requested_worker.is_none()
                        || run.requested_worker == self.config.settings.worker_id))
            {
                reserved += 1;
            }
            // Give paused assignments priority over new offers. When resuming,
            // only agents actually using a slot compete with one another.
            if let Some(lease) = self.leasing.leases.get(&run.id)
                && !lease.settled
                && (active || lease.paused)
            {
                assigned += 1;
            }
        }
        let free = self.config.settings.max_concurrent.saturating_sub(reserved);
        let remaining = link.max_runs.saturating_sub(assigned);
        (free.min(remaining), None)
    }

    pub(super) fn sync_request(&self, link: &Link, now: DateTime<Utc>) -> Result<Request> {
        let mut runs = Vec::with_capacity(self.leasing.leases.len());
        let mut pending = Vec::new();
        for (id, lease) in &self.leasing.leases {
            if !lease.settled {
                let report = self.store.pending_report(id)?;
                if let Some(item) = report.as_ref().filter(|item| item.available)
                    && self
                        .leasing
                        .retry_after
                        .get(id)
                        .is_none_or(|until| now >= *until)
                {
                    pending.push((runs.len(), item.header.finished_at, item.more));
                }
                runs.push(progress(self.record(id)?, lease, report));
            }
        }
        let tracked = self.store.tracked()?;
        let (capacity, unavailable) = self.worker_capacity(link, &tracked, now);
        let local_resources = self
            .resource_use(
                &self.config,
                tracked
                    .iter()
                    .filter(|run| self.occupies_slot(run) && self.leased(&run.id).is_none()),
            )
            .held
            .into_iter()
            .map(|(name, held)| (name.to_owned(), held))
            .collect();
        let low_providers = self
            .usage_view(now)
            .map(|(config, snapshot)| {
                let policy = config.settings.usage.as_ref();
                snapshot
                    .providers
                    .keys()
                    .filter(|provider| {
                        policy.is_some_and(|p| p.block(&snapshot, provider, now).is_some())
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let mut request = Request {
            protocol: PROTOCOL,
            worker: self
                .config
                .settings
                .worker_id
                .clone()
                .expect("a validated [worker] has a worker_id"),
            capacity,
            unavailable,
            low_providers,
            local_resources,
            load: self.load.current,
            runs,
            refused: self.leasing.refused.clone(),
        };
        if !pending.is_empty() {
            attach_reports(&self.store, &mut request, pending)?;
        }
        Ok(request)
    }

    pub(super) async fn synced(
        &mut self,
        sent_at: DateTime<Utc>,
        result: Result<Box<Reply>, String>,
    ) -> Result<()> {
        self.leasing.syncing = false;
        let reply = match result {
            Ok(reply) if reply.protocol == PROTOCOL => reply,
            Ok(_) => {
                self.leasing.error = Some("the origin runs another version of reveil".into());
                return Ok(());
            }
            Err(error) => {
                if self.leasing.error.as_deref() != Some(error.as_str()) {
                    tracing::warn!(%error, "no exchange with the origin");
                }
                self.leasing.error = Some(error);
                return Ok(());
            }
        };
        self.leasing.error = None;
        self.leasing.contact = Some(sent_at);
        self.leasing.refused.clear();
        if let Some((id, reason)) = reply.refusal {
            self.leasing.refused.insert(id, reason);
            self.leasing.attempted = None;
        }
        self.store.touch_leases(sent_at)?;
        for lease in self.leasing.leases.values_mut() {
            lease.contact = sent_at;
        }
        for (id, order) in &reply.orders {
            if self.leasing.leases.contains_key(id) {
                self.obey(id, *order).await?;
            }
        }
        if let Some(assignment) = reply.assignment {
            let id = assignment.run.id.clone();
            if !self.leasing.leases.contains_key(&id) {
                let accepted = self.accept(*assignment, &reply.files, reply.grace_secs, sent_at);
                if let Err(error) = accepted.await {
                    tracing::warn!(run = %id, %error, "cannot accept a run from the origin");
                    self.leasing.refused.insert(id, format!("{error:#}"));
                }
            }
            // More may be waiting, and the origin should hear of this one.
            self.leasing.attempted = None;
        }
        self.upload_finished()
    }

    async fn obey(&mut self, id: &str, order: Order) -> Result<()> {
        let lease = self.leasing.leases.get_mut(id).expect("known assignment");
        if lease.settled {
            return Ok(());
        }
        match order {
            Order::Keep if lease.paused => {
                let lease = lease.clone();
                self.continue_paused(id, lease).await
            }
            Order::Keep => Ok(()),
            Order::RetryReport => {
                self.leasing
                    .retry_after
                    .insert(id.to_owned(), lease.contact + TimeDelta::seconds(SYNC_SECS));
                Ok(())
            }
            Order::SendReport => {
                if self
                    .leasing
                    .retry_after
                    .get(id)
                    .is_none_or(|until| lease.contact >= *until)
                    && self
                        .store
                        .pending_report(id)?
                        .is_some_and(|item| item.available)
                {
                    self.leasing.attempted = None;
                }
                Ok(())
            }
            Order::Reported(segment) => {
                // A reply in flight can only confirm the segment it saw.
                if let Some(item) = self.store.pending_report(id)?
                    && item.header.segment == segment
                {
                    self.store.acknowledge_report(id, segment)?;
                    self.leasing.retry_after.remove(id);
                    lease.reported = Some(segment);
                    if item.more {
                        self.leasing.attempted = None;
                    }
                }
                Ok(())
            }
            Order::Stop => {
                if lease.paused {
                    let mut lease = lease.clone();
                    // It is stopped already; report that from now on.
                    lease.paused = false;
                    self.put_lease(id, lease)?;
                }
                let run = self.record(id)?;
                if run.controls().allows(RunAction::Interrupt) {
                    self.interrupt_run(run, false).await?;
                }
                Ok(())
            }
            Order::Settled | Order::Revoked => {
                // Save the decision before touching Tern. A resume may have
                // started in flight or the daemon may exit during the stop.
                let mut lease = lease.clone();
                lease.settled = true;
                lease.revoked = order == Order::Revoked;
                lease.paused = false;
                self.put_lease(id, lease)?;
                self.enforce_worker_stop(self.record(id)?).await
            }
        }
    }

    pub(super) async fn enforce_worker_stop(&mut self, mut run: RunRecord) -> Result<()> {
        if run.controls().allows(RunAction::Interrupt) {
            run = self.stop_run(run, false, false).await?;
        }
        self.finish_settled(&mut run)
    }

    pub(super) fn finish_settled(&mut self, run: &mut RunRecord) -> Result<()> {
        let Some(lease) = self.leasing.leases.get(&run.id) else {
            return Ok(());
        };
        if !lease.settled || run.awaiting_stop {
            return Ok(());
        }
        let revoked = lease.revoked;
        if !run.released && run.status.needs_recovery(run.finished_at.is_some()) {
            run.released = true;
            self.persist(
                run,
                if revoked {
                    "the origin withdrew the run"
                } else {
                    "the origin settled the run"
                },
            )?;
        }
        if revoked {
            self.drop_lease(&run.id)?;
        }
        Ok(())
    }

    async fn continue_paused(&mut self, id: &str, mut lease: Lease) -> Result<()> {
        let run = self.record(id)?;
        if run.awaiting_stop {
            return Ok(());
        }
        if run.status == RunStatus::Interrupted {
            let message = "reveil stopped you because this machine could not reach the scheduler. \
                It can again, and the run is still yours. Re-check the state of the branch, pull \
                request, CI and base branch before you continue the Task from where you stopped.";
            match self.launch_resume(run, Some(message.into())).await {
                Ok(_) => {}
                // Every slot is in use: try again at the next exchange.
                Err(error)
                    if error
                        .downcast_ref::<CommandError>()
                        .is_some_and(|e| matches!(e.code, ErrorCode::ResourceExhausted)) =>
                {
                    return Ok(());
                }
                Err(error) => {
                    tracing::warn!(run = id, %error, "cannot resume a paused run");
                }
            }
        }
        lease.paused = false;
        self.put_lease(id, lease)
    }

    async fn accept(
        &mut self,
        assignment: Assignment,
        files: &[SharedFile],
        grace_secs: u64,
        contact: DateTime<Utc>,
    ) -> Result<()> {
        let Assignment { run: origin, .. } = &assignment;
        let id = origin.id.clone();
        if ulid::Ulid::from_string(&id).is_err() {
            bail!("invalid run ID");
        }
        if self.store.get(&id)?.is_some() {
            bail!("this machine already executed the run");
        }
        let mut task = assignment.task.clone();
        task.repo = crate::paths::absolute(&task.repo)?;
        if !task.repo.join(".git").exists() {
            bail!("no checkout at {}", task.repo.display());
        }
        if self.config.tasks.contains_key(&task.id) {
            bail!("task {} is configured on this machine too", task.id);
        }
        self.check_unlocked(&task.id, None)?;
        let Some(link) = self.config.settings.worker.as_ref() else {
            bail!("this machine is no longer a worker");
        };
        if origin.worker_id != self.config.settings.worker_id {
            bail!("the assignment names a different machine");
        }
        let tracked = self.store.tracked()?;
        let (capacity, unavailable) = self.worker_capacity(link, &tracked, contact);
        if capacity == 0 {
            bail!("{}", unavailable.as_deref().unwrap_or("worker at capacity"));
        }
        let used = self.resource_use(
            &self.config,
            tracked.iter().filter(|run| self.occupies_slot(run)),
        );
        if let Some((name, limit)) = used.full_for(&task, Some(&assignment.resource_limits)) {
            bail!("resource '{name}' is at its limit of {limit}");
        }
        if link.require_ac && !on_ac_power().await {
            bail!("{NOT_ON_AC}");
        }
        // Use the budget agreed on the origin, not its wall clock.
        let (Some(start), Some(end)) = (origin.started_at, origin.deadline) else {
            bail!("assignment has no execution deadline");
        };
        let remaining = end - start;
        let timeout = run_timeout(origin)?;
        if remaining <= TimeDelta::zero() || remaining > timeout {
            bail!("invalid remaining execution time");
        }
        task.timeout_secs = origin.timeout_secs;
        let elapsed = timeout - remaining;
        write_shared(&self.paths.config, files)?;
        let directory = self.paths.run_dir(&id);
        private_dir(&directory)?;
        for (name, text) in &assignment.logs {
            if name.contains('/') || !name.ends_with(".log") {
                bail!("unexpected log name {name:?}");
            }
            std::fs::write(directory.join(name), text)?;
        }
        if let Some(candidates) = &assignment.candidates {
            std::fs::write(directory.join(PENDING), candidates)?;
        }
        ssh::Origin {
            destination: link.origin.clone(),
            binary: link.binary.clone(),
            shared_locks: assignment.shared_locks.clone(),
        }
        .write(&directory)?;
        let mut run = new_record(&task, &self.paths, origin.scheduled_at, origin.manual);
        run.result_path = directory.join("result.json");
        run.id = id.clone();
        run.rescheduled = origin.rescheduled;
        run.polled = origin.polled;
        run.loop_state.clone_from(&origin.loop_state);
        run.requested_worker.clone_from(&origin.requested_worker);
        let lease = Lease {
            assignment: Assignment {
                task: task.clone(),
                ..assignment
            },
            grace_secs,
            contact,
            paused: false,
            reported: None,
            uploaded: None,
            settled: false,
            revoked: false,
        };
        self.atomically(|engine| {
            engine.persist(&mut run, "accepted a run delegated by the origin")?;
            engine.store.put_lease(&id, &lease)?;
            engine.reserve_slot(&mut run, &task, Some(elapsed), Utc::now())
        })?;
        self.leasing.leases.insert(id, lease);
        add_leased(Arc::make_mut(&mut self.config), &self.leasing.leases);
        self.start_reserved(run, None, None).await
    }

    /// Send the conversations of finished runs, then forget settled ones.
    fn upload_finished(&mut self) -> Result<()> {
        let Some(link) = self.config.settings.worker.clone() else {
            return Ok(());
        };
        for id in self.leasing.leases.keys().cloned().collect::<Vec<_>>() {
            let lease = &self.leasing.leases[&id];
            let (settled, uploaded) = (lease.settled, lease.uploaded);
            let run = self.record(&id)?;
            if lease.revoked || run.awaiting_stop {
                continue;
            }
            let directory = self.paths.run_dir(&id);
            let transcript = run
                .native_session
                .as_ref()
                .filter(|session| session.kind == "path")
                .and_then(|session| Path::new(&session.value).strip_prefix(&directory).ok())
                .and_then(Path::to_str)
                .map(str::to_owned);
            let upload = self.leasing.uploads.entry(id.clone()).or_default();
            if upload.running {
                continue;
            }
            let finished = run.finished_at.is_some() && !lease.paused;
            let pending = finished && uploaded != Some(run.segment);
            let Some(transcript) =
                transcript.filter(|_| pending && upload.failures < UPLOAD_ATTEMPTS)
            else {
                if settled && (finished || run.released) {
                    self.drop_lease(&id)?;
                }
                continue;
            };
            upload.running = true;
            let (link, sender, segment) = (link.clone(), self.worker_tx.clone(), run.segment);
            tokio::spawn(async move {
                let result = async {
                    let mut tar = tokio::process::Command::new("/usr/bin/tar")
                        .arg("-czf")
                        .arg("-")
                        .arg("-C")
                        .arg(&directory)
                        .arg("sessions")
                        .stdin(Stdio::null())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::null())
                        .kill_on_drop(true)
                        .spawn()?;
                    let archive: Stdio = tar.stdout.take().expect("piped archive").try_into()?;
                    let mut command = remote(
                        &link,
                        &[
                            "sessions",
                            &id,
                            "--transcript",
                            &crate::tern::quote(&transcript),
                        ],
                    );
                    command.stdin(archive);
                    answer(command, None, UPLOAD_TIMEOUT).await?;
                    if !tar.wait().await?.success() {
                        bail!("tar could not read the conversation");
                    }
                    Ok::<_, eyre::Report>(())
                }
                .await;
                let _ = sender
                    .send(WorkerEvent::Uploaded {
                        run_id: id,
                        segment,
                        result: result.map_err(|error| format!("{error:#}")),
                    })
                    .await;
            });
        }
        Ok(())
    }

    pub(super) fn uploaded(
        &mut self,
        id: &str,
        segment: u32,
        result: Result<(), String>,
    ) -> Result<()> {
        let upload = self.leasing.uploads.entry(id.to_owned()).or_default();
        upload.running = false;
        match result {
            Ok(()) => {
                upload.failures = 0;
                if let Some(mut lease) = self.leasing.leases.get(id).cloned() {
                    lease.uploaded = Some(segment);
                    self.put_lease(id, lease)?;
                }
            }
            Err(error) => {
                upload.failures += 1;
                tracing::warn!(run = id, %error, "cannot send a conversation to the origin");
            }
        }
        Ok(())
    }
}

/// Runs look their task up in the configuration. A leased task is there while
/// its run is, disabled, so that nothing here schedules it.
pub(super) fn add_leased(config: &mut Config, leases: &HashMap<String, Lease>) {
    for lease in leases.values() {
        let task = &lease.assignment.task;
        config
            .tasks
            .entry(task.id.clone())
            .or_insert_with(|| task.clone());
    }
}

fn has_result(run: &RunRecord) -> bool {
    run.finished_at.is_some()
        && run.report_stamp.is_some()
        && matches!(
            run.status,
            RunStatus::Success | RunStatus::NoChanges | RunStatus::Attention | RunStatus::Failed
        )
}

fn progress(mut run: RunRecord, lease: &Lease, pending: Option<PendingReport>) -> Progress {
    let report_pending = pending.is_some();
    let previous = match pending.map(|item| item.header) {
        Some(saved) if saved.segment == run.segment => {
            // A refused resume can change the local status without starting
            // a new segment. Send the outcome that belongs to the saved body.
            run.status = saved.status;
            run.started_at = saved.started_at;
            run.finished_at = Some(saved.finished_at);
            run.prompt_submitted = saved.prompt_submitted;
            run.saw_activity = saved.saw_activity;
            run.deadline = None;
            run.approval = None;
            None
        }
        previous => previous,
    };
    let omit_summary = has_result(&run) && (report_pending || lease.reported == Some(run.segment));
    Progress {
        id: run.id,
        paused: lease.paused,
        awaiting_stop: run.awaiting_stop,
        status: run.status,
        branch: run.branch,
        started_at: run.started_at,
        deadline: run.deadline,
        finished_at: run.finished_at,
        // A report already includes its summary, which can itself approach 1 MiB.
        summary: if omit_summary { None } else { run.summary },
        approval: run.approval,
        segment: run.segment,
        prompt_submitted: run.prompt_submitted,
        saw_activity: run.saw_activity,
        released: run.released,
        published: false,
        report_pending,
        previous,
        report: None,
    }
}

/// The origin treats an omitted run as lost. Reserve space for every status,
/// then fill the rest of the frame with the oldest unacknowledged results.
fn attach_reports(
    store: &Store,
    request: &mut Request,
    mut pending: Vec<(usize, DateTime<Utc>, bool)>,
) -> Result<()> {
    // Leave room for the RPC envelope, newline and a late AC-power update.
    const BUDGET: usize = MAX_REQUEST_BYTES as usize - 1024;
    let mut remaining = BUDGET.saturating_sub(json_len(request)?);
    pending.sort_unstable_by_key(|(_, at, _)| *at);
    for (index, _, more) in pending {
        let state = &mut request.runs[index];
        let segment = state
            .previous
            .as_ref()
            .map_or(state.segment, |previous| previous.segment);
        let text = store.report_body(&state.id, segment)?;
        // The JSON string can be much larger than the file after escaping.
        let bytes = json_len(&text)?;
        if bytes > remaining {
            break;
        }
        remaining -= bytes;
        state.report_pending = more;
        state.report = Some(text);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_push_is_remembered_by_the_checkout_that_made_it() {
        let root = tempfile::tempdir().unwrap();
        let repo = worktree::tests::repo_with_origin(root.path());
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "{args:?}");
        };
        let branch = "omp/1-docs-review";
        let git_path = Path::new("git");
        git(&["branch", branch]);
        assert!(!was_pushed(git_path, &repo, "origin", branch).await);
        git(&["push", "-q", "origin", branch]);
        assert!(was_pushed(git_path, &repo, "origin", branch).await);
        assert!(!was_pushed(git_path, &repo, "origin", "").await);
    }

    #[test]
    fn only_the_power_source_line_decides() {
        assert!(draws_from_ac(b"Now drawing from 'AC Power'\n"));
        assert!(!draws_from_ac(
            b"Now drawing from 'Battery Power'\n -InternalBattery-0 80%; not 'AC Power'\n"
        ));
        assert!(!draws_from_ac(b""));
    }

    #[test]
    fn shared_files_stay_inside_bin_and_replace_only_what_differs() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config.toml");
        let file = |path: &str, text: &str| SharedFile {
            path: path.into(),
            executable: true,
            text: text.into(),
        };
        std::fs::create_dir(root.path().join("bin")).unwrap();
        std::fs::write(root.path().join("bin/own.sh"), "own").unwrap();
        write_shared(&config, &[file("bin/check.sh", "one")]).unwrap();
        write_shared(&config, &[file("bin/check.sh", "two")]).unwrap();
        let check = root.path().join("bin/check.sh");
        assert_eq!(std::fs::read_to_string(&check).unwrap(), "two");
        assert_ne!(
            std::fs::metadata(&check).unwrap().permissions().mode() & 0o100,
            0
        );
        assert!(root.path().join("bin/own.sh").exists());
        for path in ["config.toml", "bin/../config.toml", "bin/.hidden", "bin/"] {
            assert!(write_shared(&config, &[file(path, "x")]).is_err(), "{path}");
        }
        assert!(!config.exists());
    }
}
