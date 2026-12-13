use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::Duration;

use reveil::{ipc, model, paths::Paths, store::Store};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;

const REVEIL: &str = env!("CARGO_BIN_EXE_reveil");
const TERN: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/tern/fake-tern.sh");

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Fixture {
    root: tempfile::TempDir,
    paths: Paths,
    cli_bin: PathBuf,
    daemon_bin: PathBuf,
    tern: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config.toml");
        let state_dir = root.path().join("s");
        let cli_bin = root.path().join("cli-bin");
        let daemon_bin = root.path().join("daemon-bin");
        let tern = root.path().join("tern");
        std::fs::write(&config, "[settings]\nmax_concurrent = 1\n").unwrap();
        for dir in [&cli_bin, &daemon_bin, &tern] {
            std::fs::create_dir(dir).unwrap();
        }
        symlink(TERN, daemon_bin.join("tern")).unwrap();
        symlink(REVEIL, daemon_bin.join("git")).unwrap();
        symlink(REVEIL, cli_bin.join("wt")).unwrap();
        Self {
            paths: Paths {
                config,
                socket: state_dir.join("daemon.sock"),
                database: state_dir.join("state.sqlite3"),
                runs_dir: state_dir.join("runs"),
                state_dir,
            },
            root,
            cli_bin,
            daemon_bin,
            tern,
        }
    }

    fn command(&self, search_path: &Path) -> Command {
        let mut command = Command::new(REVEIL);
        command
            .env_clear()
            .env("HOME", self.root.path())
            .env("PATH", search_path)
            .env("FAKE_TERN", &self.tern)
            // Any accidental shell invocation also leaves a line in calls.log.
            .env("SHELL", self.daemon_bin.join("tern"))
            .arg("--config")
            .arg(&self.paths.config)
            .arg("--state-dir")
            .arg(&self.paths.state_dir)
            .stdin(Stdio::null());
        command
    }

    fn doctor(&self) -> (ExitStatus, Value) {
        self.doctor_with(&[])
    }

    fn doctor_with(&self, flags: &[&str]) -> (ExitStatus, Value) {
        let output = self
            .command(&self.cli_bin)
            .args(["--json", "doctor"])
            .args(flags)
            .output()
            .unwrap();
        let report = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|err| panic!("{err}: {}", String::from_utf8_lossy(&output.stderr)));
        (output.status, report)
    }

    async fn daemon(&self) -> Daemon {
        let daemon = Daemon(
            self.command(&self.daemon_bin)
                .args(["daemon", "run"])
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                if ipc::call_opt(&self.paths, model::Command::Status)
                    .await
                    .unwrap()
                    .is_some()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("daemon started serving IPC");
        daemon
    }

    fn assert_read_only_tern_probe(&self) {
        let log = std::fs::read_to_string(self.tern.join("calls.log")).unwrap();
        let commands: Vec<_> = log
            .lines()
            .filter_map(|line| line.split_whitespace().next())
            .collect();
        assert_eq!(commands, ["inspect"]);
    }
}

fn check<'a>(report: &'a Value, name: &str) -> &'a Value {
    report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["name"] == name)
        .unwrap_or_else(|| panic!("missing {name} check: {report}"))
}

#[test]
fn stopped_daemon_leaves_tools_unchecked_without_creating_state() {
    let fixture = Fixture::new();
    let (status, report) = fixture.doctor();
    assert_eq!(status.code(), Some(1));
    assert_eq!(check(&report, "daemon")["status"], "problem");
    assert!(
        check(&report, "daemon")["message"]
            .as_str()
            .unwrap()
            .contains("not running")
    );
    for name in [
        "database",
        "git",
        "wt",
        "tern_connection",
        "notification_test",
        "omp",
    ] {
        assert_eq!(check(&report, name)["status"], "unchecked", "{report}");
    }

    let (status, report) = fixture.doctor_with(&["--test-notification"]);
    assert_eq!(status.code(), Some(1));
    let test = check(&report, "notification_test");
    assert_eq!(test["status"], "problem", "{report}");
    assert!(
        test["message"]
            .as_str()
            .unwrap()
            .starts_with("No notification sent")
    );
    assert!(!fixture.paths.state_dir.exists());
    assert!(!fixture.tern.join("calls.log").exists());

    drop(Store::open(&fixture.paths.database).unwrap());
    let (_, report) = fixture.doctor();
    assert_eq!(check(&report, "database")["status"], "ok", "{report}");
    assert!(!fixture.paths.state_dir.join("state.sqlite3-wal").exists());
    assert!(!fixture.paths.state_dir.join("state.sqlite3-shm").exists());
}

