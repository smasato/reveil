//! The `reveil` command line: a thin, honest client over config, store and
//! daemon IPC.
//!
//! Mutating task state edits the TOML config through [`crate::config`] and
//! then asks an already-running daemon to reload — it never starts the
//! daemon. Operational commands go over the private socket through
//! [`crate::ipc`]; `history` and `show` fall back to the on-disk store only
//! when no daemon is provably running.

mod completion;
mod explain;
mod history;
mod periodic;
mod preview;
mod reports;
mod tern;

use crate::model::{
    Command as Rpc, CommandError, ErrorCode, ManualGuard, MemoryGuard, ModelSettings, RunGuard,
    RunStatus, ScheduleGuard, Task,
};
use crate::paths::Paths;
use crate::{config, daemon, ipc, schedule, service, store::Store};
use eyre::{Context, Result, bail, eyre};
use reports::select_fields;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::Command as Process;
use std::sync::atomic::{AtomicBool, Ordering};

// usage-derive binds `usage_argv` inside its generated scope, so the facade
// crate name is the only path this module must spell.
use usage_rs::{Args, Subcommands};

/// `print!` for command output. Output is secondary to the command's effect:
/// once stdout can no longer be written (`reveil task enable x | head -0`),
/// later output is dropped and the command still finishes its work, such as
/// asking the daemon to reload, instead of panicking or exiting early.
macro_rules! out {
    ($($arg:tt)*) => {
        write_stdout(format_args!($($arg)*))
    };
}

/// `println!` counterpart of [`out!`].
macro_rules! outln {
    () => {
        write_stdout(format_args!("\n"))
    };
    ($($arg:tt)*) => {
        write_stdout(format_args!("{}\n", format_args!($($arg)*)))
    };
}

mod fleet;
mod worker;

static STDOUT_CLOSED: AtomicBool = AtomicBool::new(false);
static STDOUT_FAILED: AtomicBool = AtomicBool::new(false);

fn write_stdout(text: std::fmt::Arguments<'_>) {
    use std::io::Write;
    if STDOUT_CLOSED.load(Ordering::Relaxed) {
        return;
    }
    if let Err(error) = std::io::stdout().lock().write_fmt(text) {
        output_error(error);
    }
}

fn output_error(error: std::io::Error) {
    STDOUT_CLOSED.store(true, Ordering::Relaxed);
    // A reader that stopped early (`| head`) is not a failure.
    if error.kind() != std::io::ErrorKind::BrokenPipe {
        eprintln!("reveil: cannot write to stdout: {error}");
        STDOUT_FAILED.store(true, Ordering::Relaxed);
    }
}

/// Whether output was lost to an error other than a closed reader; the
/// command's work still completed, but its exit status must not claim success.
pub fn output_failed() -> bool {
    STDOUT_FAILED.load(Ordering::Relaxed)
}

/// Schedule recurring omp agent runs in Tern tabs.
///
/// reveil's daemon dispatches tasks on a schedule, when polling finds work,
/// or both. This CLI edits the config, inspects runs and talks to a
/// daemon that is already running; it never starts the daemon implicitly.
#[derive(Debug, usage_rs::Cli)]
#[usage(bin = "reveil", version, arg_required_else_help, completion)]
struct Cli {
    /// Path to the TOML config file.
    #[usage(long, global, env = "REVEIL_CONFIG", value_name = "PATH", value_hint = usage_rs::ValueHint::FilePath)]
    config: Option<PathBuf>,
    /// Directory holding the socket, database and run state.
    #[usage(long, global, env = "REVEIL_STATE_DIR", value_name = "PATH", value_hint = usage_rs::ValueHint::DirPath)]
    state_dir: Option<PathBuf>,
    /// Print machine-readable JSON.
    #[usage(long, global)]
    json: bool,
    #[usage(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommands)]
enum Commands {
    /// Monitor tasks, schedules, runs, resources and costs in a live Tern dashboard.
    Ui,
    /// Inspect and edit the TOML config.
    Config(ConfigCmd),
    /// Manage scheduled and polling tasks.
    Task(TaskCmd),
    /// Start a task now. A single run is allowed even if the task is disabled.
    ///
    /// The run goes through the daemon and counts against its concurrency
    /// limit; it does not change the task's schedule.
    ///
    /// --model and --thinking apply to this run only; later runs use the
    /// task's settings. The run's result can still update task memory, the
    /// next run and follow-ups.
    Run(RunCmd),
    /// Wait for a result. Exit 0 for success/no_changes, 4 for attention,
    /// 1 for other outcomes or errors, and 124 if the wait expires.
    Wait(WaitCmd),
    /// Resume an interrupted or timed-out run in a new time budget.
    Resume(ResumeRunCmd),
    /// Interrupt a running agent, keeping its conversation and work.
    Interrupt(RunRef),
    /// Clear a run that is blocking its task after failure or interruption.
    ///
    /// Clearing releases the task so future schedules may proceed; it does
    /// not remove the run from history.
    Clear(ClearRunCmd),
    /// Show scheduler status: tracked runs, occupancy and config health.
    Status(StatusCmd),
    /// Monitor machines listed in fleet.json beside the configuration file.
    Fleet(FleetCmd),
    /// Inspect runs delegated to workers or executed for an origin.
    Worker(WorkerCmd),
    /// List tracked runs that need a reply or recovery, with possible actions.
    Attention(AttentionCmd),
    /// Report outcomes and cost by task and model over recent days.
    Insights(InsightsCmd),
    /// Summarize outcomes, work requiring attention and costs as Markdown or JSON.
    Report(ReportCmd),
    /// Compare launch volume, resource contention and costs under two configurations.
    Simulate(SimulateCmd),
    /// Preview scheduled occurrences (not guaranteed dispatch times).
    Schedule(ScheduleCmd),
    /// Diagnose configuration, service, daemon tools and Tern without starting a run.
    Doctor(DoctorCmd),
    /// Inspect retained worktrees and retry safe cleanup.
    Cleanup(CleanupCmd),
    /// List recorded runs, newest first.
    History(HistoryCmd),
    /// Show one run with its event log.
    Show(ShowCmd),
    /// Operate the scheduler daemon itself.
    Daemon(DaemonCmd),
    /// Manage the macOS user LaunchAgent.
    Service(ServiceCmd),
    /// Hold named locks for shared resources during a run.
    ///
    /// A lock belongs to one run; reveil releases it when that run stops
    /// holding an execution slot (finished, waiting for a human, interrupted,
    /// timed out) or the daemon restarts without it.
    Lock(LockCmd),
    /// Claim work items outside reveil, such as issues, for one run at a time.
    ///
    /// Only a `success` result releases claims automatically. A `no_changes`
    /// result leaves any remaining claims abandoned and still blocking the items.
    Claim(ClaimCmd),
    /// Print a shell completion script.
    Completion(CompletionCmd),
}

#[derive(Debug, Args)]
#[usage(arg_required_else_help)]
struct ConfigCmd {
    #[usage(subcommand)]
    command: Option<ConfigSub>,
}

#[derive(Debug, Subcommands)]
enum ConfigSub {
    /// Create a new config file with documented defaults; never overwrites.
    Init,
    /// Validate the config file and task files and report what is wrong.
    Check,
    /// Print the config file and every task file, or the effective merged
    /// JSON (task prompts include their file's header and footer) when
    /// --json is set.
    Show,
    /// Compare this effective configuration with another config.toml.
    Diff(ConfigDiff),
    /// Find tasks using a snippet, including in file headers and footers.
    Affected(ConfigAffected),
    /// Set one field in the settings or defaults table.
    ///
    /// FIELD is the TOML key: settings accepts max_concurrent,
    /// max_preflight_concurrent, tern_session, worker_id and worker_name;
    /// defaults accepts repo, base_remote, base_branch,
    /// timezone, timeout, max_start_delay, max_unchecked, model, thinking,
    /// advisor_enabled, advisor_review_mode, advisor_review_interval,
    /// advisor_sync_backlog, reschedule, reschedule_min, reschedule_max, follow_up and loop_limit.
    /// Durations take humantime ("2h") or seconds ("7200"). An empty VALUE
    /// clears model, thinking, max_start_delay, max_unchecked, loop_limit or an advisor override.
    Set(ConfigSet),
    /// Open the config file in $VISUAL or $EDITOR, then validate it.
    Edit,
}

#[derive(Debug, Args)]
struct ConfigDiff {
    /// Candidate config file, with its own tasks/ and snippets/ directories.
    #[usage(long, value_name = "PATH", value_hint = usage_rs::ValueHint::FilePath)]
    against: PathBuf,
}

#[derive(Debug, Args)]
struct ConfigAffected {
    /// Snippet name as used in an include.
    #[usage(long)]
    snippet: String,
}

#[derive(Debug, Args)]
struct ConfigSet {
    /// Table to edit.
    #[usage(choices("settings", "defaults"))]
    scope: String,
    /// Field name inside the table.
    #[usage(complete = completion::fields)]
    field: String,
    /// New value, typed according to the field.
    #[usage(complete = completion::values)]
    value: String,
}

#[derive(Debug, Args)]
#[usage(arg_required_else_help)]
struct TaskCmd {
    #[usage(subcommand)]
    command: Option<TaskSub>,
}

#[derive(Debug, Subcommands)]
enum TaskSub {
    /// List configured tasks with their next scheduled run and polling interval.
    List(ListCmd),
    /// Inspect effective settings, prompt, memory, held pull request, follow-ups and recent
    /// runs for a task.
    Show(TaskShow),
    /// Check for work once, without starting a run or changing automatic polling.
    ///
    /// Uses the running daemon's probe, or preflight when no resources are
    /// required. Works even on disabled tasks and tasks without a poll interval.
    Check(TaskRef),
    /// Add a disabled task; enable it separately with `task enable`.
    ///
    /// Specify --rrule and --dtstart together, --poll-interval, or both.
    /// Polling requires a probe or, without named resources, a preflight check.
    Add(Box<TaskAdd>),
    /// Set fields on a task: description, prompt, enabled, repo,
    /// base_remote, base_branch, timezone, timeout, max_start_delay,
    /// max_unchecked, model, thinking, advisor_enabled, advisor_review_mode,
    /// advisor_review_interval, advisor_sync_backlog, reschedule,
    /// reschedule_min, reschedule_max, follow_up, loop_limit, loop_interval,
    /// rrule, dtstart, poll_interval, max_poll_failures or max_poll_unchecked.
    /// Set poll_windows and loop_windows in TOML. Removing polling or
    /// setting loop_limit to 1 also removes its dependent task settings.
    ///
    /// Several FIELD VALUE pairs are validated together and saved at once,
    /// or not at all.
    Set(TaskSet),
    /// Remove a task from the config; its history is kept.
    Remove(TaskRemove),
    /// Enable a task's schedule and polling.
    Enable(TaskRef),
    /// Disable a task's schedule and polling without deleting it.
    Disable(TaskRef),
    /// Inspect or clear the context saved for the task's future runs.
    Memory(TaskMemoryCmd),
    /// Inspect or cancel extra checks requested by a task's agent.
    FollowUp(TaskFollowUpCmd),
    /// Inspect the pull request a task's earlier run left held for a later run.
    Hold(TaskHoldCmd),
    /// Replace a task's next run once, or clear that replacement.
    ///
    /// reveil skips the regular occurrences until the given time, starts
    /// the task once, then returns to the regular schedule. Polling is unaffected.
    /// Requires an enabled task with a schedule and a running daemon. A schedule
    /// change, disabling or removing the task discards the replacement.
    Reschedule(TaskReschedule),
}

#[derive(Debug, Args)]
#[usage(arg_required_else_help)]
struct TaskMemoryCmd {
    #[usage(subcommand)]
    command: Option<TaskMemorySub>,
}

#[derive(Debug, Subcommands)]
enum TaskMemorySub {
    /// Show a task's saved context, even when the daemon is stopped.
    Show(TaskRef),
    /// Clear a task's saved context without deleting run history. Needs the running daemon.
    Clear(ClearMemoryCmd),
}

#[derive(Debug, Args)]
struct ClearMemoryCmd {
    /// Task key.
    #[usage(value_name = "TASK", complete = completion::tasks)]
    task: String,
    /// Require the source_run returned by task memory show, with --if-revision.
    #[usage(long)]
    if_source: Option<String>,
    /// Require this exact memory revision, with --if-source.
    #[usage(long)]
    if_revision: Option<i64>,
}

#[derive(Debug, Args)]
#[usage(arg_required_else_help)]
struct TaskFollowUpCmd {
    #[usage(subcommand)]
    command: Option<TaskFollowUpSub>,
}

#[derive(Debug, Subcommands)]
enum TaskFollowUpSub {
    /// List a task's pending follow-ups and reservation IDs, even when the daemon is stopped.
    List(TaskRef),
    /// Cancel one pending follow-up without changing the regular schedule. Needs the running daemon.
    Cancel(FollowUpRef),
}

#[derive(Debug, Args)]
#[usage(arg_required_else_help)]
struct TaskHoldCmd {
    #[usage(subcommand)]
    command: Option<TaskHoldSub>,
}

#[derive(Debug, Subcommands)]
enum TaskHoldSub {
    /// Show the pull request held for a task, even when the daemon is stopped.
    /// Only the report of a later run replaces or ends a hold.
    Show(TaskRef),
}

#[derive(Debug, Args)]
struct FollowUpRef {
    /// Task key.
    #[usage(value_name = "TASK", complete = completion::tasks)]
    task: String,
    /// Key shown by `task follow-up list`.
    #[usage(value_name = "KEY", complete = completion::follow_up_keys)]
    key: String,
    /// Only cancel the reservation ID shown by `task follow-up list`. Fails if it changed or expired.
    #[usage(long, value_name = "ID", complete = completion::follow_up_reservations)]
    if_reservation: Option<String>,
}

#[derive(Debug, Args)]
struct TaskReschedule {
    /// Task key.
    #[usage(value_name = "TASK", complete = completion::tasks)]
    task: String,
    /// Run next after this long from now, like "30m" or "2d".
    #[usage(long, value_name = "DURATION")]
    after: Option<String>,
    /// Run next at this RFC 3339 time, like "2026-11-03T09:00:00+09:00".
    #[usage(long, value_name = "TIME")]
    at: Option<String>,
    /// Remove the replacement so the regular schedule applies.
    #[usage(long)]
    clear: bool,
    /// Short note shown with the replaced next run.
    #[usage(long)]
    reason: Option<String>,
    /// Show the current and proposed next run and the occurrences to be skipped, without
    /// changing the schedule.
    #[usage(long)]
    dry_run: bool,
    /// Only apply the change reviewed with --dry-run. Pass its guard, with --clear or with its
    /// proposed_at as --at.
    #[usage(long, value_name = "GUARD")]
    if_guard: Option<String>,
}

#[derive(Debug, Args)]
struct TaskAdd {
    /// Unique key naming the task; renaming later creates a different task.
    #[usage(value_name = "TASK", value_hint = usage_rs::ValueHint::Other)]
    id: String,
    /// Instructions the agent executes, stored inline in the config.
    #[usage(long)]
    prompt: String,
    /// RFC 5545 recurrence body, e.g. "FREQ=DAILY;INTERVAL=1".
    #[usage(long)]
    rrule: Option<String>,
    /// Fixed first occurrence, timezone-local: "2025-10-01T08:00:04".
    #[usage(long)]
    dtstart: Option<String>,
    /// Check for work at this interval, e.g. "5m" (at least 60 seconds).
    #[usage(long, value_name = "DURATION")]
    poll_interval: Option<String>,
    /// Shell command to check for work before acquiring named resources.
    #[usage(long, value_name = "COMMAND")]
    probe: Option<String>,
    /// Shell command to check before a run; also used for polling without named resources.
    #[usage(long, value_name = "COMMAND")]
    preflight: Option<String>,
    /// Human-readable purpose shown in listings.
    #[usage(long)]
    description: Option<String>,
    /// Repository path, absolute or "~/..."; overrides the defaults table.
    #[usage(long, value_name = "PATH", value_hint = usage_rs::ValueHint::DirPath)]
    repo: Option<PathBuf>,
    /// Branch the run starts from, e.g. "main"; overrides defaults.
    #[usage(long)]
    base_branch: Option<String>,
    /// Remote to fetch the base branch from; overrides defaults.
    #[usage(long)]
    base_remote: Option<String>,
    /// IANA timezone for rrule/dtstart, e.g. "Asia/Tokyo"; overrides defaults.
    #[usage(long)]
    timezone: Option<String>,
    /// Per-run time budget like "2h"; overrides defaults.
    #[usage(long)]
    timeout: Option<String>,
    /// omp model override; omit to inherit normal omp settings.
    #[usage(long)]
    model: Option<String>,
    /// omp thinking level: off, minimal, low, medium, high, xhigh, max, persistent, auto.
    #[usage(
        long,
        choices(
            "off",
            "minimal",
            "low",
            "medium",
            "high",
            "xhigh",
            "max",
            "persistent",
            "auto"
        )
    )]
    thinking: Option<String>,
    /// Task file to add the task to, e.g. "deps" for tasks/deps.toml next to
    /// the config; created when missing. Omit to use the config file itself.
    #[usage(long, value_name = "NAME", complete = completion::task_files)]
    file: Option<String>,
}

