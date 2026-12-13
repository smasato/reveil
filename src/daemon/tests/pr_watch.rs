use super::*;
use crate::{daemon::merged_pr::PullRequest, store::history::HistoryQuery};

const URL: &str = "https://github.com/example/project/pull/42";

async fn watched_run(engine: &mut Engine, task: &Task, root: &Path) -> RunRecord {
    Arc::make_mut(&mut engine.config)
        .tasks
        .get_mut(&task.id)
        .unwrap()
        .auto_clear_merged_pr = true;
    let (run, _) = finished_tern_run(engine, task, root, &[]);
    report(
        engine,
        &run,
        &json!({"outcome": "needs_attention", "summary": "review", "artifacts": [URL]}).to_string(),
    )
    .await
}

fn open_pr(run: &RunRecord, task: &Task) -> Value {
    json!({
        "url": URL, "state": "OPEN", "mergedAt": null, "headRefName": run.branch,
        "baseRefName": task.base_branch, "isCrossRepository": false,
    })
}

fn merge_pr(run: &RunRecord, task: &Task) -> Value {
    let mut pr = open_pr(run, task);
    pr["state"] = json!("MERGED");
    pr["mergedAt"] = json!(run.finished_at.unwrap() + TimeDelta::seconds(1));
    pr
}

async fn check(engine: &mut Engine, run: &RunRecord, value: Value) {
    engine
        .reconcile_pr(
            &run.id,
            run.updated_at,
            Ok(serde_json::from_value::<PullRequest>(value).unwrap()),
        )
        .await
        .unwrap();
}

async fn fail(engine: &mut Engine, run: &RunRecord) {
    engine
        .reconcile_pr(
            &run.id,
            run.updated_at,
            Err(eyre!("raw command error\nexample-token")),
        )
        .await
        .unwrap();
}

fn health(engine: &Engine, run: &RunRecord) -> Value {
    status_run(&engine.status().unwrap(), run)["pr_check"].clone()
}

fn pending(engine: &Engine) -> u64 {
    engine.status().unwrap()["outbox"]["pending"]
        .as_u64()
        .unwrap()
}

#[tokio::test]
async fn three_consecutive_pr_errors_alert_once_even_across_daemon_restart() {
    let (root, mut engine, task) = fixture();
    let run = watched_run(&mut engine, &task, root.path()).await;
    assert_eq!(health(&engine, &run), Value::Null);
    check(&mut engine, &run, open_pr(&run, &task)).await;
    let good = health(&engine, &run);
    let last_success = &good["last_success_at"];
    assert_eq!(good["state"], "waiting");
    assert_eq!(last_success, &good["checked_at"]);
    assert!(
        last_success
            .as_str()
            .unwrap()
            .parse::<DateTime<Utc>>()
            .is_ok()
    );

    for count in 1..=2 {
        fail(&mut engine, &run).await;
        let degraded = health(&engine, &run);
        assert_eq!(degraded["state"], "waiting");
        assert_eq!(degraded["failures"], count);
        assert_eq!(&degraded["last_success_at"], last_success);
        assert_eq!(pending(&engine), 0);
    }
    let paths = engine.paths.clone();
    let config = (*engine.config).clone();
    drop(engine);
    let mut engine = engine_for(paths, config);
    engine.recover().await.unwrap();
    fail(&mut engine, &run).await;
    let unavailable = health(&engine, &run);
    assert_eq!(unavailable["state"], "unavailable");
    assert_eq!(unavailable["reason"], "GitHub CLI check failed");
    assert_eq!(unavailable["failures"], 3);
    assert_eq!(&unavailable["last_success_at"], last_success);
    assert_eq!(pending(&engine), 1);
    let message = engine.pr_check_message(&run).unwrap().unwrap();
    assert!(message.contains("PR #42 check unavailable"));
    assert!(!message.contains("example-token"));

    // The same health is available to both ordinary and projected history.
    let history = engine
        .command(Command::History {
            task_id: None,
            limit: 1,
        })
        .await
        .unwrap();
    assert_eq!(history[0]["pr_check"], unavailable);
    assert_eq!(history[0]["auto_clear_candidate"], true);
    let page = engine
        .command(Command::HistoryPage(HistoryQuery {
            fields: Some(vec!["id".into(), "pr_check".into()]),
            limit: 1,
            ..Default::default()
        }))
        .await
        .unwrap();
    assert_eq!(
        page["runs"],
        json!([{"id": run.id, "pr_check": unavailable}])
    );

    let notice = engine.store.due_notice(Utc::now()).unwrap().unwrap();
    assert!(matches!(notice.notice, Notice::PrCheck { .. }));
    engine.store.remove_notice(notice.id).unwrap();
    fail(&mut engine, &run).await;
    assert_eq!(health(&engine, &run)["failures"], 4);
    assert_eq!(
        pending(&engine),
        0,
        "an ongoing outage does not alert again"
    );

    check(&mut engine, &run, open_pr(&run, &task)).await;
    let recovered = health(&engine, &run);
    assert_eq!(recovered["failures"], 0);
    assert_eq!(recovered["last_success_at"], recovered["checked_at"]);
    assert_eq!(recovered["reason"], Value::Null);
    for _ in 0..3 {
        fail(&mut engine, &run).await;
    }
    assert_eq!(pending(&engine), 1, "a later outage can alert again");
    check(&mut engine, &run, open_pr(&run, &task)).await;
    assert_eq!(pending(&engine), 0, "recovery cancels an undelivered alert");
}

