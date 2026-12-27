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

fn at(day: u32, clock: &str) -> DateTime<Utc> {
    format!("2030-01-{day:02}T{clock}Z").parse().unwrap()
}

fn office_hours() -> Option<crate::windows::ExecutionWindows> {
    serde_json::from_value(json!([{"start": "09:00", "end": "18:00"}])).unwrap()
}

fn watched(command: &str, edit: impl FnOnce(&mut Task)) -> (tempfile::TempDir, Engine, Task) {
    let (root, mut engine, mut task) = detector(command);
    task.timezone = "UTC".into();
    edit(&mut task);
    configure(&mut engine, &task);
    (root, engine, task)
}

fn polling(engine: &Engine, task: &Task, now: DateTime<Utc>) -> Value {
    engine.polling_status(now).unwrap()[&task.id].clone()
}

fn pending_notices(engine: &Engine) -> Value {
    engine.store.outbox_status(Utc::now()).unwrap()["pending"].clone()
}

async fn outcome(rx: &mut mpsc::Receiver<WorkerEvent>) -> (String, Result<ScreenOutcome, String>) {
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    let WorkerEvent::PollFinished { run_id, outcome } = event else {
        panic!("expected poll completion")
    };
    (run_id, outcome)
}

/// Start the due automatic check at `start` and deliver its result at `end`.
async fn check(
    engine: &mut Engine,
    rx: &mut mpsc::Receiver<WorkerEvent>,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) {
    engine.start_due_polls(start).unwrap();
    let (run_id, outcome) = outcome(rx).await;
    engine.finish_poll(&run_id, outcome, end).unwrap();
}

#[tokio::test]
async fn automatic_checks_start_only_inside_a_window_and_never_catch_up() {
    let (_root, mut engine, task) = watched("echo unavailable; exit 2", |task| {
        task.poll_windows = office_hours()
    });
    let (tx, mut rx) = mpsc::channel(8);
    engine.worker_tx = tx;
    let early = at(7, "08:59:59");
    engine.start_due_polls(early).unwrap();
    assert!(engine.screen_workers.is_empty());
    let waiting = polling(&engine, &task, early);
    assert_eq!(waiting["waiting"], "Outside poll window");
    assert_eq!(waiting["next_check_at"], json!(at(7, "09:00:00")));

    // The opening instant is inside; backoff within the window is unchanged.
    check(&mut engine, &mut rx, at(7, "09:00:00"), at(7, "09:00:01")).await;
    let next = |engine: &Engine| engine.polls.states[&task.id].next_check_at;
    assert_eq!(next(&engine), Some(at(7, "09:02:01")));
    assert!(polling(&engine, &task, at(7, "09:01:00"))["waiting"].is_null());

    // A backoff that ends after closing waits for the next opening.
    check(&mut engine, &mut rx, at(7, "17:59:00"), at(7, "17:59:30")).await;
    assert_eq!(next(&engine), Some(at(8, "09:00:00")));

    // The closing instant is outside, even for a check that was already due.
    engine.polls.states.get_mut(&task.id).unwrap().next_check_at = Some(at(7, "17:59:59"));
    let closed = at(7, "18:00:00");
    engine.start_due_polls(closed).unwrap();
    assert!(engine.screen_workers.is_empty());
    let waiting = polling(&engine, &task, closed);
    assert_eq!(waiting["waiting"], "Outside poll window");
    assert_eq!(waiting["next_check_at"], json!(at(8, "09:00:00")));

    // Fifteen closed hours owe one check, not fifteen hours of them.
    let opened = at(8, "09:00:00");
    engine.start_due_polls(opened).unwrap();
    engine.start_due_polls(opened).unwrap();
    assert_eq!(engine.screen_workers.len(), 1);
    let (run_id, result) = outcome(&mut rx).await;
    engine.finish_poll(&run_id, result, opened).unwrap();
    assert!(next(&engine).unwrap() > opened);
    engine.start_due_polls(at(8, "09:00:30")).unwrap();
    assert!(engine.screen_workers.is_empty());
    let stats = engine
        .store
        .poll_stats(at(7, "00:00:00").date_naive())
        .unwrap();
    assert_eq!(stats[&task.id].checks, 3);
}

