use serde_json::{Value, json};
use std::path::Path;
use std::process::Command;

fn reveil(config: &Path, state: &Path) -> Command {
    let mut cli = Command::new(env!("CARGO_BIN_EXE_reveil"));
    cli.arg("--config")
        .arg(config)
        .arg("--state-dir")
        .arg(state);
    cli
}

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
    let out = reveil(&config, &state)
        .args(["--json", "task", "show", "report"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let data: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(data["task"]["source"], "tasks/report.toml");
    assert_eq!(data["task"]["base_branch"], "main");
    assert_eq!(data["next_run"]["label"], "disabled");
    assert_eq!(data["history"], json!([]));
    assert!(data.get("history_error").is_none());
    assert_eq!(data["task"]["follow_up"], false);
    assert_eq!(data.get("memory"), Some(&Value::Null));
    assert_eq!(data["follow_ups"], json!([]));

    for (args, expected_json, expected_text) in [
        (
            ["task", "memory", "show", "report"],
            Value::Null,
            "No task memory saved.",
        ),
        (
            ["task", "follow-up", "list", "report"],
            json!([]),
            "No pending follow-ups.",
        ),
    ] {
        let out = reveil(&config, &state)
            .arg("--json")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&out.stdout).unwrap(),
            expected_json
        );

        let out = reveil(&config, &state).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains(expected_text));
    }
    for args in [
        &["task", "memory", "clear", "report"][..],
        &["task", "follow-up", "cancel", "report", "ci"][..],
    ] {
        let out = reveil(&config, &state).args(args).output().unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("daemon is not running"));
    }
    assert!(!state.exists());
}

fn explain(config: &Path, state: &Path, task: &str, json: bool) -> Vec<u8> {
    let mut cli = reveil(config, state);
    if json {
        cli.arg("--json");
    }
    let out = cli
        .args(["task", "show", task, "--explain"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

#[test]
fn explain_resolves_overrides_and_reports_the_winning_scope_for_a_dotted_id() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    let state = dir.path().join("state");
    std::fs::write(
        &config,
        concat!(
            "# 既定\n",
            "[settings.resource_limits]\n",
            "browser = 1\n",
            "[defaults]\n",
            "repo = '/tmp'\n",
            "base_branch = 'main'\n",
            "resources = ['browser']\n",
            "sources = ['.env']\n",
            "reschedule = true\n",
            "reschedule_max = '2d'\n",
        ),
    )
    .unwrap();
    std::fs::create_dir(dir.path().join("tasks")).unwrap();
    std::fs::write(
        dir.path().join("tasks/report.toml"),
        concat!(
            "[defaults]\n",
            "base_branch = 'staging'\n",
            "sources = ['config/*.env']\n",
            "timeout = '90m'\n",
            "preflight = ['check']\n",
            "[tasks.\"report.daily\"]\n",
            "prompt = 'Review the report'\n",
            "resources = []\n",
            "sources = []\n",
            "preflight = []\n",
            "reschedule_max = '4d'\n",
            "rrule = 'FREQ=DAILY'\n",
            "dtstart = '2026-01-01T00:00:00'\n",
        ),
    )
    .unwrap();

    let data: Value =
        serde_json::from_slice(&explain(&config, &state, "report.daily", true)).unwrap();
    assert_eq!(data["task"], "report.daily");
    let fields = &data["fields"];
    for (field, value, scope, file, line) in [
        ("repo", json!("/tmp"), "main_defaults", "config.toml", 5),
        (
            "base_branch",
            json!("staging"),
            "task_file_defaults",
            "tasks/report.toml",
            2,
        ),
        (
            "timeout",
            json!(5400),
            "task_file_defaults",
            "tasks/report.toml",
            4,
        ),
        ("resources", json!([]), "task", "tasks/report.toml", 8),
        ("sources", json!([]), "task", "tasks/report.toml", 9),
        ("preflight", json!([]), "task", "tasks/report.toml", 10),
        ("reschedule", json!(true), "main_defaults", "config.toml", 9),
        (
            "reschedule_max",
            json!(345600),
            "task",
            "tasks/report.toml",
            11,
        ),
    ] {
        assert_eq!(
            fields[field],
            json!({"value": value, "source": {"scope": scope, "file": file, "line": line}}),
            "{field}"
        );
    }
    assert_eq!(
        fields["reschedule_min"],
        json!({"value": 900, "source": {"scope": "built_in"}})
    );
    assert_eq!(
        fields["timezone"],
        json!({"value": "Asia/Tokyo", "source": {"scope": "built_in"}})
    );
    for field in ["model", "thinking", "advisor_model"] {
        assert_eq!(
            fields[field],
            json!({"value": null, "source": {"scope": "omp"}})
        );
    }
    assert!(!state.exists());
}

#[test]
fn explain_preserves_prompt_parts_and_repeated_includes_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    let state = dir.path().join("state");
    std::fs::write(&config, "[defaults]\nrepo = '/tmp'\nbase_branch = 'main'\n").unwrap();
    std::fs::create_dir(dir.path().join("tasks")).unwrap();
    std::fs::create_dir(dir.path().join("snippets")).unwrap();
    for (file, content) in [
        ("rules.md", "\nRule A.\nRule B.\n"),
        ("env.md", "Environment."),
        ("finish.md", "Finish."),
    ] {
        std::fs::write(dir.path().join("snippets").join(file), content).unwrap();
    }
    std::fs::write(
        dir.path().join("tasks/report.toml"),
        concat!(
            "[prompt]\n",
            "header = '''\n",
            "Setup:\n",
            "{{include rules}}\n",
            "{{include env}}\n",
            "'''\n",
            "footer = '{{include finish}}'\n",
            "[tasks.report]\n",
            "prompt = \"Review.\\n{{include rules}}\"\n",
            "rrule = 'FREQ=DAILY'\n",
            "dtstart = '2026-01-01T00:00:00'\n",
        ),
    )
    .unwrap();

    let data: Value = serde_json::from_slice(&explain(&config, &state, "report", true)).unwrap();
    let prompt = "Setup:\nRule A.\nRule B.\nEnvironment.\n\nReview.\nRule A.\nRule B.\n\nFinish.";
    assert_eq!(data["fields"]["prompt"]["value"], prompt);
    assert_eq!(
        data["prompt_parts"],
        json!([
            {
                "kind": "header",
                "source": {"scope": "prompt", "file": "tasks/report.toml", "line": 2},
                "includes": [
                    {"scope": "snippet", "file": "snippets/rules.md", "line": 2},
                    {"scope": "snippet", "file": "snippets/env.md", "line": 1}
                ]
            },
            {
                "kind": "body",
                "source": {"scope": "task", "file": "tasks/report.toml", "line": 9},
                "includes": [{"scope": "snippet", "file": "snippets/rules.md", "line": 2}]
            },
            {
                "kind": "footer",
                "source": {"scope": "prompt", "file": "tasks/report.toml", "line": 7},
                "includes": [{"scope": "snippet", "file": "snippets/finish.md", "line": 1}]
            }
        ])
    );

    let text = String::from_utf8(explain(&config, &state, "report", false)).unwrap();
    assert!(
        text.contains("FIELD") && text.contains("VALUE") && text.contains("SOURCE"),
        "{text}"
    );
    assert!(text.contains("config.toml:2 (main defaults)"), "{text}");
    assert!(
        text.contains("omp defaults") && text.contains("built-in"),
        "{text}"
    );
    assert!(text.ends_with(&format!("\nPrompt\n{prompt}\n")), "{text}");
}
