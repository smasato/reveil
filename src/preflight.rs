//! Task preflight: shell commands that must succeed before omp starts.
//!
//! `probe` checks run before acquiring named resources. Both `probe` and
//! `preflight` checks run with the daemon's environment in the task
//! repository, one after another, before any worktree exists. The daemon
//! holds the repository guard (`worktree::repository_guard`) meanwhile, so a
//! check may fetch the base without racing reveil's own fetches.
//! `worktree_preflight` checks run the same way in the fresh worktree after
//! setup. A failure skips the occurrence; exit status [`NOTHING_TO_DO`]
//! records it as `no_changes` without starting omp.
//!
//! A check may also write a key describing the state it saw to the file named
//! by [`KEY_ENV`]. The daemon compares it with the last keyed `no_changes`
//! decision only when the effective task and any declared sources match.
//!
//! A check that cannot tell exits with [`INCONCLUSIVE`]. The remaining checks
//! still run, and unless one of them stops the run, omp starts whatever the
//! key and the sources say. A key reveil cannot keep, and a task `inputs`
//! file that is unreadable or changed while the checks ran, have the same
//! effect.
//!
//! Both stages tell a check which run it decides for through the `REVEIL_*`
//! variables below.
//!
//! `reclaim_checks` use the same exit codes for another question: whether a
//! run whose worker went away has left work that must not be repeated.

use std::ffi::OsStr;
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use eyre::{Context, Result};
use sha2::{Digest, Sha256};

use crate::model::{FollowUp, RunRecord, RunTrigger, Task, TaskMemory};

/// Upper bound for one `preflight` command; checks are meant to be quick probes.
pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);

/// Upper bound for one `worktree_preflight` command, which may resolve or
/// audit the whole dependency tree.
pub const WORKTREE_COMMAND_TIMEOUT: Duration = Duration::from_secs(300);

/// Environment variable naming the file a check may write its key to.
pub const KEY_ENV: &str = "REVEIL_PREFLIGHT_KEY";

pub(crate) mod candidates;

/// Optional JSON array of independent `{key, fingerprint}` pairs, in priority order.
pub const CANDIDATES_ENV: &str = "REVEIL_CANDIDATES";

/// Environment variables naming the run a check decides for and its task.
const RUN_ID_ENV: &str = "REVEIL_RUN_ID";
const TASK_ID_ENV: &str = "REVEIL_TASK_ID";

/// Environment variables telling a reclaim check what to look for: the run's
/// branch, unset while its worker has not reported one, and when it started.
const BRANCH_ENV: &str = "REVEIL_BRANCH";
const STARTED_AT_ENV: &str = "REVEIL_STARTED_AT";

/// How the run started, or `poll` for a detector check before any run exists.
const TRIGGER_ENV: &str = "REVEIL_TRIGGER";

/// Environment variables with the key and the reference URL of the check a
/// follow-up run was started for. Unset in every other run; the reference
/// also when the request named none.
const FOLLOW_UP_KEY_ENV: &str = "REVEIL_FOLLOW_UP_KEY";
const FOLLOW_UP_REF_ENV: &str = "REVEIL_FOLLOW_UP_REF";

/// Environment variable naming a file with the task's memory as JSON; unset
/// when the task has none.
const MEMORY_PATH_ENV: &str = "REVEIL_MEMORY_PATH";

/// Longest key kept; a longer one cannot be compared, so the run starts omp.
const MAX_KEY_BYTES: u64 = 64 * 1024;

/// Output kept in the failure summary; the full output stays in the log.
const OUTPUT_TAIL_CHARS: usize = 300;

/// Exit status a check uses to report that the task has nothing to do.
pub const NOTHING_TO_DO: i32 = 10;

/// Exit status a check uses to report that it could not tell whether the
/// task has work: omp decides, and no earlier decision is reused.
pub const INCONCLUSIVE: i32 = 11;

/// Why preflight stopped the run before omp started.
#[derive(Debug, PartialEq, Eq)]
pub enum Stop {
    /// A check failed or timed out; the summary names it and its output.
    Failed(String),
    /// A check exited with [`NOTHING_TO_DO`]; the summary is its output.
    NothingToDo(String),
    /// The checks' key matched the task's previous keyed run, which ended
    /// `no_changes`; the summary carries that run's conclusion.
    Unchanged(String),
    /// None of the declared inputs changed since the previous check.
    SourcesUnchanged(String),
}

