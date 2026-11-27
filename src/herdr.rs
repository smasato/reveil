//! Herdr execution backend.
//!
//! Speaks the Herdr protocol-22 JSON API: newline-delimited JSON requests and
//! responses over a local Unix socket. Each operation opens its own
//! connection; `subscribe` holds one long-lived connection for event
//! invalidations.
//!
//! Safety contract:
//! - Never auto-starts, stops, or restarts a Herdr server. Connecting to a
//!   missing socket is an error, not a reason to launch anything.
//! - Every mutating call is sent exactly once. A timeout or transport failure
//!   after the request was written is ambiguous and is reported as an error;
//!   callers recover through [`Herdr::recover_target`] instead of retrying.
//! - Mutations are guarded by concrete IDs (workspace/tab/pane/terminal/agent)
//!   plus a server-socket identity check so a restarted or replaced server can
//!   never receive a mutation meant for a previous incarnation.
//! - Native conversation identity compares agent/kind/value; the reporter
//!   `source` is metadata and is deliberately ignored.

use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use eyre::{Context, Result, eyre};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::mpsc;

use crate::model::{
    AgentObservation, HerdrTarget as Target, NativeSession, Observation, RunRecord, Task,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const CALL_TIMEOUT: Duration = Duration::from_secs(30);
const SUBSCRIBE_ACK_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_LINE: usize = 8 * 1024 * 1024;
const PROMPT_GATE_TIMEOUT_MS: u64 = 10_000;
const AGENT_START_TIMEOUT_MS: u64 = 60_000;
const AGENT_START_CALL_TIMEOUT: Duration = Duration::from_secs(90);
const AGENT_START_READY_TIMEOUT: Duration = Duration::from_millis(AGENT_START_TIMEOUT_MS);
const AGENT_START_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Errors the daemon may want to distinguish beyond a plain transport failure.
#[derive(Debug, Error)]
pub enum HerdrError {
    #[error("invalid herdr session name {0:?}")]
    InvalidSession(String),
    #[error("herdr session {session:?} is not running (no socket at {path})")]
    SessionNotRunning { session: String, path: PathBuf },
    #[error("herdr socket I/O on {path}: {source}")]
    Transport {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("herdr request timed out after {0:?}")]
    Timeout(Duration),
    #[error("herdr protocol violation: {0}")]
    Protocol(String),
    #[error("herdr request failed: {code}: {message}")]
    Remote { code: String, message: String },
    #[error("herdr server identity changed (server restarted or socket replaced)")]
    ServerChanged,
    #[error("herdr target is gone")]
    Gone,
    #[error("agent exited; owned shell pane still exists")]
    Exited,
    #[error("herdr identity changed: {0}")]
    IdentityChanged(String),
    #[error("herdr target is ambiguous: {0}")]
    Ambiguous(String),
    #[error("run has no saved native session to resume")]
    NoNativeSession,
}

#[derive(Clone)]
pub struct Herdr {
    inner: Arc<Inner>,
}

struct Inner {
    session: String,
    socket: PathBuf,
}

impl Herdr {
    /// Resolve the local socket for `session` ("default" or a named session).
    /// Does not connect; an absent server surfaces on first use.
    pub fn new(session: &str) -> Result<Herdr> {
        if !valid_session_name(session) {
            return Err(HerdrError::InvalidSession(session.to_string()).into());
        }
        let config_dir = herdr_config_dir();
        let socket = session_socket_path(&config_dir, session);
        Ok(Herdr {
            inner: Arc::new(Inner {
                session: session.to_string(),
                socket,
            }),
        })
    }

    /// A client of a fake server already listening on `socket`, with that
    /// server's identity, for daemon tests.
    #[cfg(test)]
    pub(crate) fn at_test_socket(socket: PathBuf) -> (Herdr, String) {
        let herdr = Herdr {
            inner: Arc::new(Inner {
                session: "test".into(),
                socket,
            }),
        };
        let identity = herdr.identity().unwrap();
        (herdr, identity)
    }

    /// Current server-socket identity (dev/ino/ctime-ns). Detects a restarted
    /// or replaced server even when protocol and version are unchanged.
    fn identity(&self) -> Result<String> {
        server_identity(&self.inner.socket).map_err(|e| self.transport_err(e))
    }

    fn transport_err(&self, source: std::io::Error) -> eyre::Report {
        if source.kind() == std::io::ErrorKind::NotFound {
            HerdrError::SessionNotRunning {
                session: self.inner.session.clone(),
                path: self.inner.socket.clone(),
            }
            .into()
        } else {
            HerdrError::Transport {
                path: self.inner.socket.clone(),
                source,
            }
            .into()
        }
    }

    /// Fail with [`HerdrError::ServerChanged`] unless the socket still resolves
    /// to the server incarnation recorded in `expected`.
    fn verify_server(&self, expected: &str) -> Result<()> {
        let current = self.identity()?;
        if current != expected {
            return Err(HerdrError::ServerChanged.into());
        }
        Ok(())
    }

    async fn connect(&self, expected: &str) -> Result<Conn> {
        self.verify_server(expected)?;
        let socket = self.inner.socket.clone();
        let stream = tokio::time::timeout(CONNECT_TIMEOUT, UnixStream::connect(&socket))
            .await
            .map_err(|_| HerdrError::Timeout(CONNECT_TIMEOUT))?
            .map_err(|e| self.transport_err(e))?;
        // Do not write to a replacement that appeared while connect awaited.
        // Once both checks pass, the connected stream pins this incarnation.
        self.verify_server(expected)?;
        let (read, write) = stream.into_split();
        Ok(Conn {
            reader: BufReader::new(read),
            writer: write,
            seq: 0,
            path: socket,
        })
    }

    async fn call(&self, expected: &str, method: &str, params: Value) -> Result<Value> {
        self.call_with(expected, method, params, CALL_TIMEOUT).await
    }

    async fn call_with(
        &self,
        expected: &str,
        method: &str,
        params: impl serde::Serialize,
        timeout: Duration,
    ) -> Result<Value> {
        let mut conn = self.connect(expected).await?;
        conn.call(method, params, timeout).await
    }

    /// Locate the unique non-linked workspace whose canonical worktree repo
    /// root matches the canonical `repo`. Errors on missing or ambiguous.
    async fn find_workspace(&self, repo: &Path, identity: &str) -> Result<String> {
        let canonical = std::fs::canonicalize(repo)
            .wrap_err_with(|| format!("canonicalize repo {}", repo.display()))?;
        let res = self.call(identity, "workspace.list", json!({})).await?;
        let workspaces = res
            .get("workspaces")
            .and_then(Value::as_array)
            .ok_or_else(|| HerdrError::Protocol("workspace.list missing workspaces".into()))?;
        let mut matches = Vec::new();
        for ws in workspaces {
            let Some(wt) = ws.get("worktree").filter(|w| !w.is_null()) else {
                continue;
            };
            if wt
                .get("is_linked_worktree")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                continue;
            }
            let Some(root) = wt.get("repo_root").and_then(Value::as_str) else {
                continue;
            };
            let Ok(root_canon) = std::fs::canonicalize(root) else {
                continue;
            };
            if root_canon == canonical {
                let id = ws
                    .get("workspace_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| HerdrError::Protocol("workspace missing workspace_id".into()))?;
                matches.push(id.to_string());
            }
        }
        match matches.len() {
            0 => Err(eyre!(
                "no primary herdr workspace for {} in session {:?}",
                canonical.display(),
                self.inner.session
            )),
            1 => Ok(matches.swap_remove(0)),
            _ => Err(HerdrError::Ambiguous(format!(
                "{} primary herdr workspaces match {}",
                matches.len(),
                canonical.display()
            ))
            .into()),
        }
    }

    /// Create the run tab in the primary workspace for `run.repo`, opened in
    /// the run's worktree `cwd`, without moving focus. Tab label is
    /// `reveil:<run.id>:<run.segment>`; the agent name is derived
    /// deterministically so it can be found again after an ambiguous start.
    pub async fn create_tab(&self, run: &RunRecord, cwd: &Path) -> Result<Target> {
        let identity = self.identity()?;
        let workspace_id = self.find_workspace(&run.repo, &identity).await?;
        let label = run_tab_label(&run.id, run.segment);
        let res = self
            .call(
                &identity,
                "tab.create",
                json!({
                    "workspace_id": workspace_id,
                    "label": label,
                    "cwd": canonical_str(cwd)?,
                    "focus": false,
                }),
            )
            .await?;
        if res.get("type").and_then(Value::as_str) != Some("tab_created") {
            return Err(
                HerdrError::Protocol(format!("unexpected tab.create result: {res}")).into(),
            );
        }
        let tab = res
            .get("tab")
            .ok_or_else(|| HerdrError::Protocol("tab.create missing tab".into()))?;
        let pane = res
            .get("root_pane")
            .ok_or_else(|| HerdrError::Protocol("tab.create missing root_pane".into()))?;
        let tab_id = id_str(tab.get("tab_id"))?;
        let pane_id = id_str(pane.get("pane_id"))?;
        let terminal_id = id_str(pane.get("terminal_id"))?;
        if id_str(tab.get("workspace_id"))? != workspace_id {
            return Err(
                HerdrError::Protocol("tab.create returned tab in wrong workspace".into()).into(),
            );
        }
        Ok(Target {
            server_identity: identity,
            workspace_id,
            tab_id,
            pane_id,
            terminal_id,
            agent_name: derive_agent_name(&run.id),
        })
    }

    /// Verify the pane still exists and matches the pinned identity before a
    /// mutation is directed at it.
    async fn verify_pane(&self, target: &Target) -> Result<Value> {
        let res = match self
            .call(
                &target.server_identity,
                "pane.get",
                json!({ "pane_id": target.pane_id }),
            )
            .await
        {
            Ok(res) => res,
            Err(e) => return Err(classify_remote_absence(e)),
        };
        let pane = res
            .get("pane")
            .ok_or_else(|| HerdrError::Protocol("pane.get missing pane".into()))?;
        check_pane_identity(pane, target)?;
        Ok(pane.clone())
    }

    /// Start a fresh interactive omp conversation in the run pane, working in
    /// `cwd`. Always a new conversation: `--goal`, `--print`, yolo/continue
    /// flags are never passed; the parent's overlay file pins `autoResume: false`.
    pub async fn start_agent(
        &self,
        target: &Target,
        task: &Task,
        cwd: &Path,
        overlay_path: &Path,
    ) -> Result<AgentObservation> {
        self.verify_server(&target.server_identity)?;
        let pane = self.verify_pane(target).await?;
        if pane.get("agent").is_some_and(|a| !a.is_null()) {
            // Pane already hosts an agent (e.g. a retried start that landed):
            // refuse rather than stack a second agent on our tab.
            return Err(HerdrError::IdentityChanged("pane already hosts an agent".into()).into());
        }
        let mut args = vec![
            "--cwd".to_string(),
            canonical_str(cwd)?,
            "--config".to_string(),
            path_str(overlay_path)?.to_string(),
        ];
        if let Some(model) = &task.model {
            args.push("--model".to_string());
            args.push(model.clone());
        }
        if let Some(thinking) = &task.thinking {
            args.push("--thinking".to_string());
            args.push(thinking.clone());
        }
        self.start_in_shell(target, args, None).await
    }

    async fn start_in_shell(
        &self,
        target: &Target,
        args: Vec<String>,
        expected: Option<&NativeSession>,
    ) -> Result<AgentObservation> {
        let deadline = tokio::time::Instant::now() + AGENT_START_READY_TIMEOUT;
        let params = json!({
            "name": target.agent_name,
            "kind": "omp",
            "pane_id": target.pane_id,
            "args": args,
            "timeout_ms": AGENT_START_TIMEOUT_MS,
        });
        // Last pre-queue rejection, reported instead of a bare timeout so a
        // persistent cause (e.g. a closed pty) stays diagnosable.
        let mut rejection: Option<eyre::Report> = None;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(rejection
                    .unwrap_or_else(|| HerdrError::Timeout(AGENT_START_READY_TIMEOUT).into()));
            }
            match self
                .call_with(
                    &target.server_identity,
                    "agent.start",
                    &params,
                    remaining.min(AGENT_START_CALL_TIMEOUT),
                )
                .await
            {
                Ok(response) => {
                    let agent = started_agent(&response)?;
                    check_agent_identity(&agent, target)?;
                    return self
                        .wait_ready(
                            target,
                            expected,
                            deadline.saturating_duration_since(tokio::time::Instant::now()),
                        )
                        .await;
                }
                Err(error)
                    if matches!(
                        error.downcast_ref::<HerdrError>(),
                        Some(HerdrError::Remote { code, .. })
                            if code == "agent_pane_busy" || code == "agent_start_input_failed"
                    ) =>
                {
                    // Native Herdr rejects both before sending any input:
                    // busy while shell startup commands run, input_failed when
                    // macOS canonical mode would truncate the command line
                    // before the shell's line editor takes over the tty.
                    rejection = Some(error);
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    let pane = self.verify_pane(target).await?;
                    if pane.get("agent").is_some_and(|agent| !agent.is_null()) {
                        return Err(
                            HerdrError::IdentityChanged("pane became occupied".into()).into()
                        );
                    }
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// A raw start response only acknowledges a queued launch. Poll without
    /// resending input until the same named occupant is genuinely interactive.
    async fn wait_ready(
        &self,
        target: &Target,
        expected: Option<&NativeSession>,
        timeout: Duration,
    ) -> Result<AgentObservation> {
        let wait = async {
            loop {
                let res = match self
                    .call(
                        &target.server_identity,
                        "agent.get",
                        json!({ "target": target.agent_name }),
                    )
                    .await
                {
                    Ok(res) => res,
                    Err(e) if is_remote_absence(&e) => {
                        return match self.classify_absent_agent(target).await? {
                            Observation::Gone => Err(HerdrError::Gone.into()),
                            Observation::Exited => Err(HerdrError::Exited.into()),
                            Observation::IdentityChanged => {
                                Err(HerdrError::IdentityChanged("startup occupant".into()).into())
                            }
                            Observation::Live(_) => Err(HerdrError::Protocol(
                                "absence classification returned a live agent".into(),
                            )
                            .into()),
                        };
                    }
                    Err(e) => return Err(e),
                };
                let agent = res
                    .get("agent")
                    .ok_or_else(|| HerdrError::Protocol("agent.get missing agent".into()))?;
                if let Some(observation) = ready_agent(agent, target, expected)? {
                    return Ok(observation);
                }
                tokio::time::sleep(AGENT_START_POLL_INTERVAL).await;
            }
        };
        tokio::time::timeout(timeout, wait)
            .await
            .map_err(|_| HerdrError::Timeout(timeout))?
    }

    /// Submit a prompt to the run agent with the native activity gate:
    /// `until` includes `working` so success proves Herdr observed agent
    /// activity, not just pasted bytes; a blocked agent is rejected before any
    /// input is sent (`agent_blocked` remote error). Sent exactly once — a
    /// timeout or transport error is ambiguous and never retried.
    pub async fn prompt(&self, target: &Target, text: &str) -> Result<()> {
        self.verify_server(&target.server_identity)?;
        self.require_live(target, None).await?;
        let res = self
            .call(
                &target.server_identity,
                "agent.prompt",
                json!({
                    "target": target.agent_name,
                    "text": text,
                    "wait": {
                        "until": ["working", "blocked", "idle", "done"],
                        "timeout_ms": PROMPT_GATE_TIMEOUT_MS,
                    },
                }),
            )
            .await?;
        if res.get("type").and_then(Value::as_str) != Some("agent_prompted") {
            return Err(
                HerdrError::Protocol(format!("unexpected agent.prompt result: {res}")).into(),
            );
        }
        Ok(())
    }

    /// Resolve the run agent and check its pinned identity. `expected`
    /// restricts the native conversation identity (agent/kind/value) when set.
    pub async fn observe(
        &self,
        target: &Target,
        expected: Option<&NativeSession>,
    ) -> Result<Observation> {
        if let Err(e) = self.verify_server(&target.server_identity) {
            return match e.downcast_ref::<HerdrError>() {
                Some(HerdrError::ServerChanged) => Ok(Observation::IdentityChanged),
                _ => Err(e),
            };
        }
        let res = match self
            .call(
                &target.server_identity,
                "agent.get",
                json!({ "target": target.agent_name }),
            )
            .await
        {
            Ok(res) => res,
            Err(e) => {
                if is_remote_absence(&e) {
                    // The named agent no longer resolves. Classify gone vs
                    // foreign-occupant via the pane that should host it.
                    return self.classify_absent_agent(target).await;
                }
                return Err(e);
            }
        };
        let agent = res
            .get("agent")
            .ok_or_else(|| HerdrError::Protocol("agent.get missing agent".into()))?;
        if let Err(e) = check_agent_identity(agent, target) {
            return match e.downcast_ref::<HerdrError>() {
                Some(HerdrError::IdentityChanged(_)) => Ok(Observation::IdentityChanged),
                _ => Err(e),
            };
        }
        if check_session(agent.get("agent_session"), expected).is_err() {
            return Ok(Observation::IdentityChanged);
        }
        Ok(Observation::Live(AgentObservation {
            status: agent
                .get("agent_status")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string(),
            native_session: native_session_of(agent.get("agent_session")),
        }))
    }

    /// `agent.get` failed for the name: determine whether our agent is gone or
    /// something foreign occupies the pinned pane.
    async fn classify_absent_agent(&self, target: &Target) -> Result<Observation> {
        let res = match self
            .call(
                &target.server_identity,
                "pane.get",
                json!({ "pane_id": target.pane_id }),
            )
            .await
        {
            Ok(res) => res,
            Err(e) if is_remote_absence(&e) => return Ok(Observation::Gone),
            Err(e) => return Err(e),
        };
        let pane = res
            .get("pane")
            .ok_or_else(|| HerdrError::Protocol("pane.get missing pane".into()))?;
        if let Err(e) = check_pane_identity(pane, target) {
            return match e.downcast_ref::<HerdrError>() {
                Some(HerdrError::IdentityChanged(_)) => Ok(Observation::IdentityChanged),
                _ => Err(e),
            };
        }
        if pane.get("agent").is_some_and(|agent| !agent.is_null()) {
            // A different agent now occupies our pane.
            return Ok(Observation::IdentityChanged);
        }
        // Original terminal, our pane, agent gone: omp exited to its shell.
        Ok(Observation::Exited)
    }

    /// Fail unless the run agent resolves with pinned identity (and `expected`
    /// native session when supplied).
    async fn require_live(&self, target: &Target, expected: Option<&NativeSession>) -> Result<()> {
        match self.observe(target, expected).await? {
            Observation::Live(_) => Ok(()),
            Observation::Gone => Err(HerdrError::Gone.into()),
            Observation::Exited => Err(HerdrError::Exited.into()),
            Observation::IdentityChanged => {
                Err(HerdrError::IdentityChanged("agent or native session".into()).into())
            }
        }
    }

    /// Recover a target after an ambiguous startup (tab.create may or may not
    /// have landed). Purely read-only: finds the unique tab labelled
    /// `reveil:<run.id>:<run.segment>` in any workspace and verifies it still has exactly
    /// one pane. Returns `None` when no such tab exists.
    pub async fn recover_target(&self, run: &RunRecord) -> Result<Option<Target>> {
        let identity = self.identity()?;
        let label = run_tab_label(&run.id, run.segment);
        let res = self.call(&identity, "workspace.list", json!({})).await?;
        let workspaces = res
            .get("workspaces")
            .and_then(Value::as_array)
            .ok_or_else(|| HerdrError::Protocol("workspace.list missing workspaces".into()))?;
        let mut found: Option<(String, String)> = None; // (workspace_id, tab_id)
        for ws in workspaces {
            let Some(ws_id) = ws.get("workspace_id").and_then(Value::as_str) else {
                continue;
            };
            let tabs = self
                .call(&identity, "tab.list", json!({ "workspace_id": ws_id }))
                .await?
                .get("tabs")
                .cloned()
                .unwrap_or(Value::Null);
            let Some(tabs) = tabs.as_array() else {
                continue;
            };
            for tab in tabs {
                let matches_label =
                    tab.get("label").and_then(Value::as_str) == Some(label.as_str());
                if matches_label {
                    if found.is_some() {
                        return Err(HerdrError::Ambiguous(format!(
                            "multiple tabs labelled {label:?}"
                        ))
                        .into());
                    }
                    found = Some((ws_id.to_string(), id_str(tab.get("tab_id"))?));
                }
            }
        }
        let Some((workspace_id, tab_id)) = found else {
            return Ok(None);
        };
        let panes = self
            .call(
                &identity,
                "pane.list",
                json!({ "workspace_id": workspace_id }),
            )
            .await?
            .get("panes")
            .cloned()
            .unwrap_or(Value::Null);
        let panes = panes
            .as_array()
            .ok_or_else(|| HerdrError::Protocol("pane.list missing panes".into()))?;
        let mut tab_panes = panes
            .iter()
            .filter(|p| p.get("tab_id").and_then(Value::as_str) == Some(tab_id.as_str()));
        let (Some(pane), None) = (tab_panes.next(), tab_panes.next()) else {
            return Err(HerdrError::Ambiguous(format!(
                "tab {tab_id} does not have exactly one pane"
            ))
            .into());
        };
        Ok(Some(Target {
            server_identity: identity,
            workspace_id,
            tab_id,
            pane_id: id_str(pane.get("pane_id"))?,
            terminal_id: id_str(pane.get("terminal_id"))?,
            agent_name: derive_agent_name(&run.id),
        }))
    }

    /// Resume the saved native omp conversation in the run pane. Reuses the
    /// existing agent when it is already ours; otherwise starts
    /// `omp --resume <ref>` in the empty shell pane. Never starts a fresh
    /// conversation when the saved session is missing or mismatched.
    pub async fn resume_agent(
        &self,
        target: &Target,
        run: &RunRecord,
        cwd: &Path,
        overlay_path: &Path,
    ) -> Result<AgentObservation> {
        self.verify_server(&target.server_identity)?;
        let expected = run
            .native_session
            .as_ref()
            .filter(|s| s.agent == "omp")
            .ok_or(HerdrError::NoNativeSession)?;
        // If the agent is already live and matches identity + session, reuse it.
        match self.observe(target, Some(expected)).await? {
            Observation::Live(_) => {
                return self
                    .wait_ready(target, Some(expected), AGENT_START_READY_TIMEOUT)
                    .await;
            }
            // Restart the saved session in the same original shell pane.
            Observation::Exited => {}
            Observation::Gone => return Err(HerdrError::Gone.into()),
            Observation::IdentityChanged => {
                return Err(HerdrError::IdentityChanged("live agent or session".into()).into());
            }
        }
        // Agent is gone. The pane must still be ours, at the same terminal,
        // and not occupied by anything else.
        let pane = self.verify_pane(target).await?;
        if pane.get("agent").is_some_and(|a| !a.is_null()) {
            return Err(
                HerdrError::IdentityChanged("pane occupied by another agent".into()).into(),
            );
        }
        let args = vec![
            "--cwd".to_string(),
            canonical_str(cwd)?,
            "--config".to_string(),
            path_str(overlay_path)?.to_string(),
            "--resume".to_string(),
            expected.value.clone(),
        ];
        self.start_in_shell(target, args, Some(expected)).await
    }

    /// Interrupt the run agent with one `esc`, after identity checks. Omp
    /// aborts the active turn on Escape; `ctrl+c` only clears its editor.
    /// Never picks a dialog option: on an open dialog Escape dismisses it,
    /// which omp treats as a refusal, and does not abort the turn itself.
    pub async fn interrupt(&self, target: &Target, expected: Option<&NativeSession>) -> Result<()> {
        self.verify_server(&target.server_identity)?;
        self.require_live(target, expected).await?;
        self.call(
            &target.server_identity,
            "agent.send_keys",
            json!({ "target": target.agent_name, "keys": ["esc"] }),
        )
        .await?;
        Ok(())
    }

    /// Close the run tab after verifying it is exactly ours: same server,
    /// same tab/workspace, the single pinned pane, and (when an agent is
    /// still present) matching agent + native session identity. No force and
    /// no group closure.
    pub async fn close_tab(&self, target: &Target, expected: Option<&NativeSession>) -> Result<()> {
        self.verify_server(&target.server_identity)?;
        let res = match self
            .call(
                &target.server_identity,
                "tab.get",
                json!({ "tab_id": target.tab_id }),
            )
            .await
        {
            Ok(res) => res,
            Err(e) => return Err(classify_remote_absence(e)),
        };
        let tab = res
            .get("tab")
            .ok_or_else(|| HerdrError::Protocol("tab.get missing tab".into()))?;
        if tab.get("workspace_id").and_then(Value::as_str) != Some(target.workspace_id.as_str()) {
            return Err(HerdrError::IdentityChanged("tab workspace".into()).into());
        }
        let panes = self
            .call(
                &target.server_identity,
                "pane.list",
                json!({ "workspace_id": target.workspace_id }),
            )
            .await?
            .get("panes")
            .cloned()
            .unwrap_or(Value::Null);
        let panes = panes
            .as_array()
            .ok_or_else(|| HerdrError::Protocol("pane.list missing panes".into()))?;
        let tab_panes: Vec<&Value> = panes
            .iter()
            .filter(|p| p.get("tab_id").and_then(Value::as_str) == Some(target.tab_id.as_str()))
            .collect();
        if tab_panes.len() != 1 || id_str(tab_panes[0].get("pane_id"))? != target.pane_id {
            return Err(HerdrError::IdentityChanged("tab pane set".into()).into());
        }
        check_pane_identity(tab_panes[0], target)?;
        // If an agent still holds the pane it must be ours with matching
        // session; a foreign agent blocks closure.
        match self.observe(target, expected).await? {
            // Exited is fine: the pane is still ours at an idle shell.
            Observation::Live(_) | Observation::Exited | Observation::Gone => {}
            Observation::IdentityChanged => {
                return Err(HerdrError::IdentityChanged("agent".into()).into());
            }
        }
        let res = self
            .call(
                &target.server_identity,
                "tab.close",
                json!({ "tab_id": target.tab_id }),
            )
            .await?;
        if res.get("type").and_then(Value::as_str) != Some("ok") {
            return Err(HerdrError::Protocol(format!("unexpected tab.close result: {res}")).into());
        }
        Ok(())
    }

    /// Send a Herdr notification (scheduler failures, timeouts and runs that
    /// end waiting for a human). Returns why Herdr did not show it, such as
    /// `busy` while another toast is up or `rate_limited` within a second of
    /// the previous one; `None` means it was shown.
    pub async fn notify(&self, message: &str, target: Option<&Target>) -> Result<Option<String>> {
        let identity = match target {
            Some(t) => t.server_identity.clone(),
            None => self.identity()?,
        };
        let body = match target {
            Some(t) => {
                let label = self
                    .call(&identity, "tab.get", json!({ "tab_id": t.tab_id }))
                    .await
                    .ok()
                    .and_then(|r| {
                        r.get("tab")
                            .and_then(|t| t.get("label"))
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
                    .unwrap_or_else(|| t.tab_id.clone());
                format!("{message}\n({label})")
            }
            None => message.to_string(),
        };
        let res = self
            .call(
                &identity,
                "notification.show",
                json!({ "title": "reveil", "body": body, "sound": "request" }),
            )
            .await?;
        if res.get("type").and_then(Value::as_str) != Some("notification_show") {
            return Err(HerdrError::Protocol(format!(
                "unexpected notification.show result: {res}"
            ))
            .into());
        }
        if res.get("shown").and_then(Value::as_bool).unwrap_or(false) {
            return Ok(None);
        }
        Ok(Some(
            res.get("reason")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string(),
        ))
    }

    /// Subscribe to global lifecycle events and forward one invalidation
    /// signal per received event on `sender`. Holds a single connection;
    /// sends a final signal on `events_lost` or disconnect, then returns so
    /// the caller can reconnect and take an authoritative snapshot. No
    /// mutations ever travel this connection, so there is nothing to retry.
    pub async fn subscribe(&self, sender: mpsc::Sender<()>) -> Result<()> {
        let identity = self.identity()?;
        let mut conn = self.connect(&identity).await?;
        let subscriptions: Vec<Value> = GLOBAL_SUBSCRIPTIONS
            .iter()
            .map(|t| json!({ "type": t }))
            .collect();
        let res = conn
            .call(
                "events.subscribe",
                json!({ "subscriptions": subscriptions }),
                SUBSCRIBE_ACK_TIMEOUT,
            )
            .await?;
        if res.get("type").and_then(Value::as_str) != Some("subscription_started") {
            return Err(
                HerdrError::Protocol(format!("unexpected events.subscribe result: {res}")).into(),
            );
        }
        // The caller's previous snapshot may predate this connection's ACK.
        match sender.try_send(()) {
            Ok(()) | Err(mpsc::error::TrySendError::Full(())) => {}
            Err(mpsc::error::TrySendError::Closed(())) => return Ok(()),
        }
        let mut buf = Vec::new();
        let outcome = loop {
            match read_line(&mut conn.reader, &mut buf).await {
                Ok(None) => break Err(eyre!("herdr event stream closed")),
                Ok(Some(())) => {}
                Err(e) => break Err(e),
            }
            let line: Value = match serde_json::from_slice(&buf) {
                Ok(v) => v,
                Err(e) => {
                    break Err(HerdrError::Protocol(format!("invalid event JSON: {e}")).into());
                }
            };
            if let Some(err) = line.get("error") {
                let code = err.get("code").and_then(Value::as_str).unwrap_or("unknown");
                let message = err
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                break Err(HerdrError::Remote {
                    code: code.to_string(),
                    message,
                }
                .into());
            }
            if line.get("event").is_some() {
                // Full channel = invalidation already pending; coalesce.
                // Closed channel = nobody left to notify; exit quietly.
                match sender.try_send(()) {
                    Ok(()) | Err(mpsc::error::TrySendError::Full(())) => {}
                    Err(mpsc::error::TrySendError::Closed(())) => return Ok(()),
                }
            }
            // Unknown lines (keepalives, future envelope kinds) are ignored.
        };
        // Signal once more so the caller reconciles after a dropped tail.
        let _ = sender.try_send(());
        outcome
    }
}

/// Subscription entry types with no required scope fields; covers every
/// invalidation the daemon needs. `pane.agent_status_changed` requires a
/// concrete pane_id and is intentionally not global — the daemon polls
/// `observe` for status instead.
const GLOBAL_SUBSCRIPTIONS: &[&str] = &[
    "workspace.closed",
    "worktree.created",
    "worktree.opened",
    "worktree.removed",
    "tab.created",
    "tab.closed",
    "tab.renamed",
    "tab.moved",
    "pane.created",
    "pane.closed",
    "pane.updated",
    "pane.moved",
    "pane.exited",
    "pane.agent_detected",
    "layout.updated",
];

struct Conn {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
    seq: u64,
    path: PathBuf,
}

impl Conn {
    /// Write one request, await exactly one matching response. Never retried:
    /// a timeout after writing means delivery is uncertain by definition.
    async fn call(
        &mut self,
        method: &str,
        params: impl serde::Serialize,
        timeout: Duration,
    ) -> Result<Value> {
        #[derive(serde::Serialize)]
        struct Request<'a, T> {
            id: &'a str,
            method: &'a str,
            params: T,
        }
        self.seq += 1;
        let id = format!("rv-{}", self.seq);
        let payload = serde_json::to_string(&Request {
            id: &id,
            method,
            params,
        })?;
        if payload.len() >= MAX_LINE {
            return Err(HerdrError::Protocol("request exceeds line bound".into()).into());
        }
        let path = self.path.clone();
        let work = async {
            self.writer.write_all(payload.as_bytes()).await?;
            self.writer.write_all(b"\n").await?;
            self.writer.flush().await?;
            let mut buf = Vec::new();
            loop {
                if read_line(&mut self.reader, &mut buf).await?.is_none() {
                    return Err(
                        HerdrError::Protocol("connection closed before response".into()).into(),
                    );
                }
                match classify_line(&buf, &id)? {
                    Line::Result(v) => return Ok(v),
                    Line::Remote { code, message } => {
                        return Err(HerdrError::Remote { code, message }.into());
                    }
                    Line::Ignore => {}
                }
                buf.clear();
            }
        };
        tokio::time::timeout(timeout, work)
            .await
            .map_err(|_| HerdrError::Timeout(timeout))?
            .map_err(|e: eyre::Report| match e.downcast::<std::io::Error>() {
                Ok(io) => HerdrError::Transport { path, source: io }.into(),
                Err(e) => e,
            })
    }
}

enum Line {
    Result(Value),
    Remote { code: String, message: String },
    Ignore,
}

/// Classify one received line against the outstanding request id.
fn classify_line(buf: &[u8], want_id: &str) -> Result<Line> {
    let v: Value = serde_json::from_slice(buf)
        .map_err(|e| HerdrError::Protocol(format!("invalid response JSON: {e}")))?;
    let id = v.get("id").and_then(Value::as_str).unwrap_or("");
    if let Some(err) = v.get("error") {
        // Parse-level errors carry an empty id; still ours to report.
        if !id.is_empty() && id != want_id {
            return Err(HerdrError::Protocol(format!(
                "error response id {id:?} does not match request {want_id:?}"
            ))
            .into());
        }
        let code = err
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let message = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        return Ok(Line::Remote { code, message });
    }
    if let Some(result) = v.get("result") {
        if id != want_id {
            return Err(HerdrError::Protocol(format!(
                "response id {id:?} does not match request {want_id:?}"
            ))
            .into());
        }
        return Ok(Line::Result(result.clone()));
    }
    Ok(Line::Ignore)
}

/// Read one `\n`-terminated line, including its delimiter in MAX_LINE.
/// Clean EOF before any bytes returns `None`; an unterminated frame is invalid.
async fn read_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
) -> Result<Option<()>> {
    buf.clear();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return if buf.is_empty() {
                Ok(None)
            } else {
                Err(
                    HerdrError::Protocol("connection closed with unterminated response".into())
                        .into(),
                )
            };
        }
        let delimiter = available.iter().position(|b| *b == b'\n');
        let count = delimiter.map_or(available.len(), |position| position + 1);
        if count > MAX_LINE - buf.len() {
            return Err(HerdrError::Protocol("response exceeds line bound".into()).into());
        }
        if count > buf.capacity() - buf.len() {
            let capacity = buf
                .capacity()
                .saturating_mul(2)
                .max(buf.len() + count)
                .min(MAX_LINE);
            buf.reserve_exact(capacity - buf.len());
        }
        buf.extend_from_slice(&available[..count]);
        reader.consume(count);
        if delimiter.is_some() {
            return Ok(Some(()));
        }
        if buf.len() == MAX_LINE {
            return Err(HerdrError::Protocol("response exceeds line bound".into()).into());
        }
    }
}

fn valid_session_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn herdr_config_dir() -> PathBuf {
    // HERDR_CONFIG_PATH selects settings only; native session sockets stay
    // under Herdr's runtime/config root, including when XDG_CONFIG_HOME is set.
    let config_root = if let Ok(root) = std::env::var("XDG_CONFIG_HOME") {
        PathBuf::from(root)
    } else if let Ok(home) = std::env::var("HOME") {
        PathBuf::from(home).join(".config")
    } else {
        std::env::temp_dir()
    };
    config_root.join("herdr")
}
/// Socket path for a validated session name under the Herdr config dir:
/// `default` uses the top-level socket, named sessions live under sessions/.
fn session_socket_path(config_dir: &Path, session: &str) -> PathBuf {
    if session == "default" {
        config_dir.join("herdr.sock")
    } else {
        config_dir.join("sessions").join(session).join("herdr.sock")
    }
}

/// dev/ino/ctime-ns fingerprint of the socket node: a restarted or replaced
/// server gets a new inode/ctime even when version and protocol match.
fn server_identity(path: &Path) -> std::io::Result<String> {
    let md = std::fs::metadata(path)?;
    if !md.file_type().is_socket() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{} is not a socket", path.display()),
        ));
    }
    Ok(format!(
        "{}:{}:{}:{}",
        md.dev(),
        md.ino(),
        md.ctime(),
        md.ctime_nsec()
    ))
}

