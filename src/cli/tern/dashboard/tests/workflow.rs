use super::*;
use crate::cli::tern::attention::ActionFilter;
use crate::{
    model::RunStatus,
    store::{Store, timeline::testing::run},
};
use chrono::TimeDelta;

const CONFIG: &str = r#"[defaults]
repo = "/tmp"
base_branch = "main"
model = "provider/base"
thinking = "low"
[tasks.first]
prompt = "Check the first task"
dtstart = "2030-01-01T00:00:00"
rrule = "FREQ=DAILY"
[tasks."second.task"]
prompt = "Check the second task"
model = "provider/custom"
dtstart = "2030-01-01T00:00:00"
rrule = "FREQ=DAILY"
"#;

fn key(name: &str) -> Input<()> {
    Input::Key(Key {
        text: (name.len() == 1).then(|| name.to_owned()),
        ..Key::named(name)
    })
}

fn ctrl(name: &str) -> Input<()> {
    Input::Key(Key {
        ctrl: true,
        ..Key::named(name)
    })
}

fn section(name: &str) -> Input<()> {
    Input::Event(Event::Select(tern_sdk::wire::Select {
        id: "main.views.run-section".into(),
        item: name.into(),
        ..Default::default()
    }))
}

#[tokio::test]
async fn nested_task_run_and_full_history_restore_sections_and_selection() {
    let dir = tempfile::tempdir().unwrap();
    let paths = dashboard_paths(&dir);
    std::fs::write(&paths.config, CONFIG).unwrap();
    let mut store = Store::open(&paths.database).unwrap();
    let now = Utc::now();
    for (id, age) in [("older", 2), ("latest", 1)] {
        store
            .save(
                &run(
                    id,
                    "second.task",
                    now - TimeDelta::minutes(age),
                    RunStatus::Success,
                ),
                "finished",
            )
            .unwrap();
    }
    let mut app = Dashboard {
        tab: Tab::Tasks,
        paused_at: Some(now),
        ..Default::default()
    };
    reload(&mut app, &paths).await;
    app.filter_mut().set_text("second");
    app.move_by(0);
    app.handle(&paths, key("enter")).await.unwrap();
    app.finish_read(&paths).await;
    app.handle(&paths, key("tab")).await.unwrap();
    app.handle(&paths, key("down")).await.unwrap();
    assert_eq!(app.selected(), "older");
    app.handle(&paths, key("enter")).await.unwrap();
    app.finish_read(&paths).await;
    app.handle(&paths, section("execution")).await.unwrap();
    app.finish_read(&paths).await;
    assert!(app.view(160).plain(160).contains("Run logs"));
    app.handle(
        &paths,
        click("main.body.run-identity.end.jump-task-second.task"),
    )
    .await
    .unwrap();
    app.finish_read(&paths).await;
    app.handle(&paths, click_control("task-history"))
        .await
        .unwrap();
    app.finish_read(&paths).await;
    assert!(app.tab == Tab::History && app.browsing());
    app.handle(&paths, key("escape")).await.unwrap();
    assert_eq!(
        app.task.as_ref().unwrap().value["task"]["id"],
        "second.task"
    );
    app.handle(&paths, click_control("back")).await.unwrap();
    assert_eq!(app.run.as_ref().unwrap()["run"]["id"], "older");
    assert!(app.view(160).plain(160).contains("Run logs"));
    app.show_run(&paths, "missing");
    app.finish_read(&paths).await;
    assert!(app.error.is_some());
    app.handle(&paths, key("escape")).await.unwrap();
    assert!(app.task.is_some());
    assert_eq!(app.selected(), "older");
    assert!(app.view(160).plain(160).contains("Recent runs"));
    app.handle(&paths, key("escape")).await.unwrap();
    assert!(app.tab == Tab::Tasks && app.browsing());
    assert_eq!(app.selected(), "second.task");
    assert_eq!(app.filter().text(), "second");
}

