use super::*;
use std::fs;

const PR: &str = "https://github.com/example/project/pull/42";

struct World {
    root: tempfile::TempDir,
    engine: Engine,
    task: Task,
    events: mpsc::Receiver<WorkerEvent>,
}

impl World {
    fn new() -> Self {
        let (root, mut engine, task) = fixture();
        let (sender, events) = mpsc::channel(8);
        engine.worker_tx = sender;
        // These fixtures have no remote or user hooks. A real linked checkout
        // exercises Git's registration checks; only the removal CLI is faked.
        Arc::make_mut(&mut engine.config).tasks.clear();
        let git = root.path().join("git-test");
        executable(
            &git,
            r#"#!/bin/sh
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
unset GIT_DIR GIT_COMMON_DIR GIT_WORK_TREE GIT_INDEX_FILE
exec git -c core.hooksPath=/dev/null -c commit.gpgsign=false "$@"
"#,
        );
        let wt = root.path().join("wt-test");
        executable(
            &wt,
            r#"#!/bin/sh
[ "$#" = 6 ] && [ "$1 $2 $3 $4 $5" = 'remove --foreground --format json --' ] || exit 2
case "$6" in "${PWD%/*}"/cleanup-*) ;; *) exit 3 ;; esac
[ -f "$6/.git" ] || exit 4
printf '%s\n' "$6" >>"${PWD%/*}/remove-calls"
[ ! -e "${PWD%/*}/refuse-remove" ] || exit 5
rm -rf "$6"
printf '[{"branch_outcome":"retained_unmerged"}]\n'
"#,
        );
        engine.tools.git = git;
        engine.tools.wt = wt;
        let world = Self {
            root,
            engine,
            task,
            events,
        };
        world.git(
            &world.task.repo,
            &["init", "--template=", "-q", "-b", "main"],
        );
        fs::write(world.task.repo.join("file"), "base\n").unwrap();
        fs::write(world.task.repo.join(".gitignore"), ".env\nprivate/\n").unwrap();
        world.git(&world.task.repo, &["add", "file", ".gitignore"]);
        world.git(
            &world.task.repo,
            &[
                "-c",
                "user.name=CI",
                "-c",
                "user.email=ci@example.org",
                "commit",
                "-qm",
                "base",
            ],
        );
        world
    }

    fn git(&self, dir: &Path, args: &[&str]) {
        let output = std::process::Command::new(&self.engine.tools.git)
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn completed(&mut self, suffix: &str) -> RunRecord {
        let mut run = new_record(&self.task, &self.engine.paths, fixed_time(), true);
        run.branch = format!("omp/cleanup-{suffix}");
        let path = self.root.path().join(format!("cleanup-{suffix}"));
        self.git(
            &run.repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                &run.branch,
                "--",
                path.to_str().unwrap(),
            ],
        );
        run.worktree = Some(path);
        run.artifacts = vec![PR.into(), "test.log".into()];
        run.status = RunStatus::Success;
        run.released = true;
        run.finished_at = Some(fixed_time());
        self.engine
            .persist(&mut run, "run worktree created")
            .unwrap();
        self.engine.store.remember_cleanup_worktree(&run).unwrap();
        run
    }

    fn removed_calls(&self) -> PathBuf {
        self.root.path().join("remove-calls")
    }

    async fn finish_attempt(&mut self) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let event = self.events.recv().await.unwrap();
                let finished = matches!(event, WorkerEvent::Cleaned { .. });
                self.engine.worker_event(event).await.unwrap();
                if finished {
                    break;
                }
            }
        })
        .await
        .expect("cleanup worker did not report");
    }
}

#[tokio::test]
async fn a_launch_that_starts_over_leaves_no_worktree() {
    let mut world = World::new();
    let mut run = world.completed("orphaned");
    run.status = RunStatus::Starting;
    run.released = false;
    run.artifacts.clear();
    run.finished_at = None;
    world.engine.persist(&mut run, "worktree ready").unwrap();
    let path = run.worktree.clone().unwrap();
    world.engine.recover().await.unwrap();
    world.finish_attempt().await;
    let closed = world.engine.record(&run.id).unwrap();
    assert_eq!(closed.status, RunStatus::Cancelled);
    assert!(!path.exists(), "{:?}", closed.cleanup);
}

