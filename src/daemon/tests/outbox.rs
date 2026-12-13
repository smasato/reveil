use super::*;
use crate::daemon::outbox::test_notification;

fn approval(tool: &str, target: Option<&str>, when: DateTime<Utc>, pending: usize) -> Observation {
    Observation::Live(AgentObservation {
        status: "blocked".into(),
        native_session: None,
        approval: Some(Approval {
            tool: Some(tool.into()),
            target: target.map(str::to_owned),
            requested_at: when,
            pending,
        }),
    })
}

#[tokio::test]
async fn approval_and_notification_commit_together_or_not_at_all() {
    let (_root, mut engine, task) = fixture();
    let run = active_run(&mut engine, &task);
    let db = rusqlite::Connection::open(&engine.paths.database).unwrap();
    db.execute_batch(
        "CREATE TRIGGER reject_delivery BEFORE INSERT ON notification_outbox
         BEGIN SELECT RAISE(ABORT, 'outbox unavailable'); END;",
    )
    .unwrap();
    let error = engine
        .apply_observation(&run.id, native("blocked"))
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("outbox unavailable"));
    assert_eq!(status(&engine, &run), RunStatus::Working);
    assert!(
        !engine
            .store
            .events(&run.id)
            .unwrap()
            .iter()
            .any(|e| e["kind"] == "human_wait")
    );
    db.execute_batch("DROP TRIGGER reject_delivery").unwrap();
    engine
        .apply_observation(&run.id, native("blocked"))
        .await
        .unwrap();
    assert_eq!(status(&engine, &run), RunStatus::Attention);
    assert_eq!(engine.status().unwrap()["outbox"]["pending"], 1);
}

#[tokio::test]
async fn a_failed_handoff_retries_after_restart_with_the_latest_pending_count() {
    let (root, mut engine, task) = fixture();
    let run = active_run(&mut engine, &task);
    let request = |count| approval("bash", Some("git push"), fixed_time(), count);
    engine.apply_observation(&run.id, request(1)).await.unwrap();
    std::fs::remove_file(root.path().join("osascript.sh")).unwrap();
    engine.stop_notifications().await;
    let outbox = &engine.status().unwrap()["outbox"];
    assert_eq!(outbox["pending"], 0);
    assert_eq!(outbox["retrying"], 1);
    assert!(outbox["last_success_at"].is_null());
    assert_eq!(outbox["last_failure_kind"], "missing_executable");
    let failure: DateTime<Utc> = serde_json::from_value(outbox["last_failure_at"].clone()).unwrap();
    let next: DateTime<Utc> = serde_json::from_value(outbox["next_retry_at"].clone()).unwrap();
    assert_eq!(next - failure, TimeDelta::seconds(5));
    let (paths, config) = (engine.paths.clone(), (*engine.config).clone());
    drop(engine);

    let mut engine = engine_for(paths, config);
    engine.recover().await.unwrap();
    engine.apply_observation(&run.id, request(2)).await.unwrap();
    let waiting = engine.status().unwrap();
    assert_eq!(
        waiting["runs"][0]["approval"]["requested_at"],
        json!(fixed_time())
    );
    assert_eq!(waiting["runs"][0]["approval"]["pending"], 2);
    assert_eq!(waiting["outbox"], *outbox);
    engine
        .dispatch_notification(next - TimeDelta::microseconds(1))
        .unwrap();
    assert!(engine.notifications.is_empty());
    engine.dispatch_notification(next).unwrap();
    engine.stop_notifications().await;
    engine.apply_observation(&run.id, request(2)).await.unwrap();
    engine.stop_notifications().await;
    let log = std::fs::read_to_string(tern_state(root.path()).join("notify.log")).unwrap();
    assert_eq!(log.lines().count(), 1, "{log}");
    for text in ["bash", "git push", "2 pending", "Tern"] {
        assert!(log.contains(text), "{log}");
    }
    let healthy = &engine.status().unwrap()["outbox"];
    let success: DateTime<Utc> =
        serde_json::from_value(healthy["last_success_at"].clone()).unwrap();
    assert_eq!(
        healthy,
        &json!({
            "pending": 0, "retrying": 0, "failed": 0, "next_retry_at": null,
            "last_success_at": success,
            "last_failure_at": failure,
            "last_failure_kind": "missing_executable",
        })
    );
    let database = engine.paths.database.clone();
    drop(engine);
    let reopened = Store::open(&database).unwrap();
    assert_eq!(reopened.outbox_status(Utc::now()).unwrap(), *healthy);
}

