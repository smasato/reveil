use super::*;

const SUCCESS: &str = r#"{"outcome":"success","summary":"processed one item"}"#;

fn looping(limit: LoopLimit) -> (tempfile::TempDir, Engine, Task) {
    let (root, mut engine, mut task) = fixture();
    task.loop_limit = limit;
    Arc::make_mut(&mut engine.config)
        .tasks
        .insert(task.id.clone(), task.clone());
    (root, engine, task)
}

fn start(engine: &mut Engine, task: &Task, mut run: RunRecord) -> RunRecord {
    engine
        .reserve_slot(&mut run, task, None, Utc::now())
        .unwrap();
    working_run(engine, run)
}

fn scheduled(engine: &mut Engine, task: &Task) -> RunRecord {
    let run = engine.enqueue(task, Utc::now(), false).unwrap();
    start(engine, task, run)
}

fn only_queued(engine: &Engine) -> RunRecord {
    let mut queue = queued(engine);
    assert_eq!(queue.len(), 1, "{queue:?}");
    queue.pop().unwrap()
}

#[tokio::test]
async fn each_success_joins_the_tail_once_and_the_limit_includes_the_occurrence() {
    let (_root, mut engine, task) = looping(LoopLimit::Count(3u32.try_into().unwrap()));
    let due = Utc::now();
    let next = due + TimeDelta::days(1);
    engine.store.set_cursor(&task.id, due).unwrap();
    engine.next_due.insert(task.id.clone(), Some(next));
    engine.fire(&task, due, due, false).unwrap();
    let first = only_queued(&engine);
    let first = start(&mut engine, &task, first);
    let mut other = task.clone();
    other.id = "other".into();
    let waiting = engine.enqueue(&other, Utc::now(), true).unwrap();
    let first = report(&mut engine, &first, SUCCESS).await;
    assert_eq!(first.status, RunStatus::Success);
    let queue = queued(&engine);
    assert_eq!(queue.len(), 2);
    assert_eq!(queue[0].id, waiting.id);
    let second = &queue[1];
    assert_ne!(second.id, first.id);
    assert!(!second.manual && !second.rescheduled);
    assert_eq!(
        second.loop_state.as_ref().unwrap().parent_run.as_ref(),
        Some(&first.id)
    );
    assert_eq!(
        engine.store.events(&second.id).unwrap()[0]["kind"],
        "loop_queued"
    );
    assert_eq!(engine.next_due[&task.id], Some(next));
    assert_eq!(
        engine
            .store
            .cursor(&task.id)
            .unwrap()
            .unwrap()
            .timestamp_micros(),
        due.timestamp_micros()
    );
    let second = start(&mut engine, &task, second.clone());
    report(&mut engine, &second, SUCCESS).await;
    let third = queued(&engine).pop().unwrap();
    assert_eq!(third.loop_state.as_ref().unwrap().iteration, 3);
    let third = start(&mut engine, &task, third);
    report(&mut engine, &third, SUCCESS).await;
    // A duplicate effect must not restart the chain even after the task unlocks.
    engine.continue_loop(&first).unwrap();
    assert_eq!(only_queued(&engine).id, waiting.id);
    assert_eq!(engine.store.history(Some(&task.id), 10).unwrap().len(), 3);
}

#[tokio::test]
async fn unlimited_repeats_until_no_changes_and_retries_keep_the_same_number() {
    let (_root, mut engine, task) = looping(LoopLimit::Unlimited);
    let mut current = scheduled(&mut engine, &task);
    for iteration in 2..=5 {
        report(&mut engine, &current, SUCCESS).await;
        let mut next = only_queued(&engine);
        if iteration == 2 {
            engine
                .reserve_slot(&mut next, &task, None, Utc::now())
                .unwrap();
            engine
                .launch_again(&mut next, "interrupted before launch")
                .unwrap();
            let replacement = only_queued(&engine);
            assert_ne!(next.id, replacement.id);
            next = replacement;
        }
        let state = next.loop_state.as_ref().unwrap();
        assert_eq!(state.iteration, iteration);
        assert_eq!(state.parent_run.as_ref(), Some(&current.id));
        current = start(&mut engine, &task, next);
    }
    let done = report(
        &mut engine,
        &current,
        r#"{"outcome":"no_changes","summary":"all done"}"#,
    )
    .await;
    assert_eq!(done.status, RunStatus::NoChanges);
    assert!(queued(&engine).is_empty());
}