fn executable(path: &Path, source: &str) {
    fs::write(path, source).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

#[tokio::test]
async fn a_failed_removal_can_be_retried_after_restart_but_not_while_pending() {
    let mut world = World::new();
    let mut run = world.completed("run");
    let path = run.worktree.clone().unwrap();
    let refusal = world.root.path().join("refuse-remove");
    fs::write(&refusal, "").unwrap();
    world.engine.start_cleanup(&mut run).unwrap();
    world.finish_attempt().await;
    let failed = world.engine.store.cleanup_inspect(&run.id).unwrap();
    assert_eq!(failed["retryable"], true);
    assert!(
        failed["reason"]
            .as_str()
            .unwrap()
            .contains("wt remove failed")
    );
    assert!(path.is_dir());

    // A restart leaves an interrupted attempt available for explicit retry,
    // but it must not launch another wt process for a stale pending row.
    run.cleanup = Some("pending".into());
    world
        .engine
        .persist(&mut run, "next cleanup in flight")
        .unwrap();
    let tools = world.engine.tools.clone();
    let worker_tx = world.engine.worker_tx.clone();
    world.engine = engine_for(world.engine.paths.clone(), (*world.engine.config).clone());
    world.engine.tools = tools;
    world.engine.worker_tx = worker_tx;
    world.engine.recover().await.unwrap();
    let reader = Store::open_readonly(&world.engine.paths.database).unwrap();
    let listed = reader.cleanup_list().unwrap();
    let row = &listed[0];
    assert_eq!(row["id"], run.id);
    assert_eq!(row["worktree"], json!(run.worktree));
    assert_eq!(row["status"], "success");
    assert_eq!(row["pull_requests"], json!([PR]));
    assert_eq!(row["artifacts"], json!([PR, "test.log"]));
    assert!(row["age_seconds"].as_u64().is_some());
    assert!(row["cleanup"].as_str().unwrap().starts_with("interrupted:"));
    assert_eq!(row["retryable"], true);
    assert_eq!(
        reader.cleanup_inspect(&run.id).unwrap()["cleanup"],
        row["cleanup"]
    );
    assert_eq!(
        fs::read_to_string(world.removed_calls())
            .unwrap()
            .lines()
            .count(),
        1
    );

    fs::remove_file(refusal).unwrap();
    let accepted = world.engine.retry_cleanup(&run.id).await.unwrap();
    assert_eq!(accepted, json!({"id": run.id, "cleanup": "pending"}));
    let duplicate = world.engine.retry_cleanup(&run.id).await.unwrap_err();
    assert!(
        duplicate.to_string().contains("already pending"),
        "{duplicate:#}"
    );
    world.finish_attempt().await;
    assert_eq!(reader.cleanup_list().unwrap(), json!([]));
    let inspected = reader.cleanup_inspect(&run.id).unwrap();
    assert_eq!(inspected["retryable"], false);
    assert_eq!(
        inspected["cleanup"],
        "worktree removed; branch retained_unmerged"
    );
    assert!(!run.worktree.as_ref().unwrap().exists());
}

#[tokio::test]
async fn a_missing_checkout_never_turns_into_branch_only_removal() {
    let mut world = World::new();
    let mut run = world.completed("gone");
    let path = run.worktree.as_ref().unwrap();
    fs::rename(path, path.with_extension("parked")).unwrap();
    run.cleanup = Some("pending".into());
    world
        .engine
        .persist(&mut run, "interrupted attempt")
        .unwrap();
    world.engine.recover_cleanup().unwrap();
    let row = world.engine.store.cleanup_list().unwrap()[0].clone();
    assert_eq!(row["retryable"], false);
    assert!(row["reason"].as_str().unwrap().contains("no longer exists"));
    assert!(world.engine.retry_cleanup(&run.id).await.is_err());
    assert!(!world.removed_calls().exists());
}

#[tokio::test]
async fn a_live_process_lease_blocks_a_retry_of_interrupted_cleanup() {
    let mut world = World::new();
    let mut run = world.completed("leased");
    run.cleanup = Some("pending".into());
    world.engine.persist(&mut run, "cleanup in flight").unwrap();
    let directory = world.engine.paths.run_dir(&run.id);
    fs::create_dir_all(&directory).unwrap();
    let previous = File::create(directory.join("cleanup.lock")).unwrap();
    previous.try_lock_exclusive().unwrap();
    world.engine.recover_cleanup().unwrap();
    let error = world.engine.retry_cleanup(&run.id).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("previous cleanup may still be running"),
        "{error:#}"
    );
    assert!(!world.removed_calls().exists());
}

