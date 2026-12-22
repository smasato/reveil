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

fn memory_report(decision: &str) -> String {
    json!({"outcome":"success", "summary":"checked", "memory":{"decision":decision}}).to_string()
}

fn reviewed_memory(engine: &Engine, task: &Task) -> MemoryGuard {
    let saved = engine.store.memory_snapshot(task).unwrap().unwrap();
    MemoryGuard {
        source_run: saved.value.source_run,
        revision: saved.revision.unwrap(),
    }
}

fn assert_stale_memory(engine: &Engine, run: &RunRecord) {
    assert!(
        engine.store.events(&run.id).unwrap().iter().any(|event| {
            event["kind"] == "note"
                && event["reason"]
                    .as_str()
                    .is_some_and(|reason| reason.starts_with("memory ignored: "))
                && event["data"] == json!({"memory_ignored":"stale"})
        }),
        "run {} should retain its result and audit why its memory was ignored",
        run.id
    );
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
    assert!(!memory.task_changed);
    assert!(
        engine
            .store
            .task_memory(&edited)
            .unwrap()
            .unwrap()
            .task_changed
    );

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
    let revision = reviewed_memory(&engine, &task).revision;
    let clear = |source: &str| Command::ClearMemory {
        task_id: task.id.clone(),
        expected: Some(MemoryGuard {
            source_run: source.into(),
            revision,
        }),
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
async fn a_clear_cannot_delete_a_later_decision_from_the_same_run() {
    let (_root, mut engine, task) = fixture();
    let run = active_run(&mut engine, &task);
    report(&mut engine, &run, &memory_report("Reviewed")).await;
    let before = reviewed_memory(&engine, &task);
    engine
        .apply_observation(&run.id, native("working"))
        .await
        .unwrap();
    report(&mut engine, &run, &memory_report("New decision")).await;
    let clear = |guard| Command::ClearMemory {
        task_id: task.id.clone(),
        expected: Some(guard),
    };
    let after = reviewed_memory(&engine, &task);
    assert_eq!(before.source_run, after.source_run);
    let stale = engine.command(clear(before)).await.unwrap_err();
    assert!(matches!(
        stale.downcast_ref::<CommandError>().unwrap().code,
        ErrorCode::StateChanged
    ));
    let reader = Store::open_readonly(&engine.paths.database).unwrap();
    assert_eq!(
        reader.task_memory(&task).unwrap().unwrap().memory.decision,
        "New decision"
    );
    assert_eq!(
        engine.command(clear(after.clone())).await.unwrap()["cleared"],
        true
    );
    assert!(reader.task_memory(&task).unwrap().is_none());
    let missing = engine.command(clear(after)).await.unwrap_err();
    assert!(matches!(
        missing.downcast_ref::<CommandError>().unwrap().code,
        ErrorCode::StateChanged
    ));
}

#[tokio::test]
async fn an_older_conversation_cannot_replace_memory_or_suppress_other_handoffs() {
    let (_root, mut engine, task) = fixture();
    let task = enable(&mut engine, &task);
    let old = active_run(&mut engine, &task);
    report(&mut engine, &old, &memory_report("Keep v1")).await;

    // The next run was queued before this revision, but launches after it.
    let mut next = engine.enqueue(&task, fixed_time(), true).unwrap();
    engine
        .apply_observation(&old.id, native("working"))
        .await
        .unwrap();
    report(
        &mut engine,
        &old,
        &memory_report("Keep the verified v1 release"),
    )
    .await;
    let revised = engine.store.task_memory(&task).unwrap().unwrap();
    assert_eq!(revised.memory.decision, "Keep the verified v1 release");
    engine
        .reserve_slot(&mut next, &task, None, Utc::now())
        .unwrap();
    let next = working_run(&mut engine, next);
    report(&mut engine, &next, &memory_report("Use v3 instead")).await;
    let current = engine.store.task_memory(&task).unwrap().unwrap();
    assert_eq!(current.source_run, next.id);
    assert_eq!(current.memory.decision, "Use v3 instead");

    engine
        .apply_observation(&old.id, native("working"))
        .await
        .unwrap();
    let mut stale: Value = serde_json::from_str(HANDOFF).unwrap();
    stale["hold"] = held(1);
    let done = report(&mut engine, &old, &stale.to_string()).await;
    assert_eq!(done.status, RunStatus::NoChanges);
    let retained = engine.store.task_memory(&task).unwrap().unwrap();
    assert_eq!(retained.source_run, next.id);
    assert_eq!(retained.memory, current.memory);
    assert_stale_memory(&engine, &old);
    assert_eq!(pending(&engine, &task).source_run, old.id);
    assert_eq!(engine.store.task_hold(&task).unwrap().unwrap().pr, pr(1));
}

#[tokio::test]
async fn a_memory_clear_fences_preexisting_conversations_across_restart() {
    let (_root, mut engine, task) = fixture();
    let source = active_run(&mut engine, &task);
    report(
        &mut engine,
        &source,
        &memory_report("Keep the original version"),
    )
    .await;
    let reader = active_run(&mut engine, &task);
    report(
        &mut engine,
        &reader,
        r#"{"outcome":"success","summary":"read the saved decision"}"#,
    )
    .await;
    assert_eq!(
        engine
            .command(Command::ClearMemory {
                task_id: task.id.clone(),
                expected: Some(reviewed_memory(&engine, &task)),
            })
            .await
            .unwrap()["cleared"],
        true
    );

    let mut engine = engine_for(engine.paths.clone(), (*engine.config).clone());
    engine.recover().await.unwrap();
    for run in [source, reader] {
        engine
            .apply_observation(&run.id, native("working"))
            .await
            .unwrap();
        let done = report(
            &mut engine,
            &run,
            &memory_report("Restore the old decision"),
        )
        .await;
        assert_eq!(done.status, RunStatus::Success);
        assert!(engine.store.task_memory(&task).unwrap().is_none());
        assert_stale_memory(&engine, &run);
    }

    let next = active_run(&mut engine, &task);
    report(&mut engine, &next, &memory_report("Make a fresh decision")).await;
    assert_eq!(
        engine.store.task_memory(&task).unwrap().unwrap().source_run,
        next.id
    );
}

#[tokio::test]
async fn legacy_v8_memory_keeps_its_event_order_after_upgrade() {
    let (_root, mut engine, task) = fixture();
    let old = active_run(&mut engine, &task);
    report(&mut engine, &old, &memory_report("Use legacy v1")).await;
    let source = active_run(&mut engine, &task);
    report(&mut engine, &source, &memory_report("Use supported v2")).await;
    let saved = engine.store.task_memory(&task).unwrap().unwrap();
    let reader = active_run(&mut engine, &task);
    report(
        &mut engine,
        &reader,
        r#"{"outcome":"success","summary":"read the saved decision"}"#,
    )
    .await;

    let (paths, config) = (engine.paths.clone(), (*engine.config).clone());
    drop(engine);
    rusqlite::Connection::open(&paths.database)
        .unwrap()
        .execute_batch("DROP TABLE task_memory_fences")
        .unwrap();
    let readonly = Store::open_readonly(&paths.database).unwrap();
    assert!(
        readonly
            .memory_snapshot(&task)
            .unwrap()
            .unwrap()
            .revision
            .is_none()
    );
    let legacy = readonly.task_memory(&task).unwrap().unwrap();
    assert_eq!(legacy.source_run, source.id);
    assert_eq!(legacy.memory, saved.memory);
    drop(readonly);

    let mut engine = engine_for(paths, config);
    engine.recover().await.unwrap();
    engine
        .apply_observation(&old.id, native("working"))
        .await
        .unwrap();
    report(&mut engine, &old, &memory_report("Restore legacy v1")).await;
    let retained = engine.store.task_memory(&task).unwrap().unwrap();
    assert_eq!(retained.source_run, source.id);
    assert_eq!(retained.memory, saved.memory);
    assert_stale_memory(&engine, &old);

    engine
        .apply_observation(&reader.id, native("working"))
        .await
        .unwrap();
    report(&mut engine, &reader, &memory_report("Upgrade to v3")).await;
    assert_eq!(
        engine.store.task_memory(&task).unwrap().unwrap().source_run,
        reader.id
    );
}

#[tokio::test]
async fn changing_inputs_cancels_plans_but_keeps_old_and_in_flight_memory() {
    let (_root, mut engine, task) = fixture();
    opt_in(&mut engine, &task);
    let task = enable(&mut engine, &task);
    let first = active_run(&mut engine, &task);
    report(&mut engine, &first, HANDOFF).await;
    assert_eq!(pending(&engine, &task).source_run, first.id);
    let next = active_run(&mut engine, &task);
    let edited = {
        let task = Arc::make_mut(&mut engine.config)
            .tasks
            .get_mut(&task.id)
            .unwrap();
        task.prompt = "Different work".into();
        task.clone()
    };
    engine
        .store
        .reconcile_context(&engine.config.tasks, &engine.task_config_errors)
        .unwrap();
    let kept = engine.store.task_memory(&edited).unwrap().unwrap();
    assert_eq!(kept.source_run, first.id);
    assert!(kept.task_changed);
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
    assert!(
        event_reasons(&engine, &next)
            .iter()
            .any(|reason| reason.starts_with("follow_up ignored: task definition changed"))
    );
    // The run worked with the instructions it launched with, not the edited ones.
    for (definition, changed) in [(&task, false), (&edited, true)] {
        let memory = engine.store.task_memory(definition).unwrap().unwrap();
        assert_eq!(memory.source_run, next.id);
        assert_eq!(memory.task_changed, changed);
        assert!(engine.store.follow_ups(definition).unwrap().is_empty());
    }

    engine
        .apply_observation(&first.id, native("working"))
        .await
        .unwrap();
    let done = report(
        &mut engine,
        &first,
        &memory_report("Restore an older decision"),
    )
    .await;
    assert_eq!(done.status, RunStatus::Success);
    assert_eq!(
        engine
            .store
            .task_memory(&edited)
            .unwrap()
            .unwrap()
            .source_run,
        next.id
    );
    assert_stale_memory(&engine, &first);

    let fresh = active_run(&mut engine, &edited);
    report(
        &mut engine,
        &fresh,
        &memory_report("Use the edited configuration"),
    )
    .await;
    let memory = engine.store.task_memory(&edited).unwrap().unwrap();
    assert_eq!(memory.source_run, fresh.id);
    assert!(!memory.task_changed);

    // A task added again under the same ID starts without the old memory.
    for restored in [None, Some(edited.clone())] {
        let tasks = &mut Arc::make_mut(&mut engine.config).tasks;
        match restored {
            None => drop(tasks.remove(&edited.id)),
            Some(task) => drop(tasks.insert(task.id.clone(), task)),
        }
        engine
            .store
            .reconcile_context(&engine.config.tasks, &engine.task_config_errors)
            .unwrap();
        assert!(engine.store.task_memory(&edited).unwrap().is_none());
    }
    engine
        .apply_observation(&fresh.id, native("working"))
        .await
        .unwrap();
    report(
        &mut engine,
        &fresh,
        &memory_report("Restore the removed task's decision"),
    )
    .await;
    assert!(engine.store.task_memory(&edited).unwrap().is_none());
    assert_stale_memory(&engine, &fresh);
}

#[tokio::test]
async fn a_run_of_a_removed_task_cannot_leave_memory_for_its_replacement() {
    let (_root, mut engine, task) = fixture();
    let old = active_run(&mut engine, &task);
    for restored in [None, Some(task.clone())] {
        let tasks = &mut Arc::make_mut(&mut engine.config).tasks;
        match restored {
            None => drop(tasks.remove(&task.id)),
            Some(task) => drop(tasks.insert(task.id.clone(), task)),
        }
        engine
            .store
            .reconcile_context(&engine.config.tasks, &engine.task_config_errors)
            .unwrap();
    }

    // Nothing had been saved when the task was removed.
    let done = report(&mut engine, &old, &memory_report("Decide for the old task")).await;
    assert_eq!(done.status, RunStatus::Success);
    assert!(engine.store.task_memory(&task).unwrap().is_none());
    assert_stale_memory(&engine, &old);

    let fresh = active_run(&mut engine, &task);
    report(
        &mut engine,
        &fresh,
        &memory_report("Decide for the new task"),
    )
    .await;
    assert_eq!(
        engine.store.task_memory(&task).unwrap().unwrap().source_run,
        fresh.id
    );
}

#[tokio::test]
async fn resuming_keeps_context_until_a_new_outcome_withdraws_it() {
    let (_root, mut engine, task) = fixture();
    let task = enable(&mut engine, &task);
    let run = active_run(&mut engine, &task);
    report(&mut engine, &run, HANDOFF).await;
    let check = pending(&engine, &task);
    let reader = active_run(&mut engine, &task);
    report(
        &mut engine,
        &reader,
        r#"{"outcome":"success","summary":"read the saved decision"}"#,
    )
    .await;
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
    assert_eq!(check_end(&engine, &run), Some(CheckEnd::SourceWithdrawn));
    engine
        .apply_observation(&reader.id, native("working"))
        .await
        .unwrap();
    let done = report(
        &mut engine,
        &reader,
        &memory_report("Restore the withdrawn decision"),
    )
    .await;
    assert_eq!(done.status, RunStatus::Success);
    assert!(engine.store.task_memory(&task).unwrap().is_none());
    assert_stale_memory(&engine, &reader);

    // The producer may correct its own outcome unless the memory was cleared.
    engine
        .apply_observation(&run.id, native("working"))
        .await
        .unwrap();
    report(
        &mut engine,
        &run,
        &memory_report("Confirm a replacement decision"),
    )
    .await;
    assert_eq!(
        engine.store.task_memory(&task).unwrap().unwrap().source_run,
        run.id
    );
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
        .reconcile_context(&engine.config.tasks, &engine.task_config_errors)
        .unwrap();
    assert!(
        engine
            .store
            .due_follow_ups(check.due_at)
            .unwrap()
            .is_empty()
    );
    assert_eq!(check_end(&engine, &first), Some(CheckEnd::TaskDisabled));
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
    let waits = check_status(&engine, check.due_at);
    assert_eq!(waits[0]["wait"]["kind"], "manual_override");
    assert_eq!(waits[0]["wait"]["until"], json!(by_hand.due_at));
    assert_eq!(waits[0]["reason"], check.reason);
    assert_eq!(engine.take_override(&task.id).unwrap().unwrap(), by_hand);
    let human = active_run(&mut engine, &task);
    engine
        .apply_observation(&human.id, native("blocked"))
        .await
        .unwrap();
    assert!(engine.ready_checks(check.due_at).unwrap().is_empty());
    assert_eq!(status(&engine, &human), RunStatus::Attention);
    assert_eq!(pending(&engine, &task), check);
    let waits = check_status(&engine, check.due_at);
    assert_eq!(waits[0]["wait"]["kind"], "task_lock");
    assert_eq!(waits[0]["wait"]["blockers"], json!([human.id]));
    let cancel = Command::CancelFollowUp {
        task_id: task.id.clone(),
        key: check.key,
    };
    assert_eq!(engine.command(cancel).await.unwrap()["cancelled"], true);
    assert!(engine.store.follow_ups(&task).unwrap().is_empty());
    assert_eq!(check_end(&engine, &run), Some(CheckEnd::ManualCancel));
    assert!(engine.store.task_memory(&task).unwrap().is_some());
    engine.stop_notifications().await;
}

#[tokio::test]
async fn cancelling_a_reviewed_follow_up_never_cancels_a_replacement_with_the_same_key() {
    let (_root, mut engine, task) = fixture();
    let task = enable(&mut engine, &task);
    let run = active_run(&mut engine, &task);
    report(&mut engine, &run, HANDOFF).await;

    let read_reservation = |engine: &Engine| {
        Store::open_readonly(&engine.paths.database)
            .unwrap()
            .follow_up_reservations(&task)
            .unwrap()
            .pop()
            .unwrap()
    };
    let shown = read_reservation(&engine);
    let guarded = |reservation| Command::CancelFollowUpIfCurrent {
        task_id: task.id.clone(),
        key: shown.check.key.clone(),
        reservation,
    };

    // The CLI still cancels by key. An identical reservation can then replace
    // it while the dashboard's confirmation is open.
    let legacy = Command::CancelFollowUp {
        task_id: task.id.clone(),
        key: shown.check.key.clone(),
    };
    assert_eq!(engine.command(legacy).await.unwrap()["cancelled"], true);
    engine
        .store
        .put_follow_up(&task, &shown.check, Utc::now())
        .unwrap();
    let stale = engine
        .command(guarded(shown.reservation.unwrap()))
        .await
        .unwrap_err();
    assert!(matches!(
        stale.downcast_ref::<CommandError>().unwrap().code,
        ErrorCode::StateChanged
    ));
    assert_eq!(pending(&engine, &task), shown.check);

    let current = read_reservation(&engine);
    assert_eq!(
        engine
            .command(guarded(current.reservation.unwrap()))
            .await
            .unwrap()["cancelled"],
        true
    );
    assert!(engine.store.follow_ups(&task).unwrap().is_empty());
    let case = engine.store.follow_timeline(&run.id, Utc::now()).unwrap();
    let [first, second] = case.members[0].checks.as_slice() else {
        panic!("both cancellations should be in the audit")
    };
    assert_eq!(
        first.ended.map(|(end, _)| end),
        Some(CheckEnd::ManualCancel)
    );
    assert_eq!(
        second.ended.map(|(end, _)| end),
        Some(CheckEnd::ManualCancel)
    );
    assert_ne!(first.reservation, second.reservation);
    engine.stop_notifications().await;
}

#[tokio::test]
async fn a_pending_follow_up_in_an_old_store_can_be_reviewed_then_cancelled_after_upgrade() {
    let (_root, mut engine, task) = fixture();
    let task = enable(&mut engine, &task);
    let run = active_run(&mut engine, &task);
    report(&mut engine, &run, HANDOFF).await;
    let database = &engine.paths.database;
    let legacy = rusqlite::Connection::open(database).unwrap();
    legacy
        .execute_batch(
            "DROP TRIGGER follow_up_reservation;
             ALTER TABLE follow_ups DROP COLUMN reservation;
             ALTER TABLE follow_ups DROP COLUMN expiry_warned;
             UPDATE events SET data=json_remove(data, '$.data.reservation')
             WHERE reason='follow-up scheduled';",
        )
        .unwrap();
    drop(legacy);

    let existing = pending(&engine, &task);
    let readonly = Store::open_readonly(database).unwrap();
    let shown = readonly
        .follow_up_reservations(&task)
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(shown.check, existing);
    assert!(shown.reservation.is_none());
    drop(readonly);

    let mut upgraded = Store::open(database).unwrap();
    let shown = upgraded
        .follow_up_reservations(&task)
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(shown.check, existing);
    upgraded
        .cancel_follow_up(
            &task,
            &existing.key,
            &shown.reservation.unwrap(),
            Utc::now(),
        )
        .unwrap();
    assert!(upgraded.follow_ups(&task).unwrap().is_empty());
    let case = upgraded.follow_timeline(&run.id, Utc::now()).unwrap();
    assert_eq!(
        case.members[0].checks[0].ended.map(|(end, _)| end),
        Some(CheckEnd::ManualCancel)
    );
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
    task.max_start_delay_secs = Some(1);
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
    assert_eq!(check_status(&engine, now)[0]["wait"]["kind"], "usage");
    engine.usage = None;
    let holder = holding(&mut engine, &task, "holder", &["tests"]);
    let blocker = active_run(&mut engine, &holder);
    engine.dispatch().await.unwrap();
    assert_eq!(pending(&engine, &task), check);
    let waits = check_status(&engine, now);
    assert_eq!(waits[0]["wait"]["kind"], "resource");
    assert_eq!(waits[0]["wait"]["resource"], "tests");
    assert_eq!(waits[0]["wait"]["blockers"], json!([blocker.id]));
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

use crate::store::follow_timeline::CheckEnd;

fn check_end(engine: &Engine, source: &RunRecord) -> Option<CheckEnd> {
    engine
        .store
        .follow_timeline(&source.id, Utc::now())
        .unwrap()
        .members[0]
        .checks
        .last()
        .and_then(|check| check.ended.map(|(end, _)| end))
}

fn check_request(
    task: &Task,
    source: &RunRecord,
    due_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
) -> FollowUp {
    FollowUp {
        task_id: task.id.clone(),
        key: "ci".into(),
        source_run: source.id.clone(),
        reason: "Confirm the release".into(),
        reference: Some("https://example.test/private-release".into()),
        due_at,
        expires_at,
        attempt: 1,
    }
}

fn check_status(engine: &Engine, at: DateTime<Utc>) -> Value {
    engine
        .check_status(at, &engine.store.tracked().unwrap())
        .unwrap()
}

fn check_notice(engine: &Engine) -> Option<crate::store::outbox::Pending> {
    engine
        .store
        .due_notice(Utc::now() + TimeDelta::minutes(1))
        .unwrap()
}

#[test]
fn ordinary_queue_projects_its_slot_and_resource_before_a_due_check() {
    let (_root, mut engine, task) = fixture();
    let task = enable(&mut engine, &task);
    let task = holding(&mut engine, &task, &task.id, &["tests"]);
    let ordinary = holding(&mut engine, &task, "ordinary", &["tests"]);
    let source = active_run(&mut engine, &task);
    finish(
        &mut engine,
        &source,
        RunStatus::Success,
        "requested a check",
    );
    let now = fixed_time();
    let due = check_request(&task, &source, now, now + TimeDelta::hours(2));
    let future = FollowUp {
        key: "docs".into(),
        due_at: now + TimeDelta::minutes(30),
        expires_at: now + TimeDelta::hours(1),
        ..due.clone()
    };
    assert!(engine.store.put_follow_up(&task, &future, now).unwrap());
    assert!(engine.store.put_follow_up(&task, &due, now).unwrap());
    let queued = engine.enqueue(&ordinary, now, false).unwrap();

    limit_resources(&mut engine, 1, &[("tests", 1)]);
    let waits = check_status(&engine, now);
    assert_eq!(waits[0]["key"], "docs");
    assert_eq!(waits[0]["wait"]["kind"], "scheduled");
    assert_eq!(waits[1]["key"], "ci");
    assert_eq!(waits[1]["remaining_seconds"], 7200);
    assert_eq!(waits[1]["wait"]["kind"], "global");
    assert_eq!(waits[1]["wait"]["blockers"], json!([queued.id]));

    limit_resources(&mut engine, 2, &[("tests", 1)]);
    let waits = check_status(&engine, now);
    assert_eq!(waits[1]["wait"]["kind"], "resource");
    assert_eq!(waits[1]["wait"]["blockers"], json!([queued.id]));
    finish(&mut engine, &queued, RunStatus::Cancelled, "queue cleared");
    assert_eq!(check_status(&engine, now)[1]["wait"]["kind"], "ready");

    Arc::make_mut(&mut engine.config)
        .tasks
        .get_mut(&task.id)
        .unwrap()
        .budget = Some(Budget {
        daily_usd: Some(10.0),
        weekly_usd: None,
    });
    engine.budgets = budget::Tracker::new(&engine.config);
    assert_eq!(check_status(&engine, now)[1]["wait"]["kind"], "budget");
    assert!(engine.ready_checks(now).unwrap().is_empty());
}

#[test]
fn a_blocked_due_check_warns_once_at_24_hours_and_expires_once_across_restarts() {
    let (_root, mut engine, task) = fixture();
    let task = enable(&mut engine, &task);
    let source = active_run(&mut engine, &task);
    finish(
        &mut engine,
        &source,
        RunStatus::Success,
        "requested a check",
    );
    let expires = fixed_time() + TimeDelta::days(1);
    let until = expires - TimeDelta::hours(24);
    let first = check_request(&task, &source, until - TimeDelta::minutes(1), expires);
    assert!(
        engine
            .store
            .put_follow_up(&task, &first, first.due_at)
            .unwrap()
    );
    let future = FollowUp {
        key: "docs".into(),
        due_at: until + TimeDelta::hours(1),
        ..first.clone()
    };
    assert!(
        engine
            .store
            .put_follow_up(&task, &future, first.due_at)
            .unwrap()
    );
    engine.config_error = Some("invalid settings".into());

    engine
        .refresh_checks(until - TimeDelta::seconds(1))
        .unwrap();
    assert!(check_notice(&engine).is_none());
    engine.refresh_checks(until).unwrap();
    let warning = check_notice(&engine).unwrap();
    assert!(matches!(&warning.notice, Notice::FollowUp { expired: false, key, .. } if key == "ci"));
    assert_eq!(check_status(&engine, until)[1]["wait"]["kind"], "scheduled");
    let serialized = serde_json::to_string(&warning.notice).unwrap();
    assert!(!serialized.contains(&first.reason));
    assert!(!serialized.contains(first.reference.as_deref().unwrap()));
    engine.store.finish_notice(&warning, Ok(()), until).unwrap();
    // Cancelling the untouched future check keeps the expiry observation
    // isolated to the reservation whose warning already went out.
    assert!(
        engine
            .store
            .cancel_follow_up_by_key(&task.id, &future.key, until)
            .unwrap()
    );

    let mut engine = engine_for(engine.paths.clone(), (*engine.config).clone());
    engine.config_error = Some("invalid settings".into());
    engine.refresh_checks(until).unwrap();
    assert!(check_notice(&engine).is_none());
    engine.refresh_checks(expires).unwrap();
    let expired = check_notice(&engine).unwrap();
    assert!(matches!(&expired.notice, Notice::FollowUp { expired: true, key, .. } if key == "ci"));
    engine
        .store
        .finish_notice(&expired, Ok(()), expires)
        .unwrap();
    let mut engine = engine_for(engine.paths.clone(), (*engine.config).clone());
    engine.refresh_checks(expires).unwrap();
    assert!(check_notice(&engine).is_none());
    let case = engine.store.follow_timeline(&source.id, expires).unwrap();
    assert!(case.members[0].checks.iter().any(|check| {
        check.request.key == "ci" && check.ended == Some((CheckEnd::Expired, expires))
    }));
}

#[tokio::test]
async fn a_failed_launch_probe_warns_even_without_a_session_to_observe() {
    let (root, mut engine, task) = fixture();
    let task = enable(&mut engine, &task);
    let source = active_run(&mut engine, &task);
    finish(
        &mut engine,
        &source,
        RunStatus::Success,
        "requested a check",
    );
    let now = Utc::now();
    let check = check_request(&task, &source, now, now + TimeDelta::hours(1));
    engine.store.put_follow_up(&task, &check, now).unwrap();
    let down = tern_state(root.path()).join("down");
    std::fs::write(&down, "").unwrap();

    engine.tick().unwrap();
    engine.dispatch().await.unwrap();
    engine.store.cancel_notice(&Notice::TernWait).unwrap();
    let warning = check_notice(&engine).unwrap();
    assert!(matches!(
        warning.notice,
        Notice::FollowUp { expired: false, .. }
    ));
    engine.observe_all().await.unwrap();
    engine.tick().unwrap();
    assert_eq!(check_status(&engine, Utc::now())[0]["wait"]["kind"], "tern");
    assert_eq!(check_notice(&engine).unwrap().id, warning.id);

    std::fs::remove_file(down).unwrap();
    engine.dispatch().await.unwrap();
    assert!(!engine.backend_uncertain());
    assert!(check_notice(&engine).is_none());
    assert!(engine.store.follow_ups(&task).unwrap().is_empty());
    assert_eq!(engine.workers.len(), 1);
}

#[test]
fn an_unblocked_or_launched_check_cancels_its_warning_without_touching_a_replacement() {
    let (_root, mut engine, task) = fixture();
    let task = enable(&mut engine, &task);
    let source = active_run(&mut engine, &task);
    finish(
        &mut engine,
        &source,
        RunStatus::Success,
        "requested a check",
    );
    let now = fixed_time();
    let check = check_request(&task, &source, now, now + TimeDelta::hours(1));
    assert!(engine.store.put_follow_up(&task, &check, now).unwrap());

    engine.observing_since = Some(now);
    engine.refresh_checks(now).unwrap();
    assert_eq!(check_status(&engine, now)[0]["wait"]["kind"], "observing");
    assert!(check_notice(&engine).is_none());
    engine.observing_since = None;
    engine.observation_failed = true;
    engine.refresh_checks(now).unwrap();
    let stale = check_notice(&engine).unwrap();
    assert_eq!(check_status(&engine, now)[0]["wait"]["kind"], "tern");
    engine.observation_failed = false;
    engine.refresh_checks(now).unwrap();
    assert!(check_notice(&engine).is_none());

    engine.observation_failed = true;
    engine.refresh_checks(now).unwrap();
    assert!(check_notice(&engine).is_none());
    assert!(
        engine
            .store
            .cancel_follow_up_by_key(&task.id, &check.key, now)
            .unwrap()
    );
    assert!(engine.store.put_follow_up(&task, &check, now).unwrap());
    engine.refresh_checks(now).unwrap();
    let replacement = check_notice(&engine).unwrap();
    let id = |notice: &Notice| match notice {
        Notice::FollowUp { reservation, .. } => reservation.clone(),
        _ => panic!("expected a follow-up notice"),
    };
    assert_ne!(id(&stale.notice), id(&replacement.notice));
    assert!(
        engine
            .follow_up_warning(&id(&stale.notice), now)
            .unwrap()
            .is_none()
    );
    engine.store.finish_notice(&stale, Ok(()), now).unwrap();
    assert_eq!(check_notice(&engine).unwrap().id, replacement.id);

    engine.observation_failed = false;
    let launched = engine.start_check(&task, &check, now).unwrap();
    assert!(check_notice(&engine).is_none());
    let case = engine.store.follow_timeline(&launched.id, now).unwrap();
    assert_eq!(case.members.len(), 2);
    let [ended] = case.members[0].checks.as_slice() else {
        panic!("only the cancelled reservation should be shown as ended")
    };
    assert_eq!(ended.ended, Some((CheckEnd::ManualCancel, now)));
    assert_eq!(case.members[1].id, launched.id);
}

#[test]
fn superseding_an_expired_reservation_clears_its_retry_but_keeps_the_expiry_in_history() {
    for replace in [false, true] {
        let (_root, mut engine, task) = fixture();
        let task = enable(&mut engine, &task);
        let source = active_run(&mut engine, &task);
        finish(
            &mut engine,
            &source,
            RunStatus::Success,
            "requested a check",
        );
        let now = fixed_time();
        let check = check_request(&task, &source, now - TimeDelta::hours(1), now);
        assert!(
            engine
                .store
                .put_follow_up(&task, &check, check.due_at)
                .unwrap()
        );
        engine.refresh_checks(now).unwrap();
        let notice = check_notice(&engine).unwrap();
        assert!(matches!(
            &notice.notice,
            Notice::FollowUp { expired: true, .. }
        ));

        if replace {
            let current = FollowUp {
                due_at: now + TimeDelta::minutes(15),
                expires_at: now + TimeDelta::hours(1),
                ..check
            };
            assert!(engine.store.put_follow_up(&task, &current, now).unwrap());
        } else {
            Arc::make_mut(&mut engine.config)
                .tasks
                .get_mut(&task.id)
                .unwrap()
                .prompt
                .push_str(" changed");
            engine
                .store
                .reconcile_context(&engine.config.tasks, &engine.task_config_errors)
                .unwrap();
        }
        assert!(check_notice(&engine).is_none());
        let case = engine.store.follow_timeline(&source.id, now).unwrap();
        assert_eq!(
            case.members[0].checks[0].ended,
            Some((CheckEnd::Expired, now))
        );
    }
}

#[test]
fn reloading_a_valid_definition_records_the_specific_reason_for_removing_its_check() {
    for end in [
        CheckEnd::TaskChanged,
        CheckEnd::FollowUpsDisabled,
        CheckEnd::TaskRemoved,
    ] {
        let (_root, mut engine, task) = fixture();
        let task = enable(&mut engine, &task);
        let source = active_run(&mut engine, &task);
        finish(
            &mut engine,
            &source,
            RunStatus::Success,
            "requested a check",
        );
        let now = Utc::now();
        let check = check_request(
            &task,
            &source,
            now + TimeDelta::hours(1),
            now + TimeDelta::hours(2),
        );
        assert!(engine.store.put_follow_up(&task, &check, now).unwrap());
        let tasks = &mut Arc::make_mut(&mut engine.config).tasks;
        match end {
            CheckEnd::TaskChanged => tasks.get_mut(&task.id).unwrap().prompt.push_str(" changed"),
            CheckEnd::FollowUpsDisabled => tasks.get_mut(&task.id).unwrap().follow_up = false,
            CheckEnd::TaskRemoved => {
                tasks.remove(&task.id);
            }
            _ => unreachable!(),
        }
        engine
            .store
            .reconcile_context(&engine.config.tasks, &engine.task_config_errors)
            .unwrap();
        assert_eq!(check_end(&engine, &source), Some(end));
    }
}

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

fn pr(number: u32) -> String {
    format!("https://github.com/OWNER/REPO/pull/{number}")
}

/// The `hold` of a report that leaves pull request `number` to a later run.
fn held(number: u32) -> Value {
    json!({"pr": pr(number), "head": SHA, "reason": "Release PR #9 is open"})
}

/// A report whose only optional field is `hold`.
fn hold_report(outcome: &str, hold: Value) -> String {
    json!({"outcome": outcome, "summary": "checked the pull request", "hold": hold}).to_string()
}

#[tokio::test]
async fn a_hold_outlives_restarts_and_prompt_edits_until_a_run_reports_it_resolved() {
    let (_root, mut engine, task) = fixture();
    let first = active_run(&mut engine, &task);
    let mut body: Value = serde_json::from_str(HANDOFF).unwrap();
    body["hold"] = json!({
        "pr": pr(1), "head": SHA.to_uppercase(), "reason": "Release PR #9 is open"
    });
    let done = report(&mut engine, &first, &body.to_string()).await;
    let saved = Some(TaskHold {
        pr: pr(1),
        head: SHA.into(),
        reason: "Release PR #9 is open".into(),
        source_run: first.id.clone(),
        updated_at: done.finished_at.unwrap(),
    });

    let mut engine = engine_for(engine.paths.clone(), (*engine.config).clone());
    engine.recover().await.unwrap();
    assert_eq!(engine.store.task_hold(&task).unwrap(), saved);
    // An edited prompt ends neither the hold nor the memory.
    let task = {
        let task = Arc::make_mut(&mut engine.config)
            .tasks
            .get_mut(&task.id)
            .unwrap();
        task.prompt = "Different work".into();
        task.clone()
    };
    engine
        .store
        .reconcile_context(&engine.config.tasks, &engine.task_config_errors)
        .unwrap();
    assert!(
        engine
            .store
            .task_memory(&task)
            .unwrap()
            .unwrap()
            .task_changed
    );

    // Neither silence, another pull request's name nor a bad field ends it.
    for (hold, why) in [
        (Value::Null, None),
        (json!({"resolved": pr(2)}), Some("the task holds")),
        (
            json!({"pr": pr(2), "head": &SHA[..12], "reason": "Wait"}),
            Some("hold.head"),
        ),
    ] {
        let run = active_run(&mut engine, &task);
        let done = report(&mut engine, &run, &hold_report("success", hold)).await;
        assert_eq!(done.status, RunStatus::Success);
        assert_eq!(engine.store.task_hold(&task).unwrap(), saved);
        let ignored = event_reasons(&engine, &run)
            .into_iter()
            .find(|note| note.starts_with("hold ignored: "));
        assert_eq!(ignored.is_some(), why.is_some(), "{ignored:?}");
        assert!(
            ignored
                .zip(why)
                .is_none_or(|(note, why)| note.contains(why))
        );
    }

    let last = active_run(&mut engine, &task);
    report(
        &mut engine,
        &last,
        &hold_report("success", json!({"resolved": pr(1)})),
    )
    .await;
    assert!(engine.store.task_hold(&task).unwrap().is_none());
    assert!(
        engine
            .store
            .events(&last.id)
            .unwrap()
            .iter()
            .any(|event| event["data"]["hold_resolved"] == pr(1))
    );

    // A resolution is also newer information than the first run saw.
    engine
        .apply_observation(&first.id, native("working"))
        .await
        .unwrap();
    report(&mut engine, &first, &hold_report("success", held(1))).await;
    assert!(engine.store.task_hold(&task).unwrap().is_none());
    assert!(
        event_reasons(&engine, &first)
            .iter()
            .any(|reason| reason.contains("already withdrew or resolved"))
    );

    // Only a successful outcome may leave something to later runs.
    let failed = active_run(&mut engine, &task);
    let done = report(&mut engine, &failed, &hold_report("failed", held(3))).await;
    assert_eq!(done.status, RunStatus::Failed);
    assert!(engine.store.task_hold(&task).unwrap().is_none());
    assert!(
        event_reasons(&engine, &failed)
            .iter()
            .any(|note| note.starts_with("hold ignored: only success"))
    );
    engine.stop_notifications().await;
}

#[tokio::test]
async fn a_resumed_older_run_can_neither_replace_nor_end_a_newer_hold() {
    let (_root, mut engine, task) = fixture();
    let old = active_run(&mut engine, &task);
    report(&mut engine, &old, &hold_report("success", held(1))).await;
    // The next run was shown the first hold, so it may replace it.
    let new = active_run(&mut engine, &task);
    report(&mut engine, &new, &hold_report("success", held(2))).await;
    let current = engine.store.task_hold(&task).unwrap();
    assert_eq!(
        current
            .as_ref()
            .map(|hold| (hold.pr.as_str(), &hold.source_run)),
        Some((pr(2).as_str(), &new.id))
    );

    let stale = [
        json!({"pr": pr(1), "head": SHA, "reason": "Still waiting for the release"}),
        json!({"resolved": pr(2)}),
    ];
    for (seen, hold) in stale.into_iter().enumerate() {
        engine
            .apply_observation(&old.id, native("working"))
            .await
            .unwrap();
        let done = report(&mut engine, &old, &hold_report("success", hold)).await;
        assert_eq!(done.status, RunStatus::Success);
        assert_eq!(engine.store.task_hold(&task).unwrap(), current);
        let refusals = event_reasons(&engine, &old)
            .iter()
            .filter(|note| note.starts_with("hold ignored: ") && note.contains(&new.id))
            .count();
        assert_eq!(refusals, seen + 1);
    }

    // Withdrawing the older run's success takes back only what that run left.
    engine
        .apply_observation(&old.id, native("working"))
        .await
        .unwrap();
    report(
        &mut engine,
        &old,
        r#"{"outcome":"failed","summary":"gave up"}"#,
    )
    .await;
    assert_eq!(engine.store.task_hold(&task).unwrap(), current);
    // The run that recorded the hold vouches for it until its own outcome falls.
    engine
        .apply_observation(&new.id, native("working"))
        .await
        .unwrap();
    assert_eq!(engine.store.task_hold(&task).unwrap(), current);
    report(
        &mut engine,
        &new,
        r#"{"outcome":"failed","summary":"the pull request was closed"}"#,
    )
    .await;
    assert!(engine.store.task_hold(&task).unwrap().is_none());
    engine.stop_notifications().await;
}

#[tokio::test]
async fn a_store_from_before_holds_reads_as_holding_nothing_until_a_daemon_opens_it() {
    let (_root, mut engine, task) = fixture();
    let run = active_run(&mut engine, &task);
    report(&mut engine, &run, &hold_report("success", held(1))).await;
    let (paths, config) = (engine.paths.clone(), (*engine.config).clone());
    drop(engine);
    rusqlite::Connection::open(&paths.database)
        .unwrap()
        .execute_batch("DROP TABLE task_holds")
        .unwrap();

    let reader = Store::open_readonly(&paths.database).unwrap();
    assert!(reader.task_hold(&task).unwrap().is_none());
    assert!(
        reader
            .context_loss(&task, None, Utc::now())
            .unwrap()
            .held_pr
            .is_none()
    );
    drop(reader);

    // The first daemon that knows holds adds their table to the same store.
    let mut engine = engine_for(paths, config);
    let next = active_run(&mut engine, &task);
    report(&mut engine, &next, &hold_report("success", held(2))).await;
    assert_eq!(
        engine.store.task_hold(&task).unwrap().unwrap().source_run,
        next.id
    );
}
