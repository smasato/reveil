use crate::{
    config::{self, Config},
    model::*,
    paths::{Paths, private_dir},
    preflight, prompt, schedule,
    store::{
        Baseline, RunEvent, Store,
        dispatch::{Scope, Suspension},
        outbox::Notice,
    },
    tern::Tern,
    usage,
    worktree::{self, CommandFiles, Tools},
};
use chrono::{DateTime, Duration as TimeDelta, Utc};
use eyre::{Context, Result, bail, eyre};
use fs2::FileExt;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::{File, OpenOptions},
    os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::{mpsc, oneshot},
    task::{JoinHandle, JoinSet},
};

mod budget;
mod capacity;
mod cleanup;
mod continuity;
mod merged_pr;
mod outbox;
mod report;
mod suspension;
use report::{Report, read_result};

const MAX_FRAME: u64 = 1024 * 1024;
/// What a stopping daemon answers to requests it accepted but will not handle.
const STOPPING: &str = "daemon is stopping";
/// How long a stopping daemon waits for those answers to be written.
const STOP_GRACE: Duration = Duration::from_secs(2);
const CLOCK_GAP_SECONDS: i64 = 5;
/// A notification shows a short text; the full summary stays in
/// `reveil show`.
const NOTIFICATION_SUMMARY_CHARS: usize = 200;
/// Consecutive startup failures that suspend automatic dispatch. Failures in
/// a row usually share a cause (Tern, omp, network) that later runs would
/// hit too.
const STARTUP_FAILURE_LIMIT: u32 = 3;
type Reply = oneshot::Sender<Result<Value, CommandError>>;

fn stopping() -> CommandError {
    CommandError::new(ErrorCode::DaemonUnavailable, STOPPING)
}

struct Incoming {
    command: Command,
    reply: Reply,
}

enum WorkerEvent {
    Branch {
        run_id: String,
        branch: String,
        ack: oneshot::Sender<Result<bool, String>>,
    },
    Worktree {
        run_id: String,
        path: PathBuf,
        ack: oneshot::Sender<Result<(), String>>,
    },
    Target {
        run_id: String,
        target: TernTarget,
        ack: oneshot::Sender<Result<(), String>>,
    },
    Ready {
        run_id: String,
        observation: AgentObservation,
        ack: oneshot::Sender<Result<(), String>>,
    },
    Fence {
        run_id: String,
        ack: oneshot::Sender<Result<(), String>>,
    },
    Finished {
        run_id: String,
    },
    /// Preflight stopped the run before any tab existed; a worktree exists
    /// when a `worktree_preflight` check stopped it.
    Preflight {
        run_id: String,
        stop: preflight::Stop,
    },
    /// The worker owns the task snapshot used at launch. A reload while it
    /// prepares must not change the inputs associated with this decision.
    Inputs {
        run_id: String,
        key: Option<String>,
        fingerprint: String,
        base_sha: Option<String>,
        ack: oneshot::Sender<Result<Option<Baseline>, String>>,
    },
    /// The checks could not tell what they saw, or reveil could not keep
    /// it. Nothing is compared, and no later run may reuse a decision
    /// through this one.
    Inconclusive {
        run_id: String,
        reason: String,
        ack: oneshot::Sender<Result<(), String>>,
    },
    Failed {
        run_id: String,
        scope: Scope,
        error: String,
    },
    CleanupReady {
        run_id: String,
        ack: oneshot::Sender<Result<(), String>>,
    },
    Cleaned {
        run_id: String,
        result: Result<String, String>,
    },
}

struct SocketGuard {
    path: PathBuf,
    inode: u64,
    device: u64,
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        if let Ok(metadata) = std::fs::symlink_metadata(&self.path)
            && metadata.ino() == self.inode
            && metadata.dev() == self.device
        {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn lock(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)?;
    file.try_lock_exclusive()
        .wrap_err_with(|| format!("another reveil daemon owns {}", path.display()))?;
    Ok(file)
}

pub async fn run(paths: Paths) -> Result<()> {
    let (config, task_config_errors) = config::load_for_scheduler(&paths.config)?;
    let canonical = std::fs::canonicalize(&paths.config)?;
    let mut lock_name = canonical.as_os_str().to_os_string();
    lock_name.push(".reveil-daemon.lock");
    let _config_lock = lock(Path::new(&lock_name))?;
    paths.ensure_state()?;
    let _state_lock = lock(&paths.state_dir.join("daemon.lock"))?;
    if paths.socket.as_os_str().as_encoded_bytes().len() >= 104 {
        bail!("Unix socket path is too long; use a shorter --state-dir");
    }
    if let Ok(metadata) = std::fs::symlink_metadata(&paths.socket) {
        if !metadata.file_type().is_socket() {
            bail!("refusing to replace non-socket {}", paths.socket.display());
        }
        match tokio::time::timeout(Duration::from_secs(1), UnixStream::connect(&paths.socket)).await
        {
            Ok(Err(error))
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                ) =>
            {
                std::fs::remove_file(&paths.socket)?
            }
            _ => bail!("socket is already in use: {}", paths.socket.display()),
        }
    }
    let listener = UnixListener::bind(&paths.socket)?;
    std::fs::set_permissions(&paths.socket, std::fs::Permissions::from_mode(0o600))?;
    let metadata = std::fs::symlink_metadata(&paths.socket)?;
    let _socket_guard = SocketGuard {
        path: paths.socket.clone(),
        inode: metadata.ino(),
        device: metadata.dev(),
    };
    let (requests_tx, mut requests_rx) = mpsc::channel::<Incoming>(64);
    let (stop_tx, stop_rx) = oneshot::channel();
    let (status_tx, status_rx) = mpsc::channel(64);
    let server = tokio::spawn(serve(listener, requests_tx, status_tx, stop_rx));
    let (worker_tx, mut worker_rx) = mpsc::channel(64);
    let (usage_tx, mut usage_rx) = mpsc::channel(1);
    let mut engine = Engine {
        store: Store::open(&paths.database)?,
        budgets: budget::Tracker::new(&config),
        config: Arc::new(config),
        tools: Tools::default(),
        paths,
        config_error: None,
        config_stamp: None,
        next_due: HashMap::new(),
        overrides: HashMap::new(),
        terns: HashMap::new(),
        notifications: JoinSet::new(),
        workers: HashMap::new(),
        worker_tx,
        backend_uncertain: false,
        queue_waiting: 0,
        task_config_errors,
        suspensions: Vec::new(),
        status_rx,
        observing_since: None,
        last_observed_at: None,
        last_tick: Utc::now(),
        usage: None,
        usage_error: None,
        usage_fetching: false,
        usage_attempted: None,
        usage_tx,
        pulled: HashSet::new(),
    };
    let result = async {
        engine.recover().await?;
        let mut pr_checks = JoinSet::new();
        let mut samples = JoinSet::new();
        let mut pr_interval = tokio::time::interval(Duration::from_secs(300));
        pr_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut ticks = tokio::time::interval(Duration::from_secs(1));
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tracing::info!("reveil daemon ready");
        loop {
            engine.dispatch_notification(Utc::now())?;
            tokio::select! {
                Some(done) = engine.notifications.join_next() => engine.notification_done(done?)?,
                _ = tokio::signal::ctrl_c() => break,
                _ = terminate.recv() => break,
                Some(reply) = engine.status_rx.recv() => engine.reply_status(reply),
                Some(done) = samples.join_next(), if !samples.is_empty() => {
                    let (reply, result): (Reply, Result<Value>) = done?;
                    let result = result.and_then(|value| {
                        engine.store.record_notification_test(&value, Utc::now())?;
                        Ok(value)
                    });
                    let _ = reply.send(result.map_err(|error| CommandError::from_report(error, ErrorCode::DaemonRejected)));
                }
                Some(incoming) = requests_rx.recv() => {
                    if matches!(incoming.command, Command::TestNotification) {
                        if samples.is_empty() {
                            let tern = engine.tern();
                            samples.spawn(async move { (incoming.reply, outbox::test_notification(tern).await) });
                        } else {
                            let _ = incoming.reply.send(Err(CommandError::new(ErrorCode::DaemonRejected, "a test notification is already in progress")));
                        }
                        continue;
                    }
                    let stop = matches!(incoming.command, Command::Stop);
                    let response = engine.command(incoming.command).await
                        .map_err(|error| CommandError::from_report(error, ErrorCode::DaemonRejected));
                    let _ = incoming.reply.send(response);
                    if stop { break; }
                }
                Some(event) = worker_rx.recv() => engine.worker_event(event).await?,
                _ = pr_interval.tick() => engine.check_pending_prs(&mut pr_checks)?,
                Some(check) = pr_checks.join_next(), if !pr_checks.is_empty() => {
                    match check {
                        Ok(check) => {
                            if let Err(error) = engine.reconcile_pr_check(&check) {
                                tracing::warn!(run = %check.id, %error, "cannot reconcile PR check; keeping task lock");
                            }
                        }
                        Err(error) => tracing::warn!(%error, "PR check worker failed"),
                    }
                }
                Some(result) = usage_rx.recv() => {
                    engine.usage_read(result);
                    engine.pull_forward(Utc::now())?;
                    engine.dispatch().await?;
                }
                _ = ticks.tick() => {
                    engine.reload(false)?;
                    // Consume missed overrides before a report written during sleep
                    // can compete with them. Normal ticks still observe results first.
                    let now = Utc::now();
                    if now - engine.last_tick > TimeDelta::seconds(CLOCK_GAP_SECONDS) {
                        engine.tick_at(now)?;
                    }
                    engine.observe_all().await?;
                    engine.tick()?;
                    engine.refresh_usage();
                    engine.refresh_budgets(Utc::now()).await?;
                    engine.pull_forward(Utc::now())?;
                    engine.dispatch().await?;
                }
            }
        }
        engine.cancel_queue("daemon stopped before dispatch")?;
        Ok::<(), eyre::Report>(())
    }.await;
    for worker in engine.workers.values() {
        worker.abort();
    }
    engine.status_rx.close();
    while let Some(reply) = engine.status_rx.recv().await {
        let _ = reply.send(Err(stopping()));
    }
    tokio::join!(
        stop_serving(server, stop_tx, requests_rx),
        engine.stop_notifications()
    );
    // Stopping the scheduler does not interrupt its agents.
    result
}

/// Accept RPC connections until `stop` fires, then close the listener and
/// return once every accepted connection has been answered.
async fn serve(
    listener: UnixListener,
    requests: mpsc::Sender<Incoming>,
    status: mpsc::Sender<Reply>,
    mut stop: oneshot::Receiver<()>,
) -> Result<()> {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            _ = &mut stop => break,
            accepted = listener.accept() => {
                let (stream, _) = accepted?;
                let sender = requests.clone();
                let status = status.clone();
                connections.spawn(async move {
                    if let Err(error) = serve_connection(stream, sender, status).await {
                        tracing::debug!(%error, "RPC connection closed");
                    }
                });
            }
            Some(_) = connections.join_next() => {}
        }
    }
    drop(listener);
    drop(requests);
    while connections.join_next().await.is_some() {}
    Ok(())
}

/// Stop the RPC server without leaving a caller unanswered: stop accepting,
/// refuse what was accepted but not handled, and give those replies a
/// bounded time to be written. A caller that waits for the daemon to go
/// away must see a refusal or an absent listener, never a silent close.
async fn stop_serving(
    mut server: JoinHandle<Result<()>>,
    stop: oneshot::Sender<()>,
    mut requests: mpsc::Receiver<Incoming>,
) {
    let _ = stop.send(());
    requests.close();
    while let Some(incoming) = requests.recv().await {
        let _ = incoming.reply.send(Err(stopping()));
    }
    if tokio::time::timeout(STOP_GRACE, &mut server).await.is_err() {
        server.abort();
    }
}

async fn serve_connection(
    stream: UnixStream,
    sender: mpsc::Sender<Incoming>,
    status: mpsc::Sender<Reply>,
) -> Result<()> {
    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::new(read).take(MAX_FRAME + 1);
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut line)).await??;
    if line.len() as u64 > MAX_FRAME || !line.ends_with('\n') {
        bail!("invalid or oversized RPC frame");
    }
    let request: RpcRequest = serde_json::from_str(&line)?;
    if request.id.len() > 128 {
        bail!("RPC id is too long");
    }
    let (reply, response) = oneshot::channel();
    // A status snapshot is safe even while the single writer awaits Tern.
    // All mutations still go through the ordinary command loop in order.
    let accepted = match request.command {
        Command::Status => status.send(reply).await.is_ok(),
        command => sender.send(Incoming { command, reply }).await.is_ok(),
    };
    let outcome = if accepted {
        response.await.unwrap_or_else(|_| Err(stopping()))
    } else {
        Err(stopping())
    };
    let response = match outcome {
        Ok(value) => RpcResponse {
            id: request.id,
            result: Some(value),
            error: None,
            error_code: None,
            blocking_run_id: None,
        },
        Err(error) => RpcResponse {
            id: request.id,
            result: None,
            error: Some(error.message),
            error_code: Some(error.code),
            blocking_run_id: error.blocking_run_id,
        },
    };
    let mut bytes = serde_json::to_vec(&response)?;
    bytes.push(b'\n');
    write.write_all(&bytes).await?;
    write.shutdown().await?;
    Ok(())
}

