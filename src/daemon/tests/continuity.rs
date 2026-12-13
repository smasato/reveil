use super::*;

const HANDOFF: &str = r#"{
    "outcome":"no_changes", "summary":"v2 is supported",
    "memory":{"decision":"Keep v2", "watch":["https://example.test/123"], "next_check":"Check compatibility"},
    "follow_up":{"key":"issue:123", "after":"2h", "reason":"Recheck compatibility", "ref":"https://example.test/123"}
}"#;

fn enable(engine: &mut Engine, task: &Task) -> Task {
    let task = Arc::make_mut(&mut engine.config)
        .tasks
        .get_mut(&task.id)
        .unwrap();
    task.follow_up = true;
    task.clone()
}

fn pending(engine: &Engine, task: &Task) -> FollowUp {
    let mut pending = engine.store.follow_ups(task).unwrap();
    assert_eq!(pending.len(), 1);
    pending.pop().unwrap()
}

#[tokio::test]
async fn memory_survives_restart_and_ignores_bad_reports_but_not_a_clear() {
    let (_root, mut engine, task) = fixture();
    let first = active_run(&mut engine, &task);
    report(&mut engine, &first, HANDOFF).await;
    assert!(
        event_reasons(&engine, &first)
            .iter()
            .any(|s| s.contains("follow_up = true"))
    );
    assert!(
        engine
            .store
            .due_follow_ups(Utc::now() + TimeDelta::days(3))
            .unwrap()
            .is_empty()
    );
    let mut engine = engine_for(engine.paths.clone(), (*engine.config).clone());
    engine.recover().await.unwrap();
    let memory = engine.store.task_memory(&task).unwrap().unwrap();
    assert_eq!(memory.source_run, first.id);
    assert_eq!(memory.memory.decision, "Keep v2");
    let mut edited = task.clone();
    edited.repo.push("other");
    assert!(engine.store.task_memory(&edited).unwrap().is_none());

    for (outcome, memory) in [
        ("no_changes", json!({"watch":["local/path"]})),
        ("success", Value::Null),
        ("failed", json!({"decision":"bad"})),
    ] {
        let run = active_run(&mut engine, &task);
        let done = report(
            &mut engine,
            &run,
            &json!({"outcome":outcome,"summary":"checked", "memory":memory}).to_string(),
        )
        .await;
        assert_ne!(done.status, RunStatus::Unknown);
        assert_eq!(
            engine.store.task_memory(&task).unwrap().unwrap().source_run,
            first.id
        );
    }
    let clear = |source: &str| Command::ClearMemory {
        task_id: task.id.clone(),
        expected_source: Some(source.into()),
    };
    let stale = engine.command(clear("stale")).await.unwrap_err();
    assert!(matches!(
        stale.downcast_ref::<CommandError>().unwrap().code,
        ErrorCode::StateChanged
    ));
    assert_eq!(
        engine.command(clear(&first.id)).await.unwrap()["cleared"],
        true
    );
    assert!(
        Store::open_readonly(&engine.paths.database)
            .unwrap()
            .task_memory(&task)
            .unwrap()
            .is_none()
    );
    engine.stop_notifications().await;
}

#[tokio::test]
async fn changing_inputs_invalidates_old_and_in_flight_handoffs() {
    let (_root, mut engine, task) = fixture();
    opt_in(&mut engine, &task);
    let task = enable(&mut engine, &task);
    let first = active_run(&mut engine, &task);
    report(&mut engine, &first, HANDOFF).await;
    assert_eq!(pending(&engine, &task).source_run, first.id);
    let next = active_run(&mut engine, &task);
    Arc::make_mut(&mut engine.config)
        .tasks
        .get_mut(&task.id)
        .unwrap()
        .prompt = "Different work".into();
    engine
        .store
        .reconcile_context(&engine.config.tasks)
        .unwrap();
    let mut body: Value = serde_json::from_str(HANDOFF).unwrap();
    body["next_run"] = json!({"after":"2h"});
    let done = report(&mut engine, &next, &body.to_string()).await;
    assert_eq!(done.status, RunStatus::NoChanges);
    assert!(engine.store.overrides().unwrap().is_empty());
    assert!(
        event_reasons(&engine, &next)
            .iter()
            .any(|reason| reason.starts_with("next_run ignored: task definition changed"))
    );
    let edited = &engine.config.tasks[&task.id];
    for definition in [&task, edited] {
        assert!(engine.store.task_memory(definition).unwrap().is_none());
        assert!(engine.store.follow_ups(definition).unwrap().is_empty());
    }
    assert!(
        event_reasons(&engine, &next)
            .iter()
            .any(|reason| reason.contains("task definition changed"))
    );
}

