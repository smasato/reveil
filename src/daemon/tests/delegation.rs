use super::*;
use crate::model::delegation::{Link, Load, Order, PROTOCOL, Placement, Progress, Reply, Request};

const GRACE: i64 = 3600;

/// The origin `mini`, whose task prefers the worker `studio`.
fn origin() -> (tempfile::TempDir, Engine, Task) {
    let (root, mut engine, task) = fixture();
    let config = Arc::make_mut(&mut engine.config);
    config.settings.worker_id = Some("mini".into());
    config.settings.delegation.grace_secs = GRACE as u64;
    let task = config.tasks.get_mut(&task.id).unwrap();
    task.workers = vec!["studio".into()];
    let task = task.clone();
    (root, engine, task)
}

fn request(capacity: usize, runs: Vec<Progress>) -> Request {
    Request {
        protocol: PROTOCOL,
        worker: "studio".into(),
        capacity,
        unavailable: None,
        low_providers: Vec::new(),
        local_resources: BTreeMap::new(),
        load: None,
        runs,
        refused: BTreeMap::new(),
    }
}

fn sync(engine: &mut Engine, capacity: usize, runs: Vec<Progress>) -> Reply {
    engine
        .worker_sync(request(capacity, runs), Utc::now())
        .unwrap()
}

/// What the worker says about `run` once its agent works.
fn working(run: &RunRecord) -> Progress {
    Progress {
        id: run.id.clone(),
        paused: false,
        awaiting_stop: false,
        status: RunStatus::Working,
        branch: "omp/1-review".into(),
        started_at: Some(fixed_time()),
        deadline: None,
        finished_at: None,
        summary: None,
        approval: None,
        segment: 0,
        prompt_submitted: true,
        saw_activity: true,
        released: false,
        published: false,
        previous: None,
        report_pending: false,
        report: None,
    }
}

fn reported(run: &RunRecord, status: RunStatus, report: &str) -> Progress {
    Progress {
        status,
        finished_at: Some(fixed_time() + TimeDelta::minutes(5)),
        summary: Some("as the worker read it".into()),
        report: Some(report.into()),
        ..working(run)
    }
}

/// A scheduled run that `studio` accepted and works on.
fn lent(engine: &mut Engine, task: &Task) -> RunRecord {
    sync(engine, 1, Vec::new());
    let run = engine.enqueue(task, Utc::now(), false).unwrap();
    let reply = sync(engine, 1, Vec::new());
    assert_eq!(reply.assignment.unwrap().run.id, run.id);
    sync(engine, 0, vec![working(&run)]);
    engine.record(&run.id).unwrap()
}

/// Make the last exchange with `studio` older than any grace period.
fn silence(engine: &mut Engine, run: &RunRecord) {
    let old = Utc::now() - TimeDelta::seconds(GRACE) - TimeDelta::minutes(10);
    engine.lending.loans.get_mut(&run.id).unwrap().contact = old;
    engine.lending.since = Some(old);
}

fn runs_of(engine: &Engine, task: &Task) -> Vec<RunRecord> {
    engine.store.history(Some(&task.id), 10).unwrap()
}

#[tokio::test]
async fn a_run_waits_only_for_a_worker_that_can_take_it() {
    let (_root, mut engine, task) = origin();
    let run = engine.enqueue(&task, Utc::now(), false).unwrap();
    let awaited = |engine: &Engine| engine.awaited_worker(&run, &task, Utc::now()).unwrap();
    assert_eq!(awaited(&engine), None, "it has never reported");

    engine
        .worker_sync(request(0, Vec::new()), Utc::now())
        .unwrap();
    assert_eq!(awaited(&engine), None, "it has no room");

    let past = Utc::now() - TimeDelta::minutes(5);
    engine.dispatch().await.unwrap();
    assert_eq!(
        engine.record(&run.id).unwrap().worker_id.as_deref(),
        Some("mini")
    );

    let (_root, mut engine, task) = origin();
    engine.worker_sync(request(1, Vec::new()), past).unwrap();
    let run = engine.enqueue(&task, Utc::now(), false).unwrap();
    let awaited = |engine: &Engine| engine.awaited_worker(&run, &task, Utc::now()).unwrap();
    assert_eq!(awaited(&engine), None, "it stopped reporting");
}

#[tokio::test]
async fn an_available_worker_gets_the_run_and_a_lost_reply_is_repeated() {
    let (_root, mut engine, task) = origin();
    sync(&mut engine, 1, Vec::new());
    let run = engine.enqueue(&task, Utc::now(), false).unwrap();
    engine.dispatch().await.unwrap();
    let waiting = engine.record(&run.id).unwrap();
    assert_eq!(
        (waiting.status, waiting.worker_id),
        (RunStatus::Queued, None)
    );
    let status = engine.status().unwrap();
    assert_eq!(status["runs"][0]["waiting"][0]["kind"], "worker");

    let first = sync(&mut engine, 1, Vec::new()).assignment.unwrap();
    let again = sync(&mut engine, 1, Vec::new()).assignment.unwrap();
    assert_eq!((&first.run.id, &again.run.id), (&run.id, &run.id));
    assert!(!first.task.enabled && first.task.workers.is_empty());
    let taken = engine.record(&run.id).unwrap();
    assert_eq!(taken.worker_id.as_deref(), Some("studio"));
    assert_eq!(taken.status, RunStatus::Starting);
    assert_eq!(engine.slots().unwrap(), 0, "it holds no slot here");
    assert_eq!(runs_of(&engine, &task).len(), 1);
    let launches = event_reasons(&engine, &run)
        .iter()
        .filter(|reason| reason.contains("delegated to worker"))
        .count();
    assert_eq!(launches, 1);
}

#[tokio::test]
async fn a_report_is_committed_once_with_its_context() {
    let (_root, mut engine, task) = origin();
    let run = lent(&mut engine, &task);
    assert_eq!(run.status, RunStatus::Working);
    let done = reported(
        &run,
        RunStatus::Success,
        r#"{"outcome":"success","summary":"done","artifacts":[],
            "memory":{"decision":"kept v2"}}"#,
    );
    let reply = sync(&mut engine, 0, vec![done.clone()]);
    assert_eq!(reply.orders[&run.id], Order::Settled);
    let saved = engine.record(&run.id).unwrap();
    assert_eq!(saved.status, RunStatus::Success);
    assert_eq!(saved.summary.as_deref(), Some("done"));
    assert_eq!(saved.finished_at, done.finished_at);
    assert_eq!(saved.worker_id.as_deref(), Some("studio"));
    let memory = engine.store.task_memory(&task).unwrap().unwrap();
    assert_eq!(memory.memory.decision, "kept v2");

    // The reply was lost: the worker reports again.
    let events = event_reasons(&engine, &run).len();
    let reply = sync(&mut engine, 0, vec![done]);
    assert_eq!(reply.orders[&run.id], Order::Settled);
    assert_eq!(event_reasons(&engine, &run).len(), events);
}

#[tokio::test]
async fn a_poll_runs_only_on_the_origin_and_hands_the_detected_work_to_the_worker() {
    let (_root, mut origin, mut task) = origin();
    task.rrule.clear();
    task.dtstart.clear();
    task.poll_interval_secs = Some(60);
    task.probe = vec!["echo $REVEIL_TRIGGER >> detections".into()];
    Arc::make_mut(&mut origin.config)
        .tasks
        .insert(task.id.clone(), task.clone());
    origin.reconcile_polls(Utc::now()).unwrap();
    sync(&mut origin, 1, vec![]);
    let (tx, mut rx) = mpsc::channel(8);
    origin.worker_tx = tx;
    origin.start_due_polls(Utc::now()).unwrap();
    polling::drain(&mut origin, &mut rx).await;
    let mut reply = sync(&mut origin, 1, vec![]);
    let offer = reply.assignment.as_mut().unwrap();
    assert!(offer.run.polled);
    assert!(offer.task.poll_interval_secs.is_none() && offer.task.probe.is_empty());
    let id = offer.run.id.clone();
    let (_checkout, mut worker, local) = worker();
    offer.task.repo = local.repo;
    worker
        .synced(Utc::now(), Ok(Box::new(reply)))
        .await
        .unwrap();
    assert!(worker.record(&id).unwrap().polled);
    assert_eq!(
        std::fs::read_to_string(task.repo.join("detections")).unwrap(),
        "poll\n"
    );
    assert!(worker.polls.states.is_empty());
}

#[tokio::test]
async fn a_delegated_loop_queues_once_on_the_origin_even_if_the_reply_was_lost() {
    let (_root, mut origin, mut task) = origin();
    task.loop_limit = LoopLimit::Unlimited;
    task.loop_interval_secs = 600;
    Arc::make_mut(&mut origin.config)
        .tasks
        .insert(task.id.clone(), task.clone());
    let (_checkout, mut worker, local) = worker();
    let run = origin.enqueue(&task, Utc::now(), false).unwrap();
    let mut reply = sync(&mut origin, 1, vec![]);
    reply.assignment.as_mut().unwrap().task.repo = local.repo;
    worker
        .synced(Utc::now(), Ok(Box::new(reply)))
        .await
        .unwrap();
    let mut copy = worker.record(&run.id).unwrap();
    let text = r#"{"outcome":"success","summary":"done"}"#;
    std::fs::write(&copy.result_path, text).unwrap();
    let report = read_result(&copy.result_path).unwrap();
    let stamp = file_stamp(&copy.result_path).unwrap();
    worker
        .commit_report(&mut copy, report, stamp, Utc::now(), Reporter::Here)
        .unwrap();
    assert!(queued(&worker).is_empty());
    let mut request = worker
        .sync_request(worker.config.settings.worker.as_ref().unwrap(), Utc::now())
        .unwrap();
    request.capacity = 0;
    for _ in 0..2 {
        let reply = origin.worker_sync(request.clone(), Utc::now()).unwrap();
        assert_eq!(reply.orders[&run.id], Order::Settled);
    }
    let next = queued(&origin);
    assert_eq!(next.len(), 1);
    assert_eq!(
        next[0].loop_state.as_ref().unwrap().parent_run.as_ref(),
        Some(&run.id)
    );
    let ready = next[0].loop_state.as_ref().unwrap().not_before.unwrap();
    assert!(ready > Utc::now());
    assert!(sync(&mut origin, 1, vec![]).assignment.is_none());
    assert_eq!(runs_of(&origin, &task).len(), 2);
}

#[tokio::test]
async fn a_wait_for_a_person_keeps_the_task_locked_until_it_is_cleared() {
    let (_root, mut engine, task) = origin();
    let run = lent(&mut engine, &task);
    let asks = reported(
        &run,
        RunStatus::Attention,
        r#"{"outcome":"needs_attention","summary":"which one?","artifacts":[]}"#,
    );
    for _ in 0..2 {
        let reply = sync(&mut engine, 0, vec![asks.clone()]);
        assert_eq!(reply.orders[&run.id], Order::Reported(asks.segment));
    }
    assert!(engine.store.blocking(&task.id, None).unwrap().is_some());

    // The worker is offline for days; nothing is repeated here.
    silence(&mut engine, &run);
    engine.check_silent_workers(Utc::now()).unwrap();
    assert!(engine.lending.loans.contains_key(&run.id));

    let cleared = Command::Clear {
        run_id: run.id.clone(),
        expected: None,
    };
    engine.command(cleared).await.unwrap();
    let reply = sync(&mut engine, 0, vec![asks]);
    assert_eq!(reply.orders[&run.id], Order::Settled);
}

#[tokio::test]
async fn unpublished_work_of_a_silent_worker_starts_over() {
    let (_root, mut engine, task) = origin();
    let run = lent(&mut engine, &task);

    // Within the grace period nothing happens, whatever git says.
    engine.lent_branch(&run.id, Ok(false), Utc::now()).unwrap();
    assert_eq!(engine.record(&run.id).unwrap().status, RunStatus::Working);

    silence(&mut engine, &run);
    engine
        .lent_branch(&run.id, Err("offline".into()), Utc::now())
        .unwrap();
    assert_eq!(
        runs_of(&engine, &task).len(),
        1,
        "unknown is not unpublished"
    );

    engine.lent_branch(&run.id, Ok(false), Utc::now()).unwrap();
    let old = engine.record(&run.id).unwrap();
    assert!(old.released && old.status == RunStatus::Interrupted);
    let runs = runs_of(&engine, &task);
    let next = runs.iter().find(|next| next.id != run.id).unwrap();
    assert_eq!((next.status, &next.worker_id), (RunStatus::Queued, &None));

    // The worker comes back with a finished run: too late.
    let late = reported(
        &run,
        RunStatus::Success,
        r#"{"outcome":"success","summary":"late","artifacts":[]}"#,
    );
    for _ in 0..2 {
        let reply = sync(&mut engine, 0, vec![late.clone()]);
        assert_eq!(reply.orders[&run.id], Order::Revoked);
    }
    assert_eq!(
        engine.record(&run.id).unwrap().status,
        RunStatus::Interrupted
    );
    sync(&mut engine, 0, Vec::new());
    assert!(engine.lending.loans.is_empty(), "the worker forgot the run");
}

