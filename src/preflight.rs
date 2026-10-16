//! Task preflight: shell commands that must succeed before a run is prepared.
//!
//! They run with the daemon's environment in the task repository, one after
//! another, before any worktree exists. The daemon holds the repository guard
//! (`worktree::repository_guard`) meanwhile, so a check may fetch the base
//! without racing reveil's own fetches. A failure skips the occurrence; exit
//! status [`NOTHING_TO_DO`] records it as `no_changes` without starting omp.

use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use eyre::{Context, Result};

/// Upper bound for one command; checks are meant to be quick probes.
pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);

/// Output kept in the failure summary; the full output stays in the log.
const OUTPUT_TAIL_CHARS: usize = 300;

/// Exit status a check uses to report that the task has nothing to do.
pub const NOTHING_TO_DO: i32 = 10;

/// Why preflight stopped the run before any worktree existed.
#[derive(Debug, PartialEq, Eq)]
pub enum Stop {
    /// A check failed or timed out; the summary names it and its output.
    Failed(String),
    /// A check exited with [`NOTHING_TO_DO`]; the summary is its output.
    NothingToDo(String),
}

/// Run `commands` in `cwd`, appending each command line, its output and
/// status to `log`. Returns `None` when all succeed, or why the first check
/// that did not succeed stopped the run. Errors mean the checks could not be
/// run at all.
pub async fn run(commands: &[String], cwd: &Path, log: &Path) -> Result<Option<Stop>> {
    run_with_timeout(commands, cwd, log, COMMAND_TIMEOUT).await
}

async fn run_with_timeout(
    commands: &[String],
    cwd: &Path,
    log: &Path,
    timeout: Duration,
) -> Result<Option<Stop>> {
    for command in commands {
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
        let mut child = tokio::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(command)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(sink.try_clone()?)
            .stderr(sink.try_clone()?)
            .kill_on_drop(true)
            .spawn()
            .wrap_err_with(|| format!("execute preflight `{command}`"))?;
        let failure = match tokio::time::timeout(timeout, child.wait()).await {
            Ok(status) => {
                let status = status.wrap_err_with(|| format!("wait for preflight `{command}`"))?;
                writeln!(sink, "[{status}]")?;
                if status.code() == Some(NOTHING_TO_DO) {
                    let tail = output_tail(log, start)?;
                    return Ok(Some(Stop::NothingToDo(if tail.is_empty() {
                        format!("preflight `{command}` reported nothing to do")
                    } else {
                        tail
                    })));
                }
                (!status.success()).then(|| format!("exited with {status}"))
            }
            Err(_) => {
                let _ = child.kill().await;
                writeln!(sink, "[timed out after {}s]", timeout.as_secs())?;
                Some(format!("timed out after {}s", timeout.as_secs()))
            }
        };
        if let Some(reason) = failure {
            let tail = output_tail(log, start)?;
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

/// Last characters of the output a command appended to `log` after `start`,
/// on one line.
fn output_tail(log: &Path, start: u64) -> Result<String> {
    let mut file = std::fs::File::open(log).wrap_err_with(|| format!("open {}", log.display()))?;
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    let text = text
        .lines()
        .filter(|line| !line.starts_with('[') || !line.ends_with(']'))
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" / ");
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
        let Some(Stop::Failed(failure)) = run(&commands, dir.path(), &log).await.unwrap() else {
            panic!("a failing check must skip the run");
        };
        assert!(
            failure.contains("echo 'Proxy is not running'; exit 3"),
            "{failure}"
        );
        assert!(failure.contains("exit status: 3"), "{failure}");
        assert!(failure.ends_with("Proxy is not running"), "{failure}");
        assert!(!marker.exists(), "checks after a failure must not run");
        assert!(
            run(&commands[..1], dir.path(), &log)
                .await
                .unwrap()
                .is_none()
        );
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
            run(&commands, dir.path(), &log).await.unwrap(),
            Some(Stop::NothingToDo(
                "pino 10.4.0 is already the latest".into()
            ))
        );
        assert!(!marker.exists(), "checks after nothing to do must not run");
        let Some(Stop::NothingToDo(silent)) = run(&["exit 10".to_string()], dir.path(), &log)
            .await
            .unwrap()
        else {
            panic!("exit 10 means nothing to do");
        };
        assert!(silent.contains("`exit 10`"), "{silent}");
    }

    #[tokio::test]
    async fn a_hanging_check_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("preflight.log");
        let Some(Stop::Failed(failure)) = run_with_timeout(
            &["sleep 5".to_string()],
            dir.path(),
            &log,
            Duration::from_millis(100),
        )
        .await
        .unwrap() else {
            panic!("a hanging check must skip the run");
        };
        assert!(failure.contains("timed out"), "{failure}");
    }
}
