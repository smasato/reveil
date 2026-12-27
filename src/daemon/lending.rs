//! The origin's side of delegation: which queued runs wait for a worker, what
//! a worker's report changes here, and what becomes of a run whose worker
//! went away.
//!
//! A lent run keeps its row, task lock and history here but holds no
//! execution slot. Only its worker talks to the agent.

use super::*;
use crate::model::delegation::{
    Assignment, Load, Order, PROTOCOL, Placement, Progress, Reply, Request, SharedFile,
};
use crate::store::delegation::Loan;
use std::os::unix::fs::PermissionsExt;
use std::process::Stdio;

/// A worker reports every [`leasing::SYNC_SECS`]; allow a few misses.
const PRESENCE: TimeDelta = TimeDelta::seconds(45);
/// How long a task stays here after a worker could not start it.
const COOLDOWN: TimeDelta = TimeDelta::minutes(30);
/// Extra time after the grace period in which a worker stops its agent.
const RECLAIM_MARGIN: TimeDelta = TimeDelta::minutes(5);
const RECHECK: TimeDelta = TimeDelta::minutes(5);
/// A later machine of `workers` must be less busy than an earlier one by more
/// than this many points, so that small differences do not decide.
const LOAD_MARGIN: f64 = 10.;
/// Expected use by a run that started less than [`SETTLING`] ago. Its agent
/// reads before it builds or tests, so measurements do not show it yet.
/// Without this, every run of a full queue would go to the same machine.
const NEW_RUN_LOAD: f64 = 10.;
const SETTLING: TimeDelta = TimeDelta::minutes(5);
const REMOTE_TIMEOUT: Duration = Duration::from_secs(60);
/// Limit for all questions about one silent worker, so that rounds started
/// every [`RECHECK`] never overlap.
const LOOK_TIMEOUT: Duration = Duration::from_secs(240);
const PUBLISHED: &str = "its work is already published";
const CLAIMED: &str = "it has claimed work that it may have changed";
const UNCERTAIN: &str = "cannot tell whether its work is published";
/// Most of one check log that travels with an assignment.
const MAX_LOG_BYTES: usize = 256 * 1024;
/// Most of `bin/` that travels with one run.
const MAX_SHARED_BYTES: usize = 8 << 20;

/// Freeze the text files that the task's prompt and checks can call.
fn shared_files(config: &Path) -> Result<Vec<SharedFile>> {
    let dir = config.parent().unwrap_or(Path::new(".")).join("bin");
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).wrap_err_with(|| format!("read {}", dir.display())),
    };
    let mut files = Vec::new();
    let mut size = 0;
    for entry in entries {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let metadata = std::fs::metadata(entry.path())
            .wrap_err_with(|| format!("read {}", entry.path().display()))?;
        if !metadata.is_file() {
            continue;
        }
        let Ok(text) = String::from_utf8(std::fs::read(entry.path())?) else {
            continue;
        };
        size += text.len();
        if size > MAX_SHARED_BYTES {
            bail!("{} exceeds {MAX_SHARED_BYTES} bytes", dir.display());
        }
        files.push(SharedFile {
            path: format!("bin/{name}"),
            executable: metadata.permissions().mode() & 0o100 != 0,
            text,
        });
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(files)
}

#[derive(Default)]
pub(super) struct Lending {
    pub loans: HashMap<String, Loan>,
    peers: BTreeMap<String, Peer>,
    /// Automatic placement stays local after a failed start, across all peers.
    cooldown: HashMap<String, DateTime<Utc>>,
    checked: HashMap<String, DateTime<Utc>>,
    /// Loans whose last look for published work was inconclusive.
    uncertain: HashSet<String>,
    /// Workers could not report before this daemon started.
    pub since: Option<DateTime<Utc>>,
}

struct Peer {
    seen: DateTime<Utc>,
    capacity: usize,
    unavailable: Option<String>,
    low_providers: Vec<String>,
    load: Option<Load>,
    local_resources: BTreeMap<String, usize>,
}

impl Peer {
    fn online(&self, now: DateTime<Utc>) -> bool {
        now - self.seen <= PRESENCE
    }
}

fn loan_limit(loan: &Loan) -> TimeDelta {
    seconds(loan.grace_secs)
        .checked_add(&RECLAIM_MARGIN)
        .unwrap_or(TimeDelta::MAX)
}

fn seconds(value: u64) -> TimeDelta {
    i64::try_from(value)
        .ok()
        .and_then(TimeDelta::try_seconds)
        .unwrap_or(TimeDelta::MAX)
}

/// `~/...` for a path in the home directory, which differs between machines.
fn portable(path: &Path) -> PathBuf {
    std::env::var_os("HOME")
        .and_then(|home| {
            path.strip_prefix(home)
                .ok()
                .map(|rest| Path::new("~").join(rest))
        })
        .unwrap_or_else(|| path.to_path_buf())
}

fn invalid(message: impl Into<String>) -> eyre::Report {
    CommandError::new(ErrorCode::InvalidArguments, message).into()
}

/// Whether `heads`, the output of `git ls-remote`, has the branch of a run of
/// `task` that started at `since`. The branch is empty while the worker has
/// not reported its name.
fn has_branch(heads: &str, branch: &str, task: &str, since: DateTime<Utc>) -> bool {
    let slug = worktree::branch_slug(task);
    // The worker names the branch after its own clock.
    let earliest = (since - TimeDelta::minutes(2)).timestamp();
    heads
        .lines()
        .filter_map(|line| line.split_once("refs/heads/"))
        .any(|(_, name)| {
            if !branch.is_empty() {
                return name == branch;
            }
            name.strip_prefix("omp/")
                .and_then(|rest| rest.split_once('-'))
                .is_some_and(|(at, rest)| {
                    at.parse::<i64>().is_ok_and(|at| at >= earliest)
                        && rest.strip_prefix(slug.as_str()).is_some_and(|tail| {
                            tail.is_empty()
                                || tail.strip_prefix('-').is_some_and(|n| {
                                    !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())
                                })
                        })
                })
        })
}

/// Whether `run` has published work: its branch is on `remote`, or one of
/// the task's own checks finds it. An error means nobody can tell.
pub(super) async fn has_published(
    git: &Path,
    run: &RunRecord,
    remote: &str,
    checks: &[String],
    log: &Path,
) -> Result<bool> {
    let look = async {
        let heads = remote_heads(git, &run.repo, remote).await?;
        let started = run.first_started_at.unwrap_or(run.created_at);
        if has_branch(&heads, &run.branch, &run.task_id, started) {
            return Ok(true);
        }
        preflight::left_work(checks, run, log, preflight::COMMAND_TIMEOUT).await
    };
    tokio::time::timeout(LOOK_TIMEOUT, look)
        .await
        .wrap_err("looking for published work timed out")?
}