#[tokio::test]
async fn running_daemon_distinguishes_unreachable_tern_from_missing_tools() {
    let fixture = Fixture::new();
    symlink(REVEIL, fixture.daemon_bin.join("wt")).unwrap();
    std::fs::write(fixture.tern.join("down"), "").unwrap();
    let _daemon = fixture.daemon().await;

    let (status, report) = fixture.doctor();
    assert_eq!(status.code(), Some(1));
    for name in ["daemon", "git", "wt", "tern"] {
        assert_eq!(check(&report, name)["status"], "ok", "{report}");
    }
    assert_eq!(check(&report, "tern_connection")["status"], "problem");
    assert_eq!(check(&report, "notification_test")["status"], "unchecked");
    let status = ipc::call(&fixture.paths, model::Command::Status)
        .await
        .unwrap();
    assert!(status["outbox"]["last_success_at"].is_null());
    assert!(status["outbox"]["last_failure_at"].is_null());
    fixture.assert_read_only_tern_probe();
}

#[tokio::test]
async fn doctor_requests_one_sample_from_the_daemon_only_when_opted_in() {
    let fixture = Fixture::new();
    std::fs::create_dir(&fixture.paths.state_dir).unwrap();
    let listener = UnixListener::bind(&fixture.paths.socket).unwrap();
    for opt_in in [false, true] {
        let mut cli = tokio::process::Command::from(fixture.command(&fixture.cli_bin));
        cli.kill_on_drop(true).args(["--json", "doctor"]);
        if opt_in {
            cli.arg("--test-notification");
        }
        let (output, samples) = tokio::time::timeout(Duration::from_secs(5), async {
            let output = cli.output();
            tokio::pin!(output);
            let mut samples = 0;
            loop {
                tokio::select! {
                    output = &mut output => break (output.unwrap(), samples),
                    accepted = listener.accept() => {
                        let (stream, _) = accepted.unwrap();
                        let (reader, mut writer) = stream.into_split();
                        let mut line = String::new();
                        BufReader::new(reader).read_line(&mut line).await.unwrap();
                        let request: Value = serde_json::from_str(&line).unwrap();
                        let result = match request["command"]["method"].as_str().unwrap() {
                            "status" => json!({
                                "pid": 1,
                                "config": fixture.paths.config,
                                "state_dir": fixture.paths.state_dir,
                            }),
                            "doctor" => Value::Null,
                            "test_notification" => {
                                samples += 1;
                                json!({"ok": true})
                            }
                            method => panic!("unexpected doctor request: {method}"),
                        };
                        let reply = json!({"id": request["id"], "result": result});
                        writer.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
                    }
                }
            }
        })
        .await
        .expect("doctor finished against the stand-in daemon");
        assert_eq!(samples, if opt_in { 1 } else { 0 });
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        let test = check(&report, "notification_test");
        assert_eq!(test["status"], if opt_in { "ok" } else { "unchecked" });
        if opt_in {
            assert!(
                test["message"]
                    .as_str()
                    .unwrap()
                    .contains("display was not verified")
            );
        }
    }
}

#[tokio::test]
async fn wt_on_the_cli_path_does_not_hide_its_absence_in_the_daemon() {
    let fixture = Fixture::new();
    let _daemon = fixture.daemon().await;

    let (status, report) = fixture.doctor();
    assert_eq!(status.code(), Some(1));
    assert_eq!(check(&report, "daemon")["status"], "ok", "{report}");
    assert_eq!(
        check(&report, "tern_connection")["status"],
        "ok",
        "{report}"
    );
    let wt = check(&report, "wt");
    assert_eq!(wt["status"], "problem");
    assert!(
        wt["message"]
            .as_str()
            .unwrap()
            .contains("Available to this CLI"),
        "{report}"
    );
    fixture.assert_read_only_tern_probe();
}
