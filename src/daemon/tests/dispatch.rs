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
model = 'provider/saved'
thinking = 'medium'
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
async fn a_manual_run_binds_the_reviewed_machines_and_placement_policy() {
    let (_root, mut engine, task) = fixture();
    let config = format!(
        "[settings]\nworker_id = 'mini'\n[delegation]\nplacement = 'preferred'\n{}\nworkers = ['studio', 'laptop']\n",
        manual_config(&task).replace("preflight = ['private command']", "probe = ['true']")
    );
    std::fs::write(&engine.paths.config, &config).unwrap();
    let preview = engine
        .query(Command::RunPreview {
            task_id: task.id.clone(),
        })
        .unwrap();
    assert_eq!(preview["worker_id"], "mini");
    assert_eq!(preview["preferred_workers"], json!(["studio", "laptop"]));
    assert_eq!(preview["workers"][0]["id"], "mini");
    assert_eq!(preview["placement"], "preferred");
    for (old, new, field) in [
        ("'studio', 'laptop'", "'laptop', 'studio'", "workers"),
        ("'preferred'", "'load'", "delegation.placement"),
        ("'mini'", "'other'", "worker_id"),
    ] {
        std::fs::write(&engine.paths.config, config.replace(old, new)).unwrap();
        let error = engine
            .command(Command::RunIfCurrent {
                task_id: task.id.clone(),
                guard: serde_json::from_value(preview["guard"].clone()).unwrap(),
            })
            .await
            .unwrap_err();
        let cause = error.downcast_ref::<CommandError>().unwrap();
        assert!(matches!(cause.code, ErrorCode::StateChanged), "{error:#}");
        assert!(cause.message.contains(field), "{error:#}");
    }
    assert!(engine.store.history(None, 1).unwrap().is_empty());
    std::fs::write(&engine.paths.config, &config).unwrap();
    let queued = engine
        .command(Command::RunIfCurrent {
            task_id: task.id.clone(),
            guard: serde_json::from_value(preview["guard"].clone()).unwrap(),
        })
        .await
        .unwrap();
    std::fs::write(
        &engine.paths.config,
        config.replace("'preferred'", "'load'"),
    )
    .unwrap();
    engine.reload(true).unwrap();
    let saved = engine.record(queued["id"].as_str().unwrap()).unwrap();
    assert_eq!(saved.status, RunStatus::Cancelled);
    assert!(saved.summary.unwrap().contains("delegation.placement"));
}

#[tokio::test]
async fn disabling_screening_cancels_only_unchecked_remote_pins_on_reload() {
    for (check, worker) in [
        ("probe", "studio"),
        ("preflight", "studio"),
        ("probe", "mini"),
    ] {
        let (_root, mut engine, task) = fixture();
        let config = format!(
            "[settings]\nworker_id = 'mini'\nmax_preflight_concurrent = 1\n{}",
            manual_config(&task)
                .replace(
                    "preflight = ['private command']",
                    &format!("{check} = ['true']")
                )
                .replace("resources = ['web']", "workers = ['studio']")
        );
        std::fs::write(&engine.paths.config, &config).unwrap();
        let queued = engine
            .request_run(
                &task.id,
                ModelSettings::default(),
                None,
                Some(worker),
                None,
                false,
            )
            .unwrap();
        let id = queued["id"].as_str().unwrap();
        std::fs::write(
            &engine.paths.config,
            config.replace(
                "max_preflight_concurrent = 1",
                "max_preflight_concurrent = 0",
            ),
        )
        .unwrap();
        engine.observation_failed = true;
        engine.reload(true).unwrap();
        let run = engine.record(id).unwrap();
        if worker == "mini" {
            assert_eq!(run.status, RunStatus::Queued);
            engine.observation_failed = false;
            engine.dispatch().await.unwrap();
            let local = engine.record(id).unwrap();
            assert_eq!(local.status, RunStatus::Starting);
            assert_eq!(local.worker_id.as_deref(), Some("mini"));
        } else {
            assert_eq!(run.status, RunStatus::Cancelled);
            assert!(run.released && run.started_at.is_none());
            assert_eq!(run.requested_worker.as_deref(), Some(worker));
            let summary = run.summary.unwrap();
            assert!(summary.contains(worker) && summary.contains("max_preflight_concurrent"));
            assert!(engine.store.blocking(&task.id, None).unwrap().is_none());
            assert!(!engine.paths.run_dir(id).exists());
        }
    }
}