#[derive(Debug, Args)]
struct TaskSet {
    /// Task key to change.
    #[usage(value_name = "TASK", complete = completion::tasks)]
    task: String,
    /// Field name on the task.
    #[usage(complete = completion::fields)]
    field: String,
    /// New value. Use "" to clear model, thinking, max_start_delay,
    /// max_unchecked, loop_limit, loop_interval, max_poll_failures,
    /// max_poll_unchecked, an advisor override, poll_interval, or
    /// both rrule and dtstart in the same edit.
    #[usage(complete = completion::values)]
    value: String,
    /// Further FIELD VALUE pairs to change in the same edit.
    #[usage(complete = completion::more)]
    more: Vec<String>,
    /// Validate and show effective changes without saving or reloading.
    #[usage(long)]
    dry_run: bool,
}

#[derive(Debug, Args)]
struct TaskRemove {
    /// Task key to remove.
    #[usage(value_name = "TASK", complete = completion::tasks)]
    task: String,
    /// Do not ask for confirmation.
    #[usage(short = 'y', long)]
    yes: bool,
}

#[derive(Debug, Args)]
struct DoctorCmd {
    /// Also start the login shell to locate omp. This runs shell startup files.
    #[usage(long)]
    login_shell: bool,
    /// Send a sample macOS notification. This tests handoff, not screen display.
    #[usage(long)]
    test_notification: bool,
}

#[derive(Debug, Args)]
#[usage(arg_required_else_help)]
struct CleanupCmd {
    #[usage(subcommand)]
    command: Option<CleanupSub>,
}

#[derive(Debug, Subcommands)]
enum CleanupSub {
    /// List retained worktrees, with their age and reason.
    List,
    /// Show a run's worktree, branch, artifacts and cleanup eligibility.
    Inspect(CleanupRun),
    /// Ask the daemon to retry removal, never forcing it.
    Retry(CleanupRun),
}

#[derive(Debug, Args)]
struct CleanupRun {
    /// Run identifier from cleanup list.
    #[usage(value_name = "RUN", complete = completion::runs)]
    run: String,
}

#[derive(Debug, Args)]
struct TaskShow {
    /// Task key.
    #[usage(value_name = "TASK", complete = completion::tasks)]
    task: String,
    /// Show the source of each effective setting and prompt part.
    #[usage(long)]
    explain: bool,
}

#[derive(Debug, Args)]
struct TaskRef {
    /// Task key.
    #[usage(value_name = "TASK", complete = completion::tasks)]
    task: String,
}

#[derive(Debug, Args)]
struct RunCmd {
    /// Task key to run.
    #[usage(value_name = "TASK", complete = completion::tasks)]
    task: String,
    /// omp model for this run only; "" uses omp's own setting. Omit to keep the task's model.
    #[usage(long)]
    model: Option<String>,
    /// omp thinking level for this run only: off, minimal, low, medium, high, xhigh, max, persistent, auto;
    /// "" uses omp's own setting. Omit to keep the task's level.
    #[usage(long, complete = completion::thinking)]
    thinking: Option<String>,
    /// Start a loop using the enabled task's loop_limit. Only success queues another run.
    #[usage(long = "loop")]
    start_loop: bool,
    /// Ask the daemon if the task can be queued, without running any checks or work.
    #[usage(long)]
    dry_run: bool,
    /// Only queue the reviewed settings. Pass the guard object from --json run --dry-run.
    #[usage(long, value_name = "JSON")]
    if_guard: Option<String>,
    /// Queue at most one run for this key. Repeating the request returns the run it created,
    /// even after that run finished.
    #[usage(long, value_name = "KEY")]
    idempotency_key: Option<String>,
    /// Run only on the machine with this worker_id, waiting while it is unavailable. Omit to
    /// follow the task's `workers`.
    #[usage(long, value_name = "MACHINE")]
    worker: Option<String>,
}

#[derive(Debug, Args)]
struct ClearRunCmd {
    #[usage(flatten)]
    run: RunRef,
    /// Only after verifying the agent stopped on a worker that lost its run record.
    #[usage(long)]
    confirm_stopped: bool,
}

#[derive(Debug, Args)]
struct ResumeRunCmd {
    #[usage(flatten)]
    run: RunRef,
    /// Instruction for the agent to follow in the resumed conversation.
    #[usage(long, value_name = "TEXT")]
    message: Option<String>,
    /// Read the instruction from a file, or from standard input with "-".
    #[usage(long, value_name = "PATH", value_hint = usage_rs::ValueHint::FilePath)]
    message_file: Option<PathBuf>,
}

impl ResumeRunCmd {
    fn request(self) -> Result<Rpc> {
        let message = match (self.message, self.message_file) {
            (Some(_), Some(_)) => {
                return Err(CommandError::new(
                    ErrorCode::InvalidArguments,
                    "choose either --message or --message-file, not both",
                )
                .into());
            }
            (None, Some(path)) => Some(
                if path.as_os_str() == "-" {
                    std::io::read_to_string(std::io::stdin())
                } else {
                    std::fs::read_to_string(&path)
                }
                .wrap_err_with(|| format!("read --message-file {}", path.display()))?,
            ),
            (message, None) => message,
        };
        let (run_id, expected) = self.run.target()?;
        Ok(match message {
            Some(message) => {
                crate::model::check_resume_message(&message)?;
                Rpc::ResumeWithMessage {
                    run_id,
                    expected,
                    message,
                }
            }
            None => Rpc::Resume { run_id, expected },
        })
    }
}

#[derive(Debug, Args)]
struct RunRef {
    /// Run identifier.
    #[usage(value_name = "RUN", complete = completion::runs)]
    run: String,
    /// Only act if the daemon still observes this status.
    #[usage(long)]
    if_status: Option<String>,
    /// Only act on this segment of the run (zero before the first resume).
    #[usage(long)]
    if_segment: Option<u32>,
}

impl RunRef {
    fn target(self) -> Result<(String, Option<RunGuard>)> {
        let status = self
            .if_status
            .map(|s| {
                serde_json::from_value::<RunStatus>(Value::String(s)).map_err(|e| {
                    CommandError::new(ErrorCode::InvalidArguments, format!("--if-status: {e}"))
                })
            })
            .transpose()?;
        let expected = (status.is_some() || self.if_segment.is_some())
            .then_some(RunGuard(status, self.if_segment));
        Ok((self.run, expected))
    }
}

#[derive(Debug, Args)]
struct ShowCmd {
    /// Run identifier.
    #[usage(value_name = "RUN", complete = completion::runs)]
    run: String,
    /// Return just the chronological array of events.
    #[usage(long)]
    events_only: bool,
    /// With --events-only, most events to return: all, or 20 in a page.
    #[usage(long)]
    limit: Option<usize>,
    /// With --events-only, return a page and its continuation cursor.
    #[usage(long)]
    page: bool,
    /// With --events-only, continue a previous page.
    #[usage(long)]
    cursor: Option<String>,
    /// With --events-only, comma-separated event fields to return.
    #[usage(long)]
    fields: Option<String>,
}

#[derive(Debug, Args)]
struct WaitCmd {
    /// Run identifier.
    #[usage(value_name = "RUN", complete = completion::runs)]
    run: String,
    /// Maximum time to wait, such as 30s or 2h.
    #[usage(long, default = "30m")]
    timeout: String,
}

#[derive(Debug, Args)]
struct AttentionCmd {
    /// Include tracked runs waiting for a merge or already released.
    #[usage(long)]
    all: bool,
}

#[derive(Debug, Args)]
struct InsightsCmd {
    /// Length of the reporting period.
    #[usage(long, default = "7")]
    days: u32,
    /// Limit breakdowns to this dimension.
    #[usage(long, choices("task", "model"))]
    group_by: Option<String>,
    /// Also report the preceding period of equal length.
    #[usage(long, choices("previous"))]
    compare: Option<String>,
}

#[derive(Debug, Args)]
struct ReportCmd {
    /// Daily uses first results; weekly uses scheduled occurrences.
    #[usage(choices("daily", "weekly"))]
    period: String,
    /// Inclusive RFC 3339 start. Defaults to one day or week before --until. Maximum span: 31 days.
    #[usage(long)]
    since: Option<String>,
    /// Exclusive RFC 3339 end. Defaults to now.
    #[usage(long)]
    until: Option<String>,
}

#[derive(Debug, Args)]
struct SimulateCmd {
    /// Candidate config.toml with its own tasks/ and snippets/ directories.
    #[usage(long, value_name = "PATH", value_hint = usage_rs::ValueHint::FilePath)]
    against: PathBuf,
    /// Length of the forecast window.
    #[usage(long, default = "7d")]
    next: String,
}

#[derive(Debug, Args)]
#[usage(arg_required_else_help)]
struct FleetCmd {
    #[usage(subcommand)]
    command: Option<FleetSub>,
}

#[derive(Debug, Args)]
#[usage(arg_required_else_help)]
struct WorkerCmd {
    #[usage(subcommand)]
    command: Option<WorkerSub>,
}

#[derive(Debug, Subcommands)]
enum WorkerSub {
    /// Show the workers that execute runs for this machine, and this machine's own origin.
    Status,
    /// Exchange run states with a worker over standard input and output. Workers call this
    /// over SSH.
    Sync,
    /// Receive a run's conversation on standard input. Workers call this over SSH.
    Sessions(WorkerSessions),
}

#[derive(Debug, Args)]
struct WorkerSessions {
    /// Run the conversation belongs to.
    #[usage(value_name = "RUN")]
    run: String,
    /// Main conversation file, relative to the run directory.
    #[usage(long, value_name = "PATH")]
    transcript: PathBuf,
}

#[derive(Debug, Subcommands)]
enum FleetSub {
    /// Show machine health, capacity and outstanding actions.
    Status(FleetWatch),
    /// Keep the fleet dashboard open (Ctrl-C to exit).
    Dashboard,
    /// Show reply, recovery and review counts separately from merge waits.
    Attention(FleetWatch),
    /// Diagnose SSH, CLI, daemon and identity. Exit 1 on failure.
    Doctor(FleetWatch),
    /// Compare hourly slot forecasts and expected waits per machine.
    Schedule(FleetSchedule),
}

#[derive(Debug, Args)]
struct FleetWatch {
    /// Refresh every five seconds; --json prints one object per refresh.
    #[usage(long)]
    watch: bool,
}

#[derive(Debug, Args)]
struct FleetSchedule {
    /// How far ahead to forecast, such as 12h or 7d.
    #[usage(long, default = "24h")]
    next: String,
}

#[derive(Debug, Args)]
struct ScheduleCmd {
    /// How far ahead to look, such as 24h or 7d.
    #[usage(long, default = "24h")]
    next: String,
    /// Aggregate occurrences by local clock hour or day.
    #[usage(long, choices("hour", "day"))]
    group_by: Option<String>,
    /// Estimate slot and resource use, including checks that stopped before omp.
    #[usage(long)]
    estimate_load: bool,
    /// With --json, emit only the machine identity and hourly forecast totals.
    #[usage(long)]
    worker: bool,
}

