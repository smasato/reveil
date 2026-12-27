use super::*;
use chrono::TimeDelta;

fn confirm() -> Input<()> {
    Input::Key(Key {
        ctrl: true,
        ..Key::named("enter")
    })
}

fn paste(text: &str) -> Input<()> {
    Input::Key(Key {
        text: Some(text.to_owned()),
        ..Key::named("paste")
    })
}

fn clear_model() -> Input<()> {
    Input::Key(Key {
        ctrl: true,
        ..Key::named("u")
    })
}

fn effort(level: &str) -> Input<()> {
    click(&format!("layer.confirm-sheet.effort.{level}"))
}

#[tokio::test]
async fn q_only_quits_after_leaving_modal_layers() {
    let dir = tempfile::tempdir().unwrap();
    let paths = dashboard_paths(&dir);
    std::fs::write(
        &paths.config,
        r#"
[tasks.daily]
repo = "/tmp"
base_branch = "main"
enabled = false
prompt = "Check"
dtstart = "2026-01-01T09:00:00"
rrule = "FREQ=DAILY"
"#,
    )
    .unwrap();
    let mut app = Dashboard {
        tab: Tab::Tasks,
        ..Default::default()
    };
    let key = |name| Input::Key(Key::named(name));

    app.handle(&paths, click_control("display")).await.unwrap();
    assert!(app.handle(&paths, key("q")).await.unwrap());
    assert!(matches!(app.dialog, Some(Dialog::Display(_))));
    app.handle(&paths, key("escape")).await.unwrap();
    assert!(!app.handle(&paths, key("q")).await.unwrap());

    app.show_task(&paths, "daily", None);
    app.finish_read(&paths).await;
    app.handle(&paths, key("m")).await.unwrap();
    app.finish_read(&paths).await;
    app.handle(
        &paths,
        Input::Key(Key {
            ctrl: true,
            ..Key::named("p")
        }),
    )
    .await
    .unwrap();
    assert_eq!(app.focus(), None);
    assert!(app.handle(&paths, key("q")).await.unwrap());
    assert!(app.pending.as_ref().unwrap().model_subview());
    assert!(
        !app.handle(
            &paths,
            Input::Key(Key {
                ctrl: true,
                ..Key::named("c")
            }),
        )
        .await
        .unwrap()
    );
    app.handle(&paths, key("escape")).await.unwrap();
    assert_eq!(app.focus(), Some(actions::MODEL_INPUT));
    app.handle(&paths, key("escape")).await.unwrap();
    assert!(app.pending.is_none());

    app.handle(&paths, key("e")).await.unwrap();
    assert_eq!(app.focus(), None);
    assert!(app.handle(&paths, key("q")).await.unwrap());
    assert_eq!(app.pending.as_ref().unwrap().label(), "Enable");
    app.handle(&paths, key("escape")).await.unwrap();
    assert!(!app.handle(&paths, key("q")).await.unwrap());
}

