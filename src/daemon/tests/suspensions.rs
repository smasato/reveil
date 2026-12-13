use super::*;

async fn fail(engine: &mut Engine, task: &Task, scope: Scope) {
    let run = starting_run(engine, task);
    engine
        .worker_event(WorkerEvent::Failed {
            run_id: run.id,
            scope,
            error: "setup could not complete".into(),
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn repository_failure_survives_restart_without_stopping_other_repositories() {
    let (_root, mut engine, task) = fixture();
    let mut same = task.clone();
    same.id = "sibling".into();
    let mut independent = task.clone();
    independent.id = "independent".into();
    independent.repo = engine.paths.state_dir.join("other");
    let tasks = &mut Arc::make_mut(&mut engine.config).tasks;
    tasks.insert(same.id.clone(), same.clone());
    tasks.insert(independent.id.clone(), independent.clone());
    fail(&mut engine, &task, Scope::Repo).await;
    fail(&mut engine, &same, Scope::Repo).await;
    let started = starting_run(&mut engine, &independent);
    engine
        .worker_event(WorkerEvent::Finished {
            run_id: started.id.clone(),
        })
        .await
        .unwrap();
    let mut finished = engine.record(&started.id).unwrap();
    finished.status = RunStatus::NoChanges;
    engine.persist(&mut finished, "result accepted").unwrap();
    let mut engine = engine_for(engine.paths.clone(), (*engine.config).clone());
    engine.recover().await.unwrap();
    let sibling = engine.enqueue(&same, fixed_time(), false).unwrap();
    let other = engine.enqueue(&independent, fixed_time(), false).unwrap();
    fail(&mut engine, &task, Scope::Repo).await;
    assert_eq!(
        engine.record(&sibling.id).unwrap().status,
        RunStatus::Cancelled
    );
    assert_eq!(engine.record(&other.id).unwrap().status, RunStatus::Queued);
    assert!(engine.global_stop().is_none());
    let status = engine.status().unwrap();
    let pause = &status["dispatch_suspensions"][0];
    assert_eq!(pause["scope"], "repo");
    assert_eq!(pause["key"], json!(task.repo));
    assert_eq!(pause["tasks"], json!([task.id, same.id]));
    engine.dispatch().await.unwrap();
    assert_eq!(
        engine.record(&other.id).unwrap().status,
        RunStatus::Starting
    );
    let mut restarted = engine_for(engine.paths.clone(), (*engine.config).clone());
    restarted.recover().await.unwrap();
    assert!(restarted.task_stop(&same).is_some());
    assert!(restarted.task_stop(&independent).is_none());
    assert_eq!(
        restarted.command(Command::ResumeDispatch).await.unwrap()["resumed"],
        false
    );
    let task_only = Command::ResumeScope {
        scope: "task".into(),
        key: task.id.clone(),
    };
    assert_eq!(
        restarted.command(task_only).await.unwrap()["resumed"],
        false
    );
    let resume = Command::ResumeScope {
        scope: "repo".into(),
        key: task.repo.display().to_string(),
    };
    assert_eq!(restarted.command(resume).await.unwrap()["resumed"], true);
    assert!(restarted.store.suspensions().unwrap().is_empty());
    assert!(restarted.task_stop(&same).is_none());
}

#[tokio::test]
async fn task_and_global_stops_need_separate_acknowledgements() {
    let (_root, mut engine, task) = fixture();
    let mut sibling = task.clone();
    sibling.id = "sibling".into();
    Arc::make_mut(&mut engine.config)
        .tasks
        .insert(sibling.id.clone(), sibling.clone());
    for _ in 0..3 {
        fail(&mut engine, &task, Scope::Task).await;
    }
    assert!(engine.task_stop(&sibling).is_none());
    assert!(
        engine
            .manual_task(&engine.config, &engine.task_config_errors, &task.id)
            .is_err()
    );
    for _ in 0..3 {
        fail_startup(&mut engine, &sibling).await;
    }
    let mut restarted = engine_for(engine.paths.clone(), (*engine.config).clone());
    restarted.recover().await.unwrap();
    assert!(restarted.global_stop().is_some());
    assert_eq!(
        restarted.command(Command::ResumeDispatch).await.unwrap()["resumed"],
        true
    );
    assert!(restarted.task_stop(&sibling).is_none());
    assert!(restarted.task_stop(&task).is_some());
    let resume = Command::ResumeScope {
        scope: "task".into(),
        key: task.id.clone(),
    };
    assert_eq!(restarted.command(resume).await.unwrap()["resumed"], true);
    assert!(restarted.store.suspensions().unwrap().is_empty());
}

#[tokio::test]
async fn invalid_task_keeps_its_override_and_does_not_disable_healthy_siblings() {
    let (_root, mut engine, task) = fixture();
    let text = format!(
        "[defaults]\nrepo='{}'\nbase_branch='main'\ntimezone='UTC'\n\
        [tasks.review]\nenabled=true\nprompt='Review'\nrrule='FREQ=DAILY'\ndtstart='2026-01-01T00:00:00'\n\
        [tasks.other]\nprompt='Inspect'\nrrule='FREQ=DAILY'\ndtstart='2026-01-01T00:00:00'\n",
        task.repo.display()
    );
    std::fs::write(&engine.paths.config, &text).unwrap();
    engine.reload(true).unwrap();
    let task = engine.config.tasks["review"].clone();
    let due = Utc::now() + TimeDelta::hours(3);
    engine.set_override(human_override(&task, due)).unwrap();
    for invalid in [
        "prompt=42",
        "prompt='Review'\ntimeout='bad'",
        "prompt='Review'\ntiemout='1h'",
    ] {
        std::fs::write(
            &engine.paths.config,
            text.replace("prompt='Review'", invalid),
        )
        .unwrap();
        assert!(config::load(&engine.paths.config).is_err());
        engine.reload(true).unwrap();
        let status = engine.status().unwrap();
        assert!(status["config_error"].is_null());
        assert!(status["task_config_errors"]["review"].is_string());
        let preview = |id: &str| Command::RunPreview { task_id: id.into() };
        assert!(engine.command(preview("review")).await.is_err());
        assert_eq!(
            engine.command(preview("other")).await.unwrap()["would_enqueue"],
            true
        );
        let explained = config::explain::load_for_scheduler(&engine.paths.config, "other").unwrap();
        assert_eq!(explained.task.prompt, "Inspect");
        assert_eq!(engine.store.overrides().unwrap().len(), 1);
    }
    std::fs::write(&engine.paths.config, text).unwrap();
    engine.reload(true).unwrap();
    assert!(engine.task_config_errors.is_empty());
    assert_eq!(engine.next_due[&task.id], Some(due));
    std::fs::write(&engine.paths.config, "[invalid").unwrap();
    engine.reload(true).unwrap();
    assert!(engine.config_error.is_some());
}
