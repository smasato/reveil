use super::*;

fn detector(command: &str) -> (tempfile::TempDir, Engine, Task) {
    let (root, mut engine, mut task) = fixture();
    task.poll_interval_secs = Some(60);
    task.probe = vec![command.to_owned()];
    task.rrule.clear();
    task.dtstart.clear();
    configure(&mut engine, &task);
    (root, engine, task)
}

fn configure(engine: &mut Engine, task: &Task) {
    Arc::make_mut(&mut engine.config)
        .tasks
        .insert(task.id.clone(), task.clone());
    engine.reconcile_polls(Utc::now()).unwrap();
}

pub(super) async fn drain(engine: &mut Engine, rx: &mut mpsc::Receiver<WorkerEvent>) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !engine.screen_workers.is_empty() || !engine.workers.is_empty() {
            engine.worker_event(rx.recv().await.unwrap()).await.unwrap();
        }
    })
    .await
    .unwrap();
}

async fn poll(engine: &mut Engine) {
    let (tx, mut rx) = mpsc::channel(8);
    engine.worker_tx = tx;
    engine.start_due_polls(Utc::now()).unwrap();
    drain(engine, &mut rx).await;
}

#[tokio::test]
async fn empty_inconclusive_and_failed_checks_leave_no_runs_and_survive_restart() {
    for (command, expected, delay) in [
        ("exit 10", "empty", 60),
        ("echo '[]' > \"$REVEIL_CANDIDATES\"", "empty", 60),
        ("exit 11", "inconclusive", 60),
        ("echo bad > \"$REVEIL_CANDIDATES\"", "inconclusive", 60),
        ("echo unavailable; exit 2", "error", 120),
    ] {
        let (_root, mut engine, task) = detector(command);
        poll(&mut engine).await;
        let status = engine.status().unwrap();
        let state = &status["polling"][&task.id];
        assert_eq!(state["last_result"], expected, "{state}");
        assert_eq!(status["occupied_preflight_slots"], 0);
        assert!(engine.store.history(None, 10).unwrap().is_empty());
        assert_eq!(
            std::fs::read_dir(&engine.paths.runs_dir).unwrap().count(),
            0
        );
        let last = &engine.polls.states[&task.id];
        let next = last.next_check_at.unwrap();
        assert_eq!(
            next - last.last_checked_at.unwrap(),
            TimeDelta::seconds(delay)
        );
        let mut restarted = engine_for(engine.paths.clone(), (*engine.config).clone());
        restarted.recover().await.unwrap();
        restarted
            .start_due_polls(next - TimeDelta::seconds(1))
            .unwrap();
        assert!(restarted.screen_workers.is_empty());
        assert_eq!(
            restarted.status().unwrap()["polling"][&task.id]["last_result"],
            expected
        );
        assert!(restarted.store.history(None, 10).unwrap().is_empty());
    }
}

#[tokio::test]
async fn overdue_checks_back_off_once_and_ignore_late_positive_results() {
    let (_root, mut engine, task) = detector("exit 0");
    let (tx, mut rx) = mpsc::channel(8);
    engine.worker_tx = tx;
    let mut now = Utc::now();
    for seconds in [120, 240, 480, 960, 1920, 3600, 3600] {
        engine.start_due_polls(now).unwrap();
        let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let WorkerEvent::PollFinished { run_id, outcome } = event else {
            panic!("expected poll completion")
        };
        assert!(matches!(outcome, Ok(ScreenOutcome::Passed(_))));
        let late = now + TimeDelta::seconds(task.timeout_secs as i64);
        engine.finish_poll(&run_id, outcome, late).unwrap();
        let state = &engine.polls.states[&task.id];
        assert_eq!(state.last_result.as_deref(), Some("error"));
        assert!(state.last_error.as_deref().unwrap().contains("deadline"));
        now = late + TimeDelta::seconds(seconds);
        assert_eq!(state.next_check_at, Some(now));
        engine
            .finish_poll(&run_id, Err("late delivery".into()), late)
            .unwrap();
    }
    let stats = engine.store.poll_stats(Utc::now().date_naive()).unwrap();
    assert_eq!(stats[&task.id].checks, 7);
    assert_eq!(stats[&task.id].work, 0);
    assert!(engine.store.history(None, 10).unwrap().is_empty());
}

