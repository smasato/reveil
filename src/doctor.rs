//! Scheduler diagnostics. Shell startup and a notification handoff are explicit opt-ins.

use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use eyre::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::time::timeout;

use crate::{
    config, ipc,
    model::Command,
    notify::{self, FailureKind},
    paths::Paths,
    store::Store,
    tern::{self, Tern},
};

const IPC_TIMEOUT: Duration = Duration::from_secs(5);
const TERN_TIMEOUT: Duration = Duration::from_secs(2);
const SHELL_TIMEOUT: Duration = Duration::from_secs(5);
const NOTIFICATION_TEST_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Ok,
    Notice,
    Problem,
    Unchecked,
}

use Status::{Problem, Unchecked};

impl Status {
    fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Notice => "notice",
            Self::Problem => "problem",
            Self::Unchecked => "unchecked",
        }
    }
}

#[derive(Serialize)]
struct Check {
    name: &'static str,
    status: Status,
    message: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    hint: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    kind: Option<FailureKind>,
}

impl Check {
    fn new(name: &'static str, status: Status, message: &'static str) -> Self {
        Self {
            name,
            status,
            message,
            hint: None,
            path: None,
            kind: None,
        }
    }

    fn hint(mut self, hint: &'static str) -> Self {
        self.hint = Some(hint);
        self
    }

    fn path(mut self, path: String) -> Self {
        self.path = Some(path);
        self
    }
}

#[derive(Serialize)]
pub struct Report {
    checks: Vec<Check>,
}

impl Report {
    pub fn failed(&self) -> bool {
        self.checks.iter().any(|check| check.status == Problem)
    }
}

impl fmt::Display for Report {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, check) in self.checks.iter().enumerate() {
            if index != 0 {
                writeln!(out)?;
            }
            write!(
                out,
                "{} [{}]: {}",
                check.name,
                check.status.label(),
                check.message
            )?;
            if let Some(path) = &check.path {
                write!(out, " {path:?}")?;
            }
            if let Some(hint) = check.hint {
                write!(out, "\n  Hint: {hint}")?;
            }
        }
        Ok(())
    }
}

pub async fn run(paths: &Paths, login_shell: bool, test_notification: bool) -> Result<Report> {
    // Config errors can contain excerpts of the TOML, including prompts.
    let (configuration, needs_gh) = match config::load(&paths.config) {
        Ok(config) => (
            Check::new(
                "config",
                Status::Ok,
                "Configuration and task files are valid.",
            ),
            Some(config.tasks.values().any(|task| task.auto_clear_merged_pr)),
        ),
        Err(_) => (
            Check::new(
                "config",
                Problem,
                "Could not read or validate the configuration.",
            )
            .hint("Check the config and its task files with `reveil config check`."),
            None,
        ),
    };
    let mut checks = vec![
        configuration.path(display_path(&paths.config)),
        database(paths),
    ];
    let observed = launch_agent(paths, &mut checks, needs_gh).await;
    let daemon_verified = scheduler(paths, observed, needs_gh, &mut checks).await;
    checks.push(notification_test(paths, test_notification, daemon_verified).await);
    checks.push(omp(login_shell).await);
    Ok(Report { checks })
}