fn offer_studio(engine: &mut Engine) -> crate::model::delegation::Reply {
    use crate::model::delegation::{PROTOCOL, Request};
    let request = Request {
        protocol: PROTOCOL,
        worker: "studio".into(),
        capacity: 1,
        unavailable: None,
        low_providers: Vec::new(),
        local_resources: BTreeMap::new(),
        load: None,
        runs: Vec::new(),
        refused: BTreeMap::new(),
    };
    engine.worker_sync(request, Utc::now()).unwrap()
}

#[tokio::test]
async fn pinned_work_reserves_screening_before_a_follow_up_and_lends_only_after_checks() {
    let (_root, mut engine, mut task) = fixture();
    let config = Arc::make_mut(&mut engine.config);
    config.settings.worker_id = Some("mini".into());
    config.settings.max_preflight_concurrent = 1;
    task.probe = vec!["true".into()];
    task.workers = vec!["studio".into()];
    config.tasks.insert(task.id.clone(), task.clone());
    let mut follow = task.clone();
    follow.id = "follow".into();
    follow.follow_up = true;
    follow.workers.clear();
    config.tasks.insert(follow.id.clone(), follow.clone());
    let source = active_run(&mut engine, &follow);
    finish(
        &mut engine,
        &source,
        RunStatus::Success,
        "requested a check",
    );
    let now = Utc::now();
    let check = FollowUp {
        task_id: follow.id.clone(),
        key: "ci".into(),
        source_run: source.id,
        reason: "Check CI".into(),
        reference: None,
        due_at: now,
        expires_at: now + TimeDelta::hours(1),
        attempt: 1,
    };
    engine.store.put_follow_up(&follow, &check, now).unwrap();
    let run = engine
        .queue(
            &task,
            now,
            queue::Source::Manual {
                guard: task.manual_guard(&engine.config.settings),
                settings: None,
                worker: Some("studio".into()),
            },
        )
        .unwrap();
    assert_eq!(
        engine.awaited_worker(&run, &task, now).unwrap().as_deref(),
        Some("studio")
    );
    assert!(offer_studio(&mut engine).assignment.is_none());
    let status = engine.status().unwrap();
    assert_eq!(status["runs"][0]["waiting"], json!([]));
    assert_eq!(status["follow_ups"][0]["wait"]["kind"], "preflight");
    assert_eq!(status["follow_ups"][0]["wait"]["blockers"], json!([run.id]));

    let (tx, mut rx) = mpsc::channel(8);
    engine.worker_tx = tx;
    engine.dispatch().await.unwrap();
    assert!(offer_studio(&mut engine).assignment.is_none());
    let status = engine.status().unwrap();
    assert_eq!(status["runs"][0]["preflight"], "running");
    assert_eq!(status["follow_ups"][0]["wait"]["blockers"], json!([run.id]));
    tokio::time::timeout(Duration::from_secs(30), async {
        while !engine.screen_workers.is_empty() {
            engine.worker_event(rx.recv().await.unwrap()).await.unwrap();
        }
    })
    .await
    .unwrap();
    let status = engine.status().unwrap();
    assert_eq!(status["runs"][0]["waiting"][0]["kind"], "worker");
    assert_eq!(status["follow_ups"][0]["wait"]["kind"], "ready");
    Arc::make_mut(&mut engine.config)
        .settings
        .max_preflight_concurrent = 0;
    engine.recheck_manual_queue(Utc::now()).unwrap();
    let assignment = offer_studio(&mut engine).assignment.unwrap();
    assert_eq!(assignment.run.id, run.id);
    assert_eq!(assignment.run.worker_id.as_deref(), Some("studio"));
}