#[tokio::test]
async fn offline_task_edits_reconfirm_conflicts_and_can_restore_inheritance() {
    let dir = tempfile::tempdir().unwrap();
    let paths = dashboard_paths(&dir);
    let original = r#"[defaults]
repo = "/tmp"
base_branch = "main"
model = "provider/base"
thinking = "medium"
[tasks."qa.bot"]
prompt = "Check dependencies"
dtstart = "2026-01-01T00:00:00"
rrule = "FREQ=DAILY"
"#;
    std::fs::write(&paths.config, original).unwrap();
    let mut app = Dashboard::default();
    app.show_task(&paths, "qa.bot", None);
    app.finish_read(&paths).await;
    app.handle(&paths, Input::Key(Key::named("m")))
        .await
        .unwrap();
    app.finish_read(&paths).await;
    assert_eq!(app.focus(), Some(actions::MODEL_INPUT));
    app.handle(&paths, confirm()).await.unwrap();
    assert!(app.mutation.is_none(), "no changes");
    app.handle(&paths, paste("invalid model")).await.unwrap();
    app.handle(&paths, confirm()).await.unwrap();
    assert!(app.mutation.is_none());
    assert!(app.view(180).plain(180).contains("without spaces"));
    app.handle(&paths, Input::Key(Key::named("escape")))
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(&paths.config).unwrap(), original);

    app.handle(&paths, click_control(actions::EDIT_MODELS))
        .await
        .unwrap();
    app.finish_read(&paths).await;
    app.handle(&paths, paste("provider/chosen")).await.unwrap();
    let text = app.view(180).plain(180);
    assert!(
        text.contains("provider/chosen")
            && text.contains("config.toml")
            && text.contains("No follow-ups or queued manual runs affected."),
        "{text}"
    );
    crate::config::set_value(&paths.config, "task", Some("qa.bot"), "thinking", "max").unwrap();
    app.handle(&paths, confirm()).await.unwrap();
    app.finish_write(&paths).await;
    let text = app.view(180).plain(180);
    assert!(
        text.contains("State changed") && text.contains("max"),
        "{text}"
    );
    let current = || {
        crate::config::task_model_settings(&paths.config, "qa.bot")
            .unwrap()
            .local
    };
    assert_eq!(current().model, None);
    app.handle(&paths, Input::Key(Key::named("enter")))
        .await
        .unwrap();
    app.handle(&paths, confirm()).await.unwrap();
    app.finish_write(&paths).await;
    assert_eq!(current().model.as_deref(), Some("provider/chosen"));
    assert_eq!(current().thinking.as_deref(), Some("max"));
    assert_eq!(app.notice.as_ref().unwrap().0, Tone::Success);
    app.finish_read(&paths).await;
    app.handle(&paths, Input::Key(Key::named("m")))
        .await
        .unwrap();
    app.finish_read(&paths).await;
    app.handle(&paths, clear_model()).await.unwrap();
    app.handle(&paths, effort("default")).await.unwrap();
    app.handle(&paths, click("layer.confirm-sheet.foot.confirm"))
        .await
        .unwrap();
    app.finish_write(&paths).await;
    assert_eq!(current(), crate::model::ModelSettings::default());
    let saved = crate::config::load(&paths.config).unwrap();
    assert_eq!(
        saved.tasks["qa.bot"].model.as_deref(),
        Some("provider/base")
    );
    assert_eq!(saved.tasks["qa.bot"].thinking.as_deref(), Some("medium"));
}

fn timing_mode(mode: &str) -> Input<()> {
    Input::Event(Event::Select(tern_sdk::wire::Select {
        id: "layer.confirm-sheet.mode".into(),
        item: mode.into(),
        ..Default::default()
    }))
}

#[tokio::test]
async fn timing_review_validates_keeps_drafts_and_never_writes_a_stale_schedule() {
    let dir = tempfile::tempdir().unwrap();
    let paths = dashboard_paths(&dir);
    let original = QUEUE_TASK;
    std::fs::write(&paths.config, original).unwrap();
    let mut app = Dashboard::default();
    app.show_task(&paths, "queue", None);
    app.finish_read(&paths).await;
    app.handle(&paths, click_control("Change-mode"))
        .await
        .unwrap();
    app.handle(&paths, timing_mode("Polling")).await.unwrap();
    assert_eq!(app.focus(), Some("layer.confirm-sheet.poll-interval"));
    app.handle(&paths, paste("59s")).await.unwrap();
    app.handle(&paths, confirm()).await.unwrap();
    app.finish_read(&paths).await;
    assert!(app.mutation.is_none());
    assert!(app.view(200).plain(200).contains("poll_interval"));
    assert_eq!(std::fs::read_to_string(&paths.config).unwrap(), original);

    app.handle(
        &paths,
        Input::Key(Key {
            ctrl: true,
            ..Key::named("u")
        }),
    )
    .await
    .unwrap();
    app.handle(&paths, paste("5m")).await.unwrap();
    app.handle(&paths, confirm()).await.unwrap();
    app.finish_read(&paths).await;
    assert!(app.view(200).plain(200).contains("next-run override"));
    assert_eq!(std::fs::read_to_string(&paths.config).unwrap(), original);
    app.handle(&paths, confirm()).await.unwrap();
    app.finish_write(&paths).await;
    app.finish_read(&paths).await;
    let current = || {
        crate::config::load(&paths.config)
            .unwrap()
            .tasks
            .remove("queue")
            .unwrap()
    };
    let saved = current();
    assert!(!saved.has_schedule());
    assert_eq!(saved.poll_interval_secs, Some(300));

    app.handle(&paths, click_control("Edit-interval"))
        .await
        .unwrap();
    app.handle(&paths, timing_mode("Both")).await.unwrap();
    assert_eq!(app.focus(), Some("layer.confirm-sheet.rrule"));
    app.handle(&paths, paste("FREQ=WEEKLY")).await.unwrap();
    app.handle(&paths, Input::Key(Key::named("tab")))
        .await
        .unwrap();
    assert_eq!(app.focus(), Some("layer.confirm-sheet.dtstart"));
    app.handle(&paths, paste("2027-02-01T11:12:13"))
        .await
        .unwrap();
    app.handle(&paths, confirm()).await.unwrap();
    app.finish_read(&paths).await;
    app.handle(&paths, click("layer.confirm-sheet.foot.confirm"))
        .await
        .unwrap();
    app.finish_write(&paths).await;
    app.finish_read(&paths).await;
    let saved = current();
    assert_eq!(saved.rrule, "FREQ=WEEKLY");
    assert_eq!(saved.dtstart, "2027-02-01T11:12:13");
    assert_eq!(saved.poll_interval_secs, Some(300));

    app.handle(&paths, click_control("Edit-schedule"))
        .await
        .unwrap();
    app.handle(&paths, timing_mode("Scheduled")).await.unwrap();
    app.handle(&paths, confirm()).await.unwrap();
    app.finish_read(&paths).await;
    crate::config::set_value(&paths.config, "task", Some("queue"), "poll_interval", "10m").unwrap();
    app.handle(&paths, confirm()).await.unwrap();
    app.finish_write(&paths).await;
    assert!(app.visible_conflict().is_some());
    assert_eq!(current().poll_interval_secs, Some(600));
}