#[tokio::test]
async fn requeued_pull_after_worker_withdrawal() {
    let (_root, mut engine, mut task) = origin();
    task.model = Some("anthropic/claude-opus-5-5".into());
    let now = Utc::now();
    let due = recurring_from(&mut task, now + TimeDelta::hours(2), "FREQ=HOURLY");
    let reset = now + TimeDelta::minutes(90);
    with_usage(&mut engine, &[&task], 68.75, reset);
    engine.next_due.insert(task.id.clone(), Some(due));
    engine.pull_forward(now).unwrap();
    let offer = sync(&mut engine, 1, vec![]).assignment.unwrap();
    assert!(offer.pulled);
    let old = offer.run;
    sync(&mut engine, 0, vec![working(&old)]);
    assert_eq!(
        engine.covering_early_run(&task, due).unwrap().unwrap().id,
        old.id
    );
    silence(&mut engine, &old);
    engine.lent_branch(&old.id, Ok(false), Utc::now()).unwrap();
    assert_eq!(status(&engine, &old), RunStatus::Interrupted);
    assert!(engine.lending.loans[&old.id].revoked);
    assert!(engine.covering_early_run(&task, due).unwrap().is_none());

    let mut waiting = queued(&engine);
    assert_eq!(waiting.len(), 1);
    let mut next = waiting.pop().unwrap();
    assert!(next.worker_id.is_none() && next.first_started_at.is_none() && !next.prompt_submitted);
    assert_eq!(engine.store.pull_target(&next.id).unwrap(), Some(due));
    assert_eq!(
        engine.store.pull_origin(&next.id).unwrap(),
        Some(usage::Surplus {
            key: "anthropic/5h".into(),
            remaining: 68.75,
            resets_at: reset,
        })
    );
    let late = reported(
        &old,
        RunStatus::Success,
        r#"{"outcome":"success","summary":"late"}"#,
    );
    for _ in 0..2 {
        assert_eq!(
            sync(&mut engine, 0, vec![late.clone()]).orders[&old.id],
            Order::Revoked
        );
    }
    assert_eq!(status(&engine, &old), RunStatus::Interrupted);
    assert_eq!(runs_of(&engine, &task).len(), 2);

    engine
        .reserve_slot(&mut next, &task, None, Utc::now())
        .unwrap();
    submit_prompt(&mut engine, &next).await;
    let covered = occurrence(&mut engine, &task, due);
    assert_eq!(
        engine.store.events(&covered.id).unwrap()[0]["source_run"],
        next.id
    );
}

#[test]
fn a_worker_cannot_take_a_run_after_its_schedule_is_removed() {
    let (_root, mut engine, mut task) = origin();
    let run = engine.enqueue(&task, Utc::now(), false).unwrap();
    task.rrule.clear();
    task.dtstart.clear();
    task.poll_interval_secs = Some(60);
    Arc::make_mut(&mut engine.config)
        .tasks
        .insert(task.id.clone(), task);
    assert!(sync(&mut engine, 1, vec![]).assignment.is_none());
    assert_eq!(status(&engine, &run), RunStatus::Queued);
    assert!(engine.lending.loans.is_empty());
}

#[tokio::test]
async fn a_silent_worker_that_claimed_work_is_waited_for() {
    for during_search in [false, true] {
        let (_root, mut engine, task) = origin();
        let run = lent(&mut engine, &task);
        let claim = Command::ClaimAcquire {
            key: "issue:PRC-12".into(),
            run_id: run.id.clone(),
            note: None,
            take_over: None,
        };
        silence(&mut engine, &run);
        if during_search {
            engine.command(claim).await.unwrap();
            // Nothing was pushed, but the issue may already have changed.
            engine.lent_branch(&run.id, Ok(false), Utc::now()).unwrap();
        } else {
            engine.command(claim).await.unwrap();
            engine.check_silent_workers(Utc::now()).unwrap();
        }
        let waiting = engine.record(&run.id).unwrap();
        assert_eq!(waiting.status, RunStatus::Working);
        assert!(waiting.summary.unwrap().contains("claimed work"));
        assert_eq!(runs_of(&engine, &task).len(), 1);
    }
}

#[tokio::test]
async fn published_work_of_a_silent_worker_is_never_repeated() {
    let (_root, mut engine, task) = origin();
    let run = lent(&mut engine, &task);
    silence(&mut engine, &run);
    let events = event_reasons(&engine, &run).len();
    for _ in 0..2 {
        engine.lent_branch(&run.id, Ok(true), Utc::now()).unwrap();
    }
    assert_eq!(event_reasons(&engine, &run).len(), events + 1, "said once");
    assert_eq!(runs_of(&engine, &task).len(), 1);
    let waiting = engine.record(&run.id).unwrap();
    assert_eq!(waiting.status, RunStatus::Working);
    assert!(waiting.summary.unwrap().contains("already published"));

    // It returns with its agent paused, then goes on.
    let paused = Progress {
        paused: true,
        status: RunStatus::Interrupted,
        finished_at: Some(Utc::now()),
        ..working(&run)
    };
    assert_eq!(
        sync(&mut engine, 0, vec![paused]).orders[&run.id],
        Order::Keep
    );
    assert_eq!(engine.record(&run.id).unwrap().status, RunStatus::Working);
    sync(&mut engine, 0, vec![working(&run)]);
    assert_eq!(engine.record(&run.id).unwrap().summary, None);
}

#[tokio::test]
async fn work_once_published_is_not_repeated_after_its_branch_is_gone() {
    // Seen on the remote by the origin, or reported by the worker before it
    // went away.
    for reported in [false, true] {
        let (_root, mut engine, task) = origin();
        let run = lent(&mut engine, &task);
        if reported {
            let pushed = Progress {
                published: true,
                ..working(&run)
            };
            sync(&mut engine, 0, vec![pushed]);
        }
        silence(&mut engine, &run);
        if !reported {
            engine.lent_branch(&run.id, Ok(true), Utc::now()).unwrap();
        }
        // A merge deleted the branch, and the origin restarted since.
        engine.lent_branch(&run.id, Ok(false), Utc::now()).unwrap();
        engine.recover().await.unwrap();
        silence(&mut engine, &run);
        engine.lent_branch(&run.id, Ok(false), Utc::now()).unwrap();
        assert!(engine.lending.loans[&run.id].published);
        assert_eq!(runs_of(&engine, &task).len(), 1, "reported: {reported}");
        let waiting = engine.record(&run.id).unwrap();
        assert_eq!(waiting.status, RunStatus::Working);
        assert!(waiting.summary.unwrap().contains("already published"));
    }
}

#[tokio::test]
async fn a_task_can_look_for_work_that_left_no_branch() {
    use crate::daemon::lending::has_published;
    let (root, mut engine, task) = origin();
    let mut run = lent(&mut engine, &task);
    run.repo = worktree::tests::repo_with_origin(root.path());
    let git = Path::new("git");
    let log = root.path().join("reclaim.log");
    let look = async |run: &RunRecord, checks: &[&str]| {
        let checks: Vec<String> = checks.iter().map(|check| (*check).to_owned()).collect();
        has_published(git, run, "origin", &checks, &log).await.ok()
    };
    let (nothing, unsure) = ("exit 0", "exit 11");
    let merged = "test \"$REVEIL_BRANCH\" != omp/1-review || exit 10";

    // The branch is gone after a merge.
    assert_eq!(look(&run, &[]).await, Some(false), "nobody else was asked");
    assert_eq!(look(&run, &[merged]).await, Some(true));
    assert_eq!(look(&run, &[nothing, nothing]).await, Some(false));
    for broken in [unsure, "exit 1", "no-such-command"] {
        assert_eq!(look(&run, &[broken, nothing]).await, None, "{broken}");
        assert_eq!(look(&run, &[broken, merged]).await, Some(true), "{broken}");
    }
    assert!(
        std::fs::read_to_string(&log)
            .unwrap()
            .starts_with("$ no-such-command")
    );

    let hangs = ["sleep 30".to_owned()];
    let limit = Duration::from_millis(50);
    let hung = crate::preflight::left_work(&hangs, &run, &log, limit).await;
    assert!(hung.unwrap_err().to_string().contains("timed out"));

    // Without a remote to ask, the checks alone prove nothing.
    let unreachable = has_published(git, &run, "nowhere", &[nothing.into()], &log).await;
    assert!(unreachable.is_err());

    // The worker went away before it named its branch.
    run.branch.clear();
    let named = "test -n \"${REVEIL_BRANCH+set}\" || exit 11";
    assert_eq!(look(&run, &[named]).await, None);
    let context = format!(
        "test \"$REVEIL_RUN_ID/$REVEIL_TASK_ID\" = {}/{} && test -n \"$REVEIL_STARTED_AT\"",
        run.id, run.task_id
    );
    assert_eq!(look(&run, &[&context]).await, Some(false));

    // A branch on the remote settles it.
    run.branch = "main".into();
    assert_eq!(
        look(&run, &[nothing]).await,
        Some(false),
        "not the run's own"
    );
    let pushed = std::process::Command::new("git")
        .arg("-C")
        .arg(&run.repo)
        .args(["push", "-q", "origin", "main:refs/heads/omp/1-review"])
        .status()
        .unwrap();
    assert!(pushed.success());
    run.branch = "omp/1-review".into();
    assert_eq!(look(&run, &[unsure]).await, Some(true));
}

#[tokio::test]
async fn doubt_about_published_work_is_reported_once_and_never_repeats_it() {
    let (_root, mut engine, task) = origin();
    let run = lent(&mut engine, &task);
    silence(&mut engine, &run);
    let events = event_reasons(&engine, &run).len();
    let doubt = |engine: &mut Engine| {
        engine
            .lent_branch(&run.id, Err("gh failed".into()), Utc::now())
            .unwrap();
        event_reasons(engine, &run).len() - events
    };
    let reported: Vec<_> = (0..4).map(|_| doubt(&mut engine)).collect();
    assert_eq!(reported, [0, 1, 1, 1]);
    let waiting = engine.record(&run.id).unwrap();
    assert_eq!(waiting.status, RunStatus::Working);
    assert!(waiting.summary.unwrap().contains("cannot tell"));
    assert_eq!(runs_of(&engine, &task).len(), 1);

    // The next look finds the work.
    engine.lent_branch(&run.id, Ok(true), Utc::now()).unwrap();
    let waiting = engine.record(&run.id).unwrap();
    assert!(waiting.summary.unwrap().contains("already published"));
}

#[tokio::test]
async fn a_restarted_origin_waits_for_its_workers_again() {
    let (_root, mut engine, task) = origin();
    let run = lent(&mut engine, &task);
    let mut loan = engine.lending.loans[&run.id].clone();
    loan.contact = Utc::now() - TimeDelta::days(1);
    engine.store.put_loan(&run.id, &loan).unwrap();
    engine.recover().await.unwrap();
    assert_eq!(engine.record(&run.id).unwrap().status, RunStatus::Working);
    engine.check_silent_workers(Utc::now()).unwrap();
    assert!(engine.lending.loans.contains_key(&run.id));
    assert_eq!(runs_of(&engine, &task).len(), 1);
    let reply = sync(&mut engine, 0, vec![working(&run)]);
    assert_eq!(reply.orders[&run.id], Order::Keep);
}