#[tokio::test]
async fn work_found_after_the_window_closed_counts_for_health_but_is_not_queued() {
    for (finished, queues, next) in [
        (at(7, "17:59:59.999999"), true, at(8, "09:00:00")),
        (at(7, "18:00:00"), false, at(8, "09:00:00")),
        // A later window does not readmit a check from an earlier one.
        (at(8, "09:00:01"), false, at(8, "09:01:01")),
    ] {
        let (_root, mut engine, task) = watched("exit 0", |task| {
            task.poll_windows = office_hours();
            task.timeout_secs = 2 * 86_400;
        });
        let (tx, mut rx) = mpsc::channel(8);
        engine.worker_tx = tx;
        check(&mut engine, &mut rx, at(7, "17:59:59"), finished).await;
        assert_eq!(queued(&engine).len(), usize::from(queues), "{finished}");
        assert_eq!(
            engine.store.history(None, 10).unwrap().len(),
            usize::from(queues)
        );
        assert_eq!(
            std::fs::read_dir(&engine.paths.runs_dir).unwrap().count(),
            usize::from(queues)
        );
        let state = &engine.polls.states[&task.id];
        assert_eq!(state.last_result.as_deref(), Some("work"));
        assert_eq!(state.last_checked_at, Some(finished));
        assert_eq!(state.health.last_conclusive_at, Some(finished));
        assert_eq!(state.health.consecutive_failures, 0);
        assert_eq!(state.next_check_at, Some(next));
    }
}

#[tokio::test]
async fn a_manual_check_ignores_windows_and_leaves_health_alone() {
    let (_root, mut engine, task) = fixture();
    let clock = |hours| (Utc::now() + TimeDelta::hours(hours)).format("%H:%M");
    std::fs::write(
        &engine.paths.config,
        format!(
            "[tasks.review]\nrepo={:?}\nbase_branch='main'\nprompt='task'\nenabled=true\n\
             timezone='UTC'\npoll_interval='1m'\nprobe=['exit 11']\nmax_poll_failures=1\n\
             poll_windows=[{{start='{}',end='{}'}}]\n",
            task.repo,
            clock(2),
            clock(3)
        ),
    )
    .unwrap();
    let (tx, mut rx) = mpsc::channel(8);
    engine.worker_tx = tx;
    let (reply, result) = oneshot::channel();
    engine.check_now(&task.id, reply);
    drain(&mut engine, &mut rx).await;
    assert_eq!(result.await.unwrap().unwrap()["result"], "inconclusive");
    engine.start_due_polls(Utc::now()).unwrap();
    assert!(engine.screen_workers.is_empty());
    let state = &engine.polls.states[&task.id];
    assert!(state.last_checked_at.is_none());
    assert_eq!(state.health, Default::default());
    assert_eq!(pending_notices(&engine), 0);
    let status = polling(&engine, &task, Utc::now());
    assert_eq!(status["waiting"], "Outside poll window");
    assert_eq!(status["health"], "healthy");
}

