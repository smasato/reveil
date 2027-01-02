//! reveil's Tern backend against a stand-in `tern` (`tests/tern/fake-tern.sh`)
//! whose panes really run their command: the real launch guard, then a
//! stand-in omp (`tests/tern/fake-omp.sh`).

use reveil::launch;
use reveil::model::{
    Approval, ModelSettings, NativeSession, Observation, RunRecord, RunStatus, Task, TernTarget,
};
use reveil::tern::{Programs, Tern};
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const FAKES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/tern");

struct World {
    root: tempfile::TempDir,
    tern: Tern,
}

impl World {
    fn new() -> World {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("tern");
        std::fs::create_dir_all(state.join("panes")).unwrap();
        std::fs::create_dir(root.path().join("work")).unwrap();
        // `tern` gets its state directory from this wrapper, not from the
        // test process's environment, which every test shares.
        let wrapper = root.path().join("tern.sh");
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\nFAKE_TERN='{}' exec '{FAKES}/fake-tern.sh' \"$@\"\n",
                state.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let notes = root.path().join("notes.sh");
        std::fs::write(
            &notes,
            format!(
                "#!/bin/sh\nfor last; do :; done\necho \"$last\" >> '{}'\n",
                root.path().join("notes.log").display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&notes, std::fs::Permissions::from_mode(0o755)).unwrap();
        let programs = Programs {
            tern: wrapper,
            reveil: env!("CARGO_BIN_EXE_reveil").into(),
            shell: vec!["/bin/sh".into(), "-c".into()],
            omp: format!("{FAKES}/fake-omp.sh"),
            osascript: notes,
        };
        let tern = Tern::with_programs(
            programs,
            "reveil",
            &root.path().join("runs"),
            Duration::from_secs(2),
        );
        World { root, tern }
    }

    fn state(&self) -> PathBuf {
        self.root.path().join("tern")
    }

    fn work(&self) -> PathBuf {
        self.root.path().join("work")
    }

    fn overlay(&self) -> PathBuf {
        self.root.path().join("omp.yml")
    }

    fn extension(&self) -> PathBuf {
        self.root.path().join("reveil-launch.ts")
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.state().join(name)).unwrap_or_default()
    }

    /// The commands `tern` received whose name is `command`.
    fn calls(&self, command: &str) -> Vec<String> {
        self.read("calls.log")
            .lines()
            .filter(|line| line.split(' ').next() == Some(command))
            .map(str::to_string)
            .collect()
    }

    /// What reveil sent to panes, as `KIND TEXT`, in order.
    fn sent(&self) -> Vec<String> {
        self.calls("send")
            .iter()
            .map(|call| call.splitn(5, ' ').last().unwrap().to_owned())
            .collect()
    }