/// What a run's finished checks leave to compare with an earlier run.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Seen {
    /// Nothing to compare: the run is a follow-up, or its task declares no
    /// sources and its checks wrote no key.
    Nothing,
    /// The key the checks left, if any, and what identifies the task
    /// definition together with the contents of its `inputs`.
    Inputs {
        key: Option<String>,
        fingerprint: String,
    },
    /// Only explicitly reviewed members of this list can be reused.
    Candidates {
        items: Vec<candidates::Candidate>,
        fingerprint: String,
    },
    /// Why omp must decide. No earlier decision applies to this run, and no
    /// later run may reuse one through it.
    Inconclusive(String),
}

/// Lightweight check state carried across the pause between screening and
/// execution launch.
#[derive(Debug)]
pub(crate) struct CheckState {
    memory: Option<PathBuf>,
    inconclusive: bool,
    before: Option<Result<String, String>>,
}

/// One run's checks. All stages share the key file, the environment that
/// tells a check which run it decides for, and whatever keeps their verdict
/// from being compared with an earlier run.
pub(crate) struct Checks<'a> {
    task: &'a Task,
    run_id: &'a str,
    trigger: RunTrigger,
    follow_up: Option<&'a FollowUp>,
    key: PathBuf,
    candidates: PathBuf,
    pub(crate) pending: Option<PathBuf>,
    /// The task's memory as a private JSON file, when it has any.
    memory: Option<PathBuf>,
    /// A check exited with [`INCONCLUSIVE`].
    inconclusive: bool,
    /// What [`fingerprint`] said when the first check started, for a
    /// compared run of a task with `inputs`. An edit while the checks ran
    /// means their key may describe either version.
    before: Option<Result<String, String>>,
}

impl<'a> Checks<'a> {
    pub(crate) fn is_poll(&self) -> bool {
        self.trigger == RunTrigger::Poll
    }

    pub(crate) fn inconclusive(&self) -> bool {
        self.inconclusive
    }

    /// Save the lightweight check state so a later launch worker can continue
    /// from the same run directory without keeping the screening task alive.
    pub(crate) fn into_state(self) -> CheckState {
        CheckState {
            memory: self.memory,
            inconclusive: self.inconclusive,
            before: self.before,
        }
    }

    /// Reconstruct checks in `dir` from state captured at the end of screening.
    pub(crate) fn resume(
        task: &'a Task,
        run_id: &'a str,
        trigger: RunTrigger,
        follow_up: Option<&'a FollowUp>,
        dir: &Path,
        state: CheckState,
    ) -> Self {
        Self {
            task,
            run_id,
            trigger,
            follow_up,
            key: dir.join("preflight.key"),
            candidates: dir.join("candidates.json"),
            pending: None,
            memory: state.memory,
            inconclusive: state.inconclusive,
            before: state.before,
        }
    }
    /// Set up the checks of run `run_id` in its private directory `dir`.
    /// `follow_up` is the check a follow-up run was started for, `memory`
    /// what the task remembers from earlier runs.
    pub(crate) fn prepare(
        task: &'a Task,
        run_id: &'a str,
        trigger: RunTrigger,
        follow_up: Option<&'a FollowUp>,
        dir: &Path,
        memory: Option<&TaskMemory>,
    ) -> Result<Self> {
        let checked = !task.probe.is_empty()
            || !task.preflight.is_empty()
            || !task.worktree_preflight.is_empty();
        // Checks take the memory as proof of what was already examined and may
        // skip omp for it. One written under other instructions proves nothing
        // about the current ones; omp still gets it, marked, in its prompt.
        let memory = match memory {
            Some(memory) if checked && !memory.task_changed => {
                let path = dir.join("memory.json");
                let json = serde_json::to_vec(memory).wrap_err("encode task memory")?;
                OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode(0o600)
                    .open(&path)
                    .and_then(|mut file| file.write_all(&json))
                    .wrap_err_with(|| format!("write {}", path.display()))?;
                Some(path)
            }
            _ => None,
        };
        Ok(Self {
            task,
            run_id,
            trigger,
            follow_up,
            key: dir.join("preflight.key"),
            candidates: dir.join("candidates.json"),
            pending: None,
            memory,
            inconclusive: false,
            before: None,
        })
    }