fn run_tab_label(run_id: &str, segment: u32) -> String {
    format!("reveil:{run_id}:{segment}")
}

/// `rv-<lowercase ULID>` — 29 chars, inside `[a-z][a-z0-9_-]{0,31}`. For a
/// non-ULID run id, sanitizes deterministically so recovery still matches.
fn derive_agent_name(run_id: &str) -> String {
    let mut cleaned: String = run_id
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(26)
        .collect();
    if cleaned.is_empty() {
        cleaned.push('x');
    }
    format!("rv-{cleaned}")
}

fn path_str(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| eyre!("non-UTF-8 path {}", path.display()))
}

fn canonical_str(path: &Path) -> Result<String> {
    let p =
        std::fs::canonicalize(path).wrap_err_with(|| format!("canonicalize {}", path.display()))?;
    Ok(path_str(&p)?.to_string())
}

/// String form of an id field that may be a JSON string or number
/// (Target.terminal_id can stringify a native numeric terminal id).
fn id_str(v: Option<&Value>) -> Result<String> {
    match v {
        Some(Value::String(s)) => Ok(s.clone()),
        Some(Value::Number(n)) => Ok(n.to_string()),
        _ => Err(HerdrError::Protocol("missing or malformed id field".into()).into()),
    }
}

fn started_agent(res: &Value) -> Result<Value> {
    if res.get("type").and_then(Value::as_str) != Some("agent_started") {
        return Err(HerdrError::Protocol(format!("unexpected agent.start result: {res}")).into());
    }
    Ok(res
        .get("agent")
        .ok_or_else(|| HerdrError::Protocol("agent.start missing agent".into()))?
        .clone())
}
/// Build an AgentObservation from a verified AgentInfo after an agent.start
/// or resume: the returned agent must be exactly the pinned occupant.
fn agent_observation(agent: &Value, target: &Target) -> Result<AgentObservation> {
    check_agent_identity(agent, target)?;
    Ok(AgentObservation {
        status: agent
            .get("agent_status")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string(),
        native_session: native_session_of(agent.get("agent_session")),
    })
}