#[tokio::test]
async fn resuming_keeps_context_until_a_new_outcome_withdraws_it() {
    let (_root, mut engine, task) = fixture();
    let task = enable(&mut engine, &task);
    let run = active_run(&mut engine, &task);
    report(&mut engine, &run, HANDOFF).await;
    let check = pending(&engine, &task);
    for state in ["working", "blocked", "working"] {
        engine
            .apply_observation(&run.id, native(state))
            .await
            .unwrap();
        assert_eq!(pending(&engine, &task), check);
        assert_eq!(
            engine.store.task_memory(&task).unwrap().unwrap().source_run,
            run.id
        );
    }
    report(
        &mut engine,
        &run,
        r#"{"outcome":"success","summary":"verified"}"#,
    )
    .await;
    assert_eq!(pending(&engine, &task), check);
    assert_eq!(
        engine
            .store
            .task_memory(&task)
            .unwrap()
            .unwrap()
            .memory
            .decision,
        "Keep v2"
    );
    engine
        .apply_observation(&run.id, native("working"))
        .await
        .unwrap();
    report(
        &mut engine,
        &run,
        r#"{"outcome":"failed","summary":"no longer supported"}"#,
    )
    .await;
    assert!(engine.store.task_memory(&task).unwrap().is_none());
    assert!(engine.store.follow_ups(&task).unwrap().is_empty());
    engine.stop_notifications().await;
}

#[tokio::test]
async fn failed_interrupt_delivery_keeps_context_until_stop_is_confirmed() {
    for timed_out in [false, true] {
        let (root, mut engine, task) = fixture();
        let task = enable(&mut engine, &task);
        let run = active_run(&mut engine, &task);
        report(&mut engine, &run, HANDOFF).await;
        let check = pending(&engine, &task);
        engine
            .apply_observation(&run.id, native("working"))
            .await
            .unwrap();
        let mut resumed = engine.record(&run.id).unwrap();
        resumed.target = Some(tern_tab(&engine, root.path(), &resumed, 1, &[]));
        let down = tern_state(root.path()).join("down");
        std::fs::write(&down, "").unwrap();
        engine.interrupt_run(resumed, timed_out).await.unwrap();
        let stopping = engine.record(&run.id).unwrap();
        assert!(stopping.awaiting_stop && !stopping.interrupt_sent);
        assert_eq!(
            stopping.status,
            if timed_out {
                RunStatus::TimedOut
            } else {
                RunStatus::Interrupted
            }
        );
        assert_eq!(pending(&engine, &task), check);
        assert_eq!(
            engine.store.task_memory(&task).unwrap().unwrap().source_run,
            run.id
        );

        std::fs::remove_file(down).unwrap();
        engine
            .apply_observation(&run.id, native("blocked"))
            .await
            .unwrap();
        assert!(engine.record(&run.id).unwrap().awaiting_stop);
        assert_eq!(engine.slots().unwrap(), 1);
        assert!(!tern_state(root.path()).join("panes/101/input").exists());
        assert_eq!(pending(&engine, &task), check);
        assert_eq!(
            engine.store.task_memory(&task).unwrap().unwrap().source_run,
            run.id
        );

        engine
            .apply_observation(&run.id, native("idle"))
            .await
            .unwrap();
        assert!(!engine.record(&run.id).unwrap().awaiting_stop);
        assert!(engine.store.task_memory(&task).unwrap().is_none());
        assert!(engine.store.follow_ups(&task).unwrap().is_empty());
        engine.stop_notifications().await;
    }
}