    /// Run `commands` in `cwd`, appending each command line, its output and
    /// status to `log`. Returns `None` when no check stops the run, or why
    /// the first one that did stopped it. A check that exits with
    /// [`INCONCLUSIVE`] does not stop the run; [`Checks::seen`] reports it
    /// once every stage has run. Errors mean the checks could not be run at
    /// all.
    pub(crate) async fn run(
        &mut self,
        commands: &[String],
        cwd: &Path,
        log: &Path,
        timeout: Duration,
    ) -> Result<Option<Stop>> {
        // Not earlier: a run may wait long for its turn in the repository.
        if self.before.is_none() && self.follow_up.is_none() && !self.task.inputs.is_empty() {
            self.before = Some(fingerprint(self.task));
        }
        for command in commands {
            let (status, start) = execute(self.shell(command, cwd), command, log, timeout).await?;
            let failure = match status {
                Some(status) => match status.code() {
                    Some(NOTHING_TO_DO) => {
                        let tail = output_tail(log, start, usize::MAX)?;
                        return Ok(Some(Stop::NothingToDo(if tail.is_empty() {
                            format!("preflight `{command}` reported nothing to do")
                        } else {
                            tail
                        })));
                    }
                    // A later check may still fail or find nothing to do.
                    Some(INCONCLUSIVE) => {
                        self.inconclusive = true;
                        None
                    }
                    _ => (!status.success()).then(|| format!("exited with {status}")),
                },
                None => Some(format!("timed out after {}s", timeout.as_secs())),
            };
            if let Some(reason) = failure {
                let tail = output_tail(log, start, usize::MAX)?;
                let mut summary = format!("preflight `{command}` {reason}");
                if !tail.is_empty() {
                    summary.push_str(": ");
                    summary.push_str(&tail);
                }
                return Ok(Some(Stop::Failed(summary)));
            }
        }
        Ok(None)
    }

    /// `command` for `/bin/sh` in `cwd`, told which run it decides for.
    fn shell(&self, command: &str, cwd: &Path) -> tokio::process::Command {
        let mut shell = shell(command, cwd);
        shell
            .env(KEY_ENV, &self.key)
            .env(CANDIDATES_ENV, &self.candidates)
            .env(RUN_ID_ENV, self.run_id)
            .env(TASK_ID_ENV, &self.task.id)
            .env(TRIGGER_ENV, trigger_name(self.trigger));
        // The daemon may itself have been started by a check or from a run.
        // What does not apply to this run is unset, never inherited.
        for (name, value) in [
            (
                FOLLOW_UP_KEY_ENV,
                self.follow_up.map(|check| OsStr::new(&check.key)),
            ),
            (
                FOLLOW_UP_REF_ENV,
                self.follow_up
                    .and_then(|check| check.reference.as_deref())
                    .map(OsStr::new),
            ),
            (MEMORY_PATH_ENV, self.memory.as_deref().map(Path::as_os_str)),
        ] {
            match value {
                Some(value) => shell.env(name, value),
                None => shell.env_remove(name),
            };
        }
        shell
    }

    /// What the checks leave to compare, once every stage has run. `sources`
    /// tells whether the caller also compares the task's committed sources.
    pub(crate) fn seen(&self, sources: bool) -> Result<Seen> {
        // External state can change without a commit or preflight key change.
        if self.follow_up.is_some() {
            return Ok(Seen::Nothing);
        }
        if self.inconclusive {
            return Ok(Seen::Inconclusive(format!(
                "a check exited with status {INCONCLUSIVE}"
            )));
        }
        // A whole-batch key cannot vouch for an unexamined item.
        let checked = !self.task.probe.is_empty()
            || !self.task.preflight.is_empty()
            || !self.task.worktree_preflight.is_empty();
        let candidates = if checked {
            match candidates::read(&self.candidates) {
                Ok(items) => items,
                Err(error) => {
                    return Ok(Seen::Inconclusive(format!(
                        "invalid candidate list: {error}"
                    )));
                }
            }
        } else {
            None
        };
        let key = if !checked || candidates.is_some() {
            None
        } else {
            match read_key(&self.key)? {
                Key::Absent => None,
                Key::Written(key) => Some(key),
                Key::Unusable(why) => {
                    return Ok(Seen::Inconclusive(format!("the key is {why}")));
                }
            }
        };
        if key.is_none() && !sources && candidates.is_none() {
            return Ok(Seen::Nothing);
        }
        let fingerprint = match fingerprint(self.task) {
            Ok(fingerprint) => fingerprint,
            Err(unreadable) => {
                return Ok(Seen::Inconclusive(format!("task input {unreadable}")));
            }
        };
        if self
            .before
            .as_ref()
            .is_some_and(|before| before.as_ref() != Ok(&fingerprint))
        {
            return Ok(Seen::Inconclusive(
                "a task input changed while the checks ran".into(),
            ));
        }
        if let Some(items) = candidates {
            return Ok(Seen::Candidates { items, fingerprint });
        }
        Ok(Seen::Inputs { key, fingerprint })
    }
}