fn database(paths: &Paths) -> Check {
    let path = &paths.database;
    let name = "database";
    let invalid = || {
        Check::new(name, Problem, "Could not read the expected SQLite schema.")
            .hint("Check permissions and use a reveil version compatible with the existing state.")
    };
    // SQLite resolves symlinks before looking for the database's sidecars.
    let resolved = path
        .canonicalize()
        .and_then(|path| Ok((fs::metadata(&path)?, path)));
    let check = match resolved {
        Ok((meta, db)) if meta.is_file() && meta.len() > 0 => match sidecar_exists(&db, "-wal") {
            // SQLite can create WAL files even on a read-only connection.
            // Inspect the checkpoint only when there is no WAL to account for.
            Ok(false) => match Store::open_readonly_checkpoint(&db) {
                Ok(_) => Check::new(name, Status::Ok, "Checkpointed SQLite schema is readable."),
                Err(_) => invalid(),
            },
            Ok(true) => match sidecar_exists(&db, "-shm") {
                Ok(true) => match Store::open_readonly(&db) {
                    Ok(_) => Check::new(name, Status::Ok, "SQLite schema is readable."),
                    Err(_) => invalid(),
                },
                Ok(false) => Check::new(
                    name,
                    Unchecked,
                    "SQLite has a WAL but no shared-memory file.",
                )
                .hint("Check again after the daemon has opened or cleanly closed the database."),
                Err(_) => invalid(),
            },
            Err(_) => invalid(),
        },
        Err(error) if error.kind() == ErrorKind::NotFound => {
            Check::new(name, Unchecked, "No SQLite database exists yet.")
                .hint("The daemon initializes the database at first start.")
        }
        _ => invalid(),
    };
    check.path(display_path(path))
}

fn sidecar_exists(path: &Path, suffix: &str) -> std::io::Result<bool> {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    Path::new(&name).try_exists()
}

