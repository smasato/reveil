use super::*;

fn request(at: DateTime<Utc>, usd: f64) -> String {
    let mut line: Value =
        serde_json::from_str(&crate::costs::fixtures::reply("provider/test", 30, usd)).unwrap();
    line["timestamp"] = json!(at);
    format!("{line}\n")
}

async fn read_charges(engine: &mut Engine, task: &Task, now: DateTime<Utc>) {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            engine.refresh_budgets(now).await.unwrap();
            if !matches!(
                engine.budgets.block(task, now),
                Some(budget::Block::Checking)
            ) {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_poll_does_not_probe_or_launch_after_reaching_the_daily_budget() {
    let (_root, mut engine, mut task) = fixture();
    task.poll_interval_secs = Some(60);
    task.probe = vec!["exit 0".into()];
    task.budget = Some(Budget {
        daily_usd: Some(1.),
        weekly_usd: None,
    });
    Arc::make_mut(&mut engine.config)
        .tasks
        .insert(task.id.clone(), task.clone());
    engine.budgets = budget::Tracker::new(&engine.config);
    let now = Utc::now();
    let run = active_run(&mut engine, &task);
    std::fs::write(
        &run.native_session.as_ref().unwrap().value,
        request(now, 1.),
    )
    .unwrap();
    finish(
        &mut engine,
        &run,
        RunStatus::Success,
        "spent today's budget",
    );
    read_charges(&mut engine, &task, now).await;
    engine.reconcile_polls(now).unwrap();
    engine.start_due_polls(now).unwrap();
    assert!(engine.screen_workers.is_empty());
    assert_eq!(
        engine.polling_status(now).unwrap()[&task.id]["waiting"],
        "Waiting for task budget"
    );
    assert!(queued(&engine).is_empty());
}

#[tokio::test]
async fn a_loop_cannot_spend_past_the_budget_reached_by_its_parent() {
    let (_root, mut engine, mut task) = fixture();
    task.loop_limit = LoopLimit::Unlimited;
    task.budget = Some(Budget {
        daily_usd: Some(1.0),
        weekly_usd: None,
    });
    Arc::make_mut(&mut engine.config)
        .tasks
        .insert(task.id.clone(), task.clone());
    engine.budgets = budget::Tracker::new(&engine.config);
    let now = Utc::now();
    let mut run = engine.enqueue(&task, now, false).unwrap();
    engine.reserve_slot(&mut run, &task, None, now).unwrap();
    let run = working_run(&mut engine, run);
    std::fs::write(
        &run.native_session.as_ref().unwrap().value,
        request(now, 1.0),
    )
    .unwrap();
    report(
        &mut engine,
        &run,
        r#"{"outcome":"success","summary":"done"}"#,
    )
    .await;
    let child = queued(&engine).pop().unwrap();
    read_charges(&mut engine, &task, now).await;
    engine.dispatch().await.unwrap();
    let skipped = engine.record(&child.id).unwrap();
    assert_eq!(skipped.status, RunStatus::Skipped);
    assert!(skipped.summary.unwrap().contains("daily budget"));
    assert!(queued(&engine).is_empty());
}

#[tokio::test]
async fn ten_ten_cent_charges_reach_the_daily_dollar_limit() {
    check_dollar_limit(
        "daily",
        Budget {
            daily_usd: Some(1.0),
            weekly_usd: None,
        },
    )
    .await;
}

#[tokio::test]
async fn ten_ten_cent_charges_reach_the_weekly_dollar_limit() {
    check_dollar_limit(
        "weekly",
        Budget {
            daily_usd: None,
            weekly_usd: Some(1.0),
        },
    )
    .await;
}

async fn check_dollar_limit(period: &str, limits: Budget) {
    let (root, mut engine, mut task) = fixture();
    task.budget = Some(limits);
    Arc::make_mut(&mut engine.config)
        .tasks
        .insert(task.id.clone(), task.clone());
    engine.budgets = budget::Tracker::new(&engine.config);
    let now = Utc::now();
    let charge = request(now, 0.10);
    let run = active_run(&mut engine, &task);
    let transcript = &run.native_session.as_ref().unwrap().value;
    std::fs::write(transcript, charge.repeat(9)).unwrap();
    finish(&mut engine, &run, RunStatus::Success, "done");
    read_charges(&mut engine, &task, now).await;
    assert!(engine.budgets.block(&task, now).is_none());
    assert_eq!(engine.status().unwrap()["outbox"]["pending"], 0);

    // Exercise both addition within one conversation and across sessions.
    if period == "daily" {
        std::fs::write(transcript, charge.repeat(10)).unwrap();
        engine.budgets.invalidate(&task.id);
    } else {
        let last = active_run(&mut engine, &task);
        std::fs::write(&last.native_session.as_ref().unwrap().value, charge).unwrap();
        finish(&mut engine, &last, RunStatus::Success, "done");
    }
    read_charges(&mut engine, &task, now).await;
    let account = engine.budgets.status(&engine.config, now);
    assert_eq!(account[&task.id]["spent"][format!("{period}_usd")], 1.0);
    engine.fire(&task, now, now, false).unwrap();
    let latest = engine.store.history(Some(&task.id), 1).unwrap();
    assert_eq!(latest[0].status, RunStatus::Skipped);
    engine.stop_notifications().await;
    let alerts = std::fs::read_to_string(tern_state(root.path()).join("notify.log")).unwrap();
    assert!(
        alerts.contains(&format!("{period} budget reached")),
        "{alerts}"
    );
}

#[tokio::test]
async fn new_charges_pause_automatic_work_but_not_manual_runs_and_notify_once_across_restarts() {
    let (root, mut engine, mut task) = fixture();
    let now = Utc::now();
    task.model = Some("anthropic/claude-opus-5-5".into());
    task.follow_up = true;
    task.budget = Some(Budget {
        daily_usd: Some(1.5),
        weekly_usd: Some(2.0),
    });
    with_usage(&mut engine, &[&task], 60.0, now + TimeDelta::minutes(90));
    engine.budgets = budget::Tracker::new(&engine.config);
    read_charges(&mut engine, &task, now).await;
    assert!(engine.budgets.block(&task, now).is_none());
    let run = active_run(&mut engine, &task);
    let transcript = &run.native_session.as_ref().unwrap().value;
    std::fs::write(transcript, request(now, 1.5)).unwrap();
    finish(&mut engine, &run, RunStatus::Success, "done");
    let queued_run = engine.enqueue(&task, now, false).unwrap();
    assert_eq!(
        wait_kinds(&engine.status().unwrap(), &queued_run),
        ["budget"]
    );
    engine.dispatch().await.unwrap();
    assert_eq!(status(&engine, &queued_run), RunStatus::Queued);
    read_charges(&mut engine, &task, now).await;
    let snapshot = engine.status().unwrap();
    let account = &snapshot["budgets"][&task.id];
    assert_eq!(account["state"], "exceeded");
    assert_eq!(account["spent"]["daily_usd"], 1.5);
    assert_eq!(account["spent"]["incomplete"], false);
    engine.dispatch().await.unwrap();
    assert_eq!(status(&engine, &queued_run), RunStatus::Skipped);
    let facts = engine.store.run_facts(now - TimeDelta::seconds(1)).unwrap();
    assert_eq!(
        facts.last().unwrap().reason,
        Some(crate::store::insights::OutcomeReason::BudgetExceeded)
    );
    assert!(
        engine
            .record(&queued_run.id)
            .unwrap()
            .summary
            .unwrap()
            .contains("daily budget")
    );
    engine
        .next_due
        .insert(task.id.clone(), Some(now + TimeDelta::hours(3)));
    engine.pull_forward(now).unwrap();
    assert!(queued(&engine).is_empty());
    assert!(engine.pulled.is_empty());
    let check = FollowUp {
        task_id: task.id.clone(),
        key: "ci".into(),
        reason: "Check CI".into(),
        reference: None,
        due_at: now,
        expires_at: now + TimeDelta::days(2),
        source_run: run.id,
        attempt: 1,
    };
    engine.store.put_follow_up(&task, &check, now).unwrap();
    engine.dispatch().await.unwrap();
    assert_eq!(engine.store.follow_ups(&task).unwrap(), [check]);
    engine.stop_notifications().await;

    let mut engine = engine_for(engine.paths.clone(), (*engine.config).clone());
    read_charges(&mut engine, &task, now).await;
    engine.stop_notifications().await;
    let alerts = std::fs::read_to_string(tern_state(root.path()).join("notify.log")).unwrap();
    assert_eq!(alerts.lines().count(), 1, "{alerts}");
    assert!(alerts.contains("daily budget reached"));
    let manual = engine.enqueue(&task, now, true).unwrap();
    engine.dispatch().await.unwrap();
    assert_eq!(status(&engine, &manual), RunStatus::Starting);
}

#[tokio::test]
async fn week_and_day_reset_at_local_midnight_across_dst_without_recounting_a_resumed_session() {
    let (_root, mut engine, mut task) = fixture();
    task.timezone = "America/New_York".into();
    task.budget = Some(Budget {
        daily_usd: Some(1.5),
        weekly_usd: Some(2.0),
    });
    Arc::make_mut(&mut engine.config)
        .tasks
        .insert(task.id.clone(), task.clone());
    engine.budgets = budget::Tracker::new(&engine.config);
    // The Sunday that the clock goes back has two different 01:30s.
    let first: DateTime<Utc> = "2025-11-02T05:30:00Z".parse().unwrap();
    let second = first + TimeDelta::hours(1);
    let run = active_run(&mut engine, &task);
    let transcript = &run.native_session.as_ref().unwrap().value;
    let previous = first - TimeDelta::hours(2);
    let old = first - TimeDelta::days(7);
    std::fs::write(
        transcript,
        request(old, 80.0) + &request(previous, 1.0) + &request(first, 0.5) + &request(second, 0.5),
    )
    .unwrap();
    finish(&mut engine, &run, RunStatus::Success, "done");
    let mut duplicate = engine.record(&run.id).unwrap();
    duplicate.id = "another-reference".into();
    engine.persist(&mut duplicate, "same transcript").unwrap();
    read_charges(&mut engine, &task, second).await;
    let data = engine.budgets.status(&engine.config, second);
    assert_eq!(data[&task.id]["spent"]["daily_usd"], 1.0);
    assert_eq!(data[&task.id]["spent"]["weekly_usd"], 2.0);
    assert!(
        matches!(engine.budgets.block(&task, second), Some(budget::Block::Exceeded(reason)) if reason.contains("weekly"))
    );
    let monday = "2025-11-03T05:00:00Z".parse().unwrap();
    read_charges(&mut engine, &task, monday).await;
    assert!(engine.budgets.block(&task, monday).is_none());
    assert_eq!(
        engine.budgets.status(&engine.config, monday)[&task.id]["spent"]["weekly_usd"],
        0.0
    );
    engine.stop_notifications().await;
}
