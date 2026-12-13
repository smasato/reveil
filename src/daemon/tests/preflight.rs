use super::*;

/// Change the fixture's task in the engine's configuration.
fn configure(engine: &mut Engine, task: &Task, change: impl FnOnce(&mut Task)) -> Task {
    let task = Arc::make_mut(&mut engine.config)
        .tasks
        .get_mut(&task.id)
        .unwrap();
    change(task);
    task.clone()
}

/// The fixture over a real repository. A launch that its checks do not stop
/// fetches the base and then fails at the stand-in `wt`.
fn repository() -> (tempfile::TempDir, Engine, Task) {
    let (root, mut engine, task) = fixture();
    worktree::tests::repo_with_origin(root.path());
    engine.tools = Tools {
        wt: "/usr/bin/false".into(),
        ..Tools::default()
    };
    (root, engine, task)
}

/// Launch `run` and handle what its worker reports until it is done.
async fn drive(engine: &mut Engine, run: &RunRecord, check: Option<FollowUp>) -> RunRecord {
    let (tx, mut rx) = mpsc::channel(8);
    engine.worker_tx = tx;
    engine
        .launch(run.clone(), engine.config.clone(), check)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while engine.workers.contains_key(&run.id) {
            engine.worker_event(rx.recv().await.unwrap()).await.unwrap();
        }
    })
    .await
    .unwrap();
    engine.record(&run.id).unwrap()
}

/// One scheduled occurrence of `task` over [`repository`]: the run as its
/// launch left it, and whether the checks let omp start. A launch that got
/// past them failed at the stand-in `wt`; it is then finished as a look at
/// the task that changed nothing, as omp would have reported it.
async fn occurrence(engine: &mut Engine, task: &Task) -> (RunRecord, bool) {
    let run = scheduled_start(engine, task);
    let done = drive(engine, &run, None).await;
    let started = match done.status {
        RunStatus::Failed => true,
        RunStatus::NoChanges => false,
        status => panic!("unexpected {status:?}: {:?}", done.summary),
    };
    if started {
        let summary = done.summary.as_deref().unwrap_or_default();
        assert!(summary.contains("worktree setup failed"), "{summary}");
        // The stand-in's failures say nothing about dispatch.
        engine.store.startup_succeeded(&run).unwrap();
        finish(
            engine,
            &run,
            RunStatus::NoChanges,
            "looked and changed nothing",
        );
    }
    (done, started)
}

#[tokio::test]
async fn checkout_access_failures_are_scoped_at_the_failing_operation() {
    for (commands, expected) in [(vec!["true".into()], Scope::Task), (vec![], Scope::Repo)] {
        let (root, mut engine, task) = fixture();
        let task = configure(&mut engine, &task, |task| {
            task.repo = root.path().join("missing");
            task.preflight = commands;
        });
        for _ in 0..STARTUP_FAILURE_LIMIT {
            let run = starting_run(&mut engine, &task);
            let failed = drive(&mut engine, &run, None).await;
            assert_eq!(failed.status, RunStatus::Failed);
        }
        assert_eq!(engine.task_stop(&task).unwrap().scope, expected);
        assert!(engine.global_stop().is_none());
    }
}

#[tokio::test]
async fn no_decision_is_reused_through_an_inconclusive_run() {
    let (_root, mut engine, task) = fixture();
    let first = scheduled_start(&mut engine, &task);
    assert_eq!(report_key(&mut engine, &first, "same").await, None);
    finish(&mut engine, &first, RunStatus::NoChanges, "nothing new");

    let blind = scheduled_start(&mut engine, &task);
    let (ack, response) = oneshot::channel();
    engine
        .worker_event(WorkerEvent::Inconclusive {
            run_id: blind.id.clone(),
            reason: "a check exited with status 11".into(),
            ack,
        })
        .await
        .unwrap();
    response.await.unwrap().unwrap();
    assert_eq!(
        engine.store.events(&blind.id).unwrap().last().unwrap()["kind"],
        "preflight_inconclusive"
    );
    let reasons = event_reasons(&engine, &blind);
    assert!(
        reasons
            .last()
            .unwrap()
            .contains("a check exited with status 11"),
        "{reasons:?}"
    );
    finish(
        &mut engine,
        &blind,
        RunStatus::NoChanges,
        "decided without a key",
    );

    let next = scheduled_start(&mut engine, &task);
    assert_eq!(
        report_key(&mut engine, &next, "same").await,
        None,
        "the decision from before the inconclusive run is stale"
    );
    finish(&mut engine, &next, RunStatus::NoChanges, "looked again");
    let after = scheduled_start(&mut engine, &task);
    let summary = report_key(&mut engine, &after, "same").await.unwrap();
    assert!(summary.contains(&next.id), "{summary}");
}