struct Engine {
    paths: Paths,
    config: Arc<Config>,
    tools: Tools,
    config_error: Option<String>,
    config_stamp: Option<String>,
    next_due: HashMap<String, Option<DateTime<Utc>>>,
    /// One-time next-run overrides by task, mirroring the store.
    overrides: HashMap<String, Override>,
    store: Store,
    /// Tern clients by session name; runs use the configured session's.
    terns: HashMap<String, Tern>,
    notifications: outbox::Deliveries,
    workers: HashMap<String, JoinHandle<()>>,
    worker_tx: mpsc::Sender<WorkerEvent>,
    backend_uncertain: bool,
    /// How many launches await Tern. Only the start of a wait raises an alert.
    queue_waiting: usize,
    task_config_errors: BTreeMap<String, String>,
    suspensions: Vec<Suspension>,
    status_rx: mpsc::Receiver<Reply>,
    observing_since: Option<DateTime<Utc>>,
    last_observed_at: Option<DateTime<Utc>>,
    last_tick: DateTime<Utc>,
    /// Latest usage report, when `[usage]` is set and a read succeeded.
    usage: Option<Arc<usage::Snapshot>>,
    /// Why the latest usage read failed; runs then follow the schedule.
    usage_error: Option<String>,
    usage_fetching: bool,
    usage_attempted: Option<DateTime<Utc>>,
    usage_tx: mpsc::Sender<Result<usage::Snapshot, String>>,
    /// Early runs already queued: (task, window, reset of that window).
    pulled: HashSet<(String, String, DateTime<Utc>)>,
    budgets: budget::Tracker,
}

impl Engine {
    fn reply_status(&self, reply: Reply) {
        let _ = reply.send(
            self.status()
                .map_err(|error| CommandError::from_report(error, ErrorCode::DaemonRejected)),
        );
    }

    async fn during_tern<F: Future>(&mut self, future: F) -> Result<F::Output> {
        self.observing_since = Some(Utc::now());
        let result = self.while_waiting(future).await;
        self.observing_since = None;
        result
    }

    /// A slow dependency blocks launch, not the durable schedule. Don't
    /// dispatch or handle competing commands here. A missed timer on wake
    /// is still a real clock gap rather than a series of catch-up ticks.
    async fn while_waiting<F: Future>(&mut self, future: F) -> Result<F::Output> {
        let now = Utc::now();
        let period = Duration::from_secs(1);
        let elapsed = (now - self.last_tick).to_std().unwrap_or_default();
        let mut pulse = tokio::time::interval_at(
            tokio::time::Instant::now() + period.saturating_sub(elapsed),
            period,
        );
        pulse.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        tokio::pin!(future);
        loop {
            tokio::select! {
                biased;
                _ = pulse.tick() => {
                    self.reload(false)?;
                    self.tick()?;
                }
                output = &mut future => return Ok(output),
                Some(reply) = self.status_rx.recv() => self.reply_status(reply),
            }
        }
    }

    /// The client for the configured Tern session.
    fn tern(&mut self) -> Result<Tern> {
        let session = &self.config.settings.tern_session;
        if let Some(tern) = self.terns.get(session) {
            return Ok(tern.clone());
        }
        let tern = Tern::new(session, &self.paths.runs_dir)?;
        self.terns.insert(session.clone(), tern.clone());
        Ok(tern)
    }

    fn persist(&mut self, run: &mut RunRecord, reason: &str) -> Result<()> {
        self.persist_event(run, reason, RunEvent::State)
    }

    fn persist_event(
        &mut self,
        run: &mut RunRecord,
        reason: &str,
        event: RunEvent<'_>,
    ) -> Result<()> {
        if run.status != RunStatus::Attention || run.finished_at.is_some() {
            run.approval = None;
        }
        run.updated_at = Utc::now();
        self.store.save_event(run, reason, event)?;
        if !run.status.holds_slot() {
            if run.prompt_submitted || run.segment > 0 {
                self.budgets.invalidate(&run.task_id);
            }
            // A run that gave up its slot cannot keep shared resources.
            self.store.release_inactive_locks()?;
        }
        // A next run requested by a run that later needs a human or failed
        // is not trusted.
        if matches!(
            run.status,
            RunStatus::Attention
                | RunStatus::Failed
                | RunStatus::TimedOut
                | RunStatus::Interrupted
                | RunStatus::Unknown
        ) && self
            .overrides
            .get(&run.task_id)
            .is_some_and(|value| value.source_run.as_deref() == Some(run.id.as_str()))
        {
            let why = format!("the requesting run ended {:?}", run.status);
            self.discard_override(&run.task_id, &why)?;
        }
        Ok(())
    }

    /// When `task` runs next: its override, else its regular schedule.
    fn next_due_for(&self, task: &Task, now: DateTime<Utc>) -> Result<Option<DateTime<Utc>>> {
        match self.overrides.get(&task.id) {
            Some(value) => Ok(Some(value.due_at)),
            None => schedule::next_after(task, now),
        }
    }

    /// A usage deferral, like a manual override, has no source run.
    fn manual_due(&self, task_id: &str) -> Option<DateTime<Utc>> {
        self.overrides
            .get(task_id)
            .filter(|value| value.source_run.is_none() && !value.usage_deferred)
            .map(|value| value.due_at)
    }

    /// Save `value` as the task's next run, replacing any earlier override.
    fn set_override(&mut self, value: Override) -> Result<()> {
        self.store.put_override(&value)?;
        self.next_due
            .insert(value.task_id.clone(), Some(value.due_at));
        self.overrides.insert(value.task_id.clone(), value);
        Ok(())
    }

    /// Remove the task's override because it was used. Occurrences it
    /// replaced are not caught up.
    fn take_override(&mut self, task_id: &str) -> Result<Option<Override>> {
        let taken = self.overrides.remove(task_id);
        if taken.is_some() {
            self.store.delete_override(task_id)?;
        }
        Ok(taken)
    }

    /// Run `body` so that its store changes commit together or not at all.
    /// After a rollback the in-memory schedule follows the store again.
    fn atomically<T>(&mut self, body: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        self.store.begin_group()?;
        match body(self) {
            Ok(value) => {
                self.store.commit_group()?;
                Ok(value)
            }
            Err(error) => {
                self.store.rollback_group()?;
                self.overrides = self
                    .store
                    .overrides()?
                    .into_iter()
                    .map(|value| (value.task_id.clone(), value))
                    .collect();
                let config = Arc::clone(&self.config);
                for task in config.tasks.values() {
                    let due = self.next_due_for(task, self.last_tick)?;
                    self.next_due.insert(task.id.clone(), due);
                }
                Err(error)
            }
        }
    }

    /// Drop the task's override and return it to its regular schedule from
    /// now. The requesting run's history records why.
    fn discard_override(&mut self, task_id: &str, why: &str) -> Result<()> {
        self.atomically(|engine| {
            let Some(old) = engine.take_override(task_id)? else {
                return Ok(());
            };
            let now = Utc::now();
            tracing::info!(task = %task_id, due = %old.due_at, %why, "next-run override discarded");
            if let Some(run_id) = &old.source_run {
                engine.store.note(
                    run_id,
                    now,
                    &format!("next-run override discarded: {why}"),
                    json!({"override": old}),
                )?;
            }
            match engine.config.tasks.get(task_id).cloned() {
                Some(task) => {
                    engine.store.set_cursor(task_id, now)?;
                    engine
                        .next_due
                        .insert(task_id.to_owned(), schedule::next_after(&task, now)?);
                }
                None => {
                    engine.next_due.remove(task_id);
                }
            }
            Ok(())
        })
    }

    /// Discard every override the current configuration no longer allows.
    fn validate_overrides(&mut self) -> Result<()> {
        let config = Arc::clone(&self.config);
        let invalid: Vec<_> = self
            .overrides
            .values()
            .filter(|value| !self.task_config_errors.contains_key(&value.task_id))
            .filter_map(|value| {
                value
                    .invalid_for(config.tasks.get(&value.task_id))
                    .map(|why| (value.task_id.clone(), why))
            })
            .collect();
        for (task_id, why) in invalid {
            self.discard_override(&task_id, why)?;
        }
        Ok(())
    }

    /// Apply the `next_run` request of a run whose report was just saved.
    fn apply_next_run(
        &mut self,
        run: &RunRecord,
        task: Result<&Task, &str>,
        request: Result<NextRun, String>,
    ) -> Result<()> {
        let at = run.finished_at.expect("committed report has a timestamp");
        let outcome = (|| -> Result<_, String> {
            let task = task?;
            let next = request.map_err(|error| format!("invalid next_run: {error}"))?;
            let requested = humantime::parse_duration(next.after.trim())
                .map_err(|_| {
                    format!(
                        "next_run.after '{}' is not a duration like 30m or 6h",
                        next.after
                    )
                })?
                .as_secs();
            if !task.enabled {
                return Err("task is disabled".into());
            }
            let bounds = task
                .reschedule
                .ok_or("task does not set reschedule = true")?;
            if let Some(due) = self.manual_due(&task.id) {
                return Err(format!("manual override for {due} takes priority"));
            }
            let secs = requested.clamp(bounds.min_secs, bounds.max_secs);
            let delay = i64::try_from(secs)
                .ok()
                .and_then(TimeDelta::try_seconds)
                .ok_or("next_run.after is out of range")?;
            let due_at = at
                .checked_add_signed(delay)
                .ok_or("next_run.after is out of range")?;
            let reason = next
                .reason
                .map(|reason| reason.trim().to_owned())
                .filter(|reason| !reason.is_empty());
            Ok((
                Override {
                    task_id: task.id.clone(),
                    due_at,
                    source_run: Some(run.id.clone()),
                    usage_deferred: false,
                    reason,
                    created_at: at,
                    schedule: task.schedule_fingerprint(),
                },
                (secs != requested).then_some((next.after, secs)),
            ))
        })();
        match outcome {
            Ok((value, clamped)) => {
                let note = match &clamped {
                    Some((after, secs)) => format!(
                        "next run rescheduled; requested {after}, kept within bounds as {}",
                        humantime::format_duration(Duration::from_secs(*secs))
                    ),
                    None => "next run rescheduled".to_owned(),
                };
                self.store
                    .note(&run.id, at, &note, json!({"override": &value}))?;
                self.set_override(value)
            }
            Err(why) => {
                tracing::info!(run = %run.id, %why, "next_run ignored");
                self.store
                    .note(&run.id, at, &format!("next_run ignored: {why}"), json!({}))
            }
        }
    }

    fn record(&self, run_id: &str) -> Result<RunRecord> {
        self.store
            .get(run_id)?
            .ok_or_else(|| CommandError::run_not_found(run_id).into())
    }

    /// Refresh before comparing the caller's snapshot. A guarded interrupt
    /// needs only its own pane; cancelling a queue entry doesn't require Tern.
    async fn checked_run(
        &mut self,
        id: &str,
        action: RunAction,
        expected: Option<RunGuard>,
    ) -> Result<RunRecord> {
        let name = action.name();
        let unavailable = || {
            CommandError::new(
                ErrorCode::BackendUncertain,
                format!("cannot {name} while Tern state is unverifiable"),
            )
        };
        let run = if action == RunAction::Interrupt {
            let mut run = self.record(id)?;
            if expected.is_some()
                && run.controls().allows(action)
                && let Some(target) = &run.target
                && (run.status != RunStatus::Starting || run.prompt_submitted)
            {
                let tern = self.tern()?;
                let observation = self
                    .during_tern(tern.observe(target, run.native_session.as_ref()))
                    .await?
                    .wrap_err_with(unavailable)?;
                if matches!(&observation, Observation::Live(o) if o.status == "unknown") {
                    return Err(unavailable().into());
                }
                self.apply_observation(id, observation).await?;
                run = self.record(id)?;
            }
            run
        } else {
            self.observe_all().await?;
            if self.backend_uncertain {
                return Err(unavailable().into());
            }
            self.record(id)?
        };
        if !run.controls().allows(action)
            || expected.is_some_and(|guard| !guard.matches(run.status, run.segment))
        {
            let error = if expected.is_some() {
                CommandError::new(
                    ErrorCode::StateChanged,
                    format!("run {id} changed; {name} cancelled"),
                )
            } else {
                CommandError::new(
                    ErrorCode::DaemonRejected,
                    format!(
                        "cannot {name} run {id} in its current state ({:?})",
                        run.status
                    ),
                )
            };
            return Err(error.into());
        }
        Ok(run)
    }

    fn reload(&mut self, force: bool) -> Result<()> {
        // Covers the task files too, including ones added or removed.
        let stamp = config::stamp(&self.paths.config)?;
        if !force && stamp == self.config_stamp {
            return Ok(());
        }
        self.config_stamp = stamp;
        match config::load_for_scheduler(&self.paths.config) {
            Ok((next, errors)) => {
                let previous_errors = std::mem::replace(&mut self.task_config_errors, errors);
                let now = Utc::now();
                self.budgets = budget::Tracker::new(&next);
                let previous_config = std::mem::replace(&mut self.config, Arc::new(next));
                let was_invalid = self.config_error.take().is_some();
                self.validate_overrides()?;
                self.store
                    .reconcile_context(&self.config.tasks, &self.task_config_errors)?;
                let config = Arc::clone(&self.config);
                for (id, task) in &config.tasks {
                    let previous = previous_config.tasks.get(id);
                    let changed_schedule = previous.is_none_or(|old| {
                        !old.enabled && task.enabled
                            || old.rrule != task.rrule
                            || old.dtstart != task.dtstart
                            || old.timezone != task.timezone
                    });
                    if was_invalid || changed_schedule {
                        self.atomically(|engine| {
                            if task.enabled
                                && ((was_invalid && previous.is_some_and(|old| old.enabled))
                                    || previous_errors.contains_key(id))
                                && let Some(cursor) = engine.store.cursor(id)?
                            {
                                engine.record_gap(
                                    task,
                                    cursor,
                                    now,
                                    "invalid configuration suspended dispatch",
                                )?;
                            }
                            engine.store.set_cursor(id, now)?;
                            let due = engine.next_due_for(task, now)?;
                            engine.next_due.insert(id.clone(), due);
                            Ok(())
                        })?;
                    }
                }
                self.next_due.retain(|id, _| config.tasks.contains_key(id));
            }
            Err(error) => {
                let message = format!("{error:#}");
                tracing::error!(%message, "invalid configuration; new dispatch is suspended");
                self.config_error = Some(message);
            }
        }
        Ok(())
    }

