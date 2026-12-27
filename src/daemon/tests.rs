use super::*;
use std::collections::BTreeMap;

mod budgets;
mod cleanup;
mod continuity;
mod delegation;
mod dispatch;
mod loops;
mod outbox;
mod polling;
mod pr_watch;
mod preflight;
mod scheduling;
mod suspensions;

fn fixed_time() -> DateTime<Utc> {
    "2026-10-01T23:00:04Z".parse().unwrap()
}

impl Engine {
    fn enqueue(&mut self, task: &Task, at: DateTime<Utc>, manual: bool) -> Result<RunRecord> {
        let source = if manual {
            queue::Source::Manual {
                guard: task.manual_guard(&self.config.settings),
                settings: None,
                worker: None,
            }
        } else {
            queue::Source::Scheduled
        };
        self.queue(task, at, source)
    }
}

fn fixture() -> (tempfile::TempDir, Engine, Task) {
    let root = tempfile::tempdir().unwrap();
    let paths = Paths::new(
        Some(root.path().join("config.toml")),
        Some(root.path().join("state")),
    )
    .unwrap();
    paths.ensure_state().unwrap();
    let repo = root.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let task = Task {
        id: "review".into(),
        description: "Review temporary repository".into(),
        enabled: true,
        prompt: "Inspect only the temporary repository.".into(),
        repo,
        base_remote: "origin".into(),
        base_branch: "main".into(),
        timezone: "Asia/Tokyo".into(),
        timeout_secs: 7200,
        max_unchecked_secs: None,
        max_start_delay_secs: None,
        model: None,
        thinking: None,
        advisor_model: None,
        advisor_enabled: None,
        advisor_review_mode: None,
        advisor_review_interval: None,
        advisor_sync_backlog: None,
        fallback_chains: None,
        rrule: "FREQ=DAILY".into(),
        dtstart: "2026-10-01T08:00:04".into(),
        poll_interval_secs: None,
        max_poll_failures: None,
        max_poll_unchecked_secs: None,
        poll_windows: None,
        loop_interval_secs: 0,
        loop_windows: None,
        preflight: Vec::new(),
        probe: Vec::new(),
        worktree_preflight: Vec::new(),
        sources: Vec::new(),
        inputs: Vec::new(),
        budget: None,
        reschedule: None,
        follow_up: false,
        loop_limit: Default::default(),
        usage_defer: true,
        pull: true,
        resources: Vec::new(),
        auto_clear_merged_pr: false,
        workers: Vec::new(),
        reclaim_checks: Vec::new(),
    };
    let config = Config {
        settings: Settings {
            max_concurrent: 2,
            max_preflight_concurrent: 2,
            tern_session: "reveil".into(),
            worker_id: None,
            worker_name: None,
            usage: None,
            resource_limits: BTreeMap::new(),
            delegation: Default::default(),
            worker: None,
        },
        tasks: BTreeMap::from([(task.id.clone(), task.clone())]),
        sources: BTreeMap::new(),
    };
    std::fs::write(&paths.config, "[settings]\n").unwrap();
    let engine = engine_for(paths, config);
    (root, engine, task)
}

/// An engine over the state at `paths`, as a restarted daemon would open it.
/// Its Tern is the stand-in and its git and wt fail at once, so no test
/// starts a real program.
fn engine_for(paths: Paths, config: Config) -> Engine {
    let (worker_tx, _) = mpsc::channel(8);
    let (usage_tx, _) = mpsc::channel(8);
    let root = paths.config.parent().unwrap().to_path_buf();
    let config_stamp = config::stamp(&paths.config).unwrap();
    let mut engine = Engine {
        store: Store::open(&paths.database).unwrap(),
        budgets: budget::Tracker::new(&config),
        paths,
        config: Arc::new(config),
        tools: Tools {
            git: "/usr/bin/false".into(),
            wt: "/usr/bin/false".into(),
            ..Tools::default()
        },
        config_error: None,
        config_stamp,
        next_due: HashMap::new(),
        overrides: HashMap::new(),
        terns: HashMap::new(),
        notifications: JoinSet::new(),
        workers: HashMap::new(),
        screen_workers: HashMap::new(),
        screenings: HashMap::new(),
        polls: poll::Polls::default(),
        screened_revision_freshness: SCREENED_REVISION_FRESHNESS,
        worker_tx,
        observation_failed: false,
        queue_waiting: 0,
        task_config_errors: BTreeMap::new(),
        suspensions: Vec::new(),
        query_rx: mpsc::channel(1).1,
        observing_since: None,
        last_observed_at: None,
        last_tick: Utc::now(),
        usage: None,
        usage_error: None,
        usage_fetching: false,
        usage_attempted: None,
        usage_tx,
        pulled: HashSet::new(),
        lending: lending::Lending::default(),
        leasing: leasing::Leasing::default(),
        load: load::Meter::default(),
    };
    stand_in_tern(&mut engine, &root, &tern_state(&root));
    engine
}

/// Where the stand-in Tern of the engine under `root` keeps its state.
fn tern_state(root: &Path) -> PathBuf {
    root.join("tern")
}

/// Make the engine's Tern a stand-in `tern` whose state is the directory
/// `state` (`tests/tern/fake-tern.sh`). Notifications go to
/// `state/notify.log`, one line each.
fn stand_in_tern(engine: &mut Engine, root: &Path, state: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let fakes = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/tern");
    std::fs::create_dir_all(state).unwrap();
    let wrapper = root.join("tern.sh");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nFAKE_TERN='{}' exec '{fakes}/fake-tern.sh' \"$@\"\n",
            state.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let osascript = root.join("osascript.sh");
    std::fs::write(
        &osascript,
        format!(
            "#!/bin/sh\nfor message; do :; done\necho \"$message\" >>'{}/notify.log'\n",
            state.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&osascript, std::fs::Permissions::from_mode(0o755)).unwrap();
    let session = engine.config.settings.tern_session.clone();
    let tern = Tern::with_programs(
        crate::tern::Programs {
            tern: wrapper,
            reveil: "/usr/bin/false".into(),
            shell: vec!["/bin/sh".into(), "-c".into()],
            omp: "/usr/bin/false".into(),
            osascript,
        },
        &session,
        &engine.paths.runs_dir,
        Duration::from_secs(1),
    );
    engine.terns.insert(session, tern);
}

fn active_run(engine: &mut Engine, task: &Task) -> RunRecord {
    let mut run = engine.enqueue(task, fixed_time(), true).unwrap();
    engine
        .reserve_slot(&mut run, task, None, Utc::now())
        .unwrap();
    working_run(engine, run)
}

fn working_run(engine: &mut Engine, mut run: RunRecord) -> RunRecord {
    run.status = RunStatus::Working;
    run.prompt_submitted = true;
    run.saw_activity = true;
    run.native_session = Some(NativeSession {
        source: "test".into(),
        agent: "omp".into(),
        kind: "path".into(),
        value: engine
            .paths
            .run_dir(&run.id)
            .join("native.jsonl")
            .display()
            .to_string(),
    });
    std::fs::create_dir_all(engine.paths.run_dir(&run.id)).unwrap();
    engine
        .persist(&mut run, "test native execution observed")
        .unwrap();
    engine.record(&run.id).unwrap()
}

/// Give `run` a tab in the stand-in Tern, as a launch that started leaves
/// it: reveil's records as the launch guard and the extension write them,
/// and pane 101, whose command names the launch. The agent is idle in the
/// run's saved conversation after `turns` loops. `extra_panes` share the
/// tab.
fn tern_tab(
    engine: &Engine,
    root: &Path,
    run: &RunRecord,
    turns: u64,
    extra_panes: &[&str],
) -> TernTarget {
    let state = tern_state(root);
    let launch_dir = engine.paths.run_dir(&run.id).join("launches/l1");
    std::fs::create_dir_all(&launch_dir).unwrap();
    std::fs::write(
        launch_dir.join("started.json"),
        json!({"launch_id": "l1", "pid": 1, "tern_pane": "101", "at": fixed_time()}).to_string(),
    )
    .unwrap();
    std::fs::write(
        launch_dir.join("state.json"),
        json!({
            "launch_id": "l1", "pid": 1, "seq": 9, "updated_at": fixed_time(),
            "phase": "idle", "session_file": run.native_session.as_ref().unwrap().value,
            "session_id": "s", "turns": turns,
            "stop_reason": (turns > 0).then_some("stop"), "approvals": [],
            "blocked": 0, "moved": [],
        })
        .to_string(),
    )
    .unwrap();
    std::fs::create_dir_all(state.join("panes/101")).unwrap();
    std::fs::write(state.join("session"), "").unwrap();
    std::fs::write(
        state.join("panes/101/argv"),
        format!("reveil\nlaunch\n{}\n", launch_dir.display()),
    )
    .unwrap();
    for pane in extra_panes {
        std::fs::create_dir_all(state.join("panes").join(pane)).unwrap();
        std::fs::write(state.join("panes").join(pane).join("argv"), "zsh\n").unwrap();
        std::fs::write(state.join("panes").join(pane).join("tab"), "101\n").unwrap();
    }
    TernTarget {
        window: String::new(),
        session: "reveil".into(),
        launch_id: "l1".into(),
        launch_dir,
    }
}

#[tokio::test]
async fn an_unobservable_submission_keeps_its_original_deadline_and_slot() {
    let (root, mut engine, task) = fixture();
    let mut run = active_run(&mut engine, &task);
    run.target = Some(tern_tab(&engine, root.path(), &run, 0, &[]));
    engine
        .persist(&mut run, "owned target before Tern stops answering")
        .unwrap();
    // The launch started, so only Tern can say what its pane holds.
    std::fs::write(tern_state(root.path()).join("down"), "").unwrap();
    engine
        .worker_event(WorkerEvent::Failed {
            run_id: run.id.clone(),
            scope: Scope::Global,
            error: "connection disappeared after prompt write".into(),
        })
        .await
        .unwrap();
    let retained = engine.record(&run.id).unwrap();
    assert_eq!(retained.status, RunStatus::Working);
    assert_eq!(retained.deadline, run.deadline);
    assert_eq!(retained.segment, run.segment);
    assert_eq!(retained.native_session, run.native_session);
    assert_eq!(engine.slots().unwrap(), 1);
}

fn native(status: &str) -> Observation {
    Observation::Live(AgentObservation {
        status: status.into(),
        native_session: None,
        approval: None,
    })
}

#[test]
fn locked_task_skips_its_tick_without_blocking_other_tasks() {
    let (_root, mut engine, task) = fixture();
    let run = engine
        .enqueue(&task, fixed_time() - TimeDelta::seconds(1), true)
        .unwrap();
    engine
        .store
        .set_cursor(&task.id, fixed_time() - TimeDelta::seconds(1))
        .unwrap();
    engine.next_due.insert(task.id.clone(), Some(fixed_time()));
    engine.tick_at(fixed_time()).unwrap();
    let history = engine.store.history(Some(&task.id), 10).unwrap();
    assert_eq!(
        history
            .iter()
            .filter(|run| run.status == RunStatus::Skipped)
            .count(),
        1
    );
    assert_eq!(
        engine.store.blocking(&task.id, None).unwrap().unwrap().id,
        run.id
    );
    let mut other = task.clone();
    other.id = "other".into();
    assert_eq!(
        engine.enqueue(&other, fixed_time(), false).unwrap().status,
        RunStatus::Queued
    );
    assert!(engine.enqueue(&task, fixed_time(), true).is_err());
}

#[test]
fn suspended_clock_records_missed_work_instead_of_catching_up() {
    let (_root, mut engine, task) = fixture();
    let cursor = fixed_time() - TimeDelta::days(1);
    engine.store.set_cursor(&task.id, cursor).unwrap();
    engine.next_due.insert(task.id.clone(), Some(fixed_time()));
    engine.last_tick = cursor;
    engine.tick_at(fixed_time() + TimeDelta::days(3)).unwrap();
    let history = engine.store.history(None, 10).unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].status, RunStatus::Missed);
    assert_eq!(history[0].scheduled_at, fixed_time());
    assert!(engine.store.blocking(&task.id, None).unwrap().is_none());
}

#[test]
fn restart_discards_queued_work_but_preserves_running_deadline() {
    let (_root, mut engine, task) = fixture();
    let run = active_run(&mut engine, &task);
    let mut other = task.clone();
    other.id = "queued".into();
    other.enabled = false;
    let queued = engine.enqueue(&other, fixed_time(), true).unwrap();
    engine.store = Store::open(&engine.paths.database).unwrap();
    engine.cancel_queue("scheduler restarted").unwrap();
    let recovered = engine.record(&run.id).unwrap();
    assert_eq!(recovered.status, RunStatus::Working);
    assert_eq!(recovered.deadline, run.deadline);
    assert_eq!(
        engine.record(&queued.id).unwrap().status,
        RunStatus::Cancelled
    );
    assert!(engine.store.blocking(&other.id, None).unwrap().is_none());
}

/// The one run that continues the work of `run` after a restart.
fn continued(engine: &Engine, run: &RunRecord) -> RunRecord {
    let old = engine.record(&run.id).unwrap();
    assert_eq!(old.status, RunStatus::Cancelled, "{:?}", old.summary);
    assert!(old.released && !old.prompt_submitted);
    let mut runs = engine.store.history(Some(&run.task_id), 10).unwrap();
    runs.retain(|other| other.id != run.id);
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, RunStatus::Queued);
    runs.remove(0)
}

#[tokio::test]
async fn a_restart_starts_over_a_launch_that_had_no_tab_yet() {
    let (_root, mut engine, task) = fixture();
    let settings = ModelSettings {
        model: Some("provider/other".into()),
        thinking: Some("low".into()),
    };
    let source = queue::Source::Manual {
        guard: task.manual_guard(&engine.config.settings),
        settings: Some(settings.clone()),
        worker: Some("studio".into()),
    };
    let mut run = engine.queue(&task, fixed_time(), source).unwrap();
    begin_segment(&mut run, Utc::now()).unwrap();
    engine.persist(&mut run, "test setup started").unwrap();
    let mut restarted = engine_for(engine.paths.clone(), (*engine.config).clone());
    restarted.recover().await.unwrap();
    let next = continued(&restarted, &run);
    assert!(next.manual);
    assert_eq!(next.requested_worker.as_deref(), Some("studio"));
    assert_eq!(
        restarted.store.manual_settings(&next.id).unwrap(),
        Some(settings)
    );
    assert_eq!(restarted.slots().unwrap(), 0);
}

#[tokio::test]
async fn a_restart_never_turns_an_unreviewed_manual_run_into_a_scheduled_run() {
    let (_root, mut engine, task) = fixture();
    let mut run = new_record(&task, &engine.paths, Utc::now(), true);
    begin_segment(&mut run, Utc::now()).unwrap();
    engine
        .persist(&mut run, "legacy request without guard")
        .unwrap();

    let mut restarted = engine_for(engine.paths.clone(), (*engine.config).clone());
    restarted.recover().await.unwrap();
    assert_eq!(status(&restarted, &run), RunStatus::Cancelled);
    assert!(queued(&restarted).is_empty());
    assert!(
        event_reasons(&restarted, &run)
            .iter()
            .any(|why| why.contains("missing review snapshot"))
    );
}

#[tokio::test]
async fn a_restart_restores_only_a_still_enabled_follow_up_to_its_timer() {
    for enabled in [true, false] {
        let (_root, mut engine, mut task) = fixture();
        task.follow_up = true;
        let now = Utc::now();
        let parent = engine.enqueue(&task, now, false).unwrap();
        finish(&mut engine, &parent, RunStatus::Success, "check later");
        let check = FollowUp {
            task_id: task.id.clone(),
            key: "ci".into(),
            reason: "Check CI".into(),
            reference: None,
            due_at: chrono::SubsecRound::trunc_subsecs(now, 0),
            expires_at: chrono::SubsecRound::trunc_subsecs(now, 0) + TimeDelta::days(1),
            source_run: parent.id,
            attempt: 2,
        };
        engine.store.put_follow_up(&task, &check, now).unwrap();
        let reserved = engine.start_check(&task, &check, now).unwrap();

        task.follow_up = enabled;
        let mut config = (*engine.config).clone();
        config.tasks.insert(task.id.clone(), task.clone());
        let mut restarted = engine_for(engine.paths.clone(), config);
        restarted.recover().await.unwrap();
        assert_eq!(status(&restarted, &reserved), RunStatus::Cancelled);
        assert!(queued(&restarted).is_empty());
        let timers = restarted.store.due_follow_ups(now).unwrap();
        if enabled {
            assert_eq!(timers, [check]);
        } else {
            assert!(timers.is_empty());
        }
    }
}

#[tokio::test]
async fn a_launch_that_omp_never_took_up_starts_over_once() {
    let (_root, mut engine, task) = fixture();
    let mut run = starting_run(&mut engine, &task);
    let launch_dir = engine.paths.run_dir(&run.id).join("launches/l1");
    std::fs::create_dir_all(&launch_dir).unwrap();
    std::fs::write(launch_dir.join("consumed.json"), "{}").unwrap();
    run.target = Some(TernTarget {
        window: String::new(),
        session: "reveil".into(),
        launch_id: "l1".into(),
        launch_dir: launch_dir.clone(),
    });
    engine.persist(&mut run, "target saved").unwrap();
    let mut restarted = engine_for(engine.paths.clone(), (*engine.config).clone());
    restarted.recover().await.unwrap();
    let starting = restarted.record(&run.id).unwrap();
    assert_eq!(starting.status, RunStatus::Starting, "omp is on its way");

    // A permit that cannot be withdrawn could still start omp.
    let permit = launch_dir.join("permit.json");
    std::fs::remove_file(launch_dir.join("consumed.json")).unwrap();
    std::fs::create_dir(&permit).unwrap();
    restarted.observe_all().await.unwrap();
    let held = restarted.record(&run.id).unwrap();
    assert_eq!(held.status, RunStatus::Starting);
    assert_eq!(held.target, run.target);
    let runs = restarted.store.history(Some(&task.id), 10).unwrap();
    assert_eq!(runs.len(), 1);

    std::fs::remove_dir(&permit).unwrap();
    std::fs::write(&permit, "{}").unwrap();
    restarted.observe_all().await.unwrap();
    restarted.observe_all().await.unwrap();
    continued(&restarted, &run);
    // A tab that Tern opens late finds nothing it may start.
    assert!(!permit.exists());
}

#[tokio::test]
async fn a_restart_starts_over_an_idle_omp_that_got_no_prompt() {
    let (root, mut engine, task) = fixture();
    let mut run = starting_run(&mut engine, &task);
    let sessions = engine.paths.run_dir(&run.id).join("sessions");
    run.native_session = Some(NativeSession {
        source: "reveil:omp".into(),
        agent: "omp".into(),
        kind: "path".into(),
        value: sessions.join("s.jsonl").display().to_string(),
    });
    run.target = Some(tern_tab(&engine, root.path(), &run, 0, &[]));
    // The daemon went away before it saved what omp reported.
    run.native_session = None;
    engine.persist(&mut run, "target saved").unwrap();

    // While its worker is alive the launch belongs to that worker.
    engine
        .workers
        .insert(run.id.clone(), tokio::spawn(async {}));
    engine
        .apply_observation(&run.id, native("idle"))
        .await
        .unwrap();
    assert_eq!(engine.record(&run.id).unwrap().status, RunStatus::Starting);

    let mut restarted = engine_for(engine.paths.clone(), (*engine.config).clone());
    restarted.recover().await.unwrap();
    continued(&restarted, &run);
    assert!(tern_state(root.path()).join("closed/101").exists());
}

#[tokio::test]
async fn an_unsent_launch_is_kept_when_its_tab_may_be_in_use() {
    let (root, mut engine, task) = fixture();
    let mut run = starting_run(&mut engine, &task);
    let transcript = engine.paths.run_dir(&run.id).join("sessions/s.jsonl");
    run.native_session = Some(NativeSession {
        source: "reveil:omp".into(),
        agent: "omp".into(),
        kind: "path".into(),
        value: transcript.display().to_string(),
    });
    run.target = Some(tern_tab(&engine, root.path(), &run, 0, &["102"]));
    engine.persist(&mut run, "target saved").unwrap();
    let mut restarted = engine_for(engine.paths.clone(), (*engine.config).clone());
    restarted.recover().await.unwrap();
    let kept = restarted.record(&run.id).unwrap();
    assert_eq!(kept.status, RunStatus::Interrupted);
    assert!(!kept.released && !kept.tab_closed);
    assert!(kept.summary.unwrap().contains("resume the run"));
    assert_eq!(
        restarted.store.history(Some(&task.id), 10).unwrap().len(),
        1
    );
}