#[tokio::test]
async fn an_inconclusive_probe_stops_before_fetch_and_empty_candidates_need_no_resources() {
    let (_root, mut engine, mut task) = detector("exit 11");
    task.sources = vec!["src".into()];
    configure(&mut engine, &task);
    poll(&mut engine).await;
    assert_eq!(
        engine.polls.states[&task.id].last_result.as_deref(),
        Some("inconclusive")
    );
    task.sources.clear();
    task.probe = vec!["echo '[]' > \"$REVEIL_CANDIDATES\"".into()];
    task.resources = vec!["device".into()];
    task.preflight = vec!["exit 0".into()];
    limit_resources(&mut engine, 1, &[("device", 1)]);
    configure(&mut engine, &task);
    poll(&mut engine).await;
    assert_eq!(
        engine.polls.states[&task.id].last_result.as_deref(),
        Some("empty")
    );
    assert!(engine.store.history(None, 10).unwrap().is_empty());
}

#[tokio::test]
async fn one_detection_hands_off_without_repeating_the_probe_or_bypassing_resources() {
    let (_root, mut engine, mut task) = detector("echo $REVEIL_TRIGGER >> passes");
    limit_resources(&mut engine, 1, &[("device", 1)]);
    task.resources = vec!["device".into()];
    task.preflight = vec!["echo $REVEIL_TRIGGER > acquired; exit 10".into()];
    configure(&mut engine, &task);
    let holder = holding(&mut engine, &task, "holder", &["device"]);
    let held = active_run(&mut engine, &holder);
    let (tx, mut rx) = mpsc::channel(8);
    engine.worker_tx = tx;
    engine.start_due_polls(Utc::now()).unwrap();
    engine.start_due_polls(Utc::now()).unwrap();
    assert_eq!(engine.status().unwrap()["occupied_preflight_slots"], 1);
    assert!(queued(&engine).is_empty());
    drain(&mut engine, &mut rx).await;
    let run = queued(&engine).pop().unwrap();
    assert!(run.polled && !run.manual && !run.rescheduled);
    assert_eq!(
        engine.store.events(&run.id).unwrap()[0]["kind"],
        "poll_queued"
    );
    engine.dispatch().await.unwrap();
    assert_eq!(engine.record(&run.id).unwrap().status, RunStatus::Queued);
    assert!(!task.repo.join("acquired").exists());
    finish(&mut engine, &held, RunStatus::Success, "released");
    engine.dispatch().await.unwrap();
    drain(&mut engine, &mut rx).await;
    assert_eq!(engine.record(&run.id).unwrap().status, RunStatus::NoChanges);
    assert_eq!(
        std::fs::read_to_string(task.repo.join("passes")).unwrap(),
        "poll\n"
    );
    assert_eq!(
        std::fs::read_to_string(task.repo.join("acquired")).unwrap(),
        "poll\n"
    );
}

#[tokio::test]
async fn preflight_only_poll_starts_a_bounded_loop_and_restarts_the_interval_at_completion() {
    let (_root, mut engine, mut task) = detector("test \"$REVEIL_TRIGGER\" = poll");
    task.preflight = std::mem::take(&mut task.probe);
    task.loop_limit = LoopLimit::Count(2u32.try_into().unwrap());
    configure(&mut engine, &task);
    poll(&mut engine).await;
    let mut first = queued(&engine).pop().unwrap();
    assert!(first.polled);
    assert_eq!(first.loop_state.as_ref().unwrap().iteration, 1);
    engine
        .reserve_slot(&mut first, &task, None, Utc::now())
        .unwrap();
    let first = working_run(&mut engine, first);
    report(
        &mut engine,
        &first,
        r#"{"outcome":"success","summary":"one"}"#,
    )
    .await;
    let mut last = queued(&engine).pop().unwrap();
    assert!(!last.polled && last.is_loop_continuation());
    assert_eq!(
        last.loop_state.as_ref().unwrap().parent_run.as_ref(),
        Some(&first.id)
    );
    engine
        .reserve_slot(&mut last, &task, None, Utc::now())
        .unwrap();
    let last = working_run(&mut engine, last);
    let done = report(
        &mut engine,
        &last,
        r#"{"outcome":"success","summary":"two"}"#,
    )
    .await;
    assert!(queued(&engine).is_empty());
    let next = engine.polls.states[&task.id].next_check_at.unwrap();
    assert_eq!(
        next.timestamp_micros(),
        (done.finished_at.unwrap() + TimeDelta::minutes(1)).timestamp_micros()
    );
    assert!(engine.overrides.is_empty());
}