    async fn recover(&mut self) -> Result<()> {
        self.suspensions = self.store.suspensions()?;
        self.recover_cleanup()?;
        self.config_stamp = config::stamp(&self.paths.config)?;
        self.overrides = self
            .store
            .overrides()?
            .into_iter()
            .map(|value| (value.task_id.clone(), value))
            .collect();
        // The configuration may have changed while the daemon was stopped.
        self.validate_overrides()?;
        self.store
            .reconcile_context(&self.config.tasks, &self.task_config_errors)?;
        self.restore_pulled(Utc::now())?;
        self.store.release_inactive_locks()?;
        self.cancel_queue("pending queue discarded after scheduler restart")?;
        for mut run in self.store.tracked()? {
            if run.target.is_none()
                && matches!(run.status, RunStatus::Starting | RunStatus::Working)
            {
                // A target is saved before its tab exists, so a run without
                // one never had a tab.
                run.status = RunStatus::Interrupted;
                run.summary =
                    Some("scheduler restarted during startup; no owned tab was found".into());
                self.persist_alert(
                    &mut run,
                    "recover startup without repeating any mutation",
                    RunEvent::State,
                )?;
            }
        }
        // Settle the previous schedule first. A report recovered below may
        // create a new override, but must not be rejected by a missed one.
        let now = Utc::now();
        let config = Arc::clone(&self.config);
        for task in config.tasks.values() {
            self.atomically(|engine| {
                if task.enabled
                    && let Some(cursor) = engine
                        .store
                        .cursor(&task.id)?
                        .or_else(|| engine.overrides.get(&task.id).map(|value| value.due_at))
                {
                    engine.record_gap(task, cursor, now, "scheduler was not running")?;
                }
                engine.store.set_cursor(&task.id, now)?;
                let due = engine.next_due_for(task, now)?;
                engine.next_due.insert(task.id.clone(), due);
                Ok(())
            })?;
        }
        self.last_tick = now;
        self.observe_all().await
    }

    fn cancel_queue(&mut self, reason: &str) -> Result<()> {
        self.cancel_matching_queue(reason, None)
    }

    fn cancel_matching_queue(&mut self, reason: &str, stop: Option<&Suspension>) -> Result<()> {
        for mut run in self.store.tracked()? {
            let repo = self
                .config
                .tasks
                .get(&run.task_id)
                .map_or(&run.repo, |task| &task.repo);
            if run.status == RunStatus::Queued
                && stop.is_none_or(|stop| stop.affects(&run.task_id, repo))
            {
                run.status = RunStatus::Cancelled;
                run.released = true;
                run.finished_at = Some(Utc::now());
                run.summary = Some(reason.into());
                self.persist(&mut run, reason)?;
            }
        }
        Ok(())
    }

    fn record_missed(
        &mut self,
        task: &Task,
        after: DateTime<Utc>,
        through: DateTime<Utc>,
        reason: &str,
    ) -> Result<()> {
        if let Some(first) = schedule::next_after(task, after)?
            && first <= through
        {
            let mut record = new_record(task, &self.paths, first, false);
            record.status = RunStatus::Missed;
            record.released = true;
            record.finished_at = Some(through);
            record.summary = Some(format!(
                "{reason}; all occurrences from {first} through {through} were skipped, without catch-up"
            ));
            self.persist(&mut record, "missed recurrence interval")?;
        }
        Ok(())
    }

    /// Record the occurrences the scheduler did not observe between `cursor`
    /// and `through`. A pending override replaces the regular occurrences
    /// before it; one that fell due is used up as missed.
    fn record_gap(
        &mut self,
        task: &Task,
        cursor: DateTime<Utc>,
        through: DateTime<Utc>,
        reason: &str,
    ) -> Result<()> {
        match self.overrides.get(&task.id).map(|value| value.due_at) {
            Some(due) if due <= through => {
                self.take_override(&task.id)?;
                let mut record = new_record(task, &self.paths, due, false);
                record.rescheduled = true;
                record.status = RunStatus::Missed;
                record.released = true;
                record.finished_at = Some(through);
                record.summary = Some(format!(
                    "{reason}; the rescheduled run at {due} was skipped, without catch-up"
                ));
                self.persist(&mut record, "missed rescheduled run")?;
                self.record_missed(task, due, through, reason)
            }
            Some(_) => Ok(()),
            None => self.record_missed(task, cursor, through, reason),
        }
    }

    fn tick(&mut self) -> Result<()> {
        self.tick_at(Utc::now())
    }

    fn tick_at(&mut self, now: DateTime<Utc>) -> Result<()> {
        let gap = now - self.last_tick;
        self.last_tick = now;
        if self.config_error.is_some() {
            return Ok(());
        }
        let config = Arc::clone(&self.config);
        for task in config.tasks.values().filter(|task| task.enabled) {
            let Some(due) = self.next_due.get(&task.id).copied().flatten() else {
                continue;
            };
            if due > now {
                continue;
            }
            // The occurrence, the override it uses up and the cursor commit
            // together: a crash in between neither loses nor repeats it.
            self.atomically(|engine| engine.tick_task(task, due, gap, now))?;
        }
        Ok(())
    }

    fn tick_task(
        &mut self,
        task: &Task,
        due: DateTime<Utc>,
        gap: TimeDelta,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let cursor = self
            .store
            .cursor(&task.id)?
            .ok_or_else(|| eyre!("missing durable schedule cursor for {}", task.id))?;
        let rescheduled = self.overrides.contains_key(&task.id);
        // A suspended process did not observe these scheduling ticks; do not replay them.
        if gap > TimeDelta::seconds(CLOCK_GAP_SECONDS) {
            self.record_gap(task, cursor, now, "scheduler clock gap")?;
        } else if rescheduled {
            self.take_override(&task.id)?;
            self.fire(task, due, now, true)?;
        } else if schedule::next_after(task, due)?.is_some_and(|next| next <= now) {
            self.record_missed(task, cursor, now, "multiple unobserved recurrence ticks")?;
        } else {
            self.fire(task, due, now, false)?;
        }
        self.store.set_cursor(&task.id, now)?;
        let next = self.next_due_for(task, now)?;
        self.next_due.insert(task.id.clone(), next);
        Ok(())
    }

    /// Queue the occurrence due at `due`, or record it as skipped when
    /// dispatch or the task cannot take it, or an early run already did its
    /// work. An override asks for a run at its own time, so a rescheduled
    /// occurrence is never covered that way.
    fn fire(
        &mut self,
        task: &Task,
        due: DateTime<Utc>,
        now: DateTime<Utc>,
        rescheduled: bool,
    ) -> Result<()> {
        let skip = if let Some(stop) = self.task_stop(task) {
            Some((
                stop.message(),
                "occurrence skipped while dispatch is suspended",
                RunEvent::State,
            ))
        } else if let Some(budget::Block::Exceeded(reason)) = self.budgets.block(task, now) {
            Some((
                reason,
                "automatic occurrence skipped at task budget",
                RunEvent::BudgetExceeded,
            ))
        } else if !rescheduled && let Some(early) = self.covering_early_run(task, due)? {
            Some((
                format!(
                    "occurrence covered by early run {}, which already started omp",
                    early.id
                ),
                "occurrence covered by an early run",
                RunEvent::EarlyCovered {
                    source_run: early.id,
                },
            ))
        } else if self.store.blocking(&task.id, None)?.is_some() {
            Some((
                "task already queued, running, awaiting attention or manually blocked".to_string(),
                "same-task overlap skipped",
                RunEvent::TaskLocked,
            ))
        } else {
            None
        };
        match skip {
            Some((summary, reason, event)) => {
                let mut skipped = new_record(task, &self.paths, due, false);
                skipped.rescheduled = rescheduled;
                skipped.status = RunStatus::Skipped;
                skipped.released = true;
                skipped.finished_at = Some(now);
                skipped.summary = Some(summary);
                self.persist_event(&mut skipped, reason, event)?;
            }
            None => {
                self.queue(task, due, false, rescheduled)?;
            }
        }
        Ok(())
    }

    /// The early run that did the work of the regular occurrence due at
    /// `due`: it started omp, and `due` is the first occurrence after it,
    /// within the pull lookahead. An early run that preflight stopped
    /// covers nothing.
    fn covering_early_run(&self, task: &Task, due: DateTime<Utc>) -> Result<Option<RunRecord>> {
        let Some(policy) = &self.config.settings.usage else {
            return Ok(None);
        };
        let since = i64::try_from(policy.pull_lookahead_secs)
            .ok()
            .and_then(TimeDelta::try_seconds)
            .and_then(|lookahead| due.checked_sub_signed(lookahead))
            .unwrap_or(DateTime::<Utc>::MIN_UTC);
        let Some(early) = self.store.last_submitted_pull(&task.id, since)? else {
            return Ok(None);
        };
        // The newest such run decides: an older one is further from `due`.
        let covers = schedule::next_after(task, early.created_at)? == Some(due);
        Ok(covers.then_some(early))
    }

    fn enqueue(
        &mut self,
        task: &Task,
        scheduled_at: DateTime<Utc>,
        manual: bool,
    ) -> Result<RunRecord> {
        self.queue(task, scheduled_at, manual, false)
    }

    fn check_unlocked(&self, task: &str, except: Option<&str>) -> Result<()> {
        if let Some(blocker) = self.store.blocking(task, except)? {
            return Err(CommandError::locked(&blocker).into());
        }
        Ok(())
    }

    fn queue(
        &mut self,
        task: &Task,
        scheduled_at: DateTime<Utc>,
        manual: bool,
        rescheduled: bool,
    ) -> Result<RunRecord> {
        self.check_unlocked(&task.id, None)?;
        let mut record = new_record(task, &self.paths, scheduled_at, manual);
        record.rescheduled = rescheduled;
        self.persist(
            &mut record,
            if manual {
                "manual run queued"
            } else if rescheduled {
                "rescheduled run queued"
            } else {
                "scheduled run queued"
            },
        )?;
        Ok(record)
    }

    fn slots(&self) -> Result<usize> {
        Ok(self
            .store
            .tracked()?
            .iter()
            .filter(|run| occupies_slot(run))
            .count())
    }

    /// Start reading the usage report when `[usage]` is set and the last
    /// attempt is older than its refresh interval.
    fn refresh_usage(&mut self) {
        let Some(policy) = &self.config.settings.usage else {
            return;
        };
        let now = Utc::now();
        let refresh = i64::try_from(policy.refresh_secs).unwrap_or(i64::MAX);
        if self.usage_fetching
            || self
                .usage_attempted
                .is_some_and(|at| (now - at).num_seconds() < refresh)
        {
            return;
        }
        self.usage_fetching = true;
        self.usage_attempted = Some(now);
        let command = policy.command.clone();
        let sender = self.usage_tx.clone();
        tokio::spawn(async move {
            let result = usage::fetch(&command)
                .await
                .map_err(|error| format!("{error:#}"));
            let _ = sender.send(result).await;
        });
    }

    /// Keep the report a read returned. A failed read drops the previous
    /// report, so runs follow the schedule until a read succeeds again.
    fn usage_read(&mut self, result: Result<usage::Snapshot, String>) {
        self.usage_fetching = false;
        match result {
            Ok(snapshot) => {
                self.usage = Some(Arc::new(snapshot));
                self.usage_error = None;
            }
            Err(error) => {
                if self.usage_error.as_deref() != Some(error.as_str()) {
                    tracing::warn!(%error, "usage report unavailable; runs follow the schedule");
                }
                self.usage = None;
                self.usage_error = Some(error);
            }
        }
    }

    /// The configuration and a usage report recent enough to act on. A
    /// report older than three refresh intervals is ignored, so a usage
    /// command that hangs lets runs follow the schedule.
    fn usage_view(&self, now: DateTime<Utc>) -> Option<(Arc<Config>, Arc<usage::Snapshot>)> {
        let policy = self.config.settings.usage.as_ref()?;
        let snapshot = self.usage.as_ref()?;
        let stale = i64::try_from(policy.refresh_secs.saturating_mul(3)).unwrap_or(i64::MAX);
        ((now - snapshot.fetched_at).num_seconds() <= stale)
            .then(|| (Arc::clone(&self.config), Arc::clone(snapshot)))
    }

    /// Why `task`'s scheduled runs should wait now, judged by its model's
    /// provider.
    fn usage_block(&self, task: &Task, now: DateTime<Utc>) -> Option<usage::Block> {
        let (config, snapshot) = self.usage_view(now)?;
        let policy = config.settings.usage.as_ref()?;
        let (main, _) = policy.providers(task);
        policy.block(&snapshot, main?, now)
    }

    /// Skip the queued `run`. Keep a manual schedule set while it waited;
    /// otherwise run once after `block` ends plus the configured margin.
    fn defer(&mut self, mut run: RunRecord, task: &Task, block: usage::Block) -> Result<()> {
        let now = Utc::now();
        run.status = RunStatus::Skipped;
        run.released = true;
        run.finished_at = Some(now);
        if let Some(due) = self.manual_due(&task.id) {
            run.summary = Some(format!(
                "skipped for usage ({}); manual override for {due} kept",
                block.why
            ));
            return self.persist(
                &mut run,
                "usage deferral ignored: manual override takes priority",
            );
        }
        let margin = self
            .config
            .settings
            .usage
            .as_ref()
            .and_then(|policy| i64::try_from(policy.defer_margin_secs).ok())
            .and_then(TimeDelta::try_seconds)
            .unwrap_or_default();
        let due_at = block
            .until
            .checked_add_signed(margin)
            .unwrap_or(block.until);
        self.atomically(|engine| {
            run.summary = Some(format!(
                "deferred for usage ({}); the task runs next at {due_at}",
                block.why
            ));
            engine.persist_event(
                &mut run,
                "occurrence deferred for usage",
                RunEvent::UsageDeferred { due_at },
            )?;
            engine.set_override(Override {
                task_id: task.id.clone(),
                due_at,
                source_run: None,
                usage_deferred: true,
                reason: Some(format!("usage: {}", block.why)),
                created_at: now,
                schedule: task.schedule_fingerprint(),
            })
        })?;
        tracing::info!(task = %task.id, due = %due_at, why = %block.why, "run deferred for usage");
        Ok(())
    }