/// Omp must have cleared launch_pending and reached an interactive idle/done
/// state. A queued launch, work in progress, or unknown detection is not ready.
fn ready_agent(
    agent: &Value,
    target: &Target,
    expected: Option<&NativeSession>,
) -> Result<Option<AgentObservation>> {
    check_agent_identity(agent, target)?;
    let status = agent
        .get("agent_status")
        .and_then(Value::as_str)
        .ok_or_else(|| HerdrError::Protocol("agent missing agent_status".into()))?;
    let pending = agent_flag(agent, "launch_pending")?;
    let interactive = agent_flag(agent, "interactive_ready")?;
    match status {
        "blocked" => Err(HerdrError::Remote {
            code: "agent_not_ready".into(),
            message: "agent is blocked during startup and is not ready for prompts".into(),
        }
        .into()),
        "idle" | "done" if !pending && interactive => {
            let Some(session) = agent.get("agent_session").filter(|value| !value.is_null()) else {
                return Ok(None);
            };
            if session.get("agent").and_then(Value::as_str) != Some("omp")
                || !matches!(
                    session.get("kind").and_then(Value::as_str),
                    Some("path" | "id")
                )
                || !session
                    .get("value")
                    .and_then(Value::as_str)
                    .is_some_and(|value| !value.is_empty())
                || session.get("source").and_then(Value::as_str).is_none()
            {
                return Err(HerdrError::Protocol(
                    "agent has no usable omp session reference".into(),
                )
                .into());
            }
            check_session(agent.get("agent_session"), expected)?;
            agent_observation(agent, target).map(Some)
        }
        "idle" | "done" if !pending => Err(HerdrError::Exited.into()),
        "idle" | "done" | "working" | "unknown" => Ok(None),
        _ => Err(HerdrError::Protocol(format!("invalid agent status {status:?}")).into()),
    }
}