#[tokio::test]
async fn dirty_active_and_resumable_worktrees_stay_in_place() {
    let mut world = World::new();
    let mut run = world.completed("dirty");
    let path = run.worktree.clone().unwrap();
    fs::write(path.join("scratch.txt"), "unsaved").unwrap();
    let error = world.engine.retry_cleanup(&run.id).await.unwrap_err();
    assert!(
        error.to_string().contains("uncommitted or untracked"),
        "{error:#}"
    );
    fs::remove_file(path.join("scratch.txt")).unwrap();

    run.status = RunStatus::Working;
    world.engine.persist(&mut run, "working").unwrap();
    let error = world.engine.retry_cleanup(&run.id).await.unwrap_err();
    assert!(error.to_string().contains("still active"), "{error:#}");
    assert_eq!(world.engine.store.cleanup_list().unwrap(), json!([]));

    run.status = RunStatus::Failed;
    run.tab_closed = true;
    run.native_session = Some(NativeSession {
        source: "reveil:omp".into(),
        agent: "omp".into(),
        kind: "path".into(),
        value: path.join("saved.jsonl").display().to_string(),
    });
    world
        .engine
        .persist(&mut run, "task released but session retained")
        .unwrap();
    let row = world.engine.store.cleanup_list().unwrap()[0].clone();
    assert_eq!(row["retryable"], false);
    let error = world.engine.retry_cleanup(&run.id).await.unwrap_err();
    assert!(error.to_string().contains("resumable"), "{error:#}");
    assert!(path.is_dir());
    assert!(!world.removed_calls().exists());
}

#[tokio::test]
async fn retry_preserves_ignored_files_at_admission_and_before_removal() {
    let mut world = World::new();
    let run = world.completed("ignored");
    let path = run.worktree.as_ref().unwrap();
    let env = path.join(".env");
    fs::write(&env, "local settings").unwrap();
    world.git(path, &["check-ignore", "-q", "--", ".env"]);

    let error = world.engine.retry_cleanup(&run.id).await.unwrap_err();
    assert!(error.to_string().contains("ignored"), "{error:#}");
    assert_eq!(fs::read_to_string(&env).unwrap(), "local settings");
    assert!(!world.removed_calls().exists());

    // After admission the worker waits for daemon authorization. A user
    // can add files in that interval, even inside an ignored directory.
    fs::remove_file(env).unwrap();
    world.engine.retry_cleanup(&run.id).await.unwrap();
    fs::create_dir(path.join("private")).unwrap();
    let notes = path.join("private/notes");
    fs::write(&notes, "keep these notes").unwrap();
    world.git(path, &["check-ignore", "-q", "--", "private/notes"]);
    world.finish_attempt().await;
    let row = world.engine.store.cleanup_inspect(&run.id).unwrap();
    assert!(row["reason"].as_str().unwrap().contains("ignored"), "{row}");
    assert_eq!(fs::read_to_string(notes).unwrap(), "keep these notes");
    assert!(!world.removed_calls().exists());
}

#[tokio::test]
async fn mismatched_repo_branch_and_checkout_identity_are_refused() {
    let mut world = World::new();
    let mut run = world.completed("foreign");
    let path = run.worktree.clone().unwrap();
    let repo = run.repo.clone();
    let unrelated = world.root.path().join("unrelated");
    fs::create_dir(&unrelated).unwrap();
    world.git(&unrelated, &["init", "--template=", "-q", "-b", "main"]);
    run.repo = unrelated;
    world.engine.persist(&mut run, "foreign repo").unwrap();
    world.engine.store.remember_cleanup_worktree(&run).unwrap();
    let error = world.engine.retry_cleanup(&run.id).await.unwrap_err();
    assert!(
        error.to_string().contains("repository does not match"),
        "{error:#}"
    );

    run.repo = repo;
    world.engine.persist(&mut run, "restore repo").unwrap();
    world.engine.store.remember_cleanup_worktree(&run).unwrap();
    world.git(&path, &["switch", "--detach", "-q", "HEAD"]);
    let error = world.engine.retry_cleanup(&run.id).await.unwrap_err();
    assert!(error.to_string().contains("detached"), "{error:#}");
    world.git(&path, &["switch", "-q", &run.branch]);

    // Even if a copied Git pointer resolves to the old registration, the
    // directory in its place is not the run's original checkout.
    let parked = path.with_extension("parked");
    fs::rename(&path, &parked).unwrap();
    fs::create_dir(&path).unwrap();
    fs::copy(parked.join(".git"), path.join(".git")).unwrap();
    fs::copy(parked.join("file"), path.join("file")).unwrap();
    let error = world.engine.retry_cleanup(&run.id).await.unwrap_err();
    assert!(error.to_string().contains("replaced"), "{error:#}");
    assert!(path.is_dir() && parked.is_dir());
    assert!(!world.removed_calls().exists());
}