    /// Queue one early run of each task whose next run is within the pull
    /// lookahead and whose model or advisor provider has a window that
    /// resets soon with room left, while execution slots are free. A task
    /// is pulled at most once per reset of a window, even when reads report
    /// that reset with jitter, and never with `pull = false`. The schedule
    /// stays: `fire` skips the next occurrence once the early run started
    /// omp.
    fn pull_forward(&mut self, now: DateTime<Utc>) -> Result<()> {
        self.pulled
            .retain(|(_, _, resets_at)| *resets_at + usage::RESET_JITTER > now);
        if self.config_error.is_some() || self.backend_uncertain || self.global_stop().is_some() {
            return Ok(());
        }
        let Some((config, snapshot)) = self.usage_view(now) else {
            return Ok(());
        };
        let Some(policy) = config.settings.usage.as_ref() else {
            return Ok(());
        };
        let tracked = self.store.tracked()?;
        // The runs that hold an execution slot or wait in the queue for one.
        let busy = || {
            tracked.iter().filter(|run| {
                occupies_slot(run) || (run.status == RunStatus::Queued && !run.released)
            })
        };
        let mut available = config
            .settings
            .max_concurrent
            .saturating_sub(busy().count());
        if available == 0 {
            return Ok(());
        }
        let horizon = i64::try_from(policy.pull_lookahead_secs)
            .ok()
            .and_then(TimeDelta::try_seconds)
            .and_then(|lookahead| now.checked_add_signed(lookahead))
            .unwrap_or(DateTime::<Utc>::MAX_UTC);
        let mut picks = Vec::new();
        for task in config
            .tasks
            .values()
            .filter(|task| task.enabled && task.pull && self.task_stop(task).is_none())
        {
            let Some(due) = self.next_due.get(&task.id).copied().flatten() else {
                continue;
            };
            if due <= now || due > horizon || self.budgets.block(task, now).is_some() {
                continue;
            }
            let (main, advisor) = policy.providers(task);
            // Every provider the task uses needs room: not low enough to
            // defer, and at or above each window's pull floor.
            if ![main, advisor]
                .into_iter()
                .flatten()
                .all(|provider| policy.allows_pull(&snapshot, provider, now))
            {
                continue;
            }
            let Some(surplus) = [main, advisor]
                .into_iter()
                .flatten()
                .filter_map(|provider| policy.surplus(&snapshot, provider, now))
                .min_by_key(|surplus| surplus.resets_at)
            else {
                continue;
            };
            let already = self.pulled.iter().any(|(id, key, resets_at)| {
                *id == task.id
                    && *key == surplus.key
                    && usage::same_reset(*resets_at, surplus.resets_at)
            });
            if !already {
                let mark = (task.id.clone(), surplus.key.clone(), surplus.resets_at);
                picks.push((due, task, surplus, mark));
            }
        }
        picks.sort_by_key(|(due, ..)| *due);
        // A queued run takes its resources once it starts, so an early run
        // leaves room for it too. A task without room stays unmarked and is
        // pulled once its resources are free.
        let mut resources = ResourceUse::new(&config, busy());
        for (_, task, surplus, mark) in picks {
            if available == 0 {
                break;
            }
            if self.store.blocking(&task.id, None)?.is_some() || resources.full(task).is_some() {
                continue;
            }
            let mut record = new_record(task, &self.paths, now, false);
            let reason = usage::pull_reason(&surplus);
            self.persist_event(
                &mut record,
                &reason,
                RunEvent::UsagePulledForward {
                    window: &surplus.key,
                    remaining: surplus.remaining,
                    resets_at: surplus.resets_at,
                },
            )?;
            tracing::info!(task = %task.id, run = %record.id, %reason, "run pulled forward for usage");
            self.pulled.insert(mark);
            available -= 1;
            resources.hold(task);
        }
        Ok(())
    }

    /// Rebuild the pull-forward marks from the events of earlier pulls, so a
    /// restart does not pull a task again before the same reset. Windows
    /// last at most a week, so older events cannot name a future reset.
    fn restore_pulled(&mut self, now: DateTime<Utc>) -> Result<()> {
        let since = now - TimeDelta::days(8);
        for (task_id, key, resets_at) in self.store.pull_marks(since)? {
            if resets_at + usage::RESET_JITTER > now {
                self.pulled.insert((task_id, key, resets_at));
            }
        }
        Ok(())
    }

    fn usage_status(&self) -> Value {
        if self.config.settings.usage.is_none() {
            return Value::Null;
        }
        json!({
            "fetched_at": self.usage.as_ref().map(|snapshot| snapshot.fetched_at),
            "error": self.usage_error,
            "providers": self.usage.as_ref().map(|snapshot| &snapshot.providers),
        })
    }

    /// Say once that the queue waits because Tern does not answer.
    fn announce_wait(&mut self, queued: usize) -> Result<()> {
        if self.queue_waiting == 0 {
            self.store.enqueue_notice(&Notice::TernWait)?;
            tracing::warn!(queued, "Tern unreachable; the queue waits");
        }
        self.queue_waiting = queued;
        Ok(())
    }

    async fn dispatch(&mut self) -> Result<()> {
        if self.config_error.is_some() || self.global_stop().is_some() {
            return Ok(());
        }
        let (queue, others): (Vec<_>, Vec<_>) = self
            .store
            .tracked()?
            .into_iter()
            .partition(|run| run.status == RunStatus::Queued && !run.released);
        let checks = self.ready_checks(Utc::now())?;
        let waiting = queue.len() + checks.len();
        if waiting == 0 {
            self.queue_waiting = 0;
            return Ok(());
        }
        // A tracked run could not be observed: nothing new starts.
        if self.backend_uncertain {
            self.announce_wait(waiting)?;
            return Ok(());
        }
        let mut available = self
            .config
            .settings
            .max_concurrent
            .saturating_sub(self.slots()?);
        if available == 0 {
            return Ok(());
        }
        // Starting prepares a worktree first. Without the place to run in,
        // that start fails, and a few such failures suspend every schedule:
        // the queue waits instead until Tern answers.
        let config = Arc::clone(&self.config);
        let tern = self.tern()?;
        if let Err(error) = self.during_tern(tern.reachable()).await? {
            tracing::debug!(%error, "Tern probe failed");
            self.backend_uncertain = true;
            self.announce_wait(waiting)?;
            return Ok(());
        }
        self.last_observed_at = Some(Utc::now());
        self.queue_waiting = 0;
        // A heartbeat may have reloaded tasks or invalidated a check.
        if !Arc::ptr_eq(&self.config, &config) || self.config_error.is_some() {
            return Ok(());
        }
        let holders = others.iter().filter(|run| occupies_slot(run));
        let mut resources = ResourceUse::new(&config, holders);
        for mut run in queue {
            // A failure in this loop may suspend dispatch and cancel the queue.
            if available == 0 || self.global_stop().is_some() {
                break;
            }
            let task = match self.admission(&run, &config, &resources, Utc::now())? {
                Admission::Start(task) => task,
                Admission::Budget(budget::Block::Checking) => continue,
                Admission::Budget(budget::Block::Exceeded(reason)) => {
                    run.status = RunStatus::Skipped;
                    run.released = true;
                    run.finished_at = Some(Utc::now());
                    run.summary = Some(reason);
                    self.persist_event(
                        &mut run,
                        "queued run skipped at task budget",
                        RunEvent::BudgetExceeded,
                    )?;
                    continue;
                }
                Admission::Suspended(reason) => {
                    run.status = RunStatus::Cancelled;
                    run.released = true;
                    run.summary = Some(reason);
                    run.finished_at = Some(Utc::now());
                    self.persist(&mut run, "queued task suspended before dispatch")?;
                    continue;
                }
                Admission::Ineligible => {
                    run.status = RunStatus::Cancelled;
                    run.released = true;
                    run.summary = Some(
                        "task removed or automatic scheduling disabled before dispatch".into(),
                    );
                    run.finished_at = Some(Utc::now());
                    self.persist(&mut run, "queued task no longer eligible")?;
                    continue;
                }
                Admission::Locked(blocker) => {
                    run.status = RunStatus::Skipped;
                    run.released = true;
                    run.finished_at = Some(Utc::now());
                    run.summary = Some(format!(
                        "another run acquired the task lock while queued: {blocker}"
                    ));
                    self.persist_event(
                        &mut run,
                        "queued occurrence skipped after native resume acquired task lock",
                        RunEvent::TaskLocked,
                    )?;
                    continue;
                }
                // The runs behind it that do not need the resource may
                // start first.
                Admission::Full(name, limit) => {
                    let waiting = format!("waiting for resource '{name}' (limit {limit} reached)");
                    if run.summary.as_deref() != Some(waiting.as_str()) {
                        run.summary = Some(waiting);
                        self.persist(&mut run, "queued run waits for a resource")?;
                    }
                    continue;
                }
                Admission::Dropped(block) => {
                    run.status = RunStatus::Skipped;
                    run.released = true;
                    run.finished_at = Some(Utc::now());
                    run.summary = Some(format!("early run dropped: usage is low ({})", block.why));
                    self.persist(&mut run, "early run dropped for usage")?;
                    continue;
                }
                Admission::Deferred(task, block) => {
                    self.defer(run, task, block)?;
                    continue;
                }
            };
            run.repo = task.repo.clone();
            run.timeout_secs = task.timeout_secs;
            run.summary = None;
            self.reserve_slot(&mut run, task, Utc::now())?;
            available -= 1;
            resources.hold(task);
            self.start_reserved(run, None).await?;
        }
        // A follow-up uses spare capacity only after the ordinary queue.
        for check in checks {
            if available == 0 || self.global_stop().is_some() {
                break;
            }
            let task = &config.tasks[&check.task_id];
            let now = Utc::now();
            if now >= check.expires_at
                || self.task_stop(task).is_some()
                || resources.full(task).is_some()
                || self.store.blocking(&task.id, None)?.is_some()
            {
                continue;
            }
            let run = self.start_check(task, &check, now)?;
            available -= 1;
            resources.hold(task);
            self.start_reserved(run, Some(check)).await?;
        }
        Ok(())
    }

    fn reserve_slot(&mut self, run: &mut RunRecord, task: &Task, now: DateTime<Utc>) -> Result<()> {
        begin_segment(run, now)?;
        self.persist_event(
            run,
            "execution slot reserved before the tab exists",
            RunEvent::Launch {
                fingerprint: &task.execution_fingerprint(),
            },
        )
    }

    async fn start_reserved(&mut self, mut run: RunRecord, check: Option<FollowUp>) -> Result<()> {
        if let Err(error) = self
            .launch(run.clone(), Arc::clone(&self.config), check)
            .await
        {
            run.status = RunStatus::Failed;
            run.summary = Some(format!("unable to prepare run: {error:#}"));
            run.finished_at = Some(Utc::now());
            run.deadline = None;
            // Nothing outside reveil's state exists yet.
            run.released = true;
            self.startup_failed(&mut run, Scope::Global, "run preparation failed")?;
        }
        Ok(())
    }