#[tokio::test]
async fn automatic_work_without_screening_slots_obeys_local_quota_despite_a_willing_worker() {
    let (_root, mut engine, mut task) = fixture();
    let config = Arc::make_mut(&mut engine.config);
    config.settings.worker_id = Some("mini".into());
    config.settings.max_preflight_concurrent = 0;
    task.preflight = vec!["true".into()];
    task.workers = vec!["studio".into()];
    task.model = Some("anthropic/claude-opus-5-5".into());
    with_usage(&mut engine, &[&task], 0.0, Utc::now() + TimeDelta::hours(1));
    let run = engine.enqueue(&task, Utc::now(), false).unwrap();
    assert!(offer_studio(&mut engine).assignment.is_none());
    let view = engine.status().unwrap();
    assert_eq!(view["runs"][0]["waiting"][0]["kind"], "usage");
    engine.dispatch().await.unwrap();
    assert_eq!(status(&engine, &run), RunStatus::Skipped);
    assert!(engine.overrides[&task.id].usage_deferred);
}

fn run_once(engine: &Engine, task: &Task, settings: ModelSettings) -> Command {
    let preview = engine
        .query(Command::RunPreview {
            task_id: task.id.clone(),
        })
        .unwrap();
    Command::RunWithSettings {
        task_id: task.id.clone(),
        guard: serde_json::from_value(preview["guard"].clone()).unwrap(),
        settings,
    }
}

#[tokio::test]
async fn a_one_run_selection_is_validated_and_bound_to_the_original_task() {
    let (_root, mut engine, task) = fixture();
    let text = manual_config(&task);
    std::fs::write(&engine.paths.config, &text).unwrap();
    let once = ModelSettings {
        model: Some("provider/once".into()),
        thinking: Some("xhigh".into()),
    };
    for invalid in [
        ModelSettings {
            model: Some("two words".into()),
            thinking: None,
        },
        ModelSettings {
            model: None,
            thinking: Some("higher".into()),
        },
    ] {
        let request = run_once(&engine, &task, invalid);
        let error = engine.command(request).await.unwrap_err();
        assert!(matches!(
            error.downcast_ref::<CommandError>().unwrap().code,
            ErrorCode::InvalidArguments
        ));
    }

    let request = run_once(&engine, &task, once.clone());
    let changed = text.replace("provider/saved", "provider/new");
    std::fs::write(&engine.paths.config, &changed).unwrap();
    let error = engine.command(request).await.unwrap_err();
    let cause = error.downcast_ref::<CommandError>().unwrap();
    assert!(matches!(cause.code, ErrorCode::StateChanged));
    assert!(cause.message.contains("model"), "{error:#}");
    assert!(engine.store.history(None, 1).unwrap().is_empty());

    std::fs::write(&engine.paths.config, &text).unwrap();
    let request = run_once(&engine, &task, once.clone());
    let competing = run_once(&engine, &task, once);
    let response = engine.command(request).await.unwrap();
    let id = response["id"].as_str().unwrap();
    let error = engine.command(competing).await.unwrap_err();
    let cause = error.downcast_ref::<CommandError>().unwrap();
    assert!(matches!(cause.code, ErrorCode::TaskLocked));
    assert_eq!(cause.blocking_run_id.as_deref(), Some(id));

    // A queued run stays bound to the saved model even when it would
    // start with a different one and the backend is unavailable.
    std::fs::write(&engine.paths.config, changed).unwrap();
    engine.observation_failed = true;
    engine.reload(true).unwrap();
    let cancelled = engine.record(id).unwrap();
    assert_eq!(cancelled.status, RunStatus::Cancelled);
    assert!(cancelled.released && cancelled.started_at.is_none());
    assert!(cancelled.summary.unwrap().contains("model"));
}