const QUEUE_TASK: &str = r#"[tasks.queue]
repo = "/tmp"
base_branch = "main"
prompt = "Process the next item"
probe = ["check"]
rrule = "FREQ=DAILY"
dtstart = "2026-01-01T00:00:00"
"#;

async fn timing_draft(paths: &Paths) -> Dashboard {
    std::fs::write(&paths.config, "").unwrap();
    let tasks = crate::config::tasks_dir(&paths.config);
    std::fs::create_dir_all(&tasks).unwrap();
    std::fs::write(tasks.join("a.toml"), QUEUE_TASK).unwrap();
    let mut app = Dashboard::default();
    app.show_task(paths, "queue", None);
    app.finish_read(paths).await;
    app.handle(paths, click_control("Change-mode"))
        .await
        .unwrap();
    app.handle(paths, timing_mode("Polling")).await.unwrap();
    app.handle(paths, paste("5m")).await.unwrap();
    app
}

#[tokio::test]
async fn timing_review_blocks_a_move_before_preview() {
    let dir = tempfile::tempdir().unwrap();
    let paths = dashboard_paths(&dir);
    let mut app = timing_draft(&paths).await;
    let tasks = crate::config::tasks_dir(&paths.config);
    let moved = tasks.join("b.toml");
    std::fs::rename(tasks.join("a.toml"), &moved).unwrap();
    app.handle(&paths, confirm()).await.unwrap();
    app.finish_read(&paths).await;
    assert!(app.mutation.is_none());
    assert_eq!(app.pending.as_ref().unwrap().label(), "Review timing");
    let text = app.view(200).plain(200);
    assert!(text.contains("Reload the task"), "{text}");
    assert_eq!(std::fs::read_to_string(moved).unwrap(), QUEUE_TASK);
}

#[tokio::test]
async fn timing_review_rejects_a_move_after_preview_without_resubmitting() {
    let dir = tempfile::tempdir().unwrap();
    let paths = dashboard_paths(&dir);
    let mut app = timing_draft(&paths).await;
    app.handle(&paths, confirm()).await.unwrap();
    app.finish_read(&paths).await;
    assert_eq!(app.pending.as_ref().unwrap().label(), "Save timing");
    let text = app.view(200).plain(200);
    assert!(text.contains("tasks/a.toml"), "{text}");
    let tasks = crate::config::tasks_dir(&paths.config);
    let moved = tasks.join("b.toml");
    std::fs::rename(tasks.join("a.toml"), &moved).unwrap();
    app.handle(&paths, confirm()).await.unwrap();
    app.finish_write(&paths).await;
    assert!(app.visible_conflict().unwrap().latest.is_none());
    assert!(app.pending.is_none() && app.mutation.is_none());
    assert!(!tasks.join("a.toml").exists());
    assert_eq!(std::fs::read_to_string(moved).unwrap(), QUEUE_TASK);
}