    /// What dispatch does with the queued `run` once an execution slot is
    /// free for it, given the resources the runs before it hold. `status`
    /// reports the same decision as the reason a run waits.
    fn admission<'a>(
        &self,
        run: &RunRecord,
        config: &'a Config,
        resources: &ResourceUse<'a>,
        now: DateTime<Utc>,
    ) -> Result<Admission<'a>> {
        let task = config
            .tasks
            .get(&run.task_id)
            .filter(|task| task.enabled || run.manual);
        let Some(task) = task else {
            if let Some(error) = self.task_config_errors.get(&run.task_id) {
                return Ok(Admission::Suspended(error.clone()));
            }
            return Ok(Admission::Ineligible);
        };
        if let Some(stop) = self
            .task_stop(task)
            .filter(|stop| stop.scope != Scope::Global)
        {
            return Ok(Admission::Suspended(stop.message()));
        }
        if let Some(blocker) = self.store.blocking(&run.task_id, Some(&run.id))? {
            return Ok(Admission::Locked(blocker.id));
        }
        if !run.manual
            && let Some(block) = self.budgets.block(task, now)
        {
            return Ok(Admission::Budget(block));
        }
        if let Some((name, limit)) = resources.full(task) {
            return Ok(Admission::Full(name, limit));
        }
        if !run.manual
            && let Some(block) = self.usage_block(task, now)
        {
            // A low window drops an early run instead of deferring the
            // task.
            if self.store.was_pulled(&run.id)? {
                return Ok(Admission::Dropped(block));
            }
            if task.usage_defer {
                return Ok(Admission::Deferred(task, block));
            }
        }
        Ok(Admission::Start(task))
    }

    fn prepare_files(&self, run: &RunRecord, advisor_model: Option<&str>) -> Result<PathBuf> {
        let directory = self.paths.run_dir(&run.id);
        private_dir(&directory)?;
        if let Some(parent) = run.result_path.parent() {
            private_dir(parent)?;
        }
        let overlay = directory.join("omp.yml");
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&overlay)?;
        let extension = crate::launch::write_extension(&directory)?;
        let text = overlay_text(advisor_model, &extension);
        std::io::Write::write_all(&mut file, text.as_bytes())?;
        file.sync_all()?;
        Ok(overlay)
    }

    async fn launch(
        &mut self,
        run: RunRecord,
        config: Arc<Config>,
        check: Option<FollowUp>,
    ) -> Result<()> {
        let task = &config.tasks[&run.task_id];
        let memory = self.store.task_memory(task)?;
        let hold = self.store.task_hold(task)?;
        let pulled =
            check.is_none() && !run.manual && !run.rescheduled && self.store.was_pulled(&run.id)?;
        let overlay = self.prepare_files(&run, task.advisor_model.as_deref())?;
        let directory = self.paths.run_dir(&run.id);
        let tern = self.tern()?;
        let tools = self.tools.clone();
        let sender = self.worker_tx.clone();
        let id = run.id.clone();
        self.workers.insert(
            id.clone(),
            tokio::spawn(async move {
                let mut run = run;
                let outcome = async {
                    let task = &config.tasks[&run.task_id];
                    let log = directory.join("setup.log");
                    let wt_output = directory.join("wt-switch.json");
                    let mut checks = preflight::Checks::prepare(
                        task,
                        &id,
                        RunTrigger::from_launch(&run, pulled, check.is_some()),
                        check.as_ref(),
                        &directory,
                        memory.as_ref(),
                    )?;
                    if !task.preflight.is_empty() {
                        // Checks may fetch the base themselves; keep them
                        // apart from every other fetch of this repository.
                        let _guard = worktree::repository_guard(&run.repo).await;
                        if let Some(stop) = checks
                            .run(
                                &task.preflight,
                                &run.repo,
                                &directory.join("preflight.log"),
                                preflight::COMMAND_TIMEOUT,
                            )
                            .await
                            .wrap_err("preflight could not run")
                            .wrap_err(Scope::Task)?
                        {
                            return Ok(Some(stop));
                        }
                    }
                    // A worktree check can overwrite the key. Only compare
                    // once every declared input is available.
                    if task.worktree_preflight.is_empty()
                        && task.sources.is_empty()
                        && !task.preflight.is_empty()
                        && let Some(stop) =
                            compare_inputs(&sender, &id, task, &checks, None, &tools, &log).await?
                    {
                        return Ok(Some(stop));
                    }
                    let base = worktree::Base {
                        repo: &run.repo,
                        remote: &task.base_remote,
                        branch: &task.base_branch,
                    };
                    let revision = worktree::fetch_revision(&tools, &base, &log)
                        .await
                        .wrap_err(Scope::Repo)?;
                    let source_sha = (!task.sources.is_empty()).then_some(revision.as_str());
                    if source_sha.is_some()
                        && task.worktree_preflight.is_empty()
                        && let Some(stop) =
                            compare_inputs(&sender, &id, task, &checks, source_sha, &tools, &log)
                                .await?
                    {
                        return Ok(Some(stop));
                    }
                    let prepared = worktree::prepare(
                        &tools,
                        &base,
                        &revision,
                        &task.id,
                        Utc::now().timestamp(),
                        &CommandFiles {
                            log: &log,
                            wt_output: &wt_output,
                        },
                        |branch| {
                            let sender = sender.clone();
                            let id = id.clone();
                            async move { reserve_branch(&sender, &id, &branch).await }
                        },
                    )
                    .await
                    .wrap_err("worktree setup failed")?;
                    persist_worktree(&sender, &id, prepared.path.clone()).await?;
                    run.branch = prepared.branch;
                    if !task.worktree_preflight.is_empty() {
                        if let Some(stop) = checks
                            .run(
                                &task.worktree_preflight,
                                &prepared.path,
                                &directory.join("worktree-preflight.log"),
                                preflight::WORKTREE_COMMAND_TIMEOUT,
                            )
                            .await
                            .wrap_err("worktree preflight could not run")
                            .wrap_err(Scope::Task)?
                        {
                            return Ok(Some(stop));
                        }
                        if let Some(stop) =
                            compare_inputs(&sender, &id, task, &checks, source_sha, &tools, &log)
                                .await?
                        {
                            return Ok(Some(stop));
                        }
                    }
                    let text = prompt::initial(
                        task,
                        &run,
                        &prepared.path,
                        memory.as_ref(),
                        hold.as_ref(),
                        check.as_ref(),
                        pulled,
                    );
                    let instructions = directory.join("initial-prompt.txt");
                    let mut payload = OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .mode(0o600)
                        .open(&instructions)?;
                    std::io::Write::write_all(&mut payload, text.as_bytes())?;
                    payload.sync_all()?;
                    let target = tern.create_tab(&run)?;
                    persist_target(&sender, &id, target.clone()).await?;
                    let observation = tern
                        .start_agent(&target, task, &prepared.path, &overlay)
                        .await?;
                    persist_ready(&sender, &id, observation).await?;
                    persist_fence(&sender, &id).await?;
                    tern.prompt(&target, &prompt::pointer(&run, &instructions))
                        .await?;
                    Ok(None)
                }
                .await;
                match outcome {
                    Ok(Some(stop)) => {
                        let _ = sender
                            .send(WorkerEvent::Preflight { run_id: id, stop })
                            .await;
                    }
                    outcome => report_worker(&sender, id, outcome.map(|_| ())).await,
                }
            }),
        );
        Ok(())
    }

    async fn launch_resume(&mut self, mut run: RunRecord) -> Result<RunRecord> {
        if run.native_session.is_none() {
            bail!("run has no saved native omp conversation; cannot resume it as a new session");
        }
        if run.status.holds_slot() || run.awaiting_stop {
            bail!("run is active or still stopping; inspect its Tern tab first");
        }
        self.check_unlocked(&run.task_id, Some(&run.id))?;
        if self.slots()? >= self.config.settings.max_concurrent {
            return Err(CommandError::new(
                ErrorCode::ResourceExhausted,
                "global execution limit reached; resume later",
            )
            .into());
        }
        // The run holds no slot now, so it is not among the holders.
        if let Some(task) = self.config.tasks.get(&run.task_id) {
            let tracked = self.store.tracked()?;
            let holders = tracked.iter().filter(|other| occupies_slot(other));
            if let Some((name, limit)) = ResourceUse::new(&self.config, holders).full(task) {
                return Err(CommandError::new(
                    ErrorCode::ResourceExhausted,
                    format!("resource '{name}' is at its limit of {limit}; resume later"),
                )
                .into());
            }
        }
        let Some(worktree) = run.worktree.clone() else {
            bail!("run has no daemon-created worktree; it cannot be resumed");
        };
        if !worktree.is_dir() {
            let summary = format!(
                "worktree {} is missing; resume refused without recreating it",
                worktree.display()
            );
            run.status = RunStatus::Failed;
            run.finished_at = Some(Utc::now());
            run.summary = Some(summary.clone());
            self.persist_alert(
                &mut run,
                "resume refused because the run worktree is missing",
                RunEvent::State,
            )?;
            bail!(summary);
        }
        let tern = self.tern()?;
        match self.during_tern(tern.check_resume(&run)).await?? {
            Observation::Live(observation) if observation.status == "blocked" => bail!(
                "agent is waiting for human input; answer it in its Tern tab, not through resume"
            ),
            Observation::Live(observation) if observation.status == "working" => {
                bail!("agent is already working")
            }
            _ => {}
        }
        // The schedule can acquire a released task's lock during check_resume.
        self.check_unlocked(&run.task_id, Some(&run.id))?;
        let initial_not_submitted = run.segment == 0 && !run.prompt_submitted;
        if let Some(task) = self.config.tasks.get(&run.task_id) {
            run.timeout_secs = task.timeout_secs;
        }
        run.segment += 1;
        run.result_path = self
            .paths
            .run_dir(&run.id)
            .join(format!("segment-{}", run.segment))
            .join("result.json");
        run.report_stamp = None;
        run.summary = None;
        run.artifacts.clear();
        run.released = false;
        run.tab_closed = false;
        run.saw_activity = false;
        begin_segment(&mut run, Utc::now())?;
        self.persist(&mut run, "manual resume reserves a new execution budget")?;
        let advisor_model = self
            .config
            .tasks
            .get(&run.task_id)
            .and_then(|task| task.advisor_model.clone());
        let overlay = self.prepare_files(&run, advisor_model.as_deref())?;
        let instructions = self.paths.run_dir(&run.id).join("initial-prompt.txt");
        let sender = self.worker_tx.clone();
        let worker_run = run.clone();
        let id = run.id.clone();
        self.workers.insert(
            id.clone(),
            tokio::spawn(async move {
                let outcome = async {
                    let target = tern.resume_target(&worker_run).await?;
                    persist_target(&sender, &id, target.clone()).await?;
                    let observation = tern
                        .resume_agent(&target, &worker_run, &worktree, &overlay)
                        .await?;
                    persist_ready(&sender, &id, observation).await?;
                    persist_fence(&sender, &id).await?;
                    let text = prompt::resume(
                        &worker_run,
                        &worktree,
                        &instructions,
                        initial_not_submitted,
                    );
                    tern.prompt_resume(&target, &worker_run, &text).await
                }
                .await;
                report_worker(&sender, id, outcome).await;
            }),
        );
        Ok(run)
    }

    async fn worker_event(&mut self, event: WorkerEvent) -> Result<()> {
        match event {
            WorkerEvent::Branch {
                run_id,
                branch,
                ack,
            } => {
                let result = (|| {
                    let mut run = self.record(&run_id)?;
                    if run.status != RunStatus::Starting {
                        bail!("run no longer permits setup");
                    }
                    if self.store.branch_taken(&branch)? {
                        return Ok(false);
                    }
                    run.branch = branch;
                    self.persist(&mut run, "run-unique work branch reserved")?;
                    Ok(true)
                })();
                let _ = ack.send(result.map_err(|error: eyre::Report| format!("{error:#}")));
            }
            WorkerEvent::Worktree { run_id, path, ack } => {
                let result = (|| {
                    let mut run = self.record(&run_id)?;
                    run.worktree = Some(path);
                    self.atomically(|engine| {
                        engine.persist(&mut run, "run worktree created")?;
                        engine.store.remember_cleanup_worktree(&run)
                    })?;
                    if run.status != RunStatus::Starting {
                        bail!("run no longer permits startup");
                    }
                    Ok(())
                })();
                let _ = ack.send(result.map_err(|error: eyre::Report| format!("{error:#}")));
            }
            WorkerEvent::CleanupReady { run_id, ack } => {
                let result = self.cleanup_ready(&run_id).await;
                let _ = ack.send(result.map_err(|error| format!("{error:#}")));
            }
            WorkerEvent::Cleaned { run_id, result } => self.cleanup_finished(&run_id, result)?,
            WorkerEvent::Target {
                run_id,
                target,
                ack,
            } => {
                let result = (|| {
                    let mut run = self.record(&run_id)?;
                    run.target = Some(target);
                    self.persist(&mut run, "run target identity saved")?;
                    if run.status != RunStatus::Starting {
                        bail!("run no longer permits startup");
                    }
                    Ok(())
                })();
                let _ = ack.send(result.map_err(|error: eyre::Report| format!("{error:#}")));
            }
            WorkerEvent::Ready {
                run_id,
                observation,
                ack,
            } => {
                let result = (|| {
                    let mut run = self.record(&run_id)?;
                    if let Some(native) = observation.native_session {
                        run.native_session = Some(native);
                    }
                    self.persist(
                        &mut run,
                        "native session identity saved before prompt submission",
                    )?;
                    if run.status != RunStatus::Starting {
                        bail!("run no longer permits prompt submission");
                    }
                    Ok(())
                })();
                let _ = ack.send(result.map_err(|error: eyre::Report| format!("{error:#}")));
            }
            WorkerEvent::Fence { run_id, ack } => {
                let result = (|| {
                    let mut run = self.record(&run_id)?;
                    if run.status != RunStatus::Starting
                        || run.deadline.is_none_or(|deadline| deadline <= Utc::now())
                    {
                        bail!("run no longer permits prompt submission");
                    }
                    // Persist intent before sending. A crash here must never cause automatic re-submission.
                    run.prompt_submitted = true;
                    self.persist_event(
                        &mut run,
                        "prompt submission intent committed",
                        RunEvent::PromptSubmissionIntent,
                    )
                })();
                let _ = ack.send(result.map_err(|error: eyre::Report| format!("{error:#}")));
            }
            WorkerEvent::Preflight { run_id, stop } => {
                self.workers.remove(&run_id);
                let mut run = self.record(&run_id)?;
                if run.status != RunStatus::Starting {
                    return Ok(());
                }
                run.released = true;
                run.awaiting_stop = false;
                run.deadline = None;
                run.finished_at = Some(Utc::now());
                match stop {
                    preflight::Stop::Failed(summary) => {
                        run.status = RunStatus::Skipped;
                        run.summary = Some(format!(
                            "{summary} (rerun with `reveil run {}` once fixed)",
                            run.task_id
                        ));
                        self.persist_alert(
                            &mut run,
                            "preflight failed; occurrence skipped",
                            RunEvent::PreflightFailed,
                        )?;
                    }
                    preflight::Stop::NothingToDo(summary) => {
                        run.status = RunStatus::NoChanges;
                        run.summary = Some(summary);
                        self.persist_event(
                            &mut run,
                            "preflight reported nothing to do; omp not started",
                            RunEvent::PreflightEmpty,
                        )?;
                    }
                    preflight::Stop::Unchanged(summary) => {
                        run.status = RunStatus::NoChanges;
                        run.summary = Some(summary);
                        self.persist_event(
                             &mut run,
                             "preflight key unchanged since the last no_changes run; omp not started",
                             RunEvent::PreflightUnchanged,
                         )?;
                    }
                    preflight::Stop::SourcesUnchanged(summary) => {
                        run.status = RunStatus::NoChanges;
                        run.summary = Some(summary);
                        self.persist_event(
                            &mut run,
                            "task sources unchanged; omp not started",
                            RunEvent::SourcesUnchanged,
                        )?;
                    }
                }
                // A worktree preflight leaves a worktree nobody will use.
                self.start_cleanup(&mut run)?;
            }
            WorkerEvent::Inputs {
                run_id,
                key,
                fingerprint,
                base_sha,
                ack,
            } => {
                let result = (|| {
                    let mut run = self.record(&run_id)?;
                    if run.status != RunStatus::Starting {
                        bail!("run no longer permits startup");
                    }
                    run.preflight_key = key;
                    let previous = self
                        .store
                        .baseline(&run, &fingerprint, base_sha.is_some())?;
                    self.persist_event(
                        &mut run,
                        "task inputs recorded",
                        RunEvent::Inputs {
                            fingerprint: &fingerprint,
                            base_sha: base_sha.as_deref(),
                        },
                    )?;
                    Ok(previous)
                })();
                let _ = ack.send(result.map_err(|error: eyre::Report| format!("{error:#}")));
            }
            WorkerEvent::Inconclusive {
                run_id,
                reason,
                ack,
            } => {
                let result = (|| {
                    let mut run = self.record(&run_id)?;
                    if run.status != RunStatus::Starting {
                        bail!("run no longer permits startup");
                    }
                    // A non-null key makes this the latest keyed attempt.
                    // No valid check key can match the empty string.
                    run.preflight_key = Some(String::new());
                    self.persist_event(
                        &mut run,
                        &format!("preflight inconclusive: {reason}"),
                        RunEvent::PreflightInconclusive,
                    )
                })();
                let _ = ack.send(result.map_err(|error: eyre::Report| format!("{error:#}")));
            }
            WorkerEvent::Finished { run_id } => {
                self.workers.remove(&run_id);
                let mut run = self.record(&run_id)?;
                if run.status == RunStatus::Starting {
                    run.status = RunStatus::Working;
                    run.saw_activity = true;
                    self.atomically(|engine| {
                        engine.persist(
                            &mut run,
                            "prompt submission acknowledged; awaiting native activity or report",
                        )?;
                        engine.store.startup_succeeded(&run)
                    })?;
                } else if run.awaiting_stop {
                    self.signal_interrupt(&mut run).await?;
                }
            }
            WorkerEvent::Failed {
                run_id,
                error,
                scope,
            } => {
                self.workers.remove(&run_id);
                let mut run = self.record(&run_id)?;
                if run.awaiting_stop {
                    self.signal_interrupt(&mut run).await?;
                    return Ok(());
                }
                if !matches!(
                    run.status,
                    RunStatus::Starting | RunStatus::Working | RunStatus::Attention
                ) {
                    return Ok(());
                }
                let observation = if let Some(target) = &run.target {
                    let tern = self.tern()?;
                    self.during_tern(tern.observe(target, run.native_session.as_ref()))
                        .await?
                        .ok()
                } else {
                    None
                };
                if run.prompt_submitted
                    && observation.as_ref().is_none_or(|observation| {
                        matches!(observation, Observation::Live(agent) if agent.status == "unknown")
                    })
                {
                    run.status = RunStatus::Working;
                    run.summary = Some(format!(
                        "submission reply failed and native execution is uncertain; preserving the deadline without resending: {error}"
                    ));
                    self.persist(&mut run, "retained uncertain submission for reconciliation")?;
                    return Ok(());
                }
                if let Some(Observation::Live(observation)) = observation {
                    if observation.native_session.is_some() {
                        run.native_session = observation.native_session;
                    }
                    if observation.status == "blocked" {
                        return self.human_wait(&mut run, observation.approval);
                    } else if run.prompt_submitted
                        && (observation.status == "working"
                            || file_stamp(&run.result_path)?.is_some())
                    {
                        run.status = RunStatus::Working;
                        run.saw_activity |= observation.status == "working";
                        run.summary = Some(format!(
                            "submission reply failed, but native execution is observable; monitoring without resending: {error}"
                        ));
                        self.persist(
                            &mut run,
                            "reattached observed execution after uncertain submission reply",
                        )?;
                        return Ok(());
                    } else if run.prompt_submitted
                        && observation.status == "idle"
                        && transcript_has_no_messages(run.native_session.as_ref())
                        && self.close_unstarted(&mut run, &error, scope).await?
                    {
                        return Ok(());
                    } else {
                        run.status = if run.prompt_submitted {
                            RunStatus::Unknown
                        } else {
                            RunStatus::Failed
                        };
                        run.awaiting_stop = observation.status == "working";
                    }
                } else {
                    run.status = if run.prompt_submitted {
                        RunStatus::Unknown
                    } else {
                        RunStatus::Failed
                    };
                }
                run.summary = Some(format!(
                    "startup/submission failed; no automatic retry: {error}"
                ));
                // Without a tab or worktree there is nothing to inspect or
                // recover, so the failure must not hold the task.
                let nothing_created = run.target.is_none() && run.worktree.is_none();
                if nothing_created {
                    run.released = true;
                    run.deadline = None;
                    run.finished_at = Some(Utc::now());
                }
                self.startup_failed(
                    &mut run,
                    scope,
                    if nothing_created {
                        "startup failed before any tab or worktree existed; task not locked"
                    } else {
                        "uncertain or failed startup retained for manual recovery"
                    },
                )?;
            }
        }
        Ok(())
    }

    async fn observe_all(&mut self) -> Result<()> {
        let mut observations = JoinSet::new();
        for run in self.store.tracked()? {
            if run.tab_closed {
                continue;
            }
            if run.status == RunStatus::Starting && self.workers.contains_key(&run.id) {
                continue;
            }
            if let Some(target) = run.target.clone() {
                let tern = self.tern()?;
                observations.spawn(async move {
                    let observation = tern.observe(&target, run.native_session.as_ref()).await;
                    (run.id, observation)
                });
            }
        }
        let queried = !observations.is_empty();
        let mut uncertain = false;
        while !observations.is_empty() {
            let observation = self
                .during_tern(observations.join_next())
                .await?
                .expect("nonempty batch");
            let (id, observation) = observation?;
            match observation {
                Ok(observation) => self.apply_observation(&id, observation).await?,
                Err(error) => {
                    uncertain = true;
                    tracing::debug!(run = %id, %error, "Tern state unavailable; preserve identity and deadline, suspend dispatch");
                }
            }
        }
        let now = Utc::now();
        self.backend_uncertain = uncertain;
        if queried && !uncertain {
            self.last_observed_at = Some(now);
        }
        for run in self.store.tracked()? {
            if run.status.holds_slot() && run.deadline.is_some_and(|deadline| deadline <= now) {
                self.interrupt_run(run, true).await?;
            }
        }
        Ok(())
    }

    fn human_wait(&mut self, run: &mut RunRecord, approval: Option<Approval>) -> Result<()> {
        let waiting = run.status == RunStatus::Attention && run.finished_at.is_none();
        if waiting && run.approval == approval {
            return Ok(());
        }
        let new_request = !waiting
            || run.approval.as_ref().map(|a| a.requested_at)
                != approval.as_ref().map(|a| a.requested_at);
        run.status = RunStatus::Attention;
        run.deadline = None;
        run.finished_at = None;
        run.summary = Some(match &approval {
            Some(request) => {
                let tool = request.tool.as_deref().unwrap_or("tool");
                let action = match &request.target {
                    Some(target) => format!("{tool} ({target})"),
                    None => tool.to_owned(),
                };
                format!(
                    "Approval required: {action}; {} pending since {}. Review in the run's Tern tab",
                    request.pending,
                    request
                        .requested_at
                        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
                )
            }
            None => "human input required in the run's Tern tab".into(),
        });
        run.approval = approval;
        if new_request {
            self.persist_alert(run, "native lifecycle reconciled", RunEvent::HumanWait)
        } else {
            self.persist(run, "pending approval details updated")
        }
    }

    async fn apply_observation(&mut self, id: &str, observation: Observation) -> Result<()> {
        let mut run = self.record(id)?;
        match observation {
            Observation::Exited => {
                let active = matches!(
                    run.status,
                    RunStatus::Starting | RunStatus::Working | RunStatus::Attention
                );
                if active || run.awaiting_stop {
                    run.awaiting_stop = false;
                    if active {
                        run.status = RunStatus::Interrupted;
                        run.finished_at = Some(Utc::now());
                        run.summary = Some("omp exited; original terminal and conversation retained for manual resume".into());
                    }
                    let reason = "agent exited without closing the owned terminal";
                    if active {
                        self.persist_alert(&mut run, reason, RunEvent::State)?;
                    } else {
                        self.persist(&mut run, reason)?;
                    }
                }
            }
            Observation::Gone | Observation::IdentityChanged => {
                run.awaiting_stop = false;
                run.tab_closed = true;
                let active = matches!(
                    run.status,
                    RunStatus::Starting | RunStatus::Working | RunStatus::Attention
                );
                if active {
                    run.status = RunStatus::Interrupted;
                    run.summary =
                        Some("owned agent or target disappeared; no automatic restart".into());
                    run.finished_at = Some(Utc::now());
                }
                let reason = "owned target no longer available";
                if active {
                    self.persist_alert(&mut run, reason, RunEvent::State)?;
                } else {
                    self.persist(&mut run, reason)?;
                }
            }
            Observation::Live(observation) => {
                let mut changed = false;
                if run.native_session.is_none() && observation.native_session.is_some() {
                    run.native_session = observation.native_session;
                    changed = true;
                }
                if run.awaiting_stop {
                    if !run.interrupt_sent
                        && matches!(observation.status.as_str(), "working" | "unknown")
                    {
                        self.signal_interrupt(&mut run).await?;
                    }
                    // A blocked turn is still live. Never retry Escape on an
                    // approval, but keep the slot and context until it settles.
                    if observation.status != "idle" || self.workers.contains_key(id) {
                        return Ok(());
                    }
                    run.awaiting_stop = false;
                    changed = true;
                } else if observation.status == "working"
                    || (observation.status == "blocked"
                        && observation.approval.is_some()
                        && run.finished_at.is_some())
                {
                    if !run.status.holds_slot() {
                        run.segment += 1;
                        run.report_stamp = file_stamp(&run.result_path)?;
                        run.released = false;
                        if let Some(task) = self.config.tasks.get(&run.task_id) {
                            run.timeout_secs = task.timeout_secs;
                        }
                        begin_segment(&mut run, Utc::now())?;
                        run.status = RunStatus::Working;
                        run.summary = None;
                        changed = true;
                    } else if run.status == RunStatus::Starting && run.prompt_submitted {
                        run.status = RunStatus::Working;
                        changed = true;
                    }
                    if observation.status == "blocked" {
                        return self.human_wait(&mut run, observation.approval);
                    }
                    if !run.saw_activity {
                        run.saw_activity = true;
                        changed = true;
                    }
                } else if observation.status == "blocked"
                    && (run.status.holds_slot()
                        || (run.status == RunStatus::Attention && run.finished_at.is_none()))
                {
                    return self.human_wait(&mut run, observation.approval);
                } else if observation.status == "idle"
                    && (run.status.holds_slot()
                        || (run.status == RunStatus::Attention && run.finished_at.is_none()))
                    && !self.workers.contains_key(id)
                {
                    let fresh = file_stamp(&run.result_path)?;
                    if fresh.is_some() && fresh != run.report_stamp {
                        if run.native_session.is_none() {
                            self.unknown_report(
                                &mut run,
                                "report exists but native session identity is unavailable",
                            )?;
                            return Ok(());
                        }
                        match read_result(&run.result_path) {
                            Ok(Report {
                                result,
                                next_run,
                                memory,
                                follow_up,
                                hold,
                            }) => {
                                run.status = match result.outcome {
                                    Outcome::Success => RunStatus::Success,
                                    Outcome::NoChanges => RunStatus::NoChanges,
                                    Outcome::NeedsAttention => RunStatus::Attention,
                                    Outcome::Failed => RunStatus::Failed,
                                };
                                run.summary = Some(result.summary);
                                run.artifacts = result.artifacts;
                                run.report_stamp = fresh;
                                run.finished_at = Some(Utc::now());
                                run.deadline = None;
                                // Commit all effects of one report before closing its tab.
                                self.atomically(|engine| {
                                    let event = match run.status {
                                        RunStatus::NoChanges => RunEvent::AgentNoChanges,
                                        RunStatus::Attention if engine.pending_pr(&run).is_some() => RunEvent::MergeWait,
                                        RunStatus::Attention => RunEvent::HumanWait,
                                        _ => RunEvent::AgentResult,
                                    };
                                    let alert = matches!(event, RunEvent::HumanWait) || run.status == RunStatus::Failed;
                                    engine.persist_event(&mut run, "business result and native session committed before tab cleanup", event)?;
                                    if alert {
                                        engine.store.enqueue_notice(&Notice::run(&run))?;
                                    }
                                    engine.apply_context(&run, next_run, memory, follow_up)?;
                                    engine.apply_hold(&run, hold)
                                })?;
                                if run.status.is_success() {
                                    self.close_success(&mut run).await?;
                                }
                                return Ok(());
                            }
                            Err(error) => {
                                self.unknown_report(
                                    &mut run,
                                    &format!("invalid result.json: {error:#}"),
                                )?;
                                return Ok(());
                            }
                        }
                    } else if run.saw_activity
                        || run.status == RunStatus::Attention
                        || run
                            .started_at
                            .is_some_and(|start| Utc::now() - start > TimeDelta::seconds(10))
                    {
                        if fresh.is_some()
                            && run.segment > 0
                            && self.restore_advisor_attention(&mut run)?
                        {
                            return Ok(());
                        }
                        self.unknown_report(&mut run, "agent settled without a new valid result.json; idle does not establish success")?;
                        return Ok(());
                    }
                }
                if changed {
                    self.persist(&mut run, "native lifecycle reconciled")?;
                }
            }
        }
        Ok(())
    }

    // omp can start another turn for advisor feedback after reporting idle.
    // Only retain an already committed request for human input, never success.
    fn restore_advisor_attention(&mut self, run: &mut RunRecord) -> Result<bool> {
        let previous = self
            .store
            .events(&run.id)?
            .into_iter()
            .rev()
            .find_map(|mut event| {
                let snapshot = event.get_mut("run")?;
                (snapshot["segment"].as_u64()? < u64::from(run.segment)).then(|| snapshot.take())
            });
        let Some(previous) = previous else {
            return Ok(false);
        };
        let previous: RunRecord = serde_json::from_value(previous)?;
        let (Some(finished), Some(session)) = (previous.finished_at, &previous.native_session)
        else {
            return Ok(false);
        };
        if previous.status != RunStatus::Attention
            || previous.released
            || previous.segment != run.segment - 1
            || previous.report_stamp != run.report_stamp
            || run.native_session.as_ref() != Some(session)
            || !advisor_followup(session, finished)
        {
            return Ok(false);
        }
        run.status = RunStatus::Attention;
        run.summary = previous.summary;
        run.finished_at = Some(Utc::now());
        run.deadline = None;
        self.persist(run, "advisor follow-up retained pending human input")?;
        Ok(true)
    }

    fn unknown_report(&mut self, run: &mut RunRecord, message: &str) -> Result<()> {
        run.status = RunStatus::Unknown;
        run.summary = Some(message.into());
        run.finished_at = Some(Utc::now());
        run.deadline = None;
        self.persist_alert(
            run,
            "business outcome unknown; manual recovery required",
            RunEvent::State,
        )
    }

    async fn close_success(&mut self, run: &mut RunRecord) -> Result<()> {
        if let Some(target) = &run.target {
            let tern = self.tern()?;
            let close = match &run.native_session {
                Some(session) => {
                    self.during_tern(tern.close_idle_tab_for_cleanup(target, session))
                        .await?
                }
                None => Err(eyre!("cannot verify the run's native session")),
            };
            match close {
                Ok(()) => {
                    run.tab_closed = true;
                    self.persist(run, "only the owned successful run tab was closed")?;
                    self.start_cleanup(run)?;
                }
                Err(error) => {
                    if run.worktree.is_some() {
                        run.cleanup =
                            Some("skipped: run tab could not be closed; worktree retained".into());
                    }
                    self.store.save(
                        run,
                        &format!(
                            "result saved; run tab retained because safe close failed: {error:#}"
                        ),
                    )?;
                    tracing::warn!(run = %run.id, %error, "successful run tab retained");
                }
            }
        }
        Ok(())
    }

    async fn interrupt_run(&mut self, mut run: RunRecord, timed_out: bool) -> Result<RunRecord> {
        if run.status == RunStatus::Queued {
            run.status = RunStatus::Cancelled;
            run.released = true;
            run.finished_at = Some(Utc::now());
            run.summary = Some("queued run cancelled explicitly".into());
            self.persist(&mut run, "manual queue cancellation")?;
            return Ok(run);
        }
        run.status = if timed_out {
            RunStatus::TimedOut
        } else {
            RunStatus::Interrupted
        };
        run.finished_at = Some(Utc::now());
        run.summary = Some(
            if timed_out {
                "automatic execution budget expired"
            } else {
                "interrupted explicitly"
            }
            .into(),
        );
        // A setup worker owns only git and wt subprocesses until it records
        // the worktree; stopping it kills wt. Later phases must finish their
        // Tern command, so what they leave in Tern is known.
        if run.target.is_none()
            && run.worktree.is_none()
            && let Some(worker) = self.workers.remove(&run.id)
        {
            worker.abort();
        }
        run.awaiting_stop = run.target.is_some();
        run.interrupt_sent = false;
        self.persist_alert(
            &mut run,
            "interruption intent recorded before sending input",
            RunEvent::State,
        )?;
        self.signal_interrupt(&mut run).await?;
        Ok(run)
    }

    async fn signal_interrupt(&mut self, run: &mut RunRecord) -> Result<()> {
        if let Some(target) = &run.target {
            let tern = self.tern()?;
            match self
                .during_tern(tern.interrupt(target, run.native_session.as_ref()))
                .await?
            {
                Ok(()) => {
                    run.interrupt_sent = true;
                    self.persist(run, "owned agent acknowledged interruption input")?;
                }
                Err(error) => {
                    run.interrupt_sent = false;
                    run.summary = Some(format!(
                        "{:?}; interrupt delivery failed or is uncertain: {error:#}. Inspect the run's Tern tab; execution slot remains reserved",
                        run.status
                    ));
                    self.persist(
                        run,
                        "interrupt delivery uncertain; durable stop intent remains pending",
                    )?;
                }
            }
        }
        Ok(())
    }

    /// Close a run whose prompt never reached omp: submission failed, the
    /// agent is idle and its transcript holds no message. Closing the tab
    /// discards any unsent input, so no work can follow; the worktree is
    /// removed and the task is not locked. Returns `false`, changing nothing,
    /// when the tab cannot be closed safely.
    async fn close_unstarted(
        &mut self,
        run: &mut RunRecord,
        error: &str,
        scope: Scope,
    ) -> Result<bool> {
        let Some(target) = run.target.clone() else {
            return Ok(false);
        };
        let tern = self.tern()?;
        let Some(session) = &run.native_session else {
            return Ok(false);
        };
        if let Err(close_error) = self
            .during_tern(tern.close_idle_tab_for_cleanup(&target, session))
            .await?
        {
            tracing::warn!(run = %run.id, error = %close_error, "unstarted run tab retained");
            return Ok(false);
        }
        run.tab_closed = true;
        run.native_session = None;
        run.status = RunStatus::Failed;
        run.released = true;
        run.deadline = None;
        run.finished_at = Some(Utc::now());
        run.summary = Some(format!(
            "prompt never reached omp; tab closed, no automatic retry: {error}"
        ));
        self.startup_failed(
            run,
            scope,
            "prompt never reached omp; run closed without work",
        )?;
        self.start_cleanup(run)?;
        Ok(true)
    }

    fn reload_checked(&mut self) -> Result<()> {
        self.reload(true)?;
        if let Some(error) = &self.config_error {
            return Err(CommandError::new(
                ErrorCode::ConfigInvalid,
                format!("configuration rejected: {error}"),
            )
            .into());
        }
        Ok(())
    }

    fn manual_task<'a>(
        &self,
        config: &'a Config,
        invalid: &BTreeMap<String, String>,
        id: &str,
    ) -> Result<&'a Task> {
        if let Some(reason) = invalid.get(id) {
            return Err(CommandError::new(ErrorCode::ConfigInvalid, reason).into());
        }
        let task = config
            .tasks
            .get(id)
            .ok_or_else(|| CommandError::task_not_found(id))?;
        if let Some(stop) = self.task_stop(task) {
            return Err(CommandError::new(ErrorCode::DispatchSuspended, stop.message()).into());
        }
        Ok(task)
    }

    async fn command(&mut self, command: Command) -> Result<Value> {
        match command {
            Command::Status => self.status(),
            Command::Doctor => {
                let paths = self.paths.clone();
                let config = Arc::clone(&self.config);
                self.during_tern(crate::doctor::daemon_checks(
                    &paths,
                    &config.settings.tern_session,
                ))
                .await?
            }
            Command::TestNotification => {
                unreachable!("notification tests run outside the command loop")
            }
            Command::CleanupList => self.store.cleanup_list(),
            Command::CleanupInspect { run_id } => self.store.cleanup_inspect(&run_id),
            Command::CleanupRetry { run_id } => self.retry_cleanup(&run_id).await,
            Command::HistoryPage(query) => self
                .store
                .history_page(&query, |run| Ok(serde_json::to_value(self.flagged(run)?)?)),
            Command::RunState { run_id } => {
                let run = self.record(&run_id)?;
                Ok(serde_json::to_value(self.flagged(&run)?)?)
            }
            Command::History { task_id, limit } => {
                let runs = self.store.history(task_id.as_deref(), limit)?;
                let runs = runs
                    .iter()
                    .map(|run| self.flagged(run))
                    .collect::<Result<Vec<_>>>()?;
                Ok(serde_json::to_value(runs)?)
            }
            Command::ShowPage(query) => self
                .store
                .show_page(&query, |run| Ok(serde_json::to_value(self.flagged(run)?)?)),
            Command::Reload => {
                self.reload_checked()?;
                Ok(json!({"reloaded":true}))
            }
            Command::Stop => Ok(json!({"stopping":true,"agents_interrupted":false})),
            Command::ResumeDispatch => self.resume_dispatch(Scope::Global, ""),
            Command::ResumeScope { scope, key } => {
                let scope = match scope.as_str() {
                    "task" if !key.is_empty() => Scope::Task,
                    "repo" if Path::new(&key).is_absolute() => Scope::Repo,
                    _ => {
                        return Err(CommandError::new(
                            ErrorCode::InvalidArguments,
                            "expected a task id or absolute repository path",
                        )
                        .into());
                    }
                };
                self.resume_dispatch(scope, &key)
            }
            Command::RunPreview { task_id } => {
                // Reload would also update cursors and discard overrides. Validate
                // the same on-disk inputs without changing any daemon state.
                let (config, invalid) = config::load_for_scheduler(&self.paths.config)
                    .map_err(|e| CommandError::from_report(e, ErrorCode::ConfigInvalid))?;
                let task = self.manual_task(&config, &invalid, &task_id)?;
                self.check_unlocked(&task_id, None)?;
                Ok(json!({
                    "task_id": task.id, "dry_run": true, "would_enqueue": true,
                    "enabled": task.enabled, "repo": task.repo, "base_branch": task.base_branch,
                    "model": task.model, "timeout_secs": task.timeout_secs,
                    "preflight_checks": task.preflight.len(),
                    "worktree_preflight_checks": task.worktree_preflight.len(),
                    "resources": task.resources, "occupied_slots": self.slots()?,
                    "max_concurrent": config.settings.max_concurrent,
                    "backend_uncertain": self.backend_uncertain,
                }))
            }
            Command::Run { task_id } => {
                self.reload_checked()?;
                let config = Arc::clone(&self.config);
                let task = self.manual_task(&config, &self.task_config_errors, &task_id)?;
                let run = self.enqueue(task, Utc::now(), true)?;
                Ok(serde_json::to_value(run)?)
            }
            Command::Resume { run_id, expected } => {
                let run = self
                    .checked_run(&run_id, RunAction::Resume, expected)
                    .await?;
                Ok(serde_json::to_value(self.launch_resume(run).await?)?)
            }
            Command::Interrupt { run_id, expected } => {
                let run = self
                    .checked_run(&run_id, RunAction::Interrupt, expected)
                    .await?;
                Ok(serde_json::to_value(self.interrupt_run(run, false).await?)?)
            }
            Command::Clear { run_id, expected } => {
                let mut run = self
                    .checked_run(&run_id, RunAction::Clear, expected)
                    .await?;
                run.released = true;
                self.persist(
                    &mut run,
                    "task lock explicitly released; tab and native conversation retained",
                )?;
                Ok(serde_json::to_value(run)?)
            }
            Command::LockAcquire { name, run_id } => {
                check_lock_name(&name)?;
                let run = self.record(&run_id)?;
                if !run.status.holds_slot() {
                    bail!(
                        "run {run_id} is {:?}; only a starting or working run can hold a lock",
                        run.status
                    );
                }
                self.store.release_inactive_locks()?;
                let acquired = match self.store.lock(&name)? {
                    Some(lock) => lock.run_id == run_id,
                    None => {
                        self.store.put_lock(&name, &run_id, Utc::now())?;
                        true
                    }
                };
                Ok(json!({"acquired": acquired, "lock": self.store.lock(&name)?}))
            }
            Command::LockRelease {
                name,
                run_id,
                force,
            } => {
                let Some(lock) = self.store.lock(&name)? else {
                    return Ok(json!({"released": false, "lock": null}));
                };
                if !force && run_id.as_deref() != Some(lock.run_id.as_str()) {
                    bail!(
                        "lock {name} is held by run {}; release it as that run or pass --force",
                        lock.run_id
                    );
                }
                self.store.delete_lock(&name)?;
                Ok(json!({"released": true, "lock": lock}))
            }
            Command::LockList => {
                self.store.release_inactive_locks()?;
                Ok(json!({"locks": self.store.locks()?}))
            }
            Command::ClearMemory {
                task_id,
                expected_source,
            } => {
                if !self.config.tasks.contains_key(&task_id) {
                    return Err(CommandError::task_not_found(&task_id).into());
                }
                let cleared = self
                    .store
                    .clear_memory(&task_id, expected_source.as_deref())?;
                Ok(json!({"task_id":task_id, "cleared":cleared}))
            }
            Command::CancelFollowUp { task_id, key } => {
                if !self.config.tasks.contains_key(&task_id) {
                    return Err(CommandError::task_not_found(&task_id).into());
                }
                let cancelled = self.store.delete_follow_up(&task_id, &key)?;
                Ok(json!({"task_id":task_id, "key":key, "cancelled":cancelled}))
            }
            Command::CancelFollowUpIfCurrent {
                task_id,
                key,
                reservation,
            } => {
                let task = self
                    .config
                    .tasks
                    .get(&task_id)
                    .ok_or_else(|| CommandError::task_not_found(&task_id))?;
                self.store
                    .cancel_follow_up(task, &key, &reservation, Utc::now())?;
                Ok(json!({"task_id":task_id, "key":key, "cancelled":true}))
            }
            Command::Reschedule {
                task_id,
                due_at,
                reason,
            } => {
                self.reload_checked()?;
                let config = Arc::clone(&self.config);
                let task = config
                    .tasks
                    .get(&task_id)
                    .ok_or_else(|| CommandError::task_not_found(&task_id))?;
                let Some(due_at) = due_at else {
                    let cleared = self.overrides.contains_key(&task_id);
                    self.discard_override(&task_id, "cleared by `reveil task reschedule --clear`")?;
                    return Ok(json!({
                        "task": task_id,
                        "cleared": cleared,
                        "next_due": self.next_due.get(&task_id).copied().flatten(),
                    }));
                };
                if !task.enabled {
                    bail!("task {task_id} is disabled; enable it before rescheduling");
                }
                let now = Utc::now();
                if due_at <= now {
                    bail!("the next run must be in the future, got {due_at}");
                }
                let value = Override {
                    task_id: task_id.clone(),
                    due_at,
                    source_run: None,
                    usage_deferred: false,
                    reason: reason
                        .map(|reason| reason.trim().to_owned())
                        .filter(|reason| !reason.is_empty()),
                    created_at: now,
                    schedule: task.schedule_fingerprint(),
                };
                self.set_override(value.clone())?;
                tracing::info!(task = %task_id, due = %due_at, "next run rescheduled by hand");
                Ok(json!({"task": task_id, "override": value}))
            }
        }
    }
}

