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