// The outer option records whether the service status also checked the socket.
async fn launch_agent(
    paths: &Paths,
    checks: &mut Vec<Check>,
    needs_gh: Option<bool>,
) -> Option<Option<Value>> {
    let name = "launch_agent";
    let path = "registered_path";
    #[cfg(target_os = "macos")]
    if let Ok(service) = crate::service::doctor_status(paths).await {
        checks.push(if service.running {
            Check::new(name, Status::Ok, "The managed LaunchAgent is running.")
        } else if service.loaded {
            Check::new(
                name,
                Problem,
                "The loaded LaunchAgent is not serving daemon IPC.",
            )
            .hint("Inspect its log with the path shown by `reveil service status`.")
        } else if service.installed {
            Check::new(name, Problem, "The installed LaunchAgent is not loaded.")
                .hint("Use `reveil service install` to load it if you want a managed daemon.")
        } else {
            Check::new(
                name,
                Unchecked,
                "No LaunchAgent is installed; a foreground daemon is also supported.",
            )
        });
        if let Some(path) = service.registered_path {
            registered_tools(
                OsStr::new(&path),
                std::env::var_os("PATH").as_deref(),
                needs_gh,
                checks,
            );
        } else {
            checks.push(Check::new(
                path,
                Unchecked,
                "There is no explicit registered PATH to compare.",
            ));
        }
        return Some(service.daemon);
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (paths, needs_gh);
    checks.push(if cfg!(target_os = "macos") {
        Check::new(name, Unchecked, "Could not verify LaunchAgent status.")
            .hint("Run `reveil service status` for launchd details.")
    } else {
        Check::new(name, Unchecked, "LaunchAgents are only available on macOS.")
    });
    checks.push(Check::new(
        path,
        Unchecked,
        "No verified LaunchAgent PATH to compare.",
    ));
    None
}

/// The plist can differ from both the current shell and an already-running
/// daemon. Check what the next launch would actually resolve.
#[cfg(target_os = "macos")]
fn registered_tools(
    path: &OsStr,
    cli_path: Option<&OsStr>,
    needs_gh: Option<bool>,
    checks: &mut Vec<Check>,
) {
    checks.push(if Some(path) == cli_path {
        Check::new(
            "registered_path",
            Status::Ok,
            "The registered PATH matches this CLI's PATH.",
        )
    } else {
        Check::new(
            "registered_path",
            Status::Notice,
            "The registered PATH differs from this CLI's PATH.",
        )
    });
    for (name, tool) in [
        ("registered_git", "git"),
        ("registered_wt", "wt"),
        ("registered_gh", "gh"),
    ] {
        if tool == "gh" && needs_gh != Some(true) {
            continue;
        }
        checks.push(match locate(Some(path), tool) {
            ToolPath::Found(found) => Check::new(name, Status::Ok, "Executable on the registered PATH.").path(found),
            ToolPath::Missing => Check::new(name, Problem, "Executable missing from the registered PATH.")
                .hint("Make the tool available and run `reveil service restart` from the intended environment."),
            ToolPath::Unchecked => Check::new(name, Unchecked, "The registered PATH contains a relative directory."),
        });
    }
}

async fn request(paths: &Paths, command: Command) -> Result<Option<Value>> {
    timeout(IPC_TIMEOUT, ipc::call_opt(paths, command)).await?
}

async fn scheduler(
    paths: &Paths,
    observed: Option<Option<Value>>,
    needs_gh: Option<bool>,
    checks: &mut Vec<Check>,
) -> bool {
    let name = "daemon";
    let status = match observed {
        Some(status) => Ok(status),
        None => request(paths, Command::Status).await,
    };
    let status = match status {
        Ok(Some(status)) => status,
        Ok(None) => {
            checks.push(
                Check::new(name, Problem, "The daemon is not running.")
                    .hint("Start it with `reveil daemon run` or `reveil service install`."),
            );
            skip_daemon_tools(checks, needs_gh, "The daemon is stopped.");
            return false;
        }
        Err(_) => {
            checks.push(Check::new(name, Problem, "The daemon did not return status over IPC.")
                .hint("Check the daemon's log and that the CLI and daemon use compatible reveil versions."));
            skip_daemon_tools(checks, needs_gh, "Daemon status could not be verified.");
            return false;
        }
    };
    let matches_path = |field: &str, path: &Path| {
        status[field]
            .as_str()
            .is_some_and(|value| Path::new(value) == path)
    };
    let pid = status["pid"].as_u64();
    if pid.is_none()
        || !matches_path("config", &paths.config)
        || !matches_path("state_dir", &paths.state_dir)
    {
        checks.push(
            Check::new(
                name,
                Problem,
                "The daemon did not confirm the selected config and state directory.",
            )
            .hint("Use the same `--config` and `--state-dir` as the daemon."),
        );
        skip_daemon_tools(
            checks,
            needs_gh,
            "The daemon identity could not be verified.",
        );
        return false;
    }
    checks.push(Check::new(
        name,
        Status::Ok,
        "The daemon answered for the selected config and state directory.",
    ));
    if !status["config_error"].is_null() {
        checks.push(
            Check::new(
                "daemon_config",
                Problem,
                "The daemon rejected its latest configuration.",
            )
            .hint("Correct the config and rerun doctor."),
        );
    }
    if !status["dispatch_suspended"].is_null() {
        checks.push(
            Check::new(
                "daemon_dispatch",
                Problem,
                "Automatic dispatch is suspended.",
            )
            .hint("Check the daemon log, fix the cause, then run `reveil daemon resume`."),
        );
    }
    let probe = match request(paths, Command::Doctor).await {
        Ok(Some(value)) => serde_json::from_value::<DaemonChecks>(value).ok(),
        _ => None,
    };
    let Some(probe) = probe.filter(|probe| Some(u64::from(probe.pid)) == pid) else {
        skip_daemon_tools(
            checks,
            needs_gh,
            "No diagnostics from this daemon; verify the CLI and daemon versions match.",
        );
        return true;
    };
    checks.push(tool_check("git", probe.git));
    checks.push(tool_check("wt", probe.wt));
    match needs_gh {
        Some(true) => checks.push(tool_check("gh", probe.gh)),
        Some(false) => {}
        None => checks.push(Check::new(
            "gh",
            Unchecked,
            "Could not determine whether the tasks require gh.",
        )),
    }
    let tern = if matches!(probe.tern_connection, TernConnection::NoExecutable) {
        Check::new(
            "tern",
            Problem,
            "The daemon cannot find an executable Tern CLI.",
        )
        .hint("Install Tern or make its CLI available to the daemon.")
    } else {
        Check::new("tern", Status::Ok, "Tern CLI resolved by the daemon.")
    };
    checks.push(tern.path(probe.tern_path));
    let name = "tern_connection";
    checks.push(match probe.tern_connection {
        TernConnection::NoExecutable => Check::new(name, Unchecked, "No executable Tern CLI to query."),
        TernConnection::Unreachable => Check::new(
            name,
            Problem,
            "Tern did not answer the daemon's read-only inspection.",
        )
        .hint("Open Tern in the same user session and check that its CLI can inspect the first window."),
        TernConnection::SessionAbsent => Check::new(
            name,
            Status::Ok,
            "Tern answered; the configured session can be created on the first run.",
        ),
        TernConnection::SessionPresent => Check::new(
            name,
            Status::Ok,
            "Tern answered and the configured session exists.",
        ),
    });
    true
}

async fn notification_test(paths: &Paths, opt_in: bool, daemon_verified: bool) -> Check {
    let name = "notification_test";
    if !opt_in {
        return Check::new(name, Unchecked, "No notification test requested.")
            .hint("Use `reveil doctor --test-notification` to send one sample notification.");
    }
    let unavailable = || {
        Check::new(
            name,
            Problem,
            "No notification sent: a verified daemon is required.",
        )
        .hint("Start the daemon for the selected config and state directory, then retry.")
    };
    if !daemon_verified {
        return unavailable();
    }
    let no_result = || {
        Check::new(
            name,
            Problem,
            "The daemon did not report a notification test result.",
        )
        .hint("Check the CLI and daemon versions before retrying; the sample may already have been sent.")
    };
    let outcome = match timeout(
        NOTIFICATION_TEST_TIMEOUT,
        ipc::call_opt(paths, Command::TestNotification),
    )
    .await
    {
        Ok(Ok(Some(value))) => match notify::test_handoff(&value) {
            Ok(outcome) => outcome,
            Err(_) => return no_result(),
        },
        Ok(Ok(None)) => return unavailable(),
        _ => return no_result(),
    };
    match outcome {
        Ok(()) => Check::new(
            name,
            Status::Ok,
            "The daemon handed the sample to macOS; display was not verified.",
        )
        .hint("If it did not appear, check macOS notification settings and Focus."),
        Err(kind) => {
            let message = match kind {
                FailureKind::EnvironmentUnavailable => {
                    "The daemon's notification environment is unavailable."
                }
                FailureKind::MissingExecutable => "The daemon could not find osascript.",
                FailureKind::PermissionDenied => "The daemon was not permitted to run osascript.",
                FailureKind::SpawnFailed => "The daemon could not run osascript.",
                FailureKind::Timeout => "osascript did not finish in time.",
                FailureKind::NonzeroExit => "osascript did not accept the notification handoff.",
            };
            let mut check = Check::new(name, Problem, message);
            check.kind = Some(kind);
            check
        }
    }
}

fn skip_daemon_tools(checks: &mut Vec<Check>, needs_gh: Option<bool>, reason: &'static str) {
    checks.extend(
        ["git", "wt", "gh", "tern", "tern_connection"]
            .into_iter()
            .filter(|name| *name != "gh" || needs_gh != Some(false))
            .map(|name| Check::new(name, Unchecked, reason)),
    );
}

fn tool_check(name: &'static str, tool: ToolPath) -> Check {
    match tool {
        ToolPath::Found(path) => Check::new(
            name,
            Status::Ok,
            "Executable resolved on the daemon's PATH.",
        )
        .path(path),
        ToolPath::Missing => {
            let cli = locate(std::env::var_os("PATH").as_deref(), name);
            let message = if matches!(cli, ToolPath::Found(_)) {
                "Available to this CLI, but missing from the daemon's PATH."
            } else {
                "No executable found on the daemon's PATH."
            };
            Check::new(name, Problem, message)
                .hint("Install the tool if needed and make it available on the daemon's PATH; for a LaunchAgent, use `reveil service restart` from the intended environment.")
        }
        ToolPath::Unchecked => Check::new(
            name,
            Unchecked,
            "Cannot resolve a tool reliably from an unset or relative daemon PATH.",
        )
        .hint("Use absolute directories in the daemon's PATH."),
    }
}

async fn omp(opt_in: bool) -> Check {
    let name = "omp";
    if !opt_in {
        return Check::new(name, Unchecked, "Login shell not started.")
            .hint("Use `reveil doctor --login-shell` to check omp; it runs shell startup files.");
    }
    let mut command = tokio::process::Command::new(tern::login_shell());
    command
        .args([tern::LOGIN_SHELL_FLAGS, "command -v omp >/dev/null 2>&1"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    match timeout(SHELL_TIMEOUT, command.status()).await {
        Ok(Ok(status)) if status.success() => {
            Check::new(name, Status::Ok, "This CLI's login shell resolved omp.")
        }
        Ok(Ok(_)) => Check::new(name, Problem, "This CLI's login shell did not resolve omp.")
            .hint("Install omp or make it available in your login shell's startup configuration."),
        _ => Check::new(
            name,
            Unchecked,
            "Could not start or finish the login-shell check.",
        )
        .hint("Check the configured shell and its startup files."),
    }
}

#[derive(Deserialize, Serialize)]
struct DaemonChecks {
    pid: u32,
    git: ToolPath,
    wt: ToolPath,
    gh: ToolPath,
    tern_path: String,
    tern_connection: TernConnection,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum ToolPath {
    Found(String),
    Missing,
    Unchecked,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum TernConnection {
    NoExecutable,
    Unreachable,
    SessionAbsent,
    SessionPresent,
}

/// Probe in the running daemon, without running tools or a login shell.
pub async fn daemon_checks(paths: &Paths, session: &str) -> Result<Value> {
    let path = std::env::var_os("PATH");
    let path = path.as_deref();
    let tern = Tern::new(session, &paths.runs_dir)?;
    let tern_connection = if executable(tern.executable()) {
        match timeout(TERN_TIMEOUT, tern.configured_session_exists()).await {
            Ok(Ok(true)) => TernConnection::SessionPresent,
            Ok(Ok(false)) => TernConnection::SessionAbsent,
            _ => TernConnection::Unreachable,
        }
    } else {
        TernConnection::NoExecutable
    };
    Ok(serde_json::to_value(DaemonChecks {
        pid: std::process::id(),
        git: locate(path, "git"),
        wt: locate(path, "wt"),
        gh: locate(path, "gh"),
        tern_path: display_path(tern.executable()),
        tern_connection,
    })?)
}

fn locate(path: Option<&OsStr>, name: &str) -> ToolPath {
    let Some(path) = path else {
        return ToolPath::Unchecked;
    };
    // Worktree and gh commands run in a repo, not the scheduler's cwd.
    for dir in std::env::split_paths(path) {
        if !dir.is_absolute() {
            return ToolPath::Unchecked;
        }
        let candidate = dir.join(name);
        if executable(&candidate) {
            return ToolPath::Found(display_path(&candidate));
        }
    }
    ToolPath::Missing
}

fn executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

fn display_path(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn registered_path_can_lack_wt_even_when_the_cli_and_live_daemon_have_it() {
        let root = tempfile::tempdir().unwrap();
        let registered = root.path().join("registered");
        fs::create_dir(&registered).unwrap();
        std::os::unix::fs::symlink("/bin/sh", registered.join("git")).unwrap();
        std::os::unix::fs::symlink("/bin/sh", root.path().join("wt")).unwrap();
        let live = std::env::join_paths([root.path(), &registered]).unwrap();
        let mut checks = vec![tool_check("wt", locate(Some(&live), "wt"))];
        registered_tools(
            registered.as_os_str(),
            Some(&live),
            Some(false),
            &mut checks,
        );
        let report = Report { checks };
        assert!(report.failed());
        let status = |name| {
            report
                .checks
                .iter()
                .find(|c| c.name == name)
                .unwrap()
                .status
                .label()
        };
        assert_eq!(status("wt"), "ok");
        assert_eq!(status("registered_git"), "ok");
        assert_eq!(status("registered_wt"), "problem");
        assert_eq!(status("registered_path"), "notice");
    }
}