/// Lock names share the task key alphabet.
fn check_lock_name(name: &str) -> Result<()> {
    let valid = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if !valid {
        bail!("lock name '{name}' is invalid; use letters, digits and ._- only");
    }
    Ok(())
}

/// Summary text cut to fit a notification.
fn shorten(summary: &str) -> String {
    if summary.chars().count() > NOTIFICATION_SUMMARY_CHARS {
        let cut: String = summary
            .chars()
            .take(NOTIFICATION_SUMMARY_CHARS - 1)
            .collect();
        format!("{cut}…")
    } else {
        summary.to_string()
    }
}

/// Whether omp's transcript proves that no prompt was ever accepted: it can
/// be read and holds entries, none of them a message. Anything unreadable or
/// unrecognized counts as possible work.
fn transcript_has_no_messages(native: Option<&NativeSession>) -> bool {
    use std::io::BufRead;
    let Some(native) = native.filter(|native| native.agent == "omp" && native.kind == "path")
    else {
        return false;
    };
    let Ok(file) = File::open(&native.value) else {
        return false;
    };
    let mut entries = 0;
    for line in std::io::BufReader::new(file).lines() {
        let Ok(entry) = line
            .map_err(eyre::Report::from)
            .and_then(|line| serde_json::from_str::<Value>(&line).map_err(eyre::Report::from))
        else {
            return false;
        };
        if matches!(
            entry.get("type").and_then(Value::as_str),
            Some("message" | "custom_message")
        ) {
            return false;
        }
        entries += 1;
    }
    entries > 0
}