#[tokio::test]
async fn timing_review_back_to_edit_requires_a_new_preview() {
    let dir = tempfile::tempdir().unwrap();
    let paths = dashboard_paths(&dir);
    let mut app = timing_draft(&paths).await;
    app.handle(&paths, confirm()).await.unwrap();
    app.finish_read(&paths).await;
    app.handle(&paths, click("layer.confirm-sheet.edit-timing"))
        .await
        .unwrap();
    assert_eq!(app.focus(), Some("layer.confirm-sheet.poll-interval"));
    let tasks = crate::config::tasks_dir(&paths.config);
    let file = tasks.join("a.toml");
    let target = dir.path().join("new-target.toml");
    std::fs::rename(&file, &target).unwrap();
    std::os::unix::fs::symlink(&target, &file).unwrap();
    app.handle(&paths, confirm()).await.unwrap();
    app.finish_read(&paths).await;
    assert!(app.mutation.is_none());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), QUEUE_TASK);
    app.handle(&paths, confirm()).await.unwrap();
    app.finish_write(&paths).await;
    assert_eq!(std::fs::read_link(&file).unwrap(), target);
    let task = &crate::config::load(&paths.config).unwrap().tasks["queue"];
    assert_eq!(task.poll_interval_secs, Some(300));
    assert!(!task.has_schedule());
}

#[tokio::test]
async fn check_now_only_requests_detection_even_for_work_on_a_disabled_task() {
    let dir = tempfile::tempdir().unwrap();
    let paths = dashboard_paths(&dir);
    let listener = UnixListener::bind(&paths.socket).unwrap();
    let mut app = Dashboard {
        task: Some(TaskDetail {
            value: json!({"task":{"id":"queue","enabled":false,"preflight":["check"],"resources":["db"]}}),
            next_run: Default::default(),
            occurrence: None,
            selected: String::new(),
        }),
        status: json!({"runs":[]}),
        ..Default::default()
    };
    app.handle(&paths, click_control("Check-now"))
        .await
        .unwrap();
    assert!(
        app.mutation.is_none(),
        "resource-bound preflight is not a detector"
    );
    app.task.as_mut().unwrap().value["task"]["resources"] = json!([]);
    tokio::time::timeout(Duration::from_secs(2), async {
        app.handle(&paths, click_control("Check-now"))
            .await
            .unwrap();
        reply(
            &listener,
            json!({"method":"check","task_id":"queue"}),
            json!({"result":{"result":"work","summary":"two open requests"}}),
        )
        .await;
        app.finish_write(&paths).await;
    })
    .await
    .unwrap();
    let message = &app.notice.as_ref().unwrap().1;
    assert!(
        message.contains("work")
            && message.contains("two open requests")
            && message.contains("No run started")
    );
    assert!(app.queued_run.is_none() && app.pending.is_none());
    assert!(app.reads.label().is_none());
}

