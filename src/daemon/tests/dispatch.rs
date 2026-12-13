use super::*;

fn manual_config(task: &Task) -> String {
    format!(
        r#"[settings.resource_limits]
web = 1
db = 1
[tasks.review]
repo = '{}'
base_branch = 'main'
enabled = false
description = 'Before review'
prompt = 'Private instructions'
preflight = ['private command']
rrule = 'FREQ=DAILY'
dtstart = '2026-01-01T00:00:00'
resources = ['web']
"#,
        task.repo.display()
    )
}

#[tokio::test]
async fn run_now_binds_the_reviewed_work_but_not_display_text_or_live_capacity() {
    let (_root, mut engine, task) = fixture();
    let text = manual_config(&task);
    std::fs::write(&engine.paths.config, &text).unwrap();
    let preview = engine
        .query(Command::RunPreview {
            task_id: task.id.clone(),
        })
        .unwrap();
    for hidden in ["Private instructions", "private command"] {
        assert!(!preview.to_string().contains(hidden));
    }
    let confirm = || Command::RunIfCurrent {
        task_id: task.id.clone(),
        guard: serde_json::from_value(preview["guard"].clone()).unwrap(),
    };
    for (old, new, field) in [
        ("'main'", "'release'", "base_branch"),
        ("Private instructions", "Different work", "prompt"),
        ("private command", "changed command", "preflight"),
        ("['web']", "['db']", "resources"),
    ] {
        std::fs::write(&engine.paths.config, text.replace(old, new)).unwrap();
        let error = engine.command(confirm()).await.unwrap_err();
        let cause = error.downcast_ref::<CommandError>().unwrap();
        assert!(matches!(cause.code, ErrorCode::StateChanged));
        assert!(cause.message.contains(field), "{error:#}");
        assert!(!cause.message.contains(new));
        assert!(engine.store.history(None, 1).unwrap().is_empty());
    }
    let description = text.replace("Before review", "After review");
    std::fs::write(&engine.paths.config, &description).unwrap();
    let other = holding(&mut engine, &task, "other", &[]);
    let holder = active_run(&mut engine, &other);
    let run = engine.command(confirm()).await.unwrap();
    let id = run["id"].as_str().unwrap();
    assert_eq!(run["status"], "queued");
    assert_eq!(
        engine.store.events(id).unwrap()[0]["guard"],
        preview["guard"]
    );
    finish(&mut engine, &holder, RunStatus::Success, "done");
    let fingerprint = engine.config.tasks[&task.id].execution_fingerprint();
    std::fs::write(
        &engine.paths.config,
        description.replace("['web']", "['db']"),
    )
    .unwrap();
    engine.observation_failed = true;
    engine.reload(true).unwrap();
    let saved = engine.record(id).unwrap();
    assert_eq!(saved.status, RunStatus::Cancelled);
    assert!(saved.released && saved.started_at.is_none());
    assert!(saved.summary.unwrap().contains("resources"));
    assert_eq!(
        fingerprint,
        engine.config.tasks[&task.id].execution_fingerprint()
    );
    assert!(!engine.paths.run_dir(id).exists());
    assert!(engine.store.blocking(&task.id, None).unwrap().is_none());
    assert_eq!(
        engine.store.outbox_status(Utc::now()).unwrap()["pending"],
        1
    );
}

#[tokio::test]
async fn dispatch_checks_the_original_snapshot_after_waiting_for_a_resource() {
    let (_root, mut engine, task) = fixture();
    limit_resources(&mut engine, 2, &[("web", 1)]);
    let holder = holding(&mut engine, &task, "holder", &["web"]);
    let held = active_run(&mut engine, &holder);
    let task = holding(&mut engine, &task, "queued", &["web"]);
    let run = engine.enqueue(&task, fixed_time(), true).unwrap();
    engine.dispatch().await.unwrap();
    assert_eq!(status(&engine, &run), RunStatus::Queued);
    finish(&mut engine, &held, RunStatus::Success, "finished");
    let changed = Arc::make_mut(&mut engine.config)
        .tasks
        .get_mut(&task.id)
        .unwrap();
    changed.repo.push("other-repo");
    changed.model = Some("provider/other".to_owned());
    engine.dispatch().await.unwrap();
    let saved = engine.record(&run.id).unwrap();
    assert_eq!(saved.status, RunStatus::Cancelled);
    let message = saved.summary.unwrap();
    assert!(
        message.contains("repo") && message.contains("model"),
        "{message}"
    );
    assert!(engine.workers.is_empty());
    assert!(!engine.paths.run_dir(&run.id).exists());
}

#[tokio::test]
async fn a_description_edit_in_the_queue_still_allows_the_requested_run() {
    let (_root, mut engine, task) = fixture();
    let run = engine.enqueue(&task, fixed_time(), true).unwrap();
    Arc::make_mut(&mut engine.config)
        .tasks
        .get_mut(&task.id)
        .unwrap()
        .description
        .clear();
    engine.dispatch().await.unwrap();
    assert_eq!(status(&engine, &run), RunStatus::Starting);
}