#[derive(Debug, Args)]
struct StatusCmd {
    /// With --json, emit only machine identity, aggregate counts and health flags.
    #[usage(long)]
    worker: bool,
    /// With --json --worker, stream one JSON line every five seconds.
    #[usage(long)]
    watch: bool,
    /// With --json --worker, also name the running tasks and how long they have run.
    #[usage(long)]
    tasks: bool,
}

#[derive(Debug, Args)]
struct ListCmd {
    /// Search, filter and sort in Tern.
    #[usage(short = 'i', long)]
    interactive: bool,
    /// Omit prompts; include next scheduled run, polling interval and last status.
    #[usage(long)]
    summary: bool,
    /// Comma-separated task fields, including next_run, has_schedule,
    /// poll_interval_secs, last_status and freshness.
    #[usage(long)]
    fields: Option<String>,
}

#[derive(Debug, Args)]
struct HistoryCmd {
    /// Open run details by selecting a row in Tern.
    #[usage(short = 'i', long)]
    interactive: bool,
    /// Restrict history to one task.
    #[usage(value_name = "TASK", complete = completion::tasks)]
    task: Option<String>,
    /// Most runs to list.
    #[usage(long, default = "20")]
    limit: usize,
    /// Inclusive start, an RFC 3339 timestamp or duration ago, such as 7d.
    #[usage(long)]
    since: Option<String>,
    /// Exclusive end, an RFC 3339 timestamp or duration ago.
    #[usage(long)]
    until: Option<String>,
    /// Timestamp to filter by. First result is stable across resumes.
    #[usage(long, choices("created_at", "finished_at", "first_result_at"))]
    time_field: Option<String>,
    /// Comma-separated run statuses.
    #[usage(long)]
    status: Option<String>,
    /// Filter by event kind, e.g. poll_queued, preflight_unchanged or start_deadline_exceeded.
    #[usage(long)]
    reason: Option<String>,
    /// Only runs that started the agent.
    #[usage(long)]
    agent_started: bool,
    /// Only runs that need human action.
    #[usage(long)]
    needs_action: bool,
    /// Fetch all matching runs in bounded pages, ignoring --limit.
    #[usage(long)]
    all: bool,
    /// Return a page and its continuation cursor.
    #[usage(long)]
    page: bool,
    /// Continue a previous page.
    #[usage(long)]
    cursor: Option<String>,
    /// Comma-separated run fields to return, e.g. id,task_id,manual,polled.
    #[usage(long)]
    fields: Option<String>,
}

#[derive(Debug, Args)]
#[usage(arg_required_else_help)]
struct DaemonCmd {
    #[usage(subcommand)]
    command: Option<DaemonSub>,
}

#[derive(Debug, Subcommands)]
enum DaemonSub {
    /// Run the scheduler daemon in the foreground.
    ///
    /// This is what the LaunchAgent executes; stop it with SIGINT or
    /// `reveil daemon stop` from another shell.
    Run,
    /// Report whether the daemon is running and its scheduler status.
    Status,
    /// Ask the daemon to shut down.
    Stop,
    /// Resume global dispatch, or just the affected task or repository.
    /// Fix the cause first. This does not replay missed occurrences.
    Resume(ResumeCmd),
}

#[derive(Debug, Args)]
struct ResumeCmd {
    /// Resume only the named task.
    #[usage(long, value_name = "TASK", complete = completion::tasks)]
    task: Option<String>,
    /// Resume only the configured repository path shown in status.
    #[usage(long, value_name = "PATH", value_hint = usage_rs::ValueHint::DirPath)]
    repo: Option<PathBuf>,
}

#[derive(Debug, Args)]
#[usage(arg_required_else_help)]
struct LockCmd {
    #[usage(subcommand)]
    command: Option<LockSub>,
}

#[derive(Debug, Subcommands)]
enum LockSub {
    /// Take a lock for a running run, optionally waiting for it.
    ///
    /// Exits 0 once the run holds the lock (also when it already did) and 3
    /// when the wait ends while another run still holds it.
    Acquire(LockAcquire),
    /// Return a lock held by a run.
    Release(LockRelease),
    /// List held locks.
    List,
}

#[derive(Debug, Args)]
#[usage(arg_required_else_help)]
struct ClaimCmd {
    #[usage(subcommand)]
    command: Option<ClaimSub>,
}

#[derive(Debug, Subcommands)]
enum ClaimSub {
    /// Claim an item for an active run before changing it. Never waits.
    ///
    /// Exits 0 once the run has the claim (also when it already did) and 3
    /// when another run has it or there is nothing to take over.
    Acquire(ClaimAcquire),
    /// Give an item back after undoing the changes to it. Only `success`
    /// releases it automatically, not `no_changes`.
    Release(ClaimRelease),
    /// List claims, also those of runs that are over.
    List(ClaimList),
}

#[derive(Debug, Args)]
struct ClaimAcquire {
    /// Item, e.g. "issue:PRC-12". Every task must write it the same way.
    #[usage(value_name = "ITEM", complete = completion::claim_keys)]
    key: String,
    /// Run that claims the item; it must be starting or working.
    #[usage(long, value_name = "RUN", complete = completion::runs)]
    run: String,
    /// What a later run needs to undo or continue the work, like the item's
    /// state before any change. The first note of a claim stays.
    #[usage(long, value_name = "TEXT")]
    note: Option<String>,
    /// Take the item over from this run, which left it behind. Fails if the
    /// run no longer has the claim. Keeps its note unless --note is given.
    #[usage(long, value_name = "OLD_RUN", complete = completion::claim_holders)]
    take_over: Option<String>,
}

#[derive(Debug, Args)]
struct ClaimRelease {
    /// Item to give back.
    #[usage(value_name = "ITEM", complete = completion::claim_keys)]
    key: String,
    /// Run that has the claim.
    #[usage(long, value_name = "RUN", complete = completion::claim_holders)]
    run: Option<String>,
    /// Release the claim whoever has it.
    #[usage(long)]
    force: bool,
}

#[derive(Debug, Args)]
struct ClaimList {
    /// Only items that a run left behind.
    #[usage(long)]
    abandoned: bool,
}

#[derive(Debug, Args)]
struct LockAcquire {
    /// Lock name, e.g. "ui-verify".
    #[usage(value_name = "NAME", complete = completion::lock_names)]
    name: String,
    /// Run that takes the lock; it must be starting or working.
    #[usage(long, value_name = "RUN", complete = completion::runs)]
    run: String,
    /// How long to wait for another holder, like "30m"; omit to try once.
    #[usage(long, value_name = "DURATION")]
    wait: Option<String>,
}

#[derive(Debug, Args)]
struct LockRelease {
    /// Lock name.
    #[usage(value_name = "NAME", complete = completion::lock_names)]
    name: String,
    /// Run that holds the lock.
    #[usage(long, value_name = "RUN", complete = completion::lock_holders)]
    run: Option<String>,
    /// Release the lock whoever holds it.
    #[usage(long)]
    force: bool,
}

#[derive(Debug, Args)]
#[usage(arg_required_else_help)]
struct ServiceCmd {
    #[usage(subcommand)]
    command: Option<ServiceSub>,
}

#[derive(Debug, Subcommands)]
enum ServiceSub {
    /// Install or update the user LaunchAgent and verify daemon readiness.
    ///
    /// An unchanged, healthy service is not restarted. A stopped service
    /// is started again. Run this from the installed reveil binary.
    Install,
    /// Show registration, launchd and managed daemon status without changes.
    Status,
    /// Refresh the user LaunchAgent and deliberately restart the scheduler.
    ///
    /// Running agents and their work are preserved.
    Restart,
    /// Stop and unregister the user LaunchAgent, keeping config and run data.
    ///
    /// Running agents and their work are preserved.
    Uninstall,
}

#[derive(Debug, Args)]
struct CompletionCmd {
    /// Shell to generate completions for.
    #[usage(choices("bash", "elvish", "fish", "nu", "powershell", "zsh"))]
    shell: String,
}

/// Parse argv and dispatch the selected command.
pub async fn run() -> Result<()> {
    // The launch guard refuses every command line but the permitted one, so
    // it reads its arguments itself: a parser's own rejection would end the
    // start without the guard's exit code and record.
    match std::env::args_os()
        .nth(1)
        .as_deref()
        .and_then(|s| s.to_str())
    {
        Some("launch") => crate::launch::guard(std::env::args_os().skip(1).collect()),
        Some("__complete_word__") => {
            if let Some(answer) =
                completion::answer(&std::env::args_os().skip(1).collect::<Vec<_>>())
            {
                out!("{answer}");
                return Ok(());
            }
        }
        _ => {}
    }
    let args = std::env::args_os().skip(1).collect::<Vec<_>>();
    let cli = match Cli::embedded_outcome(&args) {
        usage_rs::embedded::Outcome::Parsed(cli) => cli,
        usage_rs::embedded::Outcome::Exit(exit) => {
            if exit.stderr
                && args
                    .iter()
                    .take_while(|s| *s != "--")
                    .any(|s| s == "--json")
            {
                json_error(
                    CommandError::new(ErrorCode::InvalidArguments, exit.text.trim()),
                    exit.code,
                );
            }
            if exit.stderr {
                eprint!("{}", exit.text);
            } else {
                out!("{}", exit.text);
            }
            std::process::exit(exit.code);
        }
    };
    let json = cli.json;
    let worker = matches!(&cli.command, Some(Commands::Status(cmd)) if cmd.worker)
        || matches!(&cli.command, Some(Commands::Schedule(cmd)) if cmd.worker);
    if let Err(error) = execute(cli).await {
        // A fleet reader may be on another machine. IPC errors can contain
        // local paths or arbitrary daemon messages, even before the first row.
        if worker && json {
            json_error(
                CommandError::new(ErrorCode::CommandFailed, "worker_status_unavailable"),
                1,
            );
        }
        let timed_out = error
            .downcast_ref::<CommandError>()
            .is_some_and(|e| matches!(e.code, ErrorCode::WaitTimeout));
        if json {
            json_error(
                CommandError::from_report(error, ErrorCode::CommandFailed),
                if timed_out { 124 } else { 1 },
            );
        }
        if timed_out {
            eprintln!("reveil: {error:#}");
            std::process::exit(124)
        }
        return Err(error);
    }
    Ok(())
}

fn json_error(error: CommandError, exit: i32) -> ! {
    outln!("{}", json!({"error": error}));
    std::process::exit(exit)
}

fn config_error(e: eyre::Report) -> CommandError {
    CommandError::from_report(e, ErrorCode::ConfigInvalid)
}

impl Commands {
    /// Whether the origin of a lent run answers this command, not the daemon
    /// of the machine that executes the run.
    fn belongs_to(&self, origin: &crate::ssh::Origin) -> bool {
        let shared = |name: &String| origin.shared_locks.contains(name);
        match self {
            Self::History(_) | Self::Show(_) | Self::Insights(_) | Self::Report(_) => true,
            Self::Task(TaskCmd {
                command: Some(TaskSub::Memory(_) | TaskSub::Hold(_) | TaskSub::FollowUp(_)),
            }) => true,
            Self::Claim(_) => true,
            Self::Lock(LockCmd { command: Some(sub) }) => match sub {
                LockSub::Acquire(lock) => shared(&lock.name),
                LockSub::Release(lock) => shared(&lock.name),
                LockSub::List => false,
            },
            _ => false,
        }
    }
}

