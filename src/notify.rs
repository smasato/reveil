//! macOS notifications, for runs outside Herdr: Tern has no notification
//! command a scheduler can call.

use eyre::{Context, Result, bail};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(10);

/// Show `message` as a notification titled "reveil", through `osascript`. The text reaches
/// AppleScript as an argument, never as script source.
pub async fn show(osascript: &Path, message: &str) -> Result<()> {
    let output = tokio::process::Command::new(osascript)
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
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(TIMEOUT, output)
        .await
        .wrap_err("osascript did not finish")?
        .wrap_err("run osascript")?;
    if !output.status.success() {
        bail!(
            "osascript failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}