#[tokio::test]
async fn an_interruption_reaches_the_agent_through_its_worker() {
    let (_root, mut engine, task) = origin();
    let run = lent(&mut engine, &task);
    let interrupt = Command::Interrupt {
        run_id: run.id.clone(),
        expected: None,
    };
    engine.command(interrupt.clone()).await.unwrap();
    assert_eq!(engine.record(&run.id).unwrap().status, RunStatus::Working);
    let reply = sync(&mut engine, 0, vec![working(&run)]);
    assert_eq!(reply.orders[&run.id], Order::Stop);
    let stopped = Progress {
        status: RunStatus::Interrupted,
        finished_at: Some(Utc::now()),
        summary: Some("interrupted explicitly".into()),
        ..working(&run)
    };
    let reply = sync(&mut engine, 0, vec![stopped]);
    assert_eq!(reply.orders[&run.id], Order::Keep);
    assert_eq!(
        engine.record(&run.id).unwrap().status,
        RunStatus::Interrupted
    );
    let resume = Command::Resume {
        run_id: run.id.clone(),
        expected: None,
    };
    let error = engine.command(resume).await.unwrap_err();
    assert!(error.to_string().contains("resume it there"), "{error}");
}

#[tokio::test]
async fn a_shared_lock_survives_until_the_worker_confirms_interruption() {
    let (_root, mut engine, task) = origin();
    let run = lent(&mut engine, &task);
    engine
        .command(Command::LockAcquire {
            name: "ui".into(),
            run_id: run.id.clone(),
        })
        .await
        .unwrap();
    let mut interrupted = Progress {
        status: RunStatus::Interrupted,
        awaiting_stop: true,
        finished_at: Some(Utc::now()),
        ..working(&run)
    };
    sync(&mut engine, 0, vec![interrupted.clone()]);
    engine.store.release_inactive_locks().unwrap();
    assert_eq!(engine.store.lock("ui").unwrap().unwrap().run_id, run.id);
    let locks = engine.command(Command::LockList).await.unwrap();
    assert_eq!(locks["locks"][0]["run_id"], run.id);
    let other = holding(&mut engine, &task, "other", &[]);
    let other = active_run(&mut engine, &other);
    let take = Command::LockAcquire {
        name: "ui".into(),
        run_id: other.id,
    };
    assert_eq!(
        engine.command(take.clone()).await.unwrap()["acquired"],
        false
    );
    interrupted.awaiting_stop = false;
    sync(&mut engine, 0, vec![interrupted]);
    engine.store.release_inactive_locks().unwrap();
    assert!(engine.store.lock("ui").unwrap().is_none());
    assert_eq!(
        engine.command(Command::LockList).await.unwrap()["locks"],
        json!([])
    );
    assert_eq!(engine.command(take).await.unwrap()["acquired"], true);
}

#[tokio::test]
async fn a_lost_pending_stop_requires_confirmation_and_still_accepts_a_late_stop() {
    for manual in [true, false] {
        let (_root, mut engine, task) = origin();
        let run = lent(&mut engine, &task);
        engine
            .command(Command::LockAcquire {
                name: "ui".into(),
                run_id: run.id.clone(),
            })
            .await
            .unwrap();
        engine
            .command(Command::Interrupt {
                run_id: run.id.clone(),
                expected: None,
            })
            .await
            .unwrap();
        let mut stopping = Progress {
            status: RunStatus::Interrupted,
            awaiting_stop: true,
            finished_at: Some(Utc::now()),
            ..working(&run)
        };
        let confirm = Command::ConfirmStopped {
            run_id: run.id.clone(),
            expected: None,
        };
        let clear = Command::Clear {
            run_id: run.id.clone(),
            expected: None,
        };
        sync(&mut engine, 0, vec![stopping.clone()]);
        assert!(
            engine.command(confirm.clone()).await.is_err(),
            "worker still knows the run"
        );
        sync(&mut engine, 0, vec![]);
        engine.check_silent_workers(Utc::now()).unwrap();
        let mut restarted = engine_for(engine.paths.clone(), (*engine.config).clone());
        restarted.recover().await.unwrap();
        let pending = restarted.record(&run.id).unwrap();
        assert!(pending.awaiting_stop && !pending.released);
        assert!(pending.summary.unwrap().contains("--confirm-stopped"));
        assert!(restarted.command(clear.clone()).await.is_err());
        assert_eq!(restarted.store.locks().unwrap()[0].run_id, run.id);
        assert!(restarted.store.blocking(&task.id, None).unwrap().is_some());
        if manual {
            let cleared = restarted.command(confirm.clone()).await.unwrap();
            assert_eq!(cleared["released"], true);
            assert_eq!(cleared["awaiting_stop"], false);
            assert_eq!(
                sync(&mut restarted, 0, vec![working(&run)]).orders[&run.id],
                Order::Revoked
            );
        } else {
            sync(&mut restarted, 0, vec![stopping.clone()]);
            assert!(restarted.command(confirm.clone()).await.is_err());
            stopping.awaiting_stop = false;
            sync(&mut restarted, 0, vec![stopping]);
            restarted.command(clear).await.unwrap();
        }
        assert!(restarted.command(confirm).await.is_err());
        assert!(restarted.store.locks().unwrap().is_empty());
        assert!(restarted.store.blocking(&task.id, None).unwrap().is_none());
        assert_eq!(runs_of(&restarted, &task).len(), 1);
    }
}

#[tokio::test]
async fn an_unsubmitted_timeout_requeues_only_after_the_worker_confirms_the_stop() {
    let (_root, mut engine, task) = origin();
    let run = engine.enqueue(&task, Utc::now(), false).unwrap();
    sync(&mut engine, 1, vec![]).assignment.unwrap();
    let mut timeout = Progress {
        status: RunStatus::TimedOut,
        prompt_submitted: false,
        saw_activity: false,
        awaiting_stop: true,
        finished_at: Some(Utc::now()),
        ..working(&run)
    };
    sync(&mut engine, 0, vec![timeout.clone()]);
    assert_eq!(runs_of(&engine, &task).len(), 1);
    assert!(engine.record(&run.id).unwrap().awaiting_stop);
    timeout.awaiting_stop = false;
    let now = Utc::now();
    let result = engine
        .worker_sync(request(1, vec![timeout.clone()]), now)
        .unwrap();
    assert_eq!(result.orders[&run.id], Order::Revoked);
    assert!(result.assignment.is_none());
    let old = engine.record(&run.id).unwrap();
    assert!(old.released && !old.awaiting_stop);
    sync(&mut engine, 0, vec![timeout]);
    assert_eq!(queued_tasks(&engine), [task.id.as_str()]);
    let expiry = now + TimeDelta::minutes(30);
    assert!(
        engine
            .worker_sync(request(1, vec![]), expiry - TimeDelta::seconds(1))
            .unwrap()
            .assignment
            .is_none()
    );
    let next = engine
        .worker_sync(request(1, vec![]), expiry)
        .unwrap()
        .assignment
        .unwrap();
    assert_ne!(next.run.id, run.id);
    assert_eq!(next.run.task_id, task.id);
}

#[tokio::test]
async fn interrupting_an_approval_waits_for_the_worker_to_confirm_the_stop() {
    let (_root, mut engine, task) = origin();
    let run = lent(&mut engine, &task);
    let approval = Progress {
        status: RunStatus::Attention,
        ..working(&run)
    };
    sync(&mut engine, 0, vec![approval.clone()]);
    engine
        .command(Command::Interrupt {
            run_id: run.id.clone(),
            expected: None,
        })
        .await
        .unwrap();
    let reply = sync(&mut engine, 0, vec![approval]);
    assert_eq!(reply.orders[&run.id], Order::Stop);

    let mut stopped = Progress {
        status: RunStatus::Interrupted,
        finished_at: Some(Utc::now()),
        awaiting_stop: true,
        ..working(&run)
    };
    let clear = Command::Clear {
        run_id: run.id.clone(),
        expected: None,
    };
    sync(&mut engine, 0, vec![stopped.clone()]);
    engine.recover().await.unwrap();
    assert!(engine.command(clear.clone()).await.is_err());
    assert!(engine.record(&run.id).unwrap().awaiting_stop);
    stopped.awaiting_stop = false;
    sync(&mut engine, 0, vec![stopped]);
    engine.command(clear).await.unwrap();
    assert!(engine.store.blocking(&task.id, None).unwrap().is_none());
}

#[tokio::test]
async fn a_lost_manual_assignment_keeps_its_reviewed_inputs_after_reload_and_restart() {
    let (_root, mut engine, mut task) = origin();
    task.prompt = "review the release".into();
    task.resources = vec!["tests".into()];
    let config = Arc::make_mut(&mut engine.config);
    config.settings.resource_limits.insert("tests".into(), 2);
    config.settings.delegation.shared_locks = vec!["deploy".into()];
    config.tasks.insert(task.id.clone(), task.clone());
    let run = engine
        .queue(
            &task,
            Utc::now(),
            queue::Source::Manual {
                guard: task.manual_guard(&engine.config.settings),
                settings: None,
                worker: Some("studio".into()),
            },
        )
        .unwrap();
    let dir = engine.paths.run_dir(&run.id);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("probe.log"), "original log").unwrap();
    std::fs::write(dir.join(leasing::PENDING), "[]").unwrap();
    let first = sync(&mut engine, 1, vec![]).assignment.unwrap();
    assert_eq!(first.task.prompt, "review the release");
    assert_eq!(first.logs["probe.log"], "original log");
    assert_eq!(first.resource_limits["tests"], 2);
    let config = Arc::make_mut(&mut engine.config);
    config.settings.delegation.placement = Placement::Load;
    config.settings.delegation.shared_locks.clear();
    config.settings.resource_limits.insert("tests".into(), 1);
    let edited = config.tasks.get_mut(&task.id).unwrap();
    edited.workers.clear();
    edited.prompt = "unreviewed instructions".into();
    edited.timeout_secs += 60;
    std::fs::write(dir.join("probe.log"), "new log").unwrap();
    std::fs::remove_file(dir.join(leasing::PENDING)).unwrap();
    let original = serde_json::to_value(first).unwrap();
    assert_eq!(
        serde_json::to_value(sync(&mut engine, 1, vec![]).assignment).unwrap(),
        original
    );
    let mut config = (*engine.config).clone();
    config.tasks.clear();
    let mut restarted = engine_for(engine.paths.clone(), config);
    restarted.recover().await.unwrap();
    let repeated = sync(&mut restarted, 1, vec![]).assignment.unwrap();
    assert_eq!(serde_json::to_value(repeated).unwrap(), original);
    let accepted = sync(&mut restarted, 1, vec![working(&run)]);
    assert!(accepted.assignment.is_none());
    assert!(
        restarted
            .store
            .offered_assignment(&run.id)
            .unwrap()
            .is_none()
    );
    assert_eq!(runs_of(&restarted, &task).len(), 1);
}

#[tokio::test]
async fn an_old_unconfirmed_loan_without_a_snapshot_requires_review_instead_of_redelivery() {
    let (_root, mut engine, task) = origin();
    let run = engine.enqueue(&task, Utc::now(), false).unwrap();
    sync(&mut engine, 1, vec![]).assignment.unwrap();
    let db = rusqlite::Connection::open(&engine.paths.database).unwrap();
    db.execute("DELETE FROM loan_offers WHERE run_id=?1", [&run.id])
        .unwrap();
    assert!(sync(&mut engine, 1, vec![]).assignment.is_none());
    let stopped = engine.record(&run.id).unwrap();
    assert_eq!(stopped.status, RunStatus::Interrupted);
    assert!(stopped.summary.unwrap().contains("check worker studio"));
    assert!(engine.store.blocking(&task.id, None).unwrap().is_some());
    assert_eq!(
        sync(&mut engine, 1, vec![working(&run)]).orders[&run.id],
        Order::Revoked
    );
}

#[tokio::test]
async fn an_assignment_keeps_its_grace_across_reload_redelivery_and_restart() {
    let (_root, mut engine, task) = origin();
    let run = engine.enqueue(&task, Utc::now(), false).unwrap();
    let mut reply = sync(&mut engine, 1, vec![]);
    assert_eq!(reply.grace_secs, GRACE as u64);
    Arc::make_mut(&mut engine.config)
        .settings
        .delegation
        .grace_secs = 60;
    engine.recover_loans().unwrap();
    let resent = sync(&mut engine, 1, vec![]);
    assert_eq!(resent.grace_secs, GRACE as u64);
    assert_eq!(resent.assignment.unwrap().run.id, run.id);
    sync(&mut engine, 0, vec![working(&run)]);
    let later = Utc::now() + TimeDelta::minutes(7);
    engine.lent_branch(&run.id, Ok(false), later).unwrap();
    assert_eq!(runs_of(&engine, &task).len(), 1);
    assert_eq!(engine.record(&run.id).unwrap().status, RunStatus::Working);

    let (_worker_root, mut worker, local) = worker();
    reply.assignment.as_mut().unwrap().task.repo = local.repo;
    worker
        .synced(Utc::now(), Ok(Box::new(reply)))
        .await
        .unwrap();
    let mut renewal = answer(&run.id, Order::Keep);
    renewal.grace_secs = 60;
    worker.synced(Utc::now(), Ok(renewal)).await.unwrap();
    assert_eq!(worker.leasing.leases[&run.id].grace_secs, GRACE as u64);
    worker.recover_leases().unwrap();
    assert_eq!(worker.leasing.leases[&run.id].grace_secs, GRACE as u64);
}