async fn execute(cli: Cli) -> Result<()> {
    let json = cli.json;
    // The agent of a lent run asks about its task where the task lives.
    if let Some(command) = &cli.command
        && (matches!(command, Commands::Claim(_) | Commands::Lock(_))
            || (cli.config.is_none() && cli.state_dir.is_none()))
        && let Some(origin) = crate::ssh::Origin::current()?
        && command.belongs_to(&origin)
    {
        // A local path must neither select a different lock database nor
        // travel to the origin. Environment defaults are not part of argv.
        let mut args = std::env::args_os().skip(1);
        let mut options = true;
        let mut forwarded = Vec::new();
        while let Some(word) = args.next() {
            if options {
                if word == "--config" || word == "--state-dir" {
                    args.next();
                    continue;
                }
                if word.as_encoded_bytes().starts_with(b"--config=")
                    || word.as_encoded_bytes().starts_with(b"--state-dir=")
                {
                    continue;
                }
                options = word != "--";
            }
            forwarded.push(word.into_string().map_err(|_| {
                CommandError::new(ErrorCode::InvalidArguments, "SSH requires UTF-8 arguments")
            })?);
        }
        return origin.forward(forwarded.into_iter()).await;
    }
    let paths = Paths::new(cli.config, cli.state_dir).wrap_err("resolve configuration paths")?;
    match cli.command {
        // arg_required_else_help already printed help.
        None => Ok(()),
        Some(Commands::Ui) => {
            if json {
                bail!(
                    "`ui` requires an interactive Tern session; use --json status or --json task list"
                );
            }
            tern::dashboard::open(&paths, tern::dashboard::Start::Overview).await
        }
        Some(Commands::Config(command)) => config_command(command, &paths, json).await,
        Some(Commands::Task(command)) => task_command(command, &paths, json).await,
        Some(Commands::Run(command)) => run_command(command, &paths, json).await,
        Some(Commands::Worker(command)) => match command.command {
            None => Ok(()),
            Some(WorkerSub::Status) => worker::status(&paths, json).await,
            Some(WorkerSub::Sync) => worker::sync(&paths).await,
            Some(WorkerSub::Sessions(cmd)) => {
                worker::sessions(&paths, &cmd.run, cmd.transcript).await
            }
        },
        Some(Commands::Resume(command)) => dispatch(&paths, command.request()?, json).await,
        Some(Commands::Interrupt(command)) => {
            let (run_id, expected) = command.target()?;
            dispatch(&paths, Rpc::Interrupt { run_id, expected }, json).await
        }
        Some(Commands::Clear(command)) => {
            let (run_id, expected) = command.run.target()?;
            let request = if command.confirm_stopped {
                Rpc::ConfirmStopped { run_id, expected }
            } else {
                Rpc::Clear { run_id, expected }
            };
            dispatch(&paths, request, json).await
        }
        Some(Commands::Wait(command)) => reports::wait(&paths, command, json).await,
        Some(Commands::Attention(cmd)) => report(json, reports::attention(&paths, cmd.all).await?),
        Some(Commands::Insights(cmd)) => report(
            json,
            tern::insights::report_json(
                &paths,
                cmd.days,
                cmd.group_by.as_deref(),
                cmd.compare.is_some(),
            )?,
        ),
        Some(Commands::Report(cmd)) => {
            let value = periodic::build(
                &paths,
                &cmd.period,
                cmd.since.as_deref(),
                cmd.until.as_deref(),
            )
            .await?;
            emit(json, &value, || out!("{}", periodic::markdown(&value)))
        }
        Some(Commands::Simulate(cmd)) => report(
            json,
            tern::upcoming::simulate(&paths, &cmd.against, &cmd.next)?,
        ),
        Some(Commands::Fleet(cmd)) => match cmd.command {
            Some(command) => fleet::run(&paths, command, json).await,
            None => Ok(()),
        },
        Some(Commands::Schedule(cmd)) if cmd.worker => {
            if !json || cmd.estimate_load || cmd.group_by.is_some() {
                bail!("schedule --worker requires --json and only accepts --next");
            }
            let snapshot = fleet::local_snapshot(&paths, Some(&cmd.next), false).await?;
            outln!("{snapshot}");
            Ok(())
        }
        Some(Commands::Schedule(cmd)) => report(
            json,
            tern::upcoming::schedule_json(
                &paths,
                &cmd.next,
                cmd.group_by.as_deref(),
                cmd.estimate_load,
            )?,
        ),
        Some(Commands::Doctor(cmd)) => {
            let report = crate::doctor::run(&paths, cmd.login_shell, cmd.test_notification).await?;
            if json {
                outln!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                outln!("{report}");
            }
            if report.failed() {
                std::process::exit(1);
            }
            Ok(())
        }
        Some(Commands::Status(cmd)) => {
            if cmd.watch && !cmd.worker {
                bail!("status --watch requires --worker");
            }
            if cmd.tasks && !cmd.worker {
                bail!("status --tasks requires --worker");
            }
            if cmd.worker {
                if !json {
                    bail!("status --worker requires --json");
                }
                loop {
                    let snapshot = fleet::local_snapshot(&paths, None, cmd.tasks).await?;
                    outln!("{snapshot}");
                    if !cmd.watch || STDOUT_CLOSED.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                }
            }
            let result = ipc::call(&paths, crate::model::Command::Status).await?;
            tern::emit(json, &result, tern::status)
        }
        Some(Commands::Cleanup(cmd)) => match cmd.command {
            None => Ok(()),
            Some(CleanupSub::Retry(cmd)) => {
                dispatch(&paths, Rpc::CleanupRetry { run_id: cmd.run }, json).await
            }
            Some(CleanupSub::Inspect(cmd)) => {
                let item = cleanup_inventory(&paths, Some(&cmd.run)).await?;
                emit(json, &item, || {
                    if let Some(map) = item.as_object() {
                        print_object(map);
                    }
                })
            }
            Some(CleanupSub::List) => {
                let items = cleanup_inventory(&paths, None).await?;
                emit(json, &items, || {
                    let rows = items
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|row| {
                            let age = row["age_seconds"]
                                .as_u64()
                                .map(|s| {
                                    humantime::format_duration(std::time::Duration::from_secs(s))
                                        .to_string()
                                })
                                .unwrap_or_else(|| "-".into());
                            vec![
                                field(row, "id"),
                                field(row, "task_id"),
                                age,
                                field(row, "branch"),
                                field(row, "worktree"),
                                field(row, "reason"),
                                field(row, "pull_requests"),
                            ]
                        })
                        .collect::<Vec<_>>();
                    if rows.is_empty() {
                        outln!("no retained worktrees");
                    } else {
                        print_table(
                            &["ID", "TASK", "AGE", "BRANCH", "WORKTREE", "REASON", "PR"],
                            &rows,
                            "",
                        );
                    }
                })
            }
        },
        Some(Commands::History(command)) => history(command, &paths, json).await,
        Some(Commands::Show(command)) => show(command, &paths, json).await,
        Some(Commands::Daemon(command)) => daemon_command(command, paths, json).await,
        Some(Commands::Service(command)) => service_command(command, &paths, json).await,
        Some(Commands::Lock(command)) => lock_command(command, &paths, json).await,
        Some(Commands::Claim(command)) => claim_command(command, &paths, json).await,
        Some(Commands::Completion(command)) => {
            let shell = usage_rs::complete::Shell::from_name(&command.shell)
                .ok_or_else(|| eyre!("unsupported shell {}", command.shell))?;
            let script = Cli::completion_script(shell);
            emit(
                json,
                &json!({"shell": shell.as_str(), "script": &script}),
                || out!("{script}"),
            )
        }
    }
}

/// Exit status of `lock acquire` when the wait ends without the lock, and of
/// `claim acquire` when the run does not get the claim.
const LOCK_BUSY_EXIT: i32 = 3;

/// Delay between attempts while waiting for a lock.
const LOCK_POLL: std::time::Duration = std::time::Duration::from_secs(5);

async fn lock_command(command: LockCmd, paths: &Paths, json: bool) -> Result<()> {
    match command.command {
        None => Ok(()),
        Some(LockSub::Acquire(acquire)) => {
            let wait = acquire
                .wait
                .as_deref()
                .map(humantime::parse_duration)
                .transpose()
                .wrap_err("--wait must be a duration like 30m")?
                .unwrap_or_default();
            let deadline = tokio::time::Instant::now() + wait;
            loop {
                let result = ipc::call(
                    paths,
                    crate::model::Command::LockAcquire {
                        name: acquire.name.clone(),
                        run_id: acquire.run.clone(),
                    },
                )
                .await?;
                if result["acquired"].as_bool() == Some(true) {
                    return emit(json, &result, || {
                        outln!("run {} holds lock {}", acquire.run, acquire.name)
                    });
                }
                if tokio::time::Instant::now() + LOCK_POLL > deadline {
                    emit(json, &result, || {
                        eprintln!(
                            "reveil: lock {} is held by run {}",
                            acquire.name,
                            result["lock"]["run_id"].as_str().unwrap_or("?")
                        )
                    })?;
                    std::process::exit(LOCK_BUSY_EXIT);
                }
                tokio::time::sleep(LOCK_POLL).await;
            }
        }
        Some(LockSub::Release(release)) => {
            if release.run.is_none() && !release.force {
                bail!("pass --run RUN to release a run's lock, or --force");
            }
            let result = ipc::call(
                paths,
                crate::model::Command::LockRelease {
                    name: release.name.clone(),
                    run_id: release.run,
                    force: release.force,
                },
            )
            .await?;
            emit(json, &result, || {
                if result["released"].as_bool() == Some(true) {
                    outln!("released lock {}", release.name)
                } else {
                    outln!("lock {} was not held", release.name)
                }
            })
        }
        Some(LockSub::List) => {
            let result = ipc::call(paths, crate::model::Command::LockList).await?;
            emit(json, &result, || {
                let locks = result["locks"].as_array().cloned().unwrap_or_default();
                if locks.is_empty() {
                    outln!("no locks held");
                    return;
                }
                let rows = locks
                    .iter()
                    .map(|lock| {
                        ["name", "run_id", "acquired_at"]
                            .iter()
                            .map(|key| field(lock, key))
                            .collect()
                    })
                    .collect::<Vec<_>>();
                print_table(&["NAME", "RUN", "ACQUIRED"], &rows, "");
            })
        }
    }
}

async fn claim_command(command: ClaimCmd, paths: &Paths, json: bool) -> Result<()> {
    match command.command {
        None => Ok(()),
        Some(ClaimSub::Acquire(acquire)) => {
            let result = ipc::call(
                paths,
                crate::model::Command::ClaimAcquire {
                    key: acquire.key.clone(),
                    run_id: acquire.run.clone(),
                    note: acquire.note,
                    take_over: acquire.take_over,
                },
            )
            .await?;
            if result["acquired"] == true {
                return emit(json, &result, || {
                    outln!("run {} has claimed {}", acquire.run, acquire.key);
                    if let Some(from) = result["taken_from"].as_str() {
                        outln!("taken over from run {from}");
                    }
                    if let Some(note) = result["claim"]["note"].as_str() {
                        outln!("note: {note}");
                    }
                });
            }
            emit(json, &result, || {
                let claim = &result["claim"];
                if claim.is_null() {
                    eprintln!(
                        "reveil: {} is not claimed; nothing to take over",
                        acquire.key
                    );
                    return;
                }
                eprintln!(
                    "reveil: {} is claimed by run {} ({}){}",
                    acquire.key,
                    field(claim, "run_id"),
                    field(claim, "task_id"),
                    if claim["abandoned"] == true {
                        ", which is over; check the item, then pass --take-over with that run"
                    } else {
                        ""
                    }
                )
            })?;
            std::process::exit(LOCK_BUSY_EXIT);
        }
        Some(ClaimSub::Release(release)) => {
            if release.run.is_none() && !release.force {
                bail!("pass --run RUN to release a run's claim, or --force");
            }
            let result = ipc::call(
                paths,
                crate::model::Command::ClaimRelease {
                    key: release.key.clone(),
                    run_id: release.run,
                    force: release.force,
                },
            )
            .await?;
            emit(json, &result, || {
                if result["released"] == true {
                    outln!("released {}", release.key)
                } else {
                    outln!("{} was not claimed", release.key)
                }
            })
        }
        Some(ClaimSub::List(list)) => {
            let result = ipc::call(paths, crate::model::Command::ClaimList).await?;
            let claims: Vec<Value> = result["claims"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|claim| !list.abandoned || claim["abandoned"] == true)
                .cloned()
                .collect();
            let result = json!({"claims": claims});
            emit(json, &result, || {
                if claims.is_empty() {
                    outln!("no claims");
                    return;
                }
                let rows = claims
                    .iter()
                    .map(|claim| {
                        let state = if claim["abandoned"] == true {
                            "abandoned"
                        } else {
                            "held"
                        };
                        vec![
                            field(claim, "key"),
                            state.into(),
                            field(claim, "task_id"),
                            field(claim, "run_id"),
                            field(claim, "claimed_at"),
                        ]
                    })
                    .collect::<Vec<_>>();
                print_table(&["ITEM", "STATE", "TASK", "RUN", "CLAIMED"], &rows, "");
            })
        }
    }
}

async fn run_command(command: RunCmd, paths: &Paths, json: bool) -> Result<()> {
    let RunCmd {
        task: task_id,
        model,
        thinking,
        dry_run,
        start_loop,
        if_guard,
        idempotency_key,
        worker,
    } = command;
    if dry_run && (if_guard.is_some() || idempotency_key.is_some()) {
        return Err(CommandError::new(
            ErrorCode::InvalidArguments,
            "--dry-run cannot be combined with --if-guard or --idempotency-key",
        )
        .into());
    }
    let expected = if_guard
        .map(|raw| {
            serde_json::from_str::<ManualGuard>(&raw).map_err(|error| {
                CommandError::new(ErrorCode::InvalidArguments, format!("--if-guard: {error}"))
            })
        })
        .transpose()?;
    if !dry_run && (start_loop || idempotency_key.is_some() || worker.is_some()) {
        // The daemon resolves an omitted flag itself: a preview would fail
        // while the run of an earlier attempt still locks the task.
        let choice = ModelSettings { model, thinking };
        let request = match (start_loop, worker, idempotency_key) {
            (true, worker, key) => Rpc::RunLoop {
                task_id,
                choice,
                guard: expected,
                worker,
                key,
            },
            (false, Some(worker), key) => Rpc::RunOn {
                worker,
                task_id,
                choice,
                guard: expected,
                key,
            },
            (false, None, Some(key)) => Rpc::RunOnce {
                key,
                task_id,
                choice,
                guard: expected,
            },
            (false, None, None) => unreachable!("one of them is given"),
        };
        let run = ipc::call(paths, request).await?;
        return emit(json, &run, || {
            print_value(&run);
            if run["replayed"] == true {
                outln!("replayed: true (this key already created the run)");
            }
        });
    }
    if !dry_run && model.is_none() && thinking.is_none() {
        let request = match expected {
            Some(guard) => Rpc::RunIfCurrent { task_id, guard },
            None => Rpc::Run { task_id },
        };
        return dispatch(paths, request, json).await;
    }

    // One-off settings replace both task values, so an omitted flag needs the
    // task's current one. The guard refuses the run if that changes meanwhile.
    let request = if start_loop {
        Rpc::RunLoopPreview {
            task_id: task_id.clone(),
        }
    } else {
        Rpc::RunPreview {
            task_id: task_id.clone(),
        }
    };
    let mut preview = ipc::call(paths, request).await?;
    let saved = ModelSettings {
        model: preview["model"].as_str().map(str::to_owned),
        thinking: preview["thinking"].as_str().map(str::to_owned),
    };
    let settings = saved.for_one_run(model, thinking);
    settings.validate(saved.model.as_deref())?;
    if dry_run {
        preview["model"] = json!(settings.model);
        preview["thinking"] = json!(settings.thinking);
        if let Some(worker) = worker {
            let known = preview["workers"].as_array().is_some_and(|workers| {
                workers.iter().any(|choice| choice["id"] == worker.as_str())
            });
            if !known {
                return Err(CommandError::new(
                    ErrorCode::InvalidArguments,
                    format!("this task cannot run on machine {worker}"),
                )
                .into());
            }
            preview["requested_worker"] = json!(worker);
        }
        return emit(json, &preview, || {
            print_value(&preview);
            // Generic output drops nulls, which here mean omp decides.
            for field in ["model", "thinking"] {
                if preview[field].is_null() {
                    outln!("{field}: omp default");
                }
            }
        });
    }
    let guard: ManualGuard = serde_json::from_value(preview["guard"].take())
        .wrap_err("the daemon did not return a run guard")?;
    if let Some(expected) = expected {
        expected.check(&guard)?;
    }
    // Results of a one-off run are kept out of later comparisons; asking for
    // the task's own values is an ordinary manual run.
    let request = if settings == saved {
        Rpc::RunIfCurrent { task_id, guard }
    } else {
        Rpc::RunWithSettings {
            task_id,
            guard,
            settings,
        }
    };
    dispatch(paths, request, json).await
}