#[tokio::test]
async fn failures_attention_interruptions_and_empty_preflight_do_not_continue() {
    for (outcome, status) in [
        ("failed", RunStatus::Failed),
        ("needs_attention", RunStatus::Attention),
    ] {
        let (_root, mut engine, task) = looping(LoopLimit::Unlimited);
        let first = scheduled(&mut engine, &task);
        let done = report(
            &mut engine,
            &first,
            &json!({"outcome":outcome,"summary":"stop"}).to_string(),
        )
        .await;
        assert_eq!(done.status, status);
        assert!(queued(&engine).is_empty());
    }
    let (_root, mut engine, task) = looping(LoopLimit::Unlimited);
    let run = scheduled_start(&mut engine, &task);
    engine
        .worker_event(WorkerEvent::Preflight {
            run_id: run.id.clone(),
            stop: crate::preflight::Stop::NothingToDo("empty".into()),
        })
        .await
        .unwrap();
    assert_eq!(engine.record(&run.id).unwrap().status, RunStatus::NoChanges);
    assert!(queued(&engine).is_empty());
    let first = scheduled(&mut engine, &task);
    report(&mut engine, &first, SUCCESS).await;
    let waiting = only_queued(&engine);
    let cancelled = engine.interrupt_run(waiting, false).await.unwrap();
    assert_eq!(cancelled.status, RunStatus::Cancelled);
    assert!(queued(&engine).is_empty());
}

#[tokio::test]
async fn only_regular_occurrences_and_explicit_manual_loops_repeat() {
    let (_root, mut engine, mut task) = looping(LoopLimit::Unlimited);
    let manual = active_run(&mut engine, &task);
    report(&mut engine, &manual, SUCCESS).await;
    assert!(queued(&engine).is_empty());
    engine.fire(&task, Utc::now(), Utc::now(), true).unwrap();
    let moved = only_queued(&engine);
    let moved = start(&mut engine, &task, moved);
    report(&mut engine, &moved, SUCCESS).await;
    assert!(queued(&engine).is_empty());
    task.follow_up = true;
    Arc::make_mut(&mut engine.config)
        .tasks
        .insert(task.id.clone(), task.clone());
    let check = FollowUp {
        task_id: task.id.clone(),
        key: "ci".into(),
        reason: "Check CI".into(),
        reference: None,
        due_at: Utc::now(),
        expires_at: Utc::now() + TimeDelta::days(1),
        source_run: moved.id,
        attempt: 1,
    };
    engine
        .store
        .put_follow_up(&task, &check, Utc::now())
        .unwrap();
    let extra = engine.start_check(&task, &check, Utc::now()).unwrap();
    let extra = working_run(&mut engine, extra);
    report(&mut engine, &extra, SUCCESS).await;
    assert!(queued(&engine).is_empty());
    task.model = Some("anthropic/claude-opus-5-5".into());
    let now = Utc::now();
    with_usage(&mut engine, &[&task], 60.0, now + TimeDelta::minutes(90));
    engine
        .next_due
        .insert(task.id.clone(), Some(now + TimeDelta::hours(3)));
    engine.pull_forward(now).unwrap();
    let early = only_queued(&engine);
    let early = start(&mut engine, &task, early);
    report(&mut engine, &early, SUCCESS).await;
    assert!(queued(&engine).is_empty());

    std::fs::write(&engine.paths.config, format!("[settings]\nworker_id='mini'\n[tasks.review]\nrepo={:?}\nbase_branch='main'\nprompt='process'\nenabled=true\nloop_limit=2\nrrule='FREQ=DAILY'\ndtstart='2026-10-01T08:00:04'\n", task.repo)).unwrap();
    let value = engine
        .command(Command::RunLoop {
            task_id: task.id.clone(),
            guard: None,
            worker: Some("mini".into()),
            key: None,
            choice: ModelSettings {
                model: Some("provider/once".into()),
                thinking: None,
            },
        })
        .await
        .unwrap();
    let task = engine.config.tasks[&task.id].clone();
    let first = engine.record(value["id"].as_str().unwrap()).unwrap();
    assert!(first.manual && engine.manual_change(&first, &task).unwrap().is_none());
    let first = start(&mut engine, &task, first);
    report(&mut engine, &first, SUCCESS).await;
    let second = only_queued(&engine);
    assert!(!second.manual && second.requested_worker.is_none());
    assert!(engine.store.manual_settings(&second.id).unwrap().is_none());
    let second = start(&mut engine, &task, second);
    report(&mut engine, &second, SUCCESS).await;
    assert!(queued(&engine).is_empty());
}