#[tokio::test]
async fn task_keys_target_the_filtered_row_not_the_search_or_a_previous_preview() {
    let dir = tempfile::tempdir().unwrap();
    let paths = dashboard_paths(&dir);
    std::fs::write(&paths.config, CONFIG).unwrap();
    let mut app = Dashboard {
        tab: Tab::Tasks,
        ..Default::default()
    };
    reload(&mut app, &paths).await;
    app.prepare_inspector(&paths, 160);
    app.handle(&paths, key("/")).await.unwrap();
    for name in ["r", "m", "e", "n"] {
        app.handle(&paths, key(name)).await.unwrap();
    }
    assert_eq!(app.filter().text(), "rmen");
    assert!(app.pending.is_none() && !app.reads.checking());
    app.handle(&paths, ctrl("u")).await.unwrap();
    app.handle(
        &paths,
        Input::Key(Key {
            text: Some("second".into()),
            ..Key::named("paste")
        }),
    )
    .await
    .unwrap();
    app.handle(&paths, key("escape")).await.unwrap();
    app.prepare_inspector(&paths, 72);
    app.handle(&paths, key("r")).await.unwrap();
    assert!(!app.reads.checking());
    app.handle(&paths, key("m")).await.unwrap();
    app.finish_read(&paths).await;
    assert_eq!(app.pending.as_ref().unwrap().target(), Some("second.task"));
    app.handle(&paths, key("escape")).await.unwrap();
    app.handle(&paths, key("e")).await.unwrap();
    assert!(
        app.view(120)
            .plain(120)
            .contains("Enable the schedule for second.task?")
    );
    app.handle(&paths, ctrl("enter")).await.unwrap();
    app.finish_write(&paths).await;
    app.finish_read(&paths).await;
    let saved = crate::config::load(&paths.config).unwrap();
    assert!(!saved.tasks["first"].enabled && saved.tasks["second.task"].enabled);
    assert!(app.browsing());
    assert_eq!(app.filter().text(), "second");
    app.handle(&paths, key("e")).await.unwrap();
    assert_eq!(app.pending.as_ref().unwrap().label(), "Disable");
    app.handle(&paths, key("escape")).await.unwrap();
    assert!(crate::config::load(&paths.config).unwrap().tasks["second.task"].enabled);
}

#[tokio::test]
async fn save_to_one_run_keeps_the_draft_on_refusal_and_requires_a_fresh_confirmation() {
    let dir = tempfile::tempdir().unwrap();
    let paths = dashboard_paths(&dir);
    std::fs::write(&paths.config, CONFIG).unwrap();
    let mut app = Dashboard {
        tab: Tab::Tasks,
        ..Default::default()
    };
    reload(&mut app, &paths).await;
    app.filter_mut().set_text("second");
    app.move_by(0);
    app.status = json!({"runs":[]});
    app.offline = false;
    let listener = UnixListener::bind(&paths.socket).unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        let preview = json!({"method":"run_preview", "task_id":"second.task"});
        app.handle(&paths, key("r")).await.unwrap();
        reply(&listener, preview.clone(), json!({"result":{"would_enqueue":true,"guard":{},"model":"provider/custom","thinking":"low"}})).await;
        app.finish_read(&paths).await;
        assert!(app.pending.as_ref().unwrap().manual_preview().is_some());
        app.handle(&paths, key("escape")).await.unwrap();
        app.handle(&paths, key("m")).await.unwrap();
        app.finish_read(&paths).await;
        app.handle(&paths, ctrl("u")).await.unwrap();
        app.handle(&paths, click("layer.confirm-sheet.effort.high")).await.unwrap();
        app.handle(&paths, click("layer.confirm-sheet.use-once")).await.unwrap();
        app.handle(&paths, ctrl("enter")).await.unwrap();
        assert!(app.mutation.is_none());
        reply(&listener, preview.clone(), json!({"error":"Task is locked", "blocking_run_id":"r1"})).await;
        app.finish_read(&paths).await;
        let draft = app.pending.as_ref().unwrap().once_from_edit().unwrap();
        assert_eq!(draft.model.as_deref(), Some("provider/base"));
        assert_eq!(draft.thinking.as_deref(), Some("high"));
        assert!(app.view(180).plain(180).contains("Task is locked"));
        app.handle(&paths, ctrl("o")).await.unwrap();
        reply(&listener, preview, json!({"result":{"would_enqueue":true,"guard":{"model":"checked"},"model":"provider/custom","thinking":"low"}})).await;
        app.finish_read(&paths).await;
        assert!(app.view(180).plain(180).contains("This run only"));
        assert!(app.mutation.is_none());
        app.handle(&paths, ctrl("enter")).await.unwrap();
        reply(&listener, json!({"method":"run_with_settings", "task_id":"second.task", "guard":{"model":"checked"}, "settings":{"model":"provider/base","thinking":"high"}}), json!({"result":{"id":"run.with.dots"}})).await;
        app.finish_write(&paths).await;
        assert_eq!(std::fs::read_to_string(&paths.config).unwrap(), CONFIG);
        assert_eq!(app.queued_run.as_deref(), Some("run.with.dots"));
        assert!(app.view(140).plain(140).contains("Copy ID"));
        let (stream, _) = read_request(&listener).await;
        app.handle(&paths, click("dock.receipt.open-queued")).await.unwrap();
        let (run_stream, request) = read_request(&listener).await;
        assert_eq!(request["command"]["run_id"], "run.with.dots");
        respond(run_stream, &request, json!({"result":{"run":{"id":"run.with.dots","task_id":"second.task","status":"queued"}}})).await;
        app.finish_read(&paths).await;
        assert_eq!(app.run.as_ref().unwrap()["run"]["id"], "run.with.dots");
        assert!(app.queued_run.is_none());
        drop(stream);
    }).await.unwrap();
}

