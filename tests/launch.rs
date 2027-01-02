use reveil::launch::{self, Phase, REFUSED};
use reveil::model::Approval;
use serde_json::{Value, json};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const REVEIL: &str = env!("CARGO_BIN_EXE_reveil");

/// A permitted launch of a command that appends one line to `ran` per run.
struct Permitted {
    _root: tempfile::TempDir,
    dir: PathBuf,
    ran: PathBuf,
    line: Vec<String>,
}

fn permitted() -> Permitted {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("launch");
    let ran = root.path().join("ran");
    let command = [
        "/bin/sh".to_string(),
        "-c".to_string(),
        format!(
            "echo \"$REVEIL_LAUNCH_ID $REVEIL_LAUNCH_DIR $$ $*\" >> {}",
            ran.display()
        ),
        "agent".to_string(),
    ];
    let line = launch::permit(Path::new(REVEIL), &dir, "launch-1", &command).unwrap();
    Permitted {
        _root: root,
        dir,
        ran,
        line,
    }
}

fn start(line: &[String], pane: &str) -> Output {
    Command::new(&line[0])
        .args(&line[1..])
        .env("TERN_PANE", pane)
        .env("OSC7577_TOKEN", "test-terminal")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn runs(permitted: &Permitted) -> Vec<String> {
    std::fs::read_to_string(&permitted.ran)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn a_permitted_command_line_runs_once_as_the_recorded_process() {
    let permitted = permitted();
    assert_eq!(launch::started(&permitted.dir).unwrap(), None);

    let first = start(&permitted.line, "pane-1");
    assert!(first.status.success(), "{first:?}");
    let started = launch::started(&permitted.dir).unwrap().unwrap();
    assert_eq!(started.launch_id, "launch-1");
    assert_eq!(started.tern_pane.as_deref(), Some("pane-1"));
    // The guard became the command: same process, launch identity in its environment.
    assert_eq!(
        runs(&permitted),
        [format!(
            "launch-1 {} {} ",
            permitted.dir.display(),
            started.pid
        )]
    );
    assert!(launch::refusals(&permitted.dir).unwrap().is_empty());

    // The same command line again, as a multiplexer restoring the pane runs it.
    let second = start(&permitted.line, "pane-2");
    assert_eq!(second.status.code(), Some(REFUSED), "{second:?}");
    assert_eq!(runs(&permitted).len(), 1);
    let refusals = launch::refusals(&permitted.dir).unwrap();
    assert_eq!(refusals.len(), 1);
    assert_eq!(refusals[0].tern_pane.as_deref(), Some("pane-2"));
    assert_eq!(refusals[0].argv, permitted.line[1..]);
    assert_eq!(launch::started(&permitted.dir).unwrap(), Some(started));
}

#[test]
fn a_guarded_agent_cannot_register_its_own_terminal_restart_command() {
    let root = tempfile::tempdir().unwrap();
    let command = [
        "/bin/sh".to_owned(),
        "-c".to_owned(),
        "test -z \"${OSC7577_TOKEN+x}\" && test \"$TERN_PANE\" = 101".to_owned(),
    ];
    let line = launch::permit(
        Path::new(REVEIL),
        &root.path().join("launch"),
        "id",
        &command,
    )
    .unwrap();
    assert!(start(&line, "101").status.success());
}

#[test]
fn a_command_line_with_added_arguments_is_refused_and_spends_the_permit() {
    let permitted = permitted();
    let mut restored = permitted.line.clone();
    restored.extend(["--restore".to_string(), "/tmp/session.jsonl".to_string()]);

    let output = start(&restored, "pane-1");
    assert_eq!(output.status.code(), Some(REFUSED), "{output:?}");
    let refusals = launch::refusals(&permitted.dir).unwrap();
    assert_eq!(refusals.len(), 1);
    assert_eq!(refusals[0].argv, restored[1..]);

    // The permit does not survive the refused start.
    let output = start(&permitted.line, "pane-1");
    assert_eq!(output.status.code(), Some(REFUSED), "{output:?}");
    assert!(runs(&permitted).is_empty());
    assert_eq!(launch::started(&permitted.dir).unwrap(), None);
}

#[test]
fn of_concurrent_starts_exactly_one_runs() {
    let permitted = permitted();
    let children: Vec<_> = (0..8)
        .map(|_| {
            Command::new(&permitted.line[0])
                .args(&permitted.line[1..])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect();
    let codes: Vec<_> = children
        .into_iter()
        .map(|mut child| child.wait().unwrap().code())
        .collect();
    assert_eq!(codes.iter().filter(|code| **code == Some(0)).count(), 1);
    assert_eq!(
        codes.iter().filter(|code| **code == Some(REFUSED)).count(),
        7
    );
    assert_eq!(runs(&permitted).len(), 1);
    assert_eq!(launch::refusals(&permitted.dir).unwrap().len(), 7);
}

#[test]
fn starts_without_a_permit_are_refused_whatever_their_shape() {
    let root = tempfile::tempdir().unwrap();
    let plain = root.path().join("not-a-launch");
    std::fs::create_dir(&plain).unwrap();
    let cases: [Vec<&str>; 5] = [
        vec!["launch"],
        vec!["launch", "--help"],
        vec!["launch", "relative", "--", "/usr/bin/true"],
        vec!["launch", plain.to_str().unwrap(), "--", "/usr/bin/true"],
        vec!["launch", "--config", "x", "--", "/usr/bin/true"],
    ];
    for case in cases {
        let output = Command::new(REVEIL).args(&case).output().unwrap();
        assert_eq!(output.status.code(), Some(REFUSED), "{case:?}: {output:?}");
    }
    // A directory that never held a permit gets no record.
    assert_eq!(std::fs::read_dir(&plain).unwrap().count(), 0);
}

#[test]
fn a_launch_directory_is_never_reused() {
    let permitted = permitted();
    let error = launch::permit(
        Path::new(REVEIL),
        &permitted.dir,
        "launch-2",
        &["/usr/bin/true".to_string()],
    )
    .unwrap_err();
    assert!(format!("{error:#}").contains("create launch directory"));

    let first = start(&permitted.line, "pane-1");
    assert!(first.status.success(), "{first:?}");
    let second = start(&permitted.line, "pane-2");
    assert_eq!(second.status.code(), Some(REFUSED), "{second:?}");
    assert_eq!(runs(&permitted).len(), 1);
}

#[test]
fn a_non_utf8_executable_path_leaves_no_permit() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("launch");
    let error = launch::permit(
        Path::new(OsStr::from_bytes(b"/reveil-\xff")),
        &dir,
        "launch-1",
        &["/usr/bin/true".to_string()],
    )
    .unwrap_err();
    assert!(error.to_string().contains("not UTF-8"));
    assert!(!dir.join("permit.json").exists());
}

/// Deliver `steps` to the extension as omp would, with the environment the
/// guard gives the agent. Returns the harness output.
fn deliver(dir: &Path, launch_id: &str, steps: Value) -> Value {
    let source = tempfile::tempdir().unwrap();
    let extension = launch::write_extension(source.path()).unwrap();
    let output = Command::new("bun")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/launch/harness.ts"
        ))
        .arg(&extension)
        .arg(steps.to_string())
        .env("REVEIL_LAUNCH_DIR", dir)
        .env("REVEIL_LAUNCH_ID", launch_id)
        .output()
        .expect("bun runs the extension harness");
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn the_extension_reports_a_turn_and_its_approval_wait() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(launch::state(dir.path(), "launch-1").unwrap(), None);
    let request = |id: &str, tool: &str, full: &str, compact: &str| {
        let reason = "target not yet approved";
        let header = format!("Allow tool: {tool}\nReason: {reason}");
        json!({"event": "tool_approval_requested", "snapshot": true, "payload": {
            "type": "tool_approval_requested", "sessionId": "session-id",
            "approvalId": id, "toolCallId": "call-1", "toolName": tool,
            "approvalMode": "always-ask-cached", "reason": reason, "answerable": true,
            "safetyChecks": false,
            "prompt": {"full": format!("{header}\n{full}"), "compact": format!("{header}\n{compact}")}
        }})
    };
    let resolve = |id: &str, tool: &str| {
        json!({"event": "tool_approval_resolved", "snapshot": true, "payload": {
            "type": "tool_approval_resolved", "sessionId": "session-id",
            "approvalId": id, "toolCallId": "call-1", "toolName": tool,
            "approved": false, "by": "local"
        }})
    };
    let push = "f8bca5e2-484f-442f-bd96-54723a9aa2a1";
    let pr = "f246db28-ab42-4b53-9a8c-fb21f910dfcb";
    let command = "Command: git push origin private-branch";
    let output = deliver(
        dir.path(),
        "launch-1",
        json!([
            {"event": "session_start", "session_file": "/s/a.jsonl"},
            {"event": "agent_start"},
            request(push, "bash", command, command),
            request(pr, "github",
                "Arguments:\n{\n  \"op\": \"pr_create\",\n  \"repo\": \"private-org/private-repo\"\n}",
                "Arguments: { \"op\": \"pr_create\", \"repo\": \"private-org/private-repo\" }"),
            resolve(push, "bash"),
            resolve(pr, "github"),
            request("f0fa5605-74dc-4126-85de-4914fafdb4cb", "mcp__private_tool",
                "Arguments:\n{\n  \"url\": \"https://demo:mock-approval-credential@example.invalid/\"\n}",
                "Arguments: { \"url\": \"https://demo:mock-approval-credential@example.invalid/\" }"),
            {"event": "agent_end", "snapshot": true, "payload": {"messages": [
                {"role": "user"},
                {"role": "assistant", "stopReason": "aborted"},
                {"role": "toolResult"},
            ]}},
            {"event": "agent_start"},
            request("184f174a-6db5-4ad5-acfc-aeea0d3cce91", "bash",
                "Command:\n  ✓ git push origin private-branch (allowed: git push)\n  ? printenv (requires approval)",
                "Command:\n  ✓ git push origin private-branch (allowed: git push)\n  ? printenv (requires approval)"),
            {"event": "session_shutdown"},
        ]),
    );
    let raw_states = output["snapshots"].as_array().unwrap();
    for state in raw_states {
        let raw = state.as_str().unwrap();
        for private in [
            "private-branch",
            "private-org",
            "mcp__private_tool",
            "mock-approval-credential",
        ] {
            assert!(
                !raw.contains(private),
                "state saved private approval data: {private}"
            );
        }
    }
    let snapshot = |index: usize| -> launch::State {
        serde_json::from_str(raw_states[index].as_str().unwrap()).unwrap()
    };

    let waiting = snapshot(0);
    assert_eq!(waiting.phase, Phase::Working);
    assert_eq!(waiting.approvals, ["call-1"]);
    assert_eq!(
        waiting.session_file.as_deref(),
        Some(Path::new("/s/a.jsonl"))
    );
    assert_eq!(waiting.session_id.as_deref(), Some("session-id"));
    assert_eq!((waiting.seq, waiting.turns), (3, 0));
    let first = waiting.approval().unwrap();
    assert_eq!(first.tool.as_deref(), Some("bash"));
    assert_eq!(first.target.as_deref(), Some("Git push"));
    assert_eq!(first.requested_at, waiting.updated_at);
    assert_eq!(first.pending, 1);

    let both = snapshot(1);
    assert_eq!(
        both.approval(),
        Some(Approval {
            pending: 2,
            ..first
        })
    );
    // The provider reused its call ID. Only the corresponding approval ID
    // disappears; the next request has its own label and receipt time.
    let after_first = snapshot(2);
    assert_eq!(after_first.approvals, ["call-1"]);
    let next = after_first.approval().unwrap();
    assert_eq!(next.tool.as_deref(), Some("github"));
    assert_eq!(next.target.as_deref(), Some("GitHub PR create"));
    assert_eq!(next.requested_at, both.updated_at);
    assert_eq!(next.pending, 1);

    let resolved = snapshot(3);
    assert!(resolved.approvals.is_empty());
    assert!(resolved.approval().is_none());
    let unknown = snapshot(4).approval().unwrap();
    assert_eq!(
        (unknown.tool, unknown.target, unknown.pending),
        (None, None, 1)
    );
    let ended = snapshot(5);
    assert_eq!(ended.phase, Phase::Idle);
    assert_eq!(ended.stop_reason.as_deref(), Some("aborted"));
    assert!(ended.approvals.is_empty());
    assert!(ended.approval().is_none());
    assert_eq!((ended.turns, ended.blocked), (1, 0));
    assert!(ended.moved.is_empty());

    let compound = snapshot(6).approval().unwrap();
    assert_eq!(compound.tool.as_deref(), Some("bash"));
    assert!(compound.target.is_none());
    let shutdown = launch::state(dir.path(), "launch-1").unwrap().unwrap();
    assert_eq!(shutdown.phase, Phase::Shutdown);
    assert!(shutdown.approvals.is_empty());
    assert!(shutdown.approval().is_none());
    // Another launch's report is never taken for this launch's state.
    assert!(launch::state(dir.path(), "launch-2").is_err());
}

#[test]
fn only_an_addressed_resume_bypasses_the_editor_and_only_once() {
    let dir = tempfile::tempdir().unwrap();
    let output = deliver(
        dir.path(),
        "launch-1",
        json!([
            {"event": "session_start", "session_file": "/s/a.jsonl"},
            {"event": "agent_start"},
            {"event": "agent_end", "payload": {"messages": [
                {"role": "assistant", "stopReason": "aborted"}
            ]}},
            {"event": "resume", "text": "stale", "expired": true},
            {"event": "resume", "text": "continue\nnext line"},
            {"event": "agent_start"},
            {"event": "session_shutdown"}
        ]),
    );
    assert_eq!(output["messages"], json!(["continue\nnext line"]));
    assert!(output["notes"].as_array().unwrap().is_empty());
    assert_eq!(output["managedTimers"], json!(1));
    assert_eq!(output["clearedTimers"], json!(1));
}

#[test]
fn the_extension_uses_structured_approval_inputs_and_expanded_builtin_tools() {
    let dir = tempfile::tempdir().unwrap();
    let request = |id: &str, tool: &str, input: Value, prompt_full: &str| {
        json!({"event": "tool_approval_requested", "snapshot": true, "payload": {
            "type": "tool_approval_requested", "sessionId": "session-id",
            "approvalId": id, "toolCallId": "call-1", "toolName": tool,
            "approvalMode": "always-ask-cached", "answerable": true,
            "safetyChecks": false, "input": input,
            "prompt": {"full": prompt_full, "compact": prompt_full}
        }})
    };
    let resolve = |id: &str, tool: &str| {
        json!({"event": "tool_approval_resolved", "payload": {
            "type": "tool_approval_resolved", "sessionId": "session-id",
            "approvalId": id, "toolCallId": "call-1", "toolName": tool,
            "approved": false, "by": "local"
        }})
    };
    let long_body = format!("line 1\n{}", "x".repeat(2500));
    let output = deliver(
        dir.path(),
        "launch-1",
        json!([
            {"event": "session_start", "session_file": "/s/a.jsonl"},
            {"event": "agent_start"},
            request(
                "a1",
                "github",
                json!({"op": "pr_create", "repo": "private-org/private-repo", "body": long_body}),
                "Allow tool: github\nArguments:\n{not valid json\n",
            ),
            resolve("a1", "github"),
            request(
                "a2",
                "bash",
                json!({"command": "git push origin private-branch"}),
                "Allow tool: bash\nCustom header\n",
            ),
            resolve("a2", "bash"),
            request(
                "a3",
                "bash",
                json!({"command": "git push origin private-branch && printenv"}),
                "Allow tool: bash\nCommand: git push origin private-branch",
            ),
            resolve("a3", "bash"),
            request(
                "a4",
                "task",
                json!({"context": "private-secret"}),
                "Allow tool: task\n",
            ),
            resolve("a4", "task"),
            {"event": "session_shutdown"},
        ]),
    );
    let raw_states = output["snapshots"].as_array().unwrap();
    for state in raw_states {
        let raw = state.as_str().unwrap();
        for private in ["private-org", "private-branch", "private-secret"] {
            assert!(!raw.contains(private), "leaked private input: {private}");
        }
    }
    let snapshot = |index: usize| -> launch::State {
        serde_json::from_str(raw_states[index].as_str().unwrap()).unwrap()
    };

    let gh = snapshot(0).approval().unwrap();
    assert_eq!(gh.tool.as_deref(), Some("github"));
    assert_eq!(gh.target.as_deref(), Some("GitHub PR create"));

    let bash_single = snapshot(1).approval().unwrap();
    assert_eq!(bash_single.tool.as_deref(), Some("bash"));
    assert_eq!(bash_single.target.as_deref(), Some("Git push"));

    let bash_compound = snapshot(2).approval().unwrap();
    assert_eq!(bash_compound.tool.as_deref(), Some("bash"));
    assert!(bash_compound.target.is_none());

    let task = snapshot(3).approval().unwrap();
    assert_eq!(task.tool.as_deref(), Some("task"));
    assert!(task.target.is_none());
}

#[test]
fn the_extension_cancels_replacing_the_conversation_and_reports_one_it_missed() {
    let dir = tempfile::tempdir().unwrap();
    let output = deliver(
        dir.path(),
        "launch-1",
        json!([
            {"event": "session_start", "session_file": "/s/a.jsonl"},
            {"event": "session_before_switch", "payload": {"reason": "new"}},
            {"event": "session_before_branch", "payload": {"entryId": "e"}},
            {"event": "session_switch", "session_file": "/s/b.jsonl", "payload": {"reason": "resume"}},
            {"event": "agent_start"},
        ]),
    );
    assert_eq!(output["results"][1], json!({"cancel": true}));
    assert_eq!(output["results"][2], json!({"cancel": true}));
    let state = launch::state(dir.path(), "launch-1").unwrap().unwrap();
    assert_eq!(state.blocked, 2);
    // The launch's own conversation stays the reference; the other is reported once.
    assert_eq!(state.session_file.as_deref(), Some(Path::new("/s/a.jsonl")));
    assert_eq!(state.moved.len(), 1);
    assert_eq!(state.moved[0].event, "session_switch");
    assert_eq!(
        state.moved[0].session_file.as_deref(),
        Some(Path::new("/s/b.jsonl"))
    );
}

#[test]
fn the_extension_keeps_a_subagent_session_out_of_the_launch_state() {
    let dir = tempfile::tempdir().unwrap();
    deliver(
        dir.path(),
        "launch-1",
        json!([
            {"event": "session_start", "session_file": "/s/a.jsonl"},
            {"event": "agent_start"},
            {"instance": 1, "event": "session_start", "session_file": "/s/a/Sub.jsonl"},
            {"instance": 1, "event": "agent_start"},
            {"event": "agent_end", "payload": {"messages": [], "willContinue": true}},
            {"instance": 1, "event": "agent_end", "payload": {"messages": [{"role": "assistant", "stopReason": "stop"}]}},
        ]),
    );
    let state = launch::state(dir.path(), "launch-1").unwrap().unwrap();
    assert_eq!(state.session_file.as_deref(), Some(Path::new("/s/a.jsonl")));
    // The launch's loop ended waiting for the subagent: still working.
    assert_eq!(
        (state.phase, state.turns, state.seq),
        (Phase::Working, 1, 3)
    );
    assert_eq!(state.stop_reason, None);
    assert!(state.moved.is_empty());
}

#[test]
fn the_extension_still_cancels_when_it_cannot_write_its_state() {
    let dir = tempfile::tempdir().unwrap();
    // A directory where the state file belongs makes every report fail.
    std::fs::create_dir_all(dir.path().join("state.json/blocker")).unwrap();
    let output = deliver(
        dir.path(),
        "launch-1",
        json!([
            {"event": "session_start", "session_file": "/s/a.jsonl"},
            {"event": "session_before_switch", "payload": {"reason": "new"}},
        ]),
    );
    assert_eq!(output["results"][1], json!({"cancel": true}));
    let notes = output["notes"].as_array().unwrap();
    assert!(
        notes[0].as_str().unwrap().contains("cannot write"),
        "{notes:?}"
    );
}

/// reveil watches a launch start; what it reads must be absent or whole.
#[test]
fn the_started_record_is_never_read_half_written() {
    for _ in 0..40 {
        let permitted = permitted();
        let mut child = Command::new(&permitted.line[0])
            .args(&permitted.line[1..])
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        let mut seen = None;
        while seen.is_none() {
            let exited = child.try_wait().unwrap().is_some();
            seen = launch::started(&permitted.dir).unwrap();
            assert!(seen.is_some() || !exited, "the launch ended unrecorded");
        }
        child.wait().unwrap();
        assert_eq!(seen.unwrap().launch_id, "launch-1");
    }
}