#[tokio::test]
async fn recovery_consumes_missed_and_expired_plans_before_replacing_them() {
    let (root, mut engine, task) = fixture();
    opt_in(&mut engine, &task);
    let task = enable(&mut engine, &task);
    let old = active_run(&mut engine, &task);
    report(&mut engine, &old, HANDOFF).await;
    let mut check = pending(&engine, &task);
    let now = Utc::now();
    let due = now - TimeDelta::hours(1);
    engine.store.delete_follow_up(&task.id, &check.key).unwrap();
    check.due_at = due - TimeDelta::days(1);
    check.expires_at = due;
    engine
        .store
        .put_follow_up(&task, &check, check.due_at)
        .unwrap();
    engine.store.set_cursor(&task.id, check.due_at).unwrap();
    engine.set_override(human_override(&task, due)).unwrap();
    let (run, _) = finished_tern_run(&mut engine, &task, root.path(), &[]);
    let mut body: Value = serde_json::from_str(HANDOFF).unwrap();
    body["next_run"] = json!({"after":"3h"});
    std::fs::write(&run.result_path, body.to_string()).unwrap();

    let mut restarted = engine_for(engine.paths.clone(), (*engine.config).clone());
    restarted.recover().await.unwrap();
    assert_eq!(pending(&restarted, &task).source_run, run.id);
    assert!(
        event_reasons(&restarted, &old)
            .iter()
            .any(|s| s == "follow-up expired")
    );
    let saved = &restarted.overrides[&task.id];
    assert_eq!(saved.source_run.as_deref(), Some(run.id.as_str()));
    assert_eq!(restarted.next_due[&task.id], Some(saved.due_at));
    let history = restarted.store.history(Some(&task.id), 10).unwrap();
    assert!(history.iter().any(|r| r.rescheduled
        && r.status == RunStatus::Missed
        && r.scheduled_at.timestamp_micros() == due.timestamp_micros()));
}

#[tokio::test]
async fn attention_cannot_schedule_a_check_and_disabling_cancels_a_pending_one() {
    let (_root, mut engine, task) = fixture();
    let task = enable(&mut engine, &task);
    let first = active_run(&mut engine, &task);
    let blocked = report(
        &mut engine,
        &first,
        &HANDOFF.replace("no_changes", "needs_attention"),
    )
    .await;
    assert_eq!(blocked.status, RunStatus::Attention);
    assert!(engine.store.task_memory(&task).unwrap().is_none());
    assert!(engine.store.follow_ups(&task).unwrap().is_empty());
    assert_eq!(
        engine.store.blocking(&task.id, None).unwrap().unwrap().id,
        first.id
    );
    engine
        .apply_observation(&first.id, native("working"))
        .await
        .unwrap();
    report(&mut engine, &first, HANDOFF).await;
    let check = pending(&engine, &task);
    Arc::make_mut(&mut engine.config)
        .tasks
        .get_mut(&task.id)
        .unwrap()
        .enabled = false;
    engine
        .store
        .reconcile_context(&engine.config.tasks)
        .unwrap();
    assert!(
        engine
            .store
            .due_follow_ups(check.due_at)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        engine.store.task_memory(&task).unwrap().unwrap().source_run,
        first.id
    );
    engine.stop_notifications().await;
}