#[tokio::test]
async fn a_restart_never_repeats_a_prompt_that_may_have_been_sent() {
    let (root, mut engine, task) = fixture();
    let mut run = starting_run(&mut engine, &task);
    run.native_session = Some(NativeSession {
        source: "reveil:omp".into(),
        agent: "omp".into(),
        kind: "path".into(),
        value: engine
            .paths
            .run_dir(&run.id)
            .join("sessions/s.jsonl")
            .display()
            .to_string(),
    });
    run.target = Some(tern_tab(&engine, root.path(), &run, 0, &[]));
    run.prompt_submitted = true;
    run.started_at = Some(Utc::now() - TimeDelta::minutes(1));
    engine.persist(&mut run, "intent saved").unwrap();
    let mut restarted = engine_for(engine.paths.clone(), (*engine.config).clone());
    restarted.recover().await.unwrap();
    assert_eq!(
        restarted.record(&run.id).unwrap().status,
        RunStatus::Unknown
    );
    assert_eq!(
        restarted.store.history(Some(&task.id), 10).unwrap().len(),
        1
    );
}

#[tokio::test]
async fn idle_is_not_success_without_a_fresh_report() {
    let (_root, mut engine, task) = fixture();
    let run = active_run(&mut engine, &task);
    engine
        .apply_observation(&run.id, native("idle"))
        .await
        .unwrap();
    let outcome = engine.record(&run.id).unwrap();
    assert_eq!(outcome.status, RunStatus::Unknown);
    assert!(outcome.deadline.is_none());
    assert_eq!(
        engine.store.blocking(&task.id, None).unwrap().unwrap().id,
        run.id
    );
    assert!(!outcome.tab_closed);
}

#[tokio::test]
async fn only_advisor_followups_keep_a_committed_attention_report() {
    for (followup, expected) in [
        ("advisor", RunStatus::Attention),
        ("advisor-user", RunStatus::Unknown),
        ("user", RunStatus::Unknown),
        ("missing", RunStatus::Unknown),
        ("fresh", RunStatus::Failed),
    ] {
        let (_root, mut engine, task) = fixture();
        let run = active_run(&mut engine, &task);
        let transcript = &run.native_session.as_ref().unwrap().value;
        std::fs::write(
            &run.result_path,
            r#"{"outcome":"needs_attention","summary":"review","artifacts":["https://example.test/pull/1"]}"#,
        )
        .unwrap();
        engine
            .apply_observation(&run.id, native("idle"))
            .await
            .unwrap();
        let pending = engine.record(&run.id).unwrap();
        assert_eq!(pending.status, RunStatus::Attention);
        let at = pending.finished_at.unwrap() + TimeDelta::milliseconds(1);
        let advisor = json!({"type":"custom_message","customType":"advisor","timestamp":at});
        let user = json!({"type":"message","message":{"role":"user"},"timestamp":at});
        let assistant = json!({"type":"message","message":{"role":"assistant"},"timestamp":at});
        match followup {
            "missing" => {}
            "user" => std::fs::write(transcript, user.to_string()).unwrap(),
            "advisor-user" => std::fs::write(transcript, format!("{advisor}\n{user}")).unwrap(),
            _ => std::fs::write(transcript, format!("{advisor}\n{assistant}")).unwrap(),
        }
        engine
            .apply_observation(&run.id, native("working"))
            .await
            .unwrap();
        assert_eq!(engine.slots().unwrap(), 1);
        if followup == "fresh" {
            std::fs::write(
                &run.result_path,
                r#"{"outcome":"failed","summary":"updated","artifacts":[]}"#,
            )
            .unwrap();
        }
        engine
            .apply_observation(&run.id, native("idle"))
            .await
            .unwrap();
        let settled = engine.record(&run.id).unwrap();
        assert_eq!(settled.status, expected, "{followup}");
        assert_eq!(engine.slots().unwrap(), 0);
        if expected == RunStatus::Attention {
            assert_eq!(settled.summary.as_deref(), Some("review"));
            assert_eq!(settled.artifacts, pending.artifacts);
            assert!(!settled.released);
        }
    }
}

#[tokio::test]
async fn a_stale_success_report_cannot_complete_a_resumed_segment() {
    let (_root, mut engine, task) = fixture();
    let mut run = active_run(&mut engine, &task);
    std::fs::write(
        &run.result_path,
        r#"{"outcome":"success","summary":"old result","artifacts":[]}"#,
    )
    .unwrap();
    run.report_stamp = file_stamp(&run.result_path).unwrap();
    run.segment += 1;
    engine
        .persist(&mut run, "previous report fenced before native resume")
        .unwrap();
    engine
        .apply_observation(&run.id, native("idle"))
        .await
        .unwrap();
    assert_eq!(engine.record(&run.id).unwrap().status, RunStatus::Unknown);
}

#[tokio::test]
async fn business_report_releases_only_success_and_requires_native_identity() {
    let (_root, mut engine, task) = fixture();
    let run = active_run(&mut engine, &task);
    std::fs::write(
        &run.result_path,
        r#"{"outcome":"no_changes","summary":"nothing to change","artifacts":[]}"#,
    )
    .unwrap();
    engine
        .apply_observation(&run.id, native("idle"))
        .await
        .unwrap();
    assert_eq!(engine.record(&run.id).unwrap().status, RunStatus::NoChanges);
    assert!(engine.store.blocking(&task.id, None).unwrap().is_none());

    let mut next = active_run(&mut engine, &task);
    next.native_session = None;
    engine
        .persist(&mut next, "native identity not yet reported")
        .unwrap();
    std::fs::write(
        &next.result_path,
        r#"{"outcome":"success","summary":"not sufficient without a session","artifacts":[]}"#,
    )
    .unwrap();
    engine
        .apply_observation(&next.id, native("idle"))
        .await
        .unwrap();
    assert_eq!(engine.record(&next.id).unwrap().status, RunStatus::Unknown);
    assert_eq!(
        engine.store.blocking(&task.id, None).unwrap().unwrap().id,
        next.id
    );
}

#[tokio::test]
async fn a_run_that_starts_waiting_for_an_answer_is_announced_once() {
    let (root, mut engine, task) = fixture();
    let run = active_run(&mut engine, &task);

    for _ in 0..2 {
        engine
            .apply_observation(&run.id, native("blocked"))
            .await
            .unwrap();
    }

    assert_eq!(engine.record(&run.id).unwrap().status, RunStatus::Attention);
    engine.stop_notifications().await;
    assert_eq!(
        std::fs::read_to_string(tern_state(root.path()).join("notify.log")).unwrap(),
        "reveil review: Attention: human input required in the run's Tern tab\n"
    );
}

#[tokio::test]
async fn a_stalled_notifier_does_not_hold_up_status_or_the_next_occurrence() {
    let (root, mut engine, task) = fixture();
    // The stand-in osascript cannot open its output until we open the reader.
    let log = tern_state(root.path()).join("notify.log");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&log)
            .status()
            .unwrap()
            .success()
    );
    let run = active_run(&mut engine, &task);
    let mut other = task.clone();
    other.id = "next".into();
    Arc::make_mut(&mut engine.config)
        .tasks
        .insert(other.id.clone(), other.clone());
    engine
        .store
        .set_cursor(&other.id, fixed_time() - TimeDelta::seconds(1))
        .unwrap();
    engine.next_due.insert(other.id.clone(), Some(fixed_time()));

    let status = tokio::time::timeout(Duration::from_secs(2), async {
        engine
            .apply_observation(&run.id, native("blocked"))
            .await
            .unwrap();
        engine.dispatch_notification(Utc::now()).unwrap();
        engine.tick_at(fixed_time()).unwrap();
        engine.command(Command::Status).await.unwrap()
    })
    .await
    .expect("the scheduler waited for notification delivery");
    assert_eq!(status["occupied_slots"], 0);
    assert_eq!(queued(&engine)[0].task_id, other.id);
    let _reader = OpenOptions::new().read(true).write(true).open(log).unwrap();
    engine.stop_notifications().await;
}

#[tokio::test]
async fn human_attention_frees_capacity_but_manual_resume_is_counted() {
    let (_root, mut engine, task) = fixture();
    let run = active_run(&mut engine, &task);
    assert_eq!(engine.slots().unwrap(), 1);
    engine
        .apply_observation(&run.id, native("blocked"))
        .await
        .unwrap();
    assert_eq!(engine.slots().unwrap(), 0);
    assert!(engine.enqueue(&task, fixed_time(), false).is_err());
    let attention = engine.record(&run.id).unwrap();
    assert!(attention.deadline.is_none());
    let settings = Arc::make_mut(&mut engine.config)
        .tasks
        .get_mut(&task.id)
        .unwrap();
    settings.timeout_secs = 180;
    settings.max_start_delay_secs = Some(1);
    engine
        .apply_observation(&run.id, native("working"))
        .await
        .unwrap();
    let resumed = engine.record(&run.id).unwrap();
    assert_eq!(resumed.segment, run.segment + 1);
    assert!(engine.start_deadline(&resumed).is_none());
    assert_eq!(
        resumed.first_started_at, run.first_started_at,
        "a resume must not move the first start"
    );
    assert!(run.first_started_at.is_some());
    assert_eq!(
        resumed.deadline.unwrap() - resumed.started_at.unwrap(),
        TimeDelta::seconds(180)
    );
    assert_eq!(engine.slots().unwrap(), 1);
    assert_eq!(resumed.native_session, run.native_session);
}

#[tokio::test]
async fn timeout_holds_capacity_until_the_agent_really_stops() {
    let (_root, mut engine, task) = fixture();
    let mut run = active_run(&mut engine, &task);
    run.status = RunStatus::TimedOut;
    run.awaiting_stop = true;
    engine
        .persist(&mut run, "timeout interrupt pending")
        .unwrap();
    engine
        .apply_observation(&run.id, native("working"))
        .await
        .unwrap();
    assert_eq!(engine.slots().unwrap(), 1);
    assert_eq!(engine.record(&run.id).unwrap().status, RunStatus::TimedOut);
    engine
        .apply_observation(&run.id, native("idle"))
        .await
        .unwrap();
    assert_eq!(engine.slots().unwrap(), 0);
    assert_eq!(engine.record(&run.id).unwrap().status, RunStatus::TimedOut);
    assert!(engine.enqueue(&task, fixed_time(), false).is_err());
}

#[tokio::test]
async fn in_flight_submission_cannot_release_an_interruption_slot_early() {
    let (_root, mut engine, task) = fixture();
    let mut run = active_run(&mut engine, &task);
    run.status = RunStatus::Interrupted;
    run.awaiting_stop = true;
    engine
        .persist(&mut run, "interrupt racing prompt submission")
        .unwrap();
    let worker = tokio::spawn(std::future::pending());
    engine.workers.insert(run.id.clone(), worker);
    engine
        .apply_observation(&run.id, native("idle"))
        .await
        .unwrap();
    assert_eq!(engine.slots().unwrap(), 1);
    engine.workers.remove(&run.id).unwrap().abort();
    engine
        .apply_observation(&run.id, native("idle"))
        .await
        .unwrap();
    assert_eq!(engine.slots().unwrap(), 0);
}

#[tokio::test]
async fn expired_startup_fence_never_authorizes_prompt_submission() {
    let (_root, mut engine, task) = fixture();
    let mut run = engine.enqueue(&task, fixed_time(), true).unwrap();
    begin_segment(&mut run, fixed_time()).unwrap();
    run.deadline = Some(Utc::now() - TimeDelta::seconds(1));
    engine
        .persist(&mut run, "expired startup awaiting fence")
        .unwrap();
    let (ack, response) = oneshot::channel();
    engine
        .worker_event(WorkerEvent::Fence {
            run_id: run.id.clone(),
            ack,
        })
        .await
        .unwrap();
    assert!(response.await.unwrap().is_err());
    assert!(!engine.record(&run.id).unwrap().prompt_submitted);
}

#[tokio::test]
async fn losing_an_agent_during_a_live_approval_interrupts_the_turn() {
    for exit in [
        Observation::Exited,
        Observation::Gone,
        Observation::IdentityChanged,
    ] {
        let (_root, mut engine, task) = fixture();
        let run = active_run(&mut engine, &task);
        engine
            .apply_observation(&run.id, native("blocked"))
            .await
            .unwrap();
        assert_eq!(status(&engine, &run), RunStatus::Attention);
        engine.apply_observation(&run.id, exit).await.unwrap();
        let interrupted = engine.record(&run.id).unwrap();
        assert_eq!(interrupted.status, RunStatus::Interrupted);
        assert!(interrupted.finished_at.is_some());
    }
}

#[tokio::test]
async fn exited_process_retains_terminal_while_lost_target_is_not_reused() {
    let (root, mut engine, task) = fixture();
    let run = active_run(&mut engine, &task);
    engine
        .apply_observation(&run.id, Observation::Exited)
        .await
        .unwrap();
    let exited = engine.record(&run.id).unwrap();
    assert_eq!(exited.status, RunStatus::Interrupted);
    assert!(!exited.tab_closed);
    assert_eq!(exited.native_session, run.native_session);
    engine
        .apply_observation(&run.id, Observation::IdentityChanged)
        .await
        .unwrap();
    assert!(engine.record(&run.id).unwrap().tab_closed);
    assert!(engine.store.blocking(&task.id, None).unwrap().is_some());
    // A Tern tab says nothing itself: the exit is announced once, and the
    // later loss of the already interrupted run is not.
    engine.stop_notifications().await;
    assert_eq!(
        std::fs::read_to_string(tern_state(root.path()).join("notify.log")).unwrap(),
        "reveil review: Interrupted: omp exited; original terminal and conversation retained for manual resume\n"
    );
}

