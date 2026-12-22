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
        .launch(run.clone(), engine.config.clone(), None, check)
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

/// Drain every screening and launch worker currently in flight on `engine`.
async fn drain_workers(engine: &mut Engine, rx: &mut mpsc::Receiver<WorkerEvent>) {
    tokio::time::timeout(Duration::from_secs(30), async {
        while !engine.screen_workers.is_empty() || !engine.workers.is_empty() {
            engine.worker_event(rx.recv().await.unwrap()).await.unwrap();
        }
    })
    .await
    .unwrap();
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
async fn a_probe_screens_without_an_execution_slot_until_the_resource_is_available_and_runs_once() {
    let (_root, mut engine, task) = fixture();
    limit_resources(&mut engine, 1, &[("device", 1)]);
    let holder = holding(&mut engine, &task, "holder", &["device"]);
    let held = active_run(&mut engine, &holder);
    let task = configure(&mut engine, &task, |t| {
        t.resources = vec!["device".into()];
        t.probe = vec!["echo checked >> passes".into()];
        t.preflight = vec!["echo acquired > acquired; exit 10".into()];
    });
    let (tx, mut rx) = mpsc::channel(8);
    engine.worker_tx = tx;
    let run = engine.enqueue(&task, Utc::now(), false).unwrap();
    engine.dispatch().await.unwrap();
    // Even with max_concurrent = 1 full, screening runs in the preflight pool.
    assert_eq!(engine.slots().unwrap(), 1);
    assert_eq!(engine.running_screenings(), 1);
    assert!(!engine.claims_resources(&engine.record(&run.id).unwrap()));
    drain_workers(&mut engine, &mut rx).await;
    engine.dispatch().await.unwrap();
    assert_eq!(status(&engine, &run), RunStatus::Queued);
    assert_eq!(engine.slots().unwrap(), 1);
    assert_eq!(engine.running_screenings(), 0);
    assert!(!task.repo.join("acquired").exists());
    assert!(engine.enqueue(&task, Utc::now(), false).is_err());
    finish(&mut engine, &held, RunStatus::Success, "released");
    engine.dispatch().await.unwrap();
    assert!(engine.claims_resources(&engine.record(&run.id).unwrap()));
    drain_workers(&mut engine, &mut rx).await;
    assert_eq!(status(&engine, &run), RunStatus::NoChanges);
    assert_eq!(
        std::fs::read_to_string(task.repo.join("passes")).unwrap(),
        "checked\n"
    );
    assert!(task.repo.join("acquired").exists());
    assert!(
        engine.workers.is_empty()
            && engine.screen_workers.is_empty()
            && engine.screenings.is_empty()
    );
}

#[tokio::test]
async fn probe_stops_without_a_resource_and_a_changed_task_cannot_resume() {
    for (command, expected) in [
        ("exit 10", RunStatus::NoChanges),
        ("true", RunStatus::Cancelled),
    ] {
        let (_root, mut engine, task) = fixture();
        limit_resources(&mut engine, 2, &[("device", 1)]);
        let holder = holding(&mut engine, &task, "holder", &["device"]);
        active_run(&mut engine, &holder);
        let task = configure(&mut engine, &task, |t| {
            t.resources = vec!["device".into()];
            t.probe = vec![command.into()];
        });
        let (tx, mut rx) = mpsc::channel(8);
        engine.worker_tx = tx;
        let run = engine.enqueue(&task, Utc::now(), false).unwrap();
        engine.dispatch().await.unwrap();
        drain_workers(&mut engine, &mut rx).await;
        configure(&mut engine, &task, |t| t.prompt.push_str(" changed"));
        engine.dispatch().await.unwrap();
        assert_eq!(status(&engine, &run), expected);
        assert!(
            engine.workers.is_empty()
                && engine.screen_workers.is_empty()
                && engine.screenings.is_empty()
        );
        assert_eq!(engine.slots().unwrap(), 1);
    }
}

#[tokio::test]
async fn only_reviewed_candidates_are_reused_across_restarts_and_batch_changes() {
    let (_root, mut engine, task) = repository();
    let task = configure(&mut engine, &task, |t| {
        t.preflight = vec![
            "cat batch > \"$REVEIL_CANDIDATES\"; echo same > \"$REVEIL_PREFLIGHT_KEY\"".into(),
        ];
    });
    let batch = |items: &[(&str, &str)]| {
        let list: Vec<_> = items
            .iter()
            .map(|(key, fingerprint)| json!({"key":key,"fingerprint":fingerprint}))
            .collect();
        std::fs::write(task.repo.join("batch"), json!(list).to_string()).unwrap();
    };
    batch(&[("one", "v1"), ("two", "v1")]);
    let mut run = engine.enqueue(&task, Utc::now(), false).unwrap();
    engine
        .reserve_slot(&mut run, &task, None, Utc::now())
        .unwrap();
    // Stop at the worktree stand-in after selecting the real manifest.
    let done = drive(&mut engine, &run, None).await;
    assert_eq!(done.status, RunStatus::Failed);
    let pending = |run: &RunRecord| -> Value {
        serde_json::from_slice(
            &std::fs::read(run.result_path.with_file_name("pending-candidates.json")).unwrap(),
        )
        .unwrap()
    };
    assert_eq!(pending(&run).as_array().unwrap().len(), 2);
    let run = working_run(&mut engine, run);
    let done = report(&mut engine, &run, r#"{"outcome":"no_changes","summary":"checked one","candidates":[{"key":"one","decision":"not applicable","recheck_after":"7d"}]}"#).await;
    assert_eq!(done.status, RunStatus::NoChanges);
    let tools = engine.tools.clone();
    let mut engine = engine_for(engine.paths.clone(), (*engine.config).clone());
    engine.tools = tools;
    engine.recover().await.unwrap();
    batch(&[("two", "v1"), ("one", "v1"), ("three", "v1")]);
    let (next, started) = occurrence(&mut engine, &task).await;
    assert!(started);
    assert_eq!(
        pending(&next),
        json!([{"key":"two","fingerprint":"v1"},{"key":"three","fingerprint":"v1"}])
    );
    batch(&[("one", "v1")]);
    assert!(!occurrence(&mut engine, &task).await.1);
    batch(&[("one", "v2")]);
    assert!(occurrence(&mut engine, &task).await.1);

    // Reused decisions hide candidates from omp, so unlike the memory of the
    // same report they do not outlive the instructions they were made with.
    let mut run = engine.enqueue(&task, Utc::now(), false).unwrap();
    engine
        .reserve_slot(&mut run, &task, None, Utc::now())
        .unwrap();
    drive(&mut engine, &run, None).await;
    engine.store.startup_succeeded(&run).unwrap();
    let run = working_run(&mut engine, run);
    report(&mut engine, &run, r#"{"outcome":"no_changes","summary":"checked one","memory":{"decision":"Keep v2"},"candidates":[{"key":"one","decision":"not applicable","recheck_after":"7d"}]}"#).await;
    assert!(!occurrence(&mut engine, &task).await.1);
    let edited = configure(&mut engine, &task, |t| t.prompt = "Check more".into());
    engine
        .store
        .reconcile_context(&engine.config.tasks, &engine.task_config_errors)
        .unwrap();
    let (next, started) = occurrence(&mut engine, &edited).await;
    assert!(started);
    assert_eq!(pending(&next), json!([{"key":"one","fingerprint":"v2"}]));
    let memory = engine.store.task_memory(&edited).unwrap().unwrap();
    assert_eq!(memory.source_run, run.id);
    assert!(memory.task_changed);
}

#[tokio::test]
async fn only_valid_successful_decisions_last_until_the_recheck_boundary() {
    use crate::preflight::candidates::Candidate;
    for (outcome, extra, reused) in [
        ("success", "", true),
        ("failed", "", false),
        (
            "no_changes",
            r#",{"key":"other","decision":"x","recheck_after":"1d"}"#,
            false,
        ),
        (
            "no_changes",
            r#",{"key":"first","decision":"x","recheck_after":"1d"}"#,
            false,
        ),
        (
            "success",
            r#",{"key":"second","decision":"x","recheck_after":"31d"}"#,
            false,
        ),
    ] {
        let (_root, mut engine, task) = fixture();
        let mut first = engine.enqueue(&task, Utc::now(), false).unwrap();
        engine
            .reserve_slot(&mut first, &task, None, Utc::now())
            .unwrap();
        let offer = || {
            ["first", "second"]
                .map(|key| Candidate {
                    key: key.into(),
                    fingerprint: "v1".into(),
                })
                .into()
        };
        let scope = task.execution_fingerprint();
        engine
            .store
            .offer_candidates(&first, &scope, offer(), Utc::now())
            .unwrap();
        let first = working_run(&mut engine, first);
        let body = format!(
            r#"{{"outcome":"{outcome}","summary":"checked","candidates":[{{"key":"first","decision":"checked","recheck_after":"1h"}}{extra}]}}"#
        );
        let done = report(&mut engine, &first, &body).await;
        assert_ne!(done.status, RunStatus::Unknown);
        let expiry = done.finished_at.unwrap() + TimeDelta::hours(1);
        let mut next = new_record(&task, &engine.paths, expiry, false);
        engine.persist(&mut next, "next").unwrap();
        let before = engine
            .store
            .offer_candidates(&next, &scope, offer(), expiry - TimeDelta::seconds(1))
            .unwrap();
        assert_eq!(before.iter().any(|item| item.key == "first"), !reused);
        assert!(before.iter().any(|item| item.key == "second"));
        let after = engine
            .store
            .offer_candidates(&next, &scope, offer(), expiry)
            .unwrap();
        assert_eq!(after.len(), 2);
    }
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
                task_changed: false,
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
                task_changed: false,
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
    let output = std::fs::read_to_string(&told).unwrap();
    let (line, memory) = output.split_once('\n').unwrap();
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

    // A check may skip omp for what the memory calls done, so it must not see
    // one from before an edit. The memory itself stays for omp's prompt.
    let edited = configure(&mut engine, &task, |task| task.prompt = "New work".into());
    let regular = scheduled_start(&mut engine, &edited);
    drive(&mut engine, &regular, None).await;
    assert_eq!(
        std::fs::read_to_string(&told).unwrap(),
        format!("{} review regular none none\n", regular.id)
    );
    let memory = engine.store.task_memory(&edited).unwrap().unwrap();
    assert!(memory.task_changed);
    assert_eq!(memory.memory.decision, "Keep v2");
}

#[tokio::test]
async fn queued_resource_free_preflight_and_sources_drain_while_execution_slots_are_full() {
    let (root, mut engine, task) = repository();
    let other_repo = root.path().join("other");
    std::fs::create_dir_all(&other_repo).unwrap();
    let blocker = holding(&mut engine, &task, "blocker", &[]);
    let task = configure(&mut engine, &task, |t| {
        t.sources = vec!["file".into()];
    });
    // Establish a baseline commit first.
    let (_, started) = occurrence(&mut engine, &task).await;
    assert!(started);

    let mut empty_preflight = task.clone();
    empty_preflight.id = "empty-preflight".into();
    empty_preflight.repo = other_repo.clone();
    empty_preflight.sources = Vec::new();
    empty_preflight.preflight = vec!["exit 10".into()];

    let mut gated_preflight = task.clone();
    gated_preflight.id = "gated-preflight".into();
    gated_preflight.repo = other_repo;
    gated_preflight.sources = Vec::new();
    gated_preflight.resources = vec!["browser".into()];
    gated_preflight.preflight = vec!["echo ran > gated; exit 10".into()];

    {
        let cfg = Arc::make_mut(&mut engine.config);
        cfg.settings.max_concurrent = 1;
        cfg.settings.max_preflight_concurrent = 2;
        cfg.settings.resource_limits.insert("browser".into(), 1);
        cfg.tasks
            .insert(empty_preflight.id.clone(), empty_preflight.clone());
        cfg.tasks
            .insert(gated_preflight.id.clone(), gated_preflight.clone());
    }
    let _held = active_run(&mut engine, &blocker);

    let (tx, mut rx) = mpsc::channel(16);
    engine.worker_tx = tx;
    let src_run = engine.enqueue(&task, Utc::now(), false).unwrap();
    let pre_run = engine.enqueue(&empty_preflight, Utc::now(), false).unwrap();
    let gated_run = engine.enqueue(&gated_preflight, Utc::now(), false).unwrap();

    engine.dispatch().await.unwrap();
    assert_eq!(engine.slots().unwrap(), 1);
    assert_eq!(engine.running_screenings(), 2);
    drain_workers(&mut engine, &mut rx).await;

    assert_eq!(status(&engine, &src_run), RunStatus::NoChanges);
    assert_eq!(
        engine.store.events(&src_run.id).unwrap().last().unwrap()["kind"],
        "sources_unchanged"
    );
    assert_eq!(status(&engine, &pre_run), RunStatus::NoChanges);
    assert_eq!(status(&engine, &gated_run), RunStatus::Queued);
    assert!(!gated_preflight.repo.join("gated").exists());

    // A second unchanged sources run still sees the chained baseline.
    let src_run2 = engine.enqueue(&task, Utc::now(), false).unwrap();
    engine.dispatch().await.unwrap();
    drain_workers(&mut engine, &mut rx).await;
    assert_eq!(status(&engine, &src_run2), RunStatus::NoChanges);
    assert_eq!(
        engine.store.events(&src_run2.id).unwrap().last().unwrap()["kind"],
        "sources_unchanged"
    );

    // With max_preflight_concurrent = 0, full execution slots block screening.
    Arc::make_mut(&mut engine.config)
        .settings
        .max_preflight_concurrent = 0;
    let pre_disabled = engine.enqueue(&empty_preflight, Utc::now(), false).unwrap();
    engine.dispatch().await.unwrap();
    assert_eq!(engine.running_screenings(), 0);
    assert_eq!(status(&engine, &pre_disabled), RunStatus::Queued);
}

#[tokio::test]
async fn screening_skips_a_busy_repository_so_other_repositories_use_the_preflight_slot() {
    let (root, mut engine, task) = fixture();
    let repo_b = root.path().join("repo-b");
    std::fs::create_dir_all(&repo_b).unwrap();
    let blocker = holding(&mut engine, &task, "blocker", &[]);
    let task_a = configure(&mut engine, &task, |t| {
        t.preflight = vec!["exit 10".into()];
    });
    let mut task_b = task_a.clone();
    task_b.id = "other-repo".into();
    task_b.repo = repo_b;
    {
        let cfg = Arc::make_mut(&mut engine.config);
        cfg.settings.max_concurrent = 1;
        cfg.settings.max_preflight_concurrent = 1;
        cfg.tasks.insert(task_b.id.clone(), task_b.clone());
    }
    let _held = active_run(&mut engine, &blocker);
    let (tx, mut rx) = mpsc::channel(8);
    engine.worker_tx = tx;

    let run_a = engine.enqueue(&task_a, Utc::now(), false).unwrap();
    let run_b = engine.enqueue(&task_b, Utc::now(), false).unwrap();

    // Hold repo A's guard as if a normal fetch/preflight were using it.
    let guard_a = worktree::repository_guard(&task_a.repo).await;
    engine.dispatch().await.unwrap();
    assert_eq!(engine.running_screenings(), 1);
    assert!(!engine.is_screening_running(&run_a));
    assert!(engine.is_screening_running(&run_b));
    drain_workers(&mut engine, &mut rx).await;
    assert_eq!(status(&engine, &run_b), RunStatus::NoChanges);
    assert_eq!(status(&engine, &run_a), RunStatus::Queued);

    // Once repo A is free, run A screens and drains on the next dispatch.
    drop(guard_a);
    engine.dispatch().await.unwrap();
    drain_workers(&mut engine, &mut rx).await;
    assert_eq!(status(&engine, &run_a), RunStatus::NoChanges);
}

#[tokio::test]
async fn screening_pass_has_no_store_side_effects_when_cancelled_before_launch() {
    let (_root, mut engine, task) = fixture();
    let blocker = holding(&mut engine, &task, "blocker", &[]);
    let task = configure(&mut engine, &task, |t| {
        t.preflight =
            vec![r#"printf '[{"key":"item-1","fingerprint":"v1"}]' > "$REVEIL_CANDIDATES""#.into()];
    });
    Arc::make_mut(&mut engine.config).settings.max_concurrent = 1;
    let _held = active_run(&mut engine, &blocker);
    let (tx, mut rx) = mpsc::channel(8);
    engine.worker_tx = tx;

    let run = engine.enqueue(&task, Utc::now(), false).unwrap();
    engine.dispatch().await.unwrap();
    drain_workers(&mut engine, &mut rx).await;
    assert_eq!(status(&engine, &run), RunStatus::Queued);
    assert_eq!(engine.screening_status(&run), Some("passed"));
    assert!(
        !engine
            .paths
            .run_dir(&run.id)
            .join("pending-candidates.json")
            .exists(),
        "candidates manifest is not written until execution launch"
    );
    let events = engine.store.events(&run.id).unwrap();
    assert!(
        !events.iter().any(|e| {
            matches!(
                e["kind"].as_str(),
                Some("inputs" | "preflight_inconclusive")
            ) || e["reason"] == "preflight candidates selected"
        }),
        "passing screening must not write Inputs or candidate selection: {events:?}"
    );
    assert!(engine.record(&run.id).unwrap().preflight_key.is_none());

    // Cancelling the queued run drops the continuation cleanly without polluting state.
    engine
        .interrupt_run(engine.record(&run.id).unwrap(), false)
        .await
        .unwrap();
    assert_eq!(status(&engine, &run), RunStatus::Cancelled);
    assert!(engine.screenings.is_empty() && engine.screen_workers.is_empty());
}

#[tokio::test]
async fn screening_timeout_skips_without_locking_the_task_and_stops_the_worker() {
    let (_root, mut engine, task) = fixture();
    let blocker = holding(&mut engine, &task, "blocker", &[]);
    let task = configure(&mut engine, &task, |t| {
        t.timeout_secs = 1;
        t.preflight = vec!["sleep 30".into()];
    });
    Arc::make_mut(&mut engine.config).settings.max_concurrent = 1;
    let _held = active_run(&mut engine, &blocker);
    let (tx, mut rx) = mpsc::channel(8);
    engine.worker_tx = tx;

    let run = engine.enqueue(&task, Utc::now(), false).unwrap();
    engine.dispatch().await.unwrap();
    assert_eq!(engine.running_screenings(), 1);
    drain_workers(&mut engine, &mut rx).await;

    let done = engine.record(&run.id).unwrap();
    assert_eq!(done.status, RunStatus::Skipped);
    assert!(done.released, "timed-out screening must not lock the task");
    assert!(engine.screenings.is_empty() && engine.screen_workers.is_empty());
    // Task is unlocked so a follow-up enqueue succeeds immediately.
    assert!(engine.enqueue(&task, Utc::now(), false).is_ok());
}

#[tokio::test]
async fn stale_screened_revision_refetches_and_reevaluates_candidates_and_sources_against_checkout_sha()
 {
    let (root, mut engine, task) = repository();
    let blocker = holding(&mut engine, &task, "blocker", &[]);
    let task = configure(&mut engine, &task, |t| {
        t.sources = vec!["file".into()];
        t.preflight =
            vec![r#"printf '[{"key":"k1","fingerprint":"v1"}]' > "$REVEIL_CANDIDATES""#.into()];
    });
    Arc::make_mut(&mut engine.config).settings.max_concurrent = 1;
    // Force launch to always re-fetch even if screening finished moments ago.
    engine.screened_revision_freshness = TimeDelta::zero();

    let held = active_run(&mut engine, &blocker);
    let (tx, mut rx) = mpsc::channel(16);
    engine.worker_tx = tx;
    let run = engine.enqueue(&task, Utc::now(), false).unwrap();

    // Screen while execution slot is full: captures SHA1 and passes.
    engine.dispatch().await.unwrap();
    drain_workers(&mut engine, &mut rx).await;
    assert_eq!(status(&engine, &run), RunStatus::Queued);
    let sha1 = match engine.screenings.get(&run.id) {
        Some(Screening::Passed(s)) => s.fetched.as_ref().unwrap().sha.clone(),
        _ => panic!("expected passed screening with fetched SHA"),
    };

    // Push a new commit to origin before the execution slot opens up.
    let work = root.path().join("push-work");
    let git = |cwd: &Path, args: &[&str]| {
        let ok = std::process::Command::new("git")
            .args(args)
            .current_dir(cwd)
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?} failed");
    };
    git(
        root.path(),
        &[
            "clone",
            root.path().join("origin.git").to_str().unwrap(),
            work.to_str().unwrap(),
        ],
    );
    git(&work, &["config", "user.email", "test@example.com"]);
    git(&work, &["config", "user.name", "Test"]);
    std::fs::write(work.join("file"), "updated\n").unwrap();
    git(&work, &["commit", "-am", "update file"]);
    git(&work, &["push", "origin", "HEAD:main"]);
    let sha2 = String::from_utf8(
        std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&work)
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_owned();
    assert_ne!(sha1, sha2);

    // Free the execution slot; launch must re-fetch SHA2 and bind candidates to SHA2.
    finish(&mut engine, &held, RunStatus::Success, "done");
    tokio::time::sleep(Duration::from_millis(5)).await;
    engine.dispatch().await.unwrap();
    drain_workers(&mut engine, &mut rx).await;

    let events = engine.store.events(&run.id).unwrap();
    let offer = events
        .iter()
        .find(|e| e["reason"] == "preflight candidates selected")
        .expect("candidates selected on launch");
    let scope = offer["data"]["candidate_scope"].as_str().unwrap();
    assert!(
        scope.ends_with(&format!(":{sha2}")),
        "candidate scope must use re-fetched checkout SHA2 ({sha2}), got {scope}"
    );
}

#[tokio::test]
async fn screening_stops_while_tern_is_unreachable() {
    let (root, mut engine, task) = fixture();
    let blocker = holding(&mut engine, &task, "blocker", &[]);
    let task = configure(&mut engine, &task, |t| {
        t.preflight = vec!["exit 10".into()];
    });
    Arc::make_mut(&mut engine.config).settings.max_concurrent = 1;
    let _held = active_run(&mut engine, &blocker);
    // Point Tern at a failing executable so reachability fails.
    let session = engine.config.settings.tern_session.clone();
    engine.terns.insert(
        session.clone(),
        Tern::with_programs(
            crate::tern::Programs {
                tern: "/usr/bin/false".into(),
                reveil: "/usr/bin/false".into(),
                shell: vec!["/bin/sh".into(), "-c".into()],
                omp: "/usr/bin/false".into(),
                osascript: root.path().join("osascript.sh"),
            },
            &session,
            &engine.paths.runs_dir,
            Duration::from_secs(1),
        ),
    );
    let run = engine.enqueue(&task, Utc::now(), false).unwrap();
    engine.dispatch().await.unwrap();
    assert_eq!(engine.running_screenings(), 0);
    assert_eq!(status(&engine, &run), RunStatus::Queued);
    assert!(engine.backend_uncertain());
}

#[tokio::test]
async fn observe_all_aborts_an_expired_screening_worker_and_skips_the_run() {
    let (_root, mut engine, task) = fixture();
    let blocker = holding(&mut engine, &task, "blocker", &[]);
    let task = configure(&mut engine, &task, |t| {
        t.timeout_secs = 300;
        t.preflight = vec!["sleep 30".into()];
    });
    Arc::make_mut(&mut engine.config).settings.max_concurrent = 1;
    let _held = active_run(&mut engine, &blocker);
    let (tx, _rx) = mpsc::channel(8);
    engine.worker_tx = tx;

    let run = engine.enqueue(&task, Utc::now(), false).unwrap();
    engine.dispatch().await.unwrap();
    assert_eq!(engine.running_screenings(), 1);
    assert!(engine.screen_workers.contains_key(&run.id));

    // Move the screening deadline into the past and run observe_all().
    if let Some(Screening::Running { deadline, .. }) = engine.screenings.get_mut(&run.id) {
        *deadline = Utc::now() - TimeDelta::seconds(1);
    }
    engine.observe_all().await.unwrap();

    let done = engine.record(&run.id).unwrap();
    assert_eq!(done.status, RunStatus::Skipped);
    assert!(done.released);
    assert!(engine.screenings.is_empty() && engine.screen_workers.is_empty());
}

#[tokio::test]
async fn stale_screened_revision_reverted_before_launch_stops_as_sources_unchanged() {
    let (root, mut engine, task) = repository();
    let blocker = holding(&mut engine, &task, "blocker", &[]);
    let task = configure(&mut engine, &task, |t| {
        t.sources = vec!["file".into()];
    });
    // Baseline at initial commit.
    let (_, started) = occurrence(&mut engine, &task).await;
    assert!(started);

    let work = root.path().join("revert-work");
    let git = |cwd: &Path, args: &[&str]| {
        let ok = std::process::Command::new("git")
            .args(args)
            .current_dir(cwd)
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?} failed");
    };
    git(
        root.path(),
        &[
            "clone",
            root.path().join("origin.git").to_str().unwrap(),
            work.to_str().unwrap(),
        ],
    );
    git(&work, &["config", "user.email", "test@example.com"]);
    git(&work, &["config", "user.name", "Test"]);
    let original = std::fs::read_to_string(work.join("file")).unwrap();
    std::fs::write(work.join("file"), "changed\n").unwrap();
    git(&work, &["commit", "-am", "change file"]);
    git(&work, &["push", "origin", "HEAD:main"]);

    Arc::make_mut(&mut engine.config).settings.max_concurrent = 1;
    engine.screened_revision_freshness = TimeDelta::zero();
    let held = active_run(&mut engine, &blocker);
    let (tx, mut rx) = mpsc::channel(16);
    engine.worker_tx = tx;
    let run = engine.enqueue(&task, Utc::now(), false).unwrap();

    // Screening sees the changed file and passes.
    engine.dispatch().await.unwrap();
    drain_workers(&mut engine, &mut rx).await;
    assert_eq!(status(&engine, &run), RunStatus::Queued);
    assert_eq!(engine.screening_status(&run), Some("passed"));

    // Before launch, the file change is reverted on origin.
    std::fs::write(work.join("file"), original).unwrap();
    git(&work, &["commit", "-am", "revert file"]);
    git(&work, &["push", "origin", "HEAD:main"]);

    finish(&mut engine, &held, RunStatus::Success, "done");
    tokio::time::sleep(Duration::from_millis(5)).await;
    engine.dispatch().await.unwrap();
    drain_workers(&mut engine, &mut rx).await;

    assert_eq!(status(&engine, &run), RunStatus::NoChanges);
    assert_eq!(
        engine.store.events(&run.id).unwrap().last().unwrap()["kind"],
        "sources_unchanged"
    );
}

#[tokio::test]
async fn follow_up_screens_in_preflight_slot_when_execution_slots_are_full() {
    let (_root, mut engine, task) = fixture();
    let blocker = holding(&mut engine, &task, "blocker", &[]);
    let task = configure(&mut engine, &task, |t| {
        t.follow_up = true;
        t.preflight = vec!["exit 10".into()];
    });
    Arc::make_mut(&mut engine.config).settings.max_concurrent = 1;
    let _held = active_run(&mut engine, &blocker);

    let now = Utc::now();
    let source = engine
        .enqueue(&task, now - TimeDelta::hours(1), false)
        .unwrap();
    finish(&mut engine, &source, RunStatus::Success, "initial run");
    let check = FollowUp {
        task_id: task.id.clone(),
        key: "ci-recheck".into(),
        reason: "Check CI".into(),
        reference: None,
        due_at: now - TimeDelta::seconds(1),
        expires_at: now + FOLLOW_UP_LIFETIME,
        source_run: source.id,
        attempt: 1,
    };
    assert!(engine.store.put_follow_up(&task, &check, now).unwrap());

    let (tx, mut rx) = mpsc::channel(8);
    engine.worker_tx = tx;
    engine.dispatch().await.unwrap();
    assert_eq!(engine.slots().unwrap(), 1);
    assert_eq!(engine.running_screenings(), 1);
    drain_workers(&mut engine, &mut rx).await;

    assert!(engine.store.follow_ups(&task).unwrap().is_empty());
    let history = engine.store.history(Some(&task.id), 5).unwrap();
    assert_eq!(history[0].status, RunStatus::NoChanges);
    assert!(engine.screenings.is_empty() && engine.screen_workers.is_empty());
}

#[tokio::test]
async fn a_passed_follow_up_does_not_overtake_an_ordinary_run_for_the_last_slot() {
    let (_root, mut engine, task) = fixture();
    engine.tools.fetch_retry_delay = Duration::ZERO;
    let blocker = holding(&mut engine, &task, "blocker", &[]);
    let ordinary_task = holding(&mut engine, &task, "ordinary", &[]);
    let follow_task = configure(&mut engine, &task, |t| {
        t.follow_up = true;
        t.probe = vec!["true".into()];
    });
    Arc::make_mut(&mut engine.config).settings.max_concurrent = 1;
    let held = active_run(&mut engine, &blocker);

    let now = Utc::now();
    let source = engine
        .enqueue(&follow_task, now - TimeDelta::hours(1), false)
        .unwrap();
    finish(&mut engine, &source, RunStatus::Success, "initial run");
    // The follow-up has an earlier due_at than the ordinary run arriving later.
    let check = FollowUp {
        task_id: follow_task.id.clone(),
        key: "ci-recheck".into(),
        reason: "Check CI".into(),
        reference: None,
        due_at: now - TimeDelta::minutes(10),
        expires_at: now + FOLLOW_UP_LIFETIME,
        source_run: source.id,
        attempt: 1,
    };
    assert!(
        engine
            .store
            .put_follow_up(&follow_task, &check, now)
            .unwrap()
    );

    // Screen the follow-up while the single execution slot is occupied.
    let (tx, mut rx) = mpsc::channel(16);
    engine.worker_tx = tx;
    engine.dispatch().await.unwrap();
    drain_workers(&mut engine, &mut rx).await;
    let follow_run = queued(&engine)
        .into_iter()
        .find(|run| run.task_id == follow_task.id)
        .expect("screened follow-up remains queued");
    assert_eq!(engine.screening_status(&follow_run), Some("passed"));

    // Queue an ordinary run with a newer scheduled_at, then free the sole slot.
    let ordinary_run = engine
        .enqueue(&ordinary_task, now - TimeDelta::minutes(1), false)
        .unwrap();
    finish(&mut engine, &held, RunStatus::Success, "released");

    // status() must agree with dispatch: ordinary run takes the slot, follow-up waits.
    let status_json = engine.status().unwrap();
    let ordinary_status = status_run(&status_json, &ordinary_run);
    let follow_status = status_run(&status_json, &follow_run);
    assert_eq!(ordinary_status["waiting"], json!([]));
    assert!(
        follow_status["waiting"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["kind"] == "global"
                && w["blockers"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|b| b == &ordinary_run.id)),
        "expected follow-up to wait behind ordinary run: {follow_status}"
    );

    // Dispatch must start the ordinary run and keep the follow-up queued.
    engine.dispatch().await.unwrap();
    assert_eq!(status(&engine, &ordinary_run), RunStatus::Starting);
    assert_eq!(status(&engine, &follow_run), RunStatus::Queued);
    assert_eq!(engine.screening_status(&follow_run), Some("passed"));

    // Drain the ordinary run (fails at stand-in git/wt), then verify follow-up starts next.
    drain_workers(&mut engine, &mut rx).await;
    assert_eq!(status(&engine, &ordinary_run), RunStatus::Failed);
    engine.dispatch().await.unwrap();
    assert_eq!(status(&engine, &follow_run), RunStatus::Starting);
    drain_workers(&mut engine, &mut rx).await;
}

#[tokio::test]
async fn screening_sources_timeout_cleans_up_fetch_snapshot_ref() {
    use std::os::unix::fs::PermissionsExt;

    let (root, mut engine, task) = repository();
    let blocker = holding(&mut engine, &task, "blocker", &[]);
    let marker = root.path().join("in-rev-parse");
    let wrapper = root.path().join("stall-rev-parse-git.sh");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nif [ \"$1\" = \"rev-parse\" ]; then\n  : > '{}'\n  exec sleep 30\nfi\nexec git \"$@\"\n",
            marker.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    engine.tools.git = wrapper;

    let task = configure(&mut engine, &task, |t| {
        t.timeout_secs = 1;
        t.sources = vec!["file".into()];
    });
    Arc::make_mut(&mut engine.config).settings.max_concurrent = 1;
    let _held = active_run(&mut engine, &blocker);
    let (tx, mut rx) = mpsc::channel(8);
    engine.worker_tx = tx;

    let run = engine.enqueue(&task, Utc::now(), false).unwrap();
    engine.dispatch().await.unwrap();
    assert_eq!(engine.running_screenings(), 1);
    drain_workers(&mut engine, &mut rx).await;

    assert!(
        marker.exists(),
        "git rev-parse should have stalled after fetch"
    );
    let done = engine.record(&run.id).unwrap();
    assert_eq!(done.status, RunStatus::Skipped);
    assert!(done.released);

    let snapshot_refs = || {
        let refs = std::process::Command::new("git")
            .args(["for-each-ref", "--format=%(refname)", "refs/reveil/fetch"])
            .current_dir(&task.repo)
            .output()
            .unwrap();
        assert!(refs.status.success());
        String::from_utf8(refs.stdout).unwrap()
    };
    let cleanup_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !snapshot_refs().trim().is_empty() {
        assert!(
            tokio::time::Instant::now() < cleanup_deadline,
            "timed-out screening fetch must not leave refs/reveil/fetch/* behind"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn screening_timeout_settles_skipped_even_when_snapshot_cleanup_is_slow() {
    use std::os::unix::fs::PermissionsExt;

    let (root, mut engine, task) = repository();
    let blocker = holding(&mut engine, &task, "blocker", &[]);
    let rev_parse_marker = root.path().join("in-rev-parse");
    let update_ref_marker = root.path().join("in-update-ref");
    let release_cleanup = root.path().join("release-cleanup");
    let wrapper = root.path().join("slow-cleanup-git.sh");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"rev-parse\" ]; then\n\
               : > '{}'\n\
               exec sleep 30\n\
             fi\n\
             if [ \"$1\" = \"update-ref\" ]; then\n\
               : > '{}'\n\
               while [ ! -e '{}' ]; do sleep 0.05; done\n\
             fi\n\
             exec git \"$@\"\n",
            rev_parse_marker.display(),
            update_ref_marker.display(),
            release_cleanup.display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    engine.tools.git = wrapper;

    let task = configure(&mut engine, &task, |t| {
        t.timeout_secs = 1;
        t.sources = vec!["file".into()];
    });
    Arc::make_mut(&mut engine.config).settings.max_concurrent = 1;
    let _held = active_run(&mut engine, &blocker);
    let (tx, mut rx) = mpsc::channel(8);
    engine.worker_tx = tx;

    let run = engine.enqueue(&task, Utc::now(), false).unwrap();
    engine.dispatch().await.unwrap();
    assert_eq!(engine.running_screenings(), 1);

    // Skipped must settle without waiting for the stalled `git update-ref -d`.
    tokio::time::timeout(Duration::from_secs(5), drain_workers(&mut engine, &mut rx))
        .await
        .expect("screening timeout must not block on slow snapshot ref cleanup");

    assert!(rev_parse_marker.exists());
    let done = engine.record(&run.id).unwrap();
    assert_eq!(done.status, RunStatus::Skipped);
    assert!(done.released);

    // Verify async cleanup started, then unblock it and confirm the ref vanishes.
    let wait_cleanup = tokio::time::Instant::now() + Duration::from_secs(5);
    while !update_ref_marker.exists() {
        assert!(
            tokio::time::Instant::now() < wait_cleanup,
            "async snapshot ref cleanup was never spawned"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    std::fs::write(&release_cleanup, "").unwrap();

    let snapshot_refs = || {
        let refs = std::process::Command::new("git")
            .args(["for-each-ref", "--format=%(refname)", "refs/reveil/fetch"])
            .current_dir(&task.repo)
            .output()
            .unwrap();
        assert!(refs.status.success());
        String::from_utf8(refs.stdout).unwrap()
    };
    let done_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !snapshot_refs().trim().is_empty() {
        assert!(
            tokio::time::Instant::now() < done_deadline,
            "unblocked async snapshot cleanup must delete refs/reveil/fetch/*"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
