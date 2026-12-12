//! The `reveil` command line: a thin, honest client over config, store and
//! daemon IPC.
//!
//! Mutating task state edits the TOML config through [`crate::config`] and
//! then asks an already-running daemon to reload — it never starts the
//! daemon. Operational commands go over the private socket through
//! [`crate::ipc`]; `history` and `show` fall back to the on-disk store only
//! when no daemon is provably running.

mod tern;

use crate::paths::Paths;
use crate::{config, daemon, ipc, schedule, service, store::Store};
use eyre::{Context, Result, bail, eyre};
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

static STDOUT_CLOSED: AtomicBool = AtomicBool::new(false);
static STDOUT_FAILED: AtomicBool = AtomicBool::new(false);

fn write_stdout(text: std::fmt::Arguments<'_>) {
    use std::io::Write;
    if STDOUT_CLOSED.load(Ordering::Relaxed) {
        return;
    }
    if let Err(error) = std::io::stdout().lock().write_fmt(text) {
        STDOUT_CLOSED.store(true, Ordering::Relaxed);
        // A reader that stopped early (`| head`) is not a failure.
        if error.kind() != std::io::ErrorKind::BrokenPipe {
            eprintln!("reveil: cannot write to stdout: {error}");
            STDOUT_FAILED.store(true, Ordering::Relaxed);
        }
    }
}

/// Whether output was lost to an error other than a closed reader; the
/// command's work still completed, but its exit status must not claim success.
pub fn output_failed() -> bool {
    STDOUT_FAILED.load(Ordering::Relaxed)
}

/// Schedule recurring omp agent runs in Tern tabs.
///
/// reveil's daemon dispatches configured tasks on their RRULE schedule into
/// Tern tabs. This CLI edits the config, inspects runs and talks to a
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
    /// Browse tasks, upcoming schedules, runs, history and locks in a live Tern dashboard.
    Ui,
    /// Inspect and edit the TOML config.
    Config(ConfigCmd),
    /// Manage scheduled tasks.
    Task(TaskCmd),
    /// Start one task run now, even if the task is disabled.
    ///
    /// The run goes through the daemon and counts against its concurrency
    /// limit; it does not change the task's schedule.
    Run(RunCmd),
    /// Resume an interrupted or timed-out run in a new time budget.
    Resume(RunRef),
    /// Interrupt a running agent, keeping its conversation and work.
    Interrupt(RunRef),
    /// Clear a run that is blocking its task after failure or interruption.
    ///
    /// Clearing releases the task so future schedules may proceed; it does
    /// not remove the run from history.
    Clear(RunRef),
    /// Show scheduler status: tracked runs, occupancy and config health.
    Status,
    /// List recorded runs, newest first.
    History(HistoryCmd),
    /// Show one run with its event log.
    Show(RunRef),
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
    /// Set one field in the settings or defaults table.
    ///
    /// FIELD is the TOML key: settings accepts max_concurrent and
    /// tern_session; defaults accepts repo, base_remote, base_branch,
    /// timezone, timeout, model, thinking, reschedule, reschedule_min and
    /// reschedule_max. Durations take humantime ("2h") or seconds ("7200");
    /// an empty VALUE removes optional fields like model or thinking.
    Set(ConfigSet),
    /// Open the config file in $VISUAL or $EDITOR, then validate it.
    Edit,
}

#[derive(Debug, Args)]
struct ConfigSet {
    /// Table to edit.
    #[usage(choices("settings", "defaults"))]
    scope: String,
    /// Field name inside the table.
    field: String,
    /// New value, typed according to the field.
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
    /// List configured tasks with their next scheduled run.
    List(ListCmd),
    /// Inspect effective settings, prompt and recent runs for a task.
    Show(TaskRef),
    /// Add a disabled task; enable it separately with `task enable`.
    Add(Box<TaskAdd>),
    /// Set one field on a task: description, prompt, enabled, repo,
    /// base_remote, base_branch, timezone, timeout, model, thinking,
    /// reschedule, reschedule_min, reschedule_max, rrule or dtstart.
    Set(TaskSet),
    /// Remove a task from the config; its history is kept.
    Remove(TaskRemove),
    /// Enable a task's schedule.
    Enable(TaskRef),
    /// Disable a task's schedule without deleting it.
    Disable(TaskRef),
    /// Replace a task's next run once, or clear that replacement.
    ///
    /// reveil skips the regular occurrences until the given time, starts
    /// the task once, then returns to the regular schedule. It works on any
    /// enabled task without reschedule bounds; a schedule change, disabling
    /// or removing the task discards it. Needs the running daemon.
    Reschedule(TaskReschedule),
}