#[tokio::test]
async fn another_runs_aliased_worktree_path_blocks_removal() {
    let mut world = World::new();
    let run = world.completed("alias");
    let alias = world.root.path().join("alias");
    std::os::unix::fs::symlink(run.worktree.as_ref().unwrap(), &alias).unwrap();
    let mut other = new_record(&world.task, &world.engine.paths, fixed_time(), true);
    other.status = RunStatus::Working;
    other.branch = "omp/other".into();
    other.worktree = Some(alias);
    world
        .engine
        .persist(&mut other, "working in aliased checkout")
        .unwrap();
    let error = world.engine.retry_cleanup(&run.id).await.unwrap_err();
    assert!(error.to_string().contains(&other.id), "{error:#}");
    assert!(!world.removed_calls().exists());
}

#[tokio::test]
async fn a_retained_tab_must_be_idle_owned_and_unshared_before_retry() {
    let mut world = World::new();
    let mut run = world.completed("tab");
    let state = tern_state(world.root.path());
    run.native_session = Some(NativeSession {
        source: "reveil:omp".into(),
        agent: "omp".into(),
        kind: "path".into(),
        value: world
            .engine
            .paths
            .run_dir(&run.id)
            .join("saved.jsonl")
            .display()
            .to_string(),
    });
    run.prompt_submitted = true;
    run.target = Some(tern_tab(
        &world.engine,
        world.root.path(),
        &run,
        1,
        &["102"],
    ));
    run.cleanup = Some("skipped: run tab retained".into());
    world
        .engine
        .persist(&mut run, "completed with shared Tern tab")
        .unwrap();
    assert_eq!(
        world.engine.store.cleanup_inspect(&run.id).unwrap()["retryable"],
        true
    );
    let error = world.engine.retry_cleanup(&run.id).await.unwrap_err();
    assert!(
        format!("{error:#}").contains("pane reveil did not start"),
        "{error:#}"
    );
    assert!(!state.join("closed/101").exists());
    assert!(!world.removed_calls().exists());

    fs::remove_dir_all(state.join("panes/102")).unwrap();
    let state_path = run.target.as_ref().unwrap().launch_dir.join("state.json");
    let idle = fs::read_to_string(&state_path).unwrap();
    let mut active: Value = serde_json::from_str(&idle).unwrap();
    active["phase"] = json!("working");
    fs::write(&state_path, active.to_string()).unwrap();
    let error = world.engine.retry_cleanup(&run.id).await.unwrap_err();
    assert!(format!("{error:#}").contains("not idle"), "{error:#}");
    assert!(!state.join("closed/101").exists());
    assert!(!world.removed_calls().exists());

    fs::write(state_path, idle).unwrap();
    world.engine.retry_cleanup(&run.id).await.unwrap();
    assert!(state.join("closed/101").exists());
    assert!(world.engine.record(&run.id).unwrap().tab_closed);

    // A human reopened the same conversation after the close. The worker
    // must recheck before mutating the checkout, even after retry acceptance.
    let reopened = state.join("panes/103");
    fs::create_dir(&reopened).unwrap();
    fs::write(reopened.join("argv"), "omp\n").unwrap();
    fs::write(
        reopened.join("session-file"),
        &run.native_session.as_ref().unwrap().value,
    )
    .unwrap();
    world.finish_attempt().await;
    let failed = world.engine.store.cleanup_inspect(&run.id).unwrap();
    assert!(
        failed["cleanup"]
            .as_str()
            .unwrap()
            .contains("open in Tern pane 103")
    );
    assert!(!world.removed_calls().exists());

    fs::remove_dir_all(reopened).unwrap();
    world.engine.retry_cleanup(&run.id).await.unwrap();
    world.finish_attempt().await;
    assert!(!run.worktree.unwrap().exists());
}

#[tokio::test]
async fn a_missing_pane_is_not_proof_that_its_worktree_is_unused() {
    let mut world = World::new();
    let mut run = world.completed("unconfirmed");
    run.native_session = Some(NativeSession {
        source: "reveil:omp".into(),
        agent: "omp".into(),
        kind: "path".into(),
        value: "saved.jsonl".into(),
    });
    run.prompt_submitted = true;
    run.target = Some(tern_tab(
        &world.engine,
        world.root.path(),
        &run,
        1,
        &["102"],
    ));
    fs::remove_dir_all(tern_state(world.root.path()).join("panes/101")).unwrap();
    world
        .engine
        .persist(&mut run, "completed with a now missing pane")
        .unwrap();
    world.engine.observe_all().await.unwrap();
    assert!(world.engine.record(&run.id).unwrap().tab_closed);
    let error = world.engine.retry_cleanup(&run.id).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("could not be verified as safely closed"),
        "{error:#}"
    );
    assert!(!world.removed_calls().exists());
}
