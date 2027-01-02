//! One permitted start of an agent, and what that start reports back.
//!
//! A terminal multiplexer may run a pane's command line again on its own:
//! after its daemon restarts, or when the agent forks into a new pane. Such
//! a start would resume or replace a run's conversation without reveil
//! deciding to. So reveil never puts the agent's command in a pane directly.
//! It puts `reveil launch <DIR> -- <COMMAND>` there, after [`permit`] wrote
//! a permit for exactly that command line into the fresh launch directory
//! `DIR`. The guard ([`guard`]) takes the permit, compares the command line
//! it was started with, and only then becomes the command. Every other
//! start, including a second run of the same command line and one with
//! arguments added, ends with exit code [`REFUSED`] and a line in
//! `refusals.jsonl`.
//!
//! Files in a launch directory:
//!
//! - `permit.json`: the permitted command line, until the guard takes it.
//! - `consumed.json`: the taken permit.
//! - `started.json`: the process the guard became ([`Started`]).
//! - `refusals.jsonl`: one [`Refusal`] per refused start.
//! - `state.json`: written by the omp extension ([`EXTENSION`]) from inside
//!   the agent ([`State`]).

use chrono::{DateTime, Utc};
use eyre::{Context, Result, bail, eyre};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};

use crate::model::Approval;

/// Exit code of a refused start (`EX_TEMPFAIL`).
pub const REFUSED: i32 = 75;

/// The omp extension that reports [`State`]; see [`write_extension`].
pub const EXTENSION: &str = include_str!("launch/extension.ts");

const PERMIT: &str = "permit.json";
const CONSUMED: &str = "consumed.json";
const STARTED: &str = "started.json";
const REFUSALS: &str = "refusals.jsonl";
const STATE: &str = "state.json";

#[derive(Debug, Serialize, Deserialize)]
struct Permit {
    launch_id: String,
    /// The guard's own arguments: `launch`, the directory, `--`, the command.
    argv: Vec<String>,
}

/// The process a permitted start became.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Started {
    pub launch_id: String,
    pub pid: u32,
    /// `TERN_PANE` of the pane the guard ran in.
    pub tern_pane: Option<String>,
    pub at: DateTime<Utc>,
}

/// A start the guard refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refusal {
    pub at: DateTime<Utc>,
    pub reason: String,
    pub pid: u32,
    /// `TERN_PANE` of the pane the refused start ran in.
    pub tern_pane: Option<String>,
    pub argv: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Idle,
    Working,
    Shutdown,
}

/// A conversation that replaced the launch's own despite the extension.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Moved {
    pub event: String,
    pub session_file: Option<PathBuf>,
    pub at: DateTime<Utc>,
}

/// What the extension last reported from inside the agent.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct State {
    pub launch_id: String,
    pub pid: u32,
    /// Grows by one with every report.
    pub seq: u64,
    pub updated_at: DateTime<Utc>,
    pub phase: Phase,
    /// The conversation the agent started with.
    pub session_file: Option<PathBuf>,
    pub session_id: Option<String>,
    /// Finished agent loops.
    pub turns: u64,
    /// One-use address for delivering a prompt without touching the editor.
    pub resume_key: Option<String>,
    /// How the last finished loop ended, e.g. `stop` or `aborted`.
    pub stop_reason: Option<String>,
    /// Tool calls waiting for a human's approval.
    pub approvals: Vec<String>,
    /// Optional detail for the oldest call in `approvals`.
    #[serde(default, deserialize_with = "deserialize_approval")]
    approval: Option<ApprovalReport>,
    /// Cancelled attempts to replace the conversation.
    pub blocked: u64,
    /// Replacements that were not cancelled. Not empty means the agent no
    /// longer runs the conversation in `session_file`.
    pub moved: Vec<Moved>,
}