#[derive(Debug, Args)]
struct TaskReschedule {
    /// Task key.
    #[usage(value_name = "TASK", complete = complete_tasks)]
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
}

#[derive(Debug, Args)]
struct TaskAdd {
    /// Unique key naming the task; renaming later creates a different task.
    #[usage(value_name = "TASK")]
    id: String,
    /// Instructions the agent executes, stored inline in the config.
    #[usage(long)]
    prompt: String,
    /// RFC 5545 recurrence body, e.g. "FREQ=DAILY;INTERVAL=1".
    #[usage(long)]
    rrule: String,
    /// Fixed first occurrence, timezone-local: "2025-10-01T08:00:04".
    #[usage(long)]
    dtstart: String,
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
    /// omp thinking level: off, minimal, low, medium, high, xhigh, max, auto.
    #[usage(
        long,
        choices("off", "minimal", "low", "medium", "high", "xhigh", "max", "auto")
    )]
    thinking: Option<String>,
    /// Task file to add the task to, e.g. "deps" for tasks/deps.toml next to
    /// the config; created when missing. Omit to use the config file itself.
    #[usage(long, value_name = "NAME")]
    file: Option<String>,
}

#[derive(Debug, Args)]
struct TaskSet {
    /// Task key to change.
    #[usage(value_name = "TASK", complete = complete_tasks)]
    task: String,
    /// Field name on the task.
    field: String,
    /// New value, typed according to the field; "" removes model/thinking.
    value: String,
}

#[derive(Debug, Args)]
struct TaskRemove {
    /// Task key to remove.
    #[usage(value_name = "TASK", complete = complete_tasks)]
    task: String,
    /// Do not ask for confirmation.
    #[usage(short = 'y', long)]
    yes: bool,
}

#[derive(Debug, Args)]
struct TaskRef {
    /// Task key.
    #[usage(value_name = "TASK", complete = complete_tasks)]
    task: String,
}

#[derive(Debug, Args)]
struct RunCmd {
    /// Task key to run.
    #[usage(value_name = "TASK", complete = complete_tasks)]
    task: String,
}

#[derive(Debug, Args)]
struct RunRef {
    /// Run identifier.
    #[usage(value_name = "RUN", complete = complete_runs)]
    run: String,
}

#[derive(Debug, Args)]
struct ListCmd {
    /// Search, filter and sort in Tern.
    #[usage(short = 'i', long)]
    interactive: bool,
}