/// Send one daemon command and print its result; never starts the daemon.
async fn dispatch(paths: &Paths, command: crate::model::Command, json: bool) -> Result<()> {
    report(json, ipc::call(paths, command).await?)
}

fn report(json: bool, result: Value) -> Result<()> {
    emit(json, &result, || print_value(&result))
}

fn report_preview(json: bool, result: Value) -> Result<()> {
    emit(json, &result, || {
        print_value(&result);
        if result["lost_context"].is_null() {
            outln!("lost_context: unavailable (cannot read current task state)");
        }
    })
}

async fn config_command(command: ConfigCmd, paths: &Paths, json: bool) -> Result<()> {
    match command.command {
        None => Ok(()),
        Some(ConfigSub::Init) => {
            config::initialize(&paths.config)
                .wrap_err_with(|| format!("initialize {}", paths.config.display()))?;
            emit(
                json,
                &json!({"path": paths.config.display().to_string(), "saved": true, "reload": "not_requested"}),
                || outln!("created {}", paths.config.display()),
            )
        }
        Some(ConfigSub::Diff(cmd)) => report_preview(
            json,
            preview::diff(paths, &cmd.against).map_err(config_error)?,
        ),
        Some(ConfigSub::Affected(cmd)) => report(
            json,
            preview::affected(paths, &cmd.snippet).map_err(config_error)?,
        ),
        Some(ConfigSub::Check) => {
            let config = config::load(&paths.config)
                .wrap_err_with(|| format!("invalid config {}", paths.config.display()))
                .map_err(config_error)?;
            let files = config::task_files(&paths.config)?.len();
            emit(json, &config_json(&config, paths), || {
                let files = if files == 0 {
                    String::new()
                } else {
                    format!("; {} task file{}", files, plural(files))
                };
                outln!(
                    "{}: valid ({} task{}{files})",
                    paths.config.display(),
                    config.tasks.len(),
                    plural(config.tasks.len())
                )
            })
        }
        Some(ConfigSub::Show) => {
            let text = std::fs::read_to_string(&paths.config).wrap_err_with(|| {
                format!(
                    "cannot read config {}; create one with `reveil config init`",
                    paths.config.display()
                )
            })?;
            if json {
                let config = config::load(&paths.config)
                    .wrap_err_with(|| format!("invalid config {}", paths.config.display()))
                    .map_err(config_error)?;
                outln!(
                    "{}",
                    serde_json::to_string_pretty(&config_json(&config, paths))?
                );
            } else {
                out!("{text}");
                if !text.ends_with('\n') {
                    outln!();
                }
                for file in config::task_files(&paths.config)?
                    .into_iter()
                    .chain(config::snippet_files(&paths.config)?)
                {
                    let text = std::fs::read_to_string(&file)
                        .wrap_err_with(|| format!("cannot read {}", file.display()))?;
                    outln!();
                    outln!("# ==> {} <==", source_label(paths, &file));
                    out!("{text}");
                    if !text.ends_with('\n') {
                        outln!();
                    }
                }
            }
            Ok(())
        }
        Some(ConfigSub::Set(set)) => {
            require_config(paths)?;
            let ConfigSet {
                scope,
                field,
                value,
            } = set;
            config::set_value(&paths.config, &scope, None, &field, &value)
                .wrap_err_with(|| format!("cannot set {scope}.{field}"))
                .map_err(config_error)?;
            saved(
                paths,
                json,
                json!({"scope": &scope, "field": &field, "value": &value}),
                || outln!("set {scope}.{field} in {}", paths.config.display()),
            )
            .await
        }
        Some(ConfigSub::Edit) => {
            require_config(paths)?;
            let editor = editor_command()?;
            let status = Process::new(&editor[0])
                .args(&editor[1..])
                .arg(&paths.config)
                .status()
                .wrap_err_with(|| format!("cannot launch editor {}", editor.join(" ")))?;
            if !status.success() {
                bail!("editor {} exited with {status}", editor.join(" "));
            }
            match config::load(&paths.config) {
                Ok(_) => saved(paths, json, json!({"path": paths.config}), || {}).await,
                Err(error) if json => {
                    let error = CommandError::from_report(error, ErrorCode::ConfigInvalid);
                    outln!(
                        "{}",
                        json!({"error": error, "saved": true, "reload": "not_requested"})
                    );
                    std::process::exit(1);
                }
                Err(error) => {
                    eprintln!(
                        "reveil: config is now invalid: {error:#}\nreveil: fix it with `reveil config edit`"
                    );
                    Ok(())
                }
            }
        }
    }
}

/// Mutations need a config file; missing means "init first", not an error
/// deep inside the config editor.
fn require_config(paths: &Paths) -> Result<()> {
    if !paths.config.try_exists()? {
        return Err(CommandError::new(
            ErrorCode::ConfigInvalid,
            format!(
                "no config file at {}; create one with `reveil config init`",
                paths.config.display()
            ),
        )
        .into());
    }
    Ok(())
}

async fn task_command(command: TaskCmd, paths: &Paths, json: bool) -> Result<()> {
    match command.command {
        None => Ok(()),
        Some(TaskSub::List(cmd)) if cmd.summary || cmd.fields.is_some() => {
            if cmd.interactive && !json {
                bail!("--summary and --fields cannot be used in interactive mode")
            }
            report(json, reports::tasks(paths, cmd)?)
        }
        Some(TaskSub::List(cmd)) if cmd.interactive && !json => {
            tern::dashboard::open(paths, tern::dashboard::Start::Tasks).await
        }
        Some(TaskSub::List(_)) => task_list(paths, json),
        Some(TaskSub::Check(TaskRef { task })) => report(json, check_task(paths, &task).await?),
        Some(TaskSub::Show(cmd)) if cmd.explain => explain::show(paths, &cmd.task, json),
        Some(TaskSub::Show(cmd)) => {
            let value = tern::detail::load(paths, &cmd.task).await?;
            if !json && let Some(session) = tern::connect()? {
                return tern::render(session, tern::detail::view(&value, None));
            }
            emit(json, &value, || {
                print_value(&value["task"]);
                let next = field(&value["next_run"], "label");
                if value["task"]["poll_interval_secs"].is_number()
                    && value["task"]["rrule"].is_string()
                {
                    outln!("next scheduled run: {next}");
                } else {
                    outln!("next run: {next}");
                }
                if let Some(error) = value["polling_error"].as_str() {
                    outln!("Polling unavailable: {error}");
                } else if value["polling"].is_object() {
                    print_polling(&value["polling"]);
                }
                if let Some(error) = value["freshness_error"].as_str() {
                    outln!("Freshness unavailable: {error}");
                } else {
                    for (name, detail) in
                        tern::freshness::lines(&value["freshness"], chrono::Utc::now())
                    {
                        outln!("{name}: {detail}");
                    }
                }
                if let Some(error) = value["task_state_error"].as_str() {
                    outln!("Task memory, held pull request and follow-ups unavailable: {error}");
                } else {
                    if let Some(error) = value["memory_error"].as_str() {
                        outln!("Task memory unavailable: {error}");
                    } else {
                        print_task_memory(&value["memory"]);
                    }
                    if let Some(error) = value["hold_error"].as_str() {
                        outln!("Held pull request unavailable: {error}");
                    } else {
                        print_task_hold(&value["hold"]);
                    }
                    if let Some(error) = value["follow_ups_error"].as_str() {
                        outln!("Follow-ups unavailable: {error}");
                    } else {
                        print_follow_ups(&value["follow_ups"]);
                    }
                }
                if let Some(error) = value["history_error"].as_str() {
                    outln!("History unavailable: {error}");
                } else {
                    outln!("Recent runs:");
                    print_value(&value["history"]);
                }
            })
        }
        Some(TaskSub::Add(add)) => {
            require_config(paths)?;
            let id = add.id;
            let mut fields = BTreeMap::from([("prompt".to_string(), add.prompt)]);
            for (key, value) in [
                ("rrule", add.rrule),
                ("dtstart", add.dtstart),
                ("poll_interval", add.poll_interval),
                ("probe", add.probe),
                ("preflight", add.preflight),
                ("description", add.description),
                ("repo", add.repo.map(|p| p.to_string_lossy().into_owned())),
                ("base_branch", add.base_branch),
                ("base_remote", add.base_remote),
                ("timezone", add.timezone),
                ("timeout", add.timeout),
                ("model", add.model),
                ("thinking", add.thinking),
            ] {
                if let Some(value) = value {
                    fields.insert(key.to_string(), value);
                }
            }
            config::add_task(&paths.config, &id, &fields, add.file.as_deref())
                .wrap_err_with(|| format!("cannot add task {id}"))
                .map_err(config_error)?;
            let file = source_label(paths, &config::task_file(&paths.config, &id)?);
            saved(
                paths, json,
                json!({"task": &id, "enabled": false, "file": &file}),
                || {
                    outln!(
                        "added task {id} to {file} (disabled; enable with `reveil task enable {id}`)"
                    )
                },
            ).await
        }
        Some(TaskSub::Set(set)) => {
            require_config(paths)?;
            let TaskSet {
                task,
                field,
                value,
                more,
                dry_run,
            } = set;
            let (pairs, rest) = more.as_chunks::<2>();
            if let [field] = rest {
                return Err(CommandError::new(
                    ErrorCode::InvalidArguments,
                    format!("field '{field}' has no value; pass FIELD VALUE pairs"),
                )
                .into());
            }
            let changes: Vec<_> = std::iter::once((field.as_str(), value.as_str()))
                .chain(
                    pairs
                        .iter()
                        .map(|[field, value]| (field.as_str(), value.as_str())),
                )
                .collect();
            if dry_run {
                return report_preview(
                    json,
                    preview::set(paths, &task, &changes).map_err(config_error)?,
                );
            }
            let fields = preview::field_names(&changes);
            config::set_values(&paths.config, "task", Some(&task), &changes)
                .wrap_err_with(|| format!("cannot set {fields} on task {task}"))
                .map_err(config_error)?;
            saved(paths, json, preview::set_detail(&task, &changes), || {
                outln!("set {fields} on task {task}")
            })
            .await
        }
        Some(TaskSub::Remove(remove)) => {
            require_config(paths)?;
            let config = config::load(&paths.config)
                .wrap_err_with(|| format!("cannot load config {}", paths.config.display()))
                .map_err(config_error)?;
            let Some(file) = config.sources.get(&remove.task) else {
                return Err(CommandError::task_not_found(&remove.task).into());
            };
            if !remove.yes {
                confirm(&format!(
                    "remove task {} from {}?",
                    remove.task,
                    file.display()
                ))?;
            }
            config::remove_task(&paths.config, &remove.task)
                .wrap_err_with(|| format!("cannot remove task {}", remove.task))?;
            saved(paths, json, json!({"removed": &remove.task}), || {
                outln!("removed task {}", remove.task)
            })
            .await
        }
        Some(TaskSub::Enable(TaskRef { task })) => set_enabled(&task, true, paths, json).await,
        Some(TaskSub::Disable(TaskRef { task })) => set_enabled(&task, false, paths, json).await,
        Some(TaskSub::Memory(memory)) => task_memory_command(memory, paths, json).await,
        Some(TaskSub::FollowUp(follow_up)) => task_follow_up_command(follow_up, paths, json).await,
        Some(TaskSub::Hold(hold)) => task_hold_command(hold, paths, json),
        Some(TaskSub::Reschedule(reschedule)) => task_reschedule(reschedule, paths, json).await,
    }
}

pub(super) async fn check_task(paths: &Paths, id: &str) -> Result<Value> {
    ipc::call(
        paths,
        Rpc::Check {
            task_id: id.to_owned(),
        },
    )
    .await
}

pub(super) async fn task_polling(paths: &Paths, task: &Task) -> Result<Value> {
    if task.poll_interval_secs.is_none() {
        return Ok(Value::Null);
    }
    if let Some(mut status) = ipc::call_opt(paths, Rpc::Status).await? {
        return status["polling"]
            .get_mut(&task.id)
            .filter(|state| state.is_object())
            .map(Value::take)
            .ok_or_else(|| eyre!("daemon has no polling state for task {}", task.id));
    }
    offline_task_polling(task, task_store(paths)?.as_ref())
}

pub(super) fn offline_task_polling(task: &Task, store: Option<&Store>) -> Result<Value> {
    if task.poll_interval_secs.is_none() {
        return Ok(Value::Null);
    }
    let state = store
        .filter(|_| task.enabled)
        .map(Store::poll_states)
        .transpose()?
        .and_then(|mut states| states.remove(&task.id))
        .filter(|state| state.fingerprint == task.poll_fingerprint());
    let waiting = if task.enabled {
        "Daemon offline"
    } else {
        "Disabled"
    };
    Ok(crate::store::poll::polling_json(
        task,
        state.as_ref(),
        false,
        Some(waiting),
        chrono::Utc::now(),
    ))
}

fn print_polling(state: &Value) {
    if let Some(secs) = state["interval_secs"].as_u64() {
        outln!(
            "polling: every {}",
            humantime::format_duration(std::time::Duration::from_secs(secs))
        );
    }
    if let Some(health) = state["health"].as_str() {
        outln!(
            "polling health: {health} ({} consecutive failures)",
            field(state, "consecutive_failures")
        );
        if let Some(secs) = state["unchecked_secs"].as_u64() {
            outln!(
                "unchecked time: {}",
                humantime::format_duration(std::time::Duration::from_secs(secs))
            );
        }
        if let Some(reason) = state["alert_reason"].as_str() {
            outln!("polling alert: {reason}");
        }
        if let Some(at) = state["last_conclusive_at"].as_str() {
            outln!("last conclusive poll: {}", local_time(at));
        }
    }
    if state["checking"] == true {
        outln!("checking for work");
    } else if let Some(waiting) = state["waiting"].as_str() {
        outln!("polling status: {waiting}");
    }
    if let Some(at) = state["next_check_at"].as_str() {
        outln!("next poll: {}", local_time(at));
    }
    if let Some(at) = state["last_checked_at"].as_str() {
        outln!(
            "last poll: {} ({})",
            local_time(at),
            field(state, "last_result")
        );
    }
    if let Some(error) = state["last_error"].as_str() {
        if state["last_result"] == "inconclusive" {
            outln!("last poll detail: {error}");
        } else {
            outln!(
                "last poll error ({} consecutive): {error}",
                field(state, "consecutive_errors")
            );
        }
    }
}

