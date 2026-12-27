use chrono::{DateTime, TimeDelta, Utc};
use reveil::{config, model::Override, store::Store};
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
    assert_eq!(data["task"]["loop_limit"], 1);
    for field in ["max_start_delay_secs", "max_unchecked_secs"] {
        assert_eq!(data["task"].get(field), Some(&Value::Null));
    }
    let explained: Value =
        serde_json::from_slice(&explain(&config, &state, "report", true)).unwrap();
    for field in ["max_start_delay", "max_unchecked"] {
        assert_eq!(
            explained["fields"][field],
            json!({"value": null, "source": {"scope": "built_in"}})
        );
    }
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

#[test]
fn expired_override_is_hidden_without_removing_it_from_saved_state() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    let state = dir.path();
    let today = Utc::now()
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_utc();
    let regular = today + TimeDelta::days(4);
    let expired = today - TimeDelta::days(1);
    let future = today + TimeDelta::days(2);
    let dtstart = regular.naive_utc().format("%Y-%m-%dT%H:%M:%S");
    std::fs::write(
        &config,
        format!(
            r#"[defaults]
repo = "/tmp"
base_branch = "main"
timezone = "UTC"

[tasks.expired]
enabled = true
prompt = "Check the report"
rrule = "FREQ=DAILY"
dtstart = "{dtstart}"

[tasks.future]
enabled = true
prompt = "Check the report"
rrule = "FREQ=DAILY"
dtstart = "{dtstart}"
"#
        ),
    )
    .unwrap();
    let tasks = config::load(&config).unwrap().tasks;
    let overrides = [("expired", expired), ("future", future)].map(|(id, due_at)| Override {
        task_id: id.into(),
        due_at,
        source_run: None,
        usage_deferred: false,
        reason: Some("back from holiday".into()),
        created_at: expired - TimeDelta::hours(1),
        schedule: tasks[id].schedule_fingerprint(),
    });
    let mut store = Store::open(&state.join("state.sqlite3")).unwrap();
    for replacement in &overrides {
        store.put_override(replacement).unwrap();
    }

    let invoke = |args: &[&str]| {
        let out = reveil(&config, state).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    };
    let data = |args: &[&str]| serde_json::from_slice::<Value>(&invoke(args)).unwrap();

    let show = data(&["--json", "task", "show", "expired"]);
    assert_eq!(show["next_run"]["at"], json!(regular));
    assert_eq!(show["next_run"]["rescheduled"], false);
    assert_eq!(show["next_run"]["override"], Value::Null);
    assert!(
        !show["next_run"]["label"]
            .as_str()
            .unwrap()
            .contains("rescheduled")
    );

    let show = data(&["--json", "task", "show", "future"]);
    assert_eq!(show["next_run"]["at"], json!(future));
    assert_eq!(show["next_run"]["rescheduled"], true);
    assert_eq!(show["next_run"]["override"]["due_at"], json!(future));

    let list = data(&["--json", "task", "list"]);
    assert!(list["expired"].get("next_run_override").is_none());
    assert_eq!(list["future"]["next_run_override"]["due_at"], json!(future));

    let summary = data(&[
        "--json",
        "task",
        "list",
        "--fields",
        "next_run,next_run_override",
    ]);
    assert_eq!(summary["expired"]["next_run"], json!(regular));
    assert_eq!(summary["expired"]["next_run_override"], Value::Null);
    assert_eq!(summary["future"]["next_run"], json!(future));
    assert_eq!(
        summary["future"]["next_run_override"]["due_at"],
        json!(future)
    );

    let text = String::from_utf8(invoke(&["task", "list"])).unwrap();
    let row = text
        .lines()
        .find(|line| line.starts_with("expired "))
        .unwrap();
    let next = DateTime::parse_from_rfc3339(row.split_whitespace().nth(2).unwrap()).unwrap();
    assert_eq!(next.with_timezone(&Utc), regular);
    assert!(!row.contains("rescheduled"));

    assert_eq!(store.overrides().unwrap(), overrides);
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
            "max_unchecked = '3h'\n",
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
            "max_start_delay = 600\n",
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
        (
            "max_start_delay",
            json!(600),
            "task",
            "tasks/report.toml",
            14,
        ),
        (
            "max_unchecked",
            json!(10800),
            "main_defaults",
            "config.toml",
            11,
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
        fields["loop_limit"],
        json!({"value": 1, "source": {"scope": "built_in"}})
    );
    assert_eq!(
        fields["reschedule_min"],
        json!({"value": 900, "source": {"scope": "built_in"}})
    );
    assert_eq!(
        fields["timezone"],
        json!({"value": "Asia/Tokyo", "source": {"scope": "built_in"}})
    );
    for field in [
        "model",
        "thinking",
        "advisor_model",
        "advisor_enabled",
        "advisor_review_mode",
        "advisor_review_interval",
        "advisor_sync_backlog",
        "fallback_chains",
    ] {
        assert_eq!(
            fields[field],
            json!({"value": null, "source": {"scope": "omp"}})
        );
    }
    assert!(!state.exists());
}

#[test]
fn queue_and_freshness_limits_can_be_previewed_edited_and_checked() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    let state = dir.path().join("state");
    let original = concat!(
        "[defaults]\nrepo = '/tmp'\nbase_branch = 'main'\n",
        "[tasks.report]\nprompt = 'Review daily reports'\nrrule = 'FREQ=DAILY'\n",
        "dtstart = '2026-01-01T00:00:00'\n",
    );
    std::fs::write(&config, original).unwrap();
    let cli = |args: &[&str]| -> Value {
        let out = reveil(&config, &state)
            .arg("--json")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    };

    let edit = [
        "task",
        "set",
        "report",
        "max_start_delay",
        "900",
        "--dry-run",
    ];
    let preview = cli(&edit);
    assert_eq!(preview["file_changed"], true);
    assert_eq!(
        preview["tasks"],
        json!([{
            "task": "report",
            "change": "changed",
            "fields": [{"field": "max_start_delay_secs", "before": null, "after": 900}],
        }])
    );
    assert_eq!(std::fs::read_to_string(&config).unwrap(), original);
    cli(&edit[..edit.len() - 1]);
    cli(&["config", "set", "defaults", "max_unchecked", "2h"]);

    let expected = json!({"max_start_delay_secs": 900, "max_unchecked_secs": 7200});
    let listed = cli(&[
        "task",
        "list",
        "--fields",
        "max_start_delay_secs,max_unchecked_secs",
    ]);
    assert_eq!(listed["report"], expected);
    let checked = cli(&["config", "check"]);
    let shown = cli(&["task", "show", "report"]);
    for (key, value) in expected.as_object().unwrap() {
        assert_eq!(checked["tasks"]["report"][key], *value);
        assert_eq!(shown["task"][key], *value);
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