fn agent_flag(agent: &Value, field: &str) -> Result<bool> {
    match agent.get(field) {
        None => Ok(false),
        Some(value) => value
            .as_bool()
            .ok_or_else(|| HerdrError::Protocol(format!("invalid agent boolean {field}")).into()),
    }
}

/// Identity guard on a returned AgentInfo: every pinned id must match.
fn check_agent_identity(agent: &Value, target: &Target) -> Result<()> {
    for (field, expected) in [
        ("pane_id", target.pane_id.as_str()),
        ("terminal_id", target.terminal_id.as_str()),
        ("workspace_id", target.workspace_id.as_str()),
        ("tab_id", target.tab_id.as_str()),
    ] {
        let actual = id_str(agent.get(field))?;
        if actual != expected {
            return Err(HerdrError::IdentityChanged(format!("agent {field}")).into());
        }
    }
    for (field, expected) in [("name", target.agent_name.as_str()), ("agent", "omp")] {
        if field == "agent" && agent.get(field).is_none() && agent_flag(agent, "launch_pending")? {
            continue;
        }
        let actual = agent
            .get(field)
            .ok_or_else(|| HerdrError::Protocol(format!("agent missing {field}")))?;
        if actual.as_str() != Some(expected) {
            return Err(HerdrError::IdentityChanged(format!("agent {field}")).into());
        }
    }
    Ok(())
}