    fn fake(&self, args: &[&str]) -> String {
        let output = Command::new(self.root.path().join("tern.sh"))
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    /// Run the last new pane's saved command exactly as Tern would, but late.
    async fn assert_late_start_refused(&self, target: &TernTarget) {
        let id = self.read("next");
        let pane = self.state().join("panes").join(id.trim());
        let cwd = std::fs::read_to_string(pane.join("cwd")).unwrap();
        let argv = std::fs::read_to_string(pane.join("argv")).unwrap();
        assert_eq!(argv.lines().nth(2), target.launch_dir.to_str());
        assert!(!target.launch_dir.join("permit.json").exists());
        let mut words = argv.lines();
        let mut child = tokio::process::Command::new(words.next().unwrap())
            .args(words)
            .current_dir(cwd.strip_suffix('\n').unwrap())
            .env("TERN_PANE", id.trim())
            .env("FAKE_TERN", self.state())
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let status = match tokio::time::timeout(Duration::from_secs(3), child.wait()).await {
            Ok(status) => status.unwrap(),
            Err(_) => {
                child.kill().await.unwrap();
                panic!("the delayed launch did not exit");
            }
        };
        assert_eq!(status.code(), Some(launch::REFUSED));
        assert!(!target.launch_dir.join("consumed.json").exists());
        assert_eq!(launch::started(&target.launch_dir).unwrap(), None);
        assert!(!pane.join("prompts").exists());
        assert!(self.sent().is_empty());
    }

    /// The prompt the stand-in omp last took from its extension inbox.
    fn delivered(&self, target: &TernTarget) -> String {
        self.read(&format!("panes/{}/prompts", self.pane(target)))
    }

    /// The pane the launch of `target` runs in.
    fn pane(&self, target: &TernTarget) -> String {
        reveil::launch::started(&target.launch_dir)
            .unwrap()
            .unwrap()
            .tern_pane
            .unwrap()
    }

    fn steer(&self, target: &TernTarget, file: &str) {
        std::fs::write(
            self.state()
                .join("panes")
                .join(self.pane(target))
                .join(file),
            "",
        )
        .unwrap();
    }

    /// Start a fresh agent for `run` and return its target and conversation.
    async fn start(&self, run: &RunRecord) -> (TernTarget, NativeSession) {
        self.start_with_settings(run, None).await
    }

    async fn start_with_settings(
        &self,
        run: &RunRecord,
        settings: Option<&ModelSettings>,
    ) -> (TernTarget, NativeSession) {
        let target = self.tern.create_tab(run).unwrap();
        let agent = self
            .tern
            .start_agent(
                &target,
                &task(),
                &self.work(),
                &self.overlay(),
                &self.extension(),
                settings,
            )
            .await
            .unwrap();
        (target, agent.native_session.unwrap())
    }

    async fn status(&self, target: &TernTarget, expected: Option<&NativeSession>) -> String {
        match self.tern.observe(target, expected).await.unwrap() {
            Observation::Live(agent) => agent.status,
            Observation::Exited => "exited".into(),
            Observation::Gone => "gone".into(),
            Observation::IdentityChanged => "identity changed".into(),
        }
    }

    /// Poll until the agent of `target` has `status`: the stand-in omp
    /// reacts to input and steering within a few polls.
    async fn reaches(&self, target: &TernTarget, expected: Option<&NativeSession>, status: &str) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let seen = self.status(target, expected).await;
            if seen == status {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "agent is {seen}, never {status}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

impl Drop for World {
    fn drop(&mut self) {
        // Stand-in omps run until told otherwise.
        for dir in ["panes", "closed"] {
            let Ok(panes) = std::fs::read_dir(self.state().join(dir)) else {
                continue;
            };
            for pane in panes.flatten() {
                if let Ok(pid) = std::fs::read_to_string(pane.path().join("pid")) {
                    // Most have already exited with their pane.
                    let _ = Command::new("kill")
                        .arg(pid.trim())
                        .stderr(std::process::Stdio::null())
                        .status();
                }
            }
        }
    }
}

fn task() -> Task {
    Task {
        id: "nightly".into(),
        description: String::new(),
        enabled: true,
        prompt: "p".into(),
        repo: "/repo".into(),
        base_remote: "origin".into(),
        base_branch: "main".into(),
        timezone: "UTC".into(),
        timeout_secs: 60,
        max_unchecked_secs: None,
        max_start_delay_secs: None,
        model: Some("provider/model:high".into()),
        thinking: Some("medium".into()),
        advisor_model: None,
        advisor_enabled: None,
        advisor_review_mode: None,
        advisor_review_interval: None,
        advisor_sync_backlog: None,
        fallback_chains: None,
        rrule: "FREQ=DAILY".into(),
        poll_interval_secs: None,
        max_poll_failures: None,
        max_poll_unchecked_secs: None,
        poll_windows: None,
        loop_interval_secs: 0,
        loop_windows: None,
        dtstart: "2026-01-01T00:00:00".into(),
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
    }
}

/// A run whose conversation is `native`, as when a prompt is submitted.
fn prompted(native: &NativeSession) -> RunRecord {
    let mut record = run("prompted");
    record.native_session = Some(native.clone());
    record
}

fn run(id: &str) -> RunRecord {
    let now = chrono::Utc::now();
    RunRecord {
        id: id.into(),
        task_id: "nightly".into(),
        scheduled_at: now,
        created_at: now,
        updated_at: now,
        started_at: None,
        first_started_at: None,
        finished_at: None,
        status: RunStatus::Starting,
        repo: "/repo".into(),
        timeout_secs: 60,
        branch: String::new(),
        worktree: None,
        cleanup: None,
        result_path: "/tmp/result.json".into(),
        target: None,
        native_session: None,
        deadline: None,
        summary: None,
        artifacts: Vec::new(),
        released: false,
        prompt_submitted: false,
        saw_activity: false,
        tab_closed: false,
        segment: 0,
        report_stamp: None,
        approval: None,
        awaiting_stop: false,
        interrupt_sent: false,
        manual: false,
        rescheduled: false,
        polled: false,
        preflight_key: None,
        worker_id: None,
        requested_worker: None,
        loop_state: None,
    }
}

#[tokio::test]
async fn a_run_goes_from_a_new_tab_to_a_closed_one() {
    let world = World::new();
    let (target, native) = world.start(&run("run-1")).await;
    // The first run creates the session; its conversation is the run's own.
    assert_eq!(world.calls("new").len(), 1);
    assert!(world.calls("new")[0].starts_with("new session reveil --window  --cwd "));
    assert_eq!(
        (native.agent.as_str(), native.kind.as_str()),
        ("omp", "path")
    );
    assert!(Path::new(&native.value).starts_with(world.root.path().join("runs/run-1/sessions")));
    let starts = world.read("omp-starts.log");
    assert!(starts.contains("--model provider/model:high"));
    assert!(starts.contains(&format!("--extension {}", world.extension().display())));
    assert_eq!(world.status(&target, Some(&native)).await, "idle");

    world
        .tern
        .prompt(&target, &prompted(&native), "read the instructions")
        .await
        .unwrap();
    assert_eq!(world.status(&target, Some(&native)).await, "working");
    let pane = world.pane(&target);
    // The prompt went through the extension; nothing was typed.
    assert_eq!(world.delivered(&target), "read the instructions");
    assert!(world.sent().is_empty());

    world.steer(&target, "finish");
    world.reaches(&target, Some(&native), "idle").await;
    world.tern.close_tab(&target, Some(&native)).await.unwrap();
    assert_eq!(world.status(&target, Some(&native)).await, "gone");
    assert!(world.state().join("closed").join(&pane).exists());

    // A second run joins the existing session as a tab.
    world.start(&run("run-2")).await;
    assert!(world.calls("new")[1].starts_with("new tab reveil "));
}

#[tokio::test]
async fn one_run_model_and_effort_replace_task_flags_without_leaking() {
    let world = World::new();
    let selections = [
        (
            Some(ModelSettings {
                model: Some("provider/once".into()),
                thinking: Some("xhigh".into()),
            }),
            (Some("provider/once"), Some("xhigh")),
        ),
        (
            Some(ModelSettings {
                model: Some("provider/once".into()),
                thinking: None,
            }),
            (Some("provider/once"), None),
        ),
        (
            Some(ModelSettings {
                model: None,
                thinking: Some("low".into()),
            }),
            (None, Some("low")),
        ),
        (Some(ModelSettings::default()), (None, None)),
        (None, (Some("provider/model:high"), Some("medium"))),
    ];
    for (index, (settings, (model, thinking))) in selections.iter().enumerate() {
        let (target, native) = world
            .start_with_settings(&run(&format!("run-{index}")), settings.as_ref())
            .await;
        let starts = world.read("omp-starts.log");
        let args: Vec<_> = starts.lines().last().unwrap().split_whitespace().collect();
        let option = |flag| {
            args.windows(2)
                .find_map(|pair| (pair[0] == flag).then_some(pair[1]))
        };
        assert_eq!(
            (option("--model"), option("--thinking")),
            (*model, *thinking)
        );
        world.tern.close_tab(&target, Some(&native)).await.unwrap();
    }
}

#[tokio::test]
async fn a_tern_restart_leaves_the_run_exited_until_reveil_resumes_it() {
    let world = World::new();
    let mut record = run("run-1");
    let settings = ModelSettings {
        model: Some("provider/once".into()),
        thinking: Some("high".into()),
    };
    let (target, native) = world.start_with_settings(&record, Some(&settings)).await;
    world
        .tern
        .prompt(&target, &prompted(&native), "work")
        .await
        .unwrap();
    let old_pane = world.pane(&target);

    world.fake(&["fake-restart"]);
    // Let the inspection cached while the prompt was submitted expire.
    tokio::time::sleep(Duration::from_millis(600)).await;
    // Tern ran the pane's command again; the guard refused it, so omp
    // started once and nothing resumed the conversation.
    assert_eq!(world.status(&target, Some(&native)).await, "exited");
    assert_eq!(world.read("omp-starts.log").lines().count(), 1);
    assert!(
        world
            .tern
            .prompt(&target, &prompted(&native), "again")
            .await
            .is_err()
    );
    assert!(world.tern.interrupt(&target, Some(&native)).await.is_err());

    record.target = Some(target.clone());
    record.native_session = Some(native.clone());
    let resumed = world.tern.resume_target(&record).await.unwrap();
    assert_ne!(resumed.launch_id, target.launch_id);
    // The exited tab is closed; the conversation continues in a new one.
    assert!(world.state().join("closed").join(&old_pane).exists());
    let agent = world
        .tern
        .resume_agent(
            &resumed,
            &record,
            &world.work(),
            &world.overlay(),
            &world.extension(),
        )
        .await
        .unwrap();
    assert_eq!(agent.native_session.as_ref(), Some(&native));
    let starts = world.read("omp-starts.log");
    let resumed_args = starts.lines().nth(1).unwrap();
    assert!(
        resumed_args.contains(&format!("--extension {}", world.extension().display())),
        "{resumed_args}"
    );
    assert!(
        resumed_args.ends_with(&format!("--resume {}", native.value)),
        "{starts}"
    );
    assert!(
        !resumed_args.contains(" --model ") && !resumed_args.contains(" --thinking "),
        "{resumed_args}"
    );
    assert_eq!(world.status(&resumed, Some(&native)).await, "idle");
}

#[tokio::test]
async fn a_live_agent_is_resumed_in_place() {
    let world = World::new();
    let mut record = run("run-1");
    let (target, native) = world.start(&record).await;
    record.target = Some(target.clone());
    record.native_session = Some(native.clone());

    let resumed = world.tern.resume_target(&record).await.unwrap();
    assert_eq!(resumed, target);
    let agent = world
        .tern
        .resume_agent(
            &resumed,
            &record,
            &world.work(),
            &world.overlay(),
            &world.extension(),
        )
        .await
        .unwrap();
    assert_eq!(agent.native_session, Some(native));
    assert_eq!(world.calls("new").len(), 1);
}

#[tokio::test]
async fn resume_after_escape_never_enters_the_restored_draft() {
    let world = World::new();
    let mut record = run("interrupted");
    let (target, native) = world.start(&record).await;
    world
        .tern
        .prompt(&target, &prompted(&native), "first")
        .await
        .unwrap();
    world.tern.interrupt(&target, Some(&native)).await.unwrap();
    world.reaches(&target, Some(&native), "idle").await;
    record.target = Some(target.clone());
    record.native_session = Some(native.clone());
    let resumed = world.tern.resume_target(&record).await.unwrap();
    world
        .tern
        .prompt(&resumed, &record, "continue")
        .await
        .unwrap();
    assert_eq!(world.status(&target, Some(&native)).await, "working");
    assert_eq!(world.delivered(&target), "continue");
    assert_eq!(world.sent(), ["keys Escape"]);
}

#[tokio::test]
async fn aborting_a_resume_worker_withdraws_the_unclaimed_prompt() {
    let world = World::new();
    let mut record = run("cancel");
    let (target, native) = world.start(&record).await;
    record.native_session = Some(native);
    world.steer(&target, "hold-resume");
    let dir = target.launch_dir.clone();
    let pending = || {
        std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .any(|entry| entry.file_name().to_string_lossy().starts_with("resume-"))
    };
    let tern = world.tern.clone();
    let worker = tokio::spawn(async move { tern.prompt(&target, &record, "late").await });
    tokio::time::timeout(Duration::from_secs(2), async {
        while !pending() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
    assert!(!pending());
}

#[tokio::test]
async fn a_direct_restore_blocks_a_second_writer_without_closing_the_restored_pane() {
    let world = World::new();
    let mut record = run("old");
    let (target, native) = world.start(&record).await;
    let pane = world.pane(&target);
    record.target = Some(target.clone());
    record.native_session = Some(native.clone());
    world.tern.focus(&target, Some(&native)).await.unwrap();
    assert_eq!(world.read("focused").trim(), pane);
    let restore = world.state().join("panes").join(&pane).join("restore");
    std::fs::write(restore, &native.value).unwrap();
    world
        .reaches(&target, Some(&native), "identity changed")
        .await;
    assert!(world.tern.focus(&target, Some(&native)).await.is_err());
    assert_eq!(world.calls("focus").len(), 1);
    let error = world.tern.resume_target(&record).await.unwrap_err();
    assert!(error.to_string().contains("open in Tern pane"));
    assert_eq!(world.calls("new").len(), 1);
    assert!(world.calls("close").is_empty());
    assert!(world.sent().is_empty());
}

#[tokio::test]
async fn unused_permit_is_withdrawn_when_a_new_tab_times_out() {
    let world = World::new();
    std::fs::write(world.state().join("defer-start"), "").unwrap();
    let target = world.tern.create_tab(&run("late")).unwrap();
    let error = world
        .tern
        .start_agent(
            &target,
            &task(),
            &world.work(),
            &world.overlay(),
            &world.extension(),
            None,
        )
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("did not report its conversation"),
        "{error:#}"
    );
    assert_eq!(world.calls("new").len(), 1);
    world.assert_late_start_refused(&target).await;
    assert!(world.read("omp-starts.log").is_empty());
}

#[tokio::test]
async fn unused_permit_is_withdrawn_when_the_worker_is_aborted() {
    let world = World::new();
    std::fs::write(world.state().join("defer-start"), "").unwrap();
    let target = world.tern.create_tab(&run("cancel")).unwrap();
    let tern = world.tern.clone();
    let launch = target.clone();
    let work = world.work();
    let overlay = world.overlay();
    let extension = world.extension();
    let worker = tokio::spawn(async move {
        tern.start_agent(&launch, &task(), &work, &overlay, &extension, None)
            .await
    });
    // Only the inspection after `new` is part of the readiness wait.
    tokio::time::timeout(Duration::from_secs(2), async {
        while !world
            .read("calls.log")
            .lines()
            .skip_while(|call| !call.starts_with("new "))
            .any(|call| call.starts_with("inspect "))
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(target.launch_dir.join("permit.json").exists());
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
    world.assert_late_start_refused(&target).await;
    assert!(world.read("omp-starts.log").is_empty());
}

#[tokio::test]
async fn unused_permit_is_withdrawn_only_for_the_new_resume_tab() {
    let world = World::new();
    let mut record = run("resume");
    let (original, native) = world.start(&record).await;
    world.steer(&original, "quit");
    world.reaches(&original, Some(&native), "exited").await;
    let consumed = original.launch_dir.join("consumed.json");
    let permit = std::fs::read(&consumed).unwrap();
    let starts = world.read("omp-starts.log");
    std::fs::write(&native.value, "saved conversation\n").unwrap();
    record.target = Some(original.clone());
    record.native_session = Some(native.clone());
    let resumed = world.tern.resume_target(&record).await.unwrap();
    assert_ne!(resumed.launch_id, original.launch_id);
    std::fs::write(world.state().join("defer-start"), "").unwrap();
    let error = world
        .tern
        .resume_agent(
            &resumed,
            &record,
            &world.work(),
            &world.overlay(),
            &world.extension(),
        )
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("did not report its conversation"),
        "{error:#}"
    );
    assert_eq!(world.calls("new").len(), 2);
    world.assert_late_start_refused(&resumed).await;
    assert_eq!(world.read("omp-starts.log"), starts);
    assert_eq!(
        std::fs::read_to_string(&native.value).unwrap(),
        "saved conversation\n"
    );
    assert_eq!(std::fs::read(consumed).unwrap(), permit);
    assert!(launch::started(&original.launch_dir).unwrap().is_some());
}

#[tokio::test]
async fn omp_without_the_extension_never_receives_the_prompt() {
    let world = World::new();
    std::fs::write(world.state().join("omp-silent"), "").unwrap();
    let target = world.tern.create_tab(&run("run-1")).unwrap();
    let error = world
        .tern
        .start_agent(
            &target,
            &task(),
            &world.work(),
            &world.overlay(),
            &world.extension(),
            None,
        )
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("did not report its conversation"),
        "{error:#}"
    );
    let unreported = NativeSession {
        source: "reveil:omp".into(),
        agent: "omp".into(),
        kind: "path".into(),
        value: world
            .root
            .path()
            .join("conversation.jsonl")
            .display()
            .to_string(),
    };
    assert!(
        world
            .tern
            .prompt(&target, &prompted(&unreported), "work")
            .await
            .is_err()
    );
    assert!(world.calls("send").is_empty());
    assert!(launch::started(&target.launch_dir).unwrap().is_some());
    assert!(target.launch_dir.join("consumed.json").is_file());
    // The tab is still the run's and can be closed.
    world.tern.close_tab(&target, None).await.unwrap();
    assert_eq!(world.status(&target, None).await, "gone");
}

#[tokio::test]
async fn a_second_conversation_in_the_run_changes_its_identity() {
    let world = World::new();
    let (target, native) = world.start(&run("run-1")).await;
    // What `/new` leaves behind when the extension did not cancel it.
    std::fs::write(Path::new(&native.value).with_file_name("other.jsonl"), "").unwrap();

    assert_eq!(
        world.status(&target, Some(&native)).await,
        "identity changed"
    );
    assert!(world.tern.interrupt(&target, Some(&native)).await.is_err());
    assert!(
        world
            .tern
            .prompt(&target, &prompted(&native), "work")
            .await
            .is_err()
    );
    assert!(world.tern.close_tab(&target, Some(&native)).await.is_err());
    assert!(world.calls("send").is_empty());
    assert!(world.calls("close").is_empty());

    let mut record = run("run-1");
    record.target = Some(target);
    record.native_session = Some(native.clone());
    let error = world.tern.resume_target(&record).await.unwrap_err();
    assert!(error.to_string().contains("multiple conversations"));
    assert_eq!(world.calls("new").len(), 1);

    // So does a conversation other than the one the run saved.
    let other = NativeSession {
        value: "/elsewhere/conversation.jsonl".into(),
        ..native
    };
    let (second, _) = world.start(&run("run-2")).await;
    assert_eq!(
        world.status(&second, Some(&other)).await,
        "identity changed"
    );
}

#[tokio::test]
async fn an_approval_wait_is_blocked_and_escape_ends_the_loop() {
    let world = World::new();
    std::fs::write(world.state().join("omp-approval"), "").unwrap();
    let (target, native) = world.start(&run("run-1")).await;
    world
        .tern
        .prompt(&target, &prompted(&native), "work")
        .await
        .unwrap();
    world.reaches(&target, Some(&native), "blocked").await;
    let approval = || async {
        let Observation::Live(agent) = world.tern.observe(&target, Some(&native)).await.unwrap()
        else {
            panic!("approval wait should keep the run live");
        };
        assert_eq!(agent.status, "blocked");
        agent.approval
    };

    // One launch using the old state format is still blocked.
    assert!(approval().await.is_none());
    let state_path = target.launch_dir.join("state.json");
    let mut state: Value = serde_json::from_slice(&std::fs::read(&state_path).unwrap()).unwrap();
    state["approvals"] = json!(["call-1", "call-2"]);
    state["approval"] = json!({
        "tool": "bash",
        "target": "Git push",
        "requested_at": "2026-01-01T00:00:00Z",
        "pending": 99
    });
    std::fs::write(&state_path, state.to_string()).unwrap();
    let mut expected = Approval {
        tool: Some("bash".into()),
        target: Some("Git push".into()),
        requested_at: "2026-01-01T00:00:00Z".parse().unwrap(),
        pending: 2,
    };
    assert_eq!(approval().await.unwrap(), expected);

    state["approval"]["target"] = json!("Git push\u{1b}https://demo:fake-token@example.invalid");
    std::fs::write(&state_path, state.to_string()).unwrap();
    expected.target = None;
    assert_eq!(approval().await.unwrap(), expected);

    state["approval"]["tool"] = json!("mcp__fake_token");
    state["approval"]["target"] = json!("Git push");
    std::fs::write(&state_path, state.to_string()).unwrap();
    expected.tool = None;
    assert_eq!(approval().await.unwrap(), expected);
    state["approval"] = json!(["malformed"]);
    std::fs::write(&state_path, state.to_string()).unwrap();
    assert!(approval().await.is_none());

    // No prompt goes into an open approval.
    assert!(
        world
            .tern
            .prompt(&target, &prompted(&native), "more")
            .await
            .is_err()
    );
    assert_eq!(world.delivered(&target), "work");

    world.tern.interrupt(&target, Some(&native)).await.unwrap();
    world.reaches(&target, Some(&native), "idle").await;
    assert_eq!(world.sent(), ["keys Escape"]);
}

#[tokio::test]
async fn an_unreachable_tern_is_an_error_not_a_lost_run() {
    let world = World::new();
    let (target, native) = world.start(&run("run-1")).await;
    std::fs::write(world.state().join("down"), "").unwrap();
    // Let the cached inspection expire.
    tokio::time::sleep(Duration::from_millis(600)).await;
    let error = world
        .tern
        .observe(&target, Some(&native))
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("no Tern is running"),
        "{error:#}"
    );
    assert!(world.tern.interrupt(&target, Some(&native)).await.is_err());

    // A start that cannot reach Tern leaves no permit for a later start.
    let late = world.tern.create_tab(&run("run-2")).unwrap();
    assert!(
        world
            .tern
            .start_agent(
                &late,
                &task(),
                &world.work(),
                &world.overlay(),
                &world.extension(),
                None,
            )
            .await
            .is_err()
    );
    assert!(!late.launch_dir.join("permit.json").exists());
}

#[tokio::test]
async fn closing_a_run_takes_its_refused_fork_and_leaves_other_panes() {
    let world = World::new();
    let (target, native) = world.start(&run("run-1")).await;
    let (other, other_native) = world.start(&run("run-2")).await;
    let own = world.pane(&target);
    let forked = world.fake(&["fake-fork", &own]);
    assert_eq!(world.read(&format!("panes/{forked}/exited")).trim(), "75");

    world.tern.close_tab(&target, Some(&native)).await.unwrap();
    assert!(world.state().join("closed").join(&own).exists());
    assert!(world.state().join("closed").join(&forked).exists());
    assert_eq!(world.status(&other, Some(&other_native)).await, "idle");
}

#[tokio::test]
async fn a_notification_carries_the_message_as_an_argument() {
    let world = World::new();
    world
        .tern
        .notify("reveil nightly: Failed: \"quoted\" & more")
        .await
        .unwrap();
    let notes = std::fs::read_to_string(world.root.path().join("notes.log")).unwrap();
    assert_eq!(notes, "reveil nightly: Failed: \"quoted\" & more\n");
}

#[tokio::test]
async fn a_tab_a_human_split_is_not_closed() {
    let world = World::new();
    let (target, native) = world.start(&run("run-1")).await;
    let own = world.pane(&target);
    world.fake(&["fake-fork", &own]);
    let human = world.fake(&["fake-split", &own]);

    let error = world
        .tern
        .close_tab(&target, Some(&native))
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("did not start"), "{error:#}");
    assert!(world.calls("close").is_empty());
    assert_eq!(world.status(&target, Some(&native)).await, "idle");
    assert!(world.state().join("panes").join(&human).exists());

    // Once the run's own pane is gone, what is left of its tab cannot be
    // checked, so closing still fails.
    world.fake(&["close", "--window", "", &own]);
    assert!(world.tern.close_tab(&target, Some(&native)).await.is_err());
    assert_eq!(world.calls("close").len(), 1);
}