#[test]
fn start_deadline_expires_once_at_the_boundary_and_releases_the_task_without_a_slot() {
    for source in [queue::Source::Scheduled, queue::Source::Rescheduled] {
        let (_root, mut engine, mut task) = fixture();
        task.max_start_delay_secs = Some(1800);
        Arc::make_mut(&mut engine.config)
            .tasks
            .insert(task.id.clone(), task.clone());
        let due = fixed_time();
        let deadline = due + TimeDelta::minutes(30);
        let run = engine.queue(&task, due, source).unwrap();
        engine.observation_failed = true;
        engine.config_error = Some("broken config".into());
        engine
            .tick_at(deadline - TimeDelta::milliseconds(1))
            .unwrap();
        let snapshot = engine.status().unwrap();
        assert_eq!(
            status_run(&snapshot, &run)["start_deadline"],
            json!(deadline)
        );
        assert!(status_run(&snapshot, &run)["deadline"].is_null());
        engine.tick_at(deadline).unwrap();
        engine.tick_at(deadline + TimeDelta::seconds(1)).unwrap();
        let saved = engine.record(&run.id).unwrap();
        assert_eq!(saved.status, RunStatus::Skipped);
        assert_eq!(saved.finished_at, Some(deadline));
        assert!(saved.released && saved.first_started_at.is_none() && saved.deadline.is_none());
        assert!(saved.summary.unwrap().contains("without starting omp"));
        assert!(engine.store.blocking(&task.id, None).unwrap().is_none());
        let events = engine.store.events(&run.id).unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|e| e["kind"] == "start_deadline_exceeded")
                .count(),
            1
        );
    }
}

#[tokio::test]
async fn unlimited_and_manual_requests_wait_without_consuming_execution_timeout() {
    let (_root, mut engine, task) = fixture();
    let mut manual = holding(&mut engine, &task, "manual", &[]);
    manual.max_start_delay_secs = Some(1);
    Arc::make_mut(&mut engine.config)
        .tasks
        .insert(manual.id.clone(), manual.clone());
    let old = Utc::now() - TimeDelta::days(2);
    let regular = engine.enqueue(&task, old, false).unwrap();
    let by_hand = engine.enqueue(&manual, old, true).unwrap();
    engine.tick().unwrap();
    assert!(engine.start_deadline(&regular).is_none());
    assert!(engine.start_deadline(&by_hand).is_none());
    engine.dispatch().await.unwrap();
    for row in [regular, by_hand] {
        let saved = engine.record(&row.id).unwrap();
        assert_eq!(saved.status, RunStatus::Starting);
        assert_eq!(
            saved.deadline.unwrap() - saved.started_at.unwrap(),
            TimeDelta::seconds(row.timeout_secs as i64)
        );
    }
}

#[tokio::test]
async fn read_queries_bypass_a_waiting_writer_but_cancellation_cannot() {
    let (_root, mut engine, task) = fixture();
    let run = engine.enqueue(&task, fixed_time(), false).unwrap();
    let paths = engine.paths.clone();
    let listener = SocketGuard::bind(&paths.socket).unwrap();
    let (writes, mut queued) = mpsc::channel(1);
    let (queries, rx) = mpsc::channel(1);
    engine.query_rx = rx;
    let (stop, stopped) = oneshot::channel();
    let server = tokio::spawn(serve(listener, writes, queries, stopped));
    let cancel = {
        let id = run.id.clone();
        let paths = paths.clone();
        tokio::spawn(async move {
            crate::ipc::call(
                &paths,
                Command::Interrupt {
                    run_id: id,
                    expected: None,
                },
            )
            .await
        })
    };
    let inspect = async {
        let writer = queued.recv().await.unwrap();
        let read = |command| crate::ipc::call(&paths, command);
        assert_eq!(
            read(Command::History {
                task_id: None,
                limit: 1
            })
            .await
            .unwrap()[0]["status"],
            "queued"
        );
        let history = read(Command::HistoryPage(crate::store::history::HistoryQuery {
            limit: 1,
            ..Default::default()
        }))
        .await
        .unwrap();
        assert_eq!(history["runs"][0]["id"], run.id);
        let show = read(Command::ShowPage(crate::store::history::ShowQuery {
            run_id: run.id.clone(),
            ..Default::default()
        }))
        .await
        .unwrap();
        assert_eq!(show["run"]["id"], run.id);
        assert_eq!(
            read(Command::RunState {
                run_id: run.id.clone()
            })
            .await
            .unwrap()["status"],
            "queued"
        );
        assert_eq!(read(Command::LockList).await.unwrap()["locks"], json!([]));
        assert_eq!(read(Command::CleanupList).await.unwrap(), json!([]));
        assert_eq!(
            read(Command::CleanupInspect {
                run_id: run.id.clone()
            })
            .await
            .unwrap()["retryable"],
            false
        );
        assert!(!cancel.is_finished());
        writer
    };
    let writer = tokio::time::timeout(Duration::from_secs(3), engine.during_tern(inspect))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status(&engine, &run), RunStatus::Queued);
    let outcome = engine.command(writer.command).await.unwrap();
    writer.reply.send(Ok(outcome)).unwrap();
    assert_eq!(cancel.await.unwrap().unwrap()["status"], "cancelled");
    stop_serving(server, stop, queued).await;
}