#[tokio::test]
async fn a_clear_racing_with_resume_stops_the_new_segment_even_on_a_repeated_reply() {
    let (_root, mut engine, task) = origin();
    let run = lent(&mut engine, &task);
    let failed = reported(
        &run,
        RunStatus::Failed,
        r#"{"outcome":"failed","summary":"failed","artifacts":[]}"#,
    );
    sync(&mut engine, 0, vec![failed]);
    engine
        .command(Command::Clear {
            run_id: run.id.clone(),
            expected: None,
        })
        .await
        .unwrap();
    for _ in 0..2 {
        let resumed = Progress {
            segment: 1,
            ..working(&run)
        };
        assert_eq!(
            sync(&mut engine, 0, vec![resumed]).orders[&run.id],
            Order::Revoked
        );
    }
    for order in [Order::Revoked, Order::Settled, Order::Stop] {
        let (_root, mut worker, task) = worker();
        let offer = handover(&task);
        let id = offer.assignment.as_ref().unwrap().run.id.clone();
        worker.synced(Utc::now(), Ok(offer)).await.unwrap();
        let mut live = worker.record(&id).unwrap();
        live.segment = 1;
        live.status = RunStatus::Attention;
        worker.persist(&mut live, "waiting for approval").unwrap();
        worker
            .synced(Utc::now(), Ok(answer(&id, order)))
            .await
            .unwrap();
        assert_eq!(
            worker.record(&id).unwrap().status,
            RunStatus::Interrupted,
            "{order:?}"
        );
    }
}

#[tokio::test]
async fn an_interrupted_run_never_starts_over() {
    let interrupt = |run: &RunRecord| Command::Interrupt {
        run_id: run.id.clone(),
        expected: None,
    };
    // The worker is silent, and its work was not published. The interruption
    // comes before the check for silent workers, or while git is asked.
    for asking in [false, true] {
        let (_root, mut engine, task) = origin();
        let run = lent(&mut engine, &task);
        engine.command(interrupt(&run)).await.unwrap();
        silence(&mut engine, &run);
        if asking {
            engine.lent_branch(&run.id, Ok(false), Utc::now()).unwrap();
        } else {
            engine.check_silent_workers(Utc::now()).unwrap();
        }
        let stopped = engine.record(&run.id).unwrap();
        assert_eq!(stopped.status, RunStatus::Interrupted, "asking: {asking}");
        assert!(
            stopped
                .summary
                .as_deref()
                .unwrap()
                .contains("stop not confirmed")
        );
        assert!(!stopped.released, "cleared by a person, as anywhere");
        assert_eq!(runs_of(&engine, &task).len(), 1);
        let reply = sync(&mut engine, 0, vec![working(&run)]);
        assert_eq!(reply.orders[&run.id], Order::Revoked);
    }

    // The agent had not started when the worker obeyed.
    let (_root, mut engine, task) = origin();
    sync(&mut engine, 1, Vec::new());
    let run = engine.enqueue(&task, Utc::now(), false).unwrap();
    sync(&mut engine, 1, Vec::new()).assignment.unwrap();
    let starting = Progress {
        status: RunStatus::Starting,
        prompt_submitted: false,
        saw_activity: false,
        ..working(&run)
    };
    sync(&mut engine, 0, vec![starting.clone()]);
    engine.command(interrupt(&run)).await.unwrap();
    let reply = sync(&mut engine, 0, vec![starting.clone()]);
    assert_eq!(reply.orders[&run.id], Order::Stop);
    let stopped = Progress {
        status: RunStatus::Interrupted,
        finished_at: Some(Utc::now()),
        ..starting
    };
    // The origin goes down before it has recorded the end.
    let result_path = engine.record(&run.id).unwrap().result_path;
    std::fs::create_dir_all(&result_path).unwrap();
    let unrecorded = Progress {
        report: Some("{}".into()),
        ..stopped.clone()
    };
    let failed = engine.worker_sync(request(0, vec![unrecorded]), Utc::now());
    assert!(failed.is_err());
    std::fs::remove_dir(&result_path).unwrap();
    engine.recover().await.unwrap();
    assert_eq!(engine.record(&run.id).unwrap().status, RunStatus::Starting);
    for _ in 0..2 {
        sync(&mut engine, 0, vec![stopped.clone()]);
    }
    assert!(!engine.store.loans().unwrap()[&run.id].stop);
    assert_eq!(
        engine.record(&run.id).unwrap().status,
        RunStatus::Interrupted
    );
    assert_eq!(runs_of(&engine, &task).len(), 1);
}

#[tokio::test]
async fn a_requested_worker_is_the_only_one_that_may_execute_the_run() {
    let (_root, mut engine, task) = origin();
    // The commands re-read the file, so it must say the same.
    std::fs::write(
        &engine.paths.config,
        format!(
            "[settings]\nworker_id = \"mini\"\n[tasks.review]\nprompt = \"p\"\nrepo = {:?}\n\
             base_branch = \"main\"\nrrule = \"FREQ=DAILY\"\ndtstart = \"2026-10-01T08:00:04\"\n\
             timezone = \"UTC\"\nworkers = [\"studio\"]\n",
            task.repo
        ),
    )
    .unwrap();
    let on = |worker: &str| Command::RunOn {
        worker: worker.into(),
        task_id: task.id.clone(),
        choice: ModelSettings::default(),
        guard: None,
        key: None,
    };
    let error = engine.command(on("attic")).await.unwrap_err();
    assert!(error.to_string().contains("mini, studio"), "{error}");

    let queued = engine.command(on("studio")).await.unwrap();
    let id = queued["id"].as_str().unwrap().to_owned();
    assert_eq!(queued["requested_worker"], "studio");
    engine.dispatch().await.unwrap();
    let run = engine.record(&id).unwrap();
    assert_eq!((run.status, run.worker_id), (RunStatus::Queued, None));

    let reply = sync(&mut engine, 1, Vec::new());
    assert_eq!(reply.assignment.unwrap().run.id, id);
    let run = engine.record(&id).unwrap();
    sync(&mut engine, 0, vec![working(&run)]);
    silence(&mut engine, &run);
    engine.check_silent_workers(Utc::now()).unwrap();
    assert_eq!(runs_of(&engine, &task).len(), 1, "it starts nowhere else");

    let failed = Progress {
        status: RunStatus::Failed,
        finished_at: Some(Utc::now()),
        prompt_submitted: false,
        summary: Some("no checkout".into()),
        ..working(&run)
    };
    sync(&mut engine, 0, vec![failed]);
    let run = engine.record(&id).unwrap();
    assert!(run.released && run.status == RunStatus::Failed);
    assert_eq!(runs_of(&engine, &task).len(), 1);

    let own = engine.command(on("mini")).await.unwrap();
    let run = engine.record(own["id"].as_str().unwrap()).unwrap();
    let task = engine.config.tasks[&task.id].clone();
    sync(&mut engine, 1, Vec::new());
    assert_eq!(
        engine.awaited_worker(&run, &task, Utc::now()).unwrap(),
        None
    );
}

#[tokio::test]
async fn low_usage_here_defers_a_checked_run_only_when_no_worker_takes_it() {
    for reachable in [true, false] {
        let (_root, mut engine, task) = origin();
        let (tx, mut events) = mpsc::channel(8);
        engine.worker_tx = tx;
        let mut task = task.clone();
        task.model = Some("anthropic/claude-opus-5-5".into());
        task.preflight = vec!["true".into()];
        with_usage(&mut engine, &[&task], 0.0, Utc::now() + TimeDelta::hours(1));
        if reachable {
            sync(&mut engine, 1, Vec::new());
        }
        let run = engine.enqueue(&task, Utc::now(), false).unwrap();
        let status = engine.status().unwrap();
        let waits = status["runs"][0]["waiting"].as_array().unwrap();
        assert_eq!(waits.iter().any(|wait| wait["kind"] == "usage"), !reachable);

        engine.dispatch().await.unwrap();
        if !reachable {
            assert_eq!(engine.record(&run.id).unwrap().status, RunStatus::Skipped);
            assert!(engine.overrides[&task.id].usage_deferred);
            continue;
        }
        tokio::time::timeout(Duration::from_secs(30), async {
            while !engine.screen_workers.is_empty() {
                let event = events.recv().await.unwrap();
                engine.worker_event(event).await.unwrap();
            }
        })
        .await
        .unwrap();
        engine.dispatch().await.unwrap();
        assert!(engine.overrides.is_empty());
        let assignment = sync(&mut engine, 1, Vec::new()).assignment.unwrap();
        assert_eq!(assignment.run.id, run.id);
    }
}

#[tokio::test]
async fn a_worker_that_cannot_start_a_run_gives_it_back_for_a_while() {
    let (_root, mut engine, task) = origin();
    sync(&mut engine, 1, Vec::new());
    let run = engine.enqueue(&task, Utc::now(), false).unwrap();
    sync(&mut engine, 1, Vec::new()).assignment.unwrap();
    let mut refusal = request(1, Vec::new());
    refusal
        .refused
        .insert(run.id.clone(), "no checkout".to_owned());
    let refused_at = Utc::now();
    let reply = engine.worker_sync(refusal, refused_at).unwrap();
    assert!(reply.assignment.is_none(), "not to the same worker again");
    let old = engine.record(&run.id).unwrap();
    assert!(old.released && old.status == RunStatus::Cancelled);
    let runs = runs_of(&engine, &task);
    let next = runs.iter().find(|next| next.id != run.id).unwrap();
    assert_eq!(
        engine.awaited_worker(next, &task, Utc::now()).unwrap(),
        None
    );
    let mut second = request(1, vec![]);
    second.worker = "laptop".into();
    let mut task = task;
    task.workers.insert(0, "laptop".into());
    Arc::make_mut(&mut engine.config)
        .tasks
        .insert(task.id.clone(), task.clone());
    assert!(
        engine
            .worker_sync(second.clone(), refused_at)
            .unwrap()
            .assignment
            .is_none()
    );
    let mut restarted = engine_for(engine.paths.clone(), (*engine.config).clone());
    restarted.recover_loans().unwrap();
    let expiry = refused_at + TimeDelta::minutes(30);
    assert!(
        restarted
            .worker_sync(second.clone(), expiry - TimeDelta::seconds(1))
            .unwrap()
            .assignment
            .is_none()
    );
    let mut explicit = next.clone();
    explicit.requested_worker = Some("laptop".into());
    assert_eq!(
        restarted
            .awaited_worker(&explicit, &task, refused_at)
            .unwrap()
            .as_deref(),
        Some("laptop")
    );
    let assigned = restarted
        .worker_sync(second, expiry)
        .unwrap()
        .assignment
        .unwrap();
    assert_eq!(assigned.run.id, next.id);
}

fn load(cpu: f64, memory: f64) -> Option<Load> {
    Some(Load { cpu, memory })
}

/// [`origin`], which compares its own load `own` with the `studio` one.
fn balanced(own: Option<Load>, studio: Option<Load>) -> (tempfile::TempDir, Engine, Task) {
    let (root, mut engine, task) = origin();
    Arc::make_mut(&mut engine.config)
        .settings
        .delegation
        .placement = Placement::Load;
    engine.load.current = own;
    report_load(&mut engine, studio);
    (root, engine, task)
}

fn report_load(engine: &mut Engine, load: Option<Load>) -> Reply {
    let report = Request {
        load,
        ..request(3, Vec::new())
    };
    engine.worker_sync(report, Utc::now()).unwrap()
}

fn scheduled_worker(engine: &Engine, task: &Task) -> Option<String> {
    let now = Utc::now();
    let run = new_record(task, &engine.paths, now, false);
    engine.willing_worker(&run, task, now).unwrap()
}

