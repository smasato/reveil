//! How reveil reaches another machine: fixed ssh options, and the commands a
//! lent run sends to its origin instead of asking the daemon beside it.

use eyre::{Context, Result};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::path::Path;

/// No interactive prompts, implicit host trust or forwarding, as in the Tern
/// plugin. Every command also opens its own connection, so these hold for
/// each of them and no multiplexing master outlives it. The log level keeps
/// ssh's own failure reason readable whatever the user's configuration says.
pub(crate) const OPTIONS: [&str; 10] = [
    "-T",
    "-oBatchMode=yes",
    "-oStrictHostKeyChecking=yes",
    "-oClearAllForwardings=yes",
    "-oForwardAgent=no",
    "-oControlPath=none",
    "-oLogLevel=ERROR",
    "-oConnectTimeout=5",
    "-oServerAliveInterval=5",
    "-oServerAliveCountMax=2",
];

/// Expanded by the remote shell.
pub(crate) const DEFAULT_BINARY: &str = r#""$HOME/.local/bin/reveil""#;

/// The ssh client. `REVEIL_SSH` names a stand-in for tests of two daemons on
/// one machine.
pub(crate) fn program() -> OsString {
    std::env::var_os("REVEIL_SSH").unwrap_or_else(|| "/usr/bin/ssh".into())
}

const FILE: &str = "origin.json";
/// Set for the agent of a lent run by the launch guard.
pub(crate) const ORIGIN_ENV: &str = "REVEIL_ORIGIN";

/// Where the history and the shared locks of a lent run live.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Origin {
    pub destination: String,
    pub binary: Option<String>,
    pub shared_locks: Vec<String>,
}

impl Origin {
    pub(crate) fn write(&self, run_dir: &Path) -> Result<()> {
        std::fs::write(run_dir.join(FILE), serde_json::to_vec(self)?)
            .wrap_err("record the run's origin")
    }

    /// The file outlives the lease so a withdrawn run cannot resume as local work.
    pub(crate) fn recorded(run_dir: &Path) -> bool {
        run_dir.join(FILE).is_file()
    }

    /// The origin file for a launch directory `<run>/launches/<launch>`.
    pub(crate) fn beside_launch(launch_dir: &Path) -> Option<std::path::PathBuf> {
        let path = launch_dir.parent()?.parent()?.join(FILE);
        path.is_file().then_some(path)
    }

    /// The origin of the run this process belongs to.
    pub(crate) fn current() -> Result<Option<Self>> {
        let Some(path) = std::env::var_os(ORIGIN_ENV) else {
            return Ok(None);
        };
        let bytes = std::fs::read(&path)
            .wrap_err_with(|| format!("read {}", Path::new(&path).display()))?;
        serde_json::from_slice(&bytes)
            .map(Some)
            .wrap_err("unreadable origin of this run")
    }

    /// Run `reveil` with `args` on the origin and end with its exit code.
    pub(crate) async fn forward(&self, args: impl Iterator<Item = String>) -> Result<()> {
        let status = tokio::process::Command::new(program())
            .args(OPTIONS)
            .args(["--", &self.destination, "exec"])
            .arg(self.binary.as_deref().unwrap_or(DEFAULT_BINARY))
            // ssh joins its words into one command for the remote shell.
            .args(args.map(|arg| crate::tern::quote(&arg)))
            .stdin(std::process::Stdio::null())
            .status()
            .await
            .wrap_err("start ssh")?;
        std::process::exit(status.code().unwrap_or(1))
    }
}
