use crate::{
    config::{self, Config},
    ipc::{Envelope, MAX_REPLY_BYTES, MAX_REQUEST_BYTES},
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
    sync::{OwnedMutexGuard, mpsc, oneshot},
    task::{JoinHandle, JoinSet},
};

mod budget;
mod capacity;
mod cleanup;
mod continuity;
mod freshness;
mod leasing;
mod lending;
mod load;
mod merged_pr;
mod outbox;
mod poll;
mod queries;
mod queue;
mod report;
mod schedule_review;
mod suspension;
use report::{Report, read_result};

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
/// Maximum age of a base revision fetched during preflight screening before
/// launch re-fetches and re-evaluates candidates/sources against the fresh SHA.
const SCREENED_REVISION_FRESHNESS: TimeDelta = TimeDelta::seconds(60);
type Reply = oneshot::Sender<Result<Value, CommandError>>;

fn stopping() -> CommandError {
    CommandError::new(ErrorCode::DaemonUnavailable, STOPPING)
}

struct Incoming {
    command: Command,
    include_freshness_inputs: bool,
    reply: Reply,
}

/// Which pre-worktree checks run in the dedicated screening pool before an
/// execution slot is reserved.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct ScreenPlan {
    probe: bool,
    preflight: bool,
    sources: bool,
    /// True when no later check stage remains (`resources`-gated `preflight`
    /// or `worktree_preflight`), so read-only comparison can settle empty or
    /// unchanged runs during screening.
    compare: bool,
}

impl ScreenPlan {
    fn for_task(task: &Task, max_preflight_concurrent: usize) -> Self {
        if max_preflight_concurrent == 0 {
            return Self::default();
        }
        let probe = !task.probe.is_empty();
        let preflight = task.resources.is_empty() && !task.preflight.is_empty();
        let pending_preflight = !task.resources.is_empty() && !task.preflight.is_empty();
        let sources =
            !pending_preflight && task.worktree_preflight.is_empty() && !task.sources.is_empty();
        let compare = !pending_preflight && task.worktree_preflight.is_empty();
        Self {
            probe,
            preflight,
            sources,
            compare,
        }
    }

    fn needed(self) -> bool {
        self.probe || self.preflight || self.sources
    }
}

/// Base revision fetched during screening, reused at launch while fresh.
struct FetchedRevision {
    sha: String,
    at: DateTime<Utc>,
}

/// Lightweight continuation kept after a short-lived screening worker exits.
struct Screened {
    guard: ManualGuard,
    check_expires: Option<DateTime<Utc>>,
    elapsed: TimeDelta,
    ran_probe: bool,
    ran_preflight: bool,
    checks: preflight::CheckState,
    fetched: Option<FetchedRevision>,
    follow_up: Option<FollowUp>,
}

/// Pre-launch screening runs outside execution slots while the run stays
/// `Queued`. Workers exit as soon as screening completes; only the lightweight
/// continuation state remains in memory until an execution slot is free.
enum Screening {
    Running {
        started_at: DateTime<Utc>,
        deadline: DateTime<Utc>,
        check_expires: Option<DateTime<Utc>>,
    },
    Passed(Box<Screened>),
}

impl Screening {
    fn check_expires(&self) -> Option<DateTime<Utc>> {
        match self {
            Self::Running { check_expires, .. } => *check_expires,
            Self::Passed(screened) => screened.check_expires,
        }
    }

    fn is_running(&self) -> bool {
        matches!(self, Self::Running { .. })
    }
}

enum ScreenLookup {
    Baseline {
        key: Option<String>,
        fingerprint: String,
        sources: bool,
    },
    Candidates {
        scope: String,
        items: Vec<preflight::candidates::Candidate>,
    },
}

enum ScreenLookupResult {
    Baseline(Option<Baseline>),
    HasPendingCandidates(bool),
}

/// Audit data persisted only when screening settles a run as `no_changes`.
enum ScreenStopAudit {
    Inputs {
        key: Option<String>,
        fingerprint: String,
        base_sha: Option<String>,
    },
    Candidates {
        scope: String,
        reused: usize,
    },
}

enum ScreenFor {
    Queued(Option<FollowUp>),
    Detect { interactive: bool },
}

enum ScreenOutcome {
    Passed(Box<Screened>),
    Stopped(preflight::Stop, Option<ScreenStopAudit>),
    Inconclusive(String),
}

enum WorkerEvent {
    PollFinished {
        run_id: String,
        outcome: Result<ScreenOutcome, String>,
    },
    Candidates {
        run_id: String,
        scope: String,
        items: Vec<preflight::candidates::Candidate>,
        ack: oneshot::Sender<Result<Vec<preflight::candidates::Candidate>, String>>,
    },
    ScreenPreview {
        run_id: String,
        lookup: ScreenLookup,
        ack: oneshot::Sender<Result<ScreenLookupResult, String>>,
    },
    Screened {
        run_id: String,
        result: Box<Screened>,
    },
    ScreenStopped {
        run_id: String,
        stop: preflight::Stop,
        started_at: DateTime<Utc>,
        audit: Option<ScreenStopAudit>,
    },
    ScreenTimedOut {
        run_id: String,
        started_at: DateTime<Utc>,
        summary: String,
    },
    ScreenFailed {
        run_id: String,
        started_at: DateTime<Utc>,
        scope: Scope,
        error: String,
    },
    Branch {
        run_id: String,
        branch: String,
        ack: oneshot::Sender<Result<bool, String>>,
    },
    Worktree {
        run_id: String,
        path: PathBuf,
        base_sha: String,
        ack: oneshot::Sender<Result<(), String>>,
    },
    Target {
        run_id: String,
        target: TernTarget,
        settings: Option<ModelSettings>,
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
    /// Whether a run whose worker is silent has published work.
    LentBranch {
        run_id: String,
        published: Result<bool, String>,
    },
    /// An exchange with the origin ended.
    Synced {
        sent_at: DateTime<Utc>,
        result: Result<Box<crate::model::delegation::Reply>, String>,
    },
    /// Sending a conversation to the origin ended.
    Uploaded {
        run_id: String,
        segment: u32,
        result: Result<(), String>,
    },
}

/// Who read a run's report.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reporter {
    Here,
    /// The run's worker, which already alerted the person beside it.
    Worker,
    /// A result overtaken by a later turn belongs in history, not live state.
    PreviousSegment,
}

struct SocketGuard {
    listener: UnixListener,
    path: PathBuf,
    inode: u64,
    device: u64,
}

impl SocketGuard {
    fn bind(path: &Path) -> Result<Self> {
        let listener = UnixListener::bind(path)?;
        let metadata = std::fs::symlink_metadata(path)?;
        let socket = Self {
            listener,
            path: path.to_owned(),
            inode: metadata.ino(),
            device: metadata.dev(),
        };
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        Ok(socket)
    }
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
    let listener = SocketGuard::bind(&paths.socket)?;
    let (requests_tx, mut requests_rx) = mpsc::channel::<Incoming>(64);
    let (stop_tx, stop_rx) = oneshot::channel();
    let (query_tx, query_rx) = mpsc::channel(64);
    let server = tokio::spawn(serve(listener, requests_tx, query_tx, stop_rx));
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
        screen_workers: HashMap::new(),
        screenings: HashMap::new(),
        polls: poll::Polls::default(),
        screened_revision_freshness: SCREENED_REVISION_FRESHNESS,
        worker_tx,
        observation_failed: false,
        queue_waiting: 0,
        task_config_errors,
        suspensions: Vec::new(),
        query_rx,
        observing_since: None,
        last_observed_at: None,
        last_tick: Utc::now(),
        usage: None,
        usage_error: None,
        usage_fetching: false,
        usage_attempted: None,
        usage_tx,
        pulled: HashSet::new(),
        lending: lending::Lending::default(),
        leasing: leasing::Leasing::default(),
        load: load::Meter::default(),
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
                Some(query) = engine.query_rx.recv() => engine.reply_query(query),
                Some(done) = samples.join_next(), if !samples.is_empty() => {
                    let (reply, result): (Reply, Result<Value>) = done?;
                    let result = result.and_then(|value| {
                        engine.store.record_notification_test(&value, Utc::now())?;
                        Ok(value)
                    });
                    let _ = reply.send(result.map_err(|error| CommandError::from_report(error, ErrorCode::DaemonRejected)));
                }
                Some(incoming) = requests_rx.recv() => {
                    if let Command::Check { task_id } = incoming.command {
                        engine.check_now(&task_id, incoming.reply);
                        continue;
                    }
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
                Some(event) = worker_rx.recv() => {
                    let wake = matches!(
                        event,
                        WorkerEvent::Screened { .. }
                            | WorkerEvent::PollFinished { .. }
                            | WorkerEvent::ScreenStopped { .. }
                            | WorkerEvent::ScreenTimedOut { .. }
                            | WorkerEvent::ScreenFailed { .. }
                            | WorkerEvent::Preflight { .. }
                            | WorkerEvent::Failed { .. }
                            | WorkerEvent::LentBranch { .. }
                    );
                    engine.worker_event(event).await?;
                    if wake {
                        engine.dispatch().await?;
                    }
                }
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
                    engine.check_silent_workers(Utc::now())?;
                    engine.measure_load();
                    engine.link_tick(Utc::now()).await?;
                    engine.refresh_usage();
                    engine.refresh_budgets(Utc::now()).await?;
                    engine.pull_forward(Utc::now())?;
                    engine.dispatch().await?;
                    engine.start_due_polls(Utc::now())?;
                }
            }
        }
        engine.cancel_queue("daemon stopped before dispatch")?;
        Ok::<(), eyre::Report>(())
    }.await;
    for worker in engine.workers.values() {
        worker.abort();
    }
    for (_, worker) in engine.screen_workers.drain() {
        worker.abort();
        let _ = worker.await;
    }
    engine.stop_polls();
    refuse_pending(&mut engine.query_rx).await;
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
    socket: SocketGuard,
    requests: mpsc::Sender<Incoming>,
    queries: mpsc::Sender<Incoming>,
    mut stop: oneshot::Receiver<()>,
) -> Result<()> {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            _ = &mut stop => break,
            accepted = socket.listener.accept() => {
                let (stream, _) = accepted?;
                let sender = requests.clone();
                let queries = queries.clone();
                connections.spawn(async move {
                    if let Err(error) = serve_connection(stream, sender, queries).await {
                        tracing::debug!(%error, "RPC connection closed");
                    }
                });
            }
            Some(_) = connections.join_next() => {}
        }
    }
    // Remove the address before draining connections. A descriptor still
    // open during another process's fork/exec must not admit new clients.
    drop(socket);
    drop(requests);
    drop(queries);
    while connections.join_next().await.is_some() {}
    Ok(())
}

async fn refuse_pending(requests: &mut mpsc::Receiver<Incoming>) {
    requests.close();
    while let Some(incoming) = requests.recv().await {
        let _ = incoming.reply.send(Err(stopping()));
    }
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
    refuse_pending(&mut requests).await;
    if tokio::time::timeout(STOP_GRACE, &mut server).await.is_err() {
        server.abort();
        let _ = server.await;
    }
}

