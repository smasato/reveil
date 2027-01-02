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
enabled = true
prompt = "p"
rrule = "FREQ=DAILY"
dtstart = "2026-01-01T00:00:00"

[tasks.bare]
enabled = true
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

fn complete(dir: &Path, shell: &str, line: &str) -> String {
    let output = reveil()
        .env("REVEIL_CONFIG", dir.join("config.toml"))
        .env("REVEIL_STATE_DIR", dir)
        .args(["__complete_word__", "--shell", shell, "--line", line])
        .output()
        .unwrap();
    assert!(
        output.status.success() && output.stderr.is_empty(),
        "{shell}: {line}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn assert_choices(dir: &Path, line: &str, expected: &[&str]) {
    for shell in ["zsh", "bash", "fish"] {
        let output = complete(dir, shell, line);
        let values: Vec<_> = output
            .lines()
            .map(|row| match shell {
                "zsh" => row.split('\t').nth(2).expect("missing insertion value"),
                "fish" => row.split('\t').next().unwrap(),
                _ => row,
            })
            .collect();
        assert_eq!(values, expected, "{shell}: {line}: {output:?}");
    }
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
            "id": id, "task_id": if id == "done" { "archived" } else { "nightly" }, "status": status,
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
    store
        .put_lock("docs", "active", chrono::Utc::now())
        .unwrap();
    assert_eq!(
        complete(dir.path(), "zsh", "reveil clear "),
        "abc\tnightly (Failed)\tabc\nxyz\tnightly (Interrupted)\txyz\n"
    );
    for (line, expected) in [
        ("reveil show do", vec!["done"]),
        ("reveil cleanup inspect ab", vec!["abc"]),
        ("reveil cleanup inspect active", vec![]),
        ("reveil resume ", vec!["xyz"]),
        ("reveil clear --if-status failed ", vec!["abc"]),
        ("reveil interrupt --if-status queued ", vec!["pending"]),
        ("reveil resume --if-segment 0 ", vec![]),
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
        assert_choices(dir.path(), line, &expected);
    }
    let run_dir = dir.path().join("runs/xyz");
    std::fs::create_dir_all(&run_dir).unwrap();
    std::fs::write(
        run_dir.join("origin.json"),
        r#"{"destination":"mini","shared_locks":[]}"#,
    )
    .unwrap();
    assert_choices(dir.path(), "reveil resume ", &[]);
    let db = rusqlite::Connection::open(dir.path().join("state.sqlite3")).unwrap();
    db.execute_batch(
        "INSERT INTO leases (run_id, assignment, grace_secs, contact, paused, settled)
        VALUES ('xyz', '{}', 60, 0, 1, 0);
        UPDATE runs SET worker_id='studio' WHERE id='stopping';",
    )
    .unwrap();
    assert_choices(dir.path(), "reveil clear --confirm-stopped ", &["stopping"]);
    assert_choices(dir.path(), "reveil resume ", &[]);
    db.execute_batch("UPDATE leases SET paused=0").unwrap();
    assert_choices(dir.path(), "reveil resume ", &["xyz"]);
    db.execute_batch("UPDATE leases SET settled=1").unwrap();
    assert_choices(dir.path(), "reveil resume ", &[]);
    let missing = dir.path().join("missing");
    let line = format!("reveil clear --state-dir={} ab", dir.path().display());
    assert_eq!(
        complete(&missing, "zsh", &line),
        "abc\tnightly (Failed)\tabc\n"
    );
    assert_choices(&missing, "reveil clear ", &[]);
    assert!(!missing.exists());

    let path = dir.path();
    assert_choices(path, "reveil lock acquire ", &["build", "deploy", "docs"]);
    assert_choices(path, "reveil lock release d", &["deploy", "docs"]);
    assert_choices(
        path,
        "reveil lock release --run active ",
        &["deploy", "docs"],
    );
    assert_choices(path, "reveil lock release --run=starting ", &["build"]);
    assert_choices(path, "reveil lock release other --run ", &[]);
    assert_choices(
        path,
        "reveil lock release deploy --run=a",
        &["--run=active"],
    );
    assert_choices(path, "reveil lock release --run other ", &[]);
    let line = format!(
        "reveil lock release --state-dir {} build --run ",
        path.display()
    );
    assert_choices(&missing, &line, &["starting"]);
    assert_choices(path, "reveil history ", &["archived", "nightly"]);
    write_sample_config(path);
    assert_choices(
        path,
        "reveil history ",
        &["archived", "bare", "deps-update", "nightly"],
    );
    assert_choices(path, "reveil history ar", &["archived"]);
    assert_eq!(
        complete(path, "fish", "reveil history ni"),
        "nightly\tRun nightly maintenance\n"
    );
    assert_choices(path, "reveil run ar", &[]);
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
            "bare\tEnabled\tbare",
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
fn task_choices_follow_the_action_without_excluding_disabled_manual_runs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    write_sample_config(path);
    for command in [
        "run",
        "task show",
        "task set",
        "task remove",
        "history",
        "task memory show",
        "task memory clear",
        "task follow-up list",
        "task follow-up cancel",
    ] {
        assert_choices(
            path,
            &format!("reveil {command} "),
            &["bare", "deps-update", "nightly"],
        );
    }
    assert_choices(
        path,
        "reveil run nightly --thinking m",
        &["max", "medium", "minimal"],
    );
    assert_choices(path, "reveil run --thinking high ni", &["nightly"]);
    assert_choices(path, "reveil run nightly --model ", &[]);
    assert_choices(path, "reveil task enable ", &["deps-update"]);
    assert_choices(path, "reveil task enable ni", &[]);
    assert_choices(path, "reveil task disable ", &["bare", "nightly"]);
    assert_choices(path, "reveil task reschedule ", &["bare", "nightly"]);
    assert_choices(path, "reveil task reschedule --clear ", &[]);
    assert_choices(path, "reveil task follow-up cancel nightly ", &[]);
    assert_choices(
        path,
        "reveil task follow-up cancel nightly ci --if-res",
        &["--if-reservation"],
    );
    assert_choices(
        path,
        "reveil task follow-up cancel nightly ci --if-reservation ",
        &[],
    );
    assert_choices(
        path,
        "reveil task follow-up cancel nightly --if-reservation ID ",
        &[],
    );
    assert_eq!(
        complete(path, "zsh", "reveil task disable ni"),
        "nightly\tRun nightly maintenance\tnightly\n"
    );
    assert!(!path.join("state.sqlite3").exists());
}

#[test]
fn check_offers_detectors_even_when_disabled_but_reschedule_requires_a_schedule() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    write_sample_config(path);
    std::fs::write(
        path.join("tasks/inbox.toml"),
        r#"[tasks.inbox]
enabled = true
prompt = "Check the inbox"
probe = ["exit 0"]
poll_interval = "2m"

[tasks.triage]
enabled = false
prompt = "Triage"
preflight = ["exit 10"]
rrule = "FREQ=DAILY"
dtstart = "2026-01-01T00:00:00"
"#,
    )
    .unwrap();
    assert_choices(path, "reveil task check ", &["inbox", "triage"]);
    assert_choices(path, "reveil task reschedule ", &["bare", "nightly"]);
    assert_choices(path, "reveil task add new --poll", &["--poll-interval"]);
}