/// The value of [`TRIGGER_ENV`] for each way a run is queued.
fn trigger_name(trigger: RunTrigger) -> &'static str {
    match trigger {
        RunTrigger::Regular => "regular",
        RunTrigger::Poll => "poll",
        RunTrigger::Manual => "manual",
        RunTrigger::Rescheduled => "rescheduled",
        RunTrigger::PulledForward => "pulled_forward",
        RunTrigger::FollowUp => "follow_up",
        RunTrigger::Loop => "loop",
    }
}

/// What identifies a reusable decision: the task definition and, for a task
/// with `inputs`, the contents of those files. `Err` describes a file whose
/// contents could not be read, so nothing is known about them.
///
/// The definition's own fingerprint also keys task memory and follow-ups.
/// The contents never enter it: an edited input ends the reuse of a
/// decision, not what the task remembers.
fn fingerprint(task: &Task) -> Result<String, String> {
    use std::fmt::Write as _;
    let definition = task.execution_fingerprint();
    // Decisions recorded before `inputs` existed stay comparable.
    if task.inputs.is_empty() {
        return Ok(definition);
    }
    let mut hash = Sha256::new();
    hash.update(b"reveil-inputs-v1");
    hash.update(definition.as_bytes());
    let mut buffer = [0u8; 8192];
    for path in &task.inputs {
        let name = path.as_os_str().as_encoded_bytes();
        hash.update((name.len() as u64).to_le_bytes());
        hash.update(name);
        match contents(path, &mut buffer) {
            Ok(Some(digest)) => {
                hash.update(b"\x01");
                hash.update(digest);
            }
            // A missing file is a state like any other, not a doubt.
            Ok(None) => hash.update(b"\x00"),
            Err(error) => return Err(format!("{} could not be read: {error}", path.display())),
        }
    }
    let mut fingerprint = String::with_capacity(64);
    for byte in hash.finalize() {
        write!(fingerprint, "{byte:02x}").expect("writing to a String cannot fail");
    }
    Ok(fingerprint)
}

