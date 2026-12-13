//! macOS notifications: Tern has no notification command a scheduler can
//! call.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;
use std::io::ErrorKind;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    EnvironmentUnavailable,
    MissingExecutable,
    PermissionDenied,
    SpawnFailed,
    Timeout,
    NonzeroExit,
}

impl FailureKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::EnvironmentUnavailable => "environment_unavailable",
            Self::MissingExecutable => "missing_executable",
            Self::PermissionDenied => "permission_denied",
            Self::SpawnFailed => "spawn_failed",
            Self::Timeout => "timeout",
            Self::NonzeroExit => "nonzero_exit",
        }
    }
}

impl fmt::Display for FailureKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::error::Error for FailureKind {}

pub(crate) type Handoff = Result<(), FailureKind>;

pub(crate) fn test_handoff(value: &Value) -> eyre::Result<Handoff> {
    #[derive(Deserialize)]
    struct TestResult {
        ok: bool,
        kind: Option<FailureKind>,
    }

    match TestResult::deserialize(value)? {
        TestResult {
            ok: true,
            kind: None,
        } => Ok(Ok(())),
        TestResult {
            ok: false,
            kind: Some(kind),
        } => Ok(Err(kind)),
        _ => eyre::bail!("invalid notification test result"),
    }
}

/// Hand `message` to osascript as an argument, never as script source.
/// Success means osascript accepted the handoff, not that macOS displayed it.
pub async fn show(osascript: &Path, message: &str) -> Result<(), FailureKind> {
    let mut command = tokio::process::Command::new(osascript);
    command
        .args([
            "-e",
            "on run argv",
            "-e",
            "display notification (item 1 of argv) with title \"reveil\" sound name \"Glass\"",
            "-e",
            "end run",
            message,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let status = tokio::time::timeout(TIMEOUT, command.status())
        .await
        .map_err(|_| FailureKind::Timeout)?
        .map_err(|error| match error.kind() {
            ErrorKind::NotFound => FailureKind::MissingExecutable,
            ErrorKind::PermissionDenied => FailureKind::PermissionDenied,
            _ => FailureKind::SpawnFailed,
        })?;
    if status.success() {
        Ok(())
    } else {
        Err(FailureKind::NonzeroExit)
    }
}