#[test]
fn clear_only_offers_current_overrides_from_the_selected_store_and_config() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    write_sample_config(path);
    let config = path.join("config.toml");
    let tasks = reveil::config::load(&config).unwrap().tasks;
    let mut store = reveil::store::Store::open(&path.join("state.sqlite3")).unwrap();
    let now = chrono::Utc::now();
    for id in ["nightly", "bare", "deps-update", "removed"] {
        store
            .put_override(&reveil::model::Override {
                task_id: id.into(),
                created_at: now,
                due_at: now + chrono::TimeDelta::hours(1),
                source_run: None,
                usage_deferred: false,
                reason: None,
                schedule: if id == "bare" {
                    "old schedule".into()
                } else {
                    tasks
                        .get(id)
                        .map(|task| task.schedule_fingerprint())
                        .unwrap_or_default()
                },
            })
            .unwrap();
    }
    let line = format!(
        "reveil task reschedule --config={} --clear --state-dir {} ",
        config.display(),
        path.display()
    );
    assert_choices(&path.join("missing"), &line, &["nightly"]);
    assert_choices(path, "reveil task reschedule --clear b", &[]);
    let mut elapsed = store
        .overrides()
        .unwrap()
        .into_iter()
        .find(|v| v.task_id == "nightly")
        .unwrap();
    elapsed.due_at = now - chrono::TimeDelta::minutes(1);
    store.put_override(&elapsed).unwrap();
    assert_choices(path, "reveil task reschedule --clear ", &[]);
    assert_eq!(store.overrides().unwrap().len(), 4);
}