#[tokio::test]
async fn the_scarcer_of_cpu_and_memory_decides_where_a_run_goes() {
    let there = Some("studio".to_owned());
    for (own, studio, expected) in [
        (load(20., 40.), load(90., 40.), None),
        (load(20., 40.), load(10., 95.), None),
        (load(90., 40.), load(20., 40.), there.clone()),
        (load(20., 95.), load(60., 40.), there.clone()),
        // About equal: the order of `workers` decides.
        (load(20., 40.), load(20., 49.), there.clone()),
        // Unknown on either side: the same.
        (None, load(90., 90.), there.clone()),
        (load(5., 5.), None, there),
    ] {
        let (_root, engine, task) = balanced(own, studio);
        let chosen = scheduled_worker(&engine, &task);
        assert_eq!(chosen, expected, "{own:?} against {studio:?}");
    }

    // Named first, this machine gives runs away only when it is busier.
    for (own, expected) in [(45., None), (80., Some("studio".to_owned()))] {
        let (_root, engine, mut task) = balanced(load(own, 0.), load(40., 0.));
        task.workers = vec!["mini".into(), "studio".into()];
        assert_eq!(scheduled_worker(&engine, &task), expected);
    }

    // Without the setting, load does not matter.
    let (_root, mut engine, task) = balanced(load(0., 0.), load(99., 99.));
    Arc::make_mut(&mut engine.config)
        .settings
        .delegation
        .placement = Placement::Preferred;
    assert!(scheduled_worker(&engine, &task).is_some());
}

#[tokio::test]
async fn a_busy_worker_still_takes_what_cannot_start_here() {
    let busy = || balanced(load(5., 5.), load(90., 90.));
    let chosen = scheduled_worker;

    let (_root, mut engine, task) = busy();
    assert_eq!(chosen(&engine, &task), None);
    Arc::make_mut(&mut engine.config).settings.max_concurrent = 0;
    assert_eq!(chosen(&engine, &task).as_deref(), Some("studio"));

    let (_root, mut engine, mut task) = busy();
    task.resources = vec!["tests".into()];
    let config = Arc::make_mut(&mut engine.config);
    config.settings.resource_limits.insert("tests".into(), 1);
    config.tasks.insert(task.id.clone(), task.clone());
    assert_eq!(chosen(&engine, &task), None);
    let mut holder = engine.enqueue(&task, Utc::now(), false).unwrap();
    engine
        .reserve_slot(&mut holder, &task, None, Utc::now())
        .unwrap();
    assert_eq!(chosen(&engine, &task).as_deref(), Some("studio"));

    let (_root, mut engine, mut task) = busy();
    task.model = Some("anthropic/claude-opus-5-5".into());
    with_usage(&mut engine, &[&task], 0.0, Utc::now() + TimeDelta::hours(1));
    engine.load.current = load(5., 5.);
    assert_eq!(chosen(&engine, &task).as_deref(), Some("studio"));
    let manual = engine.enqueue(&task, Utc::now(), true).unwrap();
    assert_eq!(
        engine.awaited_worker(&manual, &task, Utc::now()).unwrap(),
        None
    );
    engine.dispatch().await.unwrap();
    assert_eq!(
        engine.record(&manual.id).unwrap().worker_id.as_deref(),
        Some("mini")
    );
    // A task that opts out of quota deferral can also start here.
    task.usage_defer = false;
    assert_eq!(chosen(&engine, &task), None);

    // An idle worker without room gets nothing.
    let (_root, mut engine, task) = balanced(load(90., 90.), load(5., 5.));
    sync(&mut engine, 0, Vec::new());
    assert_eq!(chosen(&engine, &task), None);
}

#[tokio::test]
async fn worker_quota_uses_the_model_selected_for_this_run() {
    let (_root, mut engine, task) = origin();
    let mut state = request(1, vec![]);
    state.low_providers.push("anthropic".into());
    engine.worker_sync(state, Utc::now()).unwrap();
    let run = engine
        .queue(
            &task,
            Utc::now(),
            queue::Source::Manual {
                guard: task.manual_guard(&engine.config.settings),
                settings: Some(ModelSettings {
                    model: Some("anthropic/other".into()),
                    thinking: None,
                }),
                worker: None,
            },
        )
        .unwrap();
    assert_eq!(
        engine.awaited_worker(&run, &task, Utc::now()).unwrap(),
        None
    );
    assert_eq!(scheduled_worker(&engine, &task).as_deref(), Some("studio"));
}

#[tokio::test]
async fn a_full_queue_is_spread_before_the_measurements_follow() {
    let (_root, mut engine, task) = balanced(load(20., 20.), load(20., 20.));
    let config = Arc::make_mut(&mut engine.config);
    config.settings.max_concurrent = 4;
    let tasks: Vec<Task> = (0..4)
        .map(|n| Task {
            id: format!("review-{n}"),
            ..task.clone()
        })
        .collect();
    for task in &tasks {
        config.tasks.insert(task.id.clone(), task.clone());
    }
    for task in &tasks {
        engine.enqueue(task, Utc::now(), false).unwrap();
    }
    let mut report = Request {
        load: load(20., 20.),
        ..request(4, Vec::new())
    };
    while let Some(lent) = engine
        .worker_sync(report.clone(), Utc::now())
        .unwrap()
        .assignment
    {
        report.runs.push(Progress {
            branch: format!("omp/1-{}", lent.run.task_id),
            started_at: Some(Utc::now()),
            ..working(&lent.run)
        });
    }
    let lent = report.runs.len();
    assert!((1..4).contains(&lent), "{lent} of 4 were lent");

    // Once they have settled, only the measured load counts.
    let later = Utc::now() + TimeDelta::minutes(6);
    let reply = engine.worker_sync(report, later).unwrap();
    assert!(reply.assignment.is_some());
}

#[tokio::test]
async fn a_run_follows_the_load_from_queue_to_start() {
    // The worker became busy after the run began to wait for it.
    let (_root, mut engine, task) = balanced(load(50., 50.), load(10., 10.));
    let run = engine.enqueue(&task, Utc::now(), false).unwrap();
    engine.dispatch().await.unwrap();
    assert_eq!(engine.record(&run.id).unwrap().status, RunStatus::Queued);
    let reply = report_load(&mut engine, load(95., 50.));
    assert!(reply.assignment.is_none());
    engine.dispatch().await.unwrap();
    let started = engine.record(&run.id).unwrap();
    assert_eq!(started.worker_id.as_deref(), Some("mini"));

    // The record of a lent run says what was compared.
    let (_root, mut engine, task) = balanced(load(50., 50.), load(10., 10.));
    let run = engine.enqueue(&task, Utc::now(), false).unwrap();
    let reply = report_load(&mut engine, load(10., 12.));
    assert_eq!(reply.assignment.unwrap().run.id, run.id);
    let reasons = event_reasons(&engine, &run);
    let expected = "run delegated to worker studio (load: mini 50%, studio 12%)";
    assert!(reasons.iter().any(|r| r == expected), "{reasons:?}");
    let status = engine.status().unwrap();
    assert_eq!(status["load"]["cpu"], 50.);
    assert_eq!(status["workers"][0]["load"]["memory"], 12.);
}

#[test]
fn offline_machines_do_not_advertise_stale_capacity_quota_or_load() {
    let (_root, mut engine, task) = origin();
    let now = Utc::now();
    let unseen = &engine.worker_choices(&engine.config, &task, now)[1];
    assert_eq!(unseen["reported"], false);
    assert_eq!(unseen["online"], false);
    let mut state = request(3, vec![]);
    state.low_providers.push("openai".into());
    state.load = load(70., 30.);
    engine.worker_sync(state, now).unwrap();
    let online = &engine.worker_status(now)[0];
    assert_eq!(online["capacity"], 3);
    assert_eq!(online["low_providers"][0], "openai");
    let later = now + TimeDelta::seconds(46);
    let offline = &engine.worker_status(later)[0];
    assert_eq!(offline["online"], false);
    assert_eq!(offline["capacity"], 0);
    assert!(offline["load"].is_null());
    assert_eq!(offline["low_providers"], json!([]));
    let choice = &engine.worker_choices(&engine.config, &task, later)[1];
    assert_eq!(choice["reported"], true);
    assert_eq!(choice["online"], false);
    assert!(choice["capacity"].is_null());
}

#[test]
fn a_worker_that_does_not_report_its_load_is_understood() {
    let mut old = serde_json::to_value(request(1, Vec::new())).unwrap();
    old.as_object_mut().unwrap().remove("load");
    assert_eq!(serde_json::from_value::<Request>(old).unwrap().load, None);
}

/// `studio` as a daemon of its own, with the checkout the task names.
fn worker() -> (tempfile::TempDir, Engine, Task) {
    let (root, mut engine, task) = fixture();
    std::fs::create_dir(task.repo.join(".git")).unwrap();
    let config = Arc::make_mut(&mut engine.config);
    config.settings.worker_id = Some("studio".into());
    config.settings.worker = Some(Link {
        origin: "mini.example".into(),
        binary: None,
        require_ac: false,
        max_runs: 1,
    });
    config.tasks.clear();
    (root, engine, task)
}

/// The reply that hands a run of `task` to [`worker`].
fn handover(task: &Task) -> Box<Reply> {
    let (_root, mut origin, own) = origin();
    sync(&mut origin, 1, Vec::new());
    origin.enqueue(&own, Utc::now(), false).unwrap();
    let mut reply = sync(&mut origin, 1, Vec::new());
    reply.assignment.as_mut().unwrap().task.repo = task.repo.clone();
    Box::new(reply)
}

fn answer(id: &str, order: Order) -> Box<Reply> {
    Box::new(Reply {
        protocol: PROTOCOL,
        origin: "mini".into(),
        grace_secs: GRACE as u64,
        orders: BTreeMap::from([(id.to_owned(), order)]),
        assignment: None,
        refusal: None,
        files: Vec::new(),
    })
}

#[tokio::test]
async fn a_late_assignment_cannot_take_an_occupied_slot_or_resource() {
    for (slots, local_limit, origin_limit, why) in [
        (1, 2, 2, "at capacity"),
        (2, 1, 2, "resource 'tests'"),
        (2, 2, 1, "resource 'tests'"),
    ] {
        let (_root, mut engine, task) = worker();
        limit_resources(&mut engine, slots, &[("tests", local_limit)]);
        let link = engine.config.settings.worker.clone().unwrap();
        let offer = engine.sync_request(&link, Utc::now()).unwrap();
        assert_eq!(offer.capacity, 1);
        let mut reply = handover(&task);
        let assignment = reply.assignment.as_mut().unwrap();
        assignment.task.resources = vec!["tests".into()];
        assignment
            .resource_limits
            .insert("tests".into(), origin_limit);
        let id = assignment.run.id.clone();
        let local = holding(&mut engine, &task, "local", &["tests"]);
        active_run(&mut engine, &local);
        engine.synced(Utc::now(), Ok(reply)).await.unwrap();
        let state = engine.sync_request(&link, Utc::now()).unwrap();
        assert!(state.refused[&id].contains(why), "{state:?}");
        assert!(engine.store.get(&id).unwrap().is_none());
        assert_eq!(engine.slots().unwrap(), 1);
    }
}

#[tokio::test]
async fn the_origin_accounts_for_the_workers_own_resource_holders() {
    let (_root, mut origin, mut task) = origin();
    let (_other, mut worker, local) = worker();
    limit_resources(&mut origin, 2, &[("tests", 1)]);
    limit_resources(&mut worker, 2, &[("tests", 1)]);
    task.resources = vec!["tests".into()];
    Arc::make_mut(&mut origin.config)
        .tasks
        .insert(task.id.clone(), task.clone());
    let local = holding(&mut worker, &local, "local", &["tests"]);
    let holder = active_run(&mut worker, &local);
    let run = origin.enqueue(&task, Utc::now(), false).unwrap();
    let request = |worker: &Engine| {
        worker
            .sync_request(worker.config.settings.worker.as_ref().unwrap(), Utc::now())
            .unwrap()
    };
    let busy = request(&worker);
    assert_eq!(busy.capacity, 1);
    assert!(
        origin
            .worker_sync(busy, Utc::now())
            .unwrap()
            .assignment
            .is_none()
    );
    assert_eq!(
        origin.awaited_worker(&run, &task, Utc::now()).unwrap(),
        None
    );
    finish(&mut worker, &holder, RunStatus::Success, "done");
    let reply = origin.worker_sync(request(&worker), Utc::now()).unwrap();
    let assignment = reply.assignment.unwrap();
    assert_eq!(assignment.run.id, run.id);
    assert_eq!(assignment.resource_limits["tests"], 1);
}