impl State {
    /// The oldest pending approval as reported by omp, if it sent details.
    pub fn approval(&self) -> Option<Approval> {
        if self.phase != Phase::Working || self.approvals.is_empty() {
            return None;
        }
        let report = self.approval.as_ref()?;
        Some(Approval {
            tool: report.tool.map(str::to_owned),
            target: report.target.map(str::to_owned),
            requested_at: report.requested_at,
            pending: self.approvals.len(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ApprovalReport {
    tool: Option<&'static str>,
    target: Option<&'static str>,
    requested_at: DateTime<Utc>,
}

fn deserialize_approval<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<ApprovalReport>, D::Error>
where
    D: Deserializer<'de>,
{
    // Keep these display allowlists in sync with launch/extension.ts.
    const TOOLS: &[&str] = &[
        "ast_edit",
        "ast_grep",
        "bash",
        "browser",
        "computer",
        "debug",
        "edit",
        "eval",
        "find",
        "github",
        "gitlab",
        "glob",
        "grep",
        "learn",
        "lsp",
        "manage_skill",
        "memory_edit",
        "read",
        "retain",
        "security_scan",
        "task",
        "web_search",
        "write",
    ];
    const BASH_TARGETS: &[&str] = &[
        "Git commit",
        "Git fetch",
        "Git pull",
        "Git push",
        "GitHub PR create",
        "GitHub PR merge",
        "GitHub PR update",
    ];
    const GITHUB_TARGETS: &[&str] = &[
        "GitHub PR checkout",
        "GitHub PR create",
        "GitHub PR push",
        "GitHub PR update",
    ];

    // Discard malformed optional details without rejecting the launch state.
    let value = Value::deserialize(deserializer)?;
    let Some(requested_at) = value
        .get("requested_at")
        .and_then(Value::as_str)
        .filter(|at| (20..=35).contains(&at.len()))
        .and_then(|at| at.parse().ok())
    else {
        return Ok(None);
    };
    let tool = approval_label(value.get("tool"), TOOLS);
    let targets = match tool {
        Some("bash") => BASH_TARGETS,
        Some("github") => GITHUB_TARGETS,
        _ => &[],
    };
    Ok(Some(ApprovalReport {
        tool,
        target: approval_label(value.get("target"), targets),
        requested_at,
    }))
}

fn approval_label(value: Option<&Value>, allowed: &[&'static str]) -> Option<&'static str> {
    let value = value?.as_str()?;
    if value.len() > 32 {
        return None;
    }
    allowed.iter().copied().find(|&label| label == value)
}

/// Withdraw a permit if its issuer fails or is cancelled before handoff.
pub(crate) struct PendingPermit<'a>(Option<&'a Path>);

impl<'a> PendingPermit<'a> {
    pub(crate) fn new(dir: &'a Path) -> Self {
        Self(Some(dir))
    }

    pub(crate) fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for PendingPermit<'_> {
    fn drop(&mut self) {
        if let Some(dir) = self.0 {
            revoke(dir);
        }
    }
}

/// Permit one start of `command` and return the command line to run for it.
///
/// `dir` must not exist yet: a launch directory belongs to one start, so
/// nothing in it can be left over from another.
pub fn permit(
    reveil: &Path,
    dir: &Path,
    launch_id: &str,
    command: &[String],
) -> Result<Vec<String>> {
    if command.is_empty() {
        bail!("no command to launch");
    }
    if !dir.is_absolute() {
        bail!("launch directory {} is not absolute", dir.display());
    }
    let reveil = text(reveil)?;
    let mut argv = vec!["launch".to_string(), text(dir)?, "--".to_string()];
    argv.extend_from_slice(command);
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(dir)
        .wrap_err_with(|| format!("create launch directory {}", dir.display()))?;
    let permit = Permit {
        launch_id: launch_id.to_string(),
        argv,
    };
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dir.join(PERMIT))?;
    let pending = PendingPermit::new(dir);
    file.write_all(&serde_json::to_vec(&permit)?)?;
    file.sync_all()?;
    let mut line = vec![reveil];
    line.extend(permit.argv);
    pending.disarm();
    Ok(line)
}

/// `reveil launch`: become the permitted command, or exit with [`REFUSED`].
/// `args` are the arguments after the program name, `launch` first.
pub fn guard(args: Vec<OsString>) -> ! {
    let argv: Vec<String> = args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let dir = argv.get(1).map(PathBuf::from).unwrap_or_default();
    let error = match admit(&dir, &argv) {
        Ok(mut command) => eyre!("cannot run {}: {}", argv[3], command.exec()),
        Err(error) => error,
    };
    let reason = format!("{error:#}");
    // Only a launch directory gets a record; a mistyped path gets nothing.
    if dir.join(CONSUMED).exists() {
        let refusal = Refusal {
            at: Utc::now(),
            reason: reason.clone(),
            pid: std::process::id(),
            tern_pane: std::env::var("TERN_PANE").ok(),
            argv,
        };
        if let Err(error) = append(&dir.join(REFUSALS), &refusal) {
            eprintln!("reveil: cannot record the refusal: {error:#}");
        }
    }
    eprintln!("reveil: launch refused: {reason}");
    eprintln!("reveil: reveil starts and resumes its runs itself; use `reveil resume <RUN>`.");
    std::process::exit(REFUSED);
}

fn admit(dir: &Path, argv: &[String]) -> Result<std::process::Command> {
    if !dir.is_absolute() {
        bail!("usage: reveil launch <DIR> -- <COMMAND>...");
    }
    // Taking the permit is the rename: of several starts, one succeeds.
    std::fs::rename(dir.join(PERMIT), dir.join(CONSUMED))
        .map_err(|error| eyre!("no unused permit in {}: {error}", dir.display()))?;
    let permit: Permit = serde_json::from_slice(&std::fs::read(dir.join(CONSUMED))?)
        .wrap_err("unreadable permit")?;
    if permit.argv != argv || argv.len() < 4 {
        bail!("the command line is not the permitted one");
    }
    let started = Started {
        launch_id: permit.launch_id,
        pid: std::process::id(),
        tern_pane: std::env::var("TERN_PANE").ok(),
        at: Utc::now(),
    };
    // Written beside its final name and renamed into place: reveil reads
    // this file while the launch starts and must never see part of it. Only
    // the start that took the permit gets here, so the name is its own.
    let partial = dir.join(format!("{STARTED}.tmp"));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&partial)?;
    file.write_all(&serde_json::to_vec(&started)?)?;
    drop(file);
    std::fs::rename(&partial, dir.join(STARTED))?;
    let mut command = std::process::Command::new(&argv[3]);
    command
        // OSC 7577 lets omp replace this pane's restart command with
        // `omp --restore`, bypassing the permit. Leave Tern's original
        // command (the guard) in charge of restores and forks.
        .env_remove("OSC7577_TOKEN")
        .args(&argv[4..])
        .env("REVEIL_LAUNCH_DIR", dir)
        .env("REVEIL_LAUNCH_ID", started.launch_id);
    match crate::ssh::Origin::beside_launch(dir) {
        Some(origin) => command.env(crate::ssh::ORIGIN_ENV, origin),
        None => command.env_remove(crate::ssh::ORIGIN_ENV),
    };
    Ok(command)
}

fn append(path: &Path, refusal: &Refusal) -> Result<()> {
    let mut line = serde_json::to_vec(refusal)?;
    line.push(b'\n');
    // One write per record, so concurrent refusals do not interleave.
    OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)?
        .write_all(&line)?;
    Ok(())
}

/// Withdraw an unused permit, after a launch that could not be confirmed.
/// A start that already took the permit is not affected.
pub fn revoke(dir: &Path) {
    let _ = std::fs::remove_file(dir.join(PERMIT));
}

/// Withdraw an unused permit and tell whether this launch never started and
/// never will. `false` when a start took the permit first; an error when the
/// permit may still be there or the start cannot be ruled out.
pub fn never_started(dir: &Path) -> Result<bool> {
    let permit = dir.join(PERMIT);
    match std::fs::remove_file(&permit) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            return Err(error).wrap_err_with(|| format!("withdraw {}", permit.display()));
        }
        _ => {}
    }
    let consumed = dir.join(CONSUMED);
    let taken = consumed
        .try_exists()
        .wrap_err_with(|| format!("inspect {}", consumed.display()))?;
    Ok(!taken)
}

/// The process a launch became, or `None` while the permit is unused.
pub fn started(dir: &Path) -> Result<Option<Started>> {
    read(&dir.join(STARTED))
}

/// Every start the guard refused for this launch directory. A record still
/// being written is left for the next read.
pub fn refusals(dir: &Path) -> Result<Vec<Refusal>> {
    let path = dir.join(REFUSALS);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).wrap_err_with(|| format!("read {}", path.display())),
    };
    text.split_inclusive('\n')
        .filter(|line| line.ends_with('\n'))
        .map(|line| {
            serde_json::from_str(line).wrap_err_with(|| format!("parse {}", path.display()))
        })
        .collect()
}

/// The extension's last report, or `None` before its first one. A report
/// for another launch is an error, never this launch's state.
pub fn state(dir: &Path, launch_id: &str) -> Result<Option<State>> {
    let state: Option<State> = read(&dir.join(STATE))?;
    if let Some(state) = &state
        && state.launch_id != launch_id
    {
        bail!(
            "{} reports launch {}, not {launch_id}",
            dir.join(STATE).display(),
            state.launch_id
        );
    }
    Ok(state)
}

/// Write the extension into `dir` and return its path, for omp's
/// `--extension` flag.
pub fn write_extension(dir: &Path) -> Result<PathBuf> {
    let path = dir.join("reveil-launch.ts");
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&path)
        .wrap_err_with(|| format!("write {}", path.display()))?;
    file.write_all(EXTENSION.as_bytes())?;
    file.sync_all()?;
    Ok(path)
}

fn read<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .wrap_err_with(|| format!("parse {}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).wrap_err_with(|| format!("read {}", path.display())),
    }
}

fn text(path: &Path) -> Result<String> {
    path.to_str()
        .map(str::to_string)
        .ok_or_else(|| eyre!("path is not UTF-8: {}", path.display()))
}