#[tokio::test]
async fn review_uses_list_order_skips_resolved_runs_and_keeps_the_filter() {
    let dir = tempfile::tempdir().unwrap();
    let paths = dashboard_paths(&dir);
    let mut store = Store::open(&paths.database).unwrap();
    let mut rows = vec![];
    for (id, task, status) in [
        ("a", "qa.alpha", RunStatus::Failed),
        ("b", "other", RunStatus::Failed),
        ("c", "qa.gamma", RunStatus::Attention),
        ("d", "qa.delta", RunStatus::Failed),
        ("e", "qa.done", RunStatus::Success),
    ] {
        let mut record = run(id, task, Utc::now(), status);
        record.released = status == RunStatus::Success;
        store.save(&record, "saved").unwrap();
        rows.push(serde_json::to_value(record).unwrap());
    }
    let mut app = Dashboard {
        tab: Tab::Runs,
        status: json!({"runs":rows}),
        paused_at: Some(Utc::now()),
        ..Default::default()
    };
    app.filter_mut().set_text("qa.");
    app.filter_mut().action = ActionFilter::NeedsAction;
    app.move_by(0);
    app.handle(&paths, key("n")).await.unwrap();
    app.finish_read(&paths).await;
    assert!(app.view(170).plain(170).contains("1 / 3"));
    app.handle(&paths, key("n")).await.unwrap();
    app.finish_read(&paths).await;
    assert_eq!(app.run.as_ref().unwrap()["run"]["id"], "c");
    assert!(app.view(170).plain(170).contains("2 / 3"));
    app.status["runs"][0]["released"] = true.into();
    app.refresh_triage();
    app.handle(
        &paths,
        Input::Key(Key {
            shift: true,
            ..Key::named("n")
        }),
    )
    .await
    .unwrap();
    app.finish_read(&paths).await;
    assert_eq!(app.run.as_ref().unwrap()["run"]["id"], "d");
    assert!(app.view(170).plain(170).contains("2 / 2"));
    app.status["runs"][3]["released"] = true.into();
    app.refresh_triage();
    assert!(app.view(170).plain(170).contains("1 remaining"));
    app.handle(&paths, click_control("next-action"))
        .await
        .unwrap();
    app.finish_read(&paths).await;
    assert_eq!(app.run.as_ref().unwrap()["run"]["id"], "c");
    assert!(!app.can_step_action());
    app.handle(&paths, key("escape")).await.unwrap();
    assert!(app.browsing() && app.filter().action == ActionFilter::NeedsAction);
    assert_eq!(app.filter().text(), "qa.");
    assert_eq!(app.selected(), "c");
}