#[tokio::test]
async fn failed_checks_alert_once_per_incident_and_recovery_discards_the_notice() {
    let (root, mut engine, task) =
        watched("exit $(cat code)", |task| task.max_poll_failures = Some(2));
    let log = tern_state(root.path()).join("notify.log");
    let sent = || std::fs::read_to_string(&log).unwrap_or_default();
    let mut now = at(7, "10:00:00");
    // Run the next check when it falls due and report the task's health.
    async fn step(engine: &mut Engine, task: &Task, now: &mut DateTime<Utc>, code: &str) -> Value {
        std::fs::write(task.repo.join("code"), code).unwrap();
        let (tx, mut rx) = mpsc::channel(8);
        engine.worker_tx = tx;
        *now = engine.polls.states[&task.id]
            .next_check_at
            .unwrap()
            .max(*now + TimeDelta::seconds(1));
        check(engine, &mut rx, *now, *now).await;
        polling(engine, task, *now)
    }

    let first = step(&mut engine, &task, &mut now, "11").await;
    assert_eq!(first["health"], "failing");
    assert_eq!(first["consecutive_failures"], 1);
    assert_eq!(first["consecutive_errors"], 0);
    assert!(first["alert_reason"].is_null());
    assert_eq!(pending_notices(&engine), 0);

    let second = step(&mut engine, &task, &mut now, "2").await;
    assert_eq!(second["health"], "alerting");
    assert_eq!(second["alert_reason"], "consecutive_failures");
    assert_eq!(second["consecutive_failures"], 2);
    assert_eq!(second["consecutive_errors"], 1);
    assert_eq!(pending_notices(&engine), 1);
    let since = engine.polls.states[&task.id].health.alert.unwrap().since;
    assert_eq!(since, now);

    step(&mut engine, &task, &mut now, "2").await;
    assert_eq!(pending_notices(&engine), 1);
    engine.stop_notifications().await;
    assert_eq!(sent().lines().count(), 1, "{}", sent());
    assert!(sent().contains("3 poll checks in a row"), "{}", sent());

    // The same incident continues through further failures and a restart.
    step(&mut engine, &task, &mut now, "11").await;
    let mut engine = engine_for(engine.paths.clone(), (*engine.config).clone());
    engine.recover().await.unwrap();
    engine.start_due_polls(now).unwrap();
    assert!(engine.screen_workers.is_empty());
    let restarted = polling(&engine, &task, now);
    assert_eq!(restarted["health"], "alerting");
    assert_eq!(restarted["consecutive_failures"], 4);
    assert_eq!(
        engine.polls.states[&task.id].health.alert.unwrap().since,
        since
    );
    assert_eq!(pending_notices(&engine), 0);

    let recovered = step(&mut engine, &task, &mut now, "10").await;
    assert_eq!(recovered["health"], "healthy");
    assert!(recovered["alert_reason"].is_null());
    assert_eq!(recovered["consecutive_failures"], 0);
    assert_eq!(recovered["last_conclusive_at"], json!(now));

    // A second incident that ends before its notice is handed off stays silent.
    step(&mut engine, &task, &mut now, "2").await;
    step(&mut engine, &task, &mut now, "11").await;
    assert_eq!(pending_notices(&engine), 1);
    assert_eq!(
        step(&mut engine, &task, &mut now, "0").await["health"],
        "healthy"
    );
    assert_eq!(pending_notices(&engine), 0);
    engine.stop_notifications().await;
    assert_eq!(sent().lines().count(), 1, "{}", sent());
}