#[tokio::test]
async fn two_machines_can_exchange_explicit_requests_with_one_slot_each() {
    fn waiting(here: &str, there: &str) -> (tempfile::TempDir, Engine, RunRecord) {
        let (root, mut engine, mut task) = worker();
        task.id = format!("from-{here}");
        task.workers = vec![there.into()];
        let config = Arc::make_mut(&mut engine.config);
        config.settings.max_concurrent = 1;
        config.settings.worker_id = Some(here.into());
        config.settings.worker.as_mut().unwrap().origin = there.into();
        config.tasks.insert(task.id.clone(), task.clone());
        let run = engine
            .queue(
                &task,
                Utc::now(),
                queue::Source::Manual {
                    guard: task.manual_guard(&engine.config.settings),
                    settings: None,
                    worker: Some(there.into()),
                },
            )
            .unwrap();
        (root, engine, run)
    }
    let (_mini, mut mini, to_studio) = waiting("mini", "studio");
    let (_studio, mut studio, to_mini) = waiting("studio", "mini");
    let offer = |engine: &Engine| {
        engine
            .sync_request(engine.config.settings.worker.as_ref().unwrap(), Utc::now())
            .unwrap()
    };
    let from_studio = offer(&studio);
    let from_mini = offer(&mini);
    let now = Utc::now();
    let mut for_studio = mini.worker_sync(from_studio, now).unwrap();
    let mut for_mini = studio.worker_sync(from_mini, now).unwrap();
    for_studio.assignment.as_mut().unwrap().task.repo = to_mini.repo.clone();
    for_mini.assignment.as_mut().unwrap().task.repo = to_studio.repo.clone();
    studio.synced(now, Ok(Box::new(for_studio))).await.unwrap();
    mini.synced(now, Ok(Box::new(for_mini))).await.unwrap();
    assert_eq!(status(&studio, &to_studio), RunStatus::Starting);
    assert_eq!(status(&mini, &to_mini), RunStatus::Starting);
    assert_eq!(offer(&mini).capacity, 0);
    assert_eq!(offer(&studio).capacity, 0);
}

async fn running_assignment(engine: &mut Engine, task: &Task, name: &str) -> RunRecord {
    let mut reply = handover(task);
    let assignment = reply.assignment.as_mut().unwrap();
    assignment.task.id = name.into();
    assignment.run.task_id = name.into();
    let id = assignment.run.id.clone();
    engine.synced(Utc::now(), Ok(reply)).await.unwrap();
    engine.workers.remove(&id).unwrap().abort();
    let mut run = engine.record(&id).unwrap();
    run.worktree = Some(task.repo.clone());
    working_run(engine, run)
}

#[tokio::test]
async fn a_paused_worker_reports_stop_delivery_and_blocks_new_turns_in_the_retained_tab() {
    let (root, mut engine, task) = worker();
    let mut run = running_assignment(&mut engine, &task, "review").await;
    run.target = Some(tern_tab(&engine, root.path(), &run, 1, &[]));
    engine
        .persist(&mut run, "running in the worker tab")
        .unwrap();
    let state = tern_state(root.path());
    std::fs::write(state.join("down"), "").unwrap();
    Arc::make_mut(&mut engine.config).settings.worker = None;
    engine
        .link_tick(Utc::now() + TimeDelta::seconds(GRACE + 1))
        .await
        .unwrap();
    let failed = engine.record(&run.id).unwrap();
    assert!(failed.awaiting_stop && !failed.interrupt_sent);
    assert!(
        failed
            .summary
            .unwrap()
            .contains("interrupt delivery failed")
    );
    assert_eq!(engine.slots().unwrap(), 1);
    std::fs::remove_file(state.join("down")).unwrap();
    engine
        .apply_observation(&run.id, native("working"))
        .await
        .unwrap();
    let waiting = engine.record(&run.id).unwrap();
    assert!(waiting.awaiting_stop && waiting.interrupt_sent);
    assert!(waiting.summary.unwrap().contains("stop requested"));
    engine
        .apply_observation(&run.id, native("idle"))
        .await
        .unwrap();
    let stopped = engine.record(&run.id).unwrap();
    assert!(!stopped.awaiting_stop);
    assert!(
        stopped
            .summary
            .unwrap()
            .contains("stopped after losing contact")
    );
    assert_eq!(engine.status().unwrap()["runs"][0]["resume_blocked"], true);
    engine
        .apply_observation(&run.id, native("working"))
        .await
        .unwrap();
    let refused = engine.record(&run.id).unwrap();
    assert_eq!(refused.segment, run.segment);
    assert_eq!(refused.status, RunStatus::Interrupted);
    assert!(refused.awaiting_stop && refused.interrupt_sent);
    assert_eq!(
        std::fs::read_to_string(state.join("panes/101/input")).unwrap(),
        "keys Escape\nkeys Escape\n"
    );
}

#[tokio::test]
async fn withdrawal_survives_restart_before_the_stop_is_confirmed() {
    for order in [Order::Revoked, Order::Settled] {
        let (root, mut engine, task) = worker();
        let mut run = running_assignment(&mut engine, &task, "review").await;
        run.target = Some(tern_tab(&engine, root.path(), &run, 1, &[]));
        engine.persist(&mut run, "live worker tab").unwrap();
        engine
            .synced(Utc::now(), Ok(answer(&run.id, order)))
            .await
            .unwrap();
        let stopping = engine.record(&run.id).unwrap();
        assert!(stopping.awaiting_stop && !stopping.released);
        let mut restarted = engine_for(engine.paths.clone(), (*engine.config).clone());
        restarted.recover_leases().unwrap();
        assert!(restarted.origin_blocks_resume(&run.id));
        restarted
            .synced(Utc::now(), Ok(answer(&run.id, Order::Keep)))
            .await
            .unwrap();
        // The stand-in reports idle to the command, before another sync.
        let error = restarted
            .command(Command::Resume {
                run_id: run.id.clone(),
                expected: None,
            })
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("confirmation from the origin"),
            "{error:#}"
        );
        let stopped = restarted.record(&run.id).unwrap();
        assert!(stopped.released && !stopped.awaiting_stop);
        assert_eq!(restarted.leased(&run.id).is_none(), order == Order::Revoked);
        restarted
            .apply_observation(&run.id, native("blocked"))
            .await
            .unwrap();
        let refused = restarted.record(&run.id).unwrap();
        assert_eq!(refused.segment, run.segment);
        assert!(refused.released && refused.awaiting_stop && refused.interrupt_sent);
    }
}

#[tokio::test]
async fn an_approval_and_a_busy_run_resume_in_turn_after_losing_contact() {
    let (_root, mut engine, task) = worker();
    let a = running_assignment(&mut engine, &task, "approval").await;
    engine
        .apply_observation(&a.id, native("blocked"))
        .await
        .unwrap();
    let b = running_assignment(&mut engine, &task, "busy").await;
    let link = Arc::make_mut(&mut engine.config)
        .settings
        .worker
        .take()
        .unwrap();
    let now = Utc::now() + TimeDelta::seconds(GRACE + 1);
    engine.link_tick(now).await.unwrap();
    Arc::make_mut(&mut engine.config).settings.worker = Some(link.clone());
    assert_eq!(engine.slots().unwrap(), 0);
    assert_eq!(engine.sync_request(&link, now).unwrap().capacity, 0);
    let mut keep = answer(&a.id, Order::Keep);
    keep.orders.insert(b.id.clone(), Order::Keep);
    engine.synced(now, Ok(keep)).await.unwrap();
    let (first, second) = if a.id < b.id { (a, b) } else { (b, a) };
    assert_eq!(status(&engine, &first), RunStatus::Starting);
    assert_eq!(status(&engine, &second), RunStatus::Interrupted);
    assert!(engine.leasing.leases[&second.id].paused);
    engine.workers.remove(&first.id).unwrap().abort();
    let started = engine.record(&first.id).unwrap();
    finish(&mut engine, &started, RunStatus::Success, "done");
    engine
        .synced(now, Ok(answer(&second.id, Order::Keep)))
        .await
        .unwrap();
    assert_eq!(status(&engine, &second), RunStatus::Starting);
    assert_eq!(engine.slots().unwrap(), 1);
}

#[tokio::test]
async fn a_resume_checks_the_assigned_resource_limit_even_if_local_limits_allow_it() {
    let (_root, mut engine, task) = worker();
    limit_resources(&mut engine, 3, &[("tests", 2)]);
    let mut reply = handover(&task);
    let assignment = reply.assignment.as_mut().unwrap();
    assignment.task.resources = vec!["tests".into()];
    assignment.resource_limits.insert("tests".into(), 1);
    let id = assignment.run.id.clone();
    engine.synced(Utc::now(), Ok(reply)).await.unwrap();
    let mut run = engine.record(&id).unwrap();
    run = working_run(&mut engine, run);
    let stopped = engine.interrupt_run(run, false).await.unwrap();
    let local = holding(&mut engine, &task, "local", &["tests"]);
    active_run(&mut engine, &local);
    let error = engine.launch_resume(stopped, None).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("resource 'tests' is at its limit of 1")
    );
}

#[tokio::test]
async fn a_worker_rechecks_max_runs_even_with_a_spare_global_slot() {
    let (_root, mut engine, task) = worker();
    let second = handover(&task);
    let mut first = handover(&task);
    let assignment = first.assignment.as_mut().unwrap();
    assignment.task.id = "first".into();
    assignment.run.task_id = "first".into();
    engine.synced(Utc::now(), Ok(first)).await.unwrap();
    let id = second.assignment.as_ref().unwrap().run.id.clone();
    engine.synced(Utc::now(), Ok(second)).await.unwrap();
    let state = engine
        .sync_request(engine.config.settings.worker.as_ref().unwrap(), Utc::now())
        .unwrap();
    assert_eq!(state.capacity, 0);
    assert!(state.refused[&id].contains("at capacity"));
    assert_eq!(engine.slots().unwrap(), 1);
}

#[tokio::test]
async fn checks_spent_on_the_origin_reduce_only_the_first_segment_on_the_worker() {
    let (_root, mut engine, task) = worker();
    let mut reply = handover(&task);
    let run = &mut reply.assignment.as_mut().unwrap().run;
    let id = run.id.clone();
    let left = run_timeout(run).unwrap() - TimeDelta::milliseconds(12345);
    run.started_at = Some(fixed_time());
    run.deadline = Some(fixed_time() + left);
    engine.synced(Utc::now(), Ok(reply)).await.unwrap();
    let saved = engine.record(&id).unwrap();
    assert_eq!(saved.deadline.unwrap() - saved.started_at.unwrap(), left);
    assert_eq!(saved.timeout_secs, task.timeout_secs);
}

#[tokio::test]
async fn the_worker_cannot_create_a_second_claim_or_shared_lock_locally() {
    let (_root, mut engine, task) = worker();
    let mut reply = handover(&task);
    let assignment = reply.assignment.as_mut().unwrap();
    assignment.shared_locks.push("ui".into());
    let id = assignment.run.id.clone();
    engine.synced(Utc::now(), Ok(reply)).await.unwrap();
    let error = engine.claim("issue:1", &id, None, None).unwrap_err();
    assert!(error.to_string().contains("on the origin"));
    assert!(engine.store.claim("issue:1").unwrap().is_none());
    let acquire = |name: &str| Command::LockAcquire {
        name: name.into(),
        run_id: id.clone(),
    };
    let error = engine.command(acquire("ui")).await.unwrap_err();
    assert!(error.to_string().contains("on the origin"));
    assert!(engine.store.lock("ui").unwrap().is_none());
    assert_eq!(
        engine.command(acquire("local")).await.unwrap()["acquired"],
        true
    );
}