#[tokio::test]
async fn independent_checks_keep_the_first_due_time_and_respect_human_plans_and_locks() {
    let (_root, mut engine, task) = fixture();
    let task = enable(&mut engine, &task);
    let regular = Utc::now() + TimeDelta::hours(1);
    engine.next_due.insert(task.id.clone(), Some(regular));
    let run = active_run(&mut engine, &task);
    let done = report(&mut engine, &run, HANDOFF).await;
    let check = pending(&engine, &task);
    assert_eq!(
        check.due_at,
        done.finished_at.unwrap() + TimeDelta::hours(2)
    );
    assert_eq!(
        check.expires_at,
        done.finished_at.unwrap() + TimeDelta::days(7)
    );
    assert_eq!(engine.next_due[&task.id], Some(regular));
    let second = active_run(&mut engine, &task);
    report(&mut engine, &second, &HANDOFF.replace("2h", "3h")).await;
    assert_eq!(pending(&engine, &task), check);
    assert!(
        engine
            .ready_checks(check.due_at - TimeDelta::seconds(1))
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        engine.ready_checks(check.due_at).unwrap(),
        std::slice::from_ref(&check)
    );
    let by_hand = human_override(&task, check.due_at + TimeDelta::hours(1));
    engine.set_override(by_hand.clone()).unwrap();
    assert!(engine.ready_checks(check.due_at).unwrap().is_empty());
    assert_eq!(engine.take_override(&task.id).unwrap().unwrap(), by_hand);
    let human = active_run(&mut engine, &task);
    engine
        .apply_observation(&human.id, native("blocked"))
        .await
        .unwrap();
    assert!(engine.ready_checks(check.due_at).unwrap().is_empty());
    assert_eq!(status(&engine, &human), RunStatus::Attention);
    assert_eq!(pending(&engine, &task), check);
    let cancel = Command::CancelFollowUp {
        task_id: task.id.clone(),
        key: check.key,
    };
    assert_eq!(engine.command(cancel).await.unwrap()["cancelled"], true);
    assert!(engine.store.follow_ups(&task).unwrap().is_empty());
    assert!(engine.store.task_memory(&task).unwrap().is_some());
    engine.stop_notifications().await;
}

#[tokio::test]
async fn a_check_cannot_change_its_key_renew_its_lifetime_or_replace_the_schedule() {
    let (_root, mut engine, task) = fixture();
    opt_in(&mut engine, &task);
    let task = enable(&mut engine, &task);
    for (after, key, why) in [
        ("6d", "issue:123", "seven-day lifetime"),
        ("1h", "another", "another key"),
    ] {
        let run = active_run(&mut engine, &task);
        report(&mut engine, &run, HANDOFF).await;
        let mut check = pending(&engine, &task);
        if after == "6d" {
            // The first request is already several days old.
            engine.store.delete_follow_up(&task.id, &check.key).unwrap();
            check.expires_at = Utc::now() + TimeDelta::days(2);
            engine
                .store
                .put_follow_up(&task, &check, Utc::now())
                .unwrap();
        }
        let run = engine.start_check(&task, &check, check.due_at).unwrap();
        let run = working_run(&mut engine, run);
        let result = json!({"outcome":"success", "summary":"inspected", "next_run":{"after":"2h"},
            "follow_up":{"key":key,"reason":"again","after":after}});
        report(&mut engine, &run, &result.to_string()).await;
        assert!(engine.overrides.is_empty());
        assert!(engine.store.follow_ups(&task).unwrap().is_empty());
        let notes = event_reasons(&engine, &run);
        assert!(notes.iter().any(|r| r.contains(why)), "{notes:?}");
        assert!(!notes.iter().any(|r| r == "follow-up resolved"));
    }
}

#[tokio::test]
async fn a_chain_allows_three_checks_and_only_counts_a_finished_check_as_resolved() {
    let (_root, mut engine, task) = fixture();
    let task = enable(&mut engine, &task);
    let parent = active_run(&mut engine, &task);
    report(&mut engine, &parent, HANDOFF).await;
    let expires = pending(&engine, &task).expires_at;
    let mut source = parent.id;
    for attempt in 1..=3 {
        let check = pending(&engine, &task);
        assert_eq!(
            (check.attempt, check.expires_at, &check.source_run),
            (attempt, expires, &source)
        );
        let run = engine.start_check(&task, &check, check.due_at).unwrap();
        let run = working_run(&mut engine, run);
        report(&mut engine, &run, HANDOFF).await;
        assert!(
            !event_reasons(&engine, &run)
                .iter()
                .any(|reason| reason == "follow-up resolved")
        );
        source = run.id;
    }
    assert!(engine.store.follow_ups(&task).unwrap().is_empty());
    let parent = active_run(&mut engine, &task);
    report(&mut engine, &parent, HANDOFF).await;
    let check = pending(&engine, &task);
    let run = engine.start_check(&task, &check, check.due_at).unwrap();
    let run = working_run(&mut engine, run);
    report(
        &mut engine,
        &run,
        r#"{"outcome":"success","summary":"CI is green"}"#,
    )
    .await;
    assert!(
        engine
            .store
            .events(&run.id)
            .unwrap()
            .iter()
            .any(|e| e["data"]["follow_up_resolved"] == true)
    );
    assert!(engine.store.follow_ups(&task).unwrap().is_empty());
}

