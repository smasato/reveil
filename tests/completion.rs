use std::path::Path;
use std::process::{Command, Output};

fn reveil() -> Command {
    Command::new(env!("CARGO_BIN_EXE_reveil"))
}

fn write_sample_config(dir: &Path) {
    std::fs::write(
        dir.join("config.toml"),
        r#"[settings]
max_concurrent = 2

[defaults]
repo = "/tmp"
base_branch = "main"

[tasks.nightly]
description = "Run nightly maintenance"
prompt = "p"
rrule = "FREQ=DAILY"
dtstart = "2026-01-01T00:00:00"

[tasks.bare]
prompt = "p"
rrule = "FREQ=DAILY"
dtstart = "2026-01-01T00:00:00"
"#,
    )
    .unwrap();
    let tasks_dir = dir.join("tasks");
    std::fs::create_dir_all(&tasks_dir).unwrap();
    std::fs::write(
        tasks_dir.join("deps.toml"),
        r#"[tasks.deps-update]
description = "Update dependencies"
enabled = false
prompt = "p"
rrule = "FREQ=WEEKLY"
dtstart = "2026-01-01T00:00:00"
"#,
    )
    .unwrap();
}

fn complete_zsh(config: &Path, line: &str) -> Output {
    reveil()
        .env("REVEIL_CONFIG", config)
        .args(["__complete_word__", "--shell", "zsh", "--line", line])
        .output()
        .unwrap()
}

#[test]
fn run_completion_filters_by_command_and_lock_owner() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = reveil::store::Store::open(&dir.path().join("state.sqlite3")).unwrap();
    let date = "2026-01-01T00:00:00Z";
    for (id, status) in [
        ("abc", "failed"),
        ("xyz", "interrupted"),
        ("active", "working"),
        ("pending", "queued"),
        ("stopping", "timed_out"),
        ("released", "failed"),
        ("live", "attention"),
        ("done", "success"),
        ("starting", "starting"),
    ] {
        let run = serde_json::from_value(serde_json::json!({
            "id": id, "task_id": "nightly", "status": status,
            "scheduled_at": date, "created_at": date, "updated_at": date,
            "finished_at": (!matches!(id, "live" | "active" | "starting" | "pending")).then_some(date),
            "native_session": (id == "xyz").then(|| serde_json::json!({
                "source": "tern", "agent": "omp", "kind": "id", "value": "session"
            })),
            "worktree": dir.path(),
            "repo": "/tmp", "timeout_secs": 60, "branch": "", "result_path": "/tmp/result",
            "artifacts": [], "released": id == "released", "prompt_submitted": false,
            "saw_activity": false, "tab_closed": false, "segment": 1,
            "awaiting_stop": id == "stopping", "interrupt_sent": false, "manual": true
        }))
        .unwrap();
        store.save(&run, "fixture").unwrap();
    }

    store
        .put_lock("deploy", "active", chrono::Utc::now())
        .unwrap();
    store
        .put_lock("build", "starting", chrono::Utc::now())
        .unwrap();
    let complete = |state: &Path, line: &str| {
        let output = reveil()
            .env("REVEIL_STATE_DIR", state)
            .args(["__complete_word__", "--shell", "zsh", "--line", line])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        String::from_utf8(output.stdout).unwrap()
    };
    assert_eq!(
        complete(dir.path(), "reveil clear "),
        "abc\tnightly (Failed)\tabc\nxyz\tnightly (Interrupted)\txyz\n"
    );
    for (line, expected) in [
        ("reveil show do", vec!["done"]),
        ("reveil resume ", vec!["xyz"]),
        (
            "reveil interrupt ",
            vec!["active", "live", "pending", "starting"],
        ),
        (
            "reveil lock acquire deploy --run ",
            vec!["active", "starting"],
        ),
        ("reveil lock release deploy --run ", vec!["active"]),
        ("reveil lock release --run ", vec!["active", "starting"]),
    ] {
        let output = complete(dir.path(), line);
        let mut ids: Vec<_> = output
            .lines()
            .filter_map(|s| s.split_once('\t').map(|p| p.0))
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, expected, "{line}: {output}");
    }
    let missing = dir.path().join("missing");
    let line = format!("reveil clear --state-dir={} ab", dir.path().display());
    assert_eq!(complete(&missing, &line), "abc\tnightly (Failed)\tabc\n");
    assert!(!complete(&missing, "reveil clear ").contains('\t'));
    assert!(!missing.exists());
}

#[test]
fn completion_subcommand_prints_zsh_script() {
    let output = reveil().args(["completion", "zsh"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{:?}: {stderr}", output.status);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.starts_with("#compdef reveil\n"), "{stdout}");
    assert!(stdout.contains("__complete_word__"), "{stdout}");
}

#[test]
fn run_completes_tasks_with_descriptions_including_task_files() {
    let dir = tempfile::tempdir().unwrap();
    write_sample_config(dir.path());
    let config = dir.path().join("config.toml");

    let output = complete_zsh(&config, "reveil run ");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{:?}: {stderr}", output.status);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines,
        vec![
            "bare\t\tbare",
            "deps-update\tUpdate dependencies\tdeps-update",
            "nightly\tRun nightly maintenance\tnightly",
        ]
    );
}

#[test]
fn run_completion_filters_by_prefix() {
    let dir = tempfile::tempdir().unwrap();
    write_sample_config(dir.path());
    let config = dir.path().join("config.toml");

    let output = complete_zsh(&config, "reveil run dep");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout, "deps-update\tUpdate dependencies\tdeps-update\n");
}

#[test]
fn run_completion_respects_config_flag_over_env() {
    let env_dir = tempfile::tempdir().unwrap();
    write_sample_config(env_dir.path());
    let flag_dir = tempfile::tempdir().unwrap();
    std::fs::write(
        flag_dir.path().join("custom.toml"),
        r#"[settings]
[defaults]
repo = "/tmp"
base_branch = "main"

[tasks.custom-task]
description = "From --config"
prompt = "p"
rrule = "FREQ=DAILY"
dtstart = "2026-01-01T00:00:00"
"#,
    )
    .unwrap();
    let flag_config = flag_dir.path().join("custom.toml");

    for line in [
        format!("reveil --config {} run ", flag_config.display()),
        format!("reveil --config={} run ", flag_config.display()),
        format!("reveil run --config {} ", flag_config.display()),
    ] {
        let output = complete_zsh(&env_dir.path().join("config.toml"), &line);
        assert!(output.status.success(), "{line}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(
            stdout, "custom-task\tFrom --config\tcustom-task\n",
            "{line}"
        );
    }
}

#[test]
fn run_completion_returns_empty_when_config_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.toml");

    let output = complete_zsh(&missing, "reveil run ");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{:?}: {stderr}", output.status);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.lines().all(|line| !line.contains('\t')),
        "expected no task candidates: {stdout:?}"
    );
    assert!(stderr.is_empty());
}

#[test]
fn task_subcommands_also_complete_tasks_with_descriptions() {
    let dir = tempfile::tempdir().unwrap();
    write_sample_config(dir.path());
    let config = dir.path().join("config.toml");

    let output = complete_zsh(&config, "reveil task enable ni");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout, "nightly\tRun nightly maintenance\tnightly\n");
}
