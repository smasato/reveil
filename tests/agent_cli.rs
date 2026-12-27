use reveil::{ipc, model, paths::Paths, store::Store};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

struct Fixture {
    _root: tempfile::TempDir,
    paths: Paths,
}

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let paths = Paths::new(
            Some(root.path().join("config.toml")),
            Some(root.path().join("s")),
        )
        .unwrap();
        std::fs::write(
            &paths.config,
            r#"
[defaults]
repo = "/tmp"
base_branch = "main"
[tasks.review]
enabled = false
prompt = "Prompt must not appear in a summary"
rrule = "FREQ=DAILY"
dtstart = "2026-01-01T00:00:00"
"#,
        )
        .unwrap();
        Self { _root: root, paths }
    }

    fn cli(&self) -> Command {
        let mut cli = Command::new(env!("CARGO_BIN_EXE_reveil"));
        cli.env_clear()
            .env("HOME", self._root.path())
            .env("PATH", self._root.path())
            .arg("--config")
            .arg(&self.paths.config)
            .arg("--state-dir")
            .arg(&self.paths.state_dir)
            .stdin(Stdio::null());
        cli
    }

    fn json(&self, args: &[&str], exit: i32) -> Value {
        let output = self.cli().arg("--json").args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(exit), "{args:?}: {output:?}");
        serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|e| panic!("{args:?}: {e}: {output:?}"))
    }

    async fn start(&self) -> Daemon {
        let daemon = Daemon(
            self.cli()
                .args(["daemon", "run"])
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        tokio::time::timeout(Duration::from_secs(4), async {
            while ipc::call_opt(&self.paths, model::Command::Status)
                .await
                .unwrap()
                .is_none()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("daemon startup");
        daemon
    }

    fn run(id: &str, status: &str, released: bool) -> model::RunRecord {
        let at = "2026-01-01T00:00:00Z";
        serde_json::from_value(json!({
            "id": id, "task_id": "review", "status": status, "scheduled_at": at,
            "created_at": at, "updated_at": at, "started_at": at,
            "finished_at": (status != "working").then_some(at), "repo": "/tmp", "timeout_secs": 60,
            "branch": "", "result_path": "/tmp/result", "artifacts": [], "released": released,
            "prompt_submitted": true, "saw_activity": true, "tab_closed": false,
            "segment": 1, "awaiting_stop": false, "interrupt_sent": false, "manual": true
        }))
        .unwrap()
    }

    fn save(&self, id: &str, status: &str, released: bool) {
        Store::open(&self.paths.database)
            .unwrap()
            .save(&Self::run(id, status, released), "test outcome")
            .unwrap();
    }
}

#[test]
fn task_timing_can_switch_modes_without_inventing_a_scheduled_run() {
    let f = Fixture::new();
    f.json(
        &[
            "task",
            "add",
            "inbox",
            "--prompt",
            "Review requests",
            "--poll-interval",
            "5m",
            "--preflight",
            "exit 10",
        ],
        0,
    );
    let show = || f.json(&["task", "show", "inbox"], 0);
    let disabled = show();
    assert_eq!(disabled["task"]["enabled"], false);
    assert_eq!(disabled["task"]["preflight"], json!(["exit 10"]));
    assert_eq!(disabled["polling"]["interval_secs"], 300);
    assert_eq!(disabled["polling"]["checking"], false);
    assert!(disabled["task"].get("rrule").is_none());
    assert!(disabled["task"].get("dtstart").is_none());
    let explanation = f.json(&["task", "show", "inbox", "--explain"], 0);
    assert_eq!(explanation["fields"]["poll_interval"]["value"], 300);
    assert_eq!(
        explanation["fields"]["poll_interval"]["source"]["scope"],
        "task"
    );
    assert!(explanation["fields"].get("rrule").is_none());
    f.json(
        &[
            "task",
            "set",
            "inbox",
            "max_poll_failures",
            "3",
            "max_poll_unchecked",
            "1h",
            "loop_limit",
            "2",
            "loop_interval",
            "10m",
        ],
        0,
    );
    let explanation = f.json(&["task", "show", "inbox", "--explain"], 0);
    let fields = &explanation["fields"];
    assert_eq!(fields["max_poll_failures"]["value"], 3);
    assert_eq!(fields["max_poll_unchecked"]["value"], 3600);
    assert_eq!(fields["loop_interval"]["value"], 600);
    let list = f.json(&["task", "list", "--fields", "loop_interval_secs,max_poll_failures,max_poll_unchecked_secs,poll_windows,loop_windows"], 0);
    assert_eq!(list["inbox"]["loop_interval_secs"], 600);
    assert_eq!(list["review"]["loop_interval_secs"], 0);
    assert!(list["review"]["max_poll_failures"].is_null());

    f.json(&["task", "enable", "inbox"], 0);
    let list = f.json(
        &[
            "task",
            "list",
            "--fields",
            "has_schedule,rrule,dtstart,poll_interval_secs,next_run",
        ],
        0,
    );
    assert_eq!(
        list["inbox"],
        json!({
            "has_schedule": false, "rrule": null, "dtstart": null,
            "poll_interval_secs": 300, "next_run": null
        })
    );
    assert_eq!(list["review"]["has_schedule"], true);
    assert!(list["review"]["poll_interval_secs"].is_null());

    let recurrence = ["rrule", "FREQ=DAILY", "dtstart", "2026-01-01T00:00:00"];
    let set = |pairs: &[&str], exit| f.json(&[&["task", "set", "inbox"], pairs].concat(), exit);
    set(&recurrence, 0);
    let both = f.json(&["task", "list", "--summary"], 0);
    assert_eq!(both["inbox"]["has_schedule"], true);
    assert_eq!(both["inbox"]["poll_interval_secs"], 300);
    assert!(both["inbox"]["next_run"].is_string());
    set(&["rrule", ""], 1);
    assert_eq!(show()["task"]["rrule"], "FREQ=DAILY");
    set(&["rrule", "", "dtstart", "", "poll_interval", "2m"], 0);
    let polled = show();
    assert!(polled["next_run"]["at"].is_null());
    assert_eq!(polled["next_run"]["label"], "on poll");
    assert_eq!(polled["polling"]["interval_secs"], 120);
    set(&[&recurrence[..], &["poll_interval", ""]].concat(), 0);
    let scheduled = show();
    assert!(scheduled["polling"].is_null());
    assert!(scheduled["next_run"]["at"].is_string());
    assert!(!f.paths.database.exists());
}

#[tokio::test]
async fn task_check_uses_the_daemon_without_queuing_work_or_moving_the_poll() {
    let f = Fixture::new();
    let original = std::fs::read_to_string(&f.paths.config).unwrap();
    std::fs::write(
        &f.paths.config,
        format!("{original}\npreflight = ['exit 10']\n"),
    )
    .unwrap();
    f.json(
        &[
            "task",
            "add",
            "inbox",
            "--prompt",
            "Review",
            "--probe",
            "exit 0",
            "--poll-interval",
            "5m",
        ],
        0,
    );
    let check = ["task", "check", "inbox"];
    assert_eq!(f.json(&check, 1)["error"]["code"], "daemon_unavailable");
    let _daemon = f.start().await;
    let before = f.json(&["status"], 0);
    let result = f.json(&check, 0);
    assert_eq!(result["result"], "work", "{result}");
    assert!(result["summary"].is_string());
    assert_eq!(f.json(&["task", "check", "review"], 0)["result"], "empty");
    let shown = f.json(&["task", "show", "inbox"], 0);
    assert_eq!(shown["polling"], before["polling"]["inbox"]);
    assert_eq!(shown["polling"]["interval_secs"], 300);
    assert_eq!(f.json(&["history"], 0), json!([]));
}

#[test]
fn poll_trigger_survives_offline_history_projection_and_human_output() {
    let f = Fixture::new();
    let mut run = Fixture::run("detected", "success", true);
    run.manual = false;
    run.polled = true;
    Store::open(&f.paths.database)
        .unwrap()
        .save(&run, "work detected")
        .unwrap();
    assert_eq!(
        f.json(&["history", "--fields", "id,polled,manual"], 0),
        json!([{"id":"detected", "polled":true, "manual":false}])
    );
    for args in [&["history"][..], &["show", "detected"]] {
        let output = f.cli().args(args).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.split_whitespace().any(|word| word == "poll"), "{text}");
    }
}

#[tokio::test]
async fn human_run_lists_distinguish_checks_from_requested_machines_and_show_capacity() {
    let f = Fixture::new();
    let config = std::fs::read_to_string(&f.paths.config).unwrap();
    std::fs::write(
        &f.paths.config,
        format!("[settings]\nworker_id = 'mini'\n{config}"),
    )
    .unwrap();
    let mut queued = Fixture::run("waiting", "queued", false);
    queued.started_at = None;
    queued.finished_at = None;
    queued.requested_worker = Some("studio".into());
    let mut store = Store::open(&f.paths.database).unwrap();
    let text = |args: &[&str]| {
        let output = f.cli().args(args).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    store.save(&queued, "waiting for machine").unwrap();
    let history = text(&["history"]);
    assert!(
        history.contains("MACHINE") && history.contains("studio (requested)"),
        "{history}"
    );
    queued.worker_id = Some("mini".into());
    store.save(&queued, "checking").unwrap();
    let history = text(&["history"]);
    assert!(
        history.contains("mini (checks) · studio (requested)"),
        "{history}"
    );
    drop(store);
    let _daemon = f.start().await;
    let request = serde_json::from_value(json!({
        "protocol": model::delegation::PROTOCOL, "worker":"studio", "capacity":0, "runs":[],
        "low_providers":["anthropic"], "load":{"cpu":22.1,"memory":44.2}
    }))
    .unwrap();
    ipc::call(&f.paths, model::Command::WorkerSync(Box::new(request)))
        .await
        .unwrap();
    let output = text(&["worker", "status"]);
    for label in [
        "MACHINE",
        "CAN ACCEPT",
        "at capacity",
        "LOW REMAINING QUOTA",
        "anthropic",
        "22% / 44%",
    ] {
        assert!(output.contains(label), "{output}");
    }
}

#[tokio::test]
async fn fleet_reports_unavailable_workers_and_keeps_run_details_local() {
    let f = Fixture::new();
    let fleet = f.paths.config.with_file_name("fleet.json");
    std::fs::write(&fleet, r#"[{"id":"mini","local":true}]"#).unwrap();
    let offline = f.json(&["fleet", "doctor"], 1);
    assert_eq!(offline["workers"][0]["problem"], "Daemon offline");
    assert_eq!(offline["summary"]["online"], 0);

    let config = std::fs::read_to_string(&f.paths.config).unwrap();
    std::fs::write(
        &f.paths.config,
        format!("[settings]\nworker_id = 'mini'\n{config}"),
    )
    .unwrap();
    f.paths.ensure_state().unwrap();
    f.save("private-run", "failed", false);
    let _daemon = f.start().await;
    let doctor = f.json(&["fleet", "doctor"], 0);
    assert_eq!(
        doctor["workers"][0]["daemon_version"],
        env!("CARGO_PKG_VERSION")
    );
    for command in ["status", "attention"] {
        let data = f.json(&["fleet", command], 0);
        assert_eq!(data["summary"]["online"], 1);
        assert_eq!(data["summary"]["needs_action"], 1);
        assert_eq!(data["workers"][0]["recovery"], 1);
        assert!(!data.to_string().contains("private-run"));
        assert!(!data.to_string().contains("action_tokens"));
    }
    let forecast = f.json(&["fleet", "schedule", "--next", "12h"], 0);
    assert_eq!(forecast["workers"][0]["online"], true, "{forecast}");
    assert!(!forecast.to_string().contains("private-run"));
    assert!(!forecast.to_string().contains("review"));
    assert!(f.json(&["fleet", "schedule", "--next", "0s"], 1)["error"].is_object());
    std::fs::write(&fleet, r#"[{"id":"wrong","local":true}]"#).unwrap();
    let wrong = f.json(&["fleet", "doctor"], 1);
    assert_eq!(wrong["workers"][0]["problem"], "Machine ID mismatch");
    assert_eq!(wrong["summary"]["recovery"], 0);
}

#[test]
fn delegated_claims_and_shared_locks_ignore_local_path_overrides() {
    let f = Fixture::new();
    let origin = f._root.path().join("origin.json");
    std::fs::write(
        &origin,
        r#"{"destination":"mini","binary":null,"shared_locks":["ui"]}"#,
    )
    .unwrap();
    for args in [
        &[
            "claim",
            "acquire",
            "issue:1",
            "--run",
            "run",
            "--note",
            "keep this",
        ][..],
        &["claim", "release", "issue:1", "--run", "run"],
        &["claim", "list", "--abandoned"],
        &["lock", "acquire", "ui", "--run", "run"],
        &["lock", "release", "ui", "--run", "run"],
    ] {
        for explicit in [true, false] {
            let mut cli = if explicit {
                f.cli()
            } else {
                let mut cli = Command::new(env!("CARGO_BIN_EXE_reveil"));
                cli.env_clear()
                    .env("HOME", f._root.path())
                    .env("REVEIL_CONFIG", &f.paths.config)
                    .env("REVEIL_STATE_DIR", &f.paths.state_dir);
                cli
            };
            let output = cli
                .env("REVEIL_ORIGIN", &origin)
                .env("REVEIL_SSH", "/bin/echo")
                .arg("--json")
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            let text = String::from_utf8(output.stdout).unwrap();
            assert!(
                text.contains("mini exec") && text.contains("--json"),
                "{text}"
            );
            assert!(!text.contains(f._root.path().to_str().unwrap()), "{text}");
            for arg in args {
                assert!(text.contains(arg), "{text}");
            }
        }
    }
    let output = f
        .cli()
        .env("REVEIL_ORIGIN", &origin)
        .env("REVEIL_SSH", "/usr/bin/false")
        .args(["claim", "list"])
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "no fallback to the worker's empty claim list"
    );
    let output = f
        .cli()
        .env("REVEIL_ORIGIN", origin)
        .env("REVEIL_SSH", "/bin/echo")
        .args(["lock", "acquire", "local-only", "--run", "run"])
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "a local lock must not go to the origin"
    );
}

#[tokio::test]
async fn worker_sessions_replace_the_previous_copy_only_after_adoption() {
    let f = Fixture::new();
    f.paths.ensure_state().unwrap();
    let id = ulid::Ulid::generate().to_string();
    let mut run = Fixture::run(&id, "failed", false);
    run.worker_id = Some("studio".into());
    Store::open(&f.paths.database)
        .unwrap()
        .save(&run, "delegated")
        .unwrap();
    let sessions = f.paths.run_dir(&id).join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::write(sessions.join("old"), "original").unwrap();
    let upload = f._root.path().join("upload");
    std::fs::create_dir_all(upload.join("sessions")).unwrap();
    std::fs::write(upload.join("sessions/new"), "replacement").unwrap();
    std::fs::write(upload.join("unrelated"), "not a session").unwrap();
    let _daemon = f.start().await;
    let send = |entry: &str, transcript: &str| {
        let mut archive = Command::new("/usr/bin/tar")
            .arg("-czf")
            .arg("-")
            .arg("-C")
            .arg(&upload)
            .arg(entry)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let output = f
            .cli()
            .args(["worker", "sessions", &id, "--transcript", transcript])
            .stdin(archive.stdout.take().unwrap())
            .output()
            .unwrap();
        assert!(archive.wait().unwrap().success());
        output
    };
    let original = || {
        assert_eq!(
            std::fs::read_to_string(sessions.join("old")).unwrap(),
            "original"
        )
    };
    for (entry, transcript) in [
        ("unrelated", "sessions/new"),
        ("sessions", "sessions/missing"),
        ("sessions", "sessions/../sessions/new"),
    ] {
        assert!(!send(entry, transcript).status.success());
        original();
    }
    let db = rusqlite::Connection::open(&f.paths.database).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_install BEFORE UPDATE ON runs
                      BEGIN SELECT RAISE(ABORT, 'cannot save conversation'); END;",
    )
    .unwrap();
    let failed = send("sessions", "sessions/new");
    assert!(!failed.status.success());
    assert!(
        String::from_utf8_lossy(&failed.stderr).contains("cannot save conversation"),
        "{failed:?}"
    );
    original();
    db.execute_batch("DROP TRIGGER fail_install").unwrap();
    let installed = send("sessions", "sessions/new");
    assert!(installed.status.success(), "{installed:?}");
    assert!(!sessions.join("old").exists());
    assert_eq!(
        std::fs::read_to_string(sessions.join("new")).unwrap(),
        "replacement"
    );
    let saved = Store::open(&f.paths.database)
        .unwrap()
        .get(&id)
        .unwrap()
        .unwrap();
    assert_eq!(
        saved.native_session.unwrap().value,
        sessions.join("new").to_string_lossy()
    );
}

fn offer_from_cli(f: &Fixture) -> Value {
    use std::io::Write;
    let mut child = f
        .cli()
        .args(["worker", "sync"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let request = json!({"protocol": model::delegation::PROTOCOL, "worker":"studio", "capacity":1, "runs":[]});
    write!(child.stdin.take().unwrap(), "{request}").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

#[tokio::test]
async fn worker_sync_redelivers_the_original_files_and_one_run_model() {
    let f = Fixture::new();
    let config = std::fs::read_to_string(&f.paths.config).unwrap();
    let config = format!("[settings]\nworker_id='mini'\n{config}\nworkers=['studio']\n");
    std::fs::write(&f.paths.config, &config).unwrap();
    let bin = f._root.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    std::fs::write(bin.join("review"), "original instructions").unwrap();
    let _daemon = f.start().await;
    let run = f.json(
        &[
            "run",
            "review",
            "--worker",
            "studio",
            "--model",
            "provider/once",
        ],
        0,
    );
    let first = offer_from_cli(&f);
    assert_eq!(first["assignment"]["run"]["id"], run["id"]);
    assert_eq!(first["files"][0]["text"], "original instructions");
    std::fs::write(bin.join("review"), "different instructions").unwrap();
    std::fs::write(bin.join("extra"), "not in the original assignment").unwrap();
    std::fs::write(
        &f.paths.config,
        config.replace("Prompt must not appear in a summary", "changed prompt"),
    )
    .unwrap();
    ipc::call(&f.paths, model::Command::Reload).await.unwrap();
    let repeated = offer_from_cli(&f);
    assert_eq!(repeated["files"], first["files"]);
    assert_eq!(repeated["assignment"], first["assignment"]);
    assert!(
        repeated["assignment"]["settings"]
            .to_string()
            .contains("provider/once")
    );
}

#[tokio::test]
async fn worker_sync_returns_a_refusal_when_shared_files_cannot_be_sent() {
    let f = Fixture::new();
    let config = std::fs::read_to_string(&f.paths.config).unwrap();
    std::fs::write(
        &f.paths.config,
        format!("[settings]\nworker_id = 'mini'\n{config}\nworkers = ['studio']\n"),
    )
    .unwrap();
    let bin = f._root.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    std::fs::File::create(bin.join("large"))
        .unwrap()
        .set_len((8 << 20) + 1)
        .unwrap();
    let _daemon = f.start().await;
    let run = f.json(&["run", "review", "--worker", "studio"], 0);
    let reply = offer_from_cli(&f);
    assert!(reply["assignment"].is_null(), "{reply}");
    assert_eq!(reply["refusal"][0], run["id"], "{reply}");
    assert!(reply["refusal"][1].as_str().unwrap().contains("exceeds"));
}

#[tokio::test]
async fn worker_sync_batches_large_reports_without_losing_or_repeating_runs() {
    use model::delegation::{PROTOCOL, Request};
    use std::collections::HashSet;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let origin = Fixture::new();
    let worker = Fixture::new();
    let mut config = String::from(
        "[settings]\nworker_id='mini'\n[defaults]\nrepo='/tmp'\nbase_branch='main'\nworkers=['studio']\n",
    );
    const COUNT: usize = 9;
    for i in 0..COUNT {
        writeln!(
            config,
            "[tasks.job{i}]\nprompt='review'\nrrule='FREQ=DAILY'\ndtstart='2026-01-01T00:00:00'"
        )
        .unwrap();
    }
    std::fs::write(&origin.paths.config, config).unwrap();
    std::fs::write(
        &worker.paths.config,
        "[settings]\nworker_id='studio'\n[worker]\norigin='mini'\nrequire_ac=false\n",
    )
    .unwrap();
    let _origin = origin.start().await;
    let mut saved = Store::open(&worker.paths.database).unwrap();
    let db = rusqlite::Connection::open(&worker.paths.database).unwrap();
    let mut active = Vec::new();
    // Start the worker with a backlog of completed, unresolved runs. A
    // needs_attention report stays on the worker after delivery.
    for i in 0..COUNT {
        let task = format!("job{i}");
        let queued = origin.json(&["run", &task, "--worker", "studio"], 0);
        let offer = serde_json::from_value(json!({
            "protocol":PROTOCOL, "worker":"studio", "capacity":1, "runs":active
        }))
        .unwrap();
        let reply = ipc::call(&origin.paths, model::Command::WorkerSync(Box::new(offer)))
            .await
            .unwrap();
        let assignment = &reply["assignment"];
        let mut run: model::RunRecord = serde_json::from_value(assignment["run"].clone()).unwrap();
        assert_eq!(run.id, queued["id"]);
        active.push(json!({
            "id":run.id, "status":"working", "branch":"", "segment":run.segment,
            "paused":false, "released":false, "published":false,
            "prompt_submitted":true, "saw_activity":true
        }));
        let directory = worker.paths.run_dir(&run.id);
        std::fs::create_dir_all(&directory).unwrap();
        run.result_path = directory.join("result.json");
        run.status = model::RunStatus::Attention;
        run.prompt_submitted = true;
        run.saw_activity = true;
        run.finished_at = Some(chrono::Utc::now());
        run.deadline = None;
        run.summary = Some(format!("review {task}"));
        run.artifacts = vec![format!("https://example.org/{task}")];
        let mut report = json!({
            "outcome":"needs_attention", "summary":run.summary, "artifacts":run.artifacts
        })
        .to_string();
        // Tabs are legal JSON whitespace but take twice as many bytes in the RPC.
        report.extend(std::iter::repeat_n(
            if i < 5 { '\t' } else { ' ' },
            (1 << 20) - report.len(),
        ));
        std::fs::write(&run.result_path, report).unwrap();
        // A pre-upgrade worker has a validated file stamp but no transfer queue.
        let meta = std::fs::metadata(&run.result_path).unwrap();
        run.report_stamp = Some(format!(
            "{}:{}:{}:{}:{}",
            meta.dev(),
            meta.ino(),
            meta.mtime(),
            meta.mtime_nsec(),
            meta.len()
        ));
        saved.save(&run, "waiting for a reply").unwrap();
        db.execute(
            "INSERT INTO leases (run_id, assignment, grace_secs, contact, paused, settled)
             VALUES (?1, ?2, 3600, ?3, 0, 0)",
            rusqlite::params![
                run.id,
                assignment.to_string(),
                chrono::Utc::now().timestamp_micros()
            ],
        )
        .unwrap();
    }

    // Route the worker's SSH stdin through the actual CLI and the origin's socket.
    let transport = worker._root.path().join("local-ssh");
    std::fs::write(
        &transport,
        r#"#!/bin/sh
set -eu
packet=$(/usr/bin/mktemp "$HOME/packet.XXXXXX")
/bin/cat >"$packet"
exec "$CLI" --config "$CONFIG" --state-dir "$STATE" --json worker sync <"$packet"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&transport, std::fs::Permissions::from_mode(0o700)).unwrap();
    let _worker = Daemon(
        worker
            .cli()
            .env("REVEIL_SSH", transport)
            .env("CLI", env!("CARGO_BIN_EXE_reveil"))
            .env("CONFIG", &origin.paths.config)
            .env("STATE", &origin.paths.state_dir)
            .args(["daemon", "run"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let received = Store::open(&origin.paths.database).unwrap();
    let runs = tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            let runs = received.history(None, COUNT).unwrap();
            if runs.len() == COUNT && runs.iter().all(|r| r.status == model::RunStatus::Attention) {
                break runs;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("all nine reports should arrive without waiting for a normal heartbeat");
    for run in &runs {
        assert_eq!(
            run.artifacts,
            [format!("https://example.org/{}", run.task_id)]
        );
        assert_eq!(run.summary, Some(format!("review {}", run.task_id)));
    }
    let mut sent = HashSet::new();
    for packet in std::fs::read_dir(worker._root.path()).unwrap() {
        let packet = packet.unwrap();
        if !packet.file_name().to_string_lossy().starts_with("packet.") {
            continue;
        }
        let request: Request =
            serde_json::from_slice(&std::fs::read(packet.path()).unwrap()).unwrap();
        assert_eq!(request.runs.len(), COUNT);
        for run in request.runs {
            assert!(
                run.summary.is_none(),
                "the report already carries its summary"
            );
            if let Some(text) = run.report {
                assert_eq!(text.len(), 1 << 20);
                assert!(sent.insert(run.id), "resent a confirmed report");
            }
        }
    }
    assert_eq!(sent.len(), COUNT);
}

#[tokio::test]
async fn retained_work_is_inspectable_offline_but_never_removed_for_a_failed_run() {
    let fixture = Fixture::new();
    assert_eq!(fixture.json(&["cleanup", "list"], 0), json!([]));
    let mut run = Fixture::run("inspect-me", "failed", false);
    let worktree = fixture._root.path().join("retained");
    std::fs::create_dir(&worktree).unwrap();
    std::fs::write(worktree.join("notes"), "pending edits").unwrap();
    run.worktree = Some(worktree.clone());
    run.branch = "omp/review".into();
    run.artifacts
        .push("https://github.com/example/app/pull/7".into());
    Store::open(&fixture.paths.database)
        .unwrap()
        .save(&run, "failure to inspect")
        .unwrap();
    let inventory = fixture.json(&["cleanup", "list"], 0);
    assert_eq!(inventory[0]["id"], run.id);
    assert_eq!(inventory[0]["worktree"], json!(worktree));
    assert_eq!(inventory[0]["pull_requests"], json!(run.artifacts));
    let inspect = ["cleanup", "inspect", &run.id];
    let retry = ["cleanup", "retry", &run.id];
    let item = fixture.json(&inspect, 0);
    assert_eq!(item["retryable"], false);
    assert!(item["reason"].as_str().unwrap().contains("recovery"));
    assert_eq!(
        fixture.json(&retry, 1)["error"]["code"],
        "daemon_unavailable"
    );
    let _daemon = fixture.start().await;
    assert_eq!(fixture.json(&inspect, 0)["retryable"], false);
    assert_eq!(fixture.json(&retry, 1)["error"]["code"], "daemon_rejected");
    assert_eq!(
        std::fs::read_to_string(worktree.join("notes")).unwrap(),
        "pending edits"
    );
}

#[tokio::test]
async fn partial_config_start_reports_the_bad_task_and_keeps_the_good_one_available() {
    let fixture = Fixture::new();
    let mut config = std::fs::read_to_string(&fixture.paths.config).unwrap();
    config.push_str("\n[tasks.bad]\nprompt = 42\n");
    std::fs::write(&fixture.paths.config, config).unwrap();
    let _daemon = fixture.start().await;
    let status = fixture.json(&["status"], 0);
    assert!(status["task_config_errors"]["bad"].is_string());
    assert_eq!(
        fixture.json(&["run", "review", "--dry-run"], 0)["would_enqueue"],
        true
    );
    assert_eq!(
        fixture.json(&["run", "bad"], 1)["error"]["code"],
        "config_invalid"
    );
    assert_eq!(
        fixture.json(&["config", "check"], 1)["error"]["code"],
        "config_invalid"
    );
    for args in [["--repo", "/tmp"], ["--task", "review"]] {
        assert_eq!(
            fixture.json(&["daemon", "resume", args[0], args[1]], 0)["resumed"],
            false
        );
    }
    let both = fixture
        .cli()
        .args([
            "--json", "daemon", "resume", "--repo", "/tmp", "--task", "review",
        ])
        .output()
        .unwrap();
    assert!(!both.status.success());
    let error: Value = serde_json::from_slice(&both.stdout).unwrap();
    assert_eq!(error["error"]["code"], "invalid_arguments");
}

#[tokio::test]
async fn clear_requires_explicit_confirmation_for_a_lost_worker_stop() {
    let f = Fixture::new();
    let mut store = Store::open(&f.paths.database).unwrap();
    for (id, worker) in [("lost", Some("studio")), ("local", None)] {
        let mut run = Fixture::run(id, "interrupted", false);
        run.worker_id = worker.map(String::from);
        run.awaiting_stop = true;
        store
            .save(&run, "pending stop from an older daemon")
            .unwrap();
    }
    let _daemon = f.start().await;
    assert_eq!(
        f.json(&["clear", "lost"], 1)["error"]["code"],
        "daemon_rejected"
    );
    assert_eq!(
        f.json(&["clear", "local", "--confirm-stopped"], 1)["error"]["code"],
        "daemon_rejected"
    );
    assert_eq!(
        f.json(
            &["clear", "lost", "--confirm-stopped", "--if-segment", "0"],
            1
        )["error"]["code"],
        "state_changed"
    );
    assert!(store.get("lost").unwrap().unwrap().awaiting_stop);
    let cleared = f.json(
        &["clear", "lost", "--confirm-stopped", "--if-segment", "1"],
        0,
    );
    assert_eq!(cleared["released"], true);
    assert_eq!(cleared["awaiting_stop"], false);
    assert!(store.get("local").unwrap().unwrap().awaiting_stop);
}

#[tokio::test]
async fn attention_and_resume_agree_after_the_origin_withdraws_a_run() {
    let f = Fixture::new();
    let mut run = Fixture::run("withdrawn", "interrupted", false);
    run.worktree = Some(f._root.path().to_owned());
    run.native_session = Some(
        serde_json::from_value(json!({"source":"tern","agent":"omp","kind":"id","value":"s"}))
            .unwrap(),
    );
    let dir = f.paths.run_dir(&run.id);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("origin.json"),
        r#"{"destination":"mini","shared_locks":[]}"#,
    )
    .unwrap();
    Store::open(&f.paths.database)
        .unwrap()
        .save(&run, "withdrawn")
        .unwrap();
    let _daemon = f.start().await;
    assert_eq!(
        f.json(&["attention"], 0)[0]["available_actions"],
        json!(["clear"])
    );
    assert_eq!(
        f.json(&["show", "withdrawn"], 0)["run"]["resume_blocked"],
        true
    );
    assert_eq!(
        f.json(&["resume", "withdrawn"], 1)["error"]["code"],
        "daemon_rejected"
    );
}

#[tokio::test]
async fn stale_commands_do_not_mutate_a_later_segment_and_preview_never_enqueues() {
    let fixture = Fixture::new();
    fixture.save("r", "failed", false);
    let _daemon = fixture.start().await;
    for args in [
        &["task", "memory", "clear", "missing"][..],
        &["task", "follow-up", "cancel", "missing", "ci"],
    ] {
        assert_eq!(fixture.json(args, 1)["error"]["code"], "task_not_found");
    }
    let error = fixture.json(&["run", "review", "--dry-run"], 1);
    assert_eq!(error["error"]["code"], "task_locked");
    assert_eq!(error["error"]["blocking_run_id"], "r");
    assert_eq!(error["error"]["retryable"], false);
    for args in [
        &["clear", "r", "--if-status", "timed_out"][..],
        &["resume", "r", "--if-segment", "0"],
        &[
            "interrupt",
            "r",
            "--if-status",
            "queued",
            "--if-segment",
            "0",
        ],
    ] {
        assert_eq!(fixture.json(args, 1)["error"]["code"], "state_changed");
    }
    let attention = fixture.json(&["attention"], 0);
    assert_eq!(attention[0]["category"], "needs_recovery");
    assert_eq!(attention[0]["available_actions"], json!(["clear"]));
    assert_eq!(
        fixture.json(&["history", "--needs-action", "--fields", "id"], 0),
        json!([{"id":"r"}])
    );
    assert_eq!(
        fixture.json(&["wait", "r", "--timeout", "30m"], 1)["status"],
        "failed"
    );
    assert_eq!(
        fixture
            .json(&["show", "r", "--events-only"], 0)
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let shown = fixture.json(&["show", "r"], 0);
    assert_eq!(shown["run"]["id"], "r");
    assert_eq!(shown["events"].as_array().unwrap().len(), 1);
    assert_eq!(
        fixture.json(
            &[
                "show",
                "r",
                "--events-only",
                "--fields",
                "reason,status",
                "--page",
                "--limit",
                "1"
            ],
            0
        ),
        json!({"events": [{"reason": "test outcome", "status": "failed"}], "next_cursor": null})
    );
    for (args, code) in [
        (&["show", "missing", "--events-only"][..], "run_not_found"),
        (
            &["show", "r", "--fields", "reason"][..],
            "invalid_arguments",
        ),
        (
            &["show", "r", "--events-only", "--fields", "summary"][..],
            "invalid_arguments",
        ),
        (
            &["history", "--status", "queued", "--fields", "id,nope"][..],
            "invalid_arguments",
        ),
    ] {
        assert_eq!(fixture.json(args, 1)["error"]["code"], code, "{args:?}");
    }
    assert_eq!(
        fixture.json(
            &["clear", "r", "--if-status", "failed", "--if-segment", "1"],
            0
        )["released"],
        true
    );
    assert_eq!(fixture.json(&["attention"], 0), json!([]));
    assert_eq!(fixture.json(&["history", "--needs-action"], 0), json!([]));
    assert_eq!(
        fixture.json(&["run", "review", "--dry-run"], 0)["would_enqueue"],
        true
    );
    assert_eq!(
        fixture.json(&["history", "--all", "--fields", "id,status,released"], 0),
        json!([{"id":"r", "status":"failed", "released":true}])
    );
    assert_eq!(
        fixture.json(&["task", "disable", "review"], 0)["reload"],
        "reloaded"
    );
}

#[tokio::test]
async fn guarded_manual_runs_reject_changed_work_and_allow_a_fresh_review() {
    let fixture = Fixture::new();
    let _daemon = fixture.start().await;
    let preview = || fixture.json(&["run", "review", "--dry-run"], 0);
    let guard = preview()["guard"].to_string();
    assert!(!guard.contains("Prompt must not appear"));
    let config = std::fs::read_to_string(&fixture.paths.config).unwrap();
    std::fs::write(&fixture.paths.config, config.replace("main", "release")).unwrap();
    let stale = fixture.json(&["run", "review", "--if-guard", &guard], 1);
    assert_eq!(stale["error"]["code"], "state_changed");
    assert!(
        stale["error"]["message"]
            .as_str()
            .unwrap()
            .contains("base_branch")
    );
    assert_eq!(fixture.json(&["history"], 0), json!([]));
    let guard = preview()["guard"].to_string();
    fixture.json(
        &[
            "task",
            "set",
            "review",
            "advisor_enabled",
            "true",
            "advisor_review_mode",
            "agent-end",
            "advisor_review_interval",
            "1",
            "advisor_sync_backlog",
            "strict",
        ],
        0,
    );
    let changed = preview();
    assert_eq!(changed["advisor_enabled"], true);
    assert_eq!(changed["advisor_review_mode"], "agent-end");
    assert_eq!(changed["advisor_review_interval"], 1);
    assert_eq!(changed["advisor_sync_backlog"], "strict");
    let stale = fixture.json(&["run", "review", "--if-guard", &guard], 1);
    assert_eq!(stale["error"]["code"], "state_changed");
    let guard = changed["guard"].to_string();
    fixture.json(&["task", "set", "review", "advisor_review_interval", ""], 0);
    let stale = fixture.json(&["run", "review", "--if-guard", &guard], 1);
    assert!(
        stale["error"]["message"]
            .as_str()
            .unwrap()
            .contains("advisor_review_interval")
    );
    let guard = preview()["guard"].to_string();
    let queued = fixture.json(&["run", "review", "--if-guard", &guard], 0);
    assert_eq!(queued["status"], "queued");
    assert_eq!(queued["manual"], true);
}

#[tokio::test]
async fn manual_loop_uses_the_reviewed_limit_and_has_a_distinct_request_key() {
    let f = Fixture::new();
    let _daemon = f.start().await;
    let preview = || f.json(&["run", "review", "--loop", "--dry-run"], 0);
    f.json(&["config", "set", "defaults", "loop_limit", "3"], 0);
    assert_eq!(
        f.json(&["run", "review", "--loop"], 1)["error"]["code"],
        "invalid_arguments"
    );
    f.json(
        &[
            "task",
            "set",
            "review",
            "enabled",
            "true",
            "loop_limit",
            "1",
        ],
        0,
    );
    assert_eq!(
        f.json(&["run", "review", "--loop", "--dry-run"], 1)["error"]["code"],
        "invalid_arguments"
    );
    f.json(&["task", "set", "review", "loop_limit", ""], 0);
    let first = preview();
    assert_eq!(first["loop_limit"], 3);
    assert_eq!(f.json(&["run", "review", "--dry-run"], 0)["loop_limit"], 1);
    f.json(&["task", "set", "review", "loop_limit", "unlimited"], 0);
    let stale = f.json(
        &[
            "run",
            "review",
            "--loop",
            "--if-guard",
            &first["guard"].to_string(),
        ],
        1,
    );
    assert_eq!(stale["error"]["code"], "state_changed");
    assert!(
        stale["error"]["message"]
            .as_str()
            .unwrap()
            .contains("loop_limit")
    );
    f.json(&["task", "set", "review", "loop_interval", "5m"], 0);
    let delayed = preview();
    assert_eq!(delayed["loop_interval_secs"], 300);
    f.json(&["task", "set", "review", "loop_interval", ""], 0);
    let stale = f.json(
        &[
            "run",
            "review",
            "--loop",
            "--if-guard",
            &delayed["guard"].to_string(),
        ],
        1,
    );
    assert_eq!(stale["error"]["code"], "state_changed");
    assert!(
        stale["error"]["message"]
            .as_str()
            .unwrap()
            .contains("loop_interval")
    );
    let reviewed = preview();
    assert_eq!(reviewed["loop_limit"], "unlimited");
    let guard = reviewed["guard"].to_string();
    let args = [
        "run",
        "review",
        "--loop",
        "--if-guard",
        &guard,
        "--idempotency-key",
        "batch",
    ];
    let run = f.json(&args, 0);
    assert_eq!(
        run["loop_state"],
        json!({"limit":"unlimited", "iteration":1, "parent_run":null})
    );
    assert_eq!(f.json(&args, 0)["id"], run["id"]);
    assert_eq!(
        f.json(&["run", "review", "--idempotency-key", "batch"], 1)["error"]["code"],
        "invalid_arguments"
    );
    let history = f.json(&["history", "review", "--fields", "loop_state"], 0);
    assert_eq!(history[0]["loop_state"], run["loop_state"]);
    f.json(&["task", "set", "review", "loop_limit", "2"], 0);
    assert_eq!(
        f.json(&["show", run["id"].as_str().unwrap()], 0)["run"]["status"],
        "cancelled"
    );
}

#[tokio::test]
async fn a_repeated_run_request_returns_its_first_run_instead_of_starting_another() {
    let fixture = Fixture::new();
    let once = |key: &str, extra: &[&str], exit| {
        let args = [&["run", "review", "--idempotency-key", key], extra].concat();
        fixture.json(&args, exit)
    };
    let daemon = fixture.start().await;
    for key in ["", "two words", &"x".repeat(129)] {
        assert_eq!(once(key, &[], 1)["error"]["code"], "invalid_arguments");
    }
    assert_eq!(
        once("k1", &["--dry-run"], 1)["error"]["code"],
        "invalid_arguments"
    );
    // A rejected request must not use up its key.
    assert_eq!(
        once("k1", &["--if-guard", "{}"], 1)["error"]["code"],
        "state_changed"
    );

    let model = ["--model", "provider/once"];
    let first = once("k1", &model, 0);
    let id = first["id"].as_str().unwrap();
    assert_eq!(first["replayed"], false);
    // The first run still locks its task.
    let repeated = once("k1", &model, 0);
    assert_eq!(repeated["id"], id);
    assert_eq!(repeated["replayed"], true);
    let other = once("k2", &[], 1);
    assert_eq!(other["error"]["code"], "task_locked");
    assert_eq!(other["error"]["blocking_run_id"], id);
    for extra in [&[][..], &["--model", "provider/other"]] {
        assert_eq!(once("k1", extra, 1)["error"]["code"], "invalid_arguments");
    }
    let events = fixture.json(&["show", id, "--events-only"], 0);
    assert_eq!(events[0]["settings"]["model"], "provider/once");

    // Neither the end of the run, a restart nor a broken config forgets it.
    fixture.json(&["interrupt", id], 0);
    drop(daemon);
    let _daemon = fixture.start().await;
    let config = std::fs::read_to_string(&fixture.paths.config).unwrap();
    std::fs::write(&fixture.paths.config, "[invalid").unwrap();
    let finished = once("k1", &model, 0);
    assert_eq!(finished["id"], id);
    assert_eq!(finished["status"], "cancelled");
    std::fs::write(&fixture.paths.config, config).unwrap();
    assert_eq!(fixture.json(&["history"], 0).as_array().unwrap().len(), 1);
    let next = once("k2", &[], 0);
    assert_ne!(next["id"], id);
    assert_eq!(next["replayed"], false);
}

#[tokio::test]
async fn a_reviewed_reschedule_applies_only_while_the_schedule_is_unchanged() {
    let fixture = Fixture::new();
    fixture.json(&["task", "enable", "review"], 0);
    let _daemon = fixture.start().await;
    let reschedule = |args: &[&str], exit| {
        fixture.json(&[&["task", "reschedule", "review"], args].concat(), exit)
    };
    let preview = reschedule(&["--after", "49h", "--dry-run"], 0);
    assert_eq!(preview["dry_run"], true);
    assert!(preview["skipped"].as_array().unwrap().len() >= 2);
    let unchanged = || fixture.json(&["status"], 0)["overrides"] == json!([]);
    assert!(unchanged());

    let at = preview["proposed_at"].as_str().unwrap();
    let guard = preview["guard"].as_str().unwrap();
    for args in [
        &["--after", "49h", "--if-guard", guard][..],
        &["--at", at, "--dry-run", "--if-guard", guard],
    ] {
        assert_eq!(reschedule(args, 1)["error"]["code"], "invalid_arguments");
    }
    let stale = reschedule(&["--at", at, "--if-guard", "stale"], 1);
    assert_eq!(stale["error"]["code"], "state_changed");
    assert!(unchanged());

    let applied = reschedule(&["--at", at, "--if-guard", guard, "--reason", "freeze"], 0);
    assert_eq!(applied["override"]["due_at"], at);
    assert_eq!(applied["override"]["reason"], "freeze");
    let repeated = reschedule(&["--at", at, "--if-guard", guard], 1);
    assert_eq!(repeated["error"]["code"], "state_changed");

    let restore = reschedule(&["--clear", "--dry-run"], 0);
    assert_eq!(restore["current_at"], at);
    let guard = restore["guard"].as_str().unwrap();
    assert_eq!(
        reschedule(&["--clear", "--if-guard", guard], 0)["cleared"],
        true
    );
    assert!(unchanged());
}

#[tokio::test]
async fn a_resume_message_is_checked_before_and_together_with_the_run_guard() {
    let fixture = Fixture::new();
    fixture.save("r", "failed", false);
    let _daemon = fixture.start().await;
    let file = fixture._root.path().join("message.md");
    std::fs::write(&file, "Use plan B").unwrap();
    let file = file.to_str().unwrap();
    for args in [
        &["--message", " \n"][..],
        &["--message", &"x".repeat(64 * 1024 + 1)],
        &["--message", "a", "--message-file", file],
        // Standard input is empty here.
        &["--message-file", "-"],
    ] {
        let error = fixture.json(&[&["resume", "r"], args].concat(), 1);
        assert_eq!(error["error"]["code"], "invalid_arguments");
    }
    for message in [["--message", "Use plan B"], ["--message-file", file]] {
        let args = [&["resume", "r", "--if-segment", "0"], &message[..]].concat();
        assert_eq!(fixture.json(&args, 1)["error"]["code"], "state_changed");
    }
}

#[test]
fn several_task_fields_are_saved_together_or_not_at_all() {
    let fixture = Fixture::new();
    let original = std::fs::read_to_string(&fixture.paths.config).unwrap();
    let set =
        |args: &[&str], exit| fixture.json(&[&["task", "set", "review"], args].concat(), exit);
    for (args, code) in [
        (
            &["timeout", "5m", "rrule", "FREQ=NOPE"][..],
            "config_invalid",
        ),
        (&["timeout", "5m", "nope", "1"], "config_invalid"),
        (&["timeout", "5m", "rrule"], "invalid_arguments"),
        (&["timeout", "5m", "timeout", "6m"], "invalid_arguments"),
    ] {
        assert_eq!(set(args, 1)["error"]["code"], code, "{args:?}");
    }
    // Each bound is invalid without the other one.
    let bounds = [
        "reschedule",
        "true",
        "reschedule_min",
        "8d",
        "reschedule_max",
        "9d",
    ];
    assert_eq!(set(&bounds[..4], 1)["error"]["code"], "config_invalid");
    let preview = set(&[&bounds[..], &["--dry-run"]].concat(), 0);
    assert_eq!(preview["file_changed"], true);
    assert_eq!(
        std::fs::read_to_string(&fixture.paths.config).unwrap(),
        original
    );

    let saved = set(&bounds, 0);
    assert_eq!(
        saved["changes"],
        json!([
            {"field": "reschedule", "value": "true"},
            {"field": "reschedule_min", "value": "8d"},
            {"field": "reschedule_max", "value": "9d"},
        ])
    );
    let text = std::fs::read_to_string(&fixture.paths.config).unwrap();
    assert!(text.contains("reschedule_min = \"8d\"") && text.contains("reschedule_max = \"9d\""));

    // Flags come first when a value starts with a dash.
    let dashed = [
        "task",
        "set",
        "--",
        "review",
        "timeout",
        "5m",
        "prompt",
        "- Check CI",
    ];
    fixture.json(&dashed, 0);
    let shown = fixture.json(&["task", "list", "--fields", "prompt"], 0);
    assert_eq!(shown["review"]["prompt"], "- Check CI");
}

#[tokio::test]
async fn one_off_model_flags_keep_the_omitted_value_and_never_change_the_task() {
    let fixture = Fixture::new();
    let config = std::fs::read_to_string(&fixture.paths.config)
        .unwrap()
        .replace(
            "enabled = false",
            "enabled = false\nmodel = 'provider/saved'\nthinking = 'medium'",
        );
    std::fs::write(&fixture.paths.config, &config).unwrap();
    let unreachable = fixture.json(&["run", "review", "--model", "provider/once"], 1);
    assert_eq!(unreachable["error"]["code"], "daemon_unavailable");
    let _daemon = fixture.start().await;

    let cases = [
        (
            &["--model", "provider/once"][..],
            json!({"model": "provider/once", "thinking": "medium"}),
        ),
        (
            &["--thinking", "max"],
            json!({"model": "provider/saved", "thinking": "max"}),
        ),
        (
            &["--model", "provider/once", "--thinking", "low"],
            json!({"model": "provider/once", "thinking": "low"}),
        ),
        (
            &["--thinking", ""],
            json!({"model": "provider/saved", "thinking": null}),
        ),
        (&["--model="], json!({"model": null, "thinking": "medium"})),
        // The task's own values make an ordinary manual run.
        (
            &["--model", "provider/saved", "--thinking", "medium"],
            Value::Null,
        ),
    ];
    let plain = fixture.json(&["run", "review", "--dry-run"], 0);
    for (flags, model, thinking) in [
        (&[][..], "provider/saved", "medium"),
        (&["--thinking", ""], "provider/saved", "omp default"),
        (&["--model", "", "--thinking", "max"], "omp default", "max"),
    ] {
        let args = [&["run", "review", "--dry-run"], flags].concat();
        let output = fixture.cli().args(&args).output().unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        for (field, value) in [("model", model), ("thinking", thinking)] {
            let shown: Vec<_> = text
                .lines()
                .filter_map(|line| line.strip_prefix(field)?.strip_prefix(": "))
                .collect();
            assert_eq!(shown, [value], "{args:?}: {text}");
        }
    }
    for (index, (flags, settings)) in cases.iter().enumerate() {
        let run = |extra: &[&str], exit| {
            fixture.json(&[&["run", "review"], *flags, extra].concat(), exit)
        };
        let preview = run(&["--dry-run"], 0);
        for field in ["model", "thinking"] {
            let expected = if settings.is_null() {
                &plain[field]
            } else {
                &settings[field]
            };
            assert_eq!(&preview[field], expected, "{flags:?}");
        }
        assert_eq!(preview["guard"], plain["guard"], "{flags:?}");
        let listed = fixture.json(&["history", "--all"], 0);
        assert_eq!(listed.as_array().unwrap().len(), index, "{flags:?}");

        let queued = run(&["--if-guard", &preview["guard"].to_string()], 0);
        assert_eq!(queued["manual"], true);
        let id = queued["id"].as_str().unwrap();
        let events = fixture.json(&["show", id, "--events-only"], 0);
        assert_eq!(events[0]["kind"], "manual_queued");
        assert_eq!(&events[0]["settings"], settings, "{flags:?}");
        let locked = run(&[], 1);
        assert_eq!(locked["error"]["code"], "task_locked");
        assert_eq!(locked["error"]["blocking_run_id"], id);
        fixture.json(&["interrupt", id], 0);
    }

    let count = || {
        fixture
            .json(&["history", "--all"], 0)
            .as_array()
            .unwrap()
            .len()
    };
    let before = count();
    for flags in [["--thinking", "higher"], ["--model", "two words"]] {
        for extra in [&[][..], &["--dry-run"]] {
            let error = fixture.json(&[&["run", "review"], &flags[..], extra].concat(), 1);
            assert_eq!(error["error"]["code"], "invalid_arguments", "{flags:?}");
        }
    }
    assert_eq!(
        std::fs::read_to_string(&fixture.paths.config).unwrap(),
        config
    );
    std::fs::write(
        &fixture.paths.config,
        config.replace("provider/saved", "provider/new"),
    )
    .unwrap();
    let guard = plain["guard"].to_string();
    let stale = fixture.json(
        &["run", "review", "--thinking", "max", "--if-guard", &guard],
        1,
    );
    assert_eq!(stale["error"]["code"], "state_changed");
    assert!(
        stale["error"]["message"]
            .as_str()
            .unwrap()
            .contains("model")
    );
    assert_eq!(count(), before);
}

#[test]
fn partial_review_guards_are_never_treated_as_unconditional_requests() {
    let fixture = Fixture::new();
    for args in [
        &["run", "review", "--dry-run", "--if-guard", "{}"][..],
        &["run", "review", "--if-guard", "not json"],
        &["task", "memory", "clear", "review", "--if-source", "old"],
        &["task", "memory", "clear", "review", "--if-revision", "7"],
    ] {
        assert_eq!(
            fixture.json(args, 1)["error"]["code"],
            "invalid_arguments",
            "{args:?}"
        );
    }
    for value in ["", " \t"] {
        assert_eq!(
            fixture.json(
                &[
                    "task",
                    "follow-up",
                    "cancel",
                    "review",
                    "ci",
                    "--if-reservation",
                    value
                ],
                1,
            )["error"]["code"],
            "invalid_arguments"
        );
    }
    assert_eq!(
        fixture.json(
            &[
                "task",
                "follow-up",
                "cancel",
                "review",
                "ci",
                "--if-reservation"
            ],
            2,
        )["error"]["code"],
        "invalid_arguments"
    );
}

#[tokio::test]
async fn guarded_follow_up_cancel_rejects_reused_keys_and_expired_reservations() {
    let fixture = Fixture::new();
    let config = std::fs::read_to_string(&fixture.paths.config)
        .unwrap()
        .replace("enabled = false", "enabled = true\nfollow_up = true")
        .replace("2026-01-01T00:00:00", "2099-01-01T00:00:00");
    std::fs::write(&fixture.paths.config, config).unwrap();
    fixture.save("source", "success", true);

    // Seed one saved check using the v1 continuity key, without launching Tern or omp.
    let config = reveil::config::load(&fixture.paths.config).unwrap();
    let task = &config.tasks["review"];
    let definition = serde_json::to_vec(&(
        "reveil-task-v1",
        &task.prompt,
        task.repo.as_os_str().as_encoded_bytes(),
        &task.base_remote,
        &task.base_branch,
        &task.model,
        &task.thinking,
        &task.advisor_model,
        &task.preflight,
        &task.worktree_preflight,
        &task.sources,
        task.timeout_secs,
        task.reschedule,
    ))
    .unwrap();
    let mut fingerprint = String::new();
    for byte in Sha256::new()
        .chain_update(definition)
        .chain_update(b"follow_up")
        .finalize()
    {
        write!(fingerprint, "{byte:02x}").unwrap();
    }

    let db = rusqlite::Connection::open(&fixture.paths.database).unwrap();
    db.busy_timeout(Duration::from_secs(2)).unwrap();
    let now = chrono::Utc::now();
    let reserve = || {
        db.execute(
            "INSERT INTO follow_ups
             (task_id, key, fingerprint, source_run, due_at, expires_at, attempt, reason)
             VALUES ('review', 'ci', ?1, 'source', ?2, ?3, 1, 'Wait for CI')",
            rusqlite::params![
                fingerprint,
                (now + chrono::TimeDelta::hours(1)).timestamp_micros(),
                (now + chrono::TimeDelta::days(2)).timestamp_micros(),
            ],
        )
        .unwrap();
    };

    // The read-only CLI can still show a v8 check saved before reservations.
    db.execute_batch(
        "DROP TRIGGER follow_up_reservation;
         ALTER TABLE follow_ups DROP COLUMN reservation;
         ALTER TABLE follow_ups DROP COLUMN expiry_warned;",
    )
    .unwrap();
    reserve();
    let list = ["task", "follow-up", "list", "review"];
    let human_list = || {
        let output = fixture.cli().args(list).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let legacy_list = fixture.json(&list, 0);
    assert_eq!(legacy_list[0]["key"], "ci");
    assert!(legacy_list[0].get("reservation").is_none());
    assert!(human_list().contains("Wait for CI"));

    let _daemon = fixture.start().await;
    let listed = fixture.json(&list, 0);
    let old_id = listed[0]["reservation"].as_str().unwrap();
    assert!(human_list().contains(&format!("Reservation ID: {old_id}")));

    let cancel = ["task", "follow-up", "cancel", "review", "ci"];
    let guarded = |key: &str, id: &str, exit| {
        fixture.json(
            &[
                "task",
                "follow-up",
                "cancel",
                "review",
                key,
                "--if-reservation",
                id,
            ],
            exit,
        )
    };
    assert_eq!(fixture.json(&cancel, 0)["cancelled"], true);

    reserve();
    let current = fixture.json(&list, 0);
    let id = current[0]["reservation"].as_str().unwrap();
    assert_ne!(old_id, id);
    assert_eq!(guarded("ci", old_id, 1)["error"]["code"], "state_changed");
    assert_eq!(guarded("other", id, 1)["error"]["code"], "state_changed");
    assert_eq!(fixture.json(&list, 0), current);

    for (line, value) in [
        ("reveil task follow-up cancel review c", "ci"),
        (
            "reveil task follow-up cancel review ci --if-reservation ",
            id,
        ),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_reveil"))
            .env("REVEIL_CONFIG", &fixture.paths.config)
            .env("REVEIL_STATE_DIR", &fixture.paths.state_dir)
            .args(["__complete_word__", "--shell", "bash", "--line", line])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), value);
    }

    assert_eq!(guarded("ci", id, 0)["cancelled"], true);
    assert_eq!(fixture.json(&list, 0), json!([]));
    assert_eq!(fixture.json(&cancel, 0)["cancelled"], false);

    reserve();
    let expiring = fixture.json(&list, 0);
    let expiring_id = expiring[0]["reservation"].as_str().unwrap();
    db.execute("UPDATE follow_ups SET expires_at=0 WHERE key='ci'", [])
        .unwrap();
    assert_eq!(
        guarded("ci", expiring_id, 1)["error"]["code"],
        "state_changed"
    );
    assert_eq!(fixture.json(&list, 0), json!([]));
}

#[tokio::test]
async fn history_cursor_keeps_ties_and_ignores_later_inserts() {
    let fixture = Fixture::new();
    fixture.save("a", "success", true);
    fixture.save("b", "failed", true);
    fixture.save("c", "timed_out", true);
    let _daemon = fixture.start().await;
    let args = [
        "history",
        "--page",
        "--limit",
        "1",
        "--fields",
        "id",
        "--status",
        "failed,timed_out",
    ];
    let first = fixture.json(&args, 0);
    assert_eq!(first["runs"], json!([{"id": "c"}]));
    fixture.save("d", "failed", true);
    let mut next = args.to_vec();
    next.extend(["--cursor", first["next_cursor"].as_str().unwrap()]);
    let second = fixture.json(&next, 0);
    assert_eq!(second["runs"], json!([{"id":"b"}]));
    assert_eq!(second["next_cursor"], Value::Null);
    assert_eq!(
        fixture.json(
            &[
                "history",
                "--limit",
                "100000",
                "--agent-started",
                "--since",
                "2026-01-01T00:00:00Z",
                "--until",
                "2026-01-01T00:00:01Z",
                "--fields",
                "id"
            ],
            0
        ),
        json!([{"id":"d"}, {"id":"c"}, {"id":"b"}, {"id":"a"}])
    );
}

#[tokio::test]
async fn a_save_is_not_a_reload_when_the_daemon_rejects_its_config() {
    let mut fixture = Fixture::new();
    let _daemon = fixture.start().await;
    let candidate = fixture._root.path().join("candidate.toml");
    std::fs::copy(&fixture.paths.config, &candidate).unwrap();
    std::fs::write(&fixture.paths.config, "[invalid").unwrap();
    fixture.paths.config = candidate;
    let result = fixture.json(&["task", "set", "review", "timeout", "5m"], 0);
    assert_eq!(result["saved"], true);
    assert_eq!(result["reload"], "failed");
    assert_eq!(result["reload_error"]["code"], "config_invalid");
    let task = fixture.json(&["task", "show", "review"], 0);
    assert_eq!(task["task"]["timeout_secs"], 300);
}

#[test]
fn offline_wait_distinguishes_result_attention_failure_and_timeout() {
    let fixture = Fixture::new();
    for (id, status, exit) in [
        ("a", "success", 0),
        ("b", "attention", 4),
        ("c", "failed", 1),
    ] {
        fixture.save(id, status, id != "b");
        assert_eq!(
            fixture.json(&["wait", id, "--timeout", "30m"], exit)["status"],
            status
        );
    }
    fixture.save("d", "working", false);
    assert_eq!(
        fixture.json(&["wait", "d", "--timeout", "10ms"], 124)["error"]["code"],
        "wait_timeout"
    );
    let first = fixture.json(
        &[
            "history",
            "--time-field",
            "first_result_at",
            "--fields",
            "id,first_result_at",
        ],
        0,
    );
    assert_eq!(first.as_array().unwrap().len(), 3);
    assert!(
        first
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["id"] != "d" && row["first_result_at"].is_string())
    );
    assert_eq!(
        fixture.json(
            &[
                "history",
                "--time-field",
                "finished_at",
                "--reason",
                "preflight_unchanged"
            ],
            0
        ),
        json!([])
    );
    let rows = fixture.json(&["attention"], 0);
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["category"], "needs_reply");
    assert_eq!(rows[0]["available_actions"], json!([]));
    let tasks = fixture.json(&["task", "list", "--summary"], 0);
    assert!(tasks["review"].get("prompt").is_none());
    assert_eq!(tasks["review"]["last_status"], "working");
    assert_eq!(
        fixture.json(&["task", "list", "--fields", "id,next_run"], 0),
        json!({"review": {"id":"review", "next_run":null}})
    );
}

#[test]
fn offline_attention_carries_live_approval_details_but_not_on_reported_results() {
    let fixture = Fixture::new();
    fixture.save("reported", "attention", false);
    let approval = json!({
        "tool": "bash", "target": "git push",
        "requested_at": "2026-01-01T00:00:12Z", "pending": 2
    });
    let mut run = Fixture::run("approval-wait", "attention", false);
    run.task_id = "inspect".into();
    run.finished_at = None;
    run.approval = Some(serde_json::from_value(approval.clone()).unwrap());
    run.summary = Some("Tool approval required: bash · git push".into());
    Store::open(&fixture.paths.database)
        .unwrap()
        .save(&run, "tool approval requested")
        .unwrap();

    let value = fixture.json(&["attention"], 0);
    let rows = value.as_array().unwrap();
    let waiting = rows
        .iter()
        .find(|row| row["run_id"] == "approval-wait")
        .unwrap();
    let reported = rows.iter().find(|row| row["run_id"] == "reported").unwrap();
    assert_eq!(waiting["category"], "needs_reply");
    assert_eq!(reported["category"], "needs_reply");
    assert_eq!(waiting["approval"], approval);
    assert!(reported.get("approval").is_none());

    let output = fixture.cli().arg("attention").output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.lines().any(|line| {
        line.contains("approval-wait")
            && line.contains("Tool approval required: bash · git push")
            && line.contains(r#""pending":2"#)
    }));
}

#[test]
fn config_previews_distinguish_unreadable_context_from_empty_v8_state() {
    let fixture = Fixture::new();
    let set = [
        "task",
        "set",
        "review",
        "prompt",
        "Other prompt",
        "--dry-run",
    ];
    assert_eq!(fixture.json(&set, 0)["lost_context"], json!([]));

    drop(Store::open(&fixture.paths.database).unwrap());
    let conn = rusqlite::Connection::open(&fixture.paths.database).unwrap();
    conn.execute_batch("DROP TABLE follow_ups; DROP TABLE task_memory;")
        .unwrap();
    assert_eq!(fixture.json(&set, 0)["lost_context"], json!([]));

    // An edit can only lose follow-ups, so only a task that may have some
    // depends on reading them.
    for (field, value) in [("follow_up", "true"), ("enabled", "true")] {
        fixture.json(&["task", "set", "review", field, value], 0);
    }
    conn.execute_batch(
        "CREATE TABLE task_memory(task_id TEXT PRIMARY KEY);
         CREATE TABLE follow_ups(task_id TEXT NOT NULL);",
    )
    .unwrap();
    drop(conn);
    let candidate = fixture._root.path().join("candidate.toml");
    std::fs::write(&candidate, "[tasks]\n").unwrap();
    let diff = ["config", "diff", "--against", candidate.to_str().unwrap()];
    for args in [&set[..], &diff[..]] {
        let report = fixture.json(args, 0);
        assert_eq!(report.get("lost_context"), Some(&Value::Null));
        let human = fixture.cli().args(args).output().unwrap();
        assert!(human.status.success(), "{human:?}");
        let text = String::from_utf8(human.stdout).unwrap();
        assert!(text.contains("lost_context: unavailable"), "{text}");
    }
}

#[test]
fn machine_clients_can_tell_a_persisted_change_from_an_impossible_operation() {
    let fixture = Fixture::new();
    for args in [
        ["task", "memory", "show", "missing"],
        ["task", "follow-up", "list", "missing"],
    ] {
        assert_eq!(fixture.json(&args, 1)["error"]["code"], "task_not_found");
    }
    let result = fixture.json(&["task", "set", "review", "timeout", "2h"], 0);
    assert_eq!(result["saved"], true);
    assert_eq!(result["reload"], "not_running");
    assert_eq!(
        fixture.json(&["run", "review"], 1)["error"]["code"],
        "daemon_unavailable"
    );
    assert_eq!(
        fixture.json(&["task", "show", "missing"], 1)["error"]["code"],
        "task_not_found"
    );
    assert_eq!(
        fixture.json(&["wait", "r", "--bad-flag"], 2)["error"]["code"],
        "invalid_arguments"
    );
    std::fs::write(&fixture.paths.config, "[invalid").unwrap();
    assert_eq!(
        fixture.json(&["config", "check"], 1)["error"]["code"],
        "config_invalid"
    );
}