async fn task_memory_command(command: TaskMemoryCmd, paths: &Paths, json: bool) -> Result<()> {
    match command.command {
        None => Ok(()),
        Some(TaskMemorySub::Show(TaskRef { task })) => {
            let memory =
                serde_json::to_value(read_task_state(paths, &task, Store::memory_snapshot)?)?;
            emit(json, &memory, || print_task_memory(&memory))
        }
        Some(TaskMemorySub::Clear(cmd)) => {
            let expected = match (cmd.if_source, cmd.if_revision) {
                (Some(source_run), Some(revision)) => Some(MemoryGuard {
                    source_run,
                    revision,
                }),
                (None, None) => None,
                _ => {
                    return Err(CommandError::new(
                        ErrorCode::InvalidArguments,
                        "use --if-source and --if-revision together",
                    )
                    .into());
                }
            };
            let result = ipc::call(
                paths,
                Rpc::ClearMemory {
                    task_id: cmd.task,
                    expected,
                },
            )
            .await?;
            emit(json, &result, || {
                let task = field(&result, "task_id");
                if result["cleared"] == true {
                    outln!("cleared memory for task {task}");
                } else {
                    outln!("no saved memory to clear for task {task}");
                }
            })
        }
    }
}

async fn task_follow_up_command(command: TaskFollowUpCmd, paths: &Paths, json: bool) -> Result<()> {
    match command.command {
        None => Ok(()),
        Some(TaskFollowUpSub::List(TaskRef { task })) => {
            let follow_ups = serde_json::to_value(read_task_state(
                paths,
                &task,
                Store::follow_up_reservations,
            )?)?;
            emit(json, &follow_ups, || print_follow_ups(&follow_ups))
        }
        Some(TaskFollowUpSub::Cancel(FollowUpRef {
            task,
            key,
            if_reservation,
        })) => {
            let command = match if_reservation {
                Some(reservation) if reservation.trim().is_empty() => {
                    return Err(CommandError::new(
                        ErrorCode::InvalidArguments,
                        "--if-reservation requires a non-empty ID",
                    )
                    .into());
                }
                Some(reservation) => Rpc::CancelFollowUpIfCurrent {
                    task_id: task,
                    key,
                    reservation,
                },
                None => Rpc::CancelFollowUp { task_id: task, key },
            };
            let result = ipc::call(paths, command).await?;
            emit(json, &result, || {
                let task = field(&result, "task_id");
                let key = field(&result, "key");
                if result["cancelled"] == true {
                    outln!("cancelled follow-up {key} for task {task}");
                } else {
                    outln!("no pending follow-up {key} for task {task}");
                }
            })
        }
    }
}

/// Read-only by design: a hold follows what runs report, never a command.
fn task_hold_command(command: TaskHoldCmd, paths: &Paths, json: bool) -> Result<()> {
    match command.command {
        None => Ok(()),
        Some(TaskHoldSub::Show(TaskRef { task })) => {
            let hold = serde_json::to_value(read_task_state(paths, &task, Store::task_hold)?)?;
            emit(json, &hold, || print_task_hold(&hold))
        }
    }
}

fn read_task_state<T: Default>(
    paths: &Paths,
    id: &str,
    read: impl FnOnce(&Store, &Task) -> Result<T>,
) -> Result<T> {
    let config = task_config(paths)?;
    let task = configured_task(&config, id)?;
    match task_store(paths)? {
        Some(store) => read(&store, task),
        None => Ok(T::default()),
    }
}

fn print_task_memory(memory: &Value) {
    outln!("Task memory:");
    if memory.is_null() {
        outln!("  No task memory saved.");
        return;
    }
    for (key, label) in [("decision", "Decision"), ("next_check", "Next check")] {
        if let Some(text) = memory[key].as_str().filter(|text| !text.is_empty()) {
            outln!("  {label}: {text}");
        }
    }
    if let Some(watch) = memory["watch"].as_array() {
        for url in watch.iter().filter_map(Value::as_str) {
            outln!("  Watch: {url}");
        }
    }
    outln!("  Source run: {}", field(memory, "source_run"));
    if let Some(revision) = memory["revision"].as_i64() {
        outln!("  Revision: {revision}");
    }
    if memory["task_changed"] == true {
        outln!("  Task: changed since this memory's run started");
    }
    outln!("  Updated: {}", local_time(&field(memory, "updated_at")));
}

fn print_task_hold(hold: &Value) {
    outln!("Held pull request:");
    if hold.is_null() {
        outln!("  No pull request held.");
        return;
    }
    outln!("  PR: {}", field(hold, "pr"));
    outln!("  Head: {}", field(hold, "head"));
    outln!("  Reason: {}", field(hold, "reason"));
    outln!("  Source run: {}", field(hold, "source_run"));
    outln!("  Updated: {}", local_time(&field(hold, "updated_at")));
}

fn print_follow_ups(follow_ups: &Value) {
    outln!("Pending follow-ups:");
    let Some(pending) = follow_ups.as_array().filter(|pending| !pending.is_empty()) else {
        outln!("  No pending follow-ups.");
        return;
    };
    for item in pending {
        outln!(
            "  {} — {} (attempt {})",
            field(item, "key"),
            local_time(&field(item, "due_at")),
            field(item, "attempt"),
        );
        if let Some(reason) = item["reason"].as_str() {
            outln!("    Reason: {reason}");
        }
        if let Some(reference) = item["ref"].as_str() {
            outln!("    Ref: {reference}");
        }
        if let Some(reservation) = item["reservation"].as_str() {
            outln!("    Reservation ID: {reservation}");
        }
        outln!("    Source run: {}", field(item, "source_run"));
        outln!("    Expires: {}", local_time(&field(item, "expires_at")));
    }
}

async fn task_reschedule(command: TaskReschedule, paths: &Paths, json: bool) -> Result<()> {
    let TaskReschedule {
        task,
        after,
        at,
        clear,
        reason,
        dry_run,
        if_guard,
    } = command;
    let invalid = |message| Err(CommandError::new(ErrorCode::InvalidArguments, message).into());
    if dry_run && if_guard.is_some() {
        return invalid("--dry-run and --if-guard cannot be combined");
    }
    if after.is_some() && if_guard.is_some() {
        return invalid(
            "--if-guard needs the reviewed time; pass the proposed_at of --dry-run as --at",
        );
    }
    let due_at = match (after, at, clear) {
        (Some(after), None, false) => {
            let delay = humantime::parse_duration(after.trim())
                .wrap_err("--after must be a duration like 30m or 2d")?;
            let delay = chrono::TimeDelta::from_std(delay).wrap_err("--after is out of range")?;
            // Whole seconds, rounded up, so that a reviewed time can be
            // passed back as --at exactly as it is shown.
            let due = chrono::Utc::now()
                .checked_add_signed(delay)
                .and_then(|due| due.checked_add_signed(chrono::TimeDelta::nanoseconds(999_999_999)))
                .ok_or_else(|| eyre!("--after is out of range"))?;
            Some(chrono::SubsecRound::trunc_subsecs(due, 0))
        }
        (None, Some(at), false) => Some(
            chrono::DateTime::parse_from_rfc3339(at.trim())
                .wrap_err("--at must be an RFC 3339 time like 2026-11-03T09:00:00+09:00")?
                .with_timezone(&chrono::Utc),
        ),
        (None, None, true) => {
            if reason.is_some() {
                bail!("--reason applies only with --after or --at");
            }
            None
        }
        _ => bail!("pass exactly one of --after, --at or --clear"),
    };
    if dry_run {
        let request = Rpc::PreviewReschedule {
            task_id: task.clone(),
            due_at,
        };
        let mut preview = ipc::call(paths, request).await?;
        preview["task"] = json!(task);
        preview["dry_run"] = json!(true);
        return emit(json, &preview, || print_reschedule_preview(&preview));
    }
    let request = match if_guard {
        Some(guard) => Rpc::RescheduleIfCurrent {
            task_id: task.clone(),
            due_at,
            reason,
            expected: serde_json::from_value::<ScheduleGuard>(Value::String(guard))?,
        },
        None => Rpc::Reschedule {
            task_id: task.clone(),
            due_at,
            reason,
        },
    };
    let result = ipc::call(paths, request).await?;
    emit(json, &result, || {
        match result["override"]["due_at"].as_str() {
            Some(due) => outln!("task {task} runs next at {}", local_time(due)),
            None => match result["next_due"].as_str() {
                Some(due) => outln!(
                    "task {task} follows its regular schedule; next run at {}",
                    local_time(due)
                ),
                None => outln!("task {task} follows its regular schedule"),
            },
        }
    })
}

fn print_reschedule_preview(preview: &Value) {
    let time = |value: &Value| value.as_str().map_or_else(|| "none".into(), local_time);
    outln!("task: {}", field(preview, "task"));
    outln!("current next run: {}", time(&preview["current_at"]));
    outln!("proposed next run: {}", time(&preview["proposed_at"]));
    let skipped = preview["skipped"].as_array().map_or(&[][..], Vec::as_slice);
    if !skipped.is_empty() {
        outln!("skipped regular runs:");
        for at in skipped {
            outln!("  {}", time(at));
        }
        if preview["more_skipped"] == true {
            outln!("  and more");
        }
    }
    outln!("guard: {}", field(preview, "guard"));
    outln!("dry run; the schedule was not changed");
}

/// An RFC 3339 instant from the daemon shown in the local timezone.
fn local_time(value: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(value)
        .map(|instant| {
            instant
                .with_timezone(&chrono::Local)
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
        })
        .unwrap_or_else(|_| value.to_string())
}

fn write_enabled(task: &str, enabled: bool, paths: &Paths) -> Result<()> {
    require_config(paths)?;
    config::set_value(
        &paths.config,
        "task",
        Some(task),
        "enabled",
        if enabled { "true" } else { "false" },
    )
    .wrap_err_with(|| format!("cannot set enabled on task {task}"))
    .map_err(|e| config_error(e).into())
}

async fn set_enabled(task: &str, enabled: bool, paths: &Paths, json: bool) -> Result<()> {
    write_enabled(task, enabled, paths)?;
    saved(
        paths,
        json,
        json!({"task": task, "enabled": enabled}),
        || {
            outln!(
                "{} task {task}",
                if enabled { "enabled" } else { "disabled" }
            )
        },
    )
    .await
}

/// Config changed on disk; ask a running daemon to pick it up.
///
/// Best-effort by design: a stopped daemon keeps the persisted change and
/// loads it at next start, while reload failures are surfaced but never
/// turn an already-written edit into an error.
async fn saved(paths: &Paths, json: bool, mut detail: Value, human: impl FnOnce()) -> Result<()> {
    if !json {
        human();
    }
    let reload = match ipc::call_opt(paths, Rpc::Reload).await {
        Ok(Some(_)) => {
            if !json {
                outln!("reloaded running daemon");
            }
            "reloaded"
        }
        Ok(None) => {
            if !json {
                outln!("daemon not running; change applies at next start");
            }
            "not_running"
        }
        Err(error) => {
            if json {
                detail["reload_error"] =
                    json!(CommandError::from_report(error, ErrorCode::CommandFailed));
            } else {
                eprintln!("reveil: config saved, but daemon reload failed: {error:#}");
            }
            "failed"
        }
    };
    if json {
        detail["saved"] = Value::Bool(true);
        detail["reload"] = reload.into();
        report(true, detail)?;
    }
    Ok(())
}

struct TaskRow {
    id: String,
    description: String,
    enabled: bool,
    has_schedule: bool,
    poll_interval_secs: Option<u64>,
    poll_windows: Option<crate::windows::ExecutionWindows>,
    tz: chrono_tz::Tz,
    timeout_secs: u64,
    max_unchecked_secs: Option<u64>,
    next: Option<chrono::DateTime<chrono::Utc>>,
    label: String,
    rescheduled: bool,
    model: Option<String>,
    thinking: Option<String>,
    advisor: Option<String>,
    repo: String,
    timeout: String,
}

fn task_config(paths: &Paths) -> Result<config::Config> {
    config::load(&paths.config)
        .wrap_err_with(|| format!("cannot load config {}", paths.config.display()))
        .map_err(|error| config_error(error).into())
}

fn configured_task<'a>(config: &'a config::Config, id: &str) -> Result<&'a Task> {
    config
        .tasks
        .get(id)
        .ok_or_else(|| CommandError::task_not_found(id).into())
}

/// A missing database is normal before the daemon first runs.
fn task_store(paths: &Paths) -> Result<Option<Store>> {
    if !paths.database.try_exists()? {
        return Ok(None);
    }
    Store::open_readonly(&paths.database)
        .map(Some)
        .wrap_err_with(|| format!("cannot read store {}", paths.database.display()))
}

fn task_data(paths: &Paths) -> Result<(config::Config, BTreeMap<String, crate::model::Override>)> {
    let config = task_config(paths)?;
    let overrides = task_overrides(paths, &config);
    Ok((config, overrides))
}

fn task_overrides(
    paths: &Paths,
    config: &config::Config,
) -> BTreeMap<String, crate::model::Override> {
    // Check the saved configuration here; consumers decide what is future
    // using the same reference time as their recurrence query.
    saved_overrides(&task_store(paths))
        .into_iter()
        .filter(|value| {
            value
                .invalid_for(config.tasks.get(&value.task_id))
                .is_none()
        })
        .map(|value| (value.task_id.clone(), value))
        .collect()
}

