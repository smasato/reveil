use super::*;
use chrono::TimeDelta;

fn confirm() -> Input<()> {
    Input::Key(Key {
        ctrl: true,
        ..Key::named("enter")
    })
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
            !app.handle(&paths, Input::Key(Key::named("q")))
                .await
                .unwrap()
        );
    })
    .await
    .unwrap();
}