#[tokio::test]
async fn unchanged_preflight_key_does_not_queue_again() {
    let (_root, mut engine, task) = detector("echo same > \"$REVEIL_PREFLIGHT_KEY\"");
    let run = scheduled_start(&mut engine, &task);
    report_key(&mut engine, &run, "same").await;
    finish(&mut engine, &run, RunStatus::NoChanges, "already checked");
    poll(&mut engine).await;
    assert_eq!(
        engine.status().unwrap()["polling"][&task.id]["last_result"],
        "empty"
    );
    assert_eq!(engine.store.history(None, 10).unwrap().len(), 1);
}

#[tokio::test]
async fn scheduled_and_manual_runs_supersede_a_concurrent_poll_even_if_the_lock_is_released() {
    for manual in [false, true] {
        let (_root, mut engine, mut task) = detector("exit 0");
        recurring_from(&mut task, Utc::now() + TimeDelta::days(1), "FREQ=DAILY");
        configure(&mut engine, &task);
        let (tx, mut rx) = mpsc::channel(8);
        engine.worker_tx = tx;
        engine.start_due_polls(Utc::now()).unwrap();
        assert_eq!(engine.running_screenings(), 1);
        let run = engine.enqueue(&task, Utc::now(), manual).unwrap();
        finish(&mut engine, &run, RunStatus::NoChanges, "done");
        drain(&mut engine, &mut rx).await;
        assert!(queued(&engine).is_empty());
        assert_eq!(engine.store.history(None, 10).unwrap().len(), 1);
    }
}

#[tokio::test]
async fn an_override_does_not_delay_detection_and_low_quota_never_replaces_it() {
    let (_root, mut engine, mut task) = detector("exit 0");
    recurring_from(&mut task, Utc::now() + TimeDelta::days(1), "FREQ=DAILY");
    task.model = Some("anthropic/claude-opus-5-5".into());
    configure(&mut engine, &task);
    let due = Utc::now() + TimeDelta::days(2);
    engine.set_override(human_override(&task, due)).unwrap();
    poll(&mut engine).await;
    let run = queued(&engine).pop().unwrap();
    assert!(run.polled);
    with_usage(&mut engine, &[&task], 10., Utc::now() + TimeDelta::hours(1));
    engine.dispatch().await.unwrap();
    assert_eq!(engine.record(&run.id).unwrap().status, RunStatus::Skipped);
    assert_eq!(engine.overrides[&task.id].due_at, due);
    assert_eq!(engine.next_due[&task.id], Some(due));
}

#[tokio::test]
async fn editing_the_detector_invalidates_running_and_queued_detections() {
    for queued_first in [false, true] {
        let (_root, mut engine, mut task) = detector("exit 0");
        let (tx, mut rx) = mpsc::channel(8);
        engine.worker_tx = tx;
        engine.start_due_polls(Utc::now()).unwrap();
        if queued_first {
            drain(&mut engine, &mut rx).await;
            assert_eq!(queued(&engine).len(), 1);
        }
        task.probe = vec!["exit 10".into()];
        configure(&mut engine, &task);
        drain(&mut engine, &mut rx).await;
        assert!(queued(&engine).is_empty());
        assert!(engine.polls.states[&task.id].last_checked_at.is_none());
    }
}

#[tokio::test]
async fn a_simultaneous_occurrence_wins_and_removing_the_schedule_retires_it() {
    let (_root, mut engine, mut task) = detector("exit 0");
    let due = recurring_from(&mut task, Utc::now(), "FREQ=DAILY");
    configure(&mut engine, &task);
    engine.next_due.insert(task.id.clone(), Some(due));
    engine
        .store
        .set_cursor(&task.id, due - TimeDelta::seconds(1))
        .unwrap();
    engine.last_tick = due - TimeDelta::seconds(1);
    engine.start_due_polls(Utc::now()).unwrap();
    assert!(engine.screen_workers.is_empty());
    engine.tick_at(due).unwrap();
    engine.start_due_polls(Utc::now()).unwrap();
    assert!(engine.screen_workers.is_empty());
    let scheduled = queued(&engine).pop().unwrap();
    assert!(!scheduled.polled);
    std::fs::write(&engine.paths.config, format!("[tasks.review]\nrepo={:?}\nbase_branch='main'\nprompt='task'\nenabled=true\npoll_interval='1m'\nprobe=['exit 10']\n", task.repo)).unwrap();
    engine.reload_checked().unwrap();
    assert_eq!(
        engine.record(&scheduled.id).unwrap().status,
        RunStatus::Cancelled
    );
    assert!(queued(&engine).is_empty());
}