async fn serve_connection(
    stream: UnixStream,
    sender: mpsc::Sender<Incoming>,
    queries: mpsc::Sender<Incoming>,
) -> Result<()> {
    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::new(read).take(MAX_REQUEST_BYTES + 1);
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut line)).await??;
    if line.len() as u64 > MAX_REQUEST_BYTES || !line.ends_with('\n') {
        bail!("invalid or oversized RPC frame");
    }
    let Envelope {
        request,
        include_freshness_inputs,
    } = serde_json::from_str(&line)?;
    if request.id.len() > 128 {
        bail!("RPC id is too long");
    }
    let (reply, response) = oneshot::channel();
    let queue = if request.command.is_query() {
        queries
    } else {
        sender
    };
    let include_freshness_inputs =
        include_freshness_inputs && matches!(request.command, Command::Status);
    let incoming = Incoming {
        command: request.command,
        include_freshness_inputs,
        reply,
    };
    let outcome = if queue.send(incoming).await.is_ok() {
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
    let bytes = reply_bytes(response, include_freshness_inputs, MAX_REPLY_BYTES)?;
    write.write_all(&bytes).await?;
    write.shutdown().await?;
    Ok(())
}

fn reply_bytes(
    mut response: RpcResponse,
    include_freshness_inputs: bool,
    limit: u64,
) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(&response)?;
    // An optional optimization must not push an otherwise valid status over the limit.
    if include_freshness_inputs
        && bytes.len() as u64 >= limit
        && let Some(Value::Object(status)) = &mut response.result
        && status.remove("freshness_inputs").is_some()
    {
        bytes.clear();
        serde_json::to_writer(&mut bytes, &response)?;
    }
    bytes.push(b'\n');
    Ok(bytes)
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
    screen_workers: HashMap<String, JoinHandle<()>>,
    screenings: HashMap<String, Screening>,
    polls: poll::Polls,
    screened_revision_freshness: TimeDelta,
    worker_tx: mpsc::Sender<WorkerEvent>,
    /// A tracked session could not be observed, so even probing to start
    /// more work must wait for the next observation pass.
    observation_failed: bool,
    /// How many launches await Tern. Only the start of a wait raises an alert.
    queue_waiting: usize,
    task_config_errors: BTreeMap<String, String>,
    suspensions: Vec<Suspension>,
    query_rx: mpsc::Receiver<Incoming>,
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
    lending: lending::Lending,
    leasing: leasing::Leasing,
    load: load::Meter,
}

impl Engine {
    async fn during_tern<F: Future>(&mut self, future: F) -> Result<F::Output> {
        self.observing_since = Some(Utc::now());
        let result = self.while_waiting(future).await;
        self.observing_since = None;
        result
    }

    /// A slow dependency blocks launch, not the durable schedule. Don't
    /// dispatch or handle competing mutations here. A missed timer on wake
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
                Some(query) = self.query_rx.recv() => self.reply_query(query),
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
        self.observe_poll_task(run)?;
        if run.status != RunStatus::Queued {
            self.screenings.remove(&run.id);
            if let Some(worker) = self.screen_workers.remove(&run.id) {
                worker.abort();
            }
        }
        if !run.status.holds_slot() {
            if run.prompt_submitted || run.segment > 0 {
                self.budgets.invalidate(&run.task_id);
            }
            // A run that gave up its slot cannot keep shared resources.
            self.store.release_inactive_locks()?;
        }
        if run.status == RunStatus::Success {
            self.store.settle_claims(&run.id)?;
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
        self.cancel_queued_loop(&value.task_id, Utc::now())?;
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
                self.polls.states = self.store.poll_states()?;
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
        if !self.overrides.contains_key(task_id) {
            return Ok(());
        }
        let now = Utc::now();
        let regular = self
            .config
            .tasks
            .get(task_id)
            .map(|task| schedule::next_after(task, now))
            .transpose()?;
        self.discard_override_at(task_id, why, now, regular)?;
        Ok(())
    }

