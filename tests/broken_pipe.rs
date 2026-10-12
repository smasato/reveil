use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Run reveil with a stdout whose reader is already gone, as with
/// `reveil … | head` when head exits before reveil writes.
fn run_with_closed_stdout(dir: &Path, args: &[&str]) -> Output {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    Command::new(env!("CARGO_BIN_EXE_reveil"))
        .args(["--config".as_ref(), dir.join("config.toml").as_os_str()])
        .args(["--state-dir".as_ref(), dir.join("state").as_os_str()])
        .args(args)
        .stdin(Stdio::null())
        .stdout(writer)
        .stderr(Stdio::piped())
        .output()
        .unwrap()
}

#[test]
fn closed_stdout_ends_the_command_without_a_panic() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("config.toml"),
        "[settings]\nmax_concurrent = 2\n",
    )
    .unwrap();
    let output = run_with_closed_stdout(dir.path(), &["config", "show"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{:?}: {stderr}", output.status);
    assert!(!stderr.contains("panicked"), "{stderr}");
}

/// Losing output must not skip the daemon reload that follows it.
#[test]
fn closed_stdout_still_reloads_the_daemon_after_enabling_a_task() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("config.toml"),
        "[settings]\n[defaults]\nrepo = \"/tmp\"\nbase_branch = \"main\"\n\
         [tasks.nightly]\nprompt = \"p\"\nrrule = \"FREQ=DAILY\"\ndtstart = \"2026-01-01T00:00:00\"\n",
    )
    .unwrap();
    std::fs::create_dir(dir.path().join("state")).unwrap();
    let listener = UnixListener::bind(dir.path().join("state/daemon.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let cli_done = Arc::new(AtomicBool::new(false));
    let daemon = std::thread::spawn({
        let cli_done = Arc::clone(&cli_done);
        // Answer one request as the daemon would; give up once the CLI has
        // exited without connecting, so a regression fails instead of hanging.
        move || loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    let mut line = String::new();
                    BufReader::new(&stream).read_line(&mut line).unwrap();
                    let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let reply =
                        serde_json::json!({"id": request["id"], "result": {"reloaded": true}});
                    writeln!(&stream, "{reply}").unwrap();
                    return request["command"]["method"].as_str().map(str::to_string);
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if cli_done.load(Ordering::SeqCst) {
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("accept failed: {error}"),
            }
        }
    });
    let output = run_with_closed_stdout(dir.path(), &["task", "enable", "nightly"]);
    cli_done.store(true, Ordering::SeqCst);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{:?}: {stderr}", output.status);
    assert_eq!(daemon.join().unwrap().as_deref(), Some("reload"));
    let config = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
    assert!(config.contains("enabled = true"), "{config}");
}