#[tokio::test]
async fn incompatible_prs_keep_the_task_locked_and_need_manual_review() {
    let (root, mut engine, task) = fixture();
    let run = watched_run(&mut engine, &task, root.path()).await;
    for (key, value, reason) in [
        (
            "url",
            json!("https://github.com/other/project/pull/42"),
            "Pull request URL does not match",
        ),
        (
            "isCrossRepository",
            json!(true),
            "Pull request is from a fork",
        ),
        (
            "headRefName",
            json!("another-branch"),
            "Pull request head branch does not match",
        ),
        (
            "baseRefName",
            json!("wrong-base"),
            "Pull request base branch does not match",
        ),
        (
            "mergedAt",
            json!(run.finished_at.unwrap() - TimeDelta::seconds(1)),
            "Pull request was merged before this report",
        ),
    ] {
        let mut pr = merge_pr(&run, &task);
        pr[key] = value;
        check(&mut engine, &run, pr).await;
        let review = health(&engine, &run);
        assert_eq!(review["state"], "manual", "{key}");
        assert_eq!(review["reason"], reason);
        assert_eq!(review["failures"], 0);
        let case = engine.store.follow_timeline(&run.id, Utc::now()).unwrap();
        assert_eq!(case.members[0].reason.as_deref(), Some(reason));
        assert_eq!(pending(&engine), 1);
        assert!(
            engine
                .pr_check_message(&run)
                .unwrap()
                .unwrap()
                .contains(reason)
        );
    }
    let locked = engine.store.blocking(&task.id, None).unwrap().unwrap();
    assert_eq!(locked.id, run.id);
    assert_eq!(locked.updated_at, run.updated_at);
    assert_eq!(locked.summary, run.summary);
    let notice = engine.store.due_notice(Utc::now()).unwrap().unwrap();
    engine.store.remove_notice(notice.id).unwrap();
    fail(&mut engine, &run).await;
    assert_eq!(health(&engine, &run)["state"], "manual");
    let mut fork = open_pr(&run, &task);
    fork["isCrossRepository"] = json!(true);
    check(&mut engine, &run, fork).await;
    assert_eq!(pending(&engine), 0, "the same manual review is still open");
}