async fn remote_heads(git: &Path, repo: &Path, remote: &str) -> Result<String> {
    let output = tokio::process::Command::new(git)
        .arg("-C")
        .arg(repo)
        .args(["ls-remote", "--heads", remote, "refs/heads/omp/*"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(REMOTE_TIMEOUT, output)
        .await
        .wrap_err("git ls-remote timed out")??;
    if !output.status.success() {
        bail!(
            "git ls-remote failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

impl Engine {
    pub(super) fn recover_loans(&mut self) -> Result<()> {
        self.lending.loans = self.store.loans()?;
        let now = Utc::now();
        self.lending.cooldown = self.store.delegation_cooldowns(now)?;
        self.lending.since = Some(now);
        Ok(())
    }

    pub(super) fn is_lent(&self, run: &RunRecord) -> bool {
        self.lending.loans.contains_key(&run.id)
    }

    /// Whether `run` occupies an execution slot of this machine: it is
    /// starting or working here, or its interruption has not settled.
    pub(super) fn occupies_slot(&self, run: &RunRecord) -> bool {
        (run.status.holds_slot() || run.awaiting_stop) && !self.is_lent(run)
    }

    /// A pin decides the destination even before checks pass. It does not
    /// authorize a loan: `lend_next` separately requires completed checks.
    pub(super) fn awaited_worker(
        &self,
        run: &RunRecord,
        task: &Task,
        now: DateTime<Utc>,
    ) -> Result<Option<String>> {
        if run.requested_worker.is_none() && !self.checks_done(run, task) {
            return Ok(None);
        }
        self.willing_worker(run, task, now)
    }

    /// A pin may outlive the screening pool that made it possible. A passed
    /// screening is still usable; it needs no further slot here.
    pub(super) fn invalid_worker_pin(&self, run: &RunRecord, task: &Task) -> Option<String> {
        let worker = run.requested_worker.as_deref()?;
        (Some(worker) != self.config.settings.worker_id.as_deref()
            && Self::checks_need_slot(&self.config, task)
            && !self.checks_done(run, task))
        .then(|| {
            format!(
                "Manual run not started. Checks for worker {worker} need max_preflight_concurrent >= 1. Review the task and run again."
            )
        })
    }

    /// The worker that would take a run of `task` now, once the checks here
    /// pass, or `None` when the run belongs here.
    pub(super) fn willing_worker(
        &self,
        run: &RunRecord,
        task: &Task,
        now: DateTime<Utc>,
    ) -> Result<Option<String>> {
        let own = self.config.settings.worker_id.as_deref();
        if let Some(worker) = run.requested_worker.as_deref() {
            return Ok((Some(worker) != own).then(|| worker.to_owned()));
        }
        if task.workers.is_empty()
            || self
                .lending
                .cooldown
                .get(&task.id)
                .is_some_and(|until| now < *until)
        {
            return Ok(None);
        }
        let settings = if run.manual {
            self.store.manual_settings(&run.id)?
        } else {
            None
        };
        let provider = settings
            .as_ref()
            .map_or(task.model.as_deref(), |choice| choice.model.as_deref())
            .and_then(usage::provider_of);
        if self.config.settings.delegation.placement == Placement::Load {
            return self.least_busy_worker(run, task, provider, now);
        }
        for worker in &task.workers {
            if Some(worker.as_str()) == own {
                break;
            }
            if self.is_willing(worker, task, provider, now)? {
                return Ok(Some(worker.clone()));
            }
        }
        Ok(None)
    }

    fn is_willing(
        &self,
        worker: &str,
        task: &Task,
        provider: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        let Some(peer) = self.lending.peers.get(worker) else {
            return Ok(false);
        };
        Ok(peer.online(now)
            && peer.capacity > 0
            && peer.unavailable.is_none()
            && !provider.is_some_and(|p| peer.low_providers.iter().any(|low| low == p))
            && self.lent_resources(worker)?.full(task).is_none())
    }

    /// [`Placement::Load`]: `None` when this machine is the least busy one
    /// that can start the run, or when no machine can. This machine has its
    /// place in `workers`, or comes last. A machine whose load is unknown
    /// neither replaces an earlier one nor is replaced.
    fn least_busy_worker(
        &self,
        run: &RunRecord,
        task: &Task,
        provider: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<Option<String>> {
        let own = self
            .config
            .settings
            .worker_id
            .as_deref()
            .unwrap_or_default();
        let last = (!task.workers.iter().any(|worker| worker == own)).then_some(own);
        let tracked = self.store.tracked()?;
        let mut best: Option<(&str, Option<f64>)> = None;
        for machine in task.workers.iter().map(String::as_str).chain(last) {
            let able = if machine == own {
                self.has_room(run, task, &tracked, now)?
            } else {
                self.is_willing(machine, task, provider, now)?
            };
            if !able {
                continue;
            }
            let load = self.expected_load(machine, &tracked, now);
            let better = match best {
                None => true,
                Some((_, least)) => least
                    .zip(load)
                    .is_some_and(|(least, load)| load + LOAD_MARGIN < least),
            };
            if better {
                best = Some((machine, load));
            }
        }
        Ok(best
            .map(|(machine, _)| machine)
            .filter(|machine| *machine != own)
            .map(str::to_owned))
    }

    /// Whether a run of `task` could start here now.
    fn has_room(
        &self,
        run: &RunRecord,
        task: &Task,
        tracked: &[RunRecord],
        now: DateTime<Utc>,
    ) -> Result<bool> {
        let holders = || tracked.iter().filter(|run| self.occupies_slot(run));
        Ok(!self.backend_uncertain()
            && holders().count() < self.config.settings.max_concurrent
            && self
                .resource_use(&self.config, holders())
                .full(task)
                .is_none()
            && self.usage_admission(run, task, now)?.is_none())
    }

    /// The scarcer of CPU and memory on `machine`, in percent, with a share
    /// for each run that started too recently to show.
    fn expected_load(
        &self,
        machine: &str,
        tracked: &[RunRecord],
        now: DateTime<Utc>,
    ) -> Option<f64> {
        let local = Some(machine) == self.config.settings.worker_id.as_deref();
        let load = if local {
            self.load.current
        } else {
            self.lending.peers.get(machine)?.load
        }?;
        let new = tracked
            .iter()
            .filter(|run| {
                run.status.holds_slot()
                    && run.started_at.is_some_and(|at| now - at < SETTLING)
                    && match self.lending.loans.get(&run.id) {
                        Some(loan) => loan.worker == machine,
                        None => local,
                    }
            })
            .count();
        Some(load.cpu.max(load.memory) + new as f64 * NEW_RUN_LOAD)
    }

    /// Measure this machine while its load decides where runs execute.
    pub(super) fn measure_load(&mut self) {
        let settings = &self.config.settings;
        if settings.worker.is_some() || settings.delegation.placement == Placement::Load {
            self.load.sample();
        } else if self.load.current.is_some() {
            self.load = load::Meter::default();
        }
    }

    /// What [`Placement::Load`] compares, for the record of its choice.
    pub(super) fn describe_loads(&self, now: DateTime<Utc>) -> Result<Option<String>> {
        if self.config.settings.delegation.placement != Placement::Load {
            return Ok(None);
        }
        let tracked = self.store.tracked()?;
        let own = self.config.settings.worker_id.iter();
        let online = self
            .lending
            .peers
            .iter()
            .filter(|(_, peer)| peer.online(now));
        let loads: Vec<String> = own
            .chain(online.map(|(id, _)| id))
            .map(|id| match self.expected_load(id, &tracked, now) {
                Some(load) => format!("{id} {load:.0}%"),
                None => format!("{id} unknown"),
            })
            .collect();
        Ok(Some(loads.join(", ")))
    }

    /// Every check that decides whether the run starts has run here.
    fn checks_done(&self, run: &RunRecord, task: &Task) -> bool {
        (task.probe.is_empty() && task.preflight.is_empty())
            || matches!(self.screenings.get(&run.id), Some(Screening::Passed(_)))
    }

    /// The limits of `[settings.resource_limits]` apply to each machine alone.
    fn lent_resources(&self, worker: &str) -> Result<ResourceUse<'_>> {
        let tracked = self.store.tracked()?;
        let mut used = ResourceUse::new(
            &self.config,
            tracked.iter().filter(|run| {
                (run.status.holds_slot() || run.awaiting_stop)
                    && self
                        .lending
                        .loans
                        .get(&run.id)
                        .is_some_and(|loan| loan.worker == worker)
            }),
        );
        if let Some(peer) = self.lending.peers.get(worker) {
            for (name, count) in &peer.local_resources {
                let held = used.held.entry(name).or_default();
                *held = held.saturating_add(*count);
            }
        }
        Ok(used)
    }

    /// Why `run` still waits for `worker`, for `status`.
    pub(super) fn worker_wait(&self, worker: &str, now: DateTime<Utc>) -> String {
        match self.lending.peers.get(worker) {
            Some(peer) if peer.online(now) => match &peer.unavailable {
                Some(why) => format!("worker {worker} is unavailable: {why}"),
                None if peer.capacity == 0 => format!("worker {worker} is at capacity"),
                None => format!("waiting for worker {worker} to accept the run at its next report"),
            },
            Some(peer) => format!(
                "worker {worker} is offline; last report: {}",
                peer.seen.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
            ),
            None => format!("worker {worker} has not reported yet"),
        }
    }

    /// The machines a manual run of `task` can name, this one first.
    pub(super) fn worker_choices(
        &self,
        config: &Config,
        task: &Task,
        now: DateTime<Utc>,
    ) -> Vec<Value> {
        let Some(own) = &config.settings.worker_id else {
            return Vec::new();
        };
        let mut choices = vec![json!({"id": own, "local": true, "online": true})];
        if task.check_delegable().is_err() || Self::checks_need_slot(config, task) {
            return choices;
        }
        let named = config.tasks.values().flat_map(|task| &task.workers);
        let ids: std::collections::BTreeSet<&String> =
            named.chain(self.lending.peers.keys()).collect();
        for id in ids.into_iter().filter(|id| *id != own) {
            let last = self.lending.peers.get(id);
            let peer = last.filter(|peer| peer.online(now));
            choices.push(json!({
                "id": id,
                "local": false,
                "reported": last.is_some(),
                "online": peer.is_some(),
                "capacity": peer.map(|peer| peer.capacity),
                "unavailable": peer.and_then(|peer| peer.unavailable.as_ref()),
            }));
        }
        choices
    }

    /// Without screening slots a check runs only in an execution slot here.
    fn checks_need_slot(config: &Config, task: &Task) -> bool {
        config.settings.max_preflight_concurrent == 0
            && !(task.probe.is_empty() && task.preflight.is_empty())
    }

    pub(super) fn check_requested_worker(&self, task: &Task, worker: &str) -> Result<()> {
        let choices = self.worker_choices(&self.config, task, Utc::now());
        if choices.is_empty() {
            return Err(invalid("set settings.worker_id before choosing a machine"));
        }
        if choices.iter().any(|choice| choice["id"] == worker) {
            return Ok(());
        }
        if let Err(why) = task.check_delegable() {
            return Err(invalid(format!(
                "task {} cannot run on {worker}: {why}",
                task.id
            )));
        }
        if Self::checks_need_slot(&self.config, task) {
            return Err(invalid(format!(
                "task {} cannot run on {worker}: its checks need max_preflight_concurrent >= 1",
                task.id
            )));
        }
        let known: Vec<_> = choices.iter().filter_map(|c| c["id"].as_str()).collect();
        Err(invalid(format!(
            "unknown machine {worker}; known machines: {}",
            known.join(", ")
        )))
    }

    pub(super) fn worker_status(&self, now: DateTime<Utc>) -> Vec<Value> {
        self.lending
            .peers
            .iter()
            .map(|(id, peer)| {
                let mut runs: Vec<&str> = self
                    .lending
                    .loans
                    .iter()
                    .filter(|(_, loan)| loan.worker == *id && !loan.revoked)
                    .map(|(run, _)| run.as_str())
                    .collect();
                runs.sort_unstable();
                let online = peer.online(now);
                json!({
                    "id": id,
                    "online": online,
                    "last_seen_at": peer.seen,
                    "capacity": if online { peer.capacity } else { 0 },
                    "unavailable": peer.unavailable.as_ref().filter(|_| online),
                    "low_providers": if online { peer.low_providers.as_slice() } else { &[] },
                    "load": peer.load.filter(|_| online),
                    "runs": runs,
                })
            })
            .collect()
    }

    pub(super) fn worker_sync(&mut self, request: Request, now: DateTime<Utc>) -> Result<Reply> {
        let Some(origin) = self.config.settings.worker_id.clone() else {
            return Err(invalid("the origin has no settings.worker_id"));
        };
        if request.protocol != PROTOCOL {
            return Err(invalid(format!(
                "delegation protocol {} does not match the origin's {PROTOCOL}; update reveil on both machines",
                request.protocol
            )));
        }
        let worker = request.worker;
        if !config::valid_worker_id(&worker) || worker == origin {
            return Err(invalid(format!(
                "'{worker}' cannot be a worker of {origin}"
            )));
        }
        self.lending.peers.insert(
            worker.clone(),
            Peer {
                seen: now,
                capacity: request.capacity,
                unavailable: request.unavailable,
                low_providers: request.low_providers,
                load: request.load,
                local_resources: request.local_resources,
            },
        );
        let mut orders = BTreeMap::new();
        for mut progress in request.runs {
            let order = self.absorb(&worker, &mut progress, now)?;
            orders.insert(progress.id, order);
        }
        let mut redeliver = None;
        for (id, mut loan) in self.lending.loans.clone() {
            if loan.worker != worker || orders.contains_key(&id) {
                continue;
            }
            let run = self.record(&id)?;
            if loan.revoked || run.released || run.status.is_success() {
                // The worker has forgotten a run that is over here.
                self.end_loan(&id)?;
            } else if !loan.accepted
                && let Some(reason) = request.refused.get(&id)
            {
                self.take_back(
                    run,
                    &format!("worker {worker} could not start it: {reason}"),
                    now,
                )?;
            } else if loan.accepted {
                if !loan.lost {
                    loan.lost = true;
                    self.put_loan(&id, loan)?;
                }
            } else if loan.stop {
                self.end_loan(&id)?;
                self.finish_queued(
                    run,
                    RunStatus::Cancelled,
                    now,
                    format!("cancelled before worker {worker} started it"),
                    "delegated run cancelled before the worker accepted it",
                    RunEvent::State,
                )?;
            } else if redeliver.is_none() {
                // A lost reply must never pick up new instructions or settings.
                let Some(offer) = self.store.offered_assignment(&id)? else {
                    // An older daemon may already have sent an offer that we
                    // cannot reconstruct. Do not start a second copy.
                    let mut run = run;
                    loan.revoked = true;
                    run.status = RunStatus::Interrupted;
                    run.finished_at = Some(now);
                    run.deadline = None;
                    run.summary = Some(format!(
                        "the original assignment is unavailable; check worker {worker} before clearing the run"
                    ));
                    self.atomically(|engine| {
                        engine.store.put_loan(&id, &loan)?;
                        engine.persist_alert(
                            &mut run,
                            "could not repeat the original assignment",
                            RunEvent::State,
                        )
                    })?;
                    self.lending.loans.insert(id, loan);
                    continue;
                };
                loan.contact = now;
                self.put_loan(&id, loan)?;
                redeliver = Some(offer);
            }
        }
        let assignment = match redeliver {
            Some(offer) => Some(offer),
            None if request.capacity > 0 => self.lend_next(&worker, now)?,
            None => None,
        };
        let grace_secs = assignment
            .as_ref()
            .map_or(self.config.settings.delegation.grace_secs, |a| {
                self.lending.loans[&a.run.id].grace_secs
            });
        Ok(Reply {
            protocol: PROTOCOL,
            origin,
            grace_secs,
            orders,
            assignment: assignment.map(Box::new),
            refusal: None,
            files: Vec::new(),
        })
    }

    fn put_loan(&mut self, id: &str, loan: Loan) -> Result<()> {
        self.store.put_loan(id, &loan)?;
        self.lending.loans.insert(id.to_owned(), loan);
        Ok(())
    }

    fn end_loan(&mut self, id: &str) -> Result<()> {
        self.store.delete_loan(id)?;
        self.forget_loan(id);
        Ok(())
    }

    fn forget_loan(&mut self, id: &str) {
        self.lending.loans.remove(id);
        self.lending.checked.remove(id);
        self.lending.uncertain.remove(id);
    }

    /// Lend the first queued run that waits for `worker` and may start.
    fn lend_next(&mut self, worker: &str, now: DateTime<Utc>) -> Result<Option<Assignment>> {
        if self.config_error.is_some() || self.global_stop().is_some() {
            return Ok(None);
        }
        let config = Arc::clone(&self.config);
        for run in self.dispatch_batch(now)?.queue {
            let Some(task) = config.tasks.get(&run.task_id) else {
                continue;
            };
            if self.is_screening_running(&run)
                || self.needs_screening(&run, task)
                || !self.checks_done(&run, task)
                || self.awaited_worker(&run, task, now)?.as_deref() != Some(worker)
                || self.lent_resources(worker)?.full(task).is_some()
            {
                continue;
            }
            // Dispatch settles a run that may not start at all.
            let start = matches!(
                self.admission(&run, &config, None, now)?,
                Admission::Start(_)
            );
            if start && let Some(offer) = self.lend(run, task, worker, now)? {
                return Ok(Some(offer));
            }
        }
        Ok(None)
    }

    /// Reserve `run` for `worker`. `None` when its finished checks turn out
    /// to need no agent.
    fn lend(
        &mut self,
        mut run: RunRecord,
        task: &Task,
        worker: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<Assignment>> {
        let loads = self
            .describe_loads(now)?
            .map(|loads| format!(" (load: {loads})"))
            .unwrap_or_default();
        let screened = self.take_screened(&run.id);
        run.repo = task.repo.clone();
        run.timeout_secs = task.timeout_secs;
        run.summary = None;
        run.worker_id = Some(worker.to_owned());
        let loan = Loan {
            worker: worker.to_owned(),
            grace_secs: self.config.settings.delegation.grace_secs,
            accepted: false,
            lost: false,
            report_pending: false,
            reported: None,
            stop: false,
            revoked: false,
            published: false,
            contact: now,
        };
        let offer = self.atomically(|engine| {
            engine.reserve_slot(&mut run, task, screened.as_ref().map(|s| s.elapsed), now)?;
            let stop = engine.settle_checks(&run, task, screened)?;
            let mut run = engine.record(&run.id)?;
            if let Some(stop) = stop {
                run.worker_id = engine.config.settings.worker_id.clone();
                engine.apply_preflight_stop(&mut run, stop, now)?;
                return Ok(None);
            }
            engine.persist(
                &mut run,
                &format!("run delegated to worker {worker}{loads}"),
            )?;
            let offer = engine.assignment(run, task)?;
            let files = shared_files(&engine.paths.config).map_err(|error| format!("{error:#}"));
            engine.store.put_loan(&offer.run.id, &loan)?;
            engine.store.save_offer(&offer, files)?;
            Ok(Some(offer))
        })?;
        if let Some(offer) = &offer {
            self.lending.loans.insert(offer.run.id.clone(), loan);
            if let Some(peer) = self.lending.peers.get_mut(worker) {
                peer.capacity = peer.capacity.saturating_sub(1);
            }
        }
        Ok(offer)
    }

    /// Commit what the screening saw, as a launch here does before it creates
    /// a worktree.
    fn settle_checks(
        &mut self,
        run: &RunRecord,
        task: &Task,
        screened: Option<Box<Screened>>,
    ) -> Result<Option<preflight::Stop>> {
        let Some(screened) = screened else {
            return Ok(None);
        };
        let follow_up = screened.follow_up;
        let directory = self.paths.run_dir(&run.id);
        let seen = preflight::Checks::resume(
            task,
            &run.id,
            self.local_trigger(run, follow_up.is_some())?,
            follow_up.as_ref(),
            &directory,
            screened.checks,
        )
        .seen(false)?;
        Ok(match seen {
            preflight::Seen::Nothing => None,
            preflight::Seen::Inconclusive(reason) if run.polled => Some(preflight::Stop::Failed(
                format!("Poll inconclusive: {reason}"),
            )),
            preflight::Seen::Inconclusive(reason) => {
                self.record_inconclusive(&run.id, &reason)?;
                None
            }
            preflight::Seen::Candidates { items, fingerprint } => {
                let total = items.len();
                let pending = self.record_candidates(&run.id, &fingerprint, items)?;
                if pending.is_empty() {
                    Some(preflight::Stop::NothingToDo(format!(
                        "No pending candidates ({total} already reviewed)"
                    )))
                } else {
                    std::fs::write(
                        directory.join(leasing::PENDING),
                        serde_json::to_vec(&pending)?,
                    )?;
                    None
                }
            }
            preflight::Seen::Inputs { key, fingerprint } => self
                .record_inputs(&run.id, key, &fingerprint, None)?
                .map(|previous| preflight::Stop::Unchanged(unchanged_summary(previous))),
        })
    }

    /// Capture all execution inputs once, after the checks have settled.
    fn assignment(&self, run: RunRecord, task: &Task) -> Result<Assignment> {
        let directory = self.paths.run_dir(&run.id);
        let read = |name: &str| -> Result<Option<String>> {
            match std::fs::read(directory.join(name)) {
                Ok(bytes) => Ok(Some(
                    String::from_utf8_lossy(&bytes[..bytes.len().min(MAX_LOG_BYTES)]).into_owned(),
                )),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error.into()),
            }
        };
        let mut logs = BTreeMap::new();
        for name in ["probe.log", "preflight.log"] {
            if let Some(text) = read(name)? {
                logs.insert(name.to_owned(), text);
            }
        }
        Ok(Assignment {
            memory: self.store.task_memory(task)?,
            hold: self.store.task_hold(task)?,
            follow_up: self.store.run_follow_up(&run.id)?,
            pulled: self.store.was_pulled(&run.id)?,
            settings: if run.manual {
                self.store.manual_settings(&run.id)?
            } else {
                None
            },
            candidates: read(leasing::PENDING)?,
            logs,
            run,
            resource_limits: task
                .resources
                .iter()
                .filter_map(|name| self.config.settings.resource_limits.get_key_value(name))
                .map(|(name, limit)| (name.clone(), *limit))
                .collect(),
            shared_locks: self.config.settings.delegation.shared_locks.clone(),
            task: Task {
                repo: portable(&task.repo),
                enabled: false,
                poll_interval_secs: None,
                poll_windows: None,
                max_poll_failures: None,
                max_poll_unchecked_secs: None,
                loop_interval_secs: 0,
                loop_windows: None,
                probe: Vec::new(),
                preflight: Vec::new(),
                inputs: Vec::new(),
                workers: Vec::new(),
                reclaim_checks: Vec::new(),
                budget: None,
                max_unchecked_secs: None,
                max_start_delay_secs: None,
                ..task.clone()
            },
        })
    }

    /// Record what the worker says about one run.
    fn absorb(
        &mut self,
        worker: &str,
        progress: &mut Progress,
        now: DateTime<Utc>,
    ) -> Result<Order> {
        let Some(mut run) = self.store.get(&progress.id)? else {
            return Ok(Order::Revoked);
        };
        // A clear can race a resume which the worker has not reported yet.
        // Do not acknowledge that live segment as a completed run.
        let settled = if run.worker_id.as_deref() == Some(worker)
            && progress.finished_at.is_some()
            && !progress.awaiting_stop
            && progress.segment == run.segment
            && progress.previous.is_none()
            && (run.report_stamp.is_some()
                || (progress.report.is_none()
                    && !progress.report_pending
                    && !progress.status.is_success()))
        {
            Order::Settled
        } else {
            Order::Revoked
        };
        let Some(mut loan) = self.lending.loans.get(&run.id).cloned() else {
            return Ok(settled);
        };
        if loan.worker != worker || loan.revoked {
            return Ok(Order::Revoked);
        }
        if progress
            .previous
            .as_ref()
            .is_some_and(|previous| previous.segment >= progress.segment)
            || (progress.previous.is_none()
                && progress.report.is_some()
                && (!matches!(
                    progress.status,
                    RunStatus::Success
                        | RunStatus::NoChanges
                        | RunStatus::Failed
                        | RunStatus::Attention
                ) || progress.finished_at.is_none()
                    || progress.awaiting_stop
                    || progress.paused))
        {
            return Err(invalid("report does not describe a completed segment"));
        }
        let segment = progress
            .previous
            .as_ref()
            .map_or(progress.segment, |previous| previous.segment);
        let confirmed = loan.reported.is_some_and(|last| segment <= last)
            || (run.report_stamp.is_some() && run.segment == segment && run.finished_at.is_some());
        // Save the pending flag before touching the result file. A failed
        // transfer or a crash in the next transaction must not invite reclaim.
        loan.report_pending |= (progress.report_pending && progress.previous.is_some())
            || (!confirmed
                && (progress.report_pending
                    || progress.report.is_some()
                    || progress.previous.is_some()
                    || progress.status.is_success()
                    || (progress.status == RunStatus::Attention
                        && progress.finished_at.is_some()
                        && progress.summary.is_none())));
        loan.lost = false;
        self.lending.checked.remove(&run.id);
        self.lending.uncertain.remove(&run.id);
        loan.accepted = true;
        loan.published |= progress.published;
        loan.contact = now;
        let interrupted = loan.stop;
        self.put_loan(&run.id, loan.clone())?;
        if run.released {
            self.end_loan(&run.id)?;
            return Ok(settled);
        }
        let sent = progress.report.is_some();
        if let Some(text) = progress.report.take()
            && !confirmed
        {
            loan.reported = Some(segment);
            loan.report_pending = progress.report_pending;
            let saved = self.atomically(|engine| {
                engine.receive_report(&mut run, progress, text)?;
                engine.store.put_loan(&run.id, &loan)
            });
            if let Err(error) = saved {
                tracing::warn!(run = %run.id, segment, %error, "cannot commit worker result; will retry");
                return Ok(Order::RetryReport);
            }
            self.lending.loans.insert(run.id.clone(), loan);
        }
        if progress.previous.is_some() {
            // Keep observing the current turn, without committing any later
            // outcome until all earlier reports have been acknowledged.
            if !progress.paused
                && (progress.finished_at.is_none()
                    || (!progress.report_pending && !progress.status.is_success()))
                && progress.segment >= run.segment
            {
                self.mirror(&mut run, progress)?;
            }
            if interrupted && (progress.paused || progress.finished_at.is_none()) {
                return Ok(Order::Stop);
            }
            return Ok(if sent || confirmed {
                Order::Reported(segment)
            } else {
                Order::SendReport
            });
        }
        if !sent && !confirmed && self.lending.loans[&run.id].report_pending {
            return Ok(if progress.report_pending {
                Order::SendReport
            } else {
                Order::RetryReport
            });
        }
        if progress.segment < run.segment {
            return Ok(if sent {
                Order::Reported(segment)
            } else {
                Order::Keep
            });
        }
        if progress.paused {
            return Ok(if interrupted {
                Order::Stop
            } else {
                Order::Keep
            });
        }
        let ended = progress
            .status
            .needs_recovery(progress.finished_at.is_some())
            || progress.status == RunStatus::Cancelled;
        // A person who stopped the run does not want it to start over. Once
        // that is recorded here, a repeated report changes nothing.
        if ended
            && !sent
            && !progress.awaiting_stop
            && !interrupted
            && (run.status.holds_slot() || run.awaiting_stop)
            && !progress.prompt_submitted
            && progress.segment == 0
        {
            run.awaiting_stop = false;
            let why = progress.summary.as_deref().unwrap_or("no summary");
            self.take_back(
                run,
                &format!("worker {worker} could not start it: {why}"),
                now,
            )?;
            return Ok(Order::Revoked);
        }
        if !sent && !confirmed {
            self.mirror(&mut run, progress)?;
        }
        if progress.released && !run.released {
            run.released = true;
            self.persist(&mut run, &format!("task lock released on worker {worker}"))?;
        }
        if run.released || run.status.is_success() {
            self.end_loan(&run.id)?;
            return Ok(Order::Settled);
        }
        if interrupted && (run.awaiting_stop || run.controls().allows(RunAction::Interrupt)) {
            return Ok(Order::Stop);
        }
        if interrupted && let Some(mut loan) = self.lending.loans.get(&run.id).cloned() {
            // Only now is the end recorded here. Forgetting the interruption
            // earlier would let a crash in between start the run over.
            loan.stop = false;
            self.put_loan(&run.id, loan)?;
        }
        Ok(if sent || (confirmed && progress.report_pending) {
            Order::Reported(segment)
        } else {
            Order::Keep
        })
    }

    /// Validate before replacing any file. The caller commits the receipt
    /// together with the result, its event and any task-level effects.
    fn receive_report(
        &mut self,
        run: &mut RunRecord,
        progress: &Progress,
        text: String,
    ) -> Result<()> {
        let report = report::parse_result(text)?;
        let mut earlier;
        let (target, status, finished, reporter) = if let Some(previous) = &progress.previous {
            earlier = run.clone();
            earlier.branch.clone_from(&progress.branch);
            earlier.segment = previous.segment;
            earlier.started_at = previous.started_at;
            earlier.prompt_submitted = previous.prompt_submitted;
            earlier.saw_activity = previous.saw_activity;
            earlier.awaiting_stop = false;
            earlier.approval = None;
            (
                &mut earlier,
                previous.status,
                previous.finished_at,
                Reporter::PreviousSegment,
            )
        } else {
            self.copy_progress(run, progress)?;
            (
                run,
                progress.status,
                progress.finished_at.expect("validated completed result"),
                Reporter::Worker,
            )
        };
        if report.status() != status {
            bail!("worker result does not match its reported status");
        }
        let mut directory = self.paths.run_dir(&target.id);
        if target.segment > 0 {
            directory.push(format!("segment-{}", target.segment));
        }
        private_dir(&directory)?;
        target.result_path = directory.join("result.json");
        std::fs::write(&target.result_path, &report.content)?;
        let stamp =
            file_stamp(&target.result_path)?.ok_or_else(|| eyre!("worker result disappeared"))?;
        self.commit_report(target, report, Some(stamp), finished, reporter)
    }

    fn copy_progress(&mut self, run: &mut RunRecord, progress: &Progress) -> Result<()> {
        let submitted = progress.prompt_submitted && !run.prompt_submitted;
        run.branch.clone_from(&progress.branch);
        run.started_at = progress.started_at;
        run.deadline = progress.deadline;
        run.segment = progress.segment;
        run.prompt_submitted = progress.prompt_submitted;
        run.saw_activity = progress.saw_activity;
        run.awaiting_stop = progress.awaiting_stop;
        run.approval.clone_from(&progress.approval);
        if submitted {
            self.persist_event(
                run,
                "prompt submission intent committed",
                RunEvent::PromptSubmissionIntent,
            )?;
        }
        Ok(())
    }

    /// Copy the worker's state into the run here. A repeated report changes
    /// nothing and leaves no event.
    fn mirror(&mut self, run: &mut RunRecord, progress: &Progress) -> Result<()> {
        let outcome_known = run.status == progress.status
            && run.segment == progress.segment
            && run.awaiting_stop == progress.awaiting_stop
            && (!run.awaiting_stop || run.summary == progress.summary)
            && run.finished_at == progress.finished_at;
        if progress.finished_at.is_some() && outcome_known {
            return Ok(());
        }
        let submitted = progress.prompt_submitted && !run.prompt_submitted;
        let before = run.clone();
        self.copy_progress(run, progress)?;
        run.status = progress.status;
        run.finished_at = progress.finished_at;
        run.summary.clone_from(&progress.summary);
        if progress.finished_at.is_none() || before.segment != run.segment {
            run.artifacts.clear();
            run.report_stamp = None;
        }
        let unchanged = !submitted
            && before.status == run.status
            && before.segment == run.segment
            && before.branch == run.branch
            && before.deadline == run.deadline
            && before.saw_activity == run.saw_activity
            && before.awaiting_stop == run.awaiting_stop
            && before.summary == run.summary
            && before.approval == run.approval
            && before.finished_at == run.finished_at;
        if unchanged {
            return Ok(());
        }
        let event = if run.status == RunStatus::Attention && before.status != run.status {
            RunEvent::HumanWait
        } else {
            RunEvent::State
        };
        self.persist_event(run, "state reported by the run's worker", event)
    }

    /// The worker will not do this run. A run that named its worker fails;
    /// any other starts over on this machine.
    fn take_back(&mut self, mut run: RunRecord, why: &str, now: DateTime<Utc>) -> Result<()> {
        if run.requested_worker.is_none() {
            let until = now + COOLDOWN;
            self.store.keep_local_until(&run.task_id, until)?;
            self.lending.cooldown.insert(run.task_id.clone(), until);
            return self.start_over(run, why, now);
        }
        self.revoke_loan(&run.id)?;
        run.status = RunStatus::Failed;
        run.released = true;
        run.finished_at = Some(now);
        run.deadline = None;
        run.summary = Some(why.to_owned());
        self.persist_alert(
            &mut run,
            "the requested machine could not start the run",
            RunEvent::State,
        )
    }

    fn revoke_loan(&mut self, id: &str) -> Result<()> {
        if let Some(mut loan) = self.lending.loans.get(id).cloned() {
            loan.revoked = true;
            self.put_loan(id, loan)?;
        }
        Ok(())
    }

    /// Close `run` and queue its work again under a new ID. The old ID is
    /// what tells a returning worker that its run is over.
    fn start_over(&mut self, mut run: RunRecord, why: &str, now: DateTime<Utc>) -> Result<()> {
        if self
            .lending
            .loans
            .get(&run.id)
            .is_some_and(|loan| loan.stop)
        {
            return self.close_stopped(run, now).map(drop);
        }
        let started = run.prompt_submitted;
        self.atomically(|engine| {
            if let Some(loan) = engine.lending.loans.get(&run.id) {
                engine.store.put_loan(
                    &run.id,
                    &Loan {
                        revoked: true,
                        ..loan.clone()
                    },
                )?;
            }
            run.status = if started {
                RunStatus::Interrupted
            } else {
                RunStatus::Cancelled
            };
            run.released = true;
            run.finished_at = Some(now);
            run.deadline = None;
            run.summary = Some(why.to_owned());
            engine.persist(&mut run, "delegated run withdrawn from the worker")?;
            engine.queue_again(&run, now)
        })?;
        if let Some(loan) = self.lending.loans.get_mut(&run.id) {
            loan.revoked = true;
        }
        Ok(())
    }

    /// Interrupt a lent run: its worker does it at the next exchange. When
    /// the worker is long gone, close the run here instead.
    pub(super) fn stop_lent(&mut self, mut run: RunRecord) -> Result<RunRecord> {
        let now = Utc::now();
        let mut loan = self.lending.loans[&run.id].clone();
        if now - loan.contact > loan_limit(&loan) {
            return self.close_stopped(run, now);
        }
        loan.stop = true;
        run.summary = Some(format!(
            "waiting for worker {} to stop the agent",
            loan.worker
        ));
        self.put_loan(&run.id, loan)?;
        self.persist(&mut run, "interruption requested from the run's worker")?;
        Ok(run)
    }

    /// End a run that someone interrupted and whose worker cannot confirm it.
    /// Like any interrupted run it keeps its task locked until it is cleared.
    fn close_stopped(&mut self, mut run: RunRecord, now: DateTime<Utc>) -> Result<RunRecord> {
        self.revoke_loan(&run.id)?;
        run.status = RunStatus::Interrupted;
        run.finished_at = Some(now);
        run.deadline = None;
        run.summary = Some(format!(
            "worker {} is offline; stop not confirmed. Check the worker before clearing the run",
            run.worker_id.as_deref().unwrap_or_default()
        ));
        self.persist(
            &mut run,
            "delegated run interrupted without confirmation from the worker",
        )?;
        Ok(run)
    }

    /// Normal clear never acknowledges a stop. Require an explicit check on
    /// the worker, and reject it if the worker has since reported the run.
    pub(super) fn confirm_stopped(
        &mut self,
        id: &str,
        expected: Option<RunGuard>,
    ) -> Result<RunRecord> {
        let mut run = self.record(id)?;
        if expected.is_some_and(|guard| !guard.matches(run.status, run.segment)) {
            return Err(CommandError::new(
                ErrorCode::StateChanged,
                format!("run {id} changed; clear cancelled"),
            )
            .into());
        }
        if !self
            .store
            .lost_stop(&run, self.config.settings.worker_id.as_deref())?
        {
            return Err(CommandError::new(
                ErrorCode::DaemonRejected,
                format!("run {id} has no pending stop lost by its worker"),
            )
            .into());
        }
        run.awaiting_stop = false;
        run.released = true;
        run.summary =
            Some("operator confirmed the agent stopped on the worker and cleared the run".into());
        self.atomically(|engine| {
            engine.store.delete_loan(id)?;
            engine.persist(
                &mut run,
                "operator confirmed stop after the worker lost its run record",
            )
        })?;
        self.forget_loan(id);
        Ok(run)
    }

    /// Find lent runs whose worker has been silent for so long that it must
    /// have stopped the agent, and look for work it already published.
    pub(super) fn check_silent_workers(&mut self, now: DateTime<Utc>) -> Result<()> {
        let since = self.lending.since.unwrap_or(now);
        let silent: Vec<String> = self
            .lending
            .loans
            .iter()
            .filter(|(id, loan)| {
                !loan.revoked
                    && !loan.report_pending
                    && (loan.lost || now - loan.contact.max(since) > loan_limit(loan))
                    && self
                        .lending
                        .checked
                        .get(*id)
                        .is_none_or(|at| now - *at >= RECHECK)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in silent {
            let mut run = self.record(&id)?;
            let lost = self.lending.loans[&id].lost;
            if lost && run.awaiting_stop {
                // Keep the loan for a returning worker and keep every lock
                // until it or a person confirms that the agent really stopped.
                self.lending.checked.insert(id.clone(), now);
                let worker = &self.lending.loans[&id].worker;
                let message = format!(
                    "worker {worker} lost this run; verify the agent stopped there before running reveil clear {id} --confirm-stopped"
                );
                if run.summary.as_deref() != Some(&message) {
                    run.summary = Some(message);
                    self.persist_alert(&mut run, "worker lost a pending stop", RunEvent::State)?;
                }
                continue;
            }
            if self.lending.loans[&id].stop && run.controls().allows(RunAction::Interrupt) {
                self.close_stopped(run, now)?;
                continue;
            }
            // A run that waits for a person has nothing to repeat.
            if !run.status.holds_slot() && !lost {
                continue;
            }
            self.lending.checked.insert(id.clone(), now);
            if self.lending.loans[&id].published && run.status.holds_slot() {
                self.keep_waiting(run, lost, Some(PUBLISHED))?;
                continue;
            }
            if run.status.holds_slot() && self.store.has_claims(&id)? {
                self.keep_waiting(run, lost, Some(CLAIMED))?;
                continue;
            }
            if run.requested_worker.is_some() || !run.status.holds_slot() {
                self.keep_waiting(run, lost, None)?;
                continue;
            }
            let git = self.tools.git.clone();
            let (remote, checks) = self.config.tasks.get(&run.task_id).map_or_else(
                || ("origin".to_owned(), Vec::new()),
                |task| (task.base_remote.clone(), task.reclaim_checks.clone()),
            );
            let log = self.paths.run_dir(&id).join("reclaim.log");
            let sender = self.worker_tx.clone();
            tokio::spawn(async move {
                let published = has_published(&git, &run, &remote, &checks, &log)
                    .await
                    .map_err(|error| format!("{error:#}"));
                let _ = sender
                    .send(WorkerEvent::LentBranch {
                        run_id: run.id,
                        published,
                    })
                    .await;
            });
        }
        Ok(())
    }

    pub(super) fn lent_branch(
        &mut self,
        id: &str,
        published: Result<bool, String>,
        now: DateTime<Utc>,
    ) -> Result<()> {
        // The worker may have reported during the search.
        let Some(mut loan) = self
            .lending
            .loans
            .get(id)
            .filter(|loan| !loan.revoked && !loan.report_pending)
            .cloned()
        else {
            return Ok(());
        };
        if published == Ok(true) && !loan.published {
            loan.published = true;
            self.put_loan(id, loan.clone())?;
        }
        let lost = loan.lost;
        if !lost && now - loan.contact <= loan_limit(&loan) {
            return Ok(());
        }
        let run = self.record(id)?;
        if !run.status.holds_slot() {
            return Ok(());
        }
        match published {
            // The interruption may have come during the search.
            _ if loan.stop => self.close_stopped(run, now).map(drop),
            _ if loan.published => self.keep_waiting(run, lost, Some(PUBLISHED)),
            _ if self.store.has_claims(id)? => self.keep_waiting(run, lost, Some(CLAIMED)),
            Ok(_) => {
                let why = format!("worker {} did not come back", loan.worker);
                self.start_over(run, &why, now)
            }
            Err(error) => {
                tracing::warn!(run = id, %error, "cannot tell whether a silent worker published its work");
                // One failure is often gone at the next look.
                if self.lending.uncertain.insert(id.to_owned()) {
                    return Ok(());
                }
                self.say_waiting(run, UNCERTAIN)
            }
        }
    }

    /// Repeating the work here could duplicate it. Say so once.
    fn keep_waiting(&mut self, mut run: RunRecord, lost: bool, why: Option<&str>) -> Result<()> {
        let worker = run.worker_id.clone().unwrap_or_default();
        if lost {
            self.end_loan(&run.id)?;
            run.status = RunStatus::Interrupted;
            run.finished_at = Some(Utc::now());
            run.deadline = None;
            run.summary = Some(format!(
                "worker {worker} no longer knows this run; review its branch, then clear the run"
            ));
            return self.persist_alert(
                &mut run,
                "the run's worker lost its state",
                RunEvent::State,
            );
        }
        self.say_waiting(run, why.unwrap_or("the run was requested on that worker"))
    }

    fn say_waiting(&mut self, mut run: RunRecord, why: &str) -> Result<()> {
        let worker = run.worker_id.as_deref().unwrap_or_default();
        let summary = format!("waiting for worker {worker} to come back: {why}");
        if run.summary.as_deref() == Some(summary.as_str()) {
            return Ok(());
        }
        run.summary = Some(summary);
        self.persist_alert(
            &mut run,
            "the run's worker is offline; its work is not repeated",
            RunEvent::State,
        )
    }

    /// Serialize installation with the database update. The CLI may lose its
    /// connection, so it never owns the previous copy of the conversation.
    pub(super) fn adopt_sessions(
        &mut self,
        id: &str,
        upload: &str,
        transcript: &Path,
    ) -> Result<Value> {
        let mut run = self.record(id)?;
        if run.worker_id.is_none() || run.worker_id == self.config.settings.worker_id {
            return Err(invalid(format!("run {id} was not delegated to a worker")));
        }
        if ulid::Ulid::from_string(upload).is_err() {
            return Err(invalid("invalid conversation upload ID"));
        }
        let directory = self.paths.run_dir(id);
        let incoming = directory.join(format!(".sessions-{upload}"));
        let mut staged = incoming.clone();
        let safe = transcript.starts_with("sessions")
            && transcript.components().all(|part| {
                let std::path::Component::Normal(name) = part else {
                    return false;
                };
                staged.push(name);
                !staged.is_symlink()
            });
        if !safe || !staged.is_file() {
            return Err(invalid(format!(
                "run {id} has no conversation {}",
                transcript.display()
            )));
        }
        let sessions = directory.join("sessions");
        let previous = directory.join(format!(".previous-{upload}"));
        let replacing = sessions.try_exists()?;
        if replacing {
            std::fs::rename(&sessions, &previous)?;
        }
        let restore = || -> Result<()> {
            if replacing {
                std::fs::rename(&previous, &sessions).wrap_err_with(|| {
                    format!("restore conversation from {}", previous.display())
                })?;
            }
            Ok(())
        };
        let incoming_sessions = incoming.join("sessions");
        if let Err(error) = std::fs::rename(&incoming_sessions, &sessions) {
            restore()?;
            return Err(error.into());
        }
        run.native_session = Some(NativeSession {
            source: "reveil:omp".into(),
            agent: "omp".into(),
            kind: "path".into(),
            value: directory.join(transcript).to_string_lossy().into_owned(),
        });
        // Not a state transition: keep the revision other checks compare.
        if let Err(error) = self
            .store
            .save(&run, "conversation received from the run's worker")
        {
            std::fs::rename(&sessions, incoming_sessions)?;
            restore()?;
            return Err(error);
        }
        if replacing && let Err(error) = std::fs::remove_dir_all(&previous) {
            tracing::warn!(run = id, %error, "cannot remove previous conversation");
        }
        self.budgets.invalidate(&run.task_id);
        Ok(json!({"id": id, "received": true}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_published_branch_is_found_by_name_or_by_task_and_time() {
        let since = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let heads = "aaaa\trefs/heads/omp/1800000030-docs-review-2\n\
                     bbbb\trefs/heads/omp/1799990000-link-check\n";
        let found = |branch: &str, task: &str| has_branch(heads, branch, task, since);
        assert!(found("", "docs-review"));
        assert!(!found("", "link-check"), "an older run of the task");
        assert!(!found("", "docs"), "another task with the same prefix");
        assert!(found("omp/1799990000-link-check", "link-check"));
        assert!(!found("omp/1800000031-docs-review", "docs-review"));
    }
}