fn advisor_followup(session: &NativeSession, since: DateTime<Utc>) -> bool {
    use std::io::BufRead;
    if session.agent != "omp" || session.kind != "path" {
        return false;
    }
    let Ok(file) = File::open(&session.value) else {
        return false;
    };
    let mut advisor = false;
    for line in std::io::BufReader::new(file).lines() {
        let Some(entry) = line
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        else {
            return false;
        };
        let kind = entry["type"].as_str();
        if !matches!(kind, Some("message" | "custom_message")) {
            continue;
        }
        let Some(at) = entry["timestamp"]
            .as_str()
            .and_then(|s| s.parse::<DateTime<Utc>>().ok())
        else {
            return false;
        };
        if at < since {
            continue;
        }
        match kind {
            Some("custom_message") if entry["customType"] == "advisor" => advisor = true,
            Some("message")
                if advisor
                    && matches!(
                        entry["message"]["role"].as_str(),
                        Some("assistant" | "toolResult" | "developer")
                    ) => {}
            _ => return false,
        }
    }
    advisor
}

/// Whether `run` occupies an execution slot: it is starting or working, or
/// its interruption has not settled.
fn occupies_slot(run: &RunRecord) -> bool {
    run.status.holds_slot() || run.awaiting_stop
}

/// What dispatch does with a queued run that an execution slot is free for.
enum Admission<'a> {
    /// A task-local error or a stop for this task or repository.
    Suspended(String),
    /// Its task was removed, or disabled for a scheduled run: cancelled.
    Ineligible,
    /// The run with this ID took the task lock meanwhile: skipped.
    Locked(String),
    /// The latest charges are being read or have reached a task limit.
    Budget(budget::Block),
    /// This resource of its task is at its limit: the run stays queued.
    Full(&'a str, usize),
    /// An early run while usage is low: skipped.
    Dropped(usage::Block),
    /// A scheduled run while usage is low: its task runs after the block.
    Deferred(&'a Task, usage::Block),
    /// It starts.
    Start(&'a Task),
}

/// How many runs hold each resource of `[settings.resource_limits]`. A run
/// holds the resources its task names in the current configuration, so a
/// run whose task was removed holds none. The named locks of `reveil lock`
/// are separate: a run takes and returns those itself.
struct ResourceUse<'a> {
    limits: &'a BTreeMap<String, usize>,
    held: HashMap<&'a str, usize>,
}

impl<'a> ResourceUse<'a> {
    /// The use by `holders`, the runs counted as holding their resources.
    fn new<'r>(config: &'a Config, holders: impl IntoIterator<Item = &'r RunRecord>) -> Self {
        let mut resources = Self {
            limits: &config.settings.resource_limits,
            held: HashMap::new(),
        };
        for run in holders {
            if let Some(task) = config.tasks.get(&run.task_id) {
                resources.hold(task);
            }
        }
        resources
    }

    /// Count one more run of `task` as holding its resources.
    fn hold(&mut self, task: &'a Task) {
        for name in &task.resources {
            *self.held.entry(name.as_str()).or_default() += 1;
        }
    }

    /// The first of `task`'s resources without room for another run, with
    /// its limit.
    fn full(&self, task: &'a Task) -> Option<(&'a str, usize)> {
        task.resources.iter().find_map(|name| {
            let limit = *self.limits.get(name)?;
            let held = self.held.get(name.as_str()).copied().unwrap_or(0);
            (held >= limit).then_some((name.as_str(), limit))
        })
    }
}