#[derive(Debug, Args)]
struct HistoryCmd {
    /// Open run details by selecting a row in Tern.
    #[usage(short = 'i', long)]
    interactive: bool,
    /// Restrict history to one task.
    #[usage(value_name = "TASK", complete = complete_tasks)]
    task: Option<String>,
    /// Most runs to list.
    #[usage(long, default = "20")]
    limit: usize,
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
    /// Resume automatic dispatch after repeated startup failures suspended it.
    ///
    /// The daemon suspends dispatch when several runs in a row fail to start;
    /// `daemon status` shows why. Fix the cause first: occurrences skipped
    /// meanwhile are not caught up.
    Resume,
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
struct LockAcquire {
    /// Lock name, e.g. "ui-verify".
    #[usage(value_name = "NAME")]
    name: String,
    /// Run that takes the lock; it must be starting or working.
    #[usage(long, value_name = "RUN", complete = complete_runs)]
    run: String,
    /// How long to wait for another holder, like "30m"; omit to try once.
    #[usage(long, value_name = "DURATION")]
    wait: Option<String>,
}

#[derive(Debug, Args)]
struct LockRelease {
    /// Lock name.
    #[usage(value_name = "NAME")]
    name: String,
    /// Run that holds the lock.
    #[usage(long, value_name = "RUN", complete = complete_lock_holders)]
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
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "launch")
    {
        crate::launch::guard(std::env::args_os().skip(1).collect());
    }
    let cli = Cli::parse();
    let json = cli.json;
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
            tern::dashboard::open(&paths, None).await
        }
        Some(Commands::Config(command)) => config_command(command, &paths, json).await,
        Some(Commands::Task(command)) => task_command(command, &paths, json).await,
        Some(Commands::Run(command)) => {
            dispatch(
                &paths,
                crate::model::Command::Run {
                    task_id: command.task,
                },
                json,
            )
            .await
        }
        Some(Commands::Resume(command)) => {
            dispatch(
                &paths,
                crate::model::Command::Resume {
                    run_id: command.run,
                },
                json,
            )
            .await
        }
        Some(Commands::Interrupt(command)) => {
            dispatch(
                &paths,
                crate::model::Command::Interrupt {
                    run_id: command.run,
                    expected: None,
                },
                json,
            )
            .await
        }
        Some(Commands::Clear(command)) => {
            dispatch(
                &paths,
                crate::model::Command::Clear {
                    run_id: command.run,
                },
                json,
            )
            .await
        }
        Some(Commands::Status) => {
            let result = ipc::call(&paths, crate::model::Command::Status).await?;
            tern::emit(json, &result, tern::status)
        }
        Some(Commands::History(command)) => history(command, &paths, json).await,
        Some(Commands::Show(command)) => show(&command.run, &paths, json).await,
        Some(Commands::Daemon(command)) => daemon_command(command, paths, json).await,
        Some(Commands::Service(command)) => service_command(command, &paths, json).await,
        Some(Commands::Lock(command)) => lock_command(command, &paths, json).await,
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

/// Exit status of `lock acquire` when the wait ends without the lock.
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

/// Send one daemon command and print its result; never starts the daemon.
async fn dispatch(paths: &Paths, command: crate::model::Command, json: bool) -> Result<()> {
    let result = ipc::call(paths, command).await?;
    emit(json, &result, || print_value(&result))
}