#[test]
fn set_suggests_editable_fields_and_only_values_of_the_selected_field() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    assert_choices(
        path,
        "reveil config set settings ",
        &[
            "max_concurrent",
            "max_preflight_concurrent",
            "tern_session",
            "worker_id",
            "worker_name",
        ],
    );
    assert_choices(
        path,
        "reveil config set defaults ",
        &[
            "advisor_enabled",
            "advisor_review_interval",
            "advisor_review_mode",
            "advisor_sync_backlog",
            "base_branch",
            "base_remote",
            "follow_up",
            "loop_limit",
            "max_start_delay",
            "max_unchecked",
            "model",
            "repo",
            "reschedule",
            "reschedule_max",
            "reschedule_min",
            "thinking",
            "timeout",
            "timezone",
        ],
    );
    assert_choices(
        path,
        "reveil task set nightly ",
        &[
            "advisor_enabled",
            "advisor_review_interval",
            "advisor_review_mode",
            "advisor_sync_backlog",
            "base_branch",
            "base_remote",
            "description",
            "dtstart",
            "enabled",
            "follow_up",
            "loop_interval",
            "loop_limit",
            "max_poll_failures",
            "max_poll_unchecked",
            "max_start_delay",
            "max_unchecked",
            "model",
            "poll_interval",
            "prompt",
            "repo",
            "reschedule",
            "reschedule_max",
            "reschedule_min",
            "rrule",
            "thinking",
            "timeout",
            "timezone",
        ],
    );
    assert_choices(
        path,
        "reveil config set --json defaults base_",
        &["base_branch", "base_remote"],
    );
    assert_choices(path, "reveil task set x enabled ", &["false", "true"]);
    assert_choices(
        path,
        "reveil task set x advisor_enabled ",
        &["false", "true"],
    );
    assert_choices(
        path,
        "reveil task set x advisor_enabled true advisor_review_mode ",
        &["agent-end", "turn"],
    );
    assert_choices(
        path,
        "reveil config set defaults advisor_sync_backlog ",
        &["1", "3", "5", "off", "strict"],
    );
    assert_choices(path, "reveil task set x follow_up ", &["false", "true"]);
    assert_choices(path, "reveil task set x loop_limit ", &["1", "unlimited"]);
    assert_choices(path, "reveil config set defaults follow_up t", &["true"]);
    assert_choices(path, "reveil config set defaults reschedule t", &["true"]);
    assert_choices(
        path,
        "reveil config set defaults max_",
        &["max_start_delay", "max_unchecked"],
    );
    assert_choices(path, "reveil task set x max_start_delay ", &[]);
    assert_choices(path, "reveil config set settings enabled ", &[]);
    assert_choices(path, "reveil task set x prompt ", &[]);
    assert_choices(
        path,
        "reveil task set x timeout 2h r",
        &[
            "repo",
            "reschedule",
            "reschedule_max",
            "reschedule_min",
            "rrule",
        ],
    );
    assert_choices(
        path,
        "reveil task set x timeout 2h enabled ",
        &["false", "true"],
    );
    assert_choices(
        path,
        "reveil task set x enabled true timeout 2h model x thinking m",
        &["max", "medium", "minimal"],
    );
    for command in [
        "task add x --thinking",
        "task set x thinking",
        "config set defaults thinking",
    ] {
        assert_choices(
            path,
            &format!("reveil {command} "),
            &[
                "auto",
                "high",
                "low",
                "max",
                "medium",
                "minimal",
                "off",
                "persistent",
                "xhigh",
            ],
        );
    }
    assert_choices(
        path,
        "reveil task set x --config cfg thinking m",
        &["max", "medium", "minimal"],
    );
    for shell in ["zsh", "bash", "fish"] {
        for line in [
            "reveil task set x repo /tmp/",
            "reveil config set defaults repo ~/",
            "reveil task add x --repo /tmp/",
            "reveil --state-dir ",
        ] {
            assert_eq!(complete(path, shell, line), "\x01dirs\n", "{shell}: {line}");
        }
        for line in ["reveil --config ", "reveil task set x repo --config=/tmp/"] {
            assert_eq!(
                complete(path, shell, line),
                "\x01files\n",
                "{shell}: {line}"
            );
        }
    }
}