fn task_list(paths: &Paths, json: bool) -> Result<()> {
    let (config, overrides) = task_data(paths)?;
    if json {
        let mut tasks = tasks_json(&config, paths);
        let now = chrono::Utc::now();
        if let Value::Object(map) = &mut tasks {
            for (id, value) in overrides
                .iter()
                .filter(|(_, value)| value.is_future_at(now))
            {
                if let Some(Value::Object(task)) = map.get_mut(id) {
                    task.insert("next_run_override".into(), serde_json::to_value(value)?);
                }
            }
        }
        outln!("{}", serde_json::to_string_pretty(&tasks)?);
        return Ok(());
    }
    if config.tasks.is_empty() {
        outln!("no tasks configured; add one with `reveil task add`");
        return Ok(());
    }
    let rows = task_rows(config.tasks, &overrides, repo_label);
    let now = chrono::Utc::now();
    let freshness = task_store(paths)
        .and_then(|store| tern::tasks::load_freshness(&rows, store.as_ref(), now))
        .unwrap_or_else(|error| {
            eprintln!("reveil: task freshness unavailable: {error:#}");
            Default::default()
        });
    if let Some(session) = tern::connect()? {
        return tern::render(session, tern::tasks::tasks_view(&rows, &freshness, now));
    }
    let polling = rows.iter().any(|row| row.poll_interval_secs.is_some());
    let rows = rows
        .into_iter()
        .map(|row| {
            let source = config
                .sources
                .get(&row.id)
                .map(|file| source_label(paths, file))
                .unwrap_or_default();
            let checked = freshness
                .get(&row.id)
                .map_or_else(|| "-".to_owned(), |data| tern::freshness::label(data, now));
            let mut cells = vec![
                row.id,
                row.enabled.to_string(),
                if row.has_schedule {
                    row.label
                } else {
                    "-".into()
                },
            ];
            if polling {
                cells.push(row.poll_interval_secs.map_or_else(
                    || "-".into(),
                    |secs| {
                        humantime::format_duration(std::time::Duration::from_secs(secs)).to_string()
                    },
                ));
            }
            cells.extend([
                checked,
                source,
                row.repo,
                row.timeout,
                truncate(&row.description, 48),
            ]);
            cells
        })
        .collect::<Vec<_>>();
    let mut columns = vec!["ID", "ENABLED"];
    if polling {
        columns.extend(["NEXT SCHEDULED RUN", "POLL INTERVAL", "LAST RUN CHECK"]);
    } else {
        columns.extend(["NEXT RUN", "LAST CHECK"]);
    }
    columns.extend(["FILE", "REPO", "TIMEOUT", "DESCRIPTION"]);
    print_table(&columns, &rows, "");
    Ok(())
}

fn task_rows(
    tasks: BTreeMap<String, crate::model::Task>,
    overrides: &BTreeMap<String, crate::model::Override>,
    repo: impl Fn(&Path) -> String,
) -> Vec<TaskRow> {
    let now = chrono::Utc::now();
    let mut rows = tasks
        .into_values()
        .map(|task| {
            let scheduled = overrides
                .get(&task.id)
                .filter(|value| value.is_future_at(now));
            let (next, label) = task_next(&task, scheduled, now);
            TaskRow {
                has_schedule: task.has_schedule(),
                poll_interval_secs: task.poll_interval_secs,
                tz: task.tz(),
                poll_windows: task.poll_windows,
                id: task.id,
                description: task.description,
                enabled: task.enabled,
                timeout_secs: task.timeout_secs,
                max_unchecked_secs: task.max_unchecked_secs,
                next,
                label,
                rescheduled: scheduled.is_some(),
                model: task.model,
                thinking: task.thinking,
                advisor: if task.advisor_enabled == Some(false) {
                    Some("Off".into())
                } else {
                    task.advisor_model
                },
                repo: repo(&task.repo),
                timeout: humantime::format_duration(std::time::Duration::from_secs(
                    task.timeout_secs,
                ))
                .to_string(),
            }
        })
        .collect::<Vec<_>>();
    rows.sort_by_key(|row| (row.next.is_none(), row.next));
    rows
}

/// `scheduled`, if present, applies to the task and is strictly after `now`.
fn task_next(
    task: &crate::model::Task,
    scheduled: Option<&crate::model::Override>,
    now: chrono::DateTime<chrono::Utc>,
) -> (Option<chrono::DateTime<chrono::Utc>>, String) {
    // `Local` follows `TZ`, falling back to /etc/localtime.
    let local = |instant: chrono::DateTime<chrono::Utc>| {
        instant
            .with_timezone(&chrono::Local)
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
    };
    if !task.enabled {
        (None, "disabled".to_string())
    } else if !task.has_schedule() {
        (None, "on poll".to_string())
    } else if let Some(value) = scheduled {
        let reason = value
            .reason
            .as_deref()
            .map(|reason| format!(": {}", truncate(reason, 40)))
            .unwrap_or_default();
        (
            Some(value.due_at),
            format!("{} (rescheduled{reason})", local(value.due_at)),
        )
    } else {
        match schedule::next_after(task, now) {
            Ok(Some(instant)) => (Some(instant), local(instant)),
            Ok(None) => (None, "never".to_string()),
            Err(_) => (None, "invalid schedule".to_string()),
        }
    }
}

/// Next-run overrides saved by the daemon. The task list works without a
/// store, so an unreadable one only produces a warning.
fn saved_overrides(store: &Result<Option<Store>>) -> Vec<crate::model::Override> {
    let warn = |error: &eyre::Report| {
        eprintln!("reveil: rescheduled next runs unavailable: {error:#}");
        Vec::new()
    };
    match store {
        Ok(Some(store)) => store.overrides().unwrap_or_else(|error| warn(&error)),
        Ok(None) => Vec::new(),
        Err(error) => warn(error),
    }
}

async fn history(command: HistoryCmd, paths: &Paths, json: bool) -> Result<()> {
    let advanced = command.all
        || command.page
        || command.cursor.is_some()
        || command.needs_action
        || command.agent_started
        || command.fields.is_some()
        || command.reason.is_some()
        || command.status.is_some()
        || command.since.is_some()
        || command.until.is_some()
        || command.time_field.is_some();
    if command.interactive && !json {
        if advanced {
            bail!("use history without --interactive for queries and paging")
        }
        return tern::dashboard::open(
            paths,
            tern::dashboard::Start::History {
                task: command.task,
                limit: command.limit,
            },
        )
        .await;
    }
    // Keep the original RPC for the default view; larger requests may need
    // more than one reply to fit within the daemon's byte limit.
    let value = if advanced || command.limit > 20 {
        history::query(&command, paths).await?
    } else {
        history_data(paths, command.task.as_deref(), command.limit, false).await?
    };
    if command.fields.is_some() || command.page || command.cursor.is_some() {
        report(json, value)
    } else {
        tern::emit(json, &value, tern::history)
    }
}

async fn load_history(paths: &Paths, task: Option<&str>, limit: usize) -> Result<Value> {
    history_data(paths, task, limit, true).await
}

async fn history_data(
    paths: &Paths,
    task: Option<&str>,
    limit: usize,
    allow_empty: bool,
) -> Result<Value> {
    let request = crate::model::Command::History {
        task_id: task.map(str::to_owned),
        limit,
    };
    if let Some(result) = ipc::call_opt(paths, request).await? {
        return Ok(result);
    }
    if allow_empty && !paths.database.try_exists()? {
        return Ok(json!([]));
    }
    Ok(serde_json::to_value(
        offline_store(paths)?.history(task, limit)?,
    )?)
}

async fn show(command: ShowCmd, paths: &Paths, json: bool) -> Result<()> {
    if command.events_only {
        return report(json, history::show::events(&command, paths).await?);
    }
    let value = history::show::whole(&command, paths).await?;
    tern::emit(json, &value, tern::show)
}

async fn cleanup_inventory(paths: &Paths, id: Option<&str>) -> Result<Value> {
    let command = match id {
        Some(id) => Rpc::CleanupInspect { run_id: id.into() },
        None => Rpc::CleanupList,
    };
    if let Some(value) = ipc::call_opt(paths, command).await? {
        return Ok(value);
    }
    if id.is_none() && !paths.database.try_exists()? {
        return Ok(json!([]));
    }
    let store = offline_store(paths)?;
    match id {
        Some(id) => store.cleanup_inspect(id),
        None => store.cleanup_list(),
    }
}

fn offline_store(paths: &Paths) -> Result<Store> {
    if !paths.database.try_exists()? {
        return Err(CommandError::new(ErrorCode::DaemonUnavailable, format!(
            "daemon is not running and no history exists yet ({}); start it with `reveil daemon run`",
            paths.database.display()
        )).into());
    }
    Store::open_readonly(&paths.database)
        .wrap_err_with(|| format!("cannot read store {}", paths.database.display()))
}

async fn daemon_command(command: DaemonCmd, paths: Paths, json: bool) -> Result<()> {
    match command.command {
        None => Ok(()),
        Some(DaemonSub::Run) => daemon::run(paths).await,
        Some(DaemonSub::Status) => {
            match ipc::call_opt(&paths, crate::model::Command::Status).await? {
                Some(result) => {
                    if !json {
                        outln!("reveil daemon is running");
                    }
                    emit(json, &result, || print_value(&result))
                }
                None => {
                    if json {
                        return Err(CommandError::new(
                            ErrorCode::DaemonUnavailable,
                            format!(
                                "reveil daemon is not running (socket: {})",
                                paths.socket.display()
                            ),
                        )
                        .into());
                    }
                    outln!(
                        "reveil daemon is not running (socket: {})",
                        paths.socket.display()
                    );
                    std::process::exit(1);
                }
            }
        }
        Some(DaemonSub::Stop) => dispatch(&paths, crate::model::Command::Stop, json).await,
        Some(DaemonSub::Resume(cmd)) => {
            let request = match (cmd.task, cmd.repo) {
                (None, None) => Rpc::ResumeDispatch,
                (Some(key), None) => Rpc::ResumeScope {
                    scope: "task".into(),
                    key,
                },
                (None, Some(repo)) => Rpc::ResumeScope {
                    scope: "repo".into(),
                    key: crate::paths::absolute(&repo)?.display().to_string(),
                },
                (Some(_), Some(_)) => {
                    return Err(CommandError::new(
                        ErrorCode::InvalidArguments,
                        "choose either --task or --repo, not both",
                    )
                    .into());
                }
            };
            let result = ipc::call(&paths, request).await?;
            emit(json, &result, || {
                if result["resumed"].as_bool() == Some(true) {
                    outln!("automatic dispatch resumed");
                } else {
                    outln!("automatic dispatch was not suspended");
                }
            })
        }
    }
}

async fn service_command(command: ServiceCmd, paths: &Paths, json: bool) -> Result<()> {
    let result = match command.command {
        None => return Ok(()),
        Some(ServiceSub::Install) => service::install(paths).await?,
        Some(ServiceSub::Status) => service::status(paths).await?,
        Some(ServiceSub::Restart) => service::restart(paths).await?,
        Some(ServiceSub::Uninstall) => service::uninstall(paths).await?,
    };
    emit(json, &result, || print_value(&result))
}

/// Split $VISUAL/$EDITOR into program + arguments.
fn editor_command() -> Result<Vec<String>> {
    for variable in ["VISUAL", "EDITOR"] {
        if let Ok(value) = std::env::var(variable) {
            let words: Vec<String> = value.split_whitespace().map(String::from).collect();
            if !words.is_empty() {
                return Ok(words);
            }
        }
    }
    bail!("set $VISUAL or $EDITOR to use `reveil config edit`")
}

/// Interactive confirmation for destructive changes; non-TTY aborts.
fn confirm(prompt: &str) -> Result<()> {
    if !std::io::stdin().is_terminal() {
        bail!("{prompt} (refusing without a terminal; pass --yes to confirm)");
    }
    eprint!("{prompt} [y/N] ");
    let mut answer = String::new();
    std::io::stdin()
        .read_line(&mut answer)
        .wrap_err("read confirmation")?;
    if matches!(answer.trim(), "y" | "Y") {
        Ok(())
    } else {
        bail!("aborted")
    }
}

/// JSON view of the effective config (settings + merged tasks).
fn config_json(config: &config::Config, paths: &Paths) -> Value {
    json!({
        "settings": &config.settings,
        "tasks": tasks_json(config, paths),
    })
}

/// Effective tasks keyed by id, each with the file that defines it.
fn tasks_json(config: &config::Config, paths: &Paths) -> Value {
    let tasks = config
        .tasks
        .iter()
        .map(|(id, task)| (id.clone(), task_json(task, config, paths)))
        .collect::<serde_json::Map<_, _>>();
    Value::Object(tasks)
}

fn task_json(task: &crate::model::Task, config: &config::Config, paths: &Paths) -> Value {
    let mut value = serde_json::to_value(task).unwrap_or(Value::Null);
    if let (Value::Object(map), Some(file)) = (&mut value, config.sources.get(&task.id)) {
        map.insert("source".into(), Value::String(source_label(paths, file)));
    }
    value
}

/// A config file path relative to the config directory, e.g.
/// `tasks/deps.toml`, falling back to the full path.
fn source_label(paths: &Paths, file: &Path) -> String {
    paths
        .config
        .parent()
        .and_then(|dir| file.strip_prefix(dir).ok())
        .unwrap_or(file)
        .display()
        .to_string()
}

