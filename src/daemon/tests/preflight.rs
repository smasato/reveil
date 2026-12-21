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
async fn a_probe_releases_its_slot_until_the_resource_is_available_and_runs_once() {
    let (_root, mut engine, task) = fixture();
    limit_resources(&mut engine, 2, &[("device", 1)]);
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
    assert_eq!(engine.slots().unwrap(), 2);
    assert!(!engine.claims_resources(&engine.record(&run.id).unwrap()));
    engine.worker_event(rx.recv().await.unwrap()).await.unwrap();
    engine.dispatch().await.unwrap();
    assert_eq!(status(&engine, &run), RunStatus::Queued);
    assert_eq!(engine.slots().unwrap(), 1);
    assert!(!task.repo.join("acquired").exists());
    assert!(engine.enqueue(&task, Utc::now(), false).is_err());
    finish(&mut engine, &held, RunStatus::Success, "released");
    engine.dispatch().await.unwrap();
    assert!(engine.claims_resources(&engine.record(&run.id).unwrap()));
    engine.worker_event(rx.recv().await.unwrap()).await.unwrap();
    assert_eq!(status(&engine, &run), RunStatus::NoChanges);
    assert_eq!(
        std::fs::read_to_string(task.repo.join("passes")).unwrap(),
        "checked\n"
    );
    assert!(task.repo.join("acquired").exists());
    assert!(engine.workers.is_empty() && engine.probes.is_empty());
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
        engine.worker_event(rx.recv().await.unwrap()).await.unwrap();
        configure(&mut engine, &task, |t| t.prompt.push_str(" changed"));
        engine.dispatch().await.unwrap();
        assert_eq!(status(&engine, &run), expected);
        assert!(engine.workers.is_empty() && engine.probes.is_empty());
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
    engine.reserve_slot(&mut run, &task, Utc::now()).unwrap();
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
    engine.reserve_slot(&mut run, &task, Utc::now()).unwrap();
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
        engine.reserve_slot(&mut first, &task, Utc::now()).unwrap();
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