/// Identity guard on a returned PaneInfo (same pinned ids, minus the agent).
fn check_pane_identity(pane: &Value, target: &Target) -> Result<()> {
    for (field, expected) in [
        ("pane_id", target.pane_id.as_str()),
        ("terminal_id", target.terminal_id.as_str()),
        ("workspace_id", target.workspace_id.as_str()),
        ("tab_id", target.tab_id.as_str()),
    ] {
        let actual = id_str(pane.get(field))?;
        if actual != expected {
            return Err(HerdrError::IdentityChanged(format!("pane {field}")).into());
        }
    }
    Ok(())
}

/// Conversation identity is agent+kind+value; `source` is reporter metadata
/// and does not affect which native session a reference names.
fn same_native_session(a: &NativeSession, b: &NativeSession) -> bool {
    a.agent == b.agent && a.kind == b.kind && a.value == b.value
}

fn native_session_of(v: Option<&Value>) -> Option<NativeSession> {
    let v = v?;
    if v.is_null() {
        return None;
    }
    Some(NativeSession {
        source: v.get("source").and_then(Value::as_str)?.to_string(),
        agent: v.get("agent").and_then(Value::as_str)?.to_string(),
        kind: v.get("kind").and_then(Value::as_str)?.to_string(),
        value: v.get("value").and_then(Value::as_str)?.to_string(),
    })
}

fn check_session(current: Option<&Value>, expected: Option<&NativeSession>) -> Result<()> {
    let current = native_session_of(current);
    match (expected, current) {
        (None, _) => Ok(()),
        (Some(e), Some(c)) if same_native_session(e, &c) => Ok(()),
        (Some(_), None) => {
            Err(HerdrError::Protocol("native session identity is unavailable".into()).into())
        }
        (Some(_), _) => Err(HerdrError::IdentityChanged("native session".into()).into()),
    }
}

/// Only native resource-absence codes prove a target no longer exists.
/// Protocol, availability, parameter and transport failures remain uncertain.
fn is_remote_absence(e: &eyre::Report) -> bool {
    matches!(
        e.downcast_ref::<HerdrError>(),
        Some(HerdrError::Remote { code, .. })
            if matches!(code.as_str(), "agent_not_found" | "pane_not_found" | "tab_not_found")
    )
}