#[tokio::test]
async fn one_run_edits_keep_the_latest_untouched_effort_and_never_write_config() {
    let dir = tempfile::tempdir().unwrap();
    let paths = dashboard_paths(&dir);
    let listener = UnixListener::bind(&paths.socket).unwrap();
    let mut app = Dashboard {
        task: Some(TaskDetail {
            value: json!({"task":{"id":"daily","enabled":false}}),
            next_run: Default::default(),
            occurrence: None,
            selected: String::new(),
        }),
        status: json!({"runs":[]}),
        ..Default::default()
    };
    let preview = json!({"method":"run_preview","task_id":"daily"});
    let review = |level: &str| {
        json!({"result":{
            "would_enqueue":true, "guard":{"thinking":level}, "model":"provider/saved", "thinking":level,
        }})
    };
    let command = |level: &str| {
        json!({
            "method":"run_with_settings", "task_id":"daily", "guard":{"thinking":level},
            "settings":{"model":"provider/once", "thinking":level},
        })
    };
    tokio::time::timeout(Duration::from_secs(2), async {
        app.handle(&paths, Input::Key(Key::named("r")))
            .await
            .unwrap();
        reply(&listener, preview.clone(), review("high")).await;
        app.finish_read(&paths).await;
        app.handle(&paths, Input::Key(Key::named("m")))
            .await
            .unwrap();
        assert_eq!(app.focus(), Some(actions::MODEL_INPUT));
        assert!(
            app.handle(&paths, Input::Key(Key::named("q")))
                .await
                .unwrap()
        );
        app.handle(&paths, effort("max")).await.unwrap();
        app.handle(&paths, click("layer.confirm-sheet.customize"))
            .await
            .unwrap();
        assert!(app.focus().is_none());
        app.handle(&paths, click("layer.confirm-sheet.customize"))
            .await
            .unwrap();
        assert!(app.view(180).plain(180).contains("This run only"));
        app.handle(&paths, clear_model()).await.unwrap();
        app.handle(&paths, paste("provider/once")).await.unwrap();
        app.handle(&paths, confirm()).await.unwrap();
        reply(
            &listener,
            command("high"),
            json!({"error":"Task changed", "error_code":"state_changed"}),
        )
        .await;
        reply(&listener, preview, review("low")).await;
        app.finish_write(&paths).await;
        assert!(app.conflict.is_some() && app.mutation.is_none());
        let (refresh, status) = read_request(&listener).await;
        assert_eq!(status["command"]["method"], "status");
        app.handle(&paths, Input::Key(Key::named("enter")))
            .await
            .unwrap();
        app.handle(&paths, confirm()).await.unwrap();
        reply(
            &listener,
            command("low"),
            json!({"result":{"id":"daily.123"}}),
        )
        .await;
        app.finish_write(&paths).await;
        assert_eq!(app.queued_run.as_deref(), Some("daily.123"));
        assert!(!paths.config.exists());
        drop(refresh);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_run_conflict_shows_the_reviewed_and_latest_worker_order_and_placement() {
    let dir = tempfile::tempdir().unwrap();
    let paths = dashboard_paths(&dir);
    let listener = UnixListener::bind(&paths.socket).unwrap();
    let preview = |order: [&str; 2], policy: &str, version: &str| {
        json!({
            "would_enqueue": true,
            "guard": {"workers": version, "delegation.placement": version},
            "preferred_workers": order, "placement": policy,
            "workers": [{"id":"mini","local":true}, {"id":"studio"}, {"id":"laptop"}],
        })
    };
    let old = preview(["studio", "laptop"], "preferred", "old-digest");
    let mut app = Dashboard {
        pending: Some(
            Action::manual_run("daily".into())
                .reviewed(old.clone())
                .unwrap(),
        ),
        status: json!({"runs":[]}),
        ..Default::default()
    };
    tokio::time::timeout(Duration::from_secs(2), async {
        app.handle(&paths, confirm()).await.unwrap();
        reply(
            &listener,
            json!({"method":"run_if_current", "task_id":"daily", "guard":old["guard"]}),
            json!({"error":"Task changed", "error_code":"state_changed"}),
        )
        .await;
        let latest = preview(["laptop", "studio"], "load", "new-digest");
        reply(
            &listener,
            json!({"method":"run_preview", "task_id":"daily"}),
            json!({"result":latest}),
        )
        .await;
        app.finish_write(&paths).await;
        let text = app.view(180).plain(180);
        assert!(
            text.contains("State changed") && !text.contains("-digest"),
            "{text}"
        );
        for (label, before, after) in [
            ("Preferred workers", "studio, laptop", "laptop, studio"),
            ("Placement", "preferred", "load"),
        ] {
            let mut rest = text.as_str();
            for value in [label, "Reviewed", before, "Latest", after] {
                rest = rest
                    .split_once(value)
                    .unwrap_or_else(|| panic!("missing {value} in {text}"))
                    .1;
            }
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn clearing_a_one_run_model_does_not_restore_the_saved_model() {
    let dir = tempfile::tempdir().unwrap();
    let paths = dashboard_paths(&dir);
    let listener = UnixListener::bind(&paths.socket).unwrap();
    let action = Action::from_event("Run-now", Some(&json!({"id":"weekly","enabled":true})), None, false, true).unwrap()
        .reviewed(json!({"would_enqueue":true,"guard":{"repo":"a"},"model":"provider/saved","thinking":"high"})).unwrap();
    let mut app = Dashboard {
        pending: Some(action),
        ..Default::default()
    };
    app.handle(&paths, Input::Key(Key::named("m")))
        .await
        .unwrap();
    app.handle(&paths, clear_model()).await.unwrap();
    app.handle(&paths, Input::Key(Key::named("down")))
        .await
        .unwrap();
    app.handle(&paths, confirm()).await.unwrap();
    tokio::time::timeout(
        Duration::from_secs(2),
        reply(
            &listener,
            json!({
                "method":"run_with_settings", "task_id":"weekly", "guard":{"repo":"a"},
                "settings":{"model":null, "thinking":"xhigh"},
            }),
            json!({"result":{"id":"weekly.123"}}),
        ),
    )
    .await
    .unwrap();
    app.finish_write(&paths).await;
    assert_eq!(app.queued_run.as_deref(), Some("weekly.123"));
}

#[tokio::test]
async fn a_preset_uses_the_reviewed_instant_and_preserves_its_reason_on_conflict() {
    let dir = tempfile::tempdir().unwrap();
    let paths = dashboard_paths(&dir);
    let listener = UnixListener::bind(&paths.socket).unwrap();
    let task = json!({"id":"daily", "enabled":true});
    let mut app = Dashboard {
        task: Some(TaskDetail {
            value: json!({"task":task}),
            next_run: Default::default(),
            occurrence: None,
            selected: String::new(),
        }),
        status: json!({"runs":[]}),
        ..Default::default()
    };
    tokio::time::timeout(Duration::from_secs(2), async {
        let now = Utc::now();
        app.handle(&paths, click_control("Delay-30m")).await.unwrap();
        let (stream, request) = read_request(&listener).await;
        let proposed = crate::cli::tern::timestamp(&request["command"]["due_at"]).unwrap();
        assert!((now..=Utc::now()).contains(&(proposed - TimeDelta::minutes(30))));
        let original = proposed + TimeDelta::minutes(450);
        let preview = |guard: &str, current, next, skipped: Vec<DateTime<Utc>>| json!({"result":{
            "guard":guard, "current_at":current, "proposed_at":next, "timezone":"UTC",
            "skipped":skipped, "more_skipped":false, "current_override":null,
        }});
        respond(stream, &request, preview("first", original, proposed, vec![])).await;
        app.finish_read(&paths).await;
        let text = app.view(180).plain(180);
        assert!(text.contains("7h 30m earlier") && text.contains("Keep schedule"), "{text}");
        assert_eq!(app.focus(), Some(mutations::REASON));
        assert!(app.handle(&paths, Input::Key(Key::named("q"))).await.unwrap());
        let reason = "公開待ち";
        app.handle(&paths, Input::Event(Event::Edit(tern_sdk::wire::Edit {
            id: mutations::REASON.into(), len: app.reason.caret(), from: 0, to: app.reason.caret(),
            text: reason.into(), cursor: reason.encode_utf16().count(), ..Default::default()
        }))).await.unwrap();
        app.handle(&paths, confirm()).await.unwrap();
        let command = |guard: &str, due: DateTime<Utc>| json!({
            "method":"reschedule_if_current", "task_id":"daily", "reason":reason, "due_at":due, "expected":guard,
        });
        reply(&listener, command("first", proposed), json!({"error":"Schedule changed", "error_code":"state_changed"})).await;
        let (stream, request) = read_request(&listener).await;
        assert_eq!(request["command"]["method"], "preview_reschedule");
        let next = crate::cli::tern::timestamp(&request["command"]["due_at"]).unwrap();
        let current = next - TimeDelta::minutes(15);
        respond(stream, &request, preview("second", current, next, vec![current])).await;
        app.finish_write(&paths).await;
        let text = app.view(180).plain(180);
        for value in ["State changed", "Reviewed", "Latest", "Review latest", &crate::cli::tern::local_time_tz(original), &crate::cli::tern::local_time_tz(current)] {
            assert!(text.contains(value), "missing {value} in {text}");
        }
        app.handle(&paths, confirm()).await.unwrap();
        assert!(app.conflict.is_some() && app.mutation.is_none());
        app.handle(&paths, Input::Key(Key::named("enter"))).await.unwrap();
        let text = app.view(180).plain(180);
        assert!(text.contains("15m later") && text.contains("Skipped occurrences") && text.contains(reason), "{text}");
        assert!(app.mutation.is_none());
        let (reading, status) = read_request(&listener).await;
        assert_eq!(status["command"]["method"], "status");
        app.handle(&paths, click("layer.confirm-sheet.foot.confirm")).await.unwrap();
        reply(&listener, command("second", next), json!({"result":{"task":"daily"}})).await;
        app.finish_write(&paths).await;
        assert_eq!(app.notice.as_ref().unwrap().0, Tone::Success);
        drop(reading);
    }).await.unwrap();
}

#[tokio::test]
async fn submitted_notification_allows_navigation_but_does_not_send_twice() {
    let dir = tempfile::tempdir().unwrap();
    let paths = dashboard_paths(&dir);
    let listener = UnixListener::bind(&paths.socket).unwrap();
    let mut app = Dashboard {
        status: json!({"runs":[]}),
        ..Default::default()
    };
    tokio::time::timeout(Duration::from_secs(2), async {
        let send = || click_control(operations::TEST_NOTIFICATION);
        app.handle(&paths, send()).await.unwrap();
        app.handle(&paths, confirm()).await.unwrap();
        let (stream, request) = read_request(&listener).await;
        assert_eq!(request["command"]["method"], "test_notification");
        app.handle(&paths, send()).await.unwrap();
        app.handle(&paths, confirm()).await.unwrap();
        assert!(app.pending.is_none());
        app.handle(&paths, tab_click("Locks")).await.unwrap();
        let text = app.view(160).plain(160);
        assert!(
            app.tab == Tab::Locks
                && text.contains("In progress")
                && text.contains("Send test notification"),
            "{text}"
        );
        reply(
            &listener,
            json!({"method":"status"}),
            json!({"result":{"runs":[]}}),
        )
        .await;
        let (page, query) = read_request(&listener).await;
        assert_eq!(query["command"]["method"], "lock_list");
        respond(stream, &request, json!({"result":{"ok":true}})).await;
        app.finish_write(&paths).await;
        respond(
            page,
            &query,
            json!({"result":{"locks":[{"name":"fixture"}]}}),
        )
        .await;
        app.finish_read(&paths).await;
        assert_eq!(app.locks()[0]["name"], "fixture");
        assert!(app.notice.unwrap().1.contains("Test accepted"));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn queue_cancellation_never_becomes_an_interrupt_and_escape_keeps_the_page() {
    let dir = tempfile::tempdir().unwrap();
    let paths = dashboard_paths(&dir);
    let listener = UnixListener::bind(&paths.socket).unwrap();
    let mut app = Dashboard {
        run: Some(
            json!({"run":{"id":"build.1", "task_id":"build", "status":"queued", "segment":0}}),
        ),
        status: json!({"runs":[]}),
        ..Default::default()
    };
    tokio::time::timeout(Duration::from_secs(2), async {
        app.handle(&paths, Input::Key(Key::named("x")))
            .await
            .unwrap();
        assert!(app.view(160).plain(160).contains("Keep queued"));
        app.handle(&paths, confirm()).await.unwrap();
        reply(
            &listener,
            json!({"method":"interrupt", "run_id":"build.1", "expected":["queued",0]}),
            json!({"error":"changed", "error_code":"state_changed"}),
        )
        .await;
        reply(
            &listener,
            json!({"method":"run_state", "run_id":"build.1"}),
            json!({"result":{"id":"build.1", "status":"working", "segment":1}}),
        )
        .await;
        app.finish_write(&paths).await;
        let layer = app.view(160).regions()[2].unwrap().to_json().to_string();
        assert!(
            layer.contains("queued")
                && layer.contains("working")
                && !layer.contains("Review latest")
        );
        assert!(
            app.handle(&paths, Input::Key(Key::named("q")))
                .await
                .unwrap()
        );
        assert!(app.visible_conflict().is_some());
        app.handle(&paths, Input::Key(Key::named("enter")))
            .await
            .unwrap();
        assert!(app.pending.is_none() && app.mutation.is_none());
        assert!(
            app.handle(&paths, Input::Key(Key::named("escape")))
                .await
                .unwrap()
        );
        assert!(app.run.is_some() && app.conflict.is_none());
        app.handle(&paths, Input::Key(Key::named("?")))
            .await
            .unwrap();
        assert!(
            app.handle(&paths, Input::Key(Key::named("q")))
                .await
                .unwrap()
        );
        assert!(matches!(app.dialog, Some(Dialog::Help)));
        app.handle(&paths, Input::Key(Key::named("escape")))
            .await
            .unwrap();
        assert!(
            !app.handle(&paths, Input::Key(Key::named("q")))
                .await
                .unwrap()
        );
    })
    .await
    .unwrap();
}