#[tokio::test]
async fn timeline_counts_only_the_time_a_pr_check_needs_a_person() {
    let (root, mut engine, task) = fixture();
    let run = watched_run(&mut engine, &task, root.path()).await;
    let mut fork = open_pr(&run, &task);
    fork["isCrossRepository"] = json!(true);
    check(&mut engine, &run, fork.clone()).await;
    let at = health(&engine, &run)["checked_at"]
        .as_str()
        .unwrap()
        .parse::<DateTime<Utc>>()
        .unwrap();
    check(&mut engine, &run, fork).await;
    let later = at + TimeDelta::minutes(10);
    let case = engine.store.follow_timeline(&run.id, later).unwrap();
    assert_eq!(case.human_wait.num_seconds(), 600);
    assert_eq!(
        case.members[0].reason.as_deref(),
        Some("Pull request is from a fork")
    );
    let waits = engine.store.events(&run.id).unwrap();
    assert_eq!(
        waits
            .iter()
            .filter(|event| event["kind"] == "human_wait")
            .count(),
        1
    );

    check(&mut engine, &run, open_pr(&run, &task)).await;
    let now = Utc::now();
    let recovered = engine.store.follow_timeline(&run.id, now).unwrap();
    let future = engine
        .store
        .follow_timeline(&run.id, now + TimeDelta::hours(1))
        .unwrap();
    assert_eq!(future.human_wait, recovered.human_wait);
    assert_eq!(future.members[0].reason, run.summary);
}

#[tokio::test]
async fn a_new_report_invalidates_the_old_check_and_cancels_its_notice() {
    let (root, mut engine, task) = fixture();
    let run = watched_run(&mut engine, &task, root.path()).await;
    let mut wrong = open_pr(&run, &task);
    wrong["headRefName"] = json!("another-branch");
    check(&mut engine, &run, wrong).await;
    let previous = health(&engine, &run);
    assert_eq!(pending(&engine), 1);

    let new_url = "https://github.com/example/project/pull/427";
    std::fs::write(
        &run.result_path,
        json!({"outcome": "needs_attention", "summary": "replacement", "artifacts": [new_url]})
            .to_string(),
    )
    .unwrap();
    // The file already changed, even before a new run snapshot is committed.
    check(&mut engine, &run, merge_pr(&run, &task)).await;
    assert!(!engine.record(&run.id).unwrap().released);
    assert_eq!(health(&engine, &run), previous);

    let mut replacement = run.clone();
    replacement.artifacts = vec![new_url.into()];
    replacement.report_stamp = file_stamp(&run.result_path).unwrap();
    replacement.updated_at += TimeDelta::seconds(1);
    engine
        .store
        .save(&replacement, "replacement report")
        .unwrap();
    assert_eq!(pending(&engine), 0);
    fail(&mut engine, &run).await;
    assert_eq!(health(&engine, &replacement), Value::Null);
    fail(&mut engine, &replacement).await;
    let checked = health(&engine, &replacement);
    assert_eq!(checked["failures"], 1);
    assert_eq!(checked["last_success_at"], Value::Null);
    assert_eq!(pending(&engine), 0);
}

#[tokio::test]
async fn a_verified_merge_waits_for_the_same_idle_session() {
    let (root, mut engine, task) = fixture();
    let run = watched_run(&mut engine, &task, root.path()).await;
    let path = run.target.as_ref().unwrap().launch_dir.join("state.json");
    let mut state: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    state["phase"] = json!("working");
    std::fs::write(&path, state.to_string()).unwrap();
    check(&mut engine, &run, merge_pr(&run, &task)).await;
    assert!(engine.store.blocking(&task.id, None).unwrap().is_some());
    assert_eq!(pending(&engine), 0);

    state["phase"] = json!("idle");
    std::fs::write(&path, state.to_string()).unwrap();
    check(&mut engine, &run, merge_pr(&run, &task)).await;
    assert!(engine.store.blocking(&task.id, None).unwrap().is_none());
    let released = engine.record(&run.id).unwrap();
    assert!(released.released && !released.tab_closed);
    assert!(engine.pr_check(&released).unwrap().is_none());
}