#[tokio::test]
async fn accepted_reports_up_to_one_mib_keep_artifacts_and_context_on_the_origin() {
    for bytes in [512 * 1024 + 1, 1024 * 1024] {
        let (_root, mut origin, task) = origin();
        let (_checkout, mut worker, local) = worker();
        let run = origin.enqueue(&task, Utc::now(), false).unwrap();
        let mut reply = sync(&mut origin, 1, vec![]);
        reply.assignment.as_mut().unwrap().task.repo = local.repo;
        worker
            .synced(Utc::now(), Ok(Box::new(reply)))
            .await
            .unwrap();
        let mut copy = worker.record(&run.id).unwrap();
        let text = r#"{"outcome":"success","summary":"done","artifacts":["https://example.org/pr/1"],"memory":{"decision":"keep"}} "#;
        let mut padded = String::with_capacity(bytes);
        padded.push_str(text);
        padded.extend(std::iter::repeat_n(' ', bytes - text.len()));
        std::fs::write(&copy.result_path, &padded).unwrap();
        let report = read_result(&copy.result_path).unwrap();
        let stamp = file_stamp(&copy.result_path).unwrap();
        worker
            .commit_report(&mut copy, report, stamp, Utc::now(), Reporter::Here)
            .unwrap();
        if bytes == 1024 * 1024 {
            std::fs::write(&copy.result_path, padded + " ").unwrap();
            assert!(
                read_result(&copy.result_path)
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("exceeds 1 MiB")
            );
        } else {
            std::fs::remove_file(&copy.result_path).unwrap();
        }
        worker.recover_leases().unwrap();
        let request = worker
            .sync_request(worker.config.settings.worker.as_ref().unwrap(), Utc::now())
            .unwrap();
        assert_eq!(request.runs[0].report.as_ref().unwrap().len(), bytes);
        let reply = origin.worker_sync(request, Utc::now()).unwrap();
        assert_eq!(reply.orders[&run.id], Order::Settled);
        assert_eq!(
            origin.record(&run.id).unwrap().artifacts,
            ["https://example.org/pr/1"]
        );
        assert_eq!(
            origin
                .store
                .task_memory(&task)
                .unwrap()
                .unwrap()
                .memory
                .decision,
            "keep"
        );
    }
}

#[tokio::test]
async fn a_finished_attention_report_survives_agent_exit_before_sync() {
    for exit in [
        Observation::Exited,
        Observation::Gone,
        Observation::IdentityChanged,
    ] {
        let (_root, mut origin, task) = origin();
        let (_checkout, mut worker, local) = worker();
        let run = origin.enqueue(&task, Utc::now(), false).unwrap();
        let mut offer = sync(&mut origin, 1, vec![]);
        offer.assignment.as_mut().unwrap().task.repo = local.repo;
        worker
            .synced(Utc::now(), Ok(Box::new(offer)))
            .await
            .unwrap();
        worker.workers.remove(&run.id).unwrap().abort();
        let copy = worker.record(&run.id).unwrap();
        let copy = working_run(&mut worker, copy);
        let text = r#"{"outcome":"needs_attention","summary":"review changes","artifacts":["https://example.org/pr/7"]}"#;
        let saved = report(&mut worker, &copy, text).await;
        let closed = !matches!(exit, Observation::Exited);
        worker.apply_observation(&run.id, exit).await.unwrap();
        let retained = worker.record(&run.id).unwrap();
        assert_eq!(retained.status, RunStatus::Attention);
        assert_eq!(retained.tab_closed, closed);
        assert_eq!(retained.finished_at, saved.finished_at);
        assert_eq!(retained.summary, saved.summary);

        let link = worker.config.settings.worker.as_ref().unwrap();
        let request = worker.sync_request(link, Utc::now()).unwrap();
        let reply = origin.worker_sync(request, Utc::now()).unwrap();
        assert_eq!(reply.orders[&run.id], Order::Reported(0));
        let received = origin.record(&run.id).unwrap();
        assert_eq!(received.status, RunStatus::Attention);
        assert_eq!(received.finished_at, saved.finished_at);
        assert_eq!(received.summary.as_deref(), Some("review changes"));
        assert_eq!(received.artifacts, ["https://example.org/pr/7"]);
    }
}

#[tokio::test]
async fn a_refused_resume_cannot_relabel_an_unsent_result() {
    let (_root, mut worker, local) = worker();
    let mut run = running_assignment(&mut worker, &local, "review").await;
    run.worktree = Some(worker.paths.state_dir.join("removed-worktree"));
    worker.persist(&mut run, "worktree removed").unwrap();
    let text = r#"{"outcome":"needs_attention","summary":"review changes"}"#;
    let saved = report(&mut worker, &run, text).await;
    let error = worker.launch_resume(saved.clone(), None).await.unwrap_err();
    assert!(error.to_string().contains("is missing"));
    assert_eq!(status(&worker, &run), RunStatus::Failed);
    worker.recover_leases().unwrap();
    let link = worker.config.settings.worker.as_ref().unwrap();
    let request = worker.sync_request(link, Utc::now()).unwrap();
    let sent = &request.runs[0];
    assert_eq!(sent.status, RunStatus::Attention);
    assert_eq!(sent.finished_at, saved.finished_at);
    assert_eq!(sent.report.as_deref(), Some(text));
}

#[tokio::test]
async fn only_confirmed_segments_stop_sending_reports_even_after_restart() {
    let (_root, mut origin, task) = origin();
    let (_checkout, mut worker, local) = worker();
    let run = origin.enqueue(&task, Utc::now(), false).unwrap();
    let mut reply = sync(&mut origin, 1, vec![]);
    reply.assignment.as_mut().unwrap().task.repo = local.repo;
    worker
        .synced(Utc::now(), Ok(Box::new(reply)))
        .await
        .unwrap();
    let link = worker.config.settings.worker.clone().unwrap();
    let mut copy = worker.record(&run.id).unwrap();
    copy.prompt_submitted = true;
    let save = |worker: &mut Engine, copy: &mut RunRecord, summary: &str| {
        let text = json!({"outcome":"needs_attention","summary":summary,"artifacts":[]});
        std::fs::write(&copy.result_path, text.to_string()).unwrap();
        let report = read_result(&copy.result_path).unwrap();
        let stamp = file_stamp(&copy.result_path).unwrap();
        worker
            .commit_report(copy, report, stamp, Utc::now(), Reporter::Here)
            .unwrap();
    };
    save(&mut worker, &mut copy, "first");
    let first = worker.sync_request(&link, Utc::now()).unwrap();
    origin.worker_sync(first, Utc::now()).unwrap();
    worker
        .synced(Utc::now(), Err("lost reply".into()))
        .await
        .unwrap();
    let retry = worker.sync_request(&link, Utc::now()).unwrap();
    assert!(retry.runs[0].report.is_some());
    let events = event_reasons(&origin, &run).len();
    let reply = origin.worker_sync(retry, Utc::now()).unwrap();
    assert_eq!(event_reasons(&origin, &run).len(), events);

    // A reply in flight can only acknowledge the segment it saw.
    copy.segment += 1;
    save(&mut worker, &mut copy, "second");
    worker
        .synced(Utc::now(), Ok(Box::new(reply)))
        .await
        .unwrap();
    let second = worker.sync_request(&link, Utc::now()).unwrap();
    assert!(second.runs[0].report.as_deref().unwrap().contains("second"));
    let reply = origin.worker_sync(second, Utc::now()).unwrap();
    worker
        .synced(Utc::now(), Ok(Box::new(reply)))
        .await
        .unwrap();
    worker.recover_leases().unwrap();
    let next = worker.sync_request(&link, Utc::now()).unwrap();
    assert_eq!(next.runs[0].id, run.id);
    assert!(!next.runs[0].report_pending && next.runs[0].report.is_none());
    assert!(next.runs[0].summary.is_none());
    let reply = origin.worker_sync(next, Utc::now()).unwrap();
    assert_eq!(reply.orders[&run.id], Order::Keep);
    assert_eq!(
        origin.record(&run.id).unwrap().summary.as_deref(),
        Some("second")
    );
}

#[tokio::test]
async fn a_pending_result_survives_silence_a_forgotten_run_and_a_late_branch_check() {
    let (_root, mut engine, task) = origin();
    let run = lent(&mut engine, &task);
    let result = reported(
        &run,
        RunStatus::Attention,
        r#"{"outcome":"needs_attention","summary":"review my changes","artifacts":[]}"#,
    );
    let deferred = Progress {
        report_pending: true,
        report: None,
        summary: None,
        ..result.clone()
    };
    let reply = sync(&mut engine, 0, vec![deferred]);
    assert_eq!(reply.orders[&run.id], Order::SendReport);
    let mut restarted = engine_for(engine.paths.clone(), (*engine.config).clone());
    restarted.recover().await.unwrap();
    for missing in [false, true] {
        if missing {
            sync(&mut restarted, 1, vec![]);
        }
        silence(&mut restarted, &run);
        restarted.check_silent_workers(Utc::now()).unwrap();
        restarted
            .lent_branch(&run.id, Ok(false), Utc::now())
            .unwrap();
        assert_eq!(runs_of(&restarted, &task).len(), 1);
        assert!(restarted.store.blocking(&task.id, None).unwrap().is_some());
    }
    let reply = sync(&mut restarted, 0, vec![result]);
    assert_eq!(reply.orders[&run.id], Order::Reported(0));
    assert_eq!(
        restarted.record(&run.id).unwrap().summary.as_deref(),
        Some("review my changes")
    );
    assert!(!restarted.store.loans().unwrap()[&run.id].report_pending);
}