    /// Use the already resolved next occurrence; the outer `None` means the
    /// task was removed rather than its rule exhausted.
    fn discard_override_at(
        &mut self,
        task_id: &str,
        why: &str,
        now: DateTime<Utc>,
        regular: Option<Option<DateTime<Utc>>>,
    ) -> Result<bool> {
        self.atomically(|engine| {
            let Some(old) = engine.take_override(task_id)? else {
                return Ok(false);
            };
            tracing::info!(task = %task_id, due = %old.due_at, %why, "next-run override discarded");
            if let Some(run_id) = &old.source_run {
                engine.store.note(
                    run_id,
                    now,
                    &format!("next-run override discarded: {why}"),
                    json!({"override": old}),
                )?;
            }
            match regular {
                Some(next) => {
                    engine.store.set_cursor(task_id, now)?;
                    engine.next_due.insert(task_id.to_owned(), next);
                }
                None => {
                    engine.next_due.remove(task_id);
                }
            }
            Ok(true)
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
            if !task.has_schedule() {
                return Err("a polling-only task has no schedule to change".into());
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
            if self.observation_failed {
                return Err(unavailable().into());
            }
            self.record(id)?
        };
        if action == RunAction::Resume && self.origin_blocks_resume(id) {
            return Err(CommandError::new(
                ErrorCode::DaemonRejected,
                format!("cannot resume run {id} without confirmation from the origin"),
            )
            .into());
        }
        if action == RunAction::Resume && self.executed_elsewhere(&run) {
            return Err(CommandError::new(
                ErrorCode::DaemonRejected,
                format!(
                    "worker {} executed run {id}; resume it there",
                    run.worker_id.as_deref().unwrap_or_default()
                ),
            )
            .into());
        }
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
            Ok((mut next, errors)) => {
                leasing::add_leased(&mut next, &self.leasing.leases);
                let previous_errors = std::mem::replace(&mut self.task_config_errors, errors);
                let now = Utc::now();
                self.budgets = budget::Tracker::new(&next);
                let previous_config = std::mem::replace(&mut self.config, Arc::new(next));
                let was_invalid = self.config_error.take().is_some();
                self.validate_overrides()?;
                self.reconcile_polls(now)?;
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
                for (id, previous) in &previous_config.tasks {
                    if previous.loop_limit.allows_more(1)
                        && config.tasks.get(id).is_none_or(|task| {
                            !task.enabled
                                || previous.loop_limit != task.loop_limit
                                || previous.loop_interval_secs != task.loop_interval_secs
                                || previous.loop_windows != task.loop_windows
                                || previous.poll_windows != task.poll_windows
                                || previous.poll_interval_secs != task.poll_interval_secs
                                || previous.rrule != task.rrule
                                || previous.dtstart != task.dtstart
                                || previous.timezone != task.timezone
                        })
                    {
                        self.cancel_queued_loop(id, now)?;
                    }
                }
                self.next_due.retain(|id, _| config.tasks.contains_key(id));
                self.recheck_automatic_queue(now)?;
                self.recheck_manual_queue(now)?;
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
        self.recover_loans()?;
        self.recover_leases()?;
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
        self.reconcile_polls(Utc::now())?;
        self.store
            .reconcile_context(&self.config.tasks, &self.task_config_errors)?;
        self.restore_pulled(Utc::now())?;
        self.store.release_inactive_locks()?;
        self.cancel_queue("pending queue discarded after scheduler restart")?;
        for mut run in self.store.tracked()? {
            if self
                .leasing
                .leases
                .get(&run.id)
                .is_some_and(|lease| lease.paused || lease.settled)
            {
                self.enforce_worker_stop(run).await?;
                continue;
            }
            if run.target.is_none()
                && matches!(run.status, RunStatus::Starting | RunStatus::Working)
                && !self.is_lent(&run)
            {
                // A target is saved before its tab exists, so a run without
                // one never had a tab.
                if self.launch_orphaned(&run) && run.segment == 0 {
                    self.launch_again(&mut run, "launch cut short before any tab existed")?;
                    continue;
                }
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
        self.recheck_automatic_queue(now)?;
        self.expire_queue(now)?;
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
            // Delayed repeats are durable reservations. On recovery the
            // schedule gap and eligibility checks below can still retire them.
            if stop.is_none()
                && run.status == RunStatus::Queued
                && run.is_loop_continuation()
                && run.loop_state.as_ref().is_some_and(|s| s.policy.is_some())
                && self.config.tasks.get(&run.task_id).is_some_and(|task| {
                    task.enabled
                        && self.task_stop(task).is_none()
                        && self.retired_queued_origin(&run, task).is_none()
                })
            {
                continue;
            }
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
            self.cancel_queued_loop(&task.id, through)?;
            let mut record = new_record(task, &self.paths, first, false);
            record.status = RunStatus::Missed;
            record.released = true;
            record.finished_at = Some(through);
            record.summary = Some(format!(
                "{reason}; all occurrences from {first} through {through} were skipped, without catch-up"
            ));
            let last_due = freshness::last_missed(task, first, through)?;
            self.persist_event(
                &mut record,
                "missed recurrence interval",
                RunEvent::MissedInterval { last_due },
            )?;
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
                self.cancel_queued_loop(&task.id, through)?;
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
        self.expire_queue(now)?;
        if self.config_error.is_none() {
            let config = Arc::clone(&self.config);
            for task in config.tasks.values().filter(|task| task.enabled) {
                let Some(due) = self.next_due.get(&task.id).copied().flatten() else {
                    continue;
                };
                if due > now {
                    continue;
                }
                // The occurrence, override and cursor commit together.
                self.atomically(|engine| engine.tick_task(task, due, gap, now))?;
            }
        }
        self.refresh_checks(now)?;
        self.refresh_freshness(now)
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
        if task.loop_limit.allows_more(1) {
            self.cancel_queued_loop(&task.id, now)?;
        }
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
                let source = if rescheduled {
                    queue::Source::Rescheduled
                } else {
                    queue::Source::Scheduled
                };
                let run = self.queue(task, due, source)?;
                if let Some(deadline) = queue::deadline(task, due).filter(|at| *at <= now) {
                    self.expire_run(run, deadline, now)?;
                }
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
        // A replacement must never move the original target. Only submitted
        // pulls from before target tracking use the historical RRULE check.
        let covers = match self.store.pull_target(&early.id)? {
            Some(target) => target == due,
            None => schedule::next_after(task, early.created_at)? == Some(due),
        };
        Ok(covers.then_some(early))
    }

    fn check_unlocked(&self, task: &str, except: Option<&str>) -> Result<()> {
        if let Some(blocker) = self.store.blocking(task, except)? {
            return Err(CommandError::locked(&blocker).into());
        }
        Ok(())
    }

    fn slots(&self) -> Result<usize> {
        Ok(self
            .store
            .tracked()?
            .iter()
            .filter(|run| self.occupies_slot(run))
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
                "skipped due to low remaining quota ({}); manual override for {due} kept",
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
                "deferred due to low remaining quota ({}); the task runs next at {due_at}",
                block.why
            ));
            engine.persist_event(
                &mut run,
                "occurrence deferred due to low remaining quota",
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
        tracing::info!(task = %task.id, due = %due_at, why = %block.why, "run deferred due to low remaining quota");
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
        if self.config_error.is_some() || self.backend_uncertain() || self.global_stop().is_some() {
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
                self.occupies_slot(run)
                    || (run.status == RunStatus::Queued
                        && !run.released
                        && run.loop_wait_until(now).is_none())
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
        let mut resources = self.resource_use(&config, busy());
        for (_, task, surplus, mark) in picks {
            if available == 0 {
                break;
            }
            let screened_first =
                ScreenPlan::for_task(task, config.settings.max_preflight_concurrent).needed();
            if self.store.blocking(&task.id, None)?.is_some()
                || (!screened_first && resources.full(task).is_some())
            {
                continue;
            }
            // The candidate's next due time can be an override. Only the
            // first regular occurrence can ever be covered by this pull.
            let Some(target) = schedule::next_after(task, now)? else {
                continue;
            };
            self.queue_unlocked(
                task,
                now,
                queue::Source::PulledForward { surplus, target },
                None,
            )?;
            self.pulled.insert(mark);
            available -= 1;
            if !screened_first {
                resources.hold(task);
            }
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

    /// An empty observation pass says nothing about a failed launch probe.
    /// Keep that failure visible between attempts, but allow the next probe.
    fn backend_uncertain(&self) -> bool {
        self.observation_failed || self.queue_waiting != 0
    }

    /// Say once that the queue waits because Tern does not answer.
    fn announce_wait(&mut self, queued: usize) -> Result<()> {
        if queued != 0 && self.queue_waiting == 0 {
            self.store.enqueue_notice(&Notice::TernWait)?;
            tracing::warn!(queued, "Tern unreachable; the queue waits");
        }
        self.queue_waiting = queued;
        Ok(())
    }

    fn running_screenings(&self) -> usize {
        self.screenings
            .values()
            .filter(|screening| screening.is_running())
            .count()
    }

    fn is_screening_running(&self, run: &RunRecord) -> bool {
        self.screenings
            .get(&run.id)
            .is_some_and(Screening::is_running)
    }

    fn is_queued_follow_up(&self, run: &RunRecord) -> bool {
        self.screenings
            .get(&run.id)
            .and_then(Screening::check_expires)
            .is_some()
    }

    fn screening_status(&self, run: &RunRecord) -> Option<&'static str> {
        match self.screenings.get(&run.id)? {
            Screening::Running { .. } => Some("running"),
            Screening::Passed(_) => Some("passed"),
        }
    }

    fn needs_screening(&self, run: &RunRecord, task: &Task) -> bool {
        run.status == RunStatus::Queued
            && ScreenPlan::for_task(task, self.config.settings.max_preflight_concurrent).needed()
            && !self.screenings.contains_key(&run.id)
    }

    fn take_screened(&mut self, run_id: &str) -> Option<Box<Screened>> {
        match self.screenings.remove(run_id) {
            Some(Screening::Passed(screened)) => Some(screened),
            Some(other) => {
                self.screenings.insert(run_id.to_owned(), other);
                None
            }
            None => None,
        }
    }

    fn claims_resources(&self, run: &RunRecord) -> bool {
        !self.is_screening_running(run)
            && !self
                .config
                .tasks
                .get(&run.task_id)
                .is_some_and(|task| self.needs_screening(run, task))
    }

    fn resource_use<'a, 'r>(
        &self,
        config: &'a Config,
        holders: impl IntoIterator<Item = &'r RunRecord>,
    ) -> ResourceUse<'a> {
        ResourceUse::new(
            config,
            holders.into_iter().filter(|run| self.claims_resources(run)),
        )
    }

    fn has_screening_work(&self, batch: &queue::Batch) -> bool {
        let max_preflight = self.config.settings.max_preflight_concurrent;
        if max_preflight == 0 || self.running_screenings() >= max_preflight {
            return false;
        }
        batch.queue.iter().any(|run| {
            self.config
                .tasks
                .get(&run.task_id)
                .is_some_and(|task| self.needs_screening(run, task))
        }) || batch.checks.iter().any(|check| {
            self.config
                .tasks
                .get(&check.task_id)
                .is_some_and(|task| ScreenPlan::for_task(task, max_preflight).needed())
        })
    }

    async fn dispatch(&mut self) -> Result<()> {
        if self.config_error.is_some() || self.global_stop().is_some() {
            return Ok(());
        }
        let mut batch = self.dispatch_batch(Utc::now())?;
        if batch.waiting() == 0 {
            self.queue_waiting = 0;
            return Ok(());
        }
        // A tracked run could not be observed: nothing new starts.
        if self.observation_failed {
            self.announce_wait(batch.waiting())?;
            return Ok(());
        }
        let has_exec_room = batch.holders.len() < self.config.settings.max_concurrent;
        let has_preflight_work = self.has_screening_work(&batch);
        if !has_exec_room && !has_preflight_work {
            return Ok(());
        }
        // Starting prepares a worktree first. Without the place to run in,
        // that start fails, and a few such failures suspend every schedule:
        // the queue waits instead until Tern answers.
        let config = Arc::clone(&self.config);
        let before = self.last_tick;
        let tern = self.tern()?;
        let probe = self.during_tern(tern.reachable()).await?;
        // A file edit need not wait for the next heartbeat. Never launch a
        // different configuration against a probe of the previous session.
        self.reload(false)?;
        if !Arc::ptr_eq(&self.config, &config) || self.config_error.is_some() {
            return Ok(());
        }
        if self.last_tick != before {
            // A heartbeat can expire requests and consume new occurrences.
            batch = self.dispatch_batch(Utc::now())?;
        }
        if let Err(error) = probe {
            tracing::debug!(%error, "Tern probe failed");
            let newly_blocked = self.queue_waiting == 0 && !batch.checks.is_empty();
            self.announce_wait(batch.waiting())?;
            if newly_blocked {
                self.refresh_checks(Utc::now())?;
            }
            return Ok(());
        }
        self.last_observed_at = Some(Utc::now());
        self.queue_waiting = 0;
        let mut available = config
            .settings
            .max_concurrent
            .saturating_sub(batch.holders.len());
        let mut preflight_available = config
            .settings
            .max_preflight_concurrent
            .saturating_sub(self.running_screenings());
        let mut resources = self.resource_use(&config, &batch.holders);
        for mut run in batch.queue {
            // A failure in this loop may suspend dispatch and cancel the queue.
            if (available == 0 && preflight_available == 0) || self.global_stop().is_some() {
                break;
            }
            let now = Utc::now();
            let Some((next, admission)) =
                self.queued_admission(&run, &config, &resources, now, available == 0)?
            else {
                continue;
            };
            let task = match admission {
                Admission::Start(task) => task,
                Admission::Expired(deadline) => {
                    self.expire_run(run, deadline, now)?;
                    continue;
                }
                Admission::Changed(summary) => {
                    self.cancel_changed(run, summary, now)?;
                    continue;
                }
                Admission::Budget(budget::Block::Checking) => continue,
                Admission::Budget(budget::Block::Exceeded(reason)) => {
                    self.finish_queued(
                        run,
                        RunStatus::Skipped,
                        now,
                        reason,
                        "queued run skipped at task budget",
                        RunEvent::BudgetExceeded,
                    )?;
                    continue;
                }
                Admission::Suspended(reason) => {
                    self.finish_queued(
                        run,
                        RunStatus::Cancelled,
                        now,
                        reason,
                        "queued task suspended before dispatch",
                        RunEvent::State,
                    )?;
                    continue;
                }
                Admission::Ineligible => {
                    self.finish_queued(
                        run,
                        RunStatus::Cancelled,
                        now,
                        "task removed or automatic scheduling disabled before dispatch".into(),
                        "queued task no longer eligible",
                        RunEvent::State,
                    )?;
                    continue;
                }
                Admission::Locked(blocker) => {
                    self.finish_queued(
                        run,
                        RunStatus::Skipped,
                        now,
                        format!("another run acquired the task lock while queued: {blocker}"),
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
                    self.finish_queued(
                        run,
                        RunStatus::Skipped,
                        now,
                        format!("extra run dropped: low remaining quota ({})", block.why),
                        "extra run dropped due to low remaining quota",
                        RunEvent::State,
                    )?;
                    continue;
                }
                Admission::Deferred(task, block) => {
                    self.defer(run, task, block)?;
                    continue;
                }
            };
            if matches!(next, queue::Next::Screen) {
                if preflight_available == 0 {
                    continue;
                }
                // Acquire the repository guard without waiting so a busy
                // repository never blocks screening slots for other repos.
                let Some(repo_guard) = worktree::try_repository_guard(&task.repo) else {
                    continue;
                };
                run.repo = task.repo.clone();
                run.timeout_secs = task.timeout_secs;
                run.summary = None;
                let plan = ScreenPlan::for_task(task, config.settings.max_preflight_concurrent);
                self.start_screening(
                    &mut run,
                    task,
                    plan,
                    repo_guard,
                    ScreenFor::Queued(None),
                    now,
                )?;
                preflight_available -= 1;
                continue;
            }
            // Its worker takes the run at the next exchange.
            if matches!(next, queue::Next::Worker(_)) {
                continue;
            }
            run.repo = task.repo.clone();
            run.timeout_secs = task.timeout_secs;
            run.summary = None;
            if !task.workers.is_empty()
                && let Some(loads) = self.describe_loads(now)?
            {
                tracing::info!(run = %run.id, task = %task.id, %loads, "run stays on this machine");
            }
            let screened = self.take_screened(&run.id);
            resources.hold(task);
            self.reserve_slot(&mut run, task, screened.as_ref().map(|s| s.elapsed), now)?;
            available -= 1;
            self.start_reserved(run, screened, None).await?;
        }
        // A follow-up uses spare capacity only after the ordinary queue.
        for check in batch.checks {
            if (available == 0 && preflight_available == 0) || self.global_stop().is_some() {
                break;
            }
            let task = &config.tasks[&check.task_id];
            let plan = ScreenPlan::for_task(task, config.settings.max_preflight_concurrent);
            let now = Utc::now();
            if plan.needed() {
                if preflight_available == 0 || !self.check_can_screen(&check, now)? {
                    continue;
                }
                let Some(repo_guard) = worktree::try_repository_guard(&task.repo) else {
                    continue;
                };
                let mut run = self.queue_check(task, &check)?;
                run.repo = task.repo.clone();
                run.timeout_secs = task.timeout_secs;
                self.start_screening(
                    &mut run,
                    task,
                    plan,
                    repo_guard,
                    ScreenFor::Queued(Some(check)),
                    now,
                )?;
                preflight_available -= 1;
                continue;
            }
            if available == 0 || !self.check_can_start(&check, task, &resources, now)? {
                continue;
            }
            let run = self.start_check(task, &check, now)?;
            available -= 1;
            resources.hold(task);
            self.start_reserved(run, None, Some(check)).await?;
        }
        Ok(())
    }

    fn reserve_slot(
        &mut self,
        run: &mut RunRecord,
        task: &Task,
        screening_elapsed: Option<TimeDelta>,
        now: DateTime<Utc>,
    ) -> Result<()> {
        begin_segment(run, now)?;
        if run.worker_id.is_none() {
            run.worker_id.clone_from(&self.config.settings.worker_id);
        }
        if let Some(elapsed) = screening_elapsed {
            run.deadline = run.deadline.map(|at| at - elapsed);
        }
        self.persist_event(
            run,
            "execution slot reserved before the tab exists",
            RunEvent::Launch {
                fingerprint: &task.execution_fingerprint(),
            },
        )
    }

    async fn start_reserved(
        &mut self,
        mut run: RunRecord,
        screened: Option<Box<Screened>>,
        check: Option<FollowUp>,
    ) -> Result<()> {
        if let Err(error) = self
            .launch(run.clone(), Arc::clone(&self.config), screened, check)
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

    fn screening_deadline(
        &self,
        run: &RunRecord,
        task: &Task,
        check: Option<&FollowUp>,
        now: DateTime<Utc>,
    ) -> Result<DateTime<Utc>> {
        let seconds =
            i64::try_from(task.timeout_secs).wrap_err("timeout exceeds supported duration")?;
        let duration = TimeDelta::try_seconds(seconds)
            .ok_or_else(|| eyre!("timeout exceeds supported duration"))?;
        let mut deadline = now
            .checked_add_signed(duration)
            .ok_or_else(|| eyre!("timeout deadline is outside supported dates"))?;
        if let Some(start_dl) = self.start_deadline(run) {
            deadline = deadline.min(start_dl);
        }
        if let Some(check) = check {
            deadline = deadline.min(check.expires_at);
        }
        Ok(deadline)
    }

    fn start_screening(
        &mut self,
        run: &mut RunRecord,
        task: &Task,
        plan: ScreenPlan,
        repo_guard: OwnedMutexGuard<()>,
        purpose: ScreenFor,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let detecting = matches!(purpose, ScreenFor::Detect { .. });
        let (deadline, check, trigger) = match purpose {
            ScreenFor::Detect { interactive } => {
                // A poll has no queue start deadline. Leave time for the IPC reply.
                let secs = if interactive {
                    task.timeout_secs.min(110)
                } else {
                    task.timeout_secs
                };
                let limit = TimeDelta::try_seconds(secs.try_into()?)
                    .and_then(|delta| now.checked_add_signed(delta))
                    .ok_or_else(|| eyre!("poll deadline is outside supported dates"))?;
                (limit, None, RunTrigger::Poll)
            }
            ScreenFor::Queued(check) => {
                let deadline = self.screening_deadline(run, task, check.as_ref(), now)?;
                let trigger = self.local_trigger(run, check.is_some())?;
                run.worker_id.clone_from(&self.config.settings.worker_id);
                self.persist_event(
                    run,
                    "running preflight screening before reserving an execution slot",
                    RunEvent::ProbeStarted,
                )?;
                (deadline, check, trigger)
            }
        };
        let memory = self.store.task_memory(task)?;
        let directory = self.paths.run_dir(&run.id);
        private_dir(&directory)?;
        let task_id = task.id.clone();
        let check_expires = check.as_ref().map(|check| check.expires_at);
        let id = run.id.clone();
        self.screenings.insert(
            id.clone(),
            Screening::Running {
                started_at: now,
                deadline,
                check_expires,
            },
        );
        let config = Arc::clone(&self.config);
        let tools = self.tools.clone();
        let sender = self.worker_tx.clone();
        let timeout = (deadline - now).to_std().unwrap_or_default();
        self.screen_workers.insert(
            id.clone(),
            tokio::spawn(async move {
                let mut repo_guard = Some(repo_guard);
                let timed = tokio::time::timeout(timeout, async {
                    let task = &config.tasks[&task_id];
                    let log = directory.join("setup.log");
                    let mut checks = preflight::Checks::prepare(
                        task,
                        &id,
                        trigger,
                        check.as_ref(),
                        &directory,
                        memory.as_ref(),
                    )?;
                    if plan.probe
                        && let Some(stop) = checks
                            .run(
                                &task.probe,
                                &task.repo,
                                &directory.join("probe.log"),
                                preflight::COMMAND_TIMEOUT,
                            )
                            .await
                            .wrap_err(Scope::Task)?
                    {
                        return Ok(ScreenOutcome::Stopped(stop, None));
                    }
                    if plan.preflight
                        && let Some(stop) = checks
                            .run(
                                &task.preflight,
                                &task.repo,
                                &directory.join("preflight.log"),
                                preflight::COMMAND_TIMEOUT,
                            )
                            .await
                            .wrap_err("preflight could not run")
                            .wrap_err(Scope::Task)?
                    {
                        return Ok(ScreenOutcome::Stopped(stop, None));
                    }
                    if detecting && checks.inconclusive() {
                        return Ok(ScreenOutcome::Inconclusive(format!(
                            "a check exited with status {}",
                            preflight::INCONCLUSIVE
                        )));
                    }
                    let fetched = if plan.sources {
                        let base = worktree::Base {
                            repo: &task.repo,
                            remote: &task.base_remote,
                            branch: &task.base_branch,
                        };
                        let sha = worktree::fetch_revision_with_guard(
                            &tools,
                            &base,
                            &log,
                            repo_guard.take(),
                        )
                        .await
                        .wrap_err(Scope::Repo)?;
                        Some(FetchedRevision {
                            sha,
                            at: Utc::now(),
                        })
                    } else {
                        drop(repo_guard.take());
                        None
                    };
                    if plan.compare || detecting {
                        let seen = checks.seen(fetched.is_some())?;
                        if detecting {
                            match &seen {
                                preflight::Seen::Inconclusive(reason) => {
                                    return Ok(ScreenOutcome::Inconclusive(reason.clone()));
                                }
                                preflight::Seen::Candidates { items, .. } if items.is_empty() => {
                                    return Ok(ScreenOutcome::Stopped(
                                        preflight::Stop::NothingToDo(
                                            "No pending candidates".into(),
                                        ),
                                        None,
                                    ));
                                }
                                _ => {}
                            }
                        }
                        if plan.compare
                            && let Some((stop, audit)) = preview_compare(
                                ScreenReader {
                                    sender: &sender,
                                    run_id: &id,
                                },
                                task,
                                detecting,
                                seen,
                                fetched.as_ref().map(|f| f.sha.as_str()),
                                &tools,
                                &log,
                            )
                            .await?
                        {
                            return Ok(ScreenOutcome::Stopped(stop, audit));
                        }
                    }
                    let elapsed = (Utc::now() - now).max(TimeDelta::zero());
                    Ok::<_, eyre::Report>(ScreenOutcome::Passed(Box::new(Screened {
                        guard: task.manual_guard(&config.settings),
                        check_expires,
                        elapsed,
                        ran_probe: plan.probe,
                        ran_preflight: plan.preflight,
                        checks: checks.into_state(),
                        fetched,
                        follow_up: check,
                    })))
                })
                .await;
                let event = if detecting {
                    let outcome = match timed {
                        Ok(result) => result.map_err(|err| format!("{err:#}")),
                        Err(_) => Err(format!("poll exceeded its deadline of {deadline}")),
                    };
                    WorkerEvent::PollFinished {
                        run_id: id,
                        outcome,
                    }
                } else {
                    match timed {
                        Ok(Ok(ScreenOutcome::Inconclusive(_))) => {
                            unreachable!("only polls stop on an inconclusive check")
                        }
                        Err(_) => WorkerEvent::ScreenTimedOut {
                            run_id: id,
                            started_at: now,
                            summary: format!(
                                "preflight screening exceeded its deadline of {deadline}"
                            ),
                        },
                        Ok(Ok(ScreenOutcome::Passed(result))) => {
                            WorkerEvent::Screened { run_id: id, result }
                        }
                        Ok(Ok(ScreenOutcome::Stopped(stop, audit))) => WorkerEvent::ScreenStopped {
                            run_id: id,
                            stop,
                            started_at: now,
                            audit,
                        },
                        Ok(Err(error)) => WorkerEvent::ScreenFailed {
                            run_id: id,
                            started_at: now,
                            scope: error
                                .downcast_ref::<Scope>()
                                .copied()
                                .unwrap_or(Scope::Global),
                            error: format!("{error:#}"),
                        },
                    }
                };
                let _ = sender.send(event).await;
            }),
        );
        Ok(())
    }

    fn finish_screen_timeout(
        &mut self,
        mut run: RunRecord,
        started_at: DateTime<Utc>,
        now: DateTime<Utc>,
        summary: String,
    ) -> Result<()> {
        run.started_at = Some(started_at);
        run.first_started_at.get_or_insert(started_at);
        run.status = RunStatus::Skipped;
        run.released = true;
        run.awaiting_stop = false;
        run.deadline = None;
        run.finished_at = Some(now);
        run.summary = Some(format!(
            "{summary} (rerun with `reveil run {}` once fixed)",
            run.task_id
        ));
        self.persist_alert(
            &mut run,
            "preflight screening timed out; occurrence skipped",
            RunEvent::PreflightFailed,
        )
    }

    /// What dispatch does with the queued `run` once an execution slot is
    /// free for it, given the resources the runs before it hold. `status`
    /// reports the same decision as the reason a run waits.
    fn admission<'a>(
        &self,
        run: &RunRecord,
        config: &'a Config,
        resources: Option<&ResourceUse<'a>>,
        now: DateTime<Utc>,
    ) -> Result<Admission<'a>> {
        if let Some(deadline) = self.start_deadline(run).filter(|at| *at <= now) {
            return Ok(Admission::Expired(deadline));
        }
        let Some(task) = config.tasks.get(&run.task_id) else {
            if let Some(error) = self.task_config_errors.get(&run.task_id) {
                return Ok(Admission::Suspended(error.clone()));
            }
            return Ok(Admission::Ineligible);
        };
        if let Some(reason) = self.retired_queued_origin(run, task) {
            return Ok(if task.enabled {
                Admission::Suspended(reason.into())
            } else {
                Admission::Ineligible
            });
        }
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
        if let Some(Screening::Passed(screened)) = self.screenings.get(&run.id) {
            if screened.guard != task.manual_guard(&config.settings) {
                return Ok(Admission::Changed(
                    "Task settings changed after preflight screening; queued run cancelled".into(),
                ));
            }
            if screened.check_expires.is_some()
                && (!task.follow_up || self.manual_due(&task.id).is_some())
            {
                return Ok(Admission::Suspended(
                    "follow-up superseded after preflight screening".into(),
                ));
            }
        }
        // Without `resources` the run goes to a worker, whose resources and
        // usage decide whether it takes the run.
        if !self.needs_screening(run, task)
            && !self.is_screening_running(run)
            && let Some((name, limit)) = resources.and_then(|used| used.full(task))
        {
            return Ok(Admission::Full(name, limit));
        }
        if resources.is_some()
            && let Some(decision) = self.usage_admission(run, task, now)?
        {
            return Ok(decision);
        }
        if run.manual
            && let Some(change) = self.manual_change(run, task)?
        {
            return Ok(Admission::Changed(change));
        }
        Ok(Admission::Start(task))
    }

    /// Placement and admission must agree on which runs wait for quota.
    fn usage_admission<'a>(
        &self,
        run: &RunRecord,
        task: &'a Task,
        now: DateTime<Utc>,
    ) -> Result<Option<Admission<'a>>> {
        if !run.manual
            && let Some(block) = self.usage_block(task, now)
        {
            let trigger = self.local_trigger(run, self.is_queued_follow_up(run))?;
            if trigger == RunTrigger::PulledForward
                || (task.usage_defer
                    && matches!(
                        trigger,
                        RunTrigger::FollowUp | RunTrigger::Poll | RunTrigger::Loop
                    ))
            {
                return Ok(Some(Admission::Dropped(block)));
            }
            if task.usage_defer {
                return Ok(Some(Admission::Deferred(task, block)));
            }
        }
        Ok(None)
    }

    fn prepare_files(&self, run: &RunRecord, task: Option<&Task>) -> Result<LaunchFiles> {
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
        let text = overlay_text(task);
        std::io::Write::write_all(&mut file, text.as_bytes())?;
        file.sync_all()?;
        Ok(LaunchFiles { overlay, extension })
    }

    async fn launch(
        &mut self,
        run: RunRecord,
        config: Arc<Config>,
        screened: Option<Box<Screened>>,
        check: Option<FollowUp>,
    ) -> Result<()> {
        let task = &config.tasks[&run.task_id];
        let directory = self.paths.run_dir(&run.id);
        // The context of a leased run is the origin's, not this machine's.
        let (memory, hold, check, trigger, settings, offered) = match self.leased(&run.id) {
            Some(lease) => (
                lease.memory.clone(),
                lease.hold.clone(),
                lease.follow_up.clone(),
                RunTrigger::from_launch(&run, lease.pulled, lease.follow_up.is_some()),
                lease.settings.clone(),
                lease
                    .candidates
                    .is_some()
                    .then(|| directory.join(leasing::PENDING)),
            ),
            None => {
                let check = check.or_else(|| screened.as_ref().and_then(|s| s.follow_up.clone()));
                let trigger = self.local_trigger(&run, check.is_some())?;
                let settings = if run.manual {
                    self.store.manual_settings(&run.id)?
                } else {
                    None
                };
                (
                    self.store.task_memory(task)?,
                    self.store.task_hold(task)?,
                    check,
                    trigger,
                    settings,
                    None,
                )
            }
        };
        let files = self.prepare_files(&run, Some(task))?;
        let tern = self.tern()?;
        let tools = self.tools.clone();
        let sender = self.worker_tx.clone();
        let freshness = self.screened_revision_freshness;
        let id = run.id.clone();
        self.workers.insert(
            id.clone(),
            tokio::spawn(async move {
                let mut run = run;
                let outcome = async {
                    let task = &config.tasks[&run.task_id];
                    let log = directory.join("setup.log");
                    let wt_output = directory.join("wt-switch.json");
                    let (ran_probe, ran_preflight, mut checks, fetched) = match screened {
                        Some(screened) => (
                            screened.ran_probe,
                            screened.ran_preflight,
                            preflight::Checks::resume(
                                task,
                                &id,
                                trigger,
                                check.as_ref(),
                                &directory,
                                screened.checks,
                            ),
                            screened.fetched,
                        ),
                        None => (
                            false,
                            false,
                            preflight::Checks::prepare(
                                task,
                                &id,
                                trigger,
                                check.as_ref(),
                                &directory,
                                memory.as_ref(),
                            )?,
                            None,
                        ),
                    };
                    if offered.is_some() {
                        checks.pending = offered;
                    }
                    if !ran_probe && !task.probe.is_empty() {
                        let _guard = worktree::repository_guard(&run.repo).await;
                        if let Some(stop) = checks
                            .run(
                                &task.probe,
                                &task.repo,
                                &directory.join("probe.log"),
                                preflight::COMMAND_TIMEOUT,
                            )
                            .await
                            .wrap_err(Scope::Task)?
                        {
                            return Ok(Some(stop));
                        }
                    }
                    if !ran_preflight && !task.preflight.is_empty() {
                        // Checks may fetch the base themselves; keep them
                        // apart from every other fetch of this repository.
                        let _guard = worktree::repository_guard(&run.repo).await;
                        if let Some(stop) = checks
                            .run(
                                &task.preflight,
                                &task.repo,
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
                    // once every declared input is available. For runs that
                    // passed screening, this is where Inputs/Candidates are
                    // committed durably.
                    if task.worktree_preflight.is_empty()
                        && task.sources.is_empty()
                        && (!task.probe.is_empty() || !task.preflight.is_empty())
                        && let Some(stop) =
                            compare_inputs(&sender, &id, task, &mut checks, None, &tools, &log)
                                .await?
                    {
                        return Ok(Some(stop));
                    }
                    let base = worktree::Base {
                        repo: &run.repo,
                        remote: &task.base_remote,
                        branch: &task.base_branch,
                    };
                    let revision = match fetched {
                        Some(fetched) if Utc::now() - fetched.at <= freshness => fetched.sha,
                        _ => worktree::fetch_revision(&tools, &base, &log)
                            .await
                            .wrap_err(Scope::Repo)?,
                    };
                    let source_sha = (!task.sources.is_empty()).then_some(revision.as_str());
                    // Always evaluate candidates and sources against the exact
                    // revision that `worktree::prepare` will check out.
                    if source_sha.is_some()
                        && task.worktree_preflight.is_empty()
                        && let Some(stop) = compare_inputs(
                            &sender,
                            &id,
                            task,
                            &mut checks,
                            source_sha,
                            &tools,
                            &log,
                        )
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
                    persist_worktree(&sender, &id, prepared.path.clone(), &revision).await?;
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
                        if let Some(stop) = compare_inputs(
                            &sender,
                            &id,
                            task,
                            &mut checks,
                            source_sha,
                            &tools,
                            &log,
                        )
                        .await?
                        {
                            return Ok(Some(stop));
                        }
                    }
                    let mut text = prompt::initial(
                        task,
                        &run,
                        &prepared.path,
                        memory.as_ref(),
                        hold.as_ref(),
                        check.as_ref(),
                        trigger == RunTrigger::PulledForward,
                    );
                    if let Some(path) = &checks.pending {
                        prompt::append_candidates(&mut text, path);
                    }
                    let instructions = directory.join("initial-prompt.txt");
                    let mut payload = OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .mode(0o600)
                        .open(&instructions)?;
                    std::io::Write::write_all(&mut payload, text.as_bytes())?;
                    payload.sync_all()?;
                    let target = tern.create_tab(&run)?;
                    // Like start_agent, take both values from the one-off
                    // selection when present, otherwise from this task snapshot.
                    let requested = settings.clone().unwrap_or_else(|| ModelSettings {
                        model: task.model.clone(),
                        thinking: task.thinking.clone(),
                    });
                    persist_target(&sender, &id, target.clone(), Some(requested)).await?;
                    let observation = tern
                        .start_agent(
                            &target,
                            task,
                            &prepared.path,
                            &files.overlay,
                            &files.extension,
                            settings.as_ref(),
                        )
                        .await?;
                    run.native_session = observation.native_session.clone();
                    persist_ready(&sender, &id, observation).await?;
                    persist_fence(&sender, &id).await?;
                    tern.prompt(&target, &run, &prompt::pointer(&run, &instructions))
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

    async fn launch_resume(
        &mut self,
        mut run: RunRecord,
        message: Option<String>,
    ) -> Result<RunRecord> {
        if run.native_session.is_none() {
            bail!("run has no saved native omp conversation; cannot resume it as a new session");
        }
        if run.status.holds_slot() || run.awaiting_stop {
            bail!("run is active or still stopping; inspect its Tern tab first");
        }
        self.check_unlocked(&run.task_id, Some(&run.id))?;
        let tracked = self.store.tracked()?;
        let holders = tracked.iter().filter(|other| self.occupies_slot(other));
        if holders.clone().count() >= self.config.settings.max_concurrent {
            return Err(CommandError::new(
                ErrorCode::ResourceExhausted,
                "global execution limit reached; resume later",
            )
            .into());
        }
        let assignment = self.leased(&run.id);
        if assignment.is_some()
            && self.config.settings.worker.as_ref().is_none_or(|link| {
                holders
                    .clone()
                    .filter(|other| self.leased(&other.id).is_some())
                    .count()
                    >= link.max_runs
            })
        {
            return Err(CommandError::new(
                ErrorCode::ResourceExhausted,
                "worker execution limit reached; resume later",
            )
            .into());
        }
        // The run holds no slot now, so it is not among the holders.
        if let Some(task) = self.config.tasks.get(&run.task_id) {
            let used = self.resource_use(&self.config, holders);
            if let Some((name, limit)) = used.full_for(task, assignment.map(|a| &a.resource_limits))
            {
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
        let files = self.prepare_files(&run, self.config.tasks.get(&run.task_id))?;
        let instructions = self.paths.run_dir(&run.id).join("initial-prompt.txt");
        let sender = self.worker_tx.clone();
        let worker_run = run.clone();
        let id = run.id.clone();
        self.workers.insert(
            id.clone(),
            tokio::spawn(async move {
                let outcome = async {
                    let target = tern.resume_target(&worker_run).await?;
                    persist_target(&sender, &id, target.clone(), None).await?;
                    let observation = tern
                        .resume_agent(
                            &target,
                            &worker_run,
                            &worktree,
                            &files.overlay,
                            &files.extension,
                        )
                        .await?;
                    persist_ready(&sender, &id, observation).await?;
                    persist_fence(&sender, &id).await?;
                    let text = prompt::resume(
                        &worker_run,
                        &worktree,
                        &instructions,
                        initial_not_submitted,
                        message.as_deref(),
                    );
                    tern.prompt(&target, &worker_run, &text).await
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
            WorkerEvent::Worktree {
                run_id,
                path,
                base_sha,
                ack,
            } => {
                let result = (|| {
                    let mut run = self.record(&run_id)?;
                    run.worktree = Some(path);
                    self.atomically(|engine| {
                        engine.persist_event(
                            &mut run,
                            "run worktree created",
                            RunEvent::WorktreePrepared {
                                base_sha: &base_sha,
                            },
                        )?;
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
                settings,
                ack,
            } => {
                let result = (|| {
                    let mut run = self.record(&run_id)?;
                    run.target = Some(target);
                    let event = match settings.as_ref() {
                        Some(settings) if run.status == RunStatus::Starting => {
                            RunEvent::AgentLaunchRequested { settings }
                        }
                        _ => RunEvent::State,
                    };
                    self.persist_event(&mut run, "run target identity saved", event)?;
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
                    self.persist_event(
                        &mut run,
                        "native session identity saved before prompt submission",
                        RunEvent::OmpReady,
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
            WorkerEvent::PollFinished { run_id, outcome } => {
                self.finish_poll(&run_id, outcome, Utc::now())?;
            }
            WorkerEvent::ScreenPreview {
                run_id,
                lookup,
                ack,
            } => {
                let result = (|| {
                    let saved;
                    let run = if let Some(poll) = self.polls.active.get(&run_id) {
                        &poll.run
                    } else {
                        saved = self.record(&run_id)?;
                        &saved
                    };
                    if run.status != RunStatus::Queued
                        || run.released
                        || !self.is_screening_running(run)
                    {
                        bail!("run no longer permits screening");
                    }
                    Ok(match lookup {
                        ScreenLookup::Baseline {
                            key,
                            fingerprint,
                            sources,
                        } => ScreenLookupResult::Baseline(self.store.baseline_for(
                            run,
                            key.as_deref(),
                            &fingerprint,
                            sources,
                        )?),
                        ScreenLookup::Candidates { scope, items } => {
                            ScreenLookupResult::HasPendingCandidates(
                                self.store.has_pending_candidates(
                                    run,
                                    &scope,
                                    &items,
                                    Utc::now(),
                                )?,
                            )
                        }
                    })
                })();
                let _ = ack.send(result.map_err(|error: eyre::Report| format!("{error:#}")));
            }
            WorkerEvent::Screened { run_id, result } => {
                self.screen_workers.remove(&run_id);
                let Some(Screening::Running {
                    started_at,
                    deadline,
                    ..
                }) = self.screenings.remove(&run_id)
                else {
                    return Ok(());
                };
                let mut run = self.record(&run_id)?;
                if run.status != RunStatus::Queued || run.released {
                    return Ok(());
                }
                let now = Utc::now();
                if deadline <= now {
                    if let Some(end) = self.start_deadline(&run).filter(|at| *at <= now) {
                        return self.expire_run(run, end, now);
                    }
                    self.finish_screen_timeout(
                        run,
                        started_at,
                        now,
                        format!("preflight screening exceeded its deadline of {deadline}"),
                    )?;
                    return Ok(());
                }
                run.worker_id = None;
                self.persist_event(
                    &mut run,
                    "preflight screening passed; queued for execution",
                    RunEvent::ProbePassed {
                        probe_micros: result.elapsed.num_microseconds().unwrap_or(i64::MAX),
                    },
                )?;
                self.screenings.insert(run_id, Screening::Passed(result));
            }
            WorkerEvent::ScreenStopped {
                run_id,
                stop,
                started_at,
                audit,
            } => {
                self.screen_workers.remove(&run_id);
                if !matches!(
                    self.screenings.remove(&run_id),
                    Some(Screening::Running { .. })
                ) {
                    return Ok(());
                }
                let mut run = self.record(&run_id)?;
                if run.status != RunStatus::Queued || run.released {
                    return Ok(());
                }
                let now = Utc::now();
                self.atomically(|engine| {
                    run.started_at = Some(started_at);
                    run.first_started_at.get_or_insert(started_at);
                    if let Some(audit) = audit {
                        match audit {
                            ScreenStopAudit::Inputs {
                                key,
                                fingerprint,
                                base_sha,
                            } => {
                                run.preflight_key = key;
                                engine.persist_event(
                                    &mut run,
                                    "task inputs recorded",
                                    RunEvent::Inputs {
                                        fingerprint: &fingerprint,
                                        base_sha: base_sha.as_deref(),
                                    },
                                )?;
                            }
                            ScreenStopAudit::Candidates { scope, reused } => {
                                run.preflight_key = Some(String::new());
                                engine.persist(
                                    &mut run,
                                    "candidate list supersedes whole-run comparisons",
                                )?;
                                engine.store.note(
                                    &run.id,
                                    now,
                                    "preflight candidates selected",
                                    json!({
                                        "candidate_scope": scope,
                                        "pending_candidates": Vec::<preflight::candidates::Candidate>::new(),
                                        "reused": reused,
                                    }),
                                )?;
                            }
                        }
                    }
                    engine.apply_preflight_stop(&mut run, stop, now)
                })?;
            }
            WorkerEvent::ScreenTimedOut {
                run_id,
                started_at,
                summary,
            } => {
                self.screen_workers.remove(&run_id);
                if !matches!(
                    self.screenings.remove(&run_id),
                    Some(Screening::Running { .. })
                ) {
                    return Ok(());
                }
                let run = self.record(&run_id)?;
                if run.status != RunStatus::Queued || run.released {
                    return Ok(());
                }
                self.finish_screen_timeout(run, started_at, Utc::now(), summary)?;
            }
            WorkerEvent::ScreenFailed {
                run_id,
                started_at,
                scope,
                error,
            } => {
                self.screen_workers.remove(&run_id);
                if !matches!(
                    self.screenings.remove(&run_id),
                    Some(Screening::Running { .. })
                ) {
                    return Ok(());
                }
                let mut run = self.record(&run_id)?;
                if run.status != RunStatus::Queued || run.released {
                    return Ok(());
                }
                run.started_at = Some(started_at);
                run.first_started_at.get_or_insert(started_at);
                run.status = RunStatus::Failed;
                run.released = true;
                run.deadline = None;
                run.finished_at = Some(Utc::now());
                run.summary = Some(format!(
                    "startup/submission failed; no automatic retry: {error}"
                ));
                self.startup_failed(
                    &mut run,
                    scope,
                    "preflight screening failed before any tab or worktree existed; task not locked",
                )?;
            }
            WorkerEvent::Preflight { run_id, stop } => {
                self.workers.remove(&run_id);
                let mut run = self.record(&run_id)?;
                if run.status != RunStatus::Starting {
                    return Ok(());
                }
                self.apply_preflight_stop(&mut run, stop, Utc::now())?;
                // A worktree preflight leaves a worktree nobody will use.
                self.start_cleanup(&mut run)?;
            }
            WorkerEvent::Candidates {
                run_id,
                scope,
                items,
                ack,
            } => {
                let result = self.record_candidates(&run_id, &scope, items);
                let _ = ack.send(result.map_err(|error| format!("{error:#}")));
            }
            WorkerEvent::Inputs {
                run_id,
                key,
                fingerprint,
                base_sha,
                ack,
            } => {
                let result = self.record_inputs(&run_id, key, &fingerprint, base_sha.as_deref());
                let _ = ack.send(result.map_err(|error| format!("{error:#}")));
            }
            WorkerEvent::Inconclusive {
                run_id,
                reason,
                ack,
            } => {
                let result = self.record_inconclusive(&run_id, &reason);
                let _ = ack.send(result.map_err(|error| format!("{error:#}")));
            }
            WorkerEvent::LentBranch { run_id, published } => {
                self.lent_branch(&run_id, published, Utc::now())?;
            }
            WorkerEvent::Synced { sent_at, result } => self.synced(sent_at, result).await?,
            WorkerEvent::Uploaded {
                run_id,
                segment,
                result,
            } => self.uploaded(&run_id, segment, result)?,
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
                if !run.controls().has_live_turn() {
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
                        && transcript_has_no_messages(run.native_session.as_ref(), run.segment == 0)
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

    /// A run whose checks passed may start; its inputs become the record that
    /// later runs compare with.
    fn starting(&self, id: &str) -> Result<RunRecord> {
        let run = self.record(id)?;
        if run.status != RunStatus::Starting {
            bail!("run no longer permits startup");
        }
        Ok(run)
    }

    fn record_candidates(
        &mut self,
        id: &str,
        scope: &str,
        items: Vec<preflight::candidates::Candidate>,
    ) -> Result<Vec<preflight::candidates::Candidate>> {
        self.atomically(|engine| {
            let mut run = engine.starting(id)?;
            run.preflight_key = Some(String::new());
            engine.persist(&mut run, "candidate list supersedes whole-run comparisons")?;
            engine
                .store
                .offer_candidates(&run, scope, items, Utc::now())
        })
    }

    fn record_inputs(
        &mut self,
        id: &str,
        key: Option<String>,
        fingerprint: &str,
        base_sha: Option<&str>,
    ) -> Result<Option<Baseline>> {
        let mut run = self.starting(id)?;
        run.preflight_key = key;
        let previous = self.store.baseline(&run, fingerprint, base_sha.is_some())?;
        self.persist_event(
            &mut run,
            "task inputs recorded",
            RunEvent::Inputs {
                fingerprint,
                base_sha,
            },
        )?;
        Ok(previous)
    }

    fn record_inconclusive(&mut self, id: &str, reason: &str) -> Result<()> {
        let mut run = self.starting(id)?;
        self.store.forget_candidates(&run.task_id)?;
        // A non-null key makes this the latest keyed attempt.
        // No valid check key can match the empty string.
        run.preflight_key = Some(String::new());
        self.persist_event(
            &mut run,
            &format!("preflight inconclusive: {reason}"),
            RunEvent::PreflightInconclusive,
        )
    }

    /// Commit all effects of one report together.
    fn commit_report(
        &mut self,
        run: &mut RunRecord,
        report: Report,
        stamp: Option<String>,
        finished_at: DateTime<Utc>,
        reporter: Reporter,
    ) -> Result<()> {
        run.status = report.status();
        let Report {
            content,
            result,
            next_run,
            memory,
            follow_up,
            hold,
            candidates,
            continue_loop,
        } = report;
        run.summary = Some(result.summary);
        run.artifacts = result.artifacts;
        run.report_stamp = stamp;
        run.finished_at = Some(finished_at);
        run.deadline = None;
        self.atomically(|engine| {
            let event = match run.status {
                RunStatus::NoChanges => RunEvent::AgentNoChanges,
                RunStatus::Attention if engine.pending_pr(run).is_some() => RunEvent::MergeWait,
                RunStatus::Attention => RunEvent::HumanWait,
                _ => RunEvent::AgentResult,
            };
            if reporter == Reporter::PreviousSegment {
                run.updated_at = finished_at;
                engine.store.archive_report(run, event)?;
                if run.status.is_success() {
                    engine.apply_context(run, next_run, memory, follow_up, candidates)?;
                    engine.apply_hold(run, hold)?;
                }
                return Ok(());
            }
            let alert = reporter == Reporter::Here
                && (matches!(event, RunEvent::HumanWait) || run.status == RunStatus::Failed);
            engine.persist_event(
                run,
                "business result and native session committed before tab cleanup",
                event,
            )?;
            if alert {
                engine.store.enqueue_notice(&Notice::run(run))?;
            }
            // Only the origin of a leased run keeps its task's context.
            if engine.leased(&run.id).is_some() {
                return engine.store.queue_report(run, Some(&content));
            }
            engine.apply_context(run, next_run, memory, follow_up, candidates)?;
            engine.apply_hold(run, hold)?;
            let committed = if reporter == Reporter::Here {
                finished_at
            } else {
                Utc::now()
            };
            engine.continue_loop(run, continue_loop, committed)
        })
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
        self.observation_failed = uncertain;
        if queried && !uncertain {
            self.queue_waiting = 0;
            self.last_observed_at = Some(now);
        }
        for run in self.store.tracked()? {
            // The worker of a lent run enforces its deadline.
            if run.status.holds_slot()
                && run.deadline.is_some_and(|deadline| deadline <= now)
                && !self.is_lent(&run)
            {
                self.interrupt_run(run, true).await?;
            }
        }
        let expired_screens: Vec<(String, DateTime<Utc>, DateTime<Utc>)> = self
            .screenings
            .iter()
            .filter_map(|(id, screening)| match *screening {
                Screening::Running {
                    started_at,
                    deadline,
                    ..
                } if deadline <= now => Some((id.clone(), started_at, deadline)),
                _ => None,
            })
            .collect();
        for (id, started_at, deadline) in expired_screens {
            if self.polls.active.contains_key(&id) {
                self.finish_poll(
                    &id,
                    Err(format!("poll exceeded its deadline of {deadline}")),
                    now,
                )?;
                continue;
            }
            let run = self.record(&id)?;
            if run.status == RunStatus::Queued && !run.released {
                if let Some(start_dl) = self.start_deadline(&run).filter(|at| *at <= now) {
                    self.expire_run(run, start_dl, now)?;
                } else {
                    self.finish_screen_timeout(
                        run,
                        started_at,
                        now,
                        format!("preflight screening exceeded its deadline of {deadline}"),
                    )?;
                }
            }
        }
        Ok(())
    }

    fn apply_preflight_stop(
        &mut self,
        run: &mut RunRecord,
        stop: preflight::Stop,
        now: DateTime<Utc>,
    ) -> Result<()> {
        run.released = true;
        run.awaiting_stop = false;
        run.deadline = None;
        run.finished_at = Some(now);
        match stop {
            preflight::Stop::Failed(summary) => {
                run.status = RunStatus::Skipped;
                run.summary = Some(format!(
                    "{summary} (rerun with `reveil run {}` once fixed)",
                    run.task_id
                ));
                self.persist_alert(
                    run,
                    "preflight failed; occurrence skipped",
                    RunEvent::PreflightFailed,
                )
            }
            preflight::Stop::NothingToDo(summary) => {
                run.status = RunStatus::NoChanges;
                run.summary = Some(summary);
                self.persist_event(
                    run,
                    "preflight reported nothing to do; omp not started",
                    RunEvent::PreflightEmpty,
                )
            }
            preflight::Stop::Unchanged(summary) => {
                run.status = RunStatus::NoChanges;
                run.summary = Some(summary);
                self.persist_event(
                    run,
                    "preflight key unchanged since the last no_changes run; omp not started",
                    RunEvent::PreflightUnchanged,
                )
            }
            preflight::Stop::SourcesUnchanged(summary) => {
                run.status = RunStatus::NoChanges;
                run.summary = Some(summary);
                self.persist_event(
                    run,
                    "task sources unchanged; omp not started",
                    RunEvent::SourcesUnchanged,
                )
            }
        }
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

    /// Whether an earlier daemon left `run` before it sent the prompt. The
    /// intent to send is saved first, so omp has received nothing.
    fn launch_orphaned(&self, run: &RunRecord) -> bool {
        run.status == RunStatus::Starting
            && !run.prompt_submitted
            && !run.awaiting_stop
            && !self.workers.contains_key(&run.id)
    }

    /// Close a first launch that an earlier daemon left without any work done,
    /// and queue its work again. The origin of a leased run does the latter.
    fn launch_again(&mut self, run: &mut RunRecord, reason: &str) -> Result<()> {
        let now = Utc::now();
        run.status = RunStatus::Cancelled;
        run.released = true;
        run.deadline = None;
        run.finished_at = Some(now);
        run.summary = Some("the daemon restarted before it sent the prompt to omp".into());
        self.atomically(|engine| {
            engine.persist(run, reason)?;
            if engine.leased(&run.id).is_some() {
                return Ok(());
            }
            engine.queue_again(run, now)
        })?;
        self.start_cleanup(run)
    }

    /// Settle an orphaned launch whose omp waits for its first input.
    async fn settle_orphaned_launch(&mut self, mut run: RunRecord) -> Result<()> {
        if run.segment == 0
            && transcript_has_no_messages(run.native_session.as_ref(), true)
            && let (Some(target), Some(session)) = (&run.target, &run.native_session)
        {
            let tern = self.tern()?;
            match self
                .during_tern(tern.close_idle_tab_for_cleanup(target, session))
                .await?
            {
                Ok(()) => {
                    run.tab_closed = true;
                    run.native_session = None;
                    return self.launch_again(&mut run, crate::store::cleanup::UNSTARTED_CLOSED);
                }
                Err(error) => {
                    tracing::warn!(run = %run.id, %error, "unstarted run tab retained");
                }
            }
        }
        run.status = RunStatus::Interrupted;
        run.deadline = None;
        run.finished_at = Some(Utc::now());
        run.summary = Some(
            "the daemon restarted before it sent the prompt to omp; resume the run to send it"
                .into(),
        );
        self.persist_alert(
            &mut run,
            "launch cut short before prompt submission",
            RunEvent::State,
        )
    }

    async fn apply_observation(&mut self, id: &str, observation: Observation) -> Result<()> {
        let mut run = self.record(id)?;
        let active = run.controls().has_live_turn();
        match observation {
            Observation::Gone
                if run.segment == 0
                    && self.launch_orphaned(&run)
                    && let Some(target) = &run.target
                    && !matches!(crate::launch::started(&target.launch_dir), Ok(Some(_))) =>
            {
                match crate::launch::never_started(&target.launch_dir) {
                    Ok(true) => {
                        run.target = None;
                        self.launch_again(&mut run, "launch cut short before omp started")?;
                    }
                    // A start that has just taken the permit is seen at the
                    // next observation.
                    Ok(false) => {}
                    Err(error) => {
                        tracing::debug!(run = id, %error, "cannot rule out a late start; launch kept");
                    }
                }
            }
            Observation::Exited => {
                if active || run.awaiting_stop {
                    self.confirm_agent_stop(&mut run);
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
                self.confirm_agent_stop(&mut run);
                run.tab_closed = true;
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
                if !run.awaiting_stop
                    && !run.status.holds_slot()
                    && matches!(observation.status.as_str(), "working" | "blocked")
                    && self.origin_blocks_resume(id)
                {
                    // Input in a retained tab is not a new assignment.
                    self.stop_run(run, false, false).await?;
                    return Ok(());
                }
                if observation.status == "idle" && self.launch_orphaned(&run) {
                    return self.settle_orphaned_launch(run).await;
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
                    self.confirm_agent_stop(&mut run);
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
                } else if observation.status == "blocked" && active {
                    return self.human_wait(&mut run, observation.approval);
                } else if observation.status == "idle" && active && !self.workers.contains_key(id) {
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
                            Ok(report) => {
                                // Before the tab closes.
                                self.commit_report(
                                    &mut run,
                                    report,
                                    fresh,
                                    Utc::now(),
                                    Reporter::Here,
                                )?;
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
        self.finish_settled(&mut run)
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

    async fn interrupt_run(&mut self, run: RunRecord, timed_out: bool) -> Result<RunRecord> {
        self.stop_run(run, timed_out, true).await
    }

    /// `alert` is false for a stop that needs nothing from a person.
    async fn stop_run(
        &mut self,
        mut run: RunRecord,
        timed_out: bool,
        alert: bool,
    ) -> Result<RunRecord> {
        if run.status == RunStatus::Queued {
            run.status = RunStatus::Cancelled;
            run.released = true;
            run.finished_at = Some(Utc::now());
            run.summary = Some("queued run cancelled explicitly".into());
            self.persist(&mut run, "manual queue cancellation")?;
            return Ok(run);
        }
        if self.is_lent(&run) {
            return self.stop_lent(run);
        }
        run.status = if timed_out {
            RunStatus::TimedOut
        } else {
            RunStatus::Interrupted
        };
        run.finished_at = Some(Utc::now());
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
        run.summary = Some(if !alert {
            self.worker_stop_summary(&run).into()
        } else if timed_out {
            "automatic execution budget expired".into()
        } else {
            "interrupted explicitly".into()
        });
        let reason = "interruption intent recorded before sending input";
        if alert {
            self.persist_alert(&mut run, reason, RunEvent::State)?;
        } else {
            self.persist(&mut run, reason)?;
        }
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
                    if self.origin_blocks_resume(&run.id) {
                        run.summary = Some(self.worker_stop_summary(run).into());
                    }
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
            Command::CleanupRetry { run_id } => self.retry_cleanup(&run_id).await,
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
            Command::Run { task_id } => self.request_manual(&task_id, None, None),
            Command::RunIfCurrent { task_id, guard } => {
                self.request_manual(&task_id, Some(&guard), None)
            }
            Command::RunWithSettings {
                task_id,
                guard,
                settings,
            } => self.request_manual(&task_id, Some(&guard), Some(settings)),
            Command::RunOnce {
                key,
                task_id,
                choice,
                guard,
            } => self.request_run(&task_id, choice, guard.as_ref(), None, Some(&key), false),
            Command::RunOn {
                worker,
                task_id,
                choice,
                guard,
                key,
            } => self.request_run(
                &task_id,
                choice,
                guard.as_ref(),
                Some(&worker),
                key.as_deref(),
                false,
            ),
            Command::RunLoop {
                task_id,
                choice,
                guard,
                worker,
                key,
            } => self.request_run(
                &task_id,
                choice,
                guard.as_ref(),
                worker.as_deref(),
                key.as_deref(),
                true,
            ),
            Command::WorkerSync(request) => Ok(serde_json::to_value(
                self.worker_sync(*request, Utc::now())?,
            )?),
            Command::InstallWorkerSessions {
                run_id,
                upload,
                transcript,
            } => self.adopt_sessions(&run_id, &upload, &transcript),
            Command::Resume { run_id, expected } => {
                let run = self
                    .checked_run(&run_id, RunAction::Resume, expected)
                    .await?;
                Ok(serde_json::to_value(self.launch_resume(run, None).await?)?)
            }
            Command::ResumeWithMessage {
                run_id,
                expected,
                message,
            } => {
                crate::model::check_resume_message(&message)?;
                let run = self
                    .checked_run(&run_id, RunAction::Resume, expected)
                    .await?;
                Ok(serde_json::to_value(
                    self.launch_resume(run, Some(message)).await?,
                )?)
            }
            Command::Interrupt { run_id, expected } => {
                let run = self
                    .checked_run(&run_id, RunAction::Interrupt, expected)
                    .await?;
                Ok(serde_json::to_value(self.interrupt_run(run, false).await?)?)
            }
            Command::ConfirmStopped { run_id, expected } => Ok(serde_json::to_value(
                self.confirm_stopped(&run_id, expected)?,
            )?),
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
                if self
                    .leased(&run_id)
                    .is_some_and(|a| a.shared_locks.contains(&name))
                {
                    bail!("delegated run {run_id} must acquire lock {name} on the origin");
                }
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
            Command::ClaimAcquire {
                key,
                run_id,
                note,
                take_over,
            } => self.claim(&key, &run_id, note, take_over.as_deref()),
            Command::ClaimRelease { key, run_id, force } => {
                let Some(claim) = self.store.claim(&key)? else {
                    return Ok(json!({"released": false, "claim": null}));
                };
                if !force && run_id.as_deref() != Some(claim.run_id.as_str()) {
                    bail!(
                        "{key} is claimed by run {}; release it as that run or pass --force",
                        claim.run_id
                    );
                }
                self.store.delete_claim(&key)?;
                Ok(json!({"released": true, "claim": claim}))
            }
            Command::ClearMemory { task_id, expected } => {
                if !self.config.tasks.contains_key(&task_id) {
                    return Err(CommandError::task_not_found(&task_id).into());
                }
                let cleared = self.store.clear_memory(&task_id, expected.as_ref())?;
                Ok(json!({"task_id":task_id, "cleared":cleared}))
            }
            Command::CancelFollowUp { task_id, key } => {
                if !self.config.tasks.contains_key(&task_id) {
                    return Err(CommandError::task_not_found(&task_id).into());
                }
                let cancelled = self
                    .store
                    .cancel_follow_up_by_key(&task_id, &key, Utc::now())?;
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
            } => self.reschedule(&task_id, due_at, reason),
            Command::RescheduleIfCurrent {
                task_id,
                due_at,
                reason,
                expected,
            } => self.reschedule_if_current(&task_id, due_at, reason, &expected, Utc::now),
            query => self.query(query),
        }
    }
}

/// Lock names share the task key alphabet.
impl Engine {
    fn claim(
        &mut self,
        key: &str,
        run_id: &str,
        note: Option<String>,
        take_over: Option<&str>,
    ) -> Result<Value> {
        if key.is_empty() || key.len() > MAX_CLAIM_KEY || !key.bytes().all(|b| b.is_ascii_graphic())
        {
            bail!(
                "a claim needs 1 to {MAX_CLAIM_KEY} printable ASCII characters without spaces, \
                 like issue:PRC-12"
            );
        }
        if note
            .as_ref()
            .is_some_and(|note| note.len() > MAX_CLAIM_NOTE)
        {
            bail!("the note of a claim is limited to {MAX_CLAIM_NOTE} bytes");
        }
        if self.leased(run_id).is_some() {
            bail!("delegated run {run_id} must claim work on the origin");
        }
        let run = self.record(run_id)?;
        if !run.status.holds_slot() {
            bail!(
                "run {run_id} is {:?}; only a starting or working run can claim work",
                run.status
            );
        }
        let previous = self.store.claim(key)?;
        let (acquired, note, taken_from) = match previous {
            // Keep the first note: it may hold the state before any change.
            Some(claim) if claim.run_id == run_id => {
                return Ok(json!({"acquired": true, "claim": claim, "taken_from": null}));
            }
            Some(claim) if claim.abandoned && take_over == Some(claim.run_id.as_str()) => {
                (true, note.or(claim.note), Some(claim.run_id))
            }
            // Without the claim the caller looked at, there is nothing to undo.
            None if take_over.is_none() => (true, note, None),
            _ => (false, None, None),
        };
        if acquired {
            self.store
                .put_claim(key, run_id, note.as_deref(), Utc::now())?;
        }
        Ok(json!({
            "acquired": acquired,
            "claim": self.store.claim(key)?,
            "taken_from": taken_from,
        }))
    }
}

const MAX_CLAIM_KEY: usize = 200;
const MAX_CLAIM_NOTE: usize = 4096;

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

/// Whether omp's transcript proves that no prompt was ever accepted: it
/// holds entries, none of them a message, or, when `fresh`, it does not
/// exist. omp writes it with the first message, so a conversation that began
/// in this segment may have none yet. A resumed conversation's transcript
/// held earlier work, and its loss proves nothing. Anything else unreadable
/// or unrecognized counts as possible work.
fn transcript_has_no_messages(native: Option<&NativeSession>, fresh: bool) -> bool {
    use std::io::BufRead;
    let Some(native) = native.filter(|native| native.agent == "omp" && native.kind == "path")
    else {
        return false;
    };
    // omp creates the transcript with its first message.
    let file = match File::open(&native.value) {
        Ok(file) => file,
        Err(error) => return fresh && error.kind() == std::io::ErrorKind::NotFound,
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

/// What dispatch does with a queued run that an execution slot is free for.
enum Admission<'a> {
    Expired(DateTime<Utc>),
    Changed(String),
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
    /// An early run with low remaining quota: skipped.
    Dropped(usage::Block),
    /// A scheduled run with low remaining quota: its task runs after the block.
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
    fn full<'t>(&self, task: &'t Task) -> Option<(&'t str, usize)> {
        self.full_for(task, None)
    }

    /// A delegated run must fit both the local and the origin's limits.
    fn full_for<'t>(
        &self,
        task: &'t Task,
        origin: Option<&BTreeMap<String, usize>>,
    ) -> Option<(&'t str, usize)> {
        task.resources.iter().find_map(|name| {
            let limit = *self
                .limits
                .get(name)
                .into_iter()
                .chain(origin.and_then(|limits| limits.get(name)))
                .min()?;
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
        polled: false,
        approval: None,
        preflight_key: None,
        worker_id: None,
        requested_worker: None,
        loop_state: None,
    }
}

fn run_timeout(run: &RunRecord) -> Result<TimeDelta> {
    let seconds = i64::try_from(run.timeout_secs).wrap_err("timeout exceeds supported duration")?;
    TimeDelta::try_seconds(seconds).ok_or_else(|| eyre!("timeout exceeds supported duration"))
}

fn begin_segment(run: &mut RunRecord, now: DateTime<Utc>) -> Result<()> {
    let duration = run_timeout(run)?;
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
    base_sha: &str,
) -> Result<()> {
    let (ack, response) = oneshot::channel();
    sender
        .send(WorkerEvent::Worktree {
            run_id: id.into(),
            path,
            base_sha: base_sha.into(),
            ack,
        })
        .await?;
    response.await?.map_err(|error| eyre!(error))
}

async fn persist_target(
    sender: &mpsc::Sender<WorkerEvent>,
    id: &str,
    target: TernTarget,
    settings: Option<ModelSettings>,
) -> Result<()> {
    let (ack, response) = oneshot::channel();
    sender
        .send(WorkerEvent::Target {
            run_id: id.into(),
            target,
            settings,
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

struct ScreenReader<'a> {
    sender: &'a mpsc::Sender<WorkerEvent>,
    run_id: &'a str,
}

impl ScreenReader<'_> {
    async fn lookup(&self, lookup: ScreenLookup) -> Result<ScreenLookupResult> {
        let (ack, response) = oneshot::channel();
        self.sender
            .send(WorkerEvent::ScreenPreview {
                run_id: self.run_id.into(),
                lookup,
                ack,
            })
            .await?;
        response.await?.map_err(|error| eyre!(error))
    }
}

/// Read-only comparison during preflight screening. Writes nothing to the
/// store on pass; returns stop + audit data only when the run can settle
/// immediately as `no_changes`.
async fn preview_compare(
    reader: ScreenReader<'_>,
    task: &Task,
    detecting: bool,
    seen: preflight::Seen,
    revision: Option<&str>,
    tools: &Tools,
    log: &Path,
) -> Result<Option<(preflight::Stop, Option<ScreenStopAudit>)>> {
    let (key, fingerprint) = match seen {
        preflight::Seen::Nothing | preflight::Seen::Inconclusive(_) => return Ok(None),
        preflight::Seen::Candidates { items, fingerprint } => {
            let total = items.len();
            let scope = match revision {
                Some(sha) => format!("{fingerprint}:{sha}"),
                None => fingerprint,
            };
            let result = reader
                .lookup(ScreenLookup::Candidates {
                    scope: scope.clone(),
                    items,
                })
                .await?;
            let ScreenLookupResult::HasPendingCandidates(has_pending) = result else {
                bail!("unexpected preview response for candidates");
            };
            if !has_pending {
                return Ok(Some((
                    preflight::Stop::NothingToDo(format!(
                        "No pending candidates ({total} already reviewed)"
                    )),
                    Some(ScreenStopAudit::Candidates {
                        scope,
                        reused: total,
                    }),
                )));
            }
            return Ok(None);
        }
        preflight::Seen::Inputs { key, fingerprint } => (key, fingerprint),
    };
    let result = reader
        .lookup(ScreenLookup::Baseline {
            key: key.clone(),
            fingerprint: fingerprint.clone(),
            sources: revision.is_some(),
        })
        .await?;
    let ScreenLookupResult::Baseline(previous) = result else {
        bail!("unexpected preview response for baseline");
    };
    let Some(previous) = previous else {
        return Ok(None);
    };
    let audit = Some(ScreenStopAudit::Inputs {
        key,
        fingerprint,
        base_sha: revision.map(str::to_owned),
    });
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
                Err(error) if detecting => {
                    return Err(error.wrap_err("poll could not compare sources"));
                }
                Err(error) => {
                    tracing::warn!(run = reader.run_id, %error, "unable to compare sources; running task");
                    return Ok(None);
                }
            }
        }
        return Ok(Some((
            preflight::Stop::SourcesUnchanged(format!(
                "sources unchanged since run {}",
                previous.id
            )),
            audit,
        )));
    }
    Ok(Some((
        preflight::Stop::Unchanged(unchanged_summary(previous)),
        audit,
    )))
}

/// With both a key and sources, both must agree. A missing Git object
/// invalidates the shortcut, not the run. Checks that could not tell are
/// recorded as such and compared with nothing.
async fn compare_inputs(
    sender: &mpsc::Sender<WorkerEvent>,
    id: &str,
    task: &Task,
    checks: &mut preflight::Checks<'_>,
    revision: Option<&str>,
    tools: &Tools,
    log: &Path,
) -> Result<Option<preflight::Stop>> {
    let (key, fingerprint) = match checks.seen(revision.is_some())? {
        preflight::Seen::Nothing => return Ok(None),
        preflight::Seen::Inconclusive(reason) => {
            if checks.is_poll() {
                return Ok(Some(preflight::Stop::Failed(format!(
                    "Poll inconclusive: {reason}"
                ))));
            }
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
        preflight::Seen::Candidates { items, fingerprint } => {
            let total = items.len();
            let (ack, response) = oneshot::channel();
            let scope = match revision {
                Some(sha) => format!("{fingerprint}:{sha}"),
                None => fingerprint,
            };
            sender
                .send(WorkerEvent::Candidates {
                    run_id: id.into(),
                    scope,
                    items,
                    ack,
                })
                .await?;
            let pending = response.await?.map_err(|error| eyre!(error))?;
            if pending.is_empty() {
                return Ok(Some(preflight::Stop::NothingToDo(format!(
                    "No pending candidates ({total} already reviewed)"
                ))));
            }
            let path = log.with_file_name("pending-candidates.json");
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)?;
            serde_json::to_writer(file, &pending)?;
            checks.pending = Some(path);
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
                Err(error) if checks.is_poll() => {
                    return Ok(Some(preflight::Stop::Failed(format!(
                        "Poll could not compare sources: {error:#}"
                    ))));
                }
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

struct LaunchFiles {
    overlay: PathBuf,
    extension: PathBuf,
}

/// omp config overlay for one run: never auto-resume, never wait on `ask`,
/// run the advisor on the standard service tier (a faster tier spends the
/// advisor's usage limit several times faster), and apply the task's advisor
/// overrides. The launch extension is passed via CLI `--extension` rather than
/// `extensions:` here so it does not replace user-configured `extensions` lists.
/// JSON strings keep YAML from interpreting enum values like "1" as numbers.
fn overlay_text(task: Option<&Task>) -> String {
    let mut text = String::from("autoResume: false\nask:\n  timeout: 0\ntier:\n  advisor: none\n");
    // An unattended Tern tab cannot answer omp's reserve confirmation.
    text.push_str("retry:\n  usageReservePolicy: auto\n");
    if let Some(chains) = task.and_then(|task| task.fallback_chains.as_ref()) {
        text.push_str("  fallbackChains: ");
        text.push_str(&serde_json::to_string(chains).expect("string lists serialize to JSON"));
        text.push('\n');
    }
    if let Some(model) = task.and_then(|task| task.advisor_model.as_deref()) {
        text.push_str("modelRoles:\n  advisor: ");
        text.push_str(&serde_json::Value::from(model).to_string());
        text.push('\n');
    }
    if let Some(task) = task.filter(|task| task.has_advisor_overrides()) {
        use std::fmt::Write as _;

        text.push_str("advisor:\n");
        if let Some(enabled) = task.advisor_enabled {
            writeln!(text, "  enabled: {enabled}").unwrap();
        }
        if let Some(mode) = task.advisor_review_mode {
            writeln!(text, "  reviewMode: {}", json!(mode)).unwrap();
        }
        if let Some(interval) = task.advisor_review_interval {
            writeln!(text, "  reviewInterval: {interval}").unwrap();
        }
        if let Some(backlog) = task.advisor_sync_backlog {
            writeln!(text, "  syncBacklog: {}", json!(backlog)).unwrap();
        }
    }
    text
}

#[cfg(test)]
mod tests;