#[test]
fn result_boundary_rejects_partial_or_misleading_outcomes() {
    let root = tempfile::tempdir().unwrap();
    let result = root.path().join("result.json");
    std::fs::write(&result, r#"{"outcome":"success","summary":" "}"#).unwrap();
    assert!(read_result(&result).is_err());
    std::fs::write(
        &result,
        r#"{"outcome":"done","summary":"not a business outcome"}"#,
    )
    .unwrap();
    assert!(read_result(&result).is_err());
    std::fs::write(
        &result,
        r#"{"outcome":"failed","summary":"inspect logs","artifacts":["relative/log.txt"]}"#,
    )
    .unwrap();
    assert!(read_result(&result).is_err());
    std::fs::write(&result, r#"{"outcome":"needs_attention","summary":"PR requires review","artifacts":["https://example.test/pull/1"]}"#).unwrap();
    assert!(matches!(
        read_result(&result).unwrap().result.outcome,
        Outcome::NeedsAttention
    ));
}

#[tokio::test]
async fn queued_occurrence_is_skipped_if_an_older_run_resumes_natively() {
    let (_root, mut engine, task) = fixture();
    let mut older = active_run(&mut engine, &task);
    older.status = RunStatus::Failed;
    older.released = true;
    engine
        .persist(&mut older, "previous failure explicitly cleared")
        .unwrap();
    let queued = engine.enqueue(&task, fixed_time(), false).unwrap();
    engine
        .apply_observation(&older.id, native("working"))
        .await
        .unwrap();
    engine.dispatch().await.unwrap();
    assert_eq!(
        engine.record(&queued.id).unwrap().status,
        RunStatus::Skipped
    );
    assert_eq!(engine.record(&older.id).unwrap().status, RunStatus::Working);
    assert_eq!(engine.slots().unwrap(), 1);
    assert!(engine.workers.is_empty());
}

#[tokio::test]
async fn native_work_above_the_cap_prevents_another_automatic_start() {
    let (_root, mut engine, task) = fixture();
    Arc::get_mut(&mut engine.config)
        .unwrap()
        .settings
        .max_concurrent = 1;
    let first = active_run(&mut engine, &task);
    engine
        .apply_observation(&first.id, native("blocked"))
        .await
        .unwrap();
    let mut other = task.clone();
    other.id = "second".into();
    active_run(&mut engine, &other);
    engine
        .apply_observation(&first.id, native("working"))
        .await
        .unwrap();
    let mut waiting = task.clone();
    waiting.id = "third".into();
    Arc::get_mut(&mut engine.config)
        .unwrap()
        .tasks
        .insert(waiting.id.clone(), waiting.clone());
    let queued = engine.enqueue(&waiting, fixed_time(), false).unwrap();
    engine.dispatch().await.unwrap();
    assert_eq!(engine.slots().unwrap(), 2);
    assert_eq!(engine.record(&queued.id).unwrap().status, RunStatus::Queued);
    assert!(engine.workers.is_empty());
}

fn starting_run(engine: &mut Engine, task: &Task) -> RunRecord {
    let mut run = engine.enqueue(task, fixed_time(), true).unwrap();
    begin_segment(&mut run, Utc::now()).unwrap();
    engine.persist(&mut run, "test setup started").unwrap();
    run
}

#[tokio::test]
async fn failed_preflight_skips_without_holding_the_slot_or_the_task() {
    let (_root, mut engine, task) = fixture();
    let run = starting_run(&mut engine, &task);
    assert_eq!(engine.slots().unwrap(), 1);
    engine
        .worker_event(WorkerEvent::Preflight {
            run_id: run.id.clone(),
            stop: crate::preflight::Stop::Failed(
                "preflight `false` exited with exit status: 1".into(),
            ),
        })
        .await
        .unwrap();
    let skipped = engine.record(&run.id).unwrap();
    assert_eq!(skipped.status, RunStatus::Skipped);
    assert!(skipped.deadline.is_none());
    assert!(skipped.worktree.is_none());
    assert!(
        skipped
            .summary
            .unwrap()
            .contains(&format!("reveil run {}", task.id))
    );
    assert_eq!(engine.slots().unwrap(), 0);
    assert!(
        engine.enqueue(&task, fixed_time(), true).is_ok(),
        "a skipped occurrence must not lock the task"
    );
}

#[tokio::test]
async fn nothing_to_do_preflight_records_no_changes_without_holding_anything() {
    let (_root, mut engine, task) = fixture();
    let run = starting_run(&mut engine, &task);
    engine
        .worker_event(WorkerEvent::Preflight {
            run_id: run.id.clone(),
            stop: crate::preflight::Stop::NothingToDo("pino 10.4.0 is already the latest".into()),
        })
        .await
        .unwrap();
    let done = engine.record(&run.id).unwrap();
    assert_eq!(done.status, RunStatus::NoChanges);
    assert_eq!(
        done.summary.as_deref(),
        Some("pino 10.4.0 is already the latest")
    );
    assert!(done.deadline.is_none());
    assert!(done.worktree.is_none());
    assert_eq!(engine.slots().unwrap(), 0);
    assert!(
        engine.enqueue(&task, fixed_time(), true).is_ok(),
        "nothing to do must not lock the task"
    );
}

/// A scheduled (not manual) run that reserved its slot.
fn scheduled_start(engine: &mut Engine, task: &Task) -> RunRecord {
    let mut run = engine.enqueue(task, fixed_time(), false).unwrap();
    begin_segment(&mut run, Utc::now()).unwrap();
    engine.persist(&mut run, "test setup started").unwrap();
    run
}

/// The daemon's reply to a run reporting `key`.
async fn report_key(engine: &mut Engine, run: &RunRecord, key: &str) -> Option<String> {
    let (ack, response) = oneshot::channel();
    engine
        .worker_event(WorkerEvent::Inputs {
            run_id: run.id.clone(),
            key: Some(key.into()),
            fingerprint: engine.config.tasks[&run.task_id].execution_fingerprint(),
            base_sha: None,
            ack,
        })
        .await
        .unwrap();
    response.await.unwrap().unwrap().map(unchanged_summary)
}

fn finish(engine: &mut Engine, run: &RunRecord, status: RunStatus, summary: &str) {
    let mut run = engine.record(&run.id).unwrap();
    run.status = status;
    run.released = true;
    run.summary = Some(summary.into());
    engine.persist(&mut run, "test run finished").unwrap();
}

#[tokio::test]
async fn an_unchanged_key_after_no_changes_skips_omp_until_something_else_ran() {
    let (_root, mut engine, task) = fixture();
    let first = scheduled_start(&mut engine, &task);
    assert_eq!(
        report_key(&mut engine, &first, "pino 10.4.0>10.4.1~").await,
        None
    );
    assert_eq!(
        engine.record(&first.id).unwrap().preflight_key.as_deref(),
        Some("pino 10.4.0>10.4.1~")
    );
    finish(
        &mut engine,
        &first,
        RunStatus::NoChanges,
        "待機: 10.4.1 は 10-18 に条件を満たす",
    );

    let second = scheduled_start(&mut engine, &task);
    let Some(summary) = report_key(&mut engine, &second, "pino 10.4.0>10.4.1~").await else {
        panic!("an unchanged key after no_changes must skip omp");
    };
    assert!(summary.contains(&first.id), "{summary}");
    assert!(
        summary.ends_with("待機: 10.4.1 は 10-18 に条件を満たす"),
        "{summary}"
    );
    engine
        .worker_event(WorkerEvent::Preflight {
            run_id: second.id.clone(),
            stop: crate::preflight::Stop::Unchanged(summary.clone()),
        })
        .await
        .unwrap();
    let skipped = engine.record(&second.id).unwrap();
    assert_eq!(skipped.status, RunStatus::NoChanges);
    assert_eq!(engine.slots().unwrap(), 0);
    assert!(engine.store.blocking(&task.id, None).unwrap().is_none());

    let third = scheduled_start(&mut engine, &task);
    assert_eq!(
        report_key(&mut engine, &third, "pino 10.4.0>10.4.1~").await,
        Some(summary),
        "a chain of skips keeps naming the run that concluded"
    );
    finish(&mut engine, &third, RunStatus::NoChanges, "unused");

    let changed = scheduled_start(&mut engine, &task);
    assert_eq!(
        report_key(&mut engine, &changed, "pino 10.4.0>10.4.2~").await,
        None,
        "a changed key starts omp"
    );
    finish(&mut engine, &changed, RunStatus::NoChanges, "待機: 10.4.2");
    let manual = starting_run(&mut engine, &task);
    assert_eq!(
        report_key(&mut engine, &manual, "pino 10.4.0>10.4.2~").await,
        None,
        "a manual run always starts omp"
    );
    finish(&mut engine, &manual, RunStatus::Success, "merged");
    let after = scheduled_start(&mut engine, &task);
    assert_eq!(
        report_key(&mut engine, &after, "pino 10.4.0>10.4.2~").await,
        None,
        "only a previous no_changes run can be repeated"
    );
}

#[tokio::test]
async fn a_key_cannot_reuse_legacy_or_different_task_inputs() {
    let (_root, mut engine, task) = fixture();
    let mut legacy = scheduled_start(&mut engine, &task);
    legacy.preflight_key = Some("same".into());
    legacy.status = RunStatus::NoChanges;
    engine.persist(&mut legacy, "older daemon").unwrap();
    let first = scheduled_start(&mut engine, &task);
    assert_eq!(report_key(&mut engine, &first, "same").await, None);
    finish(
        &mut engine,
        &first,
        RunStatus::NoChanges,
        "preflight state unchanged since run x: user text",
    );

    let mut changed = task.clone();
    changed.description = "New description".into();
    changed.rrule = "FREQ=WEEKLY".into();
    changed.timezone = "UTC".into();
    Arc::make_mut(&mut engine.config)
        .tasks
        .insert(task.id.clone(), changed.clone());
    let second = scheduled_start(&mut engine, &task);
    let summary = report_key(&mut engine, &second, "same").await.unwrap();
    assert!(
        summary.contains(&first.id),
        "agent text is not a machine marker: {summary}"
    );
    finish(&mut engine, &second, RunStatus::NoChanges, "reviewed");

    let changes: &[fn(&mut Task)] = &[
        |t| t.prompt.push_str("\nUpdated instructions"),
        |t| t.repo.push("other"),
        |t| t.base_remote = "upstream".into(),
        |t| t.base_branch = "trunk".into(),
        |t| t.model = Some("provider/model".into()),
        |t| t.thinking = Some("high".into()),
        |t| t.advisor_model = Some("provider/advisor".into()),
        |t| t.advisor_enabled = Some(true),
        |t| t.advisor_review_mode = Some(AdvisorReviewMode::AgentEnd),
        |t| t.advisor_review_interval = Some(3),
        |t| t.advisor_sync_backlog = Some(AdvisorSyncBacklog::Strict),
        |t| t.fallback_chains = Some(BTreeMap::from([("default".into(), vec!["p/m".into()])])),
        |t| t.probe.push("check".into()),
        |t| t.preflight.push("refresh".into()),
        |t| t.worktree_preflight.push("validate".into()),
        |t| t.timeout_secs += 60,
        |t| {
            t.reschedule = Some(Reschedule {
                min_secs: 60,
                max_secs: 180,
            })
        },
    ];
    for change in changes {
        change(&mut changed);
        Arc::make_mut(&mut engine.config)
            .tasks
            .insert(task.id.clone(), changed.clone());
        let run = scheduled_start(&mut engine, &changed);
        assert_eq!(
            report_key(&mut engine, &run, "same").await,
            None,
            "{changed:?}"
        );
        finish(&mut engine, &run, RunStatus::NoChanges, "reviewed");
    }
}

#[tokio::test]
async fn unchanged_sources_stop_before_a_worktree_but_an_edited_snippet_requires_another_run() {
    let (root, mut engine, _) = fixture();
    let repo = worktree::tests::repo_with_origin(root.path());
    engine.tools = Tools {
        wt: "/usr/bin/false".into(),
        ..Tools::default()
    };
    let snippets = root.path().join("snippets");
    std::fs::create_dir(&snippets).unwrap();
    let snippet = snippets.join("rules.md");
    std::fs::write(&snippet, "Check for errors").unwrap();
    std::fs::write(
        &engine.paths.config,
        format!(
            r#"
        [tasks.review]
        enabled = true
        repo = '{}'
        base_branch = "main"
        sources = ["file"]
         prompt = "{{{{include rules}}}}"
         rrule = "FREQ=DAILY"
         dtstart = "2026-10-01T08:00:04"
    "#,
            repo.display()
        ),
    )
    .unwrap();
    engine.config = Arc::new(config::load(&engine.paths.config).unwrap());
    let task = engine.config.tasks["review"].clone();
    let base = worktree::Base {
        repo: &task.repo,
        remote: &task.base_remote,
        branch: &task.base_branch,
    };
    let sha = worktree::fetch_revision(&engine.tools, &base, &root.path().join("setup.log"))
        .await
        .unwrap();
    let mut first = scheduled_start(&mut engine, &task);
    engine
        .persist_event(
            &mut first,
            "first attempt",
            RunEvent::Inputs {
                fingerprint: &task.execution_fingerprint(),
                base_sha: Some(&sha),
            },
        )
        .unwrap();
    finish(&mut engine, &first, RunStatus::Success, "reviewed");

    let next = scheduled_start(&mut engine, &task);
    let (tx, mut rx) = mpsc::channel(8);
    engine.worker_tx = tx;
    engine
        .launch(next.clone(), engine.config.clone(), None, None)
        .await
        .unwrap();
    // Reload between dispatch and the comparison. The in-flight run still
    // uses the initial prompt; the following occurrence sees the new one.
    std::fs::write(&snippet, "Check for warnings too").unwrap();
    engine.config = Arc::new(config::load(&engine.paths.config).unwrap());
    tokio::time::timeout(Duration::from_secs(5), async {
        while engine.workers.contains_key(&next.id) {
            engine.worker_event(rx.recv().await.unwrap()).await.unwrap();
        }
    })
    .await
    .unwrap();
    let skipped = engine.record(&next.id).unwrap();
    assert_eq!(
        skipped.status,
        RunStatus::NoChanges,
        "{:?}",
        skipped.summary
    );
    assert!(skipped.branch.is_empty() && skipped.worktree.is_none() && skipped.target.is_none());
    let events = engine.store.events(&next.id).unwrap();
    assert_eq!(events.last().unwrap()["kind"], "sources_unchanged");
    let new_task = engine.config.tasks["review"].clone();
    let following = scheduled_start(&mut engine, &new_task);
    assert!(
        engine
            .store
            .baseline(&following, &task.execution_fingerprint(), true)
            .unwrap()
            .is_some()
    );
    assert!(
        engine
            .store
            .baseline(&following, &new_task.execution_fingerprint(), true)
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn a_worktree_preflight_stop_removes_the_unused_worktree() {
    let (_root, mut engine, task) = fixture();
    let mut run = scheduled_start(&mut engine, &task);
    run.branch = "omp/1791000000-review".into();
    run.worktree = Some(engine.paths.state_dir.join("worktree"));
    engine.persist(&mut run, "test worktree created").unwrap();
    engine
        .worker_event(WorkerEvent::Preflight {
            run_id: run.id.clone(),
            stop: crate::preflight::Stop::NothingToDo("pnpm dedupe --check passed".into()),
        })
        .await
        .unwrap();
    let done = engine.record(&run.id).unwrap();
    assert_eq!(done.status, RunStatus::NoChanges);
    assert_eq!(done.cleanup.as_deref(), Some("pending"));
    assert!(engine.store.blocking(&task.id, None).unwrap().is_none());
}

#[tokio::test]
async fn locks_belong_to_one_active_run_and_end_with_its_slot() {
    let (_root, mut engine, task) = fixture();
    let holder = active_run(&mut engine, &task);
    let mut other_task = task.clone();
    other_task.id = "second".into();
    let mut other = active_run(&mut engine, &other_task);
    let acquire = |run_id: &str| Command::LockAcquire {
        name: "ui-verify".into(),
        run_id: run_id.into(),
    };

    let first = engine.command(acquire(&holder.id)).await.unwrap();
    assert_eq!(first["acquired"], true);
    let busy = engine.command(acquire(&other.id)).await.unwrap();
    assert_eq!(busy["acquired"], false);
    assert_eq!(busy["lock"]["run_id"], holder.id.as_str());
    let again = engine.command(acquire(&holder.id)).await.unwrap();
    assert_eq!(again["acquired"], true, "re-acquiring is idempotent");
    assert!(
        engine
            .command(Command::LockRelease {
                name: "ui-verify".into(),
                run_id: Some(other.id.clone()),
                force: false,
            })
            .await
            .is_err(),
        "only the holder releases without --force"
    );

    // The holder waits for a human: its slot and its lock are gone.
    engine
        .apply_observation(&holder.id, native("blocked"))
        .await
        .unwrap();
    let next = engine.command(acquire(&other.id)).await.unwrap();
    assert_eq!(next["acquired"], true);

    other.status = RunStatus::Success;
    engine.persist(&mut other, "finished").unwrap();
    let listed = engine.command(Command::LockList).await.unwrap();
    assert_eq!(listed["locks"].as_array().unwrap().len(), 0);
    assert!(
        engine.command(acquire(&other.id)).await.is_err(),
        "a finished run cannot take a lock"
    );
}

#[tokio::test]
async fn a_claim_outlives_its_run_until_the_item_is_settled() {
    let (_root, mut engine, task) = fixture();
    let mut first = active_run(&mut engine, &task);
    let mut second_task = task.clone();
    second_task.id = "second".into();
    let mut second = active_run(&mut engine, &second_task);
    let mut third_task = task.clone();
    let acquire =
        |run: &RunRecord, note: Option<&str>, from: Option<&RunRecord>| Command::ClaimAcquire {
            key: "issue:PRC-12".into(),
            run_id: run.id.clone(),
            note: note.map(str::to_owned),
            take_over: from.map(|run| run.id.clone()),
        };

    let got = engine
        .command(acquire(&first, Some("was Todo"), None))
        .await
        .unwrap();
    assert_eq!(got["acquired"], true);
    // A resumed agent asks again. By now the item has changed.
    let again = engine
        .command(acquire(&first, Some("was In Progress"), None))
        .await
        .unwrap();
    assert_eq!(again["acquired"], true);
    assert_eq!(again["claim"]["note"], "was Todo");

    // The run stops for a person, then fails: nobody else may touch the item.
    for status in [RunStatus::Attention, RunStatus::Failed] {
        first.status = status;
        engine.persist(&mut first, "stopped").unwrap();
        let busy = engine
            .command(acquire(&second, None, Some(&first)))
            .await
            .unwrap();
        assert_eq!(busy["acquired"], false, "{status:?}");
        assert_eq!(busy["claim"]["abandoned"], false);
    }

    // Once the run is cleared, taking over is a decision of its own.
    first.released = true;
    engine.persist(&mut first, "cleared").unwrap();
    let left = engine.command(acquire(&second, None, None)).await.unwrap();
    assert_eq!(left["acquired"], false);
    assert_eq!(left["claim"]["abandoned"], true);
    let taken = engine
        .command(acquire(&second, None, Some(&first)))
        .await
        .unwrap();
    assert_eq!(taken["acquired"], true);
    assert_eq!(taken["taken_from"], first.id.as_str());
    assert_eq!(taken["claim"]["note"], "was Todo");
    let release = |run: &RunRecord| Command::ClaimRelease {
        key: "issue:PRC-12".into(),
        run_id: Some(run.id.clone()),
        force: false,
    };
    assert!(engine.command(release(&first)).await.is_err());

    // The claim that a third run saw earlier is gone, or belongs to another run.
    third_task.id = "third".into();
    let third = active_run(&mut engine, &third_task);
    let late = |from| acquire(&third, Some("stale"), Some(from));
    let moved = engine.command(late(&first)).await.unwrap();
    assert_eq!(moved["acquired"], false);
    assert_eq!(moved["claim"]["run_id"], second.id.as_str());

    second.status = RunStatus::Success;
    engine.persist(&mut second, "finished").unwrap();
    let listed = engine.command(Command::ClaimList).await.unwrap();
    assert_eq!(listed["claims"], json!([]));
    let gone = engine.command(late(&second)).await.unwrap();
    assert_eq!(gone["acquired"], false);
    assert_eq!(gone["claim"], Value::Null);
    assert!(
        engine.command(acquire(&second, None, None)).await.is_err(),
        "a finished run cannot claim work"
    );
}

#[tokio::test]
async fn a_run_without_changes_does_not_settle_its_claim() {
    let (_root, mut engine, task) = fixture();
    let mut run = active_run(&mut engine, &task);
    for key in ["", "issue 12", "課題"] {
        let bad = Command::ClaimAcquire {
            key: key.into(),
            run_id: run.id.clone(),
            note: None,
            take_over: None,
        };
        assert!(engine.command(bad).await.is_err(), "{key:?}");
    }
    let acquire = Command::ClaimAcquire {
        key: "issue:PRC-12".into(),
        run_id: run.id.clone(),
        note: None,
        take_over: None,
    };
    engine.command(acquire).await.unwrap();
    run.status = RunStatus::NoChanges;
    engine.persist(&mut run, "finished").unwrap();
    let listed = engine.command(Command::ClaimList).await.unwrap();
    assert_eq!(listed["claims"][0]["abandoned"], true);
    let release = Command::ClaimRelease {
        key: "issue:PRC-12".into(),
        run_id: Some(run.id.clone()),
        force: false,
    };
    assert_eq!(engine.command(release).await.unwrap()["released"], true);
}

async fn reserve(engine: &mut Engine, run: &RunRecord, branch: &str) -> Result<bool, String> {
    let (ack, response) = oneshot::channel();
    engine
        .worker_event(WorkerEvent::Branch {
            run_id: run.id.clone(),
            branch: branch.into(),
            ack,
        })
        .await
        .unwrap();
    response.await.unwrap()
}

#[tokio::test]
async fn colliding_task_slugs_get_distinct_durable_branches_in_the_same_second() {
    let (_root, mut engine, task) = fixture();
    let long = "x".repeat(40);
    for (first, second) in [
        ("a.b".to_string(), "a-b".to_string()),
        (format!("{long}-first"), format!("{long}-second")),
    ] {
        let mut runs = Vec::new();
        for id in [&first, &second] {
            let mut keyed = task.clone();
            keyed.id = id.clone();
            runs.push(starting_run(&mut engine, &keyed));
        }
        let mut branches = Vec::new();
        for run in &runs {
            let mut candidates = worktree::branch_candidates(1_791_000_000, &run.task_id);
            let branch = loop {
                let candidate = candidates.next().unwrap();
                if reserve(&mut engine, run, &candidate).await.unwrap() {
                    break candidate;
                }
            };
            assert_eq!(engine.record(&run.id).unwrap().branch, branch);
            branches.push(branch);
        }
        let slug = worktree::branch_slug(&first);
        assert_eq!(
            branches,
            [
                format!("omp/1791000000-{slug}"),
                format!("omp/1791000000-{slug}-2")
            ]
        );
    }
}

#[tokio::test]
async fn setup_failure_before_any_tab_or_worktree_does_not_lock_the_task() {
    let (_root, mut engine, task) = fixture();
    let run = starting_run(&mut engine, &task);
    engine
        .worker_event(WorkerEvent::Failed {
            run_id: run.id.clone(),
            scope: Scope::Repo,
            error: "worktree setup failed: git fetch of origin/main failed".into(),
        })
        .await
        .unwrap();
    let failed = engine.record(&run.id).unwrap();
    assert_eq!(failed.status, RunStatus::Failed);
    assert!(failed.summary.unwrap().contains("worktree setup failed"));
    assert!(failed.finished_at.is_some());
    assert_eq!(engine.slots().unwrap(), 0);
    assert!(engine.store.blocking(&task.id, None).unwrap().is_none());
}

#[tokio::test]
async fn setup_failure_after_the_worktree_exists_keeps_the_task_locked() {
    let (_root, mut engine, task) = fixture();
    let mut run = starting_run(&mut engine, &task);
    run.branch = "omp/1791000000-review".into();
    run.worktree = Some(engine.paths.state_dir.join("worktree"));
    engine.persist(&mut run, "test worktree created").unwrap();
    engine
        .worker_event(WorkerEvent::Failed {
            run_id: run.id.clone(),
            scope: Scope::Global,
            error: "tab creation failed".into(),
        })
        .await
        .unwrap();
    assert_eq!(engine.record(&run.id).unwrap().status, RunStatus::Failed);
    assert_eq!(
        engine.store.blocking(&task.id, None).unwrap().unwrap().id,
        run.id
    );
}

/// A starting run in `segment` whose prompt submission failed against an
/// idle agent with the given omp transcript, `None` when there is no file.
/// Returns the run and the commands `tern` received.
async fn stalled_submission(
    root: &Path,
    engine: &mut Engine,
    task: &Task,
    segment: u32,
    transcript: Option<&str>,
) -> (RunRecord, String) {
    let path = root.join("native.jsonl");
    if let Some(transcript) = transcript {
        std::fs::write(&path, transcript).unwrap();
    }
    let mut run = starting_run(engine, task);
    run.segment = segment;
    run.native_session = Some(NativeSession {
        source: "reveil:omp".into(),
        agent: "omp".into(),
        kind: "path".into(),
        value: path.display().to_string(),
    });
    run.target = Some(tern_tab(engine, root, &run, 0, &[]));
    run.prompt_submitted = true;
    engine
        .persist(&mut run, "test prompt submission intent")
        .unwrap();
    engine
        .worker_event(WorkerEvent::Failed {
            run_id: run.id.clone(),
            scope: Scope::Global,
            error: "omp did not take the prompt within 30s".into(),
        })
        .await
        .unwrap();
    let calls = std::fs::read_to_string(tern_state(root).join("calls.log")).unwrap();
    (engine.record(&run.id).unwrap(), calls)
}

const HEADER_ONLY: &str = "{\"type\":\"session\",\"version\":3}\n{\"type\":\"model_change\"}\n";

#[tokio::test]
async fn a_prompt_that_never_reached_omp_closes_the_run_without_locking_the_task() {
    // omp writes no transcript before the first message, or only its header.
    for transcript in [None, Some(HEADER_ONLY)] {
        let (root, mut engine, task) = fixture();
        let (run, calls) = stalled_submission(root.path(), &mut engine, &task, 0, transcript).await;
        assert_eq!(run.status, RunStatus::Failed, "{transcript:?}");
        assert!(run.tab_closed);
        assert!(run.summary.unwrap().contains("prompt never reached omp"));
        assert!(calls.contains("close --window  101"), "{calls}");
        assert_eq!(engine.slots().unwrap(), 0);
        assert!(engine.store.blocking(&task.id, None).unwrap().is_none());
    }
}

#[tokio::test]
async fn a_stalled_submission_with_a_recorded_prompt_is_kept_for_recovery() {
    let (root, mut engine, task) = fixture();
    let transcript = format!(
        "{HEADER_ONLY}{{\"type\":\"message\",\"message\":{{\"role\":\"user\",\"content\":\"run\"}}}}\n"
    );
    let (run, calls) =
        stalled_submission(root.path(), &mut engine, &task, 0, Some(&transcript)).await;
    assert_eq!(run.status, RunStatus::Unknown);
    assert!(!run.tab_closed);
    assert!(!calls.contains("close"), "{calls}");
    assert_eq!(
        engine.store.blocking(&task.id, None).unwrap().unwrap().id,
        run.id
    );
}

#[tokio::test]
async fn a_failed_resume_whose_transcript_vanished_is_kept_for_recovery() {
    let (root, mut engine, task) = fixture();
    let (run, calls) = stalled_submission(root.path(), &mut engine, &task, 1, None).await;
    assert_eq!(run.status, RunStatus::Unknown);
    assert!(!run.tab_closed);
    assert!(!calls.contains("close"), "{calls}");
    assert_eq!(
        engine.store.blocking(&task.id, None).unwrap().unwrap().id,
        run.id
    );
}

async fn fail_startup(engine: &mut Engine, task: &Task) {
    let run = starting_run(engine, task);
    engine
        .worker_event(WorkerEvent::Failed {
            run_id: run.id,
            scope: Scope::Global,
            error: "cannot start omp".into(),
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn consecutive_startup_failures_suspend_dispatch_until_resumed() {
    let (_root, mut engine, task) = fixture();
    fail_startup(&mut engine, &task).await;
    fail_startup(&mut engine, &task).await;
    // An acknowledged prompt proves startup works again.
    let started = starting_run(&mut engine, &task);
    engine
        .worker_event(WorkerEvent::Finished {
            run_id: started.id.clone(),
        })
        .await
        .unwrap();
    let mut started = engine.record(&started.id).unwrap();
    started.status = RunStatus::NoChanges;
    engine.persist(&mut started, "test run finished").unwrap();
    fail_startup(&mut engine, &task).await;
    fail_startup(&mut engine, &task).await;
    assert!(engine.global_stop().is_none());

    let mut other = task.clone();
    other.id = "other".into();
    let queued = engine.enqueue(&other, fixed_time(), false).unwrap();
    fail_startup(&mut engine, &task).await;
    assert!(engine.global_stop().is_some());
    assert_eq!(
        engine.record(&queued.id).unwrap().status,
        RunStatus::Cancelled
    );

    engine
        .store
        .set_cursor(&task.id, fixed_time() - TimeDelta::seconds(1))
        .unwrap();
    engine.next_due.insert(task.id.clone(), Some(fixed_time()));
    engine.tick_at(fixed_time()).unwrap();
    let skipped = engine.store.history(Some(&task.id), 1).unwrap().remove(0);
    assert_eq!(skipped.status, RunStatus::Skipped);
    assert!(skipped.summary.unwrap().contains("reveil daemon resume"));
    assert!(
        engine
            .store
            .tracked()
            .unwrap()
            .iter()
            .all(|run| run.status != RunStatus::Queued)
    );

    let resumed = engine.command(Command::ResumeDispatch).await.unwrap();
    assert_eq!(resumed["resumed"], json!(true));
    assert!(engine.global_stop().is_none());
    fail_startup(&mut engine, &task).await;
    assert!(
        engine.global_stop().is_none(),
        "resume restarts the failure count"
    );
}

#[tokio::test]
async fn failed_cleanup_is_recorded_without_blocking_the_task() {
    let (_root, mut engine, task) = fixture();
    let mut run = active_run(&mut engine, &task);
    run.status = RunStatus::Success;
    run.tab_closed = true;
    run.branch = "omp/1791000000-review".into();
    run.worktree = Some(engine.paths.state_dir.join("worktree"));
    run.cleanup = Some("pending".into());
    engine.persist(&mut run, "test success").unwrap();
    engine
        .worker_event(WorkerEvent::Cleaned {
            run_id: run.id.clone(),
            result: Err("wt remove failed (exit status: 1); worktree retained".into()),
        })
        .await
        .unwrap();
    let cleaned = engine.record(&run.id).unwrap();
    assert_eq!(cleaned.status, RunStatus::Success);
    assert!(
        cleaned
            .cleanup
            .unwrap()
            .starts_with("failed: wt remove failed")
    );
    assert!(engine.store.blocking(&task.id, None).unwrap().is_none());
}

#[tokio::test]
async fn resume_of_an_unowned_tern_writer_does_not_reserve_a_segment() {
    let (root, mut engine, task) = fixture();
    let mut run = active_run(&mut engine, &task);
    run.target = Some(tern_tab(&engine, root.path(), &run, 1, &[]));
    run.worktree = Some(task.repo.clone());
    let pane = tern_state(root.path()).join("panes/101");
    std::fs::write(pane.join("argv"), "omp\n").unwrap();
    std::fs::write(
        pane.join("session-file"),
        &run.native_session.as_ref().unwrap().value,
    )
    .unwrap();
    engine.persist(&mut run, "old run before restore").unwrap();
    engine.observe_all().await.unwrap();
    let stopped = engine.record(&run.id).unwrap();
    assert_eq!(stopped.status, RunStatus::Interrupted);

    let error = engine.launch_resume(stopped, None).await.unwrap_err();
    assert!(error.to_string().contains("open in Tern pane 101"));
    let saved = engine.record(&run.id).unwrap();
    assert_eq!(saved.status, RunStatus::Interrupted);
    assert_eq!(saved.segment, run.segment);
    assert!(engine.workers.is_empty());
}

#[tokio::test]
async fn a_resume_message_reaches_the_saved_conversation() {
    let (root, mut engine, task) = fixture();
    let mut run = active_run(&mut engine, &task);
    let target = tern_tab(&engine, root.path(), &run, 1, &[]);
    let dir = target.launch_dir.clone();
    let mut state: Value =
        serde_json::from_slice(&std::fs::read(dir.join("state.json")).unwrap()).unwrap();
    state["resume_key"] = json!("k1");
    std::fs::write(dir.join("state.json"), state.to_string()).unwrap();
    run.target = Some(target);
    run.worktree = Some(task.repo.clone());
    run.status = RunStatus::Interrupted;
    run.deadline = None;
    engine.persist(&mut run, "test interrupted").unwrap();
    let (tx, mut rx) = mpsc::channel(8);
    engine.worker_tx = tx;

    engine
        .command(Command::ResumeWithMessage {
            run_id: run.id.clone(),
            expected: Some(RunGuard(Some(RunStatus::Interrupted), Some(run.segment))),
            message: "Use plan B.".into(),
        })
        .await
        .unwrap();
    // Take the request as the launch's extension would.
    let take = async {
        loop {
            let request = std::fs::read_dir(&dir).unwrap().flatten().find(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("resume-k1-")
            });
            if let Some(request) = request {
                let text = std::fs::read_to_string(request.path()).unwrap();
                state["resume_key"] = json!("k2");
                let partial = dir.join("state.tmp");
                std::fs::write(&partial, state.to_string()).unwrap();
                std::fs::rename(partial, dir.join("state.json")).unwrap();
                return text;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let finish = async {
        while !engine.workers.is_empty() {
            engine.worker_event(rx.recv().await.unwrap()).await.unwrap();
        }
    };
    let (text, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(take, finish)
    })
    .await
    .unwrap();
    assert!(text.contains("Continue the saved conversation"));
    assert!(text.ends_with("Use plan B."), "{text}");
}

#[tokio::test]
async fn resume_refuses_to_recreate_a_missing_worktree() {
    let (_root, mut engine, task) = fixture();
    let mut run = active_run(&mut engine, &task);
    run.status = RunStatus::Interrupted;
    run.deadline = None;
    run.branch = "omp/1791000000-review".into();
    run.worktree = Some(engine.paths.state_dir.join("removed-worktree"));
    engine.persist(&mut run, "test interrupted").unwrap();
    let error = engine.launch_resume(run.clone(), None).await.unwrap_err();
    assert!(format!("{error:#}").contains("is missing"), "{error:#}");
    let refused = engine.record(&run.id).unwrap();
    assert_eq!(refused.status, RunStatus::Failed);
    assert_eq!(refused.segment, run.segment, "no new segment was started");
    assert!(engine.workers.is_empty());
    assert!(!engine.paths.state_dir.join("removed-worktree").exists());
}

/// Let the agent reschedule `task` within 15 minutes to 7 days.
fn opt_in(engine: &mut Engine, task: &Task) -> Task {
    let config = Arc::make_mut(&mut engine.config);
    let task = config.tasks.get_mut(&task.id).unwrap();
    task.reschedule = Some(Reschedule {
        min_secs: 15 * 60,
        max_secs: 7 * 24 * 60 * 60,
    });
    task.clone()
}

/// Finish `run` with the report `body`.
async fn report(engine: &mut Engine, run: &RunRecord, body: &str) -> RunRecord {
    std::fs::write(&run.result_path, body).unwrap();
    engine
        .apply_observation(&run.id, native("idle"))
        .await
        .unwrap();
    engine.record(&run.id).unwrap()
}

fn event_reasons(engine: &Engine, run: &RunRecord) -> Vec<String> {
    engine
        .store
        .events(&run.id)
        .unwrap()
        .iter()
        .map(|event| event["reason"].as_str().unwrap_or_default().to_owned())
        .collect()
}

fn human_override(task: &Task, due_at: DateTime<Utc>) -> Override {
    Override {
        task_id: task.id.clone(),
        due_at,
        source_run: None,
        usage_deferred: false,
        reason: None,
        created_at: fixed_time(),
        schedule: task.schedule_fingerprint(),
    }
}

#[tokio::test]
async fn next_run_in_a_report_replaces_the_next_occurrence() {
    let (_root, mut engine, task) = fixture();
    let task = opt_in(&mut engine, &task);
    let run = active_run(&mut engine, &task);
    let done = report(
        &mut engine,
        &run,
        r#"{"outcome":"no_changes","summary":"CI pending","artifacts":[],"next_run":{"after":"3h","reason":"CI is still running"}}"#,
    )
    .await;
    assert_eq!(done.status, RunStatus::NoChanges);
    let saved = engine.store.overrides().unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(
        saved[0].due_at,
        done.finished_at.unwrap() + TimeDelta::hours(3)
    );
    assert_eq!(saved[0].source_run.as_deref(), Some(run.id.as_str()));
    assert_eq!(saved[0].reason.as_deref(), Some("CI is still running"));
    assert_eq!(engine.next_due[&task.id], Some(saved[0].due_at));
    assert!(event_reasons(&engine, &run).contains(&"next run rescheduled".to_owned()));
}

#[tokio::test]
async fn a_run_cannot_replace_a_manual_override_even_after_restart() {
    let (root, mut engine, task) = fixture();
    let task = opt_in(&mut engine, &task);
    let (run, _) = finished_tern_run(&mut engine, &task, root.path(), &[]);
    let mut manual = human_override(&task, Utc::now() + TimeDelta::days(1));
    manual.reason = Some("usage: a human typed this".into());
    engine.set_override(manual).unwrap();
    let saved = engine.store.overrides().unwrap();
    std::fs::write(
        &run.result_path,
        r#"{"outcome":"success","summary":"done","next_run":{"after":"30m"}}"#,
    )
    .unwrap();

    let mut restarted = engine_for(engine.paths.clone(), (*engine.config).clone());
    restarted.recover().await.unwrap();
    assert_eq!(
        restarted.record(&run.id).unwrap().status,
        RunStatus::Success
    );
    assert_eq!(restarted.store.overrides().unwrap(), saved);
    assert_eq!(restarted.next_due[&task.id], Some(saved[0].due_at));
    assert!(
        event_reasons(&restarted, &run)
            .iter()
            .any(|reason| reason.starts_with("next_run ignored: manual override"))
    );
}

#[test]
fn an_override_suppresses_regular_occurrences_and_fires_once() {
    let (_root, mut engine, task) = fixture();
    // Regular occurrences fall daily at fixed_time; the override skips two.
    let due = fixed_time() + TimeDelta::days(2) + TimeDelta::hours(1);
    engine.store.set_cursor(&task.id, fixed_time()).unwrap();
    engine.set_override(human_override(&task, due)).unwrap();
    for now in [
        fixed_time() + TimeDelta::days(1),
        fixed_time() + TimeDelta::days(2),
    ] {
        engine.last_tick = now - TimeDelta::seconds(1);
        engine.tick_at(now).unwrap();
    }
    assert!(engine.store.history(None, 10).unwrap().is_empty());

    engine.last_tick = due - TimeDelta::seconds(1);
    engine.tick_at(due).unwrap();
    let history = engine.store.history(None, 10).unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].status, RunStatus::Queued);
    assert_eq!(history[0].scheduled_at, due);
    assert!(history[0].rescheduled && !history[0].manual);
    assert!(engine.store.overrides().unwrap().is_empty());
    assert_eq!(
        engine.next_due[&task.id],
        Some(fixed_time() + TimeDelta::days(3)),
        "the regular schedule resumes after the override"
    );
}

#[tokio::test]
async fn next_run_is_kept_within_the_task_bounds() {
    let (_root, mut engine, task) = fixture();
    let task = opt_in(&mut engine, &task);
    let run = active_run(&mut engine, &task);
    let done = report(
        &mut engine,
        &run,
        r#"{"outcome":"success","summary":"merged","artifacts":[],"next_run":{"after":"1m"}}"#,
    )
    .await;
    let saved = &engine.store.overrides().unwrap()[0];
    assert_eq!(
        saved.due_at,
        done.finished_at.unwrap() + TimeDelta::minutes(15)
    );
    assert!(
        event_reasons(&engine, &run)
            .iter()
            .any(|reason| reason.contains("requested 1m, kept within bounds as 15m")),
        "{:?}",
        event_reasons(&engine, &run)
    );
}

#[tokio::test]
async fn a_bad_or_unallowed_next_run_never_costs_the_outcome() {
    let (_root, mut engine, task) = fixture();
    // Not opted in: the request is ignored.
    let run = active_run(&mut engine, &task);
    let done = report(
        &mut engine,
        &run,
        r#"{"outcome":"no_changes","summary":"nothing","artifacts":[],"next_run":{"after":"1h"}}"#,
    )
    .await;
    assert_eq!(done.status, RunStatus::NoChanges);
    assert!(engine.store.overrides().unwrap().is_empty());
    assert!(
        event_reasons(&engine, &run)
            .contains(&"next_run ignored: task does not set reschedule = true".to_owned())
    );

    let task = opt_in(&mut engine, &task);
    for body in [
        r#"{"outcome":"no_changes","summary":"nothing","artifacts":[],"next_run":{"after":"soon"}}"#,
        r#"{"outcome":"no_changes","summary":"nothing","artifacts":[],"next_run":{"after":"1h","when":"later"}}"#,
        r#"{"outcome":"needs_attention","summary":"review","artifacts":[],"next_run":{"after":"1h"}}"#,
    ] {
        let run = active_run(&mut engine, &task);
        let done = report(&mut engine, &run, body).await;
        assert_ne!(done.status, RunStatus::Unknown, "{body}");
        assert!(engine.store.overrides().unwrap().is_empty(), "{body}");
        assert!(
            event_reasons(&engine, &run)
                .iter()
                .any(|reason| reason.starts_with("next_run ignored")),
            "{body}"
        );
        if done.status == RunStatus::Attention {
            finish(&mut engine, &done, RunStatus::Attention, "cleared");
        }
    }
}

#[tokio::test]
async fn a_requesting_run_that_later_needs_a_human_discards_its_next_run() {
    let (_root, mut engine, task) = fixture();
    let task = opt_in(&mut engine, &task);
    let run = active_run(&mut engine, &task);
    report(
        &mut engine,
        &run,
        r#"{"outcome":"success","summary":"done","artifacts":[],"next_run":{"after":"2h"}}"#,
    )
    .await;
    assert_eq!(engine.store.overrides().unwrap().len(), 1);
    // A human continues the conversation and the agent then asks for help.
    for status in ["working", "blocked"] {
        engine
            .apply_observation(&run.id, native(status))
            .await
            .unwrap();
    }
    assert_eq!(engine.record(&run.id).unwrap().status, RunStatus::Attention);
    assert!(engine.store.overrides().unwrap().is_empty());
    assert!(engine.overrides.is_empty());
    assert_eq!(
        engine.next_due[&task.id],
        schedule::next_after(&task, Utc::now()).unwrap()
    );
}

#[tokio::test]
async fn a_schedule_changed_while_stopped_discards_the_override_on_restart() {
    let (_root, mut engine, task) = fixture();
    let due = Utc::now() + TimeDelta::hours(5);
    engine.store.set_cursor(&task.id, Utc::now()).unwrap();
    engine.set_override(human_override(&task, due)).unwrap();

    // Unchanged schedule: the restarted daemon keeps the override.
    let config = (*engine.config).clone();
    let mut restarted = engine_for(engine.paths.clone(), config.clone());
    restarted.recover().await.unwrap();
    assert_eq!(restarted.next_due[&task.id], Some(due));
    assert_eq!(restarted.store.overrides().unwrap().len(), 1);

    // The RRULE changed while the daemon was stopped.
    let mut changed = config;
    let edited = changed.tasks.get_mut(&task.id).unwrap();
    edited.rrule = "FREQ=WEEKLY".into();
    let edited = edited.clone();
    let mut restarted = engine_for(engine.paths.clone(), changed);
    restarted.recover().await.unwrap();
    assert!(restarted.store.overrides().unwrap().is_empty());
    assert_ne!(restarted.next_due[&edited.id], Some(due));
    assert_eq!(
        restarted.next_due[&edited.id],
        schedule::next_after(&edited, Utc::now()).unwrap()
    );
}

#[tokio::test]
async fn an_override_due_while_stopped_is_missed_without_catch_up() {
    let (_root, mut engine, task) = fixture();
    let due = Utc::now() - TimeDelta::hours(1);
    engine
        .store
        .set_cursor(&task.id, due - TimeDelta::hours(1))
        .unwrap();
    engine.set_override(human_override(&task, due)).unwrap();
    engine.recover().await.unwrap();
    let history = engine.store.history(None, 10).unwrap();
    let missed: Vec<_> = history.iter().filter(|run| run.rescheduled).collect();
    assert_eq!(missed.len(), 1);
    assert_eq!(missed[0].status, RunStatus::Missed);
    assert_eq!(missed[0].scheduled_at, due);
    assert!(
        history
            .iter()
            .all(|run| matches!(run.status, RunStatus::Missed))
    );
    assert!(engine.store.overrides().unwrap().is_empty());
    assert_eq!(
        engine.next_due[&task.id],
        schedule::next_after(&task, Utc::now()).unwrap()
    );
}

#[tokio::test]
async fn a_rescheduled_run_looks_again_despite_an_unchanged_key() {
    let (_root, mut engine, task) = fixture();
    let first = scheduled_start(&mut engine, &task);
    report_key(&mut engine, &first, "same").await;
    finish(&mut engine, &first, RunStatus::NoChanges, "nothing new");
    let mut second = engine
        .queue(&task, fixed_time(), queue::Source::Rescheduled)
        .unwrap();
    begin_segment(&mut second, Utc::now()).unwrap();
    engine.persist(&mut second, "test setup started").unwrap();
    assert_eq!(report_key(&mut engine, &second, "same").await, None);
}

#[tokio::test]
async fn commands_without_guards_cannot_overwrite_completed_runs() {
    let (_root, mut engine, task) = fixture();
    let queued = engine.enqueue(&task, fixed_time(), false).unwrap();
    let cancel = Command::Interrupt {
        run_id: queued.id.clone(),
        expected: None,
    };
    assert_eq!(
        engine.command(cancel.clone()).await.unwrap()["status"],
        "cancelled"
    );
    let cancelled = engine.record(&queued.id).unwrap();
    let error = engine.command(cancel).await.unwrap_err();
    assert!(matches!(
        error.downcast_ref::<CommandError>().unwrap().code,
        ErrorCode::DaemonRejected
    ));
    let saved = engine.record(&queued.id).unwrap();
    assert_eq!(saved.status, RunStatus::Cancelled);
    assert_eq!(saved.finished_at, cancelled.finished_at);
    assert_eq!(saved.summary, cancelled.summary);

    let mut run = active_run(&mut engine, &task);
    run.worktree = Some(engine.paths.state_dir.join("already-removed"));
    engine.persist(&mut run, "worktree assigned").unwrap();
    let done = report(
        &mut engine,
        &run,
        r#"{"outcome":"success","summary":"done"}"#,
    )
    .await;
    for action in [
        Command::Interrupt {
            run_id: run.id.clone(),
            expected: None,
        },
        Command::Resume {
            run_id: run.id.clone(),
            expected: None,
        },
        Command::Clear {
            run_id: run.id.clone(),
            expected: None,
        },
    ] {
        let error = engine.command(action).await.unwrap_err();
        assert!(matches!(
            error.downcast_ref::<CommandError>().unwrap().code,
            ErrorCode::DaemonRejected
        ));
    }
    assert_eq!(
        serde_json::to_value(engine.record(&run.id).unwrap()).unwrap(),
        serde_json::to_value(done).unwrap()
    );
}

#[tokio::test]
async fn guarded_interrupt_observes_a_new_approval_before_sending_escape() {
    let (root, mut engine, task) = fixture();
    let mut run = active_run(&mut engine, &task);
    let target = tern_tab(&engine, root.path(), &run, 1, &[]);
    let path = target.launch_dir.join("state.json");
    let mut state: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    state["phase"] = json!("working");
    state["approvals"] = json!(["pending"]);
    std::fs::write(path, state.to_string()).unwrap();
    run.target = Some(target);
    run.worktree = Some(task.repo);
    engine.persist(&mut run, "working before approval").unwrap();

    let error = engine
        .command(Command::Interrupt {
            run_id: run.id.clone(),
            expected: Some(RunGuard(Some(RunStatus::Working), Some(run.segment))),
        })
        .await
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<CommandError>().unwrap().code,
        ErrorCode::StateChanged
    ));
    assert_eq!(status(&engine, &run), RunStatus::Attention);
    for command in [
        Command::Clear {
            run_id: run.id.clone(),
            expected: None,
        },
        Command::Resume {
            run_id: run.id.clone(),
            expected: None,
        },
    ] {
        let error = engine.command(command).await.unwrap_err();
        assert!(matches!(
            error.downcast_ref::<CommandError>().unwrap().code,
            ErrorCode::DaemonRejected
        ));
    }
    let saved = engine.record(&run.id).unwrap();
    assert!(!saved.released && !saved.awaiting_stop && !saved.interrupt_sent);
    let calls = std::fs::read_to_string(tern_state(root.path()).join("calls.log")).unwrap();
    assert!(!calls.contains("keys Escape"), "{calls}");
    engine.stop_notifications().await;
}

#[tokio::test]
async fn cancelling_a_queued_run_cannot_interrupt_it_after_dispatch() {
    let (_root, mut engine, task) = fixture();
    let mut run = engine
        .queue(&task, fixed_time(), queue::Source::Rescheduled)
        .unwrap();
    let cancel = Command::Interrupt {
        run_id: run.id.clone(),
        expected: Some(RunGuard(Some(RunStatus::Queued), Some(run.segment))),
    };
    begin_segment(&mut run, Utc::now()).unwrap();
    run.status = RunStatus::Working;
    engine
        .persist(&mut run, "started before cancellation arrived")
        .unwrap();
    let error = engine.command(cancel).await.unwrap_err();
    assert!(error.to_string().contains("interrupt cancelled"));
    let current = engine.record(&run.id).unwrap();
    assert_eq!(current.status, RunStatus::Working);
    assert!(!current.interrupt_sent);
    assert!(current.finished_at.is_none());
}

#[tokio::test]
async fn reschedule_command_sets_and_clears_a_human_override() {
    let (_root, mut engine, task) = fixture();
    std::fs::write(
        &engine.paths.config,
        format!(
            "[settings]\ntern_session = \"{}\"\n\n[tasks.{}]\nprompt = \"x\"\nrepo = \"{}\"\nbase_branch = \"main\"\nenabled = true\nrrule = \"{}\"\ndtstart = \"{}\"\n",
            engine.config.settings.tern_session,
            task.id,
            task.repo.display(),
            task.rrule,
            task.dtstart,
        ),
    )
    .unwrap();
    let past = engine
        .command(Command::Reschedule {
            task_id: task.id.clone(),
            due_at: Some(Utc::now() - TimeDelta::minutes(1)),
            reason: None,
        })
        .await
        .unwrap_err();
    assert!(format!("{past:#}").contains("must be in the future"));

    let due = Utc::now() + TimeDelta::hours(1);
    engine
        .command(Command::Reschedule {
            task_id: task.id.clone(),
            due_at: Some(due),
            reason: Some("deploy freeze".into()),
        })
        .await
        .unwrap();
    let saved = engine.store.overrides().unwrap();
    assert_eq!(saved[0].due_at, due);
    assert_eq!(saved[0].source_run, None);
    assert_eq!(engine.next_due[&task.id], Some(due));

    let cleared = engine
        .command(Command::Reschedule {
            task_id: task.id.clone(),
            due_at: None,
            reason: None,
        })
        .await
        .unwrap();
    assert_eq!(cleared["cleared"], true);
    assert!(engine.store.overrides().unwrap().is_empty());
    assert_ne!(engine.next_due[&task.id], Some(due));
}

/// Make every insert into `table` fail, as a crash before that write would.
fn fail_inserts(engine: &Engine, table: &str) {
    rusqlite::Connection::open(&engine.paths.database)
        .unwrap()
        .execute_batch(&format!(
            "CREATE TRIGGER fail_{table} BEFORE INSERT ON {table} \
             BEGIN SELECT RAISE(ABORT, 'simulated crash'); END;"
        ))
        .unwrap();
}

fn allow_inserts(engine: &Engine, table: &str) {
    rusqlite::Connection::open(&engine.paths.database)
        .unwrap()
        .execute_batch(&format!("DROP TRIGGER fail_{table};"))
        .unwrap();
}

#[tokio::test]
async fn a_report_is_not_kept_without_the_next_run_it_requests() {
    let (_root, mut engine, task) = fixture();
    let task = opt_in(&mut engine, &task);
    let run = active_run(&mut engine, &task);
    std::fs::write(
        &run.result_path,
        r#"{"outcome":"no_changes","summary":"wait","artifacts":[],"next_run":{"after":"3h"}}"#,
    )
    .unwrap();
    fail_inserts(&engine, "overrides");
    assert!(
        engine
            .apply_observation(&run.id, native("idle"))
            .await
            .is_err()
    );
    let kept = engine.record(&run.id).unwrap();
    assert_eq!(
        kept.status,
        RunStatus::Working,
        "the report was rolled back"
    );
    assert_eq!(kept.report_stamp, None);
    assert!(engine.store.overrides().unwrap().is_empty());

    // After a restart the same report is read again and both land.
    allow_inserts(&engine, "overrides");
    let mut restarted = engine_for(engine.paths.clone(), (*engine.config).clone());
    restarted
        .apply_observation(&run.id, native("idle"))
        .await
        .unwrap();
    assert_eq!(
        restarted.record(&run.id).unwrap().status,
        RunStatus::NoChanges
    );
    assert_eq!(restarted.store.overrides().unwrap().len(), 1);
}

#[test]
fn an_override_is_not_used_up_without_the_run_it_starts() {
    let (_root, mut engine, task) = fixture();
    let due = fixed_time() + TimeDelta::hours(1);
    engine.store.set_cursor(&task.id, fixed_time()).unwrap();
    engine.set_override(human_override(&task, due)).unwrap();
    fail_inserts(&engine, "runs");
    engine.last_tick = due - TimeDelta::seconds(1);
    assert!(engine.tick_at(due).is_err());
    assert_eq!(engine.store.overrides().unwrap().len(), 1);
    assert_eq!(engine.store.cursor(&task.id).unwrap(), Some(fixed_time()));
    assert!(engine.overrides.contains_key(&task.id));
    assert_eq!(engine.next_due[&task.id], Some(due));

    allow_inserts(&engine, "runs");
    engine.last_tick = due;
    engine.tick_at(due + TimeDelta::seconds(1)).unwrap();
    let history = engine.store.history(None, 10).unwrap();
    assert_eq!(history.len(), 1);
    assert!(history[0].rescheduled);
    assert_eq!(history[0].scheduled_at, due);
    assert!(engine.store.overrides().unwrap().is_empty());
}

#[test]
fn overlay_auto_switches_at_reserve_and_only_overrides_configured_chains() {
    let (_root, _engine, mut task) = fixture();
    let extension = Path::new("/state/runs/r 1/reveil-launch.ts");
    let base = "autoResume: false\nask:\n  timeout: 0\ntier:\n  advisor: none\nretry:\n  usageReservePolicy: auto\n";
    let extensions = "extensions:\n  - \"/state/runs/r 1/reveil-launch.ts\"\n";
    for source in [None, Some(&task)] {
        assert_eq!(
            overlay_text(source, extension),
            format!("{base}{extensions}")
        );
    }
    task.advisor_enabled = Some(false);
    assert_eq!(
        overlay_text(Some(&task), extension),
        format!("{base}advisor:\n  enabled: false\n{extensions}")
    );
    task.advisor_enabled = Some(true);
    task.advisor_review_mode = Some(AdvisorReviewMode::AgentEnd);
    task.advisor_review_interval = Some(1);
    task.advisor_sync_backlog = Some(AdvisorSyncBacklog::Three);
    task.advisor_model = Some("anthropic/claude-opus-5-5:high".into());
    task.fallback_chains = Some(BTreeMap::from([(
        "provider/*".into(),
        vec!["other/first:high".into(), "other/second".into()],
    )]));
    assert_eq!(
        overlay_text(Some(&task), extension),
        format!(
            "{base}  fallbackChains: {{\"provider/*\":[\"other/first:high\",\"other/second\"]}}\n\
             modelRoles:\n  advisor: \"anthropic/claude-opus-5-5:high\"\n\
             advisor:\n  enabled: true\n  reviewMode: \"agent-end\"\n  reviewInterval: 1\n  syncBacklog: \"3\"\n{extensions}"
        )
    );
}

fn usage_policy() -> usage::UsagePolicy {
    usage::UsagePolicy {
        command: vec!["omp".into()],
        refresh_secs: 300,
        defer_margin_secs: 300,
        pull_lookahead_secs: 5 * 3600,
        advisor_provider: None,
        windows: BTreeMap::from([(
            "anthropic/5h".into(),
            usage::WindowPolicy {
                defer_below: Some(15.0),
                pull: Some(usage::Pull {
                    within_secs: 2 * 3600,
                    min_remaining: 30.0,
                }),
                pull_floor: None,
            },
        )]),
    }
}

/// Give `engine` the usage policy, `tasks`, and a fresh report of one
/// Claude 5h window.
fn with_usage(engine: &mut Engine, tasks: &[&Task], remaining: f64, resets_at: DateTime<Utc>) {
    let mut config = (*engine.config).clone();
    config.settings.usage = Some(usage_policy());
    for task in tasks {
        config.tasks.insert(task.id.clone(), (*task).clone());
    }
    engine.config = Arc::new(config);
    engine.usage = Some(Arc::new(usage::Snapshot {
        fetched_at: Utc::now(),
        providers: BTreeMap::from([(
            "anthropic".into(),
            vec![usage::Account {
                windows: vec![usage::Window {
                    key: "anthropic/5h".into(),
                    remaining,
                    resets_at,
                }],
            }],
        )]),
    }));
}

fn queued(engine: &Engine) -> Vec<RunRecord> {
    engine
        .store
        .tracked()
        .unwrap()
        .into_iter()
        .filter(|run| run.status == RunStatus::Queued)
        .collect()
}

#[tokio::test]
async fn low_usage_defers_a_scheduled_run_until_the_window_resets() {
    let (_root, mut engine, mut task) = fixture();
    task.model = Some("anthropic/claude-opus-5-5".into());
    let reset = Utc::now() + TimeDelta::hours(1);
    with_usage(&mut engine, &[&task], 10.0, reset);
    let run = engine.enqueue(&task, fixed_time(), false).unwrap();
    engine.dispatch().await.unwrap();

    let run = engine.record(&run.id).unwrap();
    assert_eq!(run.status, RunStatus::Skipped);
    assert!(
        run.summary.unwrap().contains("anthropic/5h 10% left < 15%"),
        "the summary says why"
    );
    let due = reset + TimeDelta::minutes(5);
    let value = &engine.overrides[&task.id];
    assert_eq!(
        value.due_at, due,
        "the task runs once after the reset and margin"
    );
    assert_eq!(
        value.reason.as_deref(),
        Some("usage: anthropic/5h 10% left < 15%")
    );
    assert_eq!(engine.next_due[&task.id], Some(due));
    assert!(engine.store.overrides().unwrap()[0].usage_deferred);
    let mut manual = human_override(&task, due);
    manual.reason = Some("usage: a human typed this".into());
    engine.set_override(manual).unwrap();
    assert!(!engine.store.overrides().unwrap()[0].usage_deferred);
}

#[tokio::test]
async fn usage_deferral_respects_manual_overrides_but_is_not_one_itself() {
    let (_root, mut engine, mut task) = fixture();
    task.model = Some("anthropic/claude-opus-5-5".into());
    let reset = Utc::now() + TimeDelta::hours(1);
    with_usage(&mut engine, &[&task], 10.0, reset);
    let task = opt_in(&mut engine, &task);
    let queued = engine.enqueue(&task, fixed_time(), false).unwrap();
    let due = reset + TimeDelta::days(1);
    engine.set_override(human_override(&task, due)).unwrap();
    engine.dispatch().await.unwrap();
    assert_eq!(
        engine.record(&queued.id).unwrap().status,
        RunStatus::Skipped
    );
    assert_eq!(engine.next_due[&task.id], Some(due));
    assert!(!engine.store.overrides().unwrap()[0].usage_deferred);

    engine
        .discard_override(&task.id, "cleared by user")
        .unwrap();
    engine.enqueue(&task, fixed_time(), false).unwrap();
    engine.dispatch().await.unwrap();
    assert!(engine.store.overrides().unwrap()[0].usage_deferred);
    let run = active_run(&mut engine, &task);
    let done = report(
        &mut engine,
        &run,
        r#"{"outcome":"no_changes","summary":"wait","next_run":{"after":"3h"}}"#,
    )
    .await;
    let saved = &engine.store.overrides().unwrap()[0];
    assert_eq!(saved.source_run.as_deref(), Some(done.id.as_str()));
    assert_eq!(
        saved.due_at,
        done.finished_at.unwrap() + TimeDelta::hours(3)
    );
}

#[tokio::test]
async fn low_usage_leaves_manual_runs_exempt_tasks_and_unknown_providers_alone() {
    let (_root, mut engine, mut task) = fixture();
    task.model = Some("anthropic/claude-opus-5-5".into());
    let mut exempt = task.clone();
    exempt.id = "exempt".into();
    exempt.usage_defer = false;
    let mut other = task.clone();
    other.id = "other".into();
    other.model = Some("openai-codex/gpt-6.2-astra".into());
    with_usage(
        &mut engine,
        &[&task, &exempt, &other],
        10.0,
        Utc::now() + TimeDelta::hours(1),
    );
    Arc::make_mut(&mut engine.config).settings.max_concurrent = 3;
    let manual = engine.enqueue(&task, fixed_time(), true).unwrap();
    let exempt_run = engine.enqueue(&exempt, fixed_time(), false).unwrap();
    let other_run = engine.enqueue(&other, fixed_time(), false).unwrap();
    engine.dispatch().await.unwrap();

    for id in [&manual.id, &exempt_run.id, &other_run.id] {
        let run = engine.record(id).unwrap();
        assert_ne!(run.status, RunStatus::Skipped, "{}", run.task_id);
        assert_ne!(
            run.status,
            RunStatus::Queued,
            "{} was dispatched",
            run.task_id
        );
    }
    assert!(engine.overrides.is_empty());
}

#[test]
fn a_window_about_to_reset_pulls_near_tasks_forward_once() {
    let (_root, mut engine, mut task) = fixture();
    task.model = Some("anthropic/claude-opus-5-5".into());
    let mut far = task.clone();
    far.id = "far".into();
    let now = Utc::now();
    let reset = now + TimeDelta::minutes(90);
    with_usage(&mut engine, &[&task, &far], 60.0, reset);
    let next = now + TimeDelta::hours(3);
    engine.next_due.insert(task.id.clone(), Some(next));
    engine
        .next_due
        .insert(far.id.clone(), Some(now + TimeDelta::hours(6)));

    engine.pull_forward(now).unwrap();
    let early = queued(&engine);
    assert_eq!(early.len(), 1, "only the task within the lookahead");
    assert_eq!(early[0].task_id, task.id);
    assert!(
        !early[0].manual && !early[0].rescheduled,
        "preflight keys still apply"
    );
    assert_eq!(
        engine.next_due[&task.id],
        Some(next),
        "the regular run stays"
    );

    let mut done = early[0].clone();
    done.status = RunStatus::NoChanges;
    done.released = true;
    done.finished_at = Some(now);
    engine.persist(&mut done, "test run finished").unwrap();
    engine.pull_forward(now).unwrap();
    assert!(queued(&engine).is_empty(), "once per reset of the window");

    // The next reset of the window may pull the task again.
    with_usage(&mut engine, &[&task], 60.0, reset + TimeDelta::minutes(10));
    engine.pull_forward(now).unwrap();
    assert_eq!(queued(&engine).len(), 1);
}

#[test]
fn a_reset_read_with_jitter_still_pulls_the_task_once() {
    let (_root, mut engine, mut task) = fixture();
    task.model = Some("anthropic/claude-opus-5-5".into());
    let now = Utc::now();
    let reset = now + TimeDelta::minutes(90);
    with_usage(&mut engine, &[&task], 60.0, reset);
    engine
        .next_due
        .insert(task.id.clone(), Some(now + TimeDelta::hours(3)));
    engine.pull_forward(now).unwrap();
    let mut early = queued(&engine).remove(0);
    early.status = RunStatus::NoChanges;
    early.released = true;
    early.finished_at = Some(now);
    engine.persist(&mut early, "test run finished").unwrap();

    // Reads of `omp usage` moved one reset by milliseconds or a second.
    for jitter in [TimeDelta::milliseconds(-85), TimeDelta::seconds(1)] {
        with_usage(&mut engine, &[&task], 60.0, reset + jitter);
        engine.pull_forward(now).unwrap();
        assert!(
            queued(&engine).is_empty(),
            "a reset read {jitter} off is the same reset"
        );
    }
}

#[test]
fn no_pull_forward_without_room_or_when_the_reset_is_far() {
    let (_root, mut engine, mut task) = fixture();
    task.model = Some("anthropic/claude-opus-5-5".into());
    let now = Utc::now();
    engine
        .next_due
        .insert(task.id.clone(), Some(now + TimeDelta::hours(1)));
    for (remaining, resets_in) in [
        (20.0, TimeDelta::minutes(30)),
        (10.0, TimeDelta::minutes(30)),
        (90.0, TimeDelta::hours(3)),
    ] {
        with_usage(&mut engine, &[&task], remaining, now + resets_in);
        engine.pull_forward(now).unwrap();
        assert!(
            queued(&engine).is_empty(),
            "{remaining}% resetting in {resets_in}"
        );
    }
    // The same report pulls the task while fresh, and not once stale.
    with_usage(&mut engine, &[&task], 90.0, now + TimeDelta::minutes(30));
    engine.pull_forward(now + TimeDelta::minutes(10)).unwrap();
    assert_eq!(queued(&engine).len(), 1);
    for mut run in queued(&engine) {
        run.status = RunStatus::Cancelled;
        run.released = true;
        engine.persist(&mut run, "test cleanup").unwrap();
    }
    engine.pulled.clear();
    engine.pull_forward(now + TimeDelta::minutes(16)).unwrap();
    assert!(
        queued(&engine).is_empty(),
        "a report older than three refreshes"
    );
}

#[tokio::test]
async fn a_failed_usage_read_stops_deferral_and_pull_forward_until_a_read_succeeds() {
    let (_root, mut engine, mut task) = fixture();
    task.model = Some("anthropic/claude-opus-5-5".into());
    let mut other = task.clone();
    other.id = "other".into();
    let now = Utc::now();

    // A low window, then a failed read: the scheduled run is not deferred.
    with_usage(
        &mut engine,
        &[&task, &other],
        10.0,
        now + TimeDelta::hours(1),
    );
    engine.usage_read(Err("usage command exited with 1".into()));
    assert_eq!(
        engine.usage_status()["error"],
        json!("usage command exited with 1")
    );
    let run = engine.enqueue(&task, fixed_time(), false).unwrap();
    engine.dispatch().await.unwrap();
    assert_ne!(engine.record(&run.id).unwrap().status, RunStatus::Skipped);
    assert!(engine.overrides.is_empty());

    // A window about to reset with room, read after a failure: no early run.
    with_usage(
        &mut engine,
        &[&task, &other],
        90.0,
        now + TimeDelta::minutes(30),
    );
    let surplus = (**engine.usage.as_ref().unwrap()).clone();
    engine.usage_read(Err("usage command timed out after 60s".into()));
    engine
        .next_due
        .insert(other.id.clone(), Some(now + TimeDelta::hours(1)));
    engine.pull_forward(now).unwrap();
    assert!(queued(&engine).is_empty());

    // The next successful read brings pull-forward back.
    engine.usage_read(Ok(surplus));
    assert_eq!(engine.usage_status()["error"], Value::Null);
    engine.pull_forward(now).unwrap();
    let early = queued(&engine);
    assert_eq!(early.len(), 1);
    assert_eq!(early[0].task_id, other.id);
}

#[tokio::test]
async fn a_restart_does_not_pull_a_task_again_before_the_same_reset() {
    let (_root, mut engine, mut task) = fixture();
    task.model = Some("anthropic/claude-opus-5-5".into());
    let now = Utc::now();
    let reset = now + TimeDelta::minutes(90);
    with_usage(&mut engine, &[&task], 60.0, reset);
    engine.store.set_cursor(&task.id, now).unwrap();
    engine
        .next_due
        .insert(task.id.clone(), Some(now + TimeDelta::hours(3)));
    engine.pull_forward(now).unwrap();
    let mut early = queued(&engine).remove(0);
    early.status = RunStatus::NoChanges;
    early.released = true;
    early.finished_at = Some(now);
    engine.persist(&mut early, "test run finished").unwrap();

    let mut restarted = engine_for(engine.paths.clone(), (*engine.config).clone());
    restarted.recover().await.unwrap();
    restarted.usage = engine.usage.clone();
    restarted
        .next_due
        .insert(task.id.clone(), Some(now + TimeDelta::hours(3)));
    restarted.pull_forward(now).unwrap();
    assert!(
        queued(&restarted).is_empty(),
        "the mark survived the restart"
    );
    with_usage(
        &mut restarted,
        &[&task],
        60.0,
        reset + TimeDelta::seconds(1),
    );
    restarted.pull_forward(now).unwrap();
    assert!(
        queued(&restarted).is_empty(),
        "the restored mark covers a jittered read of the same reset"
    );

    // A later reset of the window is a new chance.
    with_usage(
        &mut restarted,
        &[&task],
        60.0,
        reset + TimeDelta::minutes(10),
    );
    restarted.pull_forward(now).unwrap();
    assert_eq!(queued(&restarted).len(), 1);
}

#[tokio::test]
async fn an_early_run_cannot_move_the_regular_schedule_with_next_run() {
    let (_root, mut engine, mut task) = fixture();
    task.model = Some("anthropic/claude-opus-5-5".into());
    task.reschedule = Some(Reschedule {
        min_secs: 15 * 60,
        max_secs: 7 * 24 * 3600,
    });
    let now = Utc::now();
    with_usage(&mut engine, &[&task], 60.0, now + TimeDelta::minutes(90));
    let regular = now + TimeDelta::minutes(30);
    engine.next_due.insert(task.id.clone(), Some(regular));
    engine.pull_forward(now).unwrap();
    let mut early = queued(&engine).remove(0);
    engine.reserve_slot(&mut early, &task, None, now).unwrap();
    early.status = RunStatus::NoChanges;
    early.released = true;
    early.finished_at = Some(now);
    engine.persist(&mut early, "test run finished").unwrap();

    let request = || {
        Some(Ok(NextRun {
            after: "2h".into(),
            reason: None,
        }))
    };
    engine
        .apply_context(&early, request(), None, None, None)
        .unwrap();
    assert!(engine.overrides.is_empty());
    assert_eq!(
        engine.next_due[&task.id],
        Some(regular),
        "the regular run stays"
    );
    assert!(
        engine.store.events(&early.id).unwrap().iter().any(|event| {
            event["reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("pulled forward for usage; the task keeps"))
        }),
        "the ignored request is recorded"
    );

    // A regular run's request still moves the schedule.
    let mut scheduled = engine.enqueue(&task, now, false).unwrap();
    engine
        .reserve_slot(&mut scheduled, &task, None, now)
        .unwrap();
    scheduled.status = RunStatus::NoChanges;
    scheduled.released = true;
    scheduled.finished_at = Some(now);
    engine.persist(&mut scheduled, "test run finished").unwrap();
    engine
        .apply_context(&scheduled, request(), None, None, None)
        .unwrap();
    assert_eq!(engine.overrides[&task.id].due_at, now + TimeDelta::hours(2));
}

#[test]
fn a_pull_floor_keeps_early_runs_off_a_busy_window() {
    let (_root, mut engine, mut task) = fixture();
    task.model = Some("anthropic/claude-opus-5-5".into());
    let now = Utc::now();
    with_usage(&mut engine, &[&task], 60.0, now + TimeDelta::minutes(90));
    let config = Arc::make_mut(&mut engine.config);
    let policy = config.settings.usage.as_mut().unwrap();
    policy.windows.get_mut("anthropic/5h").unwrap().pull_floor = Some(70.0);
    engine
        .next_due
        .insert(task.id.clone(), Some(now + TimeDelta::hours(1)));
    engine.pull_forward(now).unwrap();
    assert!(
        queued(&engine).is_empty(),
        "60% left is under the 70% floor"
    );

    let config = Arc::make_mut(&mut engine.config);
    let policy = config.settings.usage.as_mut().unwrap();
    policy.windows.get_mut("anthropic/5h").unwrap().pull_floor = Some(50.0);
    engine.pull_forward(now).unwrap();
    assert_eq!(queued(&engine).len(), 1);
}

#[test]
fn a_report_without_the_floor_window_pulls_nothing_forward() {
    let (_root, mut engine, mut task) = fixture();
    task.model = Some("anthropic/claude-opus-5-5".into());
    let now = Utc::now();
    with_usage(&mut engine, &[&task], 70.0, now + TimeDelta::hours(3));
    let config = Arc::make_mut(&mut engine.config);
    let policy = config.settings.usage.as_mut().unwrap();
    policy.windows.get_mut("anthropic/5h").unwrap().pull_floor = Some(50.0);
    policy.windows.insert(
        "anthropic/7d".into(),
        usage::WindowPolicy {
            defer_below: Some(10.0),
            pull: Some(usage::Pull {
                within_secs: 24 * 3600,
                min_remaining: 30.0,
            }),
            pull_floor: None,
        },
    );
    engine
        .next_due
        .insert(task.id.clone(), Some(now + TimeDelta::hours(1)));
    let seven_days = usage::Window {
        key: "anthropic/7d".into(),
        remaining: 60.0,
        resets_at: now + TimeDelta::hours(10),
    };
    let report = |windows: Vec<usage::Window>| usage::Snapshot {
        fetched_at: now,
        providers: BTreeMap::from([("anthropic".into(), vec![usage::Account { windows }])]),
    };

    engine.usage = Some(Arc::new(report(vec![seven_days.clone()])));
    engine.pull_forward(now).unwrap();
    assert!(queued(&engine).is_empty(), "7d has room but 5h is missing");

    let five_hours = usage::Window {
        key: "anthropic/5h".into(),
        remaining: 70.0,
        resets_at: now + TimeDelta::hours(3),
    };
    engine.usage = Some(Arc::new(report(vec![five_hours, seven_days])));
    engine.pull_forward(now).unwrap();
    assert_eq!(queued(&engine).len(), 1, "with 5h reported above its floor");
}

#[test]
fn a_task_with_pull_off_is_never_pulled_forward() {
    let (_root, mut engine, mut task) = fixture();
    task.model = Some("anthropic/claude-opus-5-5".into());
    let mut kept = task.clone();
    kept.id = "kept".into();
    kept.pull = false;
    let now = Utc::now();
    with_usage(
        &mut engine,
        &[&task, &kept],
        60.0,
        now + TimeDelta::minutes(90),
    );
    for id in [&task.id, &kept.id] {
        engine
            .next_due
            .insert(id.clone(), Some(now + TimeDelta::hours(3)));
    }

    engine.pull_forward(now).unwrap();
    let early = queued(&engine);
    assert_eq!(early.len(), 1, "two slots are free, one task may be pulled");
    assert_eq!(early[0].task_id, task.id);
}

/// Make `task` recur by `rrule` from `first` on, to the second, and return
/// that first occurrence.
fn recurring_from(task: &mut Task, first: DateTime<Utc>, rrule: &str) -> DateTime<Utc> {
    let first = chrono::SubsecRound::trunc_subsecs(first, 0);
    task.timezone = "UTC".into();
    task.dtstart = first.format("%Y-%m-%dT%H:%M:%S").to_string();
    task.rrule = rrule.into();
    first
}

/// An early run of `task`, pulled forward now while its next run is due at
/// `next`. It reserved its slot and has not started omp.
fn early_start(engine: &mut Engine, task: &Task, next: DateTime<Utc>) -> RunRecord {
    let now = Utc::now();
    with_usage(engine, &[task], 60.0, now + TimeDelta::minutes(90));
    engine.next_due.insert(task.id.clone(), Some(next));
    engine.pull_forward(now).unwrap();
    let mut early = queued(engine).remove(0);
    begin_segment(&mut early, now).unwrap();
    engine.persist(&mut early, "test setup started").unwrap();
    early
}

/// Commit the prompt submission of `run`, as a start that reached omp does.
async fn submit_prompt(engine: &mut Engine, run: &RunRecord) {
    let (ack, response) = oneshot::channel();
    engine
        .worker_event(WorkerEvent::Fence {
            run_id: run.id.clone(),
            ack,
        })
        .await
        .unwrap();
    response.await.unwrap().unwrap();
}

/// Let the scheduler reach `task`'s regular occurrence at `due` and return
/// the run it recorded for it.
fn occurrence(engine: &mut Engine, task: &Task, due: DateTime<Utc>) -> RunRecord {
    let before = due - TimeDelta::seconds(1);
    engine.store.set_cursor(&task.id, before).unwrap();
    engine.next_due.insert(task.id.clone(), Some(due));
    engine.last_tick = before;
    engine.tick_at(due).unwrap();
    engine
        .store
        .history(Some(&task.id), 10)
        .unwrap()
        .into_iter()
        .find(|run| run.scheduled_at == due)
        .expect("the occurrence is recorded")
}

fn near_pull() -> (tempfile::TempDir, Engine, Task, DateTime<Utc>) {
    let (root, engine, mut task) = fixture();
    task.model = Some("anthropic/claude-opus-5-5".into());
    let due = recurring_from(
        &mut task,
        Utc::now() + TimeDelta::minutes(30),
        "FREQ=HOURLY",
    );
    (root, engine, task, due)
}

async fn restart_pull(engine: &mut Engine, task: &Task, due: DateTime<Utc>) -> RunRecord {
    let old = early_start(engine, task, due);
    let mut restarted = engine_for(engine.paths.clone(), (*engine.config).clone());
    restarted.recover().await.unwrap();
    let next = continued(&restarted, &old);
    assert!(
        restarted
            .store
            .events(&old.id)
            .unwrap()
            .iter()
            .any(|e| e["data"]["replaced_by"] == next.id)
    );
    assert_eq!(
        restarted.store.pull_origin(&next.id).unwrap(),
        restarted.store.pull_origin(&old.id).unwrap()
    );
    assert_eq!(restarted.store.pull_target(&next.id).unwrap(), Some(due));
    assert!(next.first_started_at.is_none() && !next.prompt_submitted && next.worker_id.is_none());
    *engine = restarted;
    next
}

#[tokio::test]
async fn requeued_pull_covers_only_its_original_occurrence_after_submission() {
    let (_root, mut engine, mut task, due) = near_pull();
    task.loop_limit = LoopLimit::Unlimited;
    let mut next = restart_pull(&mut engine, &task, due).await;
    assert!(next.loop_state.is_none());
    assert!(engine.covering_early_run(&task, due).unwrap().is_none());
    engine
        .reserve_slot(&mut next, &task, None, Utc::now())
        .unwrap();
    assert!(engine.covering_early_run(&task, due).unwrap().is_none());
    submit_prompt(&mut engine, &next).await;
    finish(&mut engine, &next, RunStatus::Success, "done");

    let covered = occurrence(&mut engine, &task, due);
    let events = engine.store.events(&covered.id).unwrap();
    assert_eq!(events[0]["kind"], "early_covered");
    assert_eq!(events[0]["source_run"], next.id);
    assert_eq!(
        occurrence(&mut engine, &task, due + TimeDelta::hours(1)).status,
        RunStatus::Queued
    );
}

#[test]
fn requeued_pull_stops_at_the_original_due_instant() {
    for offset in [-1, 0, 1] {
        let (_root, mut engine, task, due) = near_pull();
        let mut old = early_start(&mut engine, &task, due);
        let now = due + TimeDelta::microseconds(offset);
        old.released = true;
        old.status = RunStatus::Cancelled;
        old.finished_at = Some(now);
        engine
            .atomically(|engine| {
                engine.persist(&mut old, "launch cut short")?;
                engine.queue_again(&old, now)
            })
            .unwrap();
        if offset < 0 {
            let next = continued(&engine, &old);
            assert_eq!(next.scheduled_at, now);
            assert_eq!(engine.store.pull_target(&next.id).unwrap(), Some(due));
            assert!(engine.store.was_pulled(&next.id).unwrap());
        } else {
            assert!(queued(&engine).is_empty());
            assert!(
                event_reasons(&engine, &old)
                    .iter()
                    .any(|why| why.contains("original occurrence due"))
            );
            assert_eq!(
                occurrence(&mut engine, &task, due).status,
                RunStatus::Queued
            );
        }
    }
}

#[tokio::test]
async fn requeued_pull_does_not_move_to_a_schedule_edited_while_offline() {
    let (_root, mut engine, mut task, due) = near_pull();
    let old = early_start(&mut engine, &task, due);
    let changed = recurring_from(&mut task, due + TimeDelta::minutes(15), "FREQ=HOURLY");
    let mut config = (*engine.config).clone();
    config.tasks.insert(task.id.clone(), task.clone());
    let mut restarted = engine_for(engine.paths.clone(), config);
    restarted.recover().await.unwrap();
    assert_eq!(status(&restarted, &old), RunStatus::Cancelled);
    assert!(queued(&restarted).is_empty());
    assert_eq!(
        occurrence(&mut restarted, &task, changed).status,
        RunStatus::Queued
    );
}

#[tokio::test]
async fn requeued_pull_never_covers_a_different_occurrence_after_a_second_restart() {
    let (_root, mut engine, mut task, due) = near_pull();
    let mut next = restart_pull(&mut engine, &task, due).await;
    engine
        .reserve_slot(&mut next, &task, None, Utc::now())
        .unwrap();
    let mut restarted = engine_for(engine.paths.clone(), (*engine.config).clone());
    restarted.recover().await.unwrap();
    let mut last = queued(&restarted).pop().unwrap();
    assert_ne!(last.id, next.id);
    assert_eq!(restarted.store.pull_target(&last.id).unwrap(), Some(due));
    restarted
        .reserve_slot(&mut last, &task, None, Utc::now())
        .unwrap();
    submit_prompt(&mut restarted, &last).await;
    finish(&mut restarted, &last, RunStatus::Success, "done");

    let changed = recurring_from(&mut task, due + TimeDelta::minutes(15), "FREQ=HOURLY");
    let mut config = (*restarted.config).clone();
    config.tasks.insert(task.id.clone(), task.clone());
    let mut updated = engine_for(restarted.paths.clone(), config);
    updated.recover().await.unwrap();
    assert_eq!(
        occurrence(&mut updated, &task, changed).status,
        RunStatus::Queued
    );
}

#[tokio::test]
async fn requeued_pull_cannot_consume_an_override() {
    let (_root, mut engine, task, due) = near_pull();
    let earlier = due - TimeDelta::minutes(10);
    engine.set_override(human_override(&task, earlier)).unwrap();
    let old = early_start(&mut engine, &task, earlier);
    let mut restarted = engine_for(engine.paths.clone(), (*engine.config).clone());
    restarted.recover().await.unwrap();
    let mut next = continued(&restarted, &old);
    assert_eq!(restarted.store.pull_target(&next.id).unwrap(), Some(due));
    restarted
        .reserve_slot(&mut next, &task, None, Utc::now())
        .unwrap();
    submit_prompt(&mut restarted, &next).await;
    finish(&mut restarted, &next, RunStatus::Success, "done");
    let moved = occurrence(&mut restarted, &task, earlier);
    assert!(moved.rescheduled && moved.status == RunStatus::Queued);
    finish(&mut restarted, &moved, RunStatus::NoChanges, "done");
    let covered = occurrence(&mut restarted, &task, due);
    assert_eq!(
        restarted.store.events(&covered.id).unwrap()[0]["source_run"],
        next.id
    );
}

#[tokio::test]
async fn requeued_pull_stopped_by_preflight_leaves_the_regular_occurrence() {
    for screening_slots in [0, 2] {
        let (_root, mut engine, mut task, due) = near_pull();
        Arc::make_mut(&mut engine.config)
            .settings
            .max_preflight_concurrent = screening_slots;
        task.probe = vec!["echo \"$REVEIL_TRIGGER\" > trigger; exit 10".into()];
        let next = restart_pull(&mut engine, &task, due).await;
        let (tx, mut rx) = mpsc::channel(8);
        engine.worker_tx = tx;
        engine.dispatch().await.unwrap();
        polling::drain(&mut engine, &mut rx).await;
        assert_eq!(
            std::fs::read_to_string(task.repo.join("trigger")).unwrap(),
            "pulled_forward\n"
        );
        assert_eq!(status(&engine, &next), RunStatus::NoChanges);
        assert_eq!(
            occurrence(&mut engine, &task, due).status,
            RunStatus::Queued
        );
    }
}

#[tokio::test]
async fn requeued_pull_low_quota_skips_only_the_early_run() {
    for defer in [false, true] {
        let (_root, mut engine, mut task, due) = near_pull();
        task.usage_defer = defer;
        let next = restart_pull(&mut engine, &task, due).await;
        with_usage(&mut engine, &[&task], 10.0, due);
        engine.dispatch().await.unwrap();
        assert_eq!(status(&engine, &next), RunStatus::Skipped);
        assert!(engine.overrides.is_empty());
        assert_eq!(engine.next_due[&task.id], Some(due));
        assert_eq!(
            occurrence(&mut engine, &task, due).status,
            RunStatus::Queued
        );
    }
}

#[tokio::test]
async fn requeued_pull_rejects_next_run() {
    let (_root, mut engine, mut task, due) = near_pull();
    task.reschedule = Some(Reschedule {
        min_secs: 60,
        max_secs: 7200,
    });
    let mut next = restart_pull(&mut engine, &task, due).await;
    engine
        .reserve_slot(&mut next, &task, None, Utc::now())
        .unwrap();
    let next = working_run(&mut engine, next);
    let done = report(
        &mut engine,
        &next,
        r#"{"outcome":"success","summary":"done","next_run":{"after":"1h"}}"#,
    )
    .await;
    assert_eq!(done.status, RunStatus::Success);
    assert!(engine.overrides.is_empty());
    assert_eq!(engine.next_due[&task.id], Some(due));
    assert!(
        event_reasons(&engine, &done)
            .iter()
            .any(|why| why.contains("next_run ignored: the run was pulled forward"))
    );
}

#[tokio::test]
async fn requeued_pull_keeps_the_same_reset_mark_after_recovery() {
    let (_root, mut engine, task, due) = near_pull();
    let next = restart_pull(&mut engine, &task, due).await;
    let surplus = engine.store.pull_origin(&next.id).unwrap().unwrap();
    finish(&mut engine, &next, RunStatus::NoChanges, "done");
    let mut restarted = engine_for(engine.paths.clone(), (*engine.config).clone());
    restarted.recover().await.unwrap();
    with_usage(
        &mut restarted,
        &[&task],
        70.0,
        surplus.resets_at + TimeDelta::seconds(1),
    );
    restarted.pull_forward(Utc::now()).unwrap();
    assert!(queued(&restarted).is_empty());
    assert_eq!(restarted.pulled.len(), 1);
}

#[tokio::test]
async fn requeued_pull_requires_a_known_target_but_legacy_submissions_still_cover() {
    for submitted in [false, true] {
        let (_root, mut engine, task, due) = near_pull();
        let now = Utc::now();
        let reset = now + TimeDelta::minutes(90);
        with_usage(&mut engine, &[&task], 60.0, reset);
        let mut old = new_record(&task, &engine.paths, now, false);
        let surplus = usage::Surplus {
            key: "anthropic/5h".into(),
            remaining: 60.0,
            resets_at: reset,
        };
        engine
            .persist_event(
                &mut old,
                &usage::pull_reason(&surplus),
                RunEvent::UsagePulledForward {
                    window: &surplus.key,
                    remaining: surplus.remaining,
                    resets_at: reset,
                },
            )
            .unwrap();
        engine.reserve_slot(&mut old, &task, None, now).unwrap();
        if submitted {
            submit_prompt(&mut engine, &old).await;
            finish(&mut engine, &old, RunStatus::Success, "done");
        }
        let mut restarted = engine_for(engine.paths.clone(), (*engine.config).clone());
        restarted.recover().await.unwrap();
        assert!(queued(&restarted).is_empty());
        assert_eq!(restarted.store.pull_origin(&old.id).unwrap(), Some(surplus));
        assert_eq!(restarted.pulled.len(), 1);
        let regular = occurrence(&mut restarted, &task, due);
        if submitted {
            assert_eq!(
                restarted.store.events(&regular.id).unwrap()[0]["source_run"],
                old.id
            );
        } else {
            assert_eq!(regular.status, RunStatus::Queued);
            assert!(
                event_reasons(&restarted, &old)
                    .iter()
                    .any(|why| why.contains("original occurrence unknown"))
            );
        }
    }
}

#[tokio::test]
async fn an_early_run_that_started_omp_covers_the_next_regular_occurrence() {
    let (_root, mut engine, mut task) = fixture();
    task.model = Some("anthropic/claude-opus-5-5".into());
    let due = recurring_from(&mut task, Utc::now() + TimeDelta::hours(3), "FREQ=DAILY");
    let early = early_start(&mut engine, &task, due);
    submit_prompt(&mut engine, &early).await;

    // The early run still holds the task, so the overlap skip applies too.
    let skipped = occurrence(&mut engine, &task, due);
    assert_eq!(skipped.status, RunStatus::Skipped);
    assert_eq!(
        skipped.summary,
        Some(format!(
            "occurrence covered by early run {}, which already started omp",
            early.id
        ))
    );
    assert_eq!(
        event_reasons(&engine, &skipped),
        ["occurrence covered by an early run"]
    );
    assert_eq!(
        engine.next_due[&task.id],
        Some(due + TimeDelta::days(1)),
        "the schedule goes on"
    );
}

#[tokio::test]
async fn an_early_run_stopped_by_preflight_leaves_the_regular_occurrence_queued() {
    let (_root, mut engine, mut task) = fixture();
    task.model = Some("anthropic/claude-opus-5-5".into());
    let due = recurring_from(&mut task, Utc::now() + TimeDelta::hours(3), "FREQ=DAILY");
    let early = early_start(&mut engine, &task, due);
    engine
        .worker_event(WorkerEvent::Preflight {
            run_id: early.id.clone(),
            stop: crate::preflight::Stop::NothingToDo("nothing to update".into()),
        })
        .await
        .unwrap();

    assert_eq!(
        occurrence(&mut engine, &task, due).status,
        RunStatus::Queued
    );
}

#[tokio::test]
async fn an_early_run_covers_only_the_first_occurrence_after_it() {
    let (_root, mut engine, mut task) = fixture();
    task.model = Some("anthropic/claude-opus-5-5".into());
    let first = recurring_from(
        &mut task,
        Utc::now() + TimeDelta::minutes(30),
        "FREQ=HOURLY",
    );
    let early = early_start(&mut engine, &task, first);
    submit_prompt(&mut engine, &early).await;
    finish(&mut engine, &early, RunStatus::Success, "done");

    assert_eq!(
        occurrence(&mut engine, &task, first).status,
        RunStatus::Skipped
    );
    // The second occurrence is within the lookahead of the early run too,
    // but the first one lies between them.
    assert_eq!(
        occurrence(&mut engine, &task, first + TimeDelta::hours(1)).status,
        RunStatus::Queued
    );
}

#[tokio::test]
async fn an_early_run_older_than_the_lookahead_covers_nothing() {
    let (_root, mut engine, mut task) = fixture();
    task.model = Some("anthropic/claude-opus-5-5".into());
    let now = Utc::now();
    let due = recurring_from(&mut task, now + TimeDelta::hours(8), "FREQ=DAILY");
    // Pulled ahead of a rescheduled run three hours away, not of `due`.
    let early = early_start(&mut engine, &task, now + TimeDelta::hours(3));
    submit_prompt(&mut engine, &early).await;
    finish(&mut engine, &early, RunStatus::Success, "done");

    assert_eq!(
        occurrence(&mut engine, &task, due).status,
        RunStatus::Queued,
        "eight hours is beyond the 5h lookahead"
    );
}

#[tokio::test]
async fn a_stopping_daemon_refuses_accepted_requests_instead_of_dropping_them() {
    let root = tempfile::tempdir().unwrap();
    let socket = root.path().join("daemon.sock");
    let listener = SocketGuard::bind(&socket).unwrap();
    let (requests_tx, requests_rx) = mpsc::channel::<Incoming>(64);
    let (stop_tx, stop_rx) = oneshot::channel();
    let (query_tx, mut query_rx) = mpsc::channel(1);
    let server = tokio::spawn(serve(listener, requests_tx, query_tx, stop_rx));

    let mut clients = Vec::new();
    for (id, command) in [("doctor", Command::Doctor), ("status", Command::Status)] {
        let mut client = UnixStream::connect(&socket).await.unwrap();
        let mut frame = serde_json::to_vec(&RpcRequest {
            id: id.into(),
            command,
        })
        .unwrap();
        frame.push(b'\n');
        client.write_all(&frame).await.unwrap();
        clients.push((id, client));
    }
    tokio::time::timeout(Duration::from_secs(3), async {
        while requests_rx.is_empty() || query_rx.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    refuse_pending(&mut query_rx).await;
    stop_serving(server, stop_tx, requests_rx).await;

    for (id, client) in clients {
        let mut reply = String::new();
        BufReader::new(client).read_line(&mut reply).await.unwrap();
        let response: RpcResponse =
            serde_json::from_str(&reply).expect("a reply, not a silent close");
        assert_eq!(response.id, id);
        assert_eq!(response.error.as_deref(), Some(STOPPING));
    }
    assert!(!socket.try_exists().unwrap());
    assert!(UnixStream::connect(&socket).await.is_err());
}

#[tokio::test]
async fn the_queue_waits_while_tern_is_down_and_starts_once_it_answers() {
    let (root, mut engine, task) = fixture();
    let state = tern_state(root.path());
    std::fs::write(state.join("down"), "").unwrap();
    let run = engine.enqueue(&task, fixed_time(), true).unwrap();

    // Several rounds of the daemon's loop while Tern is down.
    for _ in 0..3 {
        engine.observe_all().await.unwrap();
        engine.dispatch().await.unwrap();
        // Nothing was prepared and nothing counts as a failed start.
        let saved = engine.record(&run.id).unwrap();
        assert_eq!(saved.status, RunStatus::Queued);
        assert_eq!(saved.worktree, None);
        assert!(engine.suspensions.is_empty());
        assert!(engine.backend_uncertain());
    }
    // The wait is announced once, not every round.
    engine.stop_notifications().await;
    assert_eq!(
        std::fs::read_to_string(state.join("notify.log")).unwrap(),
        "reveil: Tern does not answer; 1 queued run(s) wait until it does\n"
    );

    std::fs::remove_file(state.join("down")).unwrap();
    engine.observe_all().await.unwrap();
    engine.dispatch().await.unwrap();

    assert!(!engine.backend_uncertain());
    assert_eq!(engine.record(&run.id).unwrap().status, RunStatus::Starting);
    assert!(engine.workers.contains_key(&run.id));
}

#[tokio::test]
async fn the_wait_is_announced_once_when_a_tracked_run_loses_tern() {
    let (root, mut engine, task) = fixture();
    let (tracked, _calls) = finished_tern_run(&mut engine, &task, root.path(), &[]);
    let state = tern_state(root.path());
    std::fs::write(state.join("down"), "").unwrap();
    let mut other = task.clone();
    other.id = "queued".into();
    let queued = engine.enqueue(&other, fixed_time(), true).unwrap();

    // The tracked run's observation fails first and stops the dispatch.
    for _ in 0..3 {
        engine.observe_all().await.unwrap();
        engine.dispatch().await.unwrap();
        assert!(engine.backend_uncertain());
        assert_eq!(engine.record(&queued.id).unwrap().status, RunStatus::Queued);
        assert_eq!(
            engine.record(&tracked.id).unwrap().status,
            RunStatus::Working
        );
    }

    engine.stop_notifications().await;
    assert_eq!(
        std::fs::read_to_string(state.join("notify.log")).unwrap(),
        "reveil: Tern does not answer; 1 queued run(s) wait until it does\n"
    );
}

/// A finished run whose tab holds `extra_panes` besides the agent's own.
/// Returns the run and the log of the commands `tern` receives.
fn finished_tern_run(
    engine: &mut Engine,
    task: &Task,
    root: &Path,
    extra_panes: &[&str],
) -> (RunRecord, PathBuf) {
    let mut run = active_run(engine, task);
    run.target = Some(tern_tab(engine, root, &run, 1, extra_panes));
    let worktree = root.join("worktree");
    std::fs::create_dir(&worktree).unwrap();
    std::fs::write(worktree.join("human-work.txt"), "unsaved").unwrap();
    run.worktree = Some(worktree);
    run.branch = format!("omp/{}", run.id);
    engine
        .persist(&mut run, "tern run awaiting its report")
        .unwrap();
    std::fs::write(
        &run.result_path,
        r#"{"outcome":"success","summary":"done","artifacts":[]}"#,
    )
    .unwrap();
    (run, tern_state(root).join("calls.log"))
}

#[tokio::test]
async fn only_a_verified_merge_can_release_an_unchanged_pr_wait() {
    let (root, mut engine, task) = fixture();
    let (run, _) = finished_tern_run(&mut engine, &task, root.path(), &[]);
    let url = "https://github.com/example/project/pull/42";
    std::fs::write(
        &run.result_path,
        json!({"outcome":"needs_attention","summary":"review","artifacts":[url]}).to_string(),
    )
    .unwrap();
    engine.observe_all().await.unwrap();
    let pending = engine.record(&run.id).unwrap();
    assert_eq!(pending.status, RunStatus::Attention);
    let mut checks = JoinSet::new();
    engine.check_pending_prs(&mut checks).unwrap();
    assert!(checks.is_empty());
    Arc::make_mut(&mut engine.config)
        .tasks
        .get_mut(&task.id)
        .unwrap()
        .auto_clear_merged_pr = true;

    let reported = pending.finished_at.unwrap();
    let merged = json!({
        "state": "MERGED", "mergedAt": reported + TimeDelta::seconds(1), "url": url,
        "headRefName": run.branch, "baseRefName": task.base_branch, "isCrossRepository": false
    });
    let check = |value| Ok(serde_json::from_value(value).unwrap());
    for (key, value) in [
        ("state", json!("OPEN")),
        ("state", json!("CLOSED")),
        ("mergedAt", Value::Null),
        ("mergedAt", json!(reported - TimeDelta::seconds(1))),
        ("url", json!("https://github.com/other/project/pull/42")),
        ("headRefName", json!("unrelated")),
        ("baseRefName", json!("other")),
        ("isCrossRepository", json!(true)),
    ] {
        let mut mismatch = merged.clone();
        mismatch[key] = value;
        engine
            .reconcile_pr(&run.id, pending.updated_at, check(mismatch))
            .await
            .unwrap();
        assert!(!engine.record(&run.id).unwrap().released, "{key}");
    }
    engine
        .reconcile_pr(
            &run.id,
            pending.updated_at - TimeDelta::seconds(1),
            check(merged.clone()),
        )
        .await
        .unwrap();
    assert!(engine.store.blocking(&task.id, None).unwrap().is_some());

    let mut changed = pending.clone();
    changed
        .artifacts
        .push("https://github.com/example/project/issues/9".into());
    engine
        .persist(&mut changed, "another outstanding artifact")
        .unwrap();
    engine.check_pending_prs(&mut checks).unwrap();
    assert!(checks.is_empty());

    changed.artifacts.pop();
    engine.persist(&mut changed, "only the PR remains").unwrap();
    let updated_at = engine.record(&run.id).unwrap().updated_at;
    engine
        .reconcile_pr(&run.id, updated_at, check(merged))
        .await
        .unwrap();
    assert!(engine.store.blocking(&task.id, None).unwrap().is_none());
    let saved = engine.record(&run.id).unwrap();
    assert_eq!(saved.status, RunStatus::Attention);
    assert!(saved.released && !saved.tab_closed);
    assert_eq!(saved.summary, pending.summary);
}

#[tokio::test]
async fn closing_a_pr_requires_action_once_until_it_reopens_or_merges() {
    let (root, mut engine, task) = fixture();
    Arc::make_mut(&mut engine.config)
        .tasks
        .get_mut(&task.id)
        .unwrap()
        .auto_clear_merged_pr = true;
    let (run, _) = finished_tern_run(&mut engine, &task, root.path(), &[]);
    let url = "https://github.com/example/project/pull/42";
    let pending = report(
        &mut engine,
        &run,
        &json!({"outcome":"needs_attention","summary":"review","artifacts":[url]}).to_string(),
    )
    .await;
    assert_eq!(
        engine.status().unwrap()["outbox"]["pending"],
        0,
        "a passive merge wait requires no action"
    );
    let mut pr = json!({
        "url": url, "headRefName": run.branch, "baseRefName": task.base_branch,
        "isCrossRepository": false, "state": "CLOSED", "mergedAt": null
    });
    let check = |pr: &Value| Ok(serde_json::from_value(pr.clone()).unwrap());
    engine
        .reconcile_pr(
            &run.id,
            pending.updated_at - TimeDelta::seconds(1),
            check(&pr),
        )
        .await
        .unwrap();
    let mut wrong = pr.clone();
    wrong["headRefName"] = json!("another-branch");
    engine
        .reconcile_pr(&run.id, pending.updated_at, check(&wrong))
        .await
        .unwrap();
    assert_eq!(candidate_flags(&mut engine, &run).await, [true; 3]);

    engine
        .reconcile_pr(&run.id, pending.updated_at, check(&pr))
        .await
        .unwrap();
    let closed = engine.record(&run.id).unwrap();
    assert_eq!(closed.status, RunStatus::Attention);
    assert_eq!(closed.summary, pending.summary);
    assert_eq!(
        engine.store.blocking(&task.id, None).unwrap().unwrap().id,
        run.id
    );
    assert_eq!(candidate_flags(&mut engine, &run).await, [false; 3]);
    let show = engine
        .command(Command::ShowPage(crate::store::history::ShowQuery {
            run_id: run.id.clone(),
            ..Default::default()
        }))
        .await
        .unwrap();
    assert_eq!(show["run"]["pr_closed_unmerged"], true);
    let page = engine
        .command(Command::HistoryPage(crate::store::history::HistoryQuery {
            reason: Some("pr_closed".into()),
            limit: 1,
            ..Default::default()
        }))
        .await
        .unwrap();
    assert_eq!(page["runs"][0], show["run"]);
    // Cut down to fields, a run keeps what only the daemon judges of it.
    let cut = engine
        .command(Command::HistoryPage(crate::store::history::HistoryQuery {
            reason: Some("pr_closed".into()),
            fields: Some(vec![
                "id".into(),
                "pr_closed_unmerged".into(),
                "auto_clear_candidate".into(),
            ]),
            limit: 1,
            ..Default::default()
        }))
        .await
        .unwrap();
    assert_eq!(
        cut["runs"],
        json!([{"id": run.id, "pr_closed_unmerged": true, "auto_clear_candidate": false}])
    );
    assert_eq!(show["events"], json!(engine.store.events(&run.id).unwrap()));
    assert_eq!(show["next_cursor"], Value::Null);
    let state = engine
        .command(Command::RunState {
            run_id: run.id.clone(),
        })
        .await
        .unwrap();
    assert_eq!(state, show["run"]);
    engine.stop_notifications().await;

    let mut engine = engine_for(engine.paths.clone(), (*engine.config).clone());
    engine.recover().await.unwrap();
    engine
        .reconcile_pr(&run.id, closed.updated_at, check(&pr))
        .await
        .unwrap();
    assert_eq!(candidate_flags(&mut engine, &run).await, [false; 3]);
    engine.stop_notifications().await;
    let notes = std::fs::read_to_string(tern_state(root.path()).join("notify.log")).unwrap();
    assert_eq!(notes.matches("PR #42 closed without merging").count(), 1);

    pr["state"] = json!("OPEN");
    engine
        .reconcile_pr(&run.id, closed.updated_at, check(&pr))
        .await
        .unwrap();
    assert_eq!(candidate_flags(&mut engine, &run).await, [true; 3]);
    let reopened = engine.record(&run.id).unwrap();
    pr["state"] = json!("MERGED");
    pr["mergedAt"] = json!(pending.finished_at.unwrap() + TimeDelta::minutes(5));
    engine
        .reconcile_pr(&run.id, reopened.updated_at, check(&pr))
        .await
        .unwrap();
    assert!(engine.record(&run.id).unwrap().released);
}

#[tokio::test]
async fn a_successful_tern_run_keeps_its_worktree_while_a_human_pane_shares_the_tab() {
    let (root, mut engine, task) = fixture();
    let (run, calls) = finished_tern_run(&mut engine, &task, root.path(), &["102"]);

    engine.observe_all().await.unwrap();

    let saved = engine.record(&run.id).unwrap();
    assert_eq!(saved.status, RunStatus::Success);
    assert!(!saved.tab_closed);
    assert!(
        saved.cleanup.as_deref().unwrap().starts_with("skipped"),
        "{:?}",
        saved.cleanup
    );
    let worktree = saved.worktree.unwrap();
    assert_eq!(
        std::fs::read_to_string(worktree.join("human-work.txt")).unwrap(),
        "unsaved"
    );
    let calls = std::fs::read_to_string(calls).unwrap();
    assert!(!calls.contains("close"), "{calls}");
    assert!(!engine.workers.contains_key(&run.id));
}

#[tokio::test]
async fn a_successful_tern_run_alone_in_its_tab_is_closed_and_cleaned_up() {
    let (root, mut engine, task) = fixture();
    let (run, calls) = finished_tern_run(&mut engine, &task, root.path(), &[]);

    engine.observe_all().await.unwrap();

    let saved = engine.record(&run.id).unwrap();
    assert_eq!(saved.status, RunStatus::Success);
    assert!(saved.tab_closed);
    assert_eq!(saved.cleanup.as_deref(), Some("pending"));
    let calls = std::fs::read_to_string(calls).unwrap();
    assert!(calls.contains("close --window  101"), "{calls}");
}

/// A task `id` of the engine whose runs hold `resources`.
fn holding(engine: &mut Engine, task: &Task, id: &str, resources: &[&str]) -> Task {
    let mut other = task.clone();
    other.id = id.into();
    other.resources = resources.iter().map(|name| (*name).into()).collect();
    Arc::make_mut(&mut engine.config)
        .tasks
        .insert(other.id.clone(), other.clone());
    other
}

/// Give the engine `slots` execution slots and the resource `limits`.
fn limit_resources(engine: &mut Engine, slots: usize, limits: &[(&str, usize)]) {
    let settings = &mut Arc::make_mut(&mut engine.config).settings;
    settings.max_concurrent = slots;
    settings.resource_limits = limits
        .iter()
        .map(|(name, limit)| ((*name).into(), *limit))
        .collect();
}

fn status(engine: &Engine, run: &RunRecord) -> RunStatus {
    engine.record(&run.id).unwrap().status
}

/// The tasks that have a queued run, in queue order.
fn queued_tasks(engine: &Engine) -> Vec<String> {
    let runs = queued(engine);
    runs.into_iter().map(|run| run.task_id).collect()
}

#[tokio::test]
async fn a_full_resource_keeps_its_run_queued_while_later_runs_start() {
    let (_root, mut engine, task) = fixture();
    limit_resources(&mut engine, 4, &[("browser", 1)]);
    let first = holding(&mut engine, &task, "first", &["browser"]);
    let second = holding(&mut engine, &task, "second", &["browser"]);
    let mut holder = active_run(&mut engine, &first);
    let waiting = engine.enqueue(&second, fixed_time(), false).unwrap();
    let later = engine
        .enqueue(&task, fixed_time() + TimeDelta::seconds(1), false)
        .unwrap();

    // Several rounds of the daemon's loop while the resource is held.
    for _ in 0..2 {
        engine.dispatch().await.unwrap();
        let saved = engine.record(&waiting.id).unwrap();
        assert_eq!(saved.status, RunStatus::Queued);
        assert_eq!(
            saved.summary.as_deref(),
            Some("waiting for resource 'browser' (limit 1 reached)")
        );
    }
    assert_eq!(status(&engine, &later), RunStatus::Starting);
    assert_eq!(
        event_reasons(&engine, &waiting),
        ["scheduled run queued", "queued run waits for a resource"],
        "the wait is recorded once, not every round"
    );

    // An interrupted holder keeps the resource until its stop settles.
    holder.status = RunStatus::Interrupted;
    holder.awaiting_stop = true;
    engine.persist(&mut holder, "test stop sent").unwrap();
    engine.dispatch().await.unwrap();
    assert_eq!(status(&engine, &waiting), RunStatus::Queued);

    holder.awaiting_stop = false;
    engine.persist(&mut holder, "test stopped").unwrap();
    engine.dispatch().await.unwrap();
    let started = engine.record(&waiting.id).unwrap();
    assert_eq!(started.status, RunStatus::Starting);
    assert_eq!(started.summary, None);
}

#[tokio::test]
async fn a_resource_admits_runs_up_to_its_limit_manual_ones_included() {
    let (_root, mut engine, task) = fixture();
    limit_resources(&mut engine, 4, &[("db", 2)]);
    let first = holding(&mut engine, &task, "first", &["db"]);
    let second = holding(&mut engine, &task, "second", &["db"]);
    let third = holding(&mut engine, &task, "third", &["db"]);
    active_run(&mut engine, &first);
    let admitted = engine.enqueue(&second, fixed_time(), false).unwrap();
    let manual = engine.enqueue(&third, fixed_time(), true).unwrap();

    // One holder below the limit admits a run. At the limit the next run
    // waits, although two of the four execution slots are free.
    engine.dispatch().await.unwrap();
    assert_eq!(status(&engine, &admitted), RunStatus::Starting);
    assert_eq!(status(&engine, &manual), RunStatus::Queued);
    assert_eq!(engine.slots().unwrap(), 2);

    finish(&mut engine, &admitted, RunStatus::Success, "done");
    engine.dispatch().await.unwrap();
    assert_eq!(status(&engine, &manual), RunStatus::Starting);
}

#[tokio::test]
async fn a_run_needs_room_in_each_resource_and_takes_none_while_it_waits() {
    let (_root, mut engine, task) = fixture();
    limit_resources(&mut engine, 4, &[("tests", 2), ("measurement", 1)]);
    let both = ["tests", "measurement"];
    let measuring = holding(&mut engine, &task, "measuring", &both);
    let benchmark = holding(&mut engine, &task, "benchmark", &both);
    let unit = holding(&mut engine, &task, "unit", &["tests"]);
    let lint = holding(&mut engine, &task, "lint", &["tests"]);
    active_run(&mut engine, &measuring);
    let benchmark = engine.enqueue(&benchmark, fixed_time(), false).unwrap();
    let unit = engine.enqueue(&unit, fixed_time(), false).unwrap();
    let lint = engine.enqueue(&lint, fixed_time(), false).unwrap();

    engine.dispatch().await.unwrap();
    let summary = |run: &RunRecord| engine.record(&run.id).unwrap().summary;
    assert_eq!(
        summary(&benchmark).as_deref(),
        Some("waiting for resource 'measurement' (limit 1 reached)")
    );
    // The waiting benchmark took none of `tests`, so one more run fits.
    assert_eq!(status(&engine, &unit), RunStatus::Starting);
    assert_eq!(
        summary(&lint).as_deref(),
        Some("waiting for resource 'tests' (limit 2 reached)")
    );
}

#[tokio::test]
async fn work_resumed_in_its_tab_counts_against_the_resource() {
    let (_root, mut engine, task) = fixture();
    limit_resources(&mut engine, 4, &[("browser", 1)]);
    let first = holding(&mut engine, &task, "first", &["browser"]);
    let second = holding(&mut engine, &task, "second", &["browser"]);
    let third = holding(&mut engine, &task, "third", &["browser"]);
    let asking = active_run(&mut engine, &first);
    engine
        .apply_observation(&asking.id, native("blocked"))
        .await
        .unwrap();
    // A run that waits for a human holds no resource.
    let admitted = engine.enqueue(&second, fixed_time(), false).unwrap();
    engine.dispatch().await.unwrap();
    assert_eq!(status(&engine, &admitted), RunStatus::Starting);

    // The human continues in the tab: two runs hold a resource for one.
    engine
        .apply_observation(&asking.id, native("working"))
        .await
        .unwrap();
    let waiting = engine.enqueue(&third, fixed_time(), false).unwrap();
    finish(&mut engine, &admitted, RunStatus::Success, "done");
    engine.dispatch().await.unwrap();
    assert_eq!(status(&engine, &waiting), RunStatus::Queued);

    finish(&mut engine, &asking, RunStatus::Success, "done");
    engine.dispatch().await.unwrap();
    assert_eq!(status(&engine, &waiting), RunStatus::Starting);
}

#[tokio::test]
async fn resume_waits_for_room_in_the_resources_of_its_task() {
    let (_root, mut engine, task) = fixture();
    limit_resources(&mut engine, 4, &[("browser", 1)]);
    let first = holding(&mut engine, &task, "first", &["browser"]);
    let second = holding(&mut engine, &task, "second", &["browser"]);
    let mut run = active_run(&mut engine, &first);
    run.status = RunStatus::Interrupted;
    run.deadline = None;
    engine.persist(&mut run, "test interrupted").unwrap();
    let holder = active_run(&mut engine, &second);

    let error = engine.launch_resume(run.clone(), None).await.unwrap_err();
    assert!(
        format!("{error:#}").contains("resource 'browser' is at its limit of 1"),
        "{error:#}"
    );
    assert!(matches!(
        error.downcast_ref::<CommandError>().unwrap().code,
        ErrorCode::ResourceExhausted
    ));
    assert_eq!(status(&engine, &run), RunStatus::Interrupted);
    assert!(engine.workers.is_empty());

    // With room the resume goes on to its next check.
    finish(&mut engine, &holder, RunStatus::Success, "done");
    let error = engine.launch_resume(run.clone(), None).await.unwrap_err();
    assert!(
        format!("{error:#}").contains("no daemon-created worktree"),
        "{error:#}"
    );
}

#[test]
fn pull_forward_leaves_a_task_without_resource_room_for_a_later_pass() {
    let (_root, mut engine, mut task) = fixture();
    task.model = Some("anthropic/claude-opus-5-5".into());
    limit_resources(&mut engine, 4, &[("browser", 1)]);
    let held = holding(&mut engine, &task, "held", &["browser"]);
    let near = holding(&mut engine, &task, "near", &["browser"]);
    let next = holding(&mut engine, &task, "next", &["browser"]);
    let now = Utc::now();
    let reset = now + TimeDelta::minutes(90);
    with_usage(&mut engine, &[&task], 60.0, reset);
    for (pulled, hours) in [(&near, 1), (&next, 2), (&task, 3)] {
        engine
            .next_due
            .insert(pulled.id.clone(), Some(now + TimeDelta::hours(hours)));
    }

    // While a run holds the resource, only the task that needs none is early.
    let holder = active_run(&mut engine, &held);
    engine.pull_forward(now).unwrap();
    assert_eq!(queued_tasks(&engine), ["review"]);

    // The nearer task takes the freed resource in the same pass.
    finish(&mut engine, &holder, RunStatus::Success, "done");
    engine.pull_forward(now).unwrap();
    assert_eq!(queued_tasks(&engine), ["review", "near"]);
    // Its queued run counts as holding the resource.
    engine.pull_forward(now).unwrap();
    assert_eq!(queued_tasks(&engine), ["review", "near"]);

    let mut early = queued(&engine).remove(1);
    early.status = RunStatus::NoChanges;
    early.released = true;
    early.finished_at = Some(now);
    engine.persist(&mut early, "test run finished").unwrap();
    engine.pull_forward(now).unwrap();
    assert_eq!(queued_tasks(&engine), ["review", "next"]);
}

fn queued_at(seconds: i64) -> DateTime<Utc> {
    fixed_time() + TimeDelta::seconds(seconds)
}

/// `run` as the reply to `status` shows it.
fn status_run<'a>(status: &'a Value, run: &RunRecord) -> &'a Value {
    status["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == run.id.as_str())
        .expect("status lists the run")
}

/// The kinds of what keeps the queued `run` from starting, as `status`
/// orders them.
fn wait_kinds(status: &Value, run: &RunRecord) -> Vec<String> {
    status_run(status, run)["waiting"]
        .as_array()
        .expect("a queued run says what it waits for")
        .iter()
        .map(|wait| wait["kind"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn status_says_what_each_queued_run_waits_for_and_dispatch_agrees() {
    let (_root, mut engine, task) = fixture();
    limit_resources(&mut engine, 2, &[("browser", 1), ("db", 2)]);
    let first = holding(&mut engine, &task, "first", &["browser"]);
    let second = holding(&mut engine, &task, "second", &["browser", "db"]);
    let third = holding(&mut engine, &task, "third", &[]);
    let holder = active_run(&mut engine, &first);
    let blocked = engine.enqueue(&second, queued_at(1), false).unwrap();
    let next = engine.enqueue(&task, queued_at(2), false).unwrap();
    let behind = engine.enqueue(&third, queued_at(3), false).unwrap();

    let status = engine.status().unwrap();
    assert_eq!(status["occupied_slots"], 1);
    assert_eq!(status["max_concurrent"], 2);
    // The waiting run took none of `db`.
    assert_eq!(
        status["resources"],
        json!([
            {"name": "browser", "limit": 1, "held": 1,
             "holders": [{"run": holder.id, "task": "first"}],
             "waiting": [{"run": blocked.id, "task": "second"}]},
            {"name": "db", "limit": 2, "held": 0, "holders": [], "waiting": []},
        ])
    );
    let active = status_run(&status, &holder);
    assert_eq!(active["holds_slot"], true);
    assert!(active.get("waiting").is_none(), "only queued runs wait");
    assert_eq!(status_run(&status, &blocked)["holds_slot"], false);
    assert_eq!(
        status_run(&status, &blocked)["waiting"],
        json!([{
            "kind": "resource", "resource": "browser",
            "reason": "resource 'browser' is at its limit of 1",
            "blockers": [holder.id],
        }])
    );
    assert_eq!(status_run(&status, &next)["waiting"], json!([]));
    // The free slot goes to the run ahead, which holds nothing yet.
    assert_eq!(
        status_run(&status, &behind)["waiting"],
        json!([{
            "kind": "global",
            "reason": "runs ahead in the queue take the free execution slots (limit 2)",
            "blockers": [holder.id, next.id],
        }])
    );

    engine.dispatch().await.unwrap();
    assert_eq!(self::status(&engine, &blocked), RunStatus::Queued);
    assert_eq!(self::status(&engine, &next), RunStatus::Starting);
    assert_eq!(self::status(&engine, &behind), RunStatus::Queued);
    let status = engine.status().unwrap();
    assert_eq!(status["occupied_slots"], 2);
    assert_eq!(status_run(&status, &next)["holds_slot"], true);
    assert_eq!(wait_kinds(&status, &blocked), ["global", "resource"]);
    assert_eq!(
        status_run(&status, &behind)["waiting"][0]["reason"],
        "all 2 execution slots are in use"
    );
}

#[test]
fn status_names_every_gate_and_the_runs_dispatch_will_not_start() {
    let (_root, mut engine, task) = fixture();
    limit_resources(&mut engine, 1, &[]);
    let other = holding(&mut engine, &task, "other", &[]);
    let gone = holding(&mut engine, &task, "gone", &[]);
    let first = engine.enqueue(&task, queued_at(0), false).unwrap();
    let second = engine.enqueue(&other, queued_at(1), false).unwrap();
    let disabled = engine.enqueue(&gone, queued_at(2), false).unwrap();
    Arc::make_mut(&mut engine.config)
        .tasks
        .get_mut("gone")
        .unwrap()
        .enabled = false;
    engine.config_error = Some("unknown key `tsaks`".into());
    engine.suspensions.push(Suspension {
        scope: Scope::Global,
        key: String::new(),
        failures: 3,
        reason: "3 runs failed to start".into(),
        since: fixed_time(),
    });
    engine.observation_failed = true;

    let status = engine.status().unwrap();
    assert_eq!(status["resources"], json!([]));
    assert_eq!(wait_kinds(&status, &first), ["config", "paused", "tern"]);
    let reasons = status_run(&status, &first)["waiting"].to_string();
    assert!(reasons.contains("unknown key `tsaks`"), "{reasons}");
    assert!(reasons.contains("3 runs failed to start"), "{reasons}");
    // Once the gates lift, the first run takes the only slot.
    assert_eq!(
        wait_kinds(&status, &second),
        ["config", "paused", "tern", "global"]
    );
    assert_eq!(
        status_run(&status, &second)["waiting"][3]["blockers"],
        json!([first.id])
    );
    assert_eq!(
        wait_kinds(&status, &disabled),
        ["config", "paused", "tern", "global", "task"]
    );

    engine.config_error = None;
    engine.suspensions.clear();
    engine.observation_failed = false;
    let status = engine.status().unwrap();
    assert!(wait_kinds(&status, &first).is_empty());
    assert_eq!(wait_kinds(&status, &second), ["global"]);
    assert_eq!(wait_kinds(&status, &disabled), ["global", "task"]);
}

#[test]
fn status_counts_work_beyond_a_limit_and_names_the_run_that_took_the_task_lock() {
    let (_root, mut engine, task) = fixture();
    limit_resources(&mut engine, 4, &[("browser", 1)]);
    let first = holding(&mut engine, &task, "first", &["browser"]);
    let second = holding(&mut engine, &task, "second", &["browser"]);
    // A human continued the second run in its tab while the first held
    // the resource.
    let one = active_run(&mut engine, &first);
    let two = active_run(&mut engine, &second);
    let waiting = engine.enqueue(&task, queued_at(1), false).unwrap();
    // Another run of the queued run's task went back to work meanwhile.
    let mut resumed = new_record(&task, &engine.paths, fixed_time(), true);
    resumed.status = RunStatus::Working;
    engine.persist(&mut resumed, "test native resume").unwrap();

    let status = engine.status().unwrap();
    assert_eq!(status["occupied_slots"], 3);
    assert_eq!(
        status["resources"],
        json!([{
            "name": "browser", "limit": 1, "held": 2,
            "holders": [
                {"run": one.id, "task": "first"},
                {"run": two.id, "task": "second"},
            ],
            "waiting": [],
        }])
    );
    assert_eq!(wait_kinds(&status, &waiting), ["task_lock"]);
    assert_eq!(
        status_run(&status, &waiting)["waiting"][0]["blockers"],
        json!([resumed.id])
    );
}

#[tokio::test]
async fn status_says_low_usage_will_defer_a_scheduled_run_but_not_a_manual_one() {
    let (_root, mut engine, mut task) = fixture();
    task.model = Some("anthropic/claude-opus-5-5".into());
    let mut by_hand = task.clone();
    by_hand.id = "by-hand".into();
    with_usage(
        &mut engine,
        &[&task, &by_hand],
        10.0,
        Utc::now() + TimeDelta::hours(1),
    );
    Arc::make_mut(&mut engine.config).settings.max_concurrent = 1;
    let scheduled = engine.enqueue(&task, queued_at(0), false).unwrap();
    let manual = engine.enqueue(&by_hand, queued_at(1), true).unwrap();

    let status = engine.status().unwrap();
    assert_eq!(wait_kinds(&status, &scheduled), ["usage"]);
    let reason = &status_run(&status, &scheduled)["waiting"][0]["reason"];
    assert!(
        reason
            .as_str()
            .unwrap()
            .contains("anthropic/5h 10% left < 15%"),
        "{reason}"
    );
    // The deferred run leaves the only slot to the run behind it.
    assert!(wait_kinds(&status, &manual).is_empty());

    engine.dispatch().await.unwrap();
    assert_eq!(self::status(&engine, &scheduled), RunStatus::Skipped);
    assert_eq!(self::status(&engine, &manual), RunStatus::Starting);
}

/// `auto_clear_candidate` of `run` in the replies to `status`, `history`
/// and `show`.
async fn candidate_flags(engine: &mut Engine, run: &RunRecord) -> [Value; 3] {
    let status = engine.command(Command::Status).await.unwrap();
    let history = engine
        .command(Command::History {
            task_id: None,
            limit: 10,
        })
        .await
        .unwrap();
    let show = engine
        .command(Command::ShowPage(crate::store::history::ShowQuery {
            run_id: run.id.clone(),
            ..Default::default()
        }))
        .await
        .unwrap();
    assert_eq!(show["run"]["task_id"], run.task_id.as_str());
    let row = |rows: &Value| {
        let rows = rows.as_array().unwrap();
        let row = rows.iter().find(|row| row["id"] == run.id.as_str());
        row.expect("the reply lists the run")["auto_clear_candidate"].clone()
    };
    [
        row(&status["runs"]),
        row(&history),
        show["run"]["auto_clear_candidate"].clone(),
    ]
}

#[tokio::test]
async fn replies_flag_only_a_run_whose_merged_pull_request_would_release_it() {
    let (root, mut engine, task) = fixture();
    let (run, _) = finished_tern_run(&mut engine, &task, root.path(), &[]);
    let url = "https://github.com/example/project/pull/42";
    std::fs::write(
        &run.result_path,
        json!({"outcome":"needs_attention","summary":"review","artifacts":[url]}).to_string(),
    )
    .unwrap();
    engine.observe_all().await.unwrap();
    let pending = engine.record(&run.id).unwrap();
    assert_eq!(pending.status, RunStatus::Attention);
    assert_eq!(
        candidate_flags(&mut engine, &run).await,
        [false; 3],
        "the task does not ask for it"
    );

    Arc::make_mut(&mut engine.config)
        .tasks
        .get_mut(&task.id)
        .unwrap()
        .auto_clear_merged_pr = true;
    assert_eq!(candidate_flags(&mut engine, &run).await, [true; 3]);

    engine.config_error = Some("rejected".into());
    assert_eq!(
        candidate_flags(&mut engine, &run).await,
        [false; 3],
        "nothing is released while the configuration is rejected"
    );
    engine.config_error = None;

    let mut changed = pending.clone();
    changed
        .artifacts
        .push("https://github.com/example/project/issues/9".into());
    engine
        .persist(&mut changed, "another outstanding artifact")
        .unwrap();
    assert_eq!(candidate_flags(&mut engine, &run).await, [false; 3]);

    changed.artifacts.pop();
    engine.persist(&mut changed, "only the PR remains").unwrap();
    assert_eq!(candidate_flags(&mut engine, &run).await, [true; 3]);

    changed.released = true;
    engine.persist(&mut changed, "cleared by hand").unwrap();
    assert_eq!(
        candidate_flags(&mut engine, &run).await,
        [false; 3],
        "a released run waits for nothing"
    );
}