/// SHA-256 of the regular file at `path`; `None` when nothing is there.
fn contents(path: &Path, buffer: &mut [u8]) -> std::io::Result<Option<[u8; 32]>> {
    // Look before opening: a FIFO would block and a device may never end.
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return Err(std::io::Error::other("not a regular file")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    let mut file = std::fs::File::open(path)?;
    let mut hash = Sha256::new();
    loop {
        match file.read(buffer) {
            Ok(0) => return Ok(Some(hash.finalize().into())),
            Ok(count) => hash.update(&buffer[..count]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

/// What the checks left in the key file.
#[derive(Debug, PartialEq, Eq)]
enum Key {
    /// No check wrote a key, or only whitespace.
    Absent,
    /// The key, trimmed.
    Written(String),
    /// Why the key cannot be kept verbatim, and so equals no other.
    Unusable(&'static str),
}

/// The key the checks wrote to `path`.
fn read_key(path: &Path) -> Result<Key> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Key::Absent),
        Err(error) => return Err(error).wrap_err_with(|| format!("open {}", path.display())),
    };
    // Bytes, not text: the limit may fall inside a multibyte character.
    let mut raw = Vec::new();
    file.take(MAX_KEY_BYTES + 1)
        .read_to_end(&mut raw)
        .wrap_err_with(|| format!("read {}", path.display()))?;
    if raw.len() as u64 > MAX_KEY_BYTES {
        return Ok(Key::Unusable("longer than 64 KiB"));
    }
    let Ok(text) = std::str::from_utf8(&raw) else {
        return Ok(Key::Unusable("not UTF-8"));
    };
    let key = text.trim();
    Ok(if key.is_empty() {
        Key::Absent
    } else {
        Key::Written(key.to_owned())
    })
}

fn shell(command: &str, cwd: &Path) -> tokio::process::Command {
    let mut shell = tokio::process::Command::new("/bin/sh");
    shell.arg("-c").arg(command).current_dir(cwd);
    shell
}

/// Run `shell`, appending the command line, its output and status to `log`.
/// Returns the status, `None` after `timeout`, and where the output starts.
async fn execute(
    mut shell: tokio::process::Command,
    command: &str,
    log: &Path,
    timeout: Duration,
) -> Result<(Option<ExitStatus>, u64)> {
    let mut sink = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(log)
        .wrap_err_with(|| format!("open {}", log.display()))?;
    writeln!(sink, "$ {command}")?;
    let start = sink.seek(SeekFrom::End(0))?;
    // Output goes to the log file rather than pipes, so background
    // processes that inherit it cannot stall the daemon.
    let mut child = shell
        .stdin(Stdio::null())
        .stdout(sink.try_clone()?)
        .stderr(sink.try_clone()?)
        .kill_on_drop(true)
        .spawn()
        .wrap_err_with(|| format!("execute check `{command}`"))?;
    let status = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(status) => {
            let status = status.wrap_err_with(|| format!("wait for check `{command}`"))?;
            writeln!(sink, "[{status}]")?;
            Some(status)
        }
        Err(_) => {
            let _ = child.kill().await;
            writeln!(sink, "[timed out after {}s]", timeout.as_secs())?;
            None
        }
    };
    Ok((status, start))
}

/// Ask `commands` whether `run` has left work that must not be repeated.
/// [`NOTHING_TO_DO`] from any of them means it has. It has not only if all
/// of them succeed; everything else is an error, because repeating work is
/// worse than waiting. `log` keeps the last round.
pub(crate) async fn left_work(
    commands: &[String],
    run: &RunRecord,
    log: &Path,
    timeout: Duration,
) -> Result<bool> {
    match std::fs::remove_file(log) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            return Err(error).wrap_err_with(|| format!("remove {}", log.display()));
        }
        _ => {}
    }
    let started = run.first_started_at.unwrap_or(run.created_at);
    let mut doubt = None;
    for command in commands {
        let mut shell = shell(command, &run.repo);
        for name in [
            KEY_ENV,
            CANDIDATES_ENV,
            TRIGGER_ENV,
            FOLLOW_UP_KEY_ENV,
            FOLLOW_UP_REF_ENV,
            MEMORY_PATH_ENV,
            BRANCH_ENV,
        ] {
            shell.env_remove(name);
        }
        shell
            .env(RUN_ID_ENV, &run.id)
            .env(TASK_ID_ENV, &run.task_id)
            .env(STARTED_AT_ENV, started.to_rfc3339());
        if !run.branch.is_empty() {
            shell.env(BRANCH_ENV, &run.branch);
        }
        let (status, _) = execute(shell, command, log, timeout).await?;
        match status {
            Some(status) if status.code() == Some(NOTHING_TO_DO) => return Ok(true),
            Some(status) if status.success() => {}
            // A later check may still find the work.
            Some(status) => doubt = Some(format!("reclaim check `{command}`: {status}")),
            None => doubt = Some(format!("reclaim check `{command}` timed out")),
        }
    }
    match doubt {
        Some(doubt) => Err(eyre::eyre!(doubt)),
        None => Ok(false),
    }
}