#[tokio::test]
async fn an_explicit_test_handoff_records_health_without_queueing_or_retrying() {
    let (root, mut engine, _) = fixture();
    let now = fixed_time();
    let sent = test_notification(engine.tern()).await.unwrap();
    assert_eq!(sent, json!({"ok": true}));
    engine.store.record_notification_test(&sent, now).unwrap();
    let log = tern_state(root.path()).join("notify.log");
    assert_eq!(
        std::fs::read_to_string(&log).unwrap(),
        "Test notification from the reveil daemon.\n"
    );

    std::fs::write(
        root.path().join("osascript.sh"),
        "#!/bin/sh\nprintf '%s\\n' 'private argument' \"$@\" >&2\nexit 1\n",
    )
    .unwrap();
    let failed = test_notification(engine.tern()).await.unwrap();
    assert_eq!(failed, json!({"ok": false, "kind": "nonzero_exit"}));
    let later = now + TimeDelta::seconds(1);
    engine
        .store
        .record_notification_test(&failed, later)
        .unwrap();
    assert_eq!(
        engine.status().unwrap()["outbox"],
        json!({
            "pending": 0, "retrying": 0, "failed": 0, "next_retry_at": null,
            "last_success_at": now,
            "last_failure_at": later,
            "last_failure_kind": "nonzero_exit",
        })
    );
}

#[tokio::test]
async fn only_the_current_approval_survives_a_change_of_request_or_segment() {
    let (root, mut engine, task) = fixture();
    let run = active_run(&mut engine, &task);
    let at = fixed_time();
    engine
        .apply_observation(&run.id, approval("bash", Some("git push"), at, 2))
        .await
        .unwrap();
    engine
        .apply_observation(
            &run.id,
            approval("edit", None, at + TimeDelta::seconds(3), 1),
        )
        .await
        .unwrap();
    engine.stop_notifications().await;
    let log = tern_state(root.path()).join("notify.log");
    let sent = std::fs::read_to_string(&log).unwrap();
    assert!(
        sent.contains("edit") && !sent.contains("git push"),
        "{sent}"
    );
    engine
        .apply_observation(
            &run.id,
            approval("bash", None, at + TimeDelta::seconds(8), 1),
        )
        .await
        .unwrap();
    std::fs::remove_file(root.path().join("osascript.sh")).unwrap();
    engine.stop_notifications().await;
    assert_eq!(engine.status().unwrap()["outbox"]["retrying"], 1);
    engine
        .apply_observation(&run.id, native("working"))
        .await
        .unwrap();
    assert!(engine.record(&run.id).unwrap().approval.is_none());
    assert_eq!(engine.status().unwrap()["outbox"]["retrying"], 0);
    assert!(engine.status().unwrap()["outbox"]["next_retry_at"].is_null());
    engine.stop_notifications().await;
    assert_eq!(std::fs::read_to_string(log).unwrap(), sent);
    assert_eq!(engine.status().unwrap()["outbox"]["pending"], 0);
}

#[tokio::test]
async fn a_report_after_an_approval_replaces_the_wait_even_if_working_was_missed() {
    let (root, mut engine, task) = fixture();
    let run = active_run(&mut engine, &task);
    engine
        .apply_observation(&run.id, approval("bash", None, fixed_time(), 1))
        .await
        .unwrap();
    let settled = report(
        &mut engine,
        &run,
        r#"{"outcome":"needs_attention","summary":"review the change"}"#,
    )
    .await;
    assert_eq!(settled.status, RunStatus::Attention);
    assert!(settled.finished_at.is_some() && settled.approval.is_none());
    let events = engine.store.events(&run.id).unwrap();
    assert!(
        events
            .iter()
            .any(|e| e["run"]["approval"]["tool"] == "bash")
    );
    engine.stop_notifications().await;
    let log = std::fs::read_to_string(tern_state(root.path()).join("notify.log")).unwrap();
    assert_eq!(log, "reveil review: Attention: review the change\n");
}

#[tokio::test]
async fn an_unacknowledged_notice_survives_restart_but_a_cleared_failure_is_not_sent() {
    let (root, mut engine, task) = fixture();
    let run = active_run(&mut engine, &task);
    let failed = report(
        &mut engine,
        &run,
        r#"{"outcome":"failed","summary":"check before retrying"}"#,
    )
    .await;
    let mut restarted = engine_for(engine.paths.clone(), (*engine.config).clone());
    restarted.recover().await.unwrap();
    assert_eq!(restarted.status().unwrap()["outbox"]["pending"], 1);
    restarted
        .command(Command::Clear {
            run_id: failed.id,
            expected: None,
        })
        .await
        .unwrap();
    restarted.stop_notifications().await;
    assert!(!tern_state(root.path()).join("notify.log").exists());
    assert_eq!(restarted.status().unwrap()["outbox"]["pending"], 0);
}