/// The last two components of a repo path, e.g. `owner/repo` for a ghq
/// checkout, falling back to the full path.
fn repo_label(repo: &Path) -> String {
    repo.parent()
        .and_then(Path::parent)
        .and_then(|base| repo.strip_prefix(base).ok())
        .unwrap_or(repo)
        .display()
        .to_string()
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

/// Print `detail` as JSON under --json, or run the human renderer.
fn emit(json_mode: bool, detail: &Value, human: impl FnOnce()) -> Result<()> {
    if !json_mode {
        human();
    } else if !STDOUT_CLOSED.load(Ordering::Relaxed) {
        // Do not build a second, formatted copy of an entire history query.
        use std::io::Write;
        let mut out = std::io::BufWriter::new(std::io::stdout().lock());
        if let Err(error) = serde_json::to_writer_pretty(&mut out, detail) {
            if !error.is_io() {
                return Err(error.into());
            }
            output_error(error.into());
        } else if let Err(error) = out.write_all(b"\n").and_then(|()| out.flush()) {
            output_error(error);
        }
    }
    Ok(())
}

fn looks_like_run_map(map: &serde_json::Map<String, Value>) -> bool {
    map.contains_key("task_id") && map.contains_key("status") && map.contains_key("scheduled_at")
}

fn looks_like_run(value: &Value) -> bool {
    matches!(value, Value::Object(map) if looks_like_run_map(map))
}

/// Human rendering for daemon results.
fn print_value(value: &Value) {
    match value {
        Value::Null => outln!("ok"),
        Value::Array(items) => print_run_array(items),
        Value::Object(map) if map.contains_key("run") => print_show(map),
        Value::Object(map) if looks_like_run_map(map) => print_run_detail(value),
        Value::Object(map) => print_object(map),
        scalar => outln!("{}", scalar_text(scalar)),
    }
}

/// An array result is almost always runs; tabulate those, else compact JSON.
fn print_run_array(items: &[Value]) {
    if items.is_empty() {
        outln!("no runs recorded");
        return;
    }
    if items.iter().all(looks_like_run) {
        let show_start_deadline = items.iter().any(|run| !run["start_deadline"].is_null());
        let show_trigger = items.iter().any(|run| run["polled"] == true);
        let mut columns = vec!["ID", "TASK", "STATUS"];
        if show_trigger {
            columns.push("TRIGGER");
        }
        columns.extend(["MACHINE", "BRANCH", "SCHEDULED"]);
        if show_start_deadline {
            columns.push("START DEADLINE");
        }
        columns.extend(["STARTED", "DEADLINE", "RELEASED"]);
        let rows = items
            .iter()
            .map(|run| run_row(run, show_start_deadline, show_trigger))
            .collect::<Vec<_>>();
        print_table(&columns, &rows, "");
    } else {
        for item in items {
            outln!("{}", compact(item));
        }
    }
}

fn run_row(run: &Value, show_start_deadline: bool, show_trigger: bool) -> Vec<String> {
    let mut row = ["id", "task_id", "status"]
        .iter()
        .map(|key| truncate(&field(run, key), 30))
        .collect::<Vec<_>>();
    if show_trigger {
        let trigger = if run["polled"] == true {
            "poll"
        } else if run["manual"] == true {
            "manual"
        } else if run["rescheduled"] == true {
            "rescheduled"
        } else if run["loop_state"]["iteration"]
            .as_u64()
            .is_some_and(|n| n > 1)
        {
            "loop"
        } else {
            "-"
        };
        row.push(trigger.into());
    }
    row.push(worker::run_machine_text(run).unwrap_or_else(|| "-".into()));
    // Branch names are copied into git/gh commands, so they are never cut.
    let branch = field(run, "branch");
    row.push(if branch.is_empty() {
        "-".to_string()
    } else {
        branch
    });
    row.extend(
        std::iter::once("scheduled_at")
            .chain(show_start_deadline.then_some("start_deadline"))
            .chain(["started_at", "deadline", "released"])
            .map(|key| truncate(&field(run, key), 30)),
    );
    row
}

/// `reveil show` result: `{run, events}`.
fn print_show(map: &serde_json::Map<String, Value>) {
    match map.get("run") {
        Some(run @ Value::Object(_)) => print_run_detail(run),
        Some(other) => outln!("{}", compact(other)),
        None => {}
    }
    if let Some(Value::Array(events)) = map.get("events")
        && !events.is_empty()
    {
        outln!("events:");
        for event in events {
            outln!("  {}", compact(event));
        }
    }
}

/// Readable projection of a full RunRecord object.
fn print_run_detail(run: &Value) {
    if run["polled"] == true {
        outln!("trigger: poll");
    }
    for key in [
        "id",
        "task_id",
        "status",
        "worker_id",
        "requested_worker",
        "manual",
        "scheduled_at",
        "start_deadline",
        "created_at",
        "first_started_at",
        "started_at",
        "finished_at",
        "deadline",
        "segment",
        "timeout_secs",
        "repo",
        "branch",
        "worktree",
        "cleanup",
        "released",
        "awaiting_stop",
        "interrupt_sent",
        "prompt_submitted",
        "saw_activity",
        "tab_closed",
        "summary",
    ] {
        if let Some(value) = run.get(key)
            && !value.is_null()
            && value.as_str() != Some("")
        {
            outln!("{key}: {}", scalar_text(value));
        }
    }
    for key in [
        "artifacts",
        "target",
        "native_session",
        "approval",
        "pr_check",
    ] {
        if let Some(value) = run.get(key) {
            let empty = value.is_null() || matches!(value, Value::Array(a) if a.is_empty());
            if !empty {
                outln!("{key}: {}", compact(value));
            }
        }
    }
}

/// Generic object: scalars as `key: value`, runs arrays as tables, the rest
/// as compact JSON sections.
fn print_object(map: &serde_json::Map<String, Value>) {
    for (key, value) in map {
        if !value.is_null() && !matches!(value, Value::Array(_) | Value::Object(_)) {
            outln!("{key}: {}", scalar_text(value));
        }
    }
    for (key, value) in map {
        match value {
            Value::Array(items) if !items.is_empty() => {
                outln!("{key}:");
                if items.iter().all(looks_like_run) {
                    print_run_array(items);
                } else {
                    for item in items {
                        outln!("  {}", compact(item));
                    }
                }
            }
            Value::Object(tasks) if key == "polling" && map.contains_key("runs") => {
                for (id, state) in tasks {
                    outln!("task {id}:");
                    print_polling(state);
                }
            }
            Value::Object(_) if key == "guard" && map.contains_key("would_enqueue") => {}
            Value::Object(_) => outln!("{key}: {}", compact(value)),
            _ => {}
        }
    }
}

fn print_table(header: &[&str], rows: &[Vec<String>], indent: &str) {
    let mut widths: Vec<usize> = header.iter().map(|h| h.chars().count()).collect();
    for row in rows {
        for (index, cell) in row.iter().enumerate() {
            widths[index] = widths[index].max(cell.chars().count());
        }
    }
    let render = |cells: &[&str]| {
        let mut out = String::from(indent);
        for (index, cell) in cells.iter().enumerate() {
            out.push_str(&format!("{cell:width$}", width = widths[index]));
            if index + 1 < widths.len() {
                out.push_str("  ");
            }
        }
        outln!("{}", out.trim_end());
    };
    render(header);
    for row in rows {
        render(&row.iter().map(String::as_str).collect::<Vec<_>>());
    }
}

fn field(value: &Value, key: &str) -> String {
    match value.get(key) {
        Some(v) => scalar_text(v),
        None => "-".to_string(),
    }
}

fn scalar_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => "-".to_string(),
        other => compact(other),
    }
}

fn compact(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| value.to_string())
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    text.chars()
        .take(max - 1)
        .chain(std::iter::once('…'))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{FOLLOW_UP_LIFETIME, FollowUp, Memory, RunRecord, TaskHold, TaskMemory};
    use chrono::{DateTime, TimeDelta, Utc};
    use std::ffi::OsString;

    #[test]
    fn offline_polling_reports_only_the_current_detector() {
        use crate::store::poll::PollState;

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(
            Some(dir.path().join("config.toml")),
            Some(dir.path().to_owned()),
        )
        .unwrap();
        std::fs::write(
            &paths.config,
            "[tasks.inbox]\nrepo='/tmp'\nbase_branch='main'\nprompt='Review'\n\
             enabled=true\nprobe=['exit 1']\npoll_interval='5m'\n",
        )
        .unwrap();
        let mut task = task_config(&paths).unwrap().tasks.remove("inbox").unwrap();
        let store = Store::open(&paths.database).unwrap();
        let at = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let state = PollState {
            fingerprint: task.poll_fingerprint(),
            last_checked_at: Some(at),
            next_check_at: Some(at + TimeDelta::minutes(10)),
            last_result: Some("error".into()),
            last_error: Some("network unavailable".into()),
            consecutive_errors: 1,
            ..Default::default()
        };
        store.save_poll_state(&task.id, &state).unwrap();
        let saved = offline_task_polling(&task, Some(&store)).unwrap();
        assert_eq!(saved["last_error"], "network unavailable");
        assert_eq!(saved["consecutive_errors"], 1);
        assert_eq!(saved["next_check_at"], json!(state.next_check_at));
        assert_eq!(saved["checking"], false);

        task.probe[0] = "exit 10".into();
        let changed = offline_task_polling(&task, Some(&store)).unwrap();
        assert_eq!(changed["consecutive_errors"], 0);
        assert!(changed["last_error"].is_null());
        assert!(changed["next_check_at"].is_null());
    }

    #[tokio::test]
    async fn task_detail_and_cancel_completion_read_current_task_state() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(
            Some(dir.path().join("config.toml")),
            Some(dir.path().to_owned()),
        )
        .unwrap();
        std::fs::write(
            &paths.config,
            r#"[defaults]
repo = "/tmp"
base_branch = "main"
follow_up = true

[tasks.report]
enabled = true
prompt = "Review the report"
rrule = "FREQ=DAILY"
dtstart = "2026-01-01T00:00:00"

[tasks.other]
enabled = true
prompt = "Review other checks"
rrule = "FREQ=DAILY"
dtstart = "2026-01-01T00:00:00"
"#,
        )
        .unwrap();
        let config = task_config(&paths).unwrap();
        let mut store = Store::open(&paths.database).unwrap();
        let at = DateTime::from_timestamp(Utc::now().timestamp(), 0).unwrap();
        let url = "https://example.test/checks/report";
        for id in ["report", "other"] {
            let run_id = format!("{id}-run");
            let task = &config.tasks[id];
            let run: RunRecord = serde_json::from_value(json!({
                "id": run_id, "task_id": id, "status": "no_changes",
                "scheduled_at": at, "created_at": at, "updated_at": at, "finished_at": at,
                "repo": task.repo, "timeout_secs": 60, "branch": "",
                "result_path": dir.path().join("result.json"),
                "artifacts": [], "released": true, "prompt_submitted": true,
                "saw_activity": true, "tab_closed": true, "segment": 0,
                "awaiting_stop": false, "interrupt_sent": false, "manual": false,
            }))
            .unwrap();
            store.save(&run, "checks pending").unwrap();
            if id == "report" {
                store
                    .put_memory(
                        task,
                        &TaskMemory {
                            memory: Memory {
                                decision: "Wait for CI".into(),
                                watch: vec![url.into()],
                                next_check: "Review the report after CI".into(),
                            },
                            source_run: run_id.clone(),
                            updated_at: at,
                            task_changed: false,
                        },
                    )
                    .unwrap();
                let hold = TaskHold {
                    pr: "https://example.test/pull/7".into(),
                    head: "0123456789abcdef0123456789abcdef01234567".into(),
                    reason: "Release pending".into(),
                    source_run: run_id.clone(),
                    updated_at: at,
                };
                assert!(store.put_hold(id, &hold).unwrap());
            }
            assert!(
                store
                    .put_follow_up(
                        task,
                        &FollowUp {
                            task_id: id.into(),
                            key: format!("ci-{id}"),
                            reason: "Checks still running".into(),
                            reference: Some(url.into()),
                            due_at: at + TimeDelta::hours(1),
                            expires_at: at + FOLLOW_UP_LIFETIME,
                            source_run: run_id,
                            attempt: 1,
                        },
                        at,
                    )
                    .unwrap()
            );
        }

        let value = tern::detail::load(&paths, "report").await.unwrap();
        let revision = value["memory"]["revision"].as_i64().unwrap();
        assert_eq!(
            value["memory"],
            json!({
                "decision": "Wait for CI",
                "watch": [url],
                "next_check": "Review the report after CI",
                "source_run": "report-run",
                "revision": revision,
                "updated_at": at,
            })
        );
        assert_eq!(
            value["follow_ups"],
            json!([{
                "task_id": "report",
                "key": "ci-report",
                "reason": "Checks still running",
                "ref": url,
                "due_at": at + TimeDelta::hours(1),
                "expires_at": at + FOLLOW_UP_LIFETIME,
                "source_run": "report-run",
                "attempt": 1,
            }])
        );
        assert_eq!(
            value["hold"],
            json!({
                "pr": "https://example.test/pull/7",
                "head": "0123456789abcdef0123456789abcdef01234567",
                "reason": "Release pending",
                "source_run": "report-run",
                "updated_at": at,
            })
        );
        assert_eq!(
            tern::detail::load(&paths, "other").await.unwrap()["hold"],
            Value::Null
        );
        assert_eq!(value["next_run"]["rescheduled"], false);
        let text = tern::detail::view(&value, None).plain(180);
        for phrase in [
            "Task memory",
            "Wait for CI",
            "Review the report after CI",
            "Pending follow-ups",
            "ci-report",
            "Checks still running",
            url,
            "Attempt",
        ] {
            assert!(text.contains(phrase), "{text}");
        }
        assert!(
            text.lines()
                .any(|line| line.contains("Agent follow-ups") && line.ends_with("On"))
        );

        let complete = |prefix: &str| {
            let line = format!(
                "reveil task follow-up cancel report --config \"{}\" --state-dir \"{}\" {prefix}",
                paths.config.display(),
                paths.state_dir.display(),
            );
            let argv =
                ["__complete_word__", "--shell", "fish", "--line", &line].map(OsString::from);
            completion::answer(&argv).unwrap()
        };
        assert_eq!(complete("ci-"), "ci-report\tChecks still running\n");
        assert_eq!(complete("ci-o"), "");

        // Editing execution inputs hides stale checks and marks the memory
        // even before a daemon reload.
        config::set_value(&paths.config, "task", Some("report"), "prompt", "New task").unwrap();
        let changed = tern::detail::load(&paths, "report").await.unwrap();
        assert_eq!(changed["memory"]["decision"], "Wait for CI");
        assert_eq!(changed["memory"]["task_changed"], true);
        assert_eq!(changed["follow_ups"], json!([]));
        assert_eq!(complete("ci-"), "");
    }
}