#[tokio::test]
async fn recovery_keeps_a_due_timer_but_never_replays_a_reserved_check() {
    let (_root, mut engine, task) = fixture();
    let task = enable(&mut engine, &task);
    let parent = active_run(&mut engine, &task);
    report(&mut engine, &parent, HANDOFF).await;
    let check = pending(&engine, &task);
    let mut engine = engine_for(engine.paths.clone(), (*engine.config).clone());
    engine.recover().await.unwrap();
    let late = check.due_at + TimeDelta::hours(1);
    assert_eq!(
        engine.ready_checks(late).unwrap(),
        std::slice::from_ref(&check)
    );
    let mut broken = task.clone();
    broken.timeout_secs = u64::MAX;
    assert!(engine.start_check(&broken, &check, late).is_err());
    assert_eq!(
        pending(&engine, &task),
        check,
        "a failed reservation must roll back"
    );
    let run = engine.start_check(&task, &check, late).unwrap();
    submit_prompt(&mut engine, &run).await;
    let mut restarted = engine_for(engine.paths.clone(), (*engine.config).clone());
    restarted.recover().await.unwrap();
    assert_eq!(
        restarted.store.run_follow_up(&run.id).unwrap().unwrap(),
        check
    );
    assert_eq!(status(&restarted, &run), RunStatus::Interrupted);
    assert!(restarted.store.follow_ups(&task).unwrap().is_empty());
    assert!(restarted.ready_checks(late).unwrap().is_empty());
    assert!(
        restarted
            .store
            .events(&run.id)
            .unwrap()
            .iter()
            .any(|e| e["kind"] == "prompt_submission_intent")
    );
}

#[tokio::test]
async fn low_usage_and_busy_resources_delay_a_check_without_deferring_the_regular_task() {
    let (_root, mut engine, task) = fixture();
    let mut task = enable(&mut engine, &task);
    task.model = Some("anthropic/claude-opus-5-5".into());
    task.resources = vec!["tests".into()];
    let now = Utc::now();
    with_usage(&mut engine, &[&task], 5.0, now + TimeDelta::hours(1));
    limit_resources(&mut engine, 2, &[("tests", 1)]);
    let parent = active_run(&mut engine, &task);
    finish(&mut engine, &parent, RunStatus::Success, "opened PR");
    let mut check = FollowUp {
        task_id: task.id.clone(),
        key: "ci".into(),
        source_run: parent.id.clone(),
        due_at: now - TimeDelta::minutes(2),
        expires_at: now + TimeDelta::hours(1),
        attempt: 1,
        reason: "Check CI".into(),
        reference: None,
    };
    engine.store.put_follow_up(&task, &check, now).unwrap();
    engine.dispatch().await.unwrap();
    assert_eq!(pending(&engine, &task), check);
    assert!(engine.overrides.is_empty());
    engine.usage = None;
    let holder = holding(&mut engine, &task, "holder", &["tests"]);
    let blocker = active_run(&mut engine, &holder);
    engine.dispatch().await.unwrap();
    assert_eq!(pending(&engine, &task), check);
    finish(&mut engine, &blocker, RunStatus::Success, "done");
    let expired = check.expires_at;
    check.key = "docs".into();
    check.expires_at = now - TimeDelta::minutes(1);
    engine.store.put_follow_up(&task, &check, now).unwrap();
    engine.dispatch().await.unwrap();
    let launched = engine.store.blocking(&task.id, None).unwrap().unwrap();
    assert_eq!(launched.status, RunStatus::Starting);
    assert_eq!(
        engine
            .store
            .run_follow_up(&launched.id)
            .unwrap()
            .unwrap()
            .key,
        "ci"
    );
    assert!(engine.store.due_follow_ups(expired).unwrap().is_empty());
    assert!(
        event_reasons(&engine, &parent)
            .iter()
            .any(|s| s == "follow-up expired")
    );
}