#[tokio::test]
async fn an_explicit_next_time_wins_before_and_after_the_report() {
    let (_root, mut engine, task) = looping(LoopLimit::Unlimited);
    let task = opt_in(&mut engine, &task);
    let first = scheduled(&mut engine, &task);
    let done = report(
        &mut engine,
        &first,
        r#"{"outcome":"success","summary":"waiting","next_run":{"after":"2h"}}"#,
    )
    .await;
    assert!(queued(&engine).is_empty());
    assert_eq!(
        engine.next_due[&task.id],
        Some(done.finished_at.unwrap() + TimeDelta::hours(2))
    );
    for before in [true, false] {
        let (_root, mut engine, task) = looping(LoopLimit::Unlimited);
        let first = scheduled(&mut engine, &task);
        let due = Utc::now() + TimeDelta::days(2);
        if before {
            engine.set_override(human_override(&task, due)).unwrap();
        }
        report(&mut engine, &first, SUCCESS).await;
        if !before {
            let child = only_queued(&engine);
            engine.set_override(human_override(&task, due)).unwrap();
            assert_eq!(
                engine.record(&child.id).unwrap().status,
                RunStatus::Cancelled
            );
        }
        assert!(queued(&engine).is_empty());
        assert_eq!(engine.next_due[&task.id], Some(due));
    }
}

fn started_an_hour_ago(rule: &str) -> (tempfile::TempDir, Engine, Task, RunRecord) {
    let (root, mut engine, mut task) = looping(LoopLimit::Unlimited);
    let start = Utc::now() - TimeDelta::hours(1);
    task.timezone = "UTC".into();
    task.dtstart = start.format("%Y-%m-%dT%H:%M:%S").to_string();
    task.rrule = rule.into();
    Arc::make_mut(&mut engine.config)
        .tasks
        .insert(task.id.clone(), task.clone());
    engine.store.set_cursor(&task.id, start).unwrap();
    let mut run = engine.enqueue(&task, start, false).unwrap();
    run.created_at = start;
    engine.reserve_slot(&mut run, &task, None, start).unwrap();
    let run = working_run(&mut engine, run);
    (root, engine, task, run)
}

#[tokio::test]
async fn a_skipped_manual_override_ends_the_running_loop_before_the_next_regular_tick() {
    let (_root, mut engine, task, run) = started_an_hour_ago("FREQ=DAILY");
    let due = run.created_at + TimeDelta::minutes(30);
    engine.set_override(human_override(&task, due)).unwrap();
    engine.last_tick = due - TimeDelta::seconds(1);
    engine.tick_at(due).unwrap();
    assert!(engine.overrides.is_empty());
    assert!(
        engine
            .store
            .history(Some(&task.id), 2)
            .unwrap()
            .iter()
            .any(|r| r.rescheduled && r.status == RunStatus::Skipped)
    );
    let next = schedule::next_after(&task, due).unwrap();
    assert!(next.is_some_and(|at| at > Utc::now()));
    assert_eq!(
        report(&mut engine, &run, SUCCESS).await.status,
        RunStatus::Success
    );
    assert!(queued(&engine).is_empty());
    assert_eq!(engine.next_due[&task.id], next);
}