#[test]
fn repairing_an_invalid_task_as_poll_only_retires_waiting_occurrences() {
    for rescheduled in [false, true] {
        let (_root, mut engine, task) = fixture();
        let config = format!(
            "[tasks.review]\nrepo={:?}\nbase_branch='main'\nprompt='task'\nenabled=true\npoll_interval='1m'\nprobe=['exit 10']\n",
            task.repo
        );
        engine
            .fire(&task, Utc::now(), Utc::now(), rescheduled)
            .unwrap();
        let run = queued(&engine).pop().unwrap();
        std::fs::write(
            &engine.paths.config,
            config.replace("prompt='task'", "prompt=42"),
        )
        .unwrap();
        engine.reload(true).unwrap();
        assert!(engine.task_config_errors.contains_key(&task.id));
        assert_eq!(status(&engine, &run), RunStatus::Queued);

        std::fs::write(&engine.paths.config, config).unwrap();
        engine.reload_checked().unwrap();
        assert_eq!(status(&engine, &run), RunStatus::Cancelled);
        assert!(engine.store.blocking(&task.id, None).unwrap().is_none());
    }
}

#[tokio::test]
async fn dispatch_rechecks_the_schedule_without_mutating_a_status_projection() {
    let (_root, mut engine, task, due) = near_pull();
    with_usage(&mut engine, &[&task], 60.0, due);
    engine.next_due.insert(task.id.clone(), Some(due));
    engine.pull_forward(Utc::now()).unwrap();
    let early = queued(&engine).pop().unwrap();
    let mut edited = task.clone();
    edited.poll_interval_secs = Some(60);
    edited.rrule.clear();
    edited.dtstart.clear();
    configure(&mut engine, &edited);

    let events = event_reasons(&engine, &early);
    engine.status().unwrap();
    assert_eq!(event_reasons(&engine, &early), events);
    assert_eq!(status(&engine, &early), RunStatus::Queued);
    engine.dispatch().await.unwrap();
    assert_eq!(status(&engine, &early), RunStatus::Cancelled);
    assert!(engine.workers.is_empty());
}

#[tokio::test]
async fn a_restart_preserves_a_poll_only_loop_without_recording_another_detection() {
    let (_root, mut engine, mut task) = detector("exit 0");
    task.loop_limit = LoopLimit::Count(2u32.try_into().unwrap());
    configure(&mut engine, &task);
    let since = Utc::now().date_naive();
    poll(&mut engine).await;
    let mut first = queued(&engine).pop().unwrap();
    engine
        .reserve_slot(&mut first, &task, None, Utc::now())
        .unwrap();

    let mut restarted = engine_for(engine.paths.clone(), (*engine.config).clone());
    restarted.recover().await.unwrap();
    let mut next = continued(&restarted, &first);
    assert!(next.polled && !next.rescheduled);
    assert_eq!(next.loop_state.as_ref().unwrap().iteration, 1);
    assert_eq!(
        restarted.store.events(&next.id).unwrap()[0]["kind"],
        "poll_queued"
    );
    restarted
        .reserve_slot(&mut next, &task, None, Utc::now())
        .unwrap();
    let next = working_run(&mut restarted, next);
    report(
        &mut restarted,
        &next,
        r#"{"outcome":"success","summary":"one"}"#,
    )
    .await;
    let mut child = queued(&restarted).pop().unwrap();
    restarted
        .reserve_slot(&mut child, &task, None, Utc::now())
        .unwrap();

    let mut again = engine_for(restarted.paths.clone(), (*restarted.config).clone());
    again.recover().await.unwrap();
    again.recheck_automatic_queue(Utc::now()).unwrap();
    let runs = queued(&again);
    assert_eq!(runs.len(), 1);
    let last = &runs[0];
    assert_ne!(last.id, child.id);
    assert!(!last.polled && last.is_loop_continuation());
    let state = last.loop_state.as_ref().unwrap();
    assert_eq!(state.iteration, 2);
    assert_eq!(state.limit, task.loop_limit);
    assert_eq!(state.parent_run.as_ref(), Some(&next.id));
    assert!(matches!(
        again
            .admission(last, &again.config, None, Utc::now())
            .unwrap(),
        Admission::Start(_)
    ));
    let totals = again.store.poll_stats(since).unwrap()[&task.id];
    assert_eq!((totals.checks, totals.work, totals.launches), (1, 1, 1));
}