#[tokio::test]
async fn a_worker_resumes_before_delivery_and_reports_each_segment_once_in_order() {
    let (_root, mut origin, task) = origin();
    let (_checkout, mut worker, local) = worker();
    let run = origin.enqueue(&task, Utc::now(), false).unwrap();
    let mut offer = sync(&mut origin, 1, vec![]);
    offer.assignment.as_mut().unwrap().task.repo = local.repo.clone();
    worker
        .synced(Utc::now(), Ok(Box::new(offer)))
        .await
        .unwrap();
    worker.workers.remove(&run.id).unwrap().abort();
    let mut copy = worker.record(&run.id).unwrap();
    copy.worktree = Some(local.repo);
    copy = working_run(&mut worker, copy);
    let link = worker.config.settings.worker.clone().unwrap();
    let save = |engine: &mut Engine, run: &mut RunRecord, summary: &str| {
        let text = json!({"outcome":"needs_attention","summary":summary,
            "artifacts":[format!("https://example.org/{summary}")]});
        std::fs::write(&run.result_path, text.to_string()).unwrap();
        let report = read_result(&run.result_path).unwrap();
        let stamp = file_stamp(&run.result_path).unwrap();
        engine
            .commit_report(run, report, stamp, Utc::now(), Reporter::Here)
            .unwrap();
    };
    save(&mut worker, &mut copy, "first");
    let mut deferred = worker.sync_request(&link, Utc::now()).unwrap();
    deferred.runs[0].report = None;
    deferred.runs[0].report_pending = true;
    assert_eq!(
        origin.worker_sync(deferred, Utc::now()).unwrap().orders[&run.id],
        Order::SendReport
    );
    let resume = Command::Resume {
        run_id: run.id.clone(),
        expected: None,
    };
    worker.command(resume).await.unwrap();
    worker.workers.remove(&run.id).unwrap().abort();
    std::fs::remove_file(&copy.result_path).unwrap();
    let next = worker.record(&run.id).unwrap();
    copy = working_run(&mut worker, next);
    worker.recover_leases().unwrap();
    let live = worker.sync_request(&link, Utc::now()).unwrap();
    let state = &live.runs[0];
    assert_eq!(state.status, RunStatus::Working);
    assert_eq!(state.segment, 1);
    assert_eq!(state.previous.as_ref().unwrap().segment, 0);
    assert!(state.report.as_ref().unwrap().contains("first"));
    let ack = origin.worker_sync(live, Utc::now()).unwrap();
    assert_eq!(ack.orders[&run.id], Order::Reported(0));
    let current = origin.record(&run.id).unwrap();
    assert_eq!((current.status, current.segment), (RunStatus::Working, 1));
    assert!(current.finished_at.is_none() && current.artifacts.is_empty());

    // Lose the receipt. A native turn reuses the same result path before
    // either earlier result was acknowledged on the worker.
    save(&mut worker, &mut copy, "second");
    worker
        .apply_observation(&run.id, native("working"))
        .await
        .unwrap();
    copy = worker.record(&run.id).unwrap();
    assert_eq!(copy.segment, 2);
    copy.native_session = None;
    save(&mut worker, &mut copy, "third");
    std::fs::write(&copy.result_path, "corrupt after commit").unwrap();
    worker.recover_leases().unwrap();
    origin.recover_loans().unwrap();
    for (segment, summary) in [(0, "first"), (1, "second"), (2, "third")] {
        let request = worker.sync_request(&link, Utc::now()).unwrap();
        assert_eq!(request.runs[0].segment, 2);
        assert!(request.runs[0].report.as_ref().unwrap().contains(summary));
        assert_eq!(request.runs[0].report_pending, segment != 2);
        let ack = origin.worker_sync(request, Utc::now()).unwrap();
        assert_eq!(ack.orders[&run.id], Order::Reported(segment));
        assert_eq!(
            origin.store.loans().unwrap()[&run.id].report_pending,
            segment != 2
        );
        worker.synced(Utc::now(), Ok(Box::new(ack))).await.unwrap();
        worker.recover_leases().unwrap();
    }
    let events = origin.store.events(&run.id).unwrap();
    let results: Vec<_> = events
        .iter()
        .filter(|event| event["kind"] == "human_wait")
        .map(|event| {
            (
                event["run"]["segment"].as_u64().unwrap(),
                event["run"]["summary"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(results, [(0, "first"), (1, "second"), (2, "third")]);
    let current = origin.record(&run.id).unwrap();
    assert_eq!(current.segment, 2);
    assert_eq!(current.artifacts, ["https://example.org/third"]);
    assert!(
        worker.sync_request(&link, Utc::now()).unwrap().runs[0]
            .report
            .is_none()
    );
}

#[tokio::test]
async fn only_a_valid_durable_result_can_release_a_claim_and_apply_context() {
    let (_root, mut engine, mut task) = origin();
    task.follow_up = true;
    task.enabled = true;
    Arc::make_mut(&mut engine.config)
        .tasks
        .insert(task.id.clone(), task.clone());
    let run = lent(&mut engine, &task);
    engine
        .command(Command::ClaimAcquire {
            key: "issue:1".into(),
            run_id: run.id.clone(),
            note: None,
            take_over: None,
        })
        .await
        .unwrap();
    let mut done = reported(
        &run,
        RunStatus::Success,
        r#"{"outcome":"success","summary":"done",
        "artifacts":["https://example.org/pr/7"],"memory":{"decision":"kept"},
        "follow_up":{"key":"ci","after":"20m","reason":"check CI"}}"#,
    );
    done.finished_at = Some(Utc::now());
    done.released = true;
    let retry = |engine: &mut Engine, progress: Progress| {
        let reply = sync(engine, 0, vec![progress]);
        assert_eq!(reply.orders[&run.id], Order::RetryReport);
        assert_eq!(status(engine, &run), RunStatus::Working);
        assert!(engine.store.has_claims(&run.id).unwrap());
        assert!(engine.store.task_memory(&task).unwrap().is_none());
        assert!(engine.store.follow_ups(&task).unwrap().is_empty());
        let loan = &engine.store.loans().unwrap()[&run.id];
        assert!(loan.report_pending && loan.reported.is_none());
    };
    for report in [
        None,
        Some("{".into()),
        Some(r#"{"outcome":"failed","summary":"wrong status"}"#.into()),
    ] {
        retry(
            &mut engine,
            Progress {
                report,
                ..done.clone()
            },
        );
    }
    std::fs::create_dir_all(&run.result_path).unwrap();
    retry(&mut engine, done.clone());
    std::fs::remove_dir(&run.result_path).unwrap();
    let db = rusqlite::Connection::open(&engine.paths.database).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_receipt BEFORE UPDATE OF reported ON loans
        WHEN NEW.reported IS NOT NULL BEGIN SELECT RAISE(ABORT, 'cannot save receipt'); END;",
    )
    .unwrap();
    retry(&mut engine, done.clone());
    db.execute_batch("DROP TRIGGER fail_receipt").unwrap();
    engine.recover_loans().unwrap();
    silence(&mut engine, &run);
    engine.lent_branch(&run.id, Ok(false), Utc::now()).unwrap();
    for _ in 0..2 {
        assert_eq!(
            sync(&mut engine, 0, vec![done.clone()]).orders[&run.id],
            Order::Settled
        );
    }
    assert!(!engine.store.has_claims(&run.id).unwrap());
    assert_eq!(
        engine.record(&run.id).unwrap().artifacts,
        ["https://example.org/pr/7"]
    );
    assert_eq!(
        engine
            .store
            .task_memory(&task)
            .unwrap()
            .unwrap()
            .memory
            .decision,
        "kept"
    );
    assert_eq!(engine.store.follow_ups(&task).unwrap()[0].key, "ci");
    assert_eq!(
        engine
            .store
            .events(&run.id)
            .unwrap()
            .iter()
            .filter(|e| e["kind"] == "agent_result")
            .count(),
        1
    );
}

#[tokio::test]
async fn a_failed_receipt_retries_after_a_heartbeat_not_in_every_batch() {
    let (_checkout, mut worker, task) = worker();
    let mut run = running_assignment(&mut worker, &task, "review").await;
    run.native_session = None;
    let link = worker.config.settings.worker.clone().unwrap();
    let text = r#"{"outcome":"needs_attention","summary":"review"}"#;
    std::fs::write(&run.result_path, text).unwrap();
    let report = read_result(&run.result_path).unwrap();
    let stamp = file_stamp(&run.result_path).unwrap();
    let now = Utc::now();
    worker
        .commit_report(&mut run, report, stamp, now, Reporter::Here)
        .unwrap();
    worker
        .synced(now, Ok(answer(&run.id, Order::RetryReport)))
        .await
        .unwrap();
    let batch = worker.sync_request(&link, now).unwrap();
    assert!(batch.runs[0].report_pending && batch.runs[0].report.is_none());
    let retry = worker
        .sync_request(&link, now + TimeDelta::seconds(leasing::SYNC_SECS))
        .unwrap();
    assert_eq!(retry.runs[0].report.as_deref(), Some(text));
}

#[tokio::test]
async fn a_pre_upgrade_worker_never_sends_a_replaced_result_as_the_original() {
    let (_checkout, mut worker, task) = worker();
    let mut run = running_assignment(&mut worker, &task, "review").await;
    let link = worker.config.settings.worker.clone().unwrap();
    std::fs::write(
        &run.result_path,
        r#"{"outcome":"success","summary":"done"}"#,
    )
    .unwrap();
    run.status = RunStatus::Success;
    run.summary = Some("done".into());
    run.report_stamp = file_stamp(&run.result_path).unwrap();
    run.finished_at = Some(Utc::now());
    worker
        .persist(&mut run, "worker result before upgrade")
        .unwrap();
    std::fs::write(
        &run.result_path,
        r#"{"outcome":"success","summary":"done","memory":{"decision":"changed"}}"#,
    )
    .unwrap();
    worker.recover_leases().unwrap();
    let request = worker.sync_request(&link, Utc::now()).unwrap();
    assert!(request.runs[0].report_pending && request.runs[0].report.is_none());
    assert!(request.runs[0].summary.is_none());
}

#[tokio::test]
async fn an_older_worker_cannot_lose_segment_information_during_an_exchange() {
    let (_root, mut origin, task) = origin();
    let run = origin.enqueue(&task, Utc::now(), false).unwrap();
    let mut old = request(1, vec![]);
    old.protocol = 3;
    let error = origin.worker_sync(old, Utc::now()).unwrap_err();
    assert!(error.to_string().contains("update reveil on both machines"));
    assert_eq!(status(&origin, &run), RunStatus::Queued);
}

#[tokio::test]
async fn a_deferred_success_does_not_settle_or_release_claims_before_its_report() {
    let (_root, mut engine, task) = origin();
    let run = lent(&mut engine, &task);
    let result = reported(
        &run,
        RunStatus::Success,
        r#"{"outcome":"success","summary":"done","artifacts":["https://example.org/pr/7"]}"#,
    );
    engine
        .command(Command::ClaimAcquire {
            key: "issue:7".into(),
            run_id: run.id.clone(),
            note: None,
            take_over: None,
        })
        .await
        .unwrap();
    let pending = Progress {
        report_pending: true,
        report: None,
        summary: None,
        ..result.clone()
    };
    let reply = sync(&mut engine, 0, vec![pending]);
    assert_eq!(reply.orders[&run.id], Order::SendReport);
    assert!(engine.store.has_claims(&run.id).unwrap());
    assert_eq!(engine.record(&run.id).unwrap().status, RunStatus::Working);
    let reply = sync(&mut engine, 0, vec![result]);
    assert_eq!(reply.orders[&run.id], Order::Settled);
    assert!(!engine.store.has_claims(&run.id).unwrap());
    assert_eq!(
        engine.record(&run.id).unwrap().artifacts,
        ["https://example.org/pr/7"]
    );
}

#[tokio::test]
async fn undeliverable_files_return_the_assignment_without_starting_it() {
    let (_root, mut origin, task) = origin();
    let (_checkout, mut worker, _) = worker();
    let run = origin.enqueue(&task, Utc::now(), false).unwrap();
    let mut reply = sync(&mut origin, 1, vec![]);
    let id = reply.assignment.take().unwrap().run.id;
    reply.refusal = Some((id.clone(), "cannot send shared files".into()));
    worker
        .synced(Utc::now(), Ok(Box::new(reply)))
        .await
        .unwrap();
    let request = worker
        .sync_request(worker.config.settings.worker.as_ref().unwrap(), Utc::now())
        .unwrap();
    assert_eq!(request.refused[&id], "cannot send shared files");
    assert!(worker.store.get(&id).unwrap().is_none());
    origin.worker_sync(request, Utc::now()).unwrap();
    let record = origin.record(&run.id).unwrap();
    assert!(record.released && record.status == RunStatus::Cancelled);
}

#[tokio::test]
async fn a_worker_stops_without_contact_and_forgets_a_revoked_run() {
    let (_root, mut engine, task) = worker();
    let reply = handover(&task);
    let id = reply.assignment.as_ref().unwrap().run.id.clone();
    let now = Utc::now();
    engine.synced(now, Ok(reply.clone())).await.unwrap();
    // The same reply again must not start the run twice.
    engine.synced(now, Ok(reply)).await.unwrap();
    let run = engine.record(&id).unwrap();
    assert_eq!(run.worker_id.as_deref(), Some("studio"));
    assert_eq!(engine.store.history(None, 10).unwrap().len(), 1);
    assert!(!engine.config.tasks[&task.id].enabled);
    // A reload reads a file that does not name the leased task.
    std::fs::write(&engine.paths.config, "[settings]\nworker_id = \"studio\"\n").unwrap();
    engine.reload(true).unwrap();
    assert_eq!(engine.config_error, None);
    assert!(engine.config.tasks.contains_key(&task.id));

    engine.leasing.leases.get_mut(&id).unwrap().contact = now - TimeDelta::seconds(GRACE + 1);
    // No ssh in this test: only the first half of the tick.
    Arc::make_mut(&mut engine.config).settings.worker = None;
    engine.link_tick(now).await.unwrap();
    assert!(engine.leasing.leases[&id].paused);
    assert!(!engine.record(&id).unwrap().status.holds_slot());
    let error = engine
        .command(Command::Resume {
            run_id: id.clone(),
            expected: None,
        })
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("confirmation from the origin"),
        "{error}"
    );

    engine
        .synced(now, Ok(answer(&id, Order::Revoked)))
        .await
        .unwrap();
    assert!(engine.leasing.leases.is_empty());
    assert!(engine.record(&id).unwrap().released);
    assert!(!engine.config.tasks.contains_key(&task.id));
    assert!(engine.store.leases().unwrap().is_empty());
    let error = engine
        .command(Command::Resume {
            run_id: id,
            expected: None,
        })
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("confirmation from the origin"),
        "{error}"
    );
}

#[tokio::test]
async fn a_worker_refuses_a_task_it_has_itself_or_cannot_check_out() {
    let (_root, mut engine, task) = worker();
    let reply = handover(&task);
    let id = reply.assignment.as_ref().unwrap().run.id.clone();
    Arc::make_mut(&mut engine.config)
        .tasks
        .insert(task.id.clone(), task.clone());
    engine.synced(Utc::now(), Ok(reply)).await.unwrap();
    assert!(engine.leasing.leases.is_empty());
    assert!(engine.store.get(&id).unwrap().is_none());

    let (_root, mut engine, task) = worker();
    std::fs::remove_dir(task.repo.join(".git")).unwrap();
    engine
        .synced(Utc::now(), Ok(handover(&task)))
        .await
        .unwrap();
    assert!(engine.store.history(None, 10).unwrap().is_empty());
}