#[tokio::test]
async fn unchecked_time_counts_only_eligible_time_and_survives_a_restart() {
    let (root, mut engine, task) = watched("exit 10", |task| {
        task.poll_windows = office_hours();
        task.max_poll_unchecked_secs = Some(600);
    });
    // No slot: every check is owed but none can start.
    Arc::make_mut(&mut engine.config)
        .settings
        .max_preflight_concurrent = 0;
    fn tick(engine: &mut Engine, task: &Task, now: DateTime<Utc>) -> Value {
        engine.start_due_polls(now).unwrap();
        polling(engine, task, now)
    }
    assert_eq!(
        tick(&mut engine, &task, at(7, "17:55:00"))["unchecked_secs"],
        0
    );
    // Five minutes before closing and four after opening; the night is free.
    let morning = tick(&mut engine, &task, at(8, "09:04:00"));
    assert_eq!(morning["unchecked_secs"], 540);
    assert_eq!(morning["waiting"], "Waiting for a preflight slot");

    // A queued or running task is not expected to be checked.
    let run = engine.enqueue(&task, at(8, "09:04:00"), true).unwrap();
    assert_eq!(
        tick(&mut engine, &task, at(8, "09:04:30"))["unchecked_secs"],
        570
    );
    let locked = tick(&mut engine, &task, at(8, "12:00:00"));
    assert_eq!(locked["unchecked_secs"], 570);
    assert_eq!(locked["waiting"], "Task locked");
    finish(&mut engine, &run, RunStatus::NoChanges, "done");
    assert_eq!(
        tick(&mut engine, &task, at(8, "12:00:10"))["unchecked_secs"],
        570
    );

    // Downtime inside a window counts; the boundary second raises the alert.
    let mut engine = engine_for(engine.paths.clone(), (*engine.config).clone());
    engine.recover().await.unwrap();
    let before = tick(&mut engine, &task, at(8, "12:00:39"));
    assert_eq!(before["unchecked_secs"], 599);
    assert_eq!(before["health"], "healthy");
    assert_eq!(pending_notices(&engine), 0);
    let overdue = tick(&mut engine, &task, at(8, "12:00:40"));
    assert_eq!(overdue["unchecked_secs"], 600);
    assert_eq!(overdue["health"], "alerting");
    assert_eq!(overdue["alert_reason"], "unchecked");
    assert!(overdue["last_conclusive_at"].is_null());
    tick(&mut engine, &task, at(8, "12:05:00"));
    let mut engine = engine_for(engine.paths.clone(), (*engine.config).clone());
    engine.recover().await.unwrap();
    assert_eq!(
        tick(&mut engine, &task, at(8, "12:06:00"))["health"],
        "alerting"
    );
    assert_eq!(pending_notices(&engine), 1);

    // A notice still undelivered at closing waits for the next opening.
    for closed in [at(8, "18:00:00"), at(9, "08:59:59")] {
        engine.dispatch_notification(closed).unwrap();
        assert!(engine.notifications.is_empty());
        assert_eq!(pending_notices(&engine), 1);
    }
    engine.dispatch_notification(at(9, "09:00:00")).unwrap();
    let done = engine.notifications.join_next().await.unwrap().unwrap();
    engine.notification_done(done).unwrap();
    assert_eq!(pending_notices(&engine), 0);
    let sent = std::fs::read_to_string(tern_state(root.path()).join("notify.log")).unwrap();
    assert_eq!(sent.lines().count(), 1, "{sent}");
    assert!(sent.contains("no conclusive poll check"), "{sent}");
}

#[tokio::test]
async fn an_overdue_notice_waits_for_the_check_that_started_in_time() {
    for (command, timeout, health, notices) in [
        ("exit 11", 300, "alerting", 1),
        ("exit 10", 300, "healthy", 0),
        ("exit 10", 120, "alerting", 1),
    ] {
        let (_root, mut engine, mut task) = watched(command, |task| {
            task.max_poll_unchecked_secs = Some(120);
            task.timeout_secs = timeout;
        });
        let (tx, mut rx) = mpsc::channel(8);
        engine.worker_tx = tx;
        let start = at(7, "10:00:00");
        engine.start_due_polls(start).unwrap();
        let (run_id, result) = outcome(&mut rx).await;
        let late = start + TimeDelta::seconds(120);
        engine.start_due_polls(late).unwrap();
        let waiting = polling(&engine, &task, late);
        assert_eq!(waiting["unchecked_secs"], 120);
        assert_eq!(waiting["health"], "healthy");
        assert_eq!(pending_notices(&engine), 0);

        engine.finish_poll(&run_id, result, late).unwrap();
        let settled = polling(&engine, &task, late);
        assert_eq!(settled["health"], health, "{command}");
        assert_eq!(pending_notices(&engine), notices, "{command}");

        // Dropping the threshold ends the incident without a new detector.
        task.max_poll_unchecked_secs = None;
        configure(&mut engine, &task);
        engine.dispatch_notification(late).unwrap();
        assert!(
            engine.notifications.is_empty(),
            "threshold removed before delivery"
        );
        engine.start_due_polls(late).unwrap();
        let opted_out = polling(&engine, &task, late);
        assert!(opted_out["unchecked_secs"].is_null());
        assert!(opted_out["alert_reason"].is_null());
        assert_eq!(pending_notices(&engine), 0);
    }
}