#[tokio::test]
async fn an_inconclusive_check_starts_omp_although_the_sources_are_unchanged() {
    let (root, mut engine, task) = repository();
    let blind = root.path().join("blind");
    let task = configure(&mut engine, &task, |task| {
        task.sources = vec!["file".into()];
        task.preflight = vec![format!("test ! -e '{}' || exit 11", blind.display())];
    });
    assert!(
        occurrence(&mut engine, &task).await.1,
        "nothing to reuse yet"
    );
    let (skipped, started) = occurrence(&mut engine, &task).await;
    assert!(!started, "unchanged sources are not looked at again");
    let events = engine.store.events(&skipped.id).unwrap();
    assert_eq!(events.last().unwrap()["kind"], "sources_unchanged");

    std::fs::write(&blind, "").unwrap();
    let (unsure, started) = occurrence(&mut engine, &task).await;
    assert!(
        started,
        "a check that cannot tell leaves the decision to omp"
    );
    assert!(
        event_reasons(&engine, &unsure)
            .iter()
            .any(|reason| reason.contains("a check exited with status 11")),
        "the run says why nothing was compared"
    );

    std::fs::remove_file(&blind).unwrap();
    assert!(
        occurrence(&mut engine, &task).await.1,
        "neither the inconclusive run nor the one before it is a decision to reuse"
    );
    assert!(
        !occurrence(&mut engine, &task).await.1,
        "the next conclusive look is reused again"
    );
}

#[tokio::test]
async fn an_edited_input_ends_the_reuse_of_a_decision_but_keeps_the_task_memory() {
    let (root, mut engine, task) = repository();
    let script = root.path().join("candidates.sh");
    std::fs::write(&script, "echo same\n").unwrap();
    let task = configure(&mut engine, &task, |task| {
        task.inputs = vec![script.clone()];
        task.preflight = vec![format!(
            "sh '{}' > \"$REVEIL_PREFLIGHT_KEY\"",
            script.display()
        )];
    });
    let (first, started) = occurrence(&mut engine, &task).await;
    assert!(started, "nothing to reuse yet");
    engine
        .store
        .put_memory(
            &task,
            &TaskMemory {
                memory: Memory {
                    decision: "Keep v2".into(),
                    ..Memory::default()
                },
                source_run: first.id.clone(),
                updated_at: fixed_time(),
            },
        )
        .unwrap();
    let (skipped, started) = occurrence(&mut engine, &task).await;
    assert!(!started, "the same key from the same script is not new");
    let events = engine.store.events(&skipped.id).unwrap();
    assert_eq!(events.last().unwrap()["kind"], "preflight_unchanged");

    // The script still prints the same key, but what the key stands for
    // may have changed with it.
    std::fs::write(&script, "echo same # compares more now\n").unwrap();
    assert!(
        occurrence(&mut engine, &task).await.1,
        "a decision made with another version of an input is not reused"
    );
    assert!(
        !occurrence(&mut engine, &task).await.1,
        "the edited input is the state later runs compare with"
    );
    assert_eq!(
        engine
            .store
            .task_memory(&task)
            .unwrap()
            .map(|memory| memory.source_run),
        Some(first.id),
        "what the task remembers does not depend on its inputs' contents"
    );
}

#[tokio::test]
async fn a_launch_tells_its_checks_the_run_the_trigger_and_the_task_memory() {
    let (_root, mut engine, task) = fixture();
    let told = task.repo.join("told");
    let task = configure(&mut engine, &task, |task| {
        task.preflight = vec![
            "{ echo \"$REVEIL_RUN_ID $REVEIL_TASK_ID $REVEIL_TRIGGER \
             ${REVEIL_FOLLOW_UP_KEY-none} ${REVEIL_FOLLOW_UP_REF-none}\"; \
             cat \"${REVEIL_MEMORY_PATH-/dev/null}\"; } > told; exit 10"
                .into(),
        ];
    });
    let manual = starting_run(&mut engine, &task);
    assert_eq!(
        drive(&mut engine, &manual, None).await.status,
        RunStatus::NoChanges
    );
    assert_eq!(
        std::fs::read_to_string(&told).unwrap(),
        format!("{} review manual none none\n", manual.id),
        "no follow-up and no memory: those variables are unset"
    );

    engine
        .store
        .put_memory(
            &task,
            &TaskMemory {
                memory: Memory {
                    decision: "Keep v2".into(),
                    ..Memory::default()
                },
                source_run: manual.id.clone(),
                updated_at: fixed_time(),
            },
        )
        .unwrap();
    let check = FollowUp {
        task_id: task.id.clone(),
        key: "pr-123-ci".into(),
        reason: "Check for fresh CI results".into(),
        reference: Some("https://example.test/pull/123".into()),
        due_at: fixed_time(),
        expires_at: fixed_time() + FOLLOW_UP_LIFETIME,
        source_run: manual.id.clone(),
        attempt: 1,
    };
    let extra = scheduled_start(&mut engine, &task);
    assert_eq!(
        drive(&mut engine, &extra, Some(check)).await.status,
        RunStatus::NoChanges
    );
    let told = std::fs::read_to_string(&told).unwrap();
    let (line, memory) = told.split_once('\n').unwrap();
    assert_eq!(
        line,
        format!(
            "{} review follow_up pr-123-ci https://example.test/pull/123",
            extra.id
        )
    );
    let memory: Value = serde_json::from_str(memory).unwrap();
    assert_eq!(memory["decision"], "Keep v2");
    assert_eq!(memory["source_run"], manual.id.as_str());
}