fn new_record(task: &Task, paths: &Paths, scheduled_at: DateTime<Utc>, manual: bool) -> RunRecord {
    let id = ulid::Ulid::generate().to_string().to_lowercase();
    let now = Utc::now();
    RunRecord {
        // The work branch and worktree are allocated when the run starts.
        branch: String::new(),
        worktree: None,
        cleanup: None,
        result_path: paths.run_dir(&id).join("result.json"),
        id,
        task_id: task.id.clone(),
        scheduled_at,
        created_at: now,
        updated_at: now,
        started_at: None,
        first_started_at: None,
        finished_at: None,
        status: RunStatus::Queued,
        repo: task.repo.clone(),
        timeout_secs: task.timeout_secs,
        target: None,
        native_session: None,
        deadline: None,
        summary: None,
        artifacts: Vec::new(),
        released: false,
        prompt_submitted: false,
        saw_activity: false,
        tab_closed: false,
        segment: 0,
        report_stamp: None,
        awaiting_stop: false,
        interrupt_sent: false,
        manual,
        rescheduled: false,
        approval: None,
        preflight_key: None,
    }
}

fn begin_segment(run: &mut RunRecord, now: DateTime<Utc>) -> Result<()> {
    let seconds = i64::try_from(run.timeout_secs).wrap_err("timeout exceeds supported duration")?;
    let duration = TimeDelta::try_seconds(seconds)
        .ok_or_else(|| eyre!("timeout exceeds supported duration"))?;
    let deadline = now
        .checked_add_signed(duration)
        .ok_or_else(|| eyre!("timeout deadline is outside supported dates"))?;
    run.status = RunStatus::Starting;
    run.started_at = Some(now);
    run.first_started_at.get_or_insert(now);
    run.finished_at = None;
    run.deadline = Some(deadline);
    run.awaiting_stop = false;
    run.interrupt_sent = false;
    run.prompt_submitted = false;
    run.saw_activity = false;
    Ok(())
}

async fn reserve_branch(
    sender: &mpsc::Sender<WorkerEvent>,
    id: &str,
    branch: &str,
) -> Result<bool> {
    let (ack, response) = oneshot::channel();
    sender
        .send(WorkerEvent::Branch {
            run_id: id.into(),
            branch: branch.into(),
            ack,
        })
        .await?;
    response.await?.map_err(|error| eyre!(error))
}

async fn persist_worktree(
    sender: &mpsc::Sender<WorkerEvent>,
    id: &str,
    path: PathBuf,
) -> Result<()> {
    let (ack, response) = oneshot::channel();
    sender
        .send(WorkerEvent::Worktree {
            run_id: id.into(),
            path,
            ack,
        })
        .await?;
    response.await?.map_err(|error| eyre!(error))
}

async fn persist_target(
    sender: &mpsc::Sender<WorkerEvent>,
    id: &str,
    target: TernTarget,
) -> Result<()> {
    let (ack, response) = oneshot::channel();
    sender
        .send(WorkerEvent::Target {
            run_id: id.into(),
            target,
            ack,
        })
        .await?;
    response.await?.map_err(|error| eyre!(error))
}

async fn persist_ready(
    sender: &mpsc::Sender<WorkerEvent>,
    id: &str,
    observation: AgentObservation,
) -> Result<()> {
    let (ack, response) = oneshot::channel();
    sender
        .send(WorkerEvent::Ready {
            run_id: id.into(),
            observation,
            ack,
        })
        .await?;
    response.await?.map_err(|error| eyre!(error))
}

/// With both a key and sources, both must agree. A missing Git object
/// invalidates the shortcut, not the run. Checks that could not tell are
/// recorded as such and compared with nothing.
async fn compare_inputs(
    sender: &mpsc::Sender<WorkerEvent>,
    id: &str,
    task: &Task,
    checks: &preflight::Checks<'_>,
    revision: Option<&str>,
    tools: &Tools,
    log: &Path,
) -> Result<Option<preflight::Stop>> {
    let (key, fingerprint) = match checks.seen(revision.is_some())? {
        preflight::Seen::Nothing => return Ok(None),
        preflight::Seen::Inconclusive(reason) => {
            let (ack, response) = oneshot::channel();
            sender
                .send(WorkerEvent::Inconclusive {
                    run_id: id.into(),
                    reason,
                    ack,
                })
                .await?;
            response.await?.map_err(|error| eyre!(error))?;
            return Ok(None);
        }
        preflight::Seen::Inputs { key, fingerprint } => (key, fingerprint),
    };
    let (ack, response) = oneshot::channel();
    sender
        .send(WorkerEvent::Inputs {
            run_id: id.into(),
            key,
            fingerprint,
            base_sha: revision.map(str::to_owned),
            ack,
        })
        .await?;
    let Some(previous) = response.await?.map_err(|error| eyre!(error))? else {
        return Ok(None);
    };
    if let Some(revision) = revision {
        let Some(base) = &previous.base_sha else {
            return Ok(None);
        };
        if base != revision {
            match worktree::sources_unchanged(tools, &task.repo, base, revision, &task.sources, log)
                .await
            {
                Ok(true) => {}
                Ok(false) => return Ok(None),
                Err(error) => {
                    tracing::warn!(run = id, %error, "unable to compare sources; running task");
                    return Ok(None);
                }
            }
        }
        return Ok(Some(preflight::Stop::SourcesUnchanged(format!(
            "sources unchanged since run {}",
            previous.id
        ))));
    }
    Ok(Some(preflight::Stop::Unchanged(unchanged_summary(
        previous,
    ))))
}

/// Keep the original conclusion through consecutive skips, without
/// interpreting text supplied by the agent as a marker.
fn unchanged_summary(previous: Baseline) -> String {
    let summary = previous.summary.unwrap_or_else(|| "no summary".into());
    if previous.reused {
        summary
    } else {
        format!(
            "preflight state unchanged since run {}: {summary}",
            previous.id
        )
    }
}

async fn persist_fence(sender: &mpsc::Sender<WorkerEvent>, id: &str) -> Result<()> {
    let (ack, response) = oneshot::channel();
    sender
        .send(WorkerEvent::Fence {
            run_id: id.into(),
            ack,
        })
        .await?;
    response.await?.map_err(|error| eyre!(error))
}

async fn report_worker(sender: &mpsc::Sender<WorkerEvent>, id: String, outcome: Result<()>) {
    let event = match outcome {
        Ok(()) => WorkerEvent::Finished { run_id: id },
        Err(error) => WorkerEvent::Failed {
            run_id: id,
            scope: error
                .downcast_ref::<Scope>()
                .copied()
                .unwrap_or(Scope::Global),
            error: format!("{error:#}"),
        },
    };
    let _ = sender.send(event).await;
}

fn file_stamp(path: &Path) -> Result<Option<String>> {
    match std::fs::metadata(path) {
        Ok(metadata) => Ok(Some(format!(
            "{}:{}:{}:{}:{}",
            metadata.dev(),
            metadata.ino(),
            metadata.mtime(),
            metadata.mtime_nsec(),
            metadata.len()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).wrap_err_with(|| format!("inspect {}", path.display())),
    }
}

/// omp config overlay for one run: never auto-resume, never wait on `ask`,
/// run the advisor on the standard service tier (a faster tier spends the
/// advisor's usage limit several times faster), when the task sets one, the
/// advisor role's model, and the extension that reports the conversation to
/// reveil. Strings are written as JSON strings, which YAML reads as the same
/// scalars.
fn overlay_text(advisor_model: Option<&str>, extension: &Path) -> String {
    let mut text = String::from("autoResume: false\nask:\n  timeout: 0\ntier:\n  advisor: none\n");
    if let Some(model) = advisor_model {
        text.push_str("modelRoles:\n  advisor: ");
        text.push_str(&serde_json::Value::from(model).to_string());
        text.push('\n');
    }
    text.push_str("extensions:\n  - ");
    text.push_str(&serde_json::Value::from(extension.to_string_lossy()).to_string());
    text.push('\n');
    text
}

#[cfg(test)]
mod tests;