fn classify_remote_absence(e: eyre::Report) -> eyre::Report {
    if is_remote_absence(&e) {
        HerdrError::Gone.into()
    } else {
        e
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;
    use tokio::net::UnixListener;

    fn fixture() -> (tempfile::TempDir, Herdr, UnixListener, Target) {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("api.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let herdr = Herdr {
            inner: Arc::new(Inner {
                session: "test".into(),
                socket,
            }),
        };
        let target = Target {
            server_identity: herdr.identity().unwrap(),
            ..target()
        };
        (dir, herdr, listener, target)
    }

    fn task(repo: &Path) -> Task {
        Task {
            id: "test".into(),
            description: String::new(),
            enabled: true,
            prompt: String::new(),
            repo: repo.to_path_buf(),
            base_remote: "origin".into(),
            base_branch: "main".into(),
            timezone: "UTC".into(),
            timeout_secs: 60,
            model: None,
            thinking: None,
            advisor_model: None,
            rrule: "FREQ=DAILY".into(),
            dtstart: "2026-01-01T00:00:00".into(),
            preflight: Vec::new(),
            worktree_preflight: Vec::new(),
            reschedule: None,
            usage_defer: true,
        }
    }

    fn run(repo: &Path) -> RunRecord {
        let now = chrono::Utc::now();
        RunRecord {
            id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".into(),
            task_id: "test".into(),
            scheduled_at: now,
            created_at: now,
            updated_at: now,
            started_at: None,
            first_started_at: None,
            finished_at: None,
            status: crate::model::RunStatus::Starting,
            repo: repo.to_path_buf(),
            timeout_secs: 60,
            herdr_session: "test".into(),
            branch: String::new(),
            worktree: None,
            cleanup: None,
            result_path: repo.join("result.json"),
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
            awaiting_stop: false,
            interrupt_sent: false,
            manual: false,
            rescheduled: false,
            backend: crate::model::BackendKind::Herdr,
            preflight_key: None,
        }
    }

    async fn request(listener: &UnixListener, method: &str) -> (BufReader<UnixStream>, Value) {
        let (stream, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .expect("client did not issue the expected request")
            .unwrap();
        let mut reader = BufReader::new(stream);
        let mut buf = Vec::new();
        assert!(read_line(&mut reader, &mut buf).await.unwrap().is_some());
        let request: Value = serde_json::from_slice(&buf).unwrap();
        assert_eq!(request["method"], method);
        (reader, request)
    }

    async fn respond(reader: &mut BufReader<UnixStream>, request: &Value, body: Value) {
        let mut response = body;
        response["id"] = request["id"].clone();
        let line = response.to_string();
        reader.get_mut().write_all(line.as_bytes()).await.unwrap();
        reader.get_mut().write_all(b"\n").await.unwrap();
    }

    fn shell_pane() -> Value {
        json!({
            "pane_id": "w1:p9",
            "terminal_id": "term_42",
            "workspace_id": "w1",
            "tab_id": "w1:t5",
            "agent_status": "unknown",
            "focused": false,
            "revision": 1
        })
    }

    fn target() -> Target {
        Target {
            server_identity: "1:2:3:4".into(),
            workspace_id: "w1".into(),
            tab_id: "w1:t5".into(),
            pane_id: "w1:p9".into(),
            terminal_id: "term_42".into(),
            agent_name: "rv-01arz3ndektsv4rrffq69g5fav".into(),
        }
    }

    fn agent_json(pane: &str, term: &str, ws: &str, tab: &str) -> Value {
        json!({
            "agent": "omp",
            "name": target().agent_name,
            "agent_status": "idle",
            "interactive_ready": true,
            "pane_id": pane,
            "terminal_id": term,
            "workspace_id": ws,
            "tab_id": tab,
            "agent_session": {
                "source": "herdr:omp",
                "agent": "omp",
                "kind": "id",
                "value": "sess-123"
            }
        })
    }

    #[test]
    fn session_names() {
        assert!(valid_session_name("default"));
        assert!(valid_session_name("work.space_1-x"));
        for bad in ["", ".", "..", "a/b", "a b", "a\0b", "é"] {
            assert!(!valid_session_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn socket_path_mapping() {
        let dir = Path::new("/cfg/herdr");
        assert_eq!(
            session_socket_path(dir, "default"),
            PathBuf::from("/cfg/herdr/herdr.sock")
        );
        assert_eq!(
            session_socket_path(dir, "nightly-1"),
            PathBuf::from("/cfg/herdr/sessions/nightly-1/herdr.sock")
        );
    }

    #[test]
    fn agent_name_is_29_chars_for_ulid() {
        let name = derive_agent_name("01ARZ3NDEKTSV4RRFFQ69G5FAV");
        assert_eq!(name, "rv-01arz3ndektsv4rrffq69g5fav");
        assert_eq!(name.len(), 29);
        assert!(name.starts_with('r'));
        assert!(
            name.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
        );
    }

    #[test]
    fn agent_name_fallback_is_deterministic() {
        assert_eq!(derive_agent_name("Run.With Spaces!"), "rv-runwithspaces");
        assert_eq!(derive_agent_name(""), "rv-x");
    }

    #[test]
    fn classify_result_and_error() {
        let ok = classify_line(br#"{"id":"rv-1","result":{"type":"pong"}}"#, "rv-1").unwrap();
        assert!(matches!(ok, Line::Result(_)));
        let err = classify_line(
            br#"{"id":"rv-1","error":{"code":"not_found","message":"no pane"}}"#,
            "rv-1",
        )
        .unwrap();
        assert!(matches!(err, Line::Remote { .. }));
        let mismatched = classify_line(br#"{"id":"rv-9","result":{"type":"pong"}}"#, "rv-1");
        assert!(mismatched.is_err());
        let Err(mismatched_error) = classify_line(
            br#"{"id":"rv-9","error":{"code":"pane_not_found","message":"no pane"}}"#,
            "rv-1",
        ) else {
            panic!("accepted an unrelated absence error");
        };
        assert!(matches!(
            mismatched_error.downcast_ref::<HerdrError>(),
            Some(HerdrError::Protocol(_))
        ));
        // Error responses with an empty id still surface (parse-level errors).
        let no_id = classify_line(
            br#"{"id":"","error":{"code":"bad_json","message":"x"}}"#,
            "rv-1",
        )
        .unwrap();
        assert!(matches!(no_id, Line::Remote { .. }));
        // Unrelated lines (events) are ignored.
        let ev = classify_line(
            br#"{"event":"tab.closed","data":{"tab_id":"w1:t1"}}"#,
            "rv-1",
        )
        .unwrap();
        assert!(matches!(ev, Line::Ignore));
    }

    #[test]
    fn session_identity_ignores_source() {
        let a = NativeSession {
            source: "herdr:omp".into(),
            agent: "omp".into(),
            kind: "id".into(),
            value: "s1".into(),
        };
        let mut b = a.clone();
        b.source = "plugin:other".into();
        assert!(same_native_session(&a, &b));
        b.value = "s2".into();
        assert!(!same_native_session(&a, &b));
    }

    #[test]
    fn check_session_contract() {
        let expected = NativeSession {
            source: "herdr:omp".into(),
            agent: "omp".into(),
            kind: "id".into(),
            value: "sess-123".into(),
        };
        let cur = json!({"source":"herdr:omp","agent":"omp","kind":"id","value":"sess-123"});
        assert!(check_session(Some(&cur), Some(&expected)).is_ok());
        let drifted = json!({"source":"herdr:omp","agent":"omp","kind":"id","value":"other"});
        assert!(check_session(Some(&drifted), Some(&expected)).is_err());
        assert!(matches!(
            check_session(None, Some(&expected))
                .unwrap_err()
                .downcast_ref::<HerdrError>(),
            Some(HerdrError::Protocol(_))
        ));
        assert!(check_session(None, None).is_ok());
    }

    #[test]
    fn identity_checks_pin_all_ids() {
        let t = target();
        assert!(check_agent_identity(&agent_json("w1:p9", "term_42", "w1", "w1:t5"), &t).is_ok());
        // Numeric terminal ids stringify the same way.
        let mut numeric = agent_json("w1:p9", "term_42", "w1", "w1:t5");
        numeric["terminal_id"] = json!(42);
        let t_num = Target {
            terminal_id: "42".into(),
            ..target()
        };
        assert!(check_agent_identity(&numeric, &t_num).is_ok());
        for (pane, term, ws, tab) in [
            ("w1:pX", "term_42", "w1", "w1:t5"),
            ("w1:p9", "term_99", "w1", "w1:t5"),
            ("w1:p9", "term_42", "w2", "w1:t5"),
            ("w1:p9", "term_42", "w1", "w1:t9"),
        ] {
            assert!(
                check_agent_identity(&agent_json(pane, term, ws, tab), &t).is_err(),
                "{pane}/{term}/{ws}/{tab}"
            );
        }
        for (field, value) in [("name", "foreign"), ("agent", "codex")] {
            let mut foreign = agent_json("w1:p9", "term_42", "w1", "w1:t5");
            foreign[field] = json!(value);
            assert!(matches!(
                check_agent_identity(&foreign, &t)
                    .unwrap_err()
                    .downcast_ref::<HerdrError>(),
                Some(HerdrError::IdentityChanged(_))
            ));
        }
        let mut malformed = agent_json("w1:p9", "term_42", "w1", "w1:t5");
        malformed.as_object_mut().unwrap().remove("terminal_id");
        assert!(matches!(
            check_agent_identity(&malformed, &t)
                .unwrap_err()
                .downcast_ref::<HerdrError>(),
            Some(HerdrError::Protocol(_))
        ));
    }

    #[test]
    fn only_native_absence_codes_map_to_gone() {
        for code in ["agent_not_found", "pane_not_found", "tab_not_found"] {
            let e: eyre::Report = HerdrError::Remote {
                code: code.into(),
                message: "missing".into(),
            }
            .into();
            assert!(matches!(
                classify_remote_absence(e).downcast_ref::<HerdrError>(),
                Some(HerdrError::Gone)
            ));
        }
        for code in [
            "not_found",
            "server_unavailable",
            "protocol_mismatch",
            "invalid_params",
            "agent_target_ambiguous",
        ] {
            let e: eyre::Report = HerdrError::Remote {
                code: code.into(),
                message: "uncertain".into(),
            }
            .into();
            assert!(matches!(
                classify_remote_absence(e).downcast_ref::<HerdrError>(),
                Some(HerdrError::Remote { code: actual, .. }) if actual == code
            ));
        }
        for e in [
            HerdrError::Timeout(CALL_TIMEOUT),
            HerdrError::Protocol("malformed response".into()),
            HerdrError::Transport {
                path: PathBuf::from("/unused"),
                source: std::io::Error::from(std::io::ErrorKind::ConnectionReset),
            },
        ] {
            assert!(!matches!(
                classify_remote_absence(e.into()).downcast_ref::<HerdrError>(),
                Some(HerdrError::Gone)
            ));
        }
    }

    #[tokio::test]
    async fn recovery_selects_only_the_current_creation_attempt() {
        let (dir, herdr, listener, _target) = fixture();
        let mut run = run(dir.path());
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let server = tokio::spawn(async move {
            let workspaces = json!({"workspaces":[{
                "workspace_id":"w1",
                "worktree":{"repo_root":root,"is_linked_worktree":false}
            }]});
            let mut tabs = Vec::new();
            let mut panes = Vec::new();
            for (tab_id, pane_id, terminal_id) in [
                ("w1:t5", "w1:p9", "term_42"),
                ("w1:t6", "w1:p10", "term_43"),
            ] {
                let (mut stream, req) = request(&listener, "workspace.list").await;
                respond(&mut stream, &req, json!({"result":workspaces})).await;
                let (mut stream, req) = request(&listener, "tab.create").await;
                let tab = json!({
                    "workspace_id":"w1",
                    "tab_id":tab_id,
                    "label":req["params"]["label"]
                });
                let mut pane = shell_pane();
                pane["tab_id"] = json!(tab_id);
                pane["pane_id"] = json!(pane_id);
                pane["terminal_id"] = json!(terminal_id);
                respond(
                    &mut stream,
                    &req,
                    json!({"result":{"type":"tab_created","tab":tab,"root_pane":pane}}),
                )
                .await;
                tabs.push(tab);
                panes.push(pane);
            }
            let (mut stream, req) = request(&listener, "workspace.list").await;
            respond(&mut stream, &req, json!({"result":workspaces})).await;
            let (mut stream, req) = request(&listener, "tab.list").await;
            respond(&mut stream, &req, json!({"result":{"tabs":tabs}})).await;
            let (mut stream, req) = request(&listener, "pane.list").await;
            respond(&mut stream, &req, json!({"result":{"panes":panes}})).await;

            // A later persisted attempt with no created tab must not recover
            // either retained tab from an earlier attempt.
            let (mut stream, req) = request(&listener, "workspace.list").await;
            respond(&mut stream, &req, json!({"result":workspaces})).await;
            let (mut stream, req) = request(&listener, "tab.list").await;
            respond(&mut stream, &req, json!({"result":{"tabs":tabs}})).await;
        });
        let retired = herdr.create_tab(&run, &run.repo).await.unwrap();
        run.segment += 1;
        let current = herdr.create_tab(&run, &run.repo).await.unwrap();
        let recovered = herdr.recover_target(&run).await.unwrap().unwrap();
        assert_eq!(recovered.tab_id, current.tab_id);
        assert_ne!(recovered.tab_id, retired.tab_id);
        run.segment += 1;
        assert!(herdr.recover_target(&run).await.unwrap().is_none());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn framing_preserves_following_lines_and_rejects_partial_eof() {
        let mut reader = BufReader::with_capacity(3, &b"first\nsecond\n"[..]);
        let mut buf = Vec::new();
        assert!(read_line(&mut reader, &mut buf).await.unwrap().is_some());
        assert_eq!(buf, b"first\n");
        assert!(read_line(&mut reader, &mut buf).await.unwrap().is_some());
        assert_eq!(buf, b"second\n");
        assert!(read_line(&mut reader, &mut buf).await.unwrap().is_none());
        assert!(buf.is_empty());

        let mut partial = BufReader::new(&b"{\"id\":\"rv-1\",\"result\":{}}"[..]);
        assert!(matches!(
            read_line(&mut partial, &mut buf)
                .await
                .unwrap_err()
                .downcast_ref::<HerdrError>(),
            Some(HerdrError::Protocol(_))
        ));
    }

    #[tokio::test]
    async fn framing_accepts_exact_bound_including_delimiter() {
        let source = tokio::io::repeat(b'x')
            .take((MAX_LINE - 1) as u64)
            .chain(&b"\n"[..]);
        let mut reader = BufReader::with_capacity(4096, source);
        let mut buf = Vec::new();
        assert!(read_line(&mut reader, &mut buf).await.unwrap().is_some());
        assert_eq!(buf.len(), MAX_LINE);
        assert_eq!(buf.last(), Some(&b'\n'));
        assert!(buf.capacity() <= MAX_LINE);
        assert!(read_line(&mut reader, &mut buf).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn framing_rejects_oversize_before_allocating_or_consuming_tail() {
        let source = tokio::io::repeat(b'x').take((MAX_LINE + 8192) as u64);
        let mut reader = BufReader::with_capacity(5003, source);
        let mut buf = Vec::new();
        assert!(matches!(
            read_line(&mut reader, &mut buf)
                .await
                .unwrap_err()
                .downcast_ref::<HerdrError>(),
            Some(HerdrError::Protocol(_))
        ));
        assert!(buf.len() <= MAX_LINE);
        assert!(buf.capacity() <= MAX_LINE);
        assert!(reader.into_inner().limit() > 0);
    }

    #[test]
    fn readiness_requires_the_named_interactive_occupant_and_saved_session() {
        let target = target();
        let mut agent = agent_json("w1:p9", "term_42", "w1", "w1:t5");
        let session = native_session_of(agent.get("agent_session")).unwrap();
        let reference = agent["agent_session"].take();
        assert!(ready_agent(&agent, &target, None).unwrap().is_none());
        agent["agent_session"] = reference;
        assert!(
            ready_agent(&agent, &target, Some(&session))
                .unwrap()
                .is_some()
        );
        agent["launch_pending"] = json!(true);
        assert!(
            ready_agent(&agent, &target, Some(&session))
                .unwrap()
                .is_none()
        );
        agent["launch_pending"] = json!(false);
        for status in ["working", "unknown"] {
            agent["agent_status"] = json!(status);
            assert!(
                ready_agent(&agent, &target, Some(&session))
                    .unwrap()
                    .is_none()
            );
        }
        agent["agent_status"] = json!("blocked");
        assert!(matches!(
            ready_agent(&agent, &target, Some(&session))
                .unwrap_err()
                .downcast_ref::<HerdrError>(),
            Some(HerdrError::Remote { code, .. }) if code == "agent_not_ready"
        ));
        agent["agent_status"] = json!("done");
        agent["interactive_ready"] = json!(false);
        assert!(matches!(
            ready_agent(&agent, &target, Some(&session))
                .unwrap_err()
                .downcast_ref::<HerdrError>(),
            Some(HerdrError::Exited)
        ));
        agent["interactive_ready"] = json!(true);
        agent["agent_session"]["value"] = json!("other");
        assert!(matches!(
            ready_agent(&agent, &target, Some(&session))
                .unwrap_err()
                .downcast_ref::<HerdrError>(),
            Some(HerdrError::IdentityChanged(_))
        ));
    }

    #[tokio::test]
    async fn start_waits_read_only_after_one_queued_launch() {
        let (dir, herdr, listener, target) = fixture();
        let task = task(dir.path());
        let server = tokio::spawn(async move {
            let (mut stream, req) = request(&listener, "pane.get").await;
            respond(&mut stream, &req, json!({"result":{"pane":shell_pane()}})).await;

            // Both pre-queue rejections are retried without resending input.
            for (code, message) in [
                ("agent_pane_busy", "shell startup is running"),
                (
                    "agent_start_input_failed",
                    "input contains a 1100-byte line but the terminal is in canonical mode with a 1024-byte limit; wait for the shell prompt and retry",
                ),
            ] {
                let (mut stream, req) = request(&listener, "agent.start").await;
                respond(
                    &mut stream,
                    &req,
                    json!({"error":{"code":code,"message":message}}),
                )
                .await;
                let (mut stream, req) = request(&listener, "pane.get").await;
                respond(&mut stream, &req, json!({"result":{"pane":shell_pane()}})).await;
            }

            let ready = agent_json("w1:p9", "term_42", "w1", "w1:t5");
            let mut queued = ready.clone();
            queued["launch_pending"] = json!(true);
            queued["interactive_ready"] = json!(false);
            queued["agent_status"] = json!("unknown");
            queued["agent_session"] = Value::Null;
            queued.as_object_mut().unwrap().remove("agent");
            let (mut stream, req) = request(&listener, "agent.start").await;
            respond(
                &mut stream,
                &req,
                json!({"result":{"type":"agent_started","agent":queued}}),
            )
            .await;

            queued["agent_status"] = json!("idle");
            queued["interactive_ready"] = json!(true);
            let (mut stream, req) = request(&listener, "agent.get").await;
            respond(&mut stream, &req, json!({"result":{"agent":queued}})).await;
            let (mut stream, req) = request(&listener, "agent.get").await;
            respond(&mut stream, &req, json!({"result":{"agent":ready}})).await;
            listener
        });
        let observation = herdr
            .start_agent(&target, &task, &task.repo, &dir.path().join("overlay.json"))
            .await
            .unwrap();
        assert_eq!(observation.status, "idle");
        assert!(observation.native_session.is_some());
        let listener = server.await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(25), listener.accept())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn startup_deadline_never_resends_mutations() {
        let (_dir, herdr, listener, target) = fixture();
        let server = tokio::spawn(async move {
            let (mut stream, req) = request(&listener, "agent.get").await;
            let mut queued = agent_json("w1:p9", "term_42", "w1", "w1:t5");
            queued["launch_pending"] = json!(true);
            respond(&mut stream, &req, json!({"result":{"agent":queued}})).await;
            listener
        });
        let timeout = Duration::from_millis(50);
        assert!(matches!(
            herdr
                .wait_ready(&target, None, timeout)
                .await
                .unwrap_err()
                .downcast_ref::<HerdrError>(),
            Some(HerdrError::Timeout(actual)) if *actual == timeout
        ));
        let listener = server.await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(25), listener.accept())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn resume_rejects_a_different_session_after_launch_readiness() {
        let (dir, herdr, listener, target) = fixture();
        let mut run = run(dir.path());
        run.native_session =
            native_session_of(agent_json("w1:p9", "term_42", "w1", "w1:t5").get("agent_session"));
        let server = tokio::spawn(async move {
            let (mut stream, req) = request(&listener, "agent.get").await;
            respond(
                &mut stream,
                &req,
                json!({"error":{"code":"agent_not_found","message":"exited"}}),
            )
            .await;
            for _ in 0..2 {
                let (mut stream, req) = request(&listener, "pane.get").await;
                respond(&mut stream, &req, json!({"result":{"pane":shell_pane()}})).await;
            }
            let mut agent = agent_json("w1:p9", "term_42", "w1", "w1:t5");
            agent["launch_pending"] = json!(true);
            let (mut stream, req) = request(&listener, "agent.start").await;
            respond(
                &mut stream,
                &req,
                json!({"result":{"type":"agent_started","agent":agent}}),
            )
            .await;
            agent["launch_pending"] = json!(false);
            agent["agent_session"]["value"] = json!("different-session");
            let (mut stream, req) = request(&listener, "agent.get").await;
            respond(&mut stream, &req, json!({"result":{"agent":agent}})).await;
        });
        assert!(matches!(
            herdr
                .resume_agent(&target, &run, &run.repo, &dir.path().join("overlay.json"))
                .await
                .unwrap_err()
                .downcast_ref::<HerdrError>(),
            Some(HerdrError::IdentityChanged(_))
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn observe_propagates_uncertainty_without_falling_back_to_absence() {
        let (_dir, herdr, listener, target) = fixture();
        const CODES: &[&str] = &[
            "server_unavailable",
            "protocol_mismatch",
            "invalid_params",
            "agent_target_ambiguous",
            "not_found",
        ];
        let server = tokio::spawn(async move {
            for &code in CODES {
                let (mut stream, req) = request(&listener, "agent.get").await;
                respond(
                    &mut stream,
                    &req,
                    json!({"error":{"code":code,"message":"uncertain"}}),
                )
                .await;
            }
        });
        for &code in CODES {
            assert!(matches!(
                herdr.observe(&target, None).await.unwrap_err().downcast_ref::<HerdrError>(),
                Some(HerdrError::Remote { code: actual, .. }) if actual == code
            ));
        }
        server.await.unwrap();
    }

    #[tokio::test]
    async fn missing_name_does_not_make_an_uncertain_pane_lookup_gone() {
        let (_dir, herdr, listener, target) = fixture();
        let server = tokio::spawn(async move {
            for code in ["server_unavailable", "pane_not_found"] {
                let (mut stream, req) = request(&listener, "agent.get").await;
                respond(
                    &mut stream,
                    &req,
                    json!({"error":{"code":"agent_not_found","message":"absent"}}),
                )
                .await;
                let (mut stream, req) = request(&listener, "pane.get").await;
                respond(
                    &mut stream,
                    &req,
                    json!({"error":{"code":code,"message":"pane lookup"}}),
                )
                .await;
            }
        });
        assert!(matches!(
            herdr.observe(&target, None).await.unwrap_err().downcast_ref::<HerdrError>(),
            Some(HerdrError::Remote { code, .. }) if code == "server_unavailable"
        ));
        assert!(matches!(
            herdr.observe(&target, None).await.unwrap(),
            Observation::Gone
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn malformed_agent_identity_remains_a_protocol_error() {
        let (_dir, herdr, listener, target) = fixture();
        let server = tokio::spawn(async move {
            let (mut stream, req) = request(&listener, "agent.get").await;
            let mut agent = agent_json("w1:p9", "term_42", "w1", "w1:t5");
            agent.as_object_mut().unwrap().remove("terminal_id");
            respond(&mut stream, &req, json!({"result":{"agent":agent}})).await;
        });
        assert!(matches!(
            herdr
                .observe(&target, None)
                .await
                .unwrap_err()
                .downcast_ref::<HerdrError>(),
            Some(HerdrError::Protocol(_))
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn replacement_between_discovery_and_mutation_is_never_contacted() {
        let (dir, herdr, listener, _target) = fixture();
        let run = run(dir.path());
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let socket = herdr.inner.socket.clone();
        let retired = dir.path().join("retired.sock");
        let server = tokio::spawn(async move {
            let (mut stream, req) = request(&listener, "workspace.list").await;
            std::fs::rename(&socket, &retired).unwrap();
            let replacement = UnixListener::bind(&socket).unwrap();
            respond(
                &mut stream,
                &req,
                json!({"result":{"workspaces":[{
                    "workspace_id":"w1",
                    "worktree":{"repo_root":root,"is_linked_worktree":false}
                }]}}),
            )
            .await;
            replacement
        });
        assert!(matches!(
            herdr
                .create_tab(&run, &run.repo)
                .await
                .unwrap_err()
                .downcast_ref::<HerdrError>(),
            Some(HerdrError::ServerChanged)
        ));
        let replacement = server.await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(25), replacement.accept())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn verified_mutation_stream_keeps_its_original_server_fingerprint() {
        let (dir, herdr, listener, original) = fixture();
        let run = run(dir.path());
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let socket = herdr.inner.socket.clone();
        let retired = dir.path().join("retired.sock");
        let server = tokio::spawn(async move {
            let (mut stream, req) = request(&listener, "workspace.list").await;
            respond(
                &mut stream,
                &req,
                json!({"result":{"workspaces":[{
                    "workspace_id":"w1",
                    "worktree":{"repo_root":root,"is_linked_worktree":false}
                }]}}),
            )
            .await;
            let (mut stream, req) = request(&listener, "tab.create").await;
            std::fs::rename(&socket, &retired).unwrap();
            let replacement = UnixListener::bind(&socket).unwrap();
            respond(
                &mut stream,
                &req,
                json!({"result":{
                    "type":"tab_created",
                    "tab":{"workspace_id":"w1","tab_id":"w1:t5"},
                    "root_pane":shell_pane()
                }}),
            )
            .await;
            replacement
        });
        let created = herdr.create_tab(&run, &run.repo).await.unwrap();
        assert_eq!(created.server_identity, original.server_identity);
        assert_ne!(created.server_identity, herdr.identity().unwrap());
        assert!(matches!(
            herdr
                .close_tab(&created, None)
                .await
                .unwrap_err()
                .downcast_ref::<HerdrError>(),
            Some(HerdrError::ServerChanged)
        ));
        let replacement = server.await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(25), replacement.accept())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn subscription_ack_invalidates_before_any_event_and_again_on_disconnect() {
        let (_dir, herdr, listener, _target) = fixture();
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (mut stream, req) = request(&listener, "events.subscribe").await;
            respond(
                &mut stream,
                &req,
                json!({"result":{"type":"subscription_started"}}),
            )
            .await;
            released.await.unwrap();
        });
        let (sender, mut receiver) = mpsc::channel(1);
        let subscription = tokio::spawn(async move { herdr.subscribe(sender).await });
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), receiver.recv())
                .await
                .unwrap(),
            Some(())
        );
        assert!(!subscription.is_finished());
        release.send(()).unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), receiver.recv())
                .await
                .unwrap(),
            Some(())
        );
        assert!(subscription.await.unwrap().is_err());
        server.await.unwrap();
    }
}