#[tokio::test]
async fn recovery_continues_a_success_unless_an_occurrence_was_missed() {
    for (rule, rescheduled, missed) in [
        ("FREQ=DAILY;COUNT=2", false, false),
        ("FREQ=MINUTELY;INTERVAL=30;COUNT=2", false, true),
        ("FREQ=DAILY;COUNT=2", true, true),
    ] {
        let (root, mut engine, task, mut run) = started_an_hour_ago(rule);
        run.target = Some(tern_tab(&engine, root.path(), &run, 1, &[]));
        engine
            .persist(&mut run, "agent running before restart")
            .unwrap();
        std::fs::write(&run.result_path, SUCCESS).unwrap();
        if rescheduled {
            engine
                .set_override(human_override(
                    &task,
                    run.created_at + TimeDelta::minutes(30),
                ))
                .unwrap();
        }

        let mut restarted = engine_for(engine.paths.clone(), (*engine.config).clone());
        restarted.recover().await.unwrap();
        assert_eq!(
            restarted.record(&run.id).unwrap().status,
            RunStatus::Success
        );
        if missed {
            assert!(queued(&restarted).is_empty());
            assert!(
                restarted
                    .store
                    .history(Some(&task.id), 10)
                    .unwrap()
                    .iter()
                    .any(|r| r.status == RunStatus::Missed && r.rescheduled == rescheduled)
            );
        } else {
            let child = only_queued(&restarted);
            assert_eq!(child.loop_state.unwrap().parent_run, Some(run.id));
        }
    }
}

#[tokio::test]
async fn a_regular_tick_supersedes_a_waiting_iteration_and_starts_a_new_count() {
    let (_root, mut engine, task) = looping(LoopLimit::Unlimited);
    let first = scheduled(&mut engine, &task);
    report(&mut engine, &first, SUCCESS).await;
    let waiting = only_queued(&engine);
    let due = Utc::now();
    engine.fire(&task, due, due, false).unwrap();
    let occurrence = only_queued(&engine);
    assert_eq!(
        engine.record(&waiting.id).unwrap().status,
        RunStatus::Cancelled
    );
    assert_eq!(occurrence.loop_state.as_ref().unwrap().iteration, 1);
    assert_eq!(
        occurrence.scheduled_at.timestamp_micros(),
        due.timestamp_micros()
    );
    let running = start(&mut engine, &task, occurrence);
    engine.next_due.insert(task.id.clone(), Some(due));
    report(&mut engine, &running, SUCCESS).await;
    assert!(queued(&engine).is_empty());
}

#[tokio::test]
async fn editing_the_limit_or_disabling_the_task_stops_an_existing_loop() {
    for change in [
        "enabled=true\nloop_limit=1",
        "enabled=true\nloop_limit=2",
        "enabled=false\nloop_limit='unlimited'",
    ] {
        let (_root, mut engine, task) = looping(LoopLimit::Unlimited);
        let first = scheduled(&mut engine, &task);
        report(&mut engine, &first, SUCCESS).await;
        let waiting = only_queued(&engine);
        std::fs::write(&engine.paths.config, format!("[tasks.review]\nrepo={:?}\nbase_branch='main'\nprompt='process'\nrrule='FREQ=DAILY'\ndtstart='2026-10-01T08:00:04'\n{change}\n", task.repo)).unwrap();
        engine.reload_checked().unwrap();
        assert_eq!(
            engine.record(&waiting.id).unwrap().status,
            RunStatus::Cancelled
        );
        assert!(queued(&engine).is_empty());
    }
    let (_root, mut engine, task) = fixture();
    let first = scheduled(&mut engine, &task);
    Arc::make_mut(&mut engine.config)
        .tasks
        .get_mut(&task.id)
        .unwrap()
        .loop_limit = LoopLimit::Unlimited;
    report(&mut engine, &first, SUCCESS).await;
    assert!(
        queued(&engine).is_empty(),
        "changing the limit must not opt an old run in"
    );
}

#[tokio::test]
async fn low_quota_drops_the_iteration_without_moving_the_schedule() {
    let (_root, mut engine, mut task) = looping(LoopLimit::Unlimited);
    task.model = Some("anthropic/claude-opus-5-5".into());
    let next = Utc::now() + TimeDelta::days(1);
    with_usage(
        &mut engine,
        &[&task],
        10.0,
        Utc::now() + TimeDelta::hours(1),
    );
    engine.next_due.insert(task.id.clone(), Some(next));
    let run = scheduled(&mut engine, &task);
    report(&mut engine, &run, SUCCESS).await;
    let child = only_queued(&engine);
    engine.dispatch().await.unwrap();
    assert_eq!(engine.record(&child.id).unwrap().status, RunStatus::Skipped);
    assert!(engine.overrides.is_empty());
    assert_eq!(engine.next_due[&task.id], Some(next));
}