/// Last characters of the output a command appended to `log` after `start`,
/// from at most its last `max_lines` non-empty lines, on one line.
pub(crate) fn output_tail(log: &Path, start: u64, max_lines: usize) -> Result<String> {
    let mut file = std::fs::File::open(log).wrap_err_with(|| format!("open {}", log.display()))?;
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    let lines = text
        .lines()
        .filter(|line| !line.starts_with('[') || !line.ends_with(']'))
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    let text = lines[lines.len().saturating_sub(max_lines)..].join(" / ");
    let count = text.chars().count();
    Ok(if count > OUTPUT_TAIL_CHARS {
        let tail: String = text.chars().skip(count - OUTPUT_TAIL_CHARS + 1).collect();
        format!("…{tail}")
    } else {
        text
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Memory;

    /// A task whose repository is `dir`. Built from JSON, so a new optional
    /// task setting needs no change here.
    fn task(dir: &Path) -> Task {
        serde_json::from_value(serde_json::json!({
            "id": "review",
            "description": "Review temporary repository",
            "enabled": true,
            "prompt": "Inspect only the temporary repository.",
            "repo": dir,
            "base_remote": "origin",
            "base_branch": "main",
            "timezone": "UTC",
            "timeout_secs": 60,
            "model": null,
            "thinking": null,
            "rrule": "FREQ=DAILY",
            "dtstart": "2026-10-01T08:00:04",
        }))
        .unwrap()
    }

    /// The checks of a regular run of `task` whose private directory is `dir`.
    fn regular<'a>(task: &'a Task, dir: &Path) -> Checks<'a> {
        Checks::prepare(task, "run-1", RunTrigger::Regular, None, dir, None).unwrap()
    }

    async fn check(commands: &[String], dir: &Path, log: &Path) -> Option<Stop> {
        let task = task(dir);
        regular(&task, dir)
            .run(commands, dir, log, COMMAND_TIMEOUT)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn the_first_failing_check_stops_the_rest_and_is_summarized() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("preflight.log");
        let marker = dir.path().join("ran");
        let commands = vec![
            "test -d .".to_string(),
            "echo 'Proxy is not running'; exit 3".to_string(),
            format!("touch {}", marker.display()),
        ];
        let Some(Stop::Failed(failure)) = check(&commands, dir.path(), &log).await else {
            panic!("a failing check must skip the run");
        };
        assert!(
            failure.contains("echo 'Proxy is not running'; exit 3"),
            "{failure}"
        );
        assert!(failure.contains("exit status: 3"), "{failure}");
        assert!(failure.ends_with("Proxy is not running"), "{failure}");
        assert!(!marker.exists(), "checks after a failure must not run");
        assert!(check(&commands[..1], dir.path(), &log).await.is_none());
    }

    #[tokio::test]
    async fn nothing_to_do_stops_the_rest_and_keeps_only_the_output() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("preflight.log");
        let marker = dir.path().join("ran");
        let commands = vec![
            "echo 'pino 10.4.0 is already the latest'; exit 10".to_string(),
            format!("touch {}", marker.display()),
        ];
        assert_eq!(
            check(&commands, dir.path(), &log).await,
            Some(Stop::NothingToDo(
                "pino 10.4.0 is already the latest".into()
            ))
        );
        assert!(!marker.exists(), "checks after nothing to do must not run");
        let Some(Stop::NothingToDo(silent)) =
            check(&["exit 10".to_string()], dir.path(), &log).await
        else {
            panic!("exit 10 means nothing to do");
        };
        assert!(silent.contains("`exit 10`"), "{silent}");
    }

    #[tokio::test]
    async fn a_bad_candidate_list_never_suppresses_work_even_with_a_batch_key() {
        let dir = tempfile::tempdir().unwrap();
        let mut task = task(dir.path());
        task.probe = vec!["echo same > \"$REVEIL_PREFLIGHT_KEY\"".into()];
        let mut checks = regular(&task, dir.path());
        checks
            .run(
                &task.probe,
                dir.path(),
                &dir.path().join("probe.log"),
                COMMAND_TIMEOUT,
            )
            .await
            .unwrap();
        for bad in [
            "[",
            r#"[{"key":"x","fingerprint":""}]"#,
            r#"[{"key":"x","fingerprint":"1"},{"key":"x","fingerprint":"2"}]"#,
        ] {
            std::fs::write(&checks.candidates, bad).unwrap();
            assert!(matches!(checks.seen(false).unwrap(), Seen::Inconclusive(_)));
        }
        std::fs::write(&checks.candidates, "[]").unwrap();
        assert!(
            matches!(checks.seen(false).unwrap(), Seen::Candidates { items, .. } if items.is_empty())
        );
        checks
            .run(
                &["exit 11".into()],
                dir.path(),
                &dir.path().join("probe.log"),
                COMMAND_TIMEOUT,
            )
            .await
            .unwrap();
        assert!(matches!(checks.seen(false).unwrap(), Seen::Inconclusive(_)));
    }

    #[tokio::test]
    async fn a_hanging_check_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("preflight.log");
        let task = task(dir.path());
        let Some(Stop::Failed(failure)) = regular(&task, dir.path())
            .run(
                &["sleep 5".to_string()],
                dir.path(),
                &log,
                Duration::from_millis(100),
            )
            .await
            .unwrap()
        else {
            panic!("a hanging check must skip the run");
        };
        assert!(failure.contains("timed out"), "{failure}");
    }

    #[tokio::test]
    async fn the_key_a_check_writes_is_read_back_trimmed() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("preflight.log");
        let mut task = task(dir.path());
        task.preflight = vec![format!("printf 'pino 10.4.0>10.4.1~\\n' > \"${KEY_ENV}\"")];
        let mut checks = regular(&task, dir.path());
        assert_eq!(
            checks.seen(false).unwrap(),
            Seen::Nothing,
            "no check wrote a key"
        );
        assert_eq!(
            checks
                .run(&task.preflight, dir.path(), &log, COMMAND_TIMEOUT)
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            checks.seen(false).unwrap(),
            Seen::Inputs {
                key: Some("pino 10.4.0>10.4.1~".into()),
                fingerprint: task.execution_fingerprint(),
            }
        );
    }

    #[tokio::test]
    async fn an_inconclusive_check_lets_the_rest_run_and_still_stop_the_run() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("preflight.log");
        let marker = dir.path().join("ran");
        let mut task = task(dir.path());
        task.preflight = vec![
            format!("echo same > \"${KEY_ENV}\"; exit 11"),
            format!("touch {}", marker.display()),
        ];
        let mut checks = regular(&task, dir.path());
        assert_eq!(
            checks
                .run(&task.preflight, dir.path(), &log, COMMAND_TIMEOUT)
                .await
                .unwrap(),
            None,
            "an inconclusive check alone does not stop the run"
        );
        assert!(
            marker.exists(),
            "checks after an inconclusive one still run"
        );
        for sources in [false, true] {
            assert!(
                matches!(checks.seen(sources).unwrap(), Seen::Inconclusive(_)),
                "neither a key nor unchanged sources may hide the doubt"
            );
        }

        let after = |last: &str| vec!["exit 11".to_string(), last.to_string()];
        assert_eq!(
            check(&after("echo 'no candidates'; exit 10"), dir.path(), &log).await,
            Some(Stop::NothingToDo("no candidates".into()))
        );
        let Some(Stop::Failed(failure)) = check(&after("exit 3"), dir.path(), &log).await else {
            panic!("a failure after an inconclusive check still skips the run");
        };
        assert!(failure.contains("exit status: 3"), "{failure}");
    }

    #[test]
    fn a_key_that_cannot_be_kept_is_inconclusive_even_with_sources() {
        let dir = tempfile::tempdir().unwrap();
        let mut task = task(dir.path());
        task.preflight = vec!["true".into()];
        let checks = regular(&task, dir.path());
        let limit = MAX_KEY_BYTES as usize;
        let seen = |key: &[u8], sources: bool| {
            std::fs::write(dir.path().join("preflight.key"), key).unwrap();
            checks.seen(sources).unwrap()
        };
        let exact = "k".repeat(limit);
        assert_eq!(
            seen(exact.as_bytes(), true),
            Seen::Inputs {
                key: Some(exact),
                fingerprint: task.execution_fingerprint(),
            },
            "a key of exactly 64 KiB is kept"
        );
        // One byte too long, a character cut in two by the limit, and bytes
        // that are no text at all.
        let mut split = vec![b'k'; limit];
        split.extend_from_slice("é".as_bytes());
        for key in [vec![b'k'; limit + 1], split, b"\xff\xfe".to_vec()] {
            for sources in [false, true] {
                assert!(
                    matches!(seen(key.as_slice(), sources), Seen::Inconclusive(_)),
                    "{} bytes, sources: {sources}",
                    key.len()
                );
            }
        }
        // Nothing writes a key for a task without checks, so nothing about
        // it is in doubt: its sources alone decide.
        let mut unchecked = task.clone();
        unchecked.preflight.clear();
        assert_eq!(
            regular(&unchecked, dir.path()).seen(true).unwrap(),
            Seen::Inputs {
                key: None,
                fingerprint: unchecked.execution_fingerprint(),
            }
        );
        assert_eq!(
            seen(b" \n".as_slice(), false),
            Seen::Nothing,
            "an empty key is no key"
        );
    }

    #[tokio::test]
    async fn a_check_is_told_which_run_it_decides_for() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("preflight.log");
        let private = dir.path().join("run");
        std::fs::create_dir(&private).unwrap();
        let mut task = task(dir.path());
        task.preflight = vec![
            "printf '%s|' \"$REVEIL_RUN_ID\" \"$REVEIL_TASK_ID\" \"$REVEIL_TRIGGER\" \
             \"$REVEIL_FOLLOW_UP_KEY\" \"$REVEIL_FOLLOW_UP_REF\" > told; \
             cp \"$REVEIL_MEMORY_PATH\" memory"
                .into(),
        ];
        let at = chrono::DateTime::UNIX_EPOCH;
        let follow_up = FollowUp {
            task_id: task.id.clone(),
            key: "pr-123-ci".into(),
            reason: "Check for fresh CI results".into(),
            reference: Some("https://example.test/pull/123".into()),
            due_at: at,
            expires_at: at + crate::model::FOLLOW_UP_LIFETIME,
            source_run: "source".into(),
            attempt: 1,
        };
        let memory = TaskMemory {
            memory: Memory {
                decision: "Keep v2".into(),
                ..Memory::default()
            },
            source_run: "source".into(),
            updated_at: at,
            task_changed: false,
        };
        let mut checks = Checks::prepare(
            &task,
            "run-7",
            RunTrigger::FollowUp,
            Some(&follow_up),
            &private,
            Some(&memory),
        )
        .unwrap();
        assert_eq!(
            checks
                .run(&task.preflight, dir.path(), &log, COMMAND_TIMEOUT)
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("told")).unwrap(),
            "run-7|review|follow_up|pr-123-ci|https://example.test/pull/123|"
        );
        let copied: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("memory")).unwrap()).unwrap();
        assert_eq!(copied["decision"], "Keep v2");
        assert_eq!(copied["source_run"], "source");
        let mode = std::fs::metadata(private.join("memory.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "task memory is private");

        // A regular run of a task without memory: whatever the daemon
        // inherited under these names must not reach its checks.
        let plain = regular(&task, &private);
        let shell = plain.shell("true", dir.path());
        let mut unset: Vec<_> = shell
            .as_std()
            .get_envs()
            .filter(|(_, value)| value.is_none())
            .map(|(name, _)| name.to_str().unwrap())
            .collect();
        unset.sort_unstable();
        assert_eq!(
            unset,
            [
                "REVEIL_FOLLOW_UP_KEY",
                "REVEIL_FOLLOW_UP_REF",
                "REVEIL_MEMORY_PATH"
            ]
        );
    }

    #[test]
    fn the_contents_of_task_inputs_decide_what_a_decision_is_reused_for() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("check.sh");
        let mut task = task(dir.path());
        assert_eq!(
            fingerprint(&task),
            Ok(task.execution_fingerprint()),
            "decisions recorded for a task without inputs stay comparable"
        );
        task.inputs = vec![script.clone()];
        let missing = fingerprint(&task).unwrap();
        assert_ne!(missing, task.execution_fingerprint());
        assert_eq!(
            fingerprint(&task).unwrap(),
            missing,
            "a missing input is a state, not a doubt"
        );
        std::fs::write(&script, "echo v1\n").unwrap();
        let first = fingerprint(&task).unwrap();
        assert_ne!(first, missing, "an input that appears is a change");
        std::fs::write(&script, "echo v1\n").unwrap();
        assert_eq!(
            fingerprint(&task).unwrap(),
            first,
            "contents, not timestamps"
        );
        std::fs::write(&script, "echo v2\n").unwrap();
        assert_ne!(fingerprint(&task).unwrap(), first);

        // A directory has no contents to compare: sources alone must not
        // let the run be skipped.
        std::fs::remove_file(&script).unwrap();
        std::fs::create_dir(&script).unwrap();
        assert!(fingerprint(&task).is_err());
        assert!(matches!(
            regular(&task, dir.path()).seen(true).unwrap(),
            Seen::Inconclusive(_)
        ));
    }

    #[tokio::test]
    async fn an_input_edited_while_the_checks_ran_is_inconclusive() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("preflight.log");
        let script = dir.path().join("check.sh");
        std::fs::write(&script, "echo v1\n").unwrap();
        let mut task = task(dir.path());
        task.inputs = vec![script.clone()];
        task.preflight = vec![format!("echo same > \"${KEY_ENV}\"")];
        let edit = vec![format!(
            "echo same > \"${KEY_ENV}\"; echo 'echo v2' > '{}'",
            script.display()
        )];

        let mut checks = regular(&task, dir.path());
        assert_eq!(
            checks
                .run(&edit, dir.path(), &log, COMMAND_TIMEOUT)
                .await
                .unwrap(),
            None
        );
        assert!(
            matches!(checks.seen(false).unwrap(), Seen::Inconclusive(_)),
            "the key may come from either version of the input"
        );

        let mut checks = regular(&task, dir.path());
        assert_eq!(
            checks
                .run(&task.preflight, dir.path(), &log, COMMAND_TIMEOUT)
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            checks.seen(false).unwrap(),
            Seen::Inputs {
                key: Some("same".into()),
                fingerprint: fingerprint(&task).unwrap(),
            },
            "the settled input is compared again"
        );
    }
}
