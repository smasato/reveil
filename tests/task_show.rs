use std::process::Command;

#[test]
fn inspect_disabled_task_before_first_daemon_start() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    let state = dir.path().join("state");
    std::fs::write(
        &config,
        "[settings]\n[defaults]\nrepo = '/tmp'\nbase_branch = 'main'\n",
    )
    .unwrap();
    std::fs::create_dir(dir.path().join("tasks")).unwrap();
    std::fs::write(
        dir.path().join("tasks/report.toml"),
        r#"
[tasks.report]
enabled = false
prompt = "Review the report"
rrule = "FREQ=DAILY"
dtstart = "2026-01-01T00:00:00"
"#,
    )
    .unwrap();
    let mut cli = Command::new(env!("CARGO_BIN_EXE_reveil"));
    cli.arg("--config")
        .arg(config)
        .arg("--state-dir")
        .arg(&state)
        .args(["--json", "task", "show"]);
    let out = cli.arg("report").output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let data: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(data["task"]["source"], "tasks/report.toml");
    assert_eq!(data["task"]["base_branch"], "main");
    assert_eq!(data["next_run"]["label"], "disabled");
    assert_eq!(data["history"], serde_json::json!([]));
    assert!(data.get("history_error").is_none());
    assert!(!state.exists());
}