async fn config_command(command: ConfigCmd, paths: &Paths, json: bool) -> Result<()> {
    match command.command {
        None => Ok(()),
        Some(ConfigSub::Init) => {
            config::initialize(&paths.config)
                .wrap_err_with(|| format!("initialize {}", paths.config.display()))?;
            emit(
                json,
                &json!({"path": paths.config.display().to_string()}),
                || outln!("created {}", paths.config.display()),
            )
        }
        Some(ConfigSub::Check) => {
            let config = config::load(&paths.config)
                .wrap_err_with(|| format!("invalid config {}", paths.config.display()))?;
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
                    .wrap_err_with(|| format!("invalid config {}", paths.config.display()))?;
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
                .wrap_err_with(|| format!("cannot set {scope}.{field}"))?;
            emit(
                json,
                &json!({"scope": &scope, "field": &field, "value": &value}),
                || outln!("set {scope}.{field} in {}", paths.config.display()),
            )?;
            after_config_change(paths, json).await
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
                Ok(_) => after_config_change(paths, json).await,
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
        bail!(
            "no config file at {}; create one with `reveil config init`",
            paths.config.display()
        );
    }
    Ok(())
}

async fn task_command(command: TaskCmd, paths: &Paths, json: bool) -> Result<()> {
    match command.command {
        None => Ok(()),
        Some(TaskSub::List(cmd)) if cmd.interactive && !json => {
            tern::dashboard::open(paths, None).await
        }
        Some(TaskSub::List(_)) => task_list(paths, json),
        Some(TaskSub::Show(cmd)) => {
            let value = tern::detail::load(paths, &cmd.task).await?;
            if !json && let Some(session) = tern::connect()? {
                return tern::render(session, tern::detail::view(&value, None));
            }
            emit(json, &value, || {
                print_value(&value["task"]);
                outln!("next run: {}", field(&value["next_run"], "label"));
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
            let mut fields = BTreeMap::from([
                ("prompt".to_string(), add.prompt),
                ("rrule".to_string(), add.rrule),
                ("dtstart".to_string(), add.dtstart),
            ]);
            for (key, value) in [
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
                .wrap_err_with(|| format!("cannot add task {id}"))?;
            let file = source_label(paths, &config::task_file(&paths.config, &id)?);
            emit(
                json,
                &json!({"task": &id, "enabled": false, "file": &file}),
                || {
                    outln!(
                        "added task {id} to {file} (disabled; enable with `reveil task enable {id}`)"
                    )
                },
            )?;
            after_config_change(paths, json).await
        }
        Some(TaskSub::Set(set)) => {
            require_config(paths)?;
            let TaskSet { task, field, value } = set;
            config::set_value(&paths.config, "task", Some(&task), &field, &value)
                .wrap_err_with(|| format!("cannot set {field} on task {task}"))?;
            emit(
                json,
                &json!({"task": &task, "field": &field, "value": &value}),
                || outln!("set {field} on task {task}"),
            )?;
            after_config_change(paths, json).await
        }
        Some(TaskSub::Remove(remove)) => {
            require_config(paths)?;
            let config = config::load(&paths.config)
                .wrap_err_with(|| format!("cannot load config {}", paths.config.display()))?;
            let Some(file) = config.sources.get(&remove.task) else {
                bail!("no task {} in {}", remove.task, paths.config.display());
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
            emit(json, &json!({"removed": &remove.task}), || {
                outln!("removed task {}", remove.task)
            })?;
            after_config_change(paths, json).await
        }
        Some(TaskSub::Enable(TaskRef { task })) => set_enabled(&task, true, paths, json).await,
        Some(TaskSub::Disable(TaskRef { task })) => set_enabled(&task, false, paths, json).await,
        Some(TaskSub::Reschedule(reschedule)) => task_reschedule(reschedule, paths, json).await,
    }
}

async fn task_reschedule(command: TaskReschedule, paths: &Paths, json: bool) -> Result<()> {
    let TaskReschedule {
        task,
        after,
        at,
        clear,
        reason,
    } = command;
    let due_at = match (after, at, clear) {
        (Some(after), None, false) => {
            let delay = humantime::parse_duration(after.trim())
                .wrap_err("--after must be a duration like 30m or 2d")?;
            let delay = chrono::TimeDelta::from_std(delay).wrap_err("--after is out of range")?;
            Some(
                chrono::Utc::now()
                    .checked_add_signed(delay)
                    .ok_or_else(|| eyre!("--after is out of range"))?,
            )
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
    let request = crate::model::Command::Reschedule {
        task_id: task.clone(),
        due_at,
        reason,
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
}

async fn set_enabled(task: &str, enabled: bool, paths: &Paths, json: bool) -> Result<()> {
    write_enabled(task, enabled, paths)?;
    emit(json, &json!({"task": task, "enabled": enabled}), || {
        outln!(
            "{} task {task}",
            if enabled { "enabled" } else { "disabled" }
        )
    })?;
    after_config_change(paths, json).await
}

/// Config changed on disk; ask a running daemon to pick it up.
///
/// Best-effort by design: a stopped daemon keeps the persisted change and
/// loads it at next start, while reload failures are surfaced but never
/// turn an already-written edit into an error.
async fn after_config_change(paths: &Paths, json: bool) -> Result<()> {
    match ipc::call_opt(paths, crate::model::Command::Reload).await {
        Ok(Some(_)) => {
            if !json {
                outln!("reloaded running daemon");
            }
        }
        Ok(None) => {
            if !json {
                outln!("daemon not running; change applies at next start");
            }
        }
        Err(error) => {
            eprintln!("reveil: config saved, but daemon reload failed: {error:#}");
        }
    }
    Ok(())
}

struct TaskRow {
    id: String,
    description: String,
    enabled: bool,
    timeout_secs: u64,
    next: Option<chrono::DateTime<chrono::Utc>>,
    label: String,
    rescheduled: bool,
    model: Option<String>,
    thinking: Option<String>,
    advisor: Option<String>,
    repo: String,
    timeout: String,
}

fn task_data(paths: &Paths) -> Result<(config::Config, BTreeMap<String, crate::model::Override>)> {
    let config = config::load(&paths.config)
        .wrap_err_with(|| format!("cannot load config {}", paths.config.display()))?;
    // Only overrides the daemon would still honor; it discards the rest.
    let overrides: BTreeMap<String, crate::model::Override> = saved_overrides(paths)
        .into_iter()
        .filter(|value| {
            value
                .invalid_for(config.tasks.get(&value.task_id))
                .is_none()
        })
        .map(|value| (value.task_id.clone(), value))
        .collect();
    Ok((config, overrides))
}

fn task_list(paths: &Paths, json: bool) -> Result<()> {
    let (config, overrides) = task_data(paths)?;
    if json {
        let mut tasks = tasks_json(&config, paths);
        if let Value::Object(map) = &mut tasks {
            for (id, value) in &overrides {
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
    let rows = task_rows(config.tasks, &overrides);
    if let Some(session) = tern::connect()? {
        return tern::render(session, tern::tasks::tasks_view(&rows));
    }
    let rows = rows
        .into_iter()
        .map(|row| {
            let source = config
                .sources
                .get(&row.id)
                .map(|file| source_label(paths, file))
                .unwrap_or_default();
            vec![
                row.id,
                row.enabled.to_string(),
                row.label,
                source,
                row.repo,
                row.timeout,
                truncate(&row.description, 48),
            ]
        })
        .collect::<Vec<_>>();
    print_table(
        &[
            "ID",
            "ENABLED",
            "NEXT RUN",
            "FILE",
            "REPO",
            "TIMEOUT",
            "DESCRIPTION",
        ],
        &rows,
        "",
    );
    Ok(())
}

fn task_rows(
    tasks: BTreeMap<String, crate::model::Task>,
    overrides: &BTreeMap<String, crate::model::Override>,
) -> Vec<TaskRow> {
    let now = chrono::Utc::now();
    let mut rows = tasks
        .into_values()
        .map(|task| {
            let scheduled = overrides.get(&task.id);
            let (next, label) = task_next(&task, scheduled, now);
            TaskRow {
                id: task.id,
                description: task.description,
                enabled: task.enabled,
                timeout_secs: task.timeout_secs,
                next,
                label,
                rescheduled: scheduled.is_some(),
                model: task.model,
                thinking: task.thinking,
                advisor: task.advisor_model,
                repo: repo_label(&task.repo),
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
fn saved_overrides(paths: &Paths) -> Vec<crate::model::Override> {
    match paths.database.try_exists() {
        Ok(true) => {}
        _ => return Vec::new(),
    }
    match Store::open_readonly(&paths.database).and_then(|store| store.overrides()) {
        Ok(overrides) => overrides,
        Err(error) => {
            eprintln!("reveil: rescheduled next runs unavailable: {error:#}");
            Vec::new()
        }
    }
}

async fn history(command: HistoryCmd, paths: &Paths, json: bool) -> Result<()> {
    if command.interactive && !json {
        return tern::dashboard::open(paths, Some(command)).await;
    }
    let value = history_data(paths, command.task.as_deref(), command.limit, false).await?;
    tern::emit(json, &value, tern::history)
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

async fn show(run_id: &str, paths: &Paths, json: bool) -> Result<()> {
    let value = load_run(run_id, paths).await?;
    tern::emit(json, &value, tern::show)
}

async fn load_run(run_id: &str, paths: &Paths) -> Result<Value> {
    let request = crate::model::Command::Show {
        run_id: run_id.to_string(),
    };
    if let Some(result) = ipc::call_opt(paths, request).await? {
        return Ok(result);
    }
    let store = offline_store(paths)?;
    let run = store
        .get(run_id)?
        .ok_or_else(|| eyre!("no run {run_id} in {}", paths.database.display()))?;
    let events = store.events(run_id)?;
    Ok(json!({"run": run, "events": events}))
}

fn offline_store(paths: &Paths) -> Result<Store> {
    if !paths.database.try_exists()? {
        bail!(
            "daemon is not running and no history exists yet ({}); start it with `reveil daemon run`",
            paths.database.display()
        );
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
                    outln!(
                        "reveil daemon is not running (socket: {})",
                        paths.socket.display()
                    );
                    std::process::exit(1);
                }
            }
        }
        Some(DaemonSub::Stop) => dispatch(&paths, crate::model::Command::Stop, json).await,
        Some(DaemonSub::Resume) => {
            let result = ipc::call(&paths, crate::model::Command::ResumeDispatch).await?;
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
    if json_mode {
        outln!("{}", serde_json::to_string_pretty(detail)?);
    } else {
        human();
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
        let rows = items.iter().map(run_row).collect::<Vec<_>>();
        print_table(
            &[
                "ID",
                "TASK",
                "STATUS",
                "BRANCH",
                "SCHEDULED",
                "STARTED",
                "DEADLINE",
                "RELEASED",
            ],
            &rows,
            "",
        );
    } else {
        for item in items {
            outln!("{}", compact(item));
        }
    }
}

fn run_row(run: &Value) -> Vec<String> {
    let mut row = ["id", "task_id", "status"]
        .iter()
        .map(|key| truncate(&field(run, key), 30))
        .collect::<Vec<_>>();
    // Branch names are copied into git/gh commands, so they are never cut.
    let branch = field(run, "branch");
    row.push(if branch.is_empty() {
        "-".to_string()
    } else {
        branch
    });
    row.extend(
        ["scheduled_at", "started_at", "deadline", "released"]
            .iter()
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
    for key in [
        "id",
        "task_id",
        "status",
        "manual",
        "scheduled_at",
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
    for key in ["artifacts", "target", "native_session"] {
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

fn completion_path(
    ctx: &usage_rs::complete::CompleteCtx<'_>,
    flag: &str,
    env: &str,
) -> Option<PathBuf> {
    let mut path = None;
    let mut iter = ctx.words.iter().take(ctx.cword).skip(1);
    while let Some(word) = iter.next() {
        if word == "--" {
            break;
        }
        let (name, value) = match word.split_once('=') {
            Some(pair) => pair,
            None if matches!(word.as_str(), "--config" | "--state-dir") => {
                let Some(value) = iter.next() else { break };
                (word.as_str(), value.as_str())
            }
            None => continue,
        };
        if name == flag && !value.is_empty() {
            path = Some(value);
        }
    }
    path.map(PathBuf::from).or_else(|| {
        std::env::var_os(env)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    })
}

fn completion_store(ctx: &usage_rs::complete::CompleteCtx<'_>) -> Result<Store> {
    let state_dir = completion_path(ctx, "--state-dir", "REVEIL_STATE_DIR");
    Store::open_readonly(&Paths::new(None, state_dir)?.database)
}

fn complete_runs<P>(
    _partial: &P,
    ctx: &usage_rs::complete::CompleteCtx<'_>,
) -> Vec<usage_rs::complete::Candidate<'static>> {
    use crate::store::RunSelection;

    let selection = match ctx.command_path.last().map(|(cmd, _)| cmd.name) {
        Some("show") => RunSelection::History,
        Some("resume") => RunSelection::Resumable,
        Some("interrupt") => RunSelection::Interruptible,
        Some("clear") => RunSelection::Clearable,
        Some("acquire") => RunSelection::Running,
        _ => return Vec::new(),
    };
    completion_store(ctx)
        .and_then(|store| store.run_choices(selection, ctx.prefix))
        .unwrap_or_default()
        .into_iter()
        .map(|(id, task, status)| {
            usage_rs::complete::Candidate::described(id, format!("{task} ({status:?})"))
        })
        .collect()
}

fn complete_lock_holders(
    partial: &<LockRelease as usage_rs::spec::CommandArgs>::Partial,
    ctx: &usage_rs::complete::CompleteCtx<'_>,
) -> Vec<usage_rs::complete::Candidate<'static>> {
    let Ok(store) = completion_store(ctx) else {
        return Vec::new();
    };
    store
        .locks()
        .unwrap_or_default()
        .into_iter()
        .filter(|lock| partial.name.is_empty() || lock.name.as_bytes() == partial.name)
        .map(|lock| usage_rs::complete::Candidate::described(lock.run_id, lock.name))
        .collect()
}

fn complete_tasks<P>(
    _partial: &P,
    ctx: &usage_rs::complete::CompleteCtx<'_>,
) -> Vec<usage_rs::complete::Candidate<'static>> {
    let config_path = completion_path(ctx, "--config", "REVEIL_CONFIG");
    let Ok(paths) = Paths::new(config_path, None) else {
        return Vec::new();
    };
    let Ok(config) = config::load(&paths.config) else {
        return Vec::new();
    };
    config
        .tasks
        .into_iter()
        .map(|(id, task)| {
            let description = task.description.trim();
            if description.is_empty() {
                usage_rs::complete::Candidate::new(id)
            } else {
                usage_rs::complete::Candidate::described(id, description)
            }
        })
        .collect()
}