#[test]
fn repo_completed_from_an_empty_word_can_be_saved_as_is() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = root.join("project");
    std::fs::create_dir(&repo).unwrap();
    let config = root.join("config.toml");
    std::fs::write(&config, "[defaults]\nbase_branch = 'main'\n").unwrap();
    let command = || {
        let mut cmd = reveil();
        cmd.current_dir(root)
            .env("REVEIL_CONFIG", &config)
            .env("REVEIL_STATE_DIR", root.join("state"));
        cmd
    };
    for (line, shell) in [
        ("reveil config set defaults repo ", "bash"),
        ("reveil task set nightly repo ", "zsh"),
        ("reveil task add nightly --repo ", "fish"),
        ("reveil config set defaults repo pro", "bash"),
    ] {
        let output = command()
            .args(["__complete_word__", "--shell", shell, "--line", line])
            .output()
            .unwrap();
        assert!(output.status.success() && output.stderr.is_empty());
        let answer = String::from_utf8(output.stdout).unwrap();
        let row = answer.trim_end_matches('\n');
        let inserted = match shell {
            "zsh" => row.split('\t').nth(2).unwrap(),
            "fish" => row.split('\t').next().unwrap(),
            _ => row,
        };
        let saved = command()
            .args(["config", "set", "defaults", "repo", inserted])
            .output()
            .unwrap();
        assert!(
            saved.status.success(),
            "{line}: {inserted:?}: {}",
            String::from_utf8_lossy(&saved.stderr)
        );
        let text = std::fs::read_to_string(&config).unwrap();
        let toml: toml::Table = toml::from_str(&text).unwrap();
        let stored = toml["defaults"]["repo"].as_str().unwrap();
        assert!(Path::new(stored).is_absolute());
        assert_eq!(
            Path::new(stored).canonicalize().unwrap(),
            repo.canonicalize().unwrap()
        );
    }
}

#[test]
fn task_add_suggests_valid_file_stems_but_not_existing_task_ids() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    write_sample_config(path);
    for name in [
        "checks.weekly.toml",
        ".hidden.toml",
        "not valid.toml",
        "other.txt",
    ] {
        std::fs::write(path.join("tasks").join(name), "").unwrap();
    }
    assert_choices(path, "reveil task add ", &[]);
    assert_choices(
        path,
        "reveil task add new --file ",
        &["checks.weekly", "deps"],
    );
    assert_choices(path, "reveil task add new --file=de", &["--file=deps"]);
    assert_choices(path, "reveil task add new --file missing", &[]);
}