#[tokio::test]
async fn a_restart_keeps_a_reviewed_manual_run_when_the_task_is_disabled() {
    let (_root, mut engine, mut task) = detector("exit 0");
    let mut run = engine.enqueue(&task, Utc::now(), true).unwrap();
    engine
        .reserve_slot(&mut run, &task, None, Utc::now())
        .unwrap();
    task.enabled = false;
    let mut config = (*engine.config).clone();
    config.tasks.insert(task.id.clone(), task);
    let mut restarted = engine_for(engine.paths.clone(), config);
    restarted.recover().await.unwrap();
    restarted.recheck_automatic_queue(Utc::now()).unwrap();
    let next = continued(&restarted, &run);
    assert!(next.manual);
    assert_eq!(
        restarted.store.manual_guard(&next.id).unwrap(),
        engine.store.manual_guard(&run.id).unwrap()
    );
    assert!(matches!(
        restarted
            .admission(&next, &restarted.config, None, Utc::now())
            .unwrap(),
        Admission::Start(_)
    ));
}

#[tokio::test]
async fn restart_does_not_requeue_an_unsubmitted_launch_after_its_trigger_was_removed() {
    for source in [
        queue::Source::Scheduled,
        queue::Source::Rescheduled,
        queue::Source::PulledForward {
            surplus: usage::Surplus {
                key: "anthropic/5h".into(),
                remaining: 60.25,
                resets_at: Utc::now() + TimeDelta::minutes(30),
            },
            target: Utc::now() + TimeDelta::hours(1),
        },
        queue::Source::Poll,
    ] {
        let (_root, mut engine, mut task) = fixture();
        task.poll_interval_secs = Some(60);
        task.probe = vec!["exit 10".into()];
        let mut run = engine.queue(&task, fixed_time(), source).unwrap();
        begin_segment(&mut run, Utc::now()).unwrap();
        engine.persist(&mut run, "test setup started").unwrap();

        if run.polled {
            task.poll_interval_secs = None;
        } else {
            task.rrule.clear();
            task.dtstart.clear();
        }
        let mut config = (*engine.config).clone();
        config.tasks.insert(task.id.clone(), task);
        let mut restarted = engine_for(engine.paths.clone(), config);
        restarted.recover().await.unwrap();
        let old = restarted.record(&run.id).unwrap();
        assert_eq!(old.status, RunStatus::Cancelled);
        assert!(old.released);
        assert!(queued(&restarted).is_empty());
        assert_eq!(restarted.store.history(None, 10).unwrap().len(), 1);
    }
}

#[tokio::test]
async fn an_agent_cannot_schedule_a_poll_only_task() {
    let (_root, mut engine, mut task) = detector("exit 0");
    task.reschedule = Some(Reschedule {
        min_secs: 60,
        max_secs: 3600,
    });
    configure(&mut engine, &task);
    let run = active_run(&mut engine, &task);
    let done = report(
        &mut engine,
        &run,
        r#"{"outcome":"success","summary":"one","next_run":{"after":"30m","reason":"again"}}"#,
    )
    .await;
    assert_eq!(done.status, RunStatus::Success);
    assert!(engine.overrides.is_empty());
    assert!(engine.store.overrides().unwrap().is_empty());
}

#[tokio::test]
async fn check_now_reports_work_without_promoting_and_poll_only_clears_override() {
    let (_root, mut engine, task) = fixture();
    let due = Utc::now() + TimeDelta::days(1);
    engine.set_override(human_override(&task, due)).unwrap();
    std::fs::write(&engine.paths.config, format!("[tasks.review]\nrepo={:?}\nbase_branch='main'\nprompt='task'\nenabled=true\npoll_interval='1m'\nprobe=['exit 0']\nreschedule=true\n", task.repo)).unwrap();
    let (tx, mut rx) = mpsc::channel(8);
    engine.worker_tx = tx;
    let (reply, result) = oneshot::channel();
    engine.check_now(&task.id, reply);
    drain(&mut engine, &mut rx).await;
    assert_eq!(result.await.unwrap().unwrap()["result"], "work");
    assert!(engine.store.history(None, 10).unwrap().is_empty());
    assert!(engine.polls.states[&task.id].last_checked_at.is_none());
    assert!(engine.store.overrides().unwrap().is_empty());
    assert_eq!(engine.next_due[&task.id], None);
    assert!(
        engine
            .preview_reschedule(&task.id, Some(due), Utc::now)
            .is_err()
    );
    assert!(engine.reschedule(&task.id, Some(due), None).is_err());
    assert!(engine.preview_reschedule(&task.id, None, Utc::now).is_err());
    assert!(engine.reschedule(&task.id, None, None).is_err());
    assert!(engine.overrides.is_empty());
}