#[tokio::test]
async fn restarting_cancels_the_pending_run_but_preserves_its_settings_in_history() {
    let (_root, mut engine, task) = fixture();
    std::fs::write(&engine.paths.config, manual_config(&task)).unwrap();
    let request = run_once(&engine, &task, ModelSettings::default());
    let response = engine.command(request).await.unwrap();
    let guard = engine.config.tasks[&task.id].manual_guard(&engine.config.settings);
    let id = response["id"].as_str().unwrap();
    let settings = json!({"model": null, "thinking": null});

    let mut restarted = engine_for(
        engine.paths.clone(),
        config::load(&engine.paths.config).unwrap(),
    );
    restarted.recover().await.unwrap();
    let snapshot = restarted
        .query(Command::ShowPage(
            crate::store::history::ShowQuery::snapshot(id, None),
        ))
        .unwrap();
    assert_eq!(snapshot["run"]["status"], "cancelled");
    assert_eq!(snapshot["origin"]["kind"], "manual_queued");
    assert_eq!(snapshot["origin"]["settings"], settings);
    let events = restarted.store.events(id).unwrap();
    assert_eq!(events[0]["settings"], settings);
    assert_eq!(events[0]["guard"], serde_json::to_value(guard).unwrap());
}

#[tokio::test]
async fn a_queued_selection_reaches_tern_after_reopening_the_store_without_leaking() {
    use std::os::unix::fs::PermissionsExt;

    async fn dispatch_one(engine: &mut Engine) {
        let (tx, mut rx) = mpsc::channel(8);
        engine.worker_tx = tx;
        engine.dispatch().await.unwrap();
        assert_eq!(engine.workers.len(), 1);
        // The worker runs several Git processes, which a busy machine delays.
        tokio::time::timeout(Duration::from_secs(30), async {
            while !engine.workers.is_empty() {
                engine.worker_event(rx.recv().await.unwrap()).await.unwrap();
            }
        })
        .await
        .unwrap();
    }

    let (root, mut engine, task) = fixture();
    let repo = worktree::tests::repo_with_origin(root.path());
    let head = std::process::Command::new("git")
        .current_dir(repo)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    assert!(head.status.success());
    let head = std::str::from_utf8(&head.stdout).unwrap().trim();
    let wt = root.path().join("wt");
    // The worker records the inode of the Git pointer before starting Tern.
    std::fs::write(
        &wt,
        r#"#!/bin/sh
set -e
dir=$(mktemp -d "$PWD/../checkout.XXXXXX")
git init -q -b "$3" --separate-git-dir="$dir.git" "$dir"
printf '{"path":"%s"}\n' "$dir"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&wt, std::fs::Permissions::from_mode(0o755)).unwrap();
    engine.tools = Tools {
        wt,
        ..Tools::default()
    };
    let text = manual_config(&task).replace("private command", "true");
    std::fs::write(&engine.paths.config, &text).unwrap();
    let request = run_once(
        &engine,
        &task,
        ModelSettings {
            model: Some("provider/once".into()),
            thinking: None,
        },
    );
    let response = engine.command(request).await.unwrap();
    let once = engine.record(response["id"].as_str().unwrap()).unwrap();

    let holder = holding(&mut engine, &task, "holder", &["web"]);
    let held = active_run(&mut engine, &holder);
    engine.dispatch().await.unwrap();
    let queued = engine.record(&once.id).unwrap();
    assert_eq!(queued.status, RunStatus::Queued);
    assert!(queued.summary.unwrap().contains("waiting for resource"));
    engine.store = Store::open(&engine.paths.database).unwrap();
    finish(&mut engine, &held, RunStatus::Success, "resource released");

    let omp_arguments = |pane: &str| {
        std::fs::read_to_string(
            tern_state(root.path())
                .join("panes")
                .join(pane)
                .join("argv"),
        )
        .unwrap()
    };
    dispatch_one(&mut engine).await;
    let arguments = omp_arguments("101");
    assert!(
        arguments.trim_end().ends_with(" --model provider/once"),
        "{arguments}"
    );
    assert!(!arguments.contains(" --thinking "), "{arguments}");
    let events = engine.store.events(&once.id).unwrap();
    assert!(events.iter().any(|event| {
        event["kind"] == "agent_launch_requested"
            && event["settings"] == json!({"model": "provider/once", "thinking": null})
    }));
    assert!(
        events
            .iter()
            .any(|event| { event["kind"] == "worktree_prepared" && event["base_sha"] == head })
    );
    let launch = events
        .iter()
        .find(|event| event["kind"] == "launch")
        .unwrap();
    assert_eq!(
        launch["fingerprint"],
        engine.config.tasks[&task.id].execution_fingerprint()
    );
    finish(
        &mut engine,
        &once,
        RunStatus::Failed,
        "stand-in launcher exited",
    );

    let manual = engine
        .command(Command::Run {
            task_id: task.id.clone(),
        })
        .await
        .unwrap();
    let manual = engine.record(manual["id"].as_str().unwrap()).unwrap();
    dispatch_one(&mut engine).await;
    let arguments = omp_arguments("102");
    assert!(
        arguments
            .trim_end()
            .ends_with(" --model provider/saved --thinking medium"),
        "{arguments}"
    );
    assert!(!arguments.contains("provider/once"), "{arguments}");
    let events = engine.store.events(&manual.id).unwrap();
    assert!(events[0]["settings"].is_null());
    assert!(events.iter().any(|event| {
        event["kind"] == "agent_launch_requested"
            && event["settings"] == json!({"model": "provider/saved", "thinking": "medium"})
    }));
    finish(
        &mut engine,
        &manual,
        RunStatus::Failed,
        "stand-in launcher exited",
    );

    let defaults = text
        .replace("enabled = false", "enabled = true")
        .replace("model = 'provider/saved'\n", "")
        .replace("thinking = 'medium'\n", "");
    std::fs::write(&engine.paths.config, defaults).unwrap();
    engine.reload(true).unwrap();
    let task = engine.config.tasks[&task.id].clone();
    let scheduled = engine.enqueue(&task, Utc::now(), false).unwrap();
    dispatch_one(&mut engine).await;
    let arguments = omp_arguments("103");
    assert!(
        !arguments.contains(" --model ") && !arguments.contains(" --thinking "),
        "{arguments}"
    );
    assert!(
        engine
            .store
            .events(&scheduled.id)
            .unwrap()
            .iter()
            .any(|event| {
                event["kind"] == "agent_launch_requested"
                    && event["settings"] == json!({"model": null, "thinking": null})
            })
    );
    finish(
        &mut engine,
        &scheduled,
        RunStatus::Failed,
        "stand-in launcher exited",
    );

    // Three stand-in launches failed in a row, which suspends dispatch.
    engine.command(Command::ResumeDispatch).await.unwrap();
    // A check requested by a one-off run uses the task's settings again.
    std::fs::write(
        &engine.paths.config,
        text.replace("enabled = false", "enabled = true\nfollow_up = true"),
    )
    .unwrap();
    let request = run_once(
        &engine,
        &task,
        ModelSettings {
            model: Some("provider/once".into()),
            thinking: None,
        },
    );
    let response = engine.command(request).await.unwrap();
    let mut once = engine.record(response["id"].as_str().unwrap()).unwrap();
    let task = engine.config.tasks[&task.id].clone();
    engine
        .reserve_slot(&mut once, &task, None, Utc::now())
        .unwrap();
    let once = working_run(&mut engine, once);
    report(
        &mut engine,
        &once,
        r#"{"outcome":"success","summary":"done",
            "follow_up":{"key":"ci","after":"2h","reason":"Recheck CI"}}"#,
    )
    .await;
    let mut check = engine.store.follow_ups(&task).unwrap().pop().unwrap();
    assert_eq!(check.source_run, once.id);
    engine.store.delete_follow_up(&task.id, &check.key).unwrap();
    check.due_at = Utc::now();
    engine
        .store
        .put_follow_up(&task, &check, check.due_at)
        .unwrap();
    dispatch_one(&mut engine).await;
    let arguments = omp_arguments("104");
    assert!(
        arguments
            .trim_end()
            .ends_with(" --model provider/saved --thinking medium"),
        "{arguments}"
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

#[test]
fn freshness_inputs_are_omitted_only_when_the_frame_would_exceed_the_limit() {
    let status = json!({"freshness": {"review": {}}, "runs": []});
    let reply = |extra| {
        let mut result = status.clone();
        if extra {
            result["freshness_inputs"] =
                json!({"review":{"enabled":true,"next":null,"max_unchecked_secs":null}});
        }
        RpcResponse {
            id: "request".into(),
            result: Some(result),
            error: None,
            error_code: None,
            blocking_run_id: None,
        }
    };
    let plain = reply_bytes(reply(false), false, MAX_REPLY_BYTES).unwrap();
    let extended = reply_bytes(reply(true), true, MAX_REPLY_BYTES).unwrap();
    let size = extended.len() as u64;
    assert!(extended.len() > plain.len());
    assert_eq!(reply_bytes(reply(true), true, size).unwrap(), extended);
    assert_eq!(reply_bytes(reply(true), true, size - 1).unwrap(), plain);
    assert_eq!(reply_bytes(reply(true), true, 1).unwrap(), plain);
}

#[tokio::test]
async fn freshness_inputs_are_opt_in_even_while_waiting_for_tern() {
    let (_root, mut engine, task) = fixture();
    let paths = engine.paths.clone();
    let next = Utc::now() + TimeDelta::days(1);
    engine.next_due.insert(task.id.clone(), Some(next));
    Arc::make_mut(&mut engine.config)
        .tasks
        .get_mut(&task.id)
        .unwrap()
        .max_unchecked_secs = Some(3600);
    let listener = SocketGuard::bind(&paths.socket).unwrap();
    let (writes, queued) = mpsc::channel(1);
    let (queries, rx) = mpsc::channel(1);
    engine.query_rx = rx;
    let (stop, stopped) = oneshot::channel();
    let server = tokio::spawn(serve(listener, writes, queries, stopped));
    let inspect = async {
        let normal = crate::ipc::call(&paths, Command::Status).await.unwrap();
        assert!(normal.get("freshness_inputs").is_none());
        let status = crate::ipc::status_with_freshness_inputs(&paths)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            status["freshness_inputs"][&task.id],
            json!({
                "enabled":true, "max_unchecked_secs":3600, "next":next
            })
        );
        assert_eq!(status["freshness"], normal["freshness"]);
    };
    tokio::time::timeout(Duration::from_secs(3), engine.during_tern(inspect))
        .await
        .unwrap()
        .unwrap();
    stop_serving(server, stop, queued).await;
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
        assert_eq!(read(Command::ClaimList).await.unwrap()["claims"], json!([]));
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

#[tokio::test]
async fn claim_list_returns_held_items_while_a_writer_waits() {
    let (_root, mut engine, task) = fixture();
    let run = active_run(&mut engine, &task);
    let acquired = engine
        .command(Command::ClaimAcquire {
            key: "issue:42".into(),
            run_id: run.id.clone(),
            note: Some("was open".into()),
            take_over: None,
        })
        .await
        .unwrap();
    assert_eq!(acquired["acquired"], true);

    let paths = engine.paths.clone();
    let listener = SocketGuard::bind(&paths.socket).unwrap();
    let (writes, mut queued) = mpsc::channel(1);
    let (queries, rx) = mpsc::channel(1);
    engine.query_rx = rx;
    let (stop, stopped) = oneshot::channel();
    let server = tokio::spawn(serve(listener, writes, queries, stopped));
    let release = {
        let paths = paths.clone();
        tokio::spawn(async move {
            crate::ipc::call(
                &paths,
                Command::ClaimRelease {
                    key: "issue:42".into(),
                    run_id: Some(run.id),
                    force: false,
                },
            )
            .await
        })
    };
    let inspect = async {
        let writer = queued.recv().await.unwrap();
        let listed = crate::ipc::call(&paths, Command::ClaimList).await.unwrap();
        assert_eq!(listed["claims"], json!([acquired["claim"]]));
        assert_eq!(listed["claims"][0]["abandoned"], false);
        assert!(!release.is_finished());
        writer
    };
    let writer = tokio::time::timeout(Duration::from_secs(3), engine.during_tern(inspect))
        .await
        .unwrap()
        .unwrap();
    let result = engine.command(writer.command).await.unwrap();
    writer.reply.send(Ok(result)).unwrap();
    assert_eq!(release.await.unwrap().unwrap()["released"], true);
    assert_eq!(
        engine.command(Command::ClaimList).await.unwrap()["claims"],
        json!([])
    );
    stop_serving(server, stop, queued).await;
}
