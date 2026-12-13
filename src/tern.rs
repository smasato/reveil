//! Tern execution backend.
//!
//! A run's agent lives in its own tab of one Tern session. reveil drives
//! Tern through its `tern` command and learns what the agent is doing from
//! the launch directory ([`crate::launch`]), not from the terminal: the
//! launch guard records the pane it ran in, and the omp extension reports
//! the conversation and its state.
//!
//! Safety contract:
//! - Never starts, stops, or restarts Tern. Without a session daemon `tern`
//!   fails, and so does the operation.
//! - Every mutating command is sent once. A failure or timeout after it was
//!   sent is reported, never retried.
//! - The agent starts only through the launch guard, so a command line Tern
//!   runs again on its own (after its daemon restarts, or for `/fork`) is
//!   refused instead of resuming or copying the run's conversation.
//! - A pane receives input, is shown or is closed only when it is the pane
//!   the guard recorded and its command line still names the launch
//!   directory.
//! - A conversation other than the launch's own, whether the extension saw
//!   the switch or a second transcript appeared, is a changed identity.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{TimeDelta, Utc};
use eyre::{Context, Result, bail, eyre};
use serde::Deserialize;

use crate::launch::{self, Phase, State};
use crate::model::{
    AgentObservation, ModelSettings, NativeSession, Observation, RunRecord, Task, TernTarget,
};
use crate::paths::private_dir;

const CALL_TIMEOUT: Duration = Duration::from_secs(15);
const READY_TIMEOUT: Duration = Duration::from_secs(60);
const PROMPT_GATE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long omp gets to report activity before Enter is sent again.
const ENTER_INTERVAL: Duration = Duration::from_secs(3);
const POLL_INTERVAL: Duration = Duration::from_millis(250);
/// How long one `tern inspect` answers every run's observation.
const INSPECT_TTL: Duration = Duration::from_millis(500);
/// How long a loop end must have lasted before the agent counts as idle.
const IDLE_SETTLE: TimeDelta = TimeDelta::seconds(3);
/// The first window's key. Passed to every command, so the window of a
/// Tern pane the daemon may itself run in is never used instead.
const WINDOW: &str = "";

pub(crate) const LOGIN_SHELL_FLAGS: &str = "-lic";

pub(crate) fn login_shell() -> String {
    std::env::var("SHELL")
        .ok()
        .filter(|shell| shell.starts_with('/'))
        .unwrap_or_else(|| "/bin/zsh".into())
}

/// The programs a client runs. [`Programs::installed`] names the real
/// ones; tests substitute stand-ins.
#[derive(Clone, Debug)]
pub struct Programs {
    pub tern: PathBuf,
    /// The reveil executable, for the launch guard's command line.
    pub reveil: PathBuf,
    /// Shell and flags that start omp.
    pub shell: Vec<String>,
    pub omp: String,
    pub osascript: PathBuf,
}

impl Programs {
    /// `tern` from `PATH`, else the application's own copy; omp through
    /// the user's login shell, so it gets the environment of a terminal
    /// the user opens.
    pub fn installed() -> Result<Programs> {
        Ok(Programs {
            tern: find_tern(),
            reveil: std::env::current_exe().wrap_err("locate the reveil executable")?,
            shell: vec![login_shell(), LOGIN_SHELL_FLAGS.into()],
            omp: "omp".into(),
            osascript: "/usr/bin/osascript".into(),
        })
    }
}

#[derive(Clone)]
pub struct Tern {
    inner: Arc<Inner>,
}

struct Inner {
    programs: Programs,
    session: String,
    runs_dir: PathBuf,
    ready_timeout: Duration,
    /// Held while a tab is created: two runs must not both find the session
    /// missing and try to create it.
    opening: tokio::sync::Mutex<()>,
    inspected: tokio::sync::Mutex<Option<(Instant, Arc<Inspect>)>>,
}

#[derive(Debug, Deserialize)]
struct Inspect {
    sessions: Vec<Session>,
    panes: Vec<Pane>,
}

#[derive(Debug, Deserialize)]
struct Session {
    name: String,
    #[serde(default)]
    tabs: Vec<Tab>,
}

#[derive(Debug, Deserialize)]
struct Tab {
    blocks: Vec<Block>,
}

#[derive(Debug, Deserialize)]
struct Block {
    id: u64,
}

#[derive(Debug, Deserialize)]
struct Pane {
    pane: u64,
    #[serde(default)]
    args: Vec<String>,
    exited: Option<i64>,
    omp_session_file: Option<PathBuf>,
}

#[derive(Debug, Deserialize)]
struct Created {
    block: u64,
}

impl Inspect {
    /// Older launches could be restored directly as omp, outside the guard.
    /// Opening their transcript a second time makes omp fork it on disk.
    fn ensure_unclaimed(&self, transcript: &Path) -> Result<()> {
        self.ensure_unclaimed_except(transcript, None)
    }

    fn ensure_unclaimed_except(&self, transcript: &Path, except: Option<u64>) -> Result<()> {
        for pane in &self.panes {
            if Some(pane.pane) != except
                && pane.exited.is_none()
                && (pane.omp_session_file.as_deref() == Some(transcript)
                    || pane.args.windows(2).any(|pair| {
                        matches!(pair[0].as_str(), "--restore" | "--resume")
                            && Path::new(&pair[1]) == transcript
                    }))
            {
                bail!(
                    "saved conversation is open in Tern pane {}; inspect and close that pane first",
                    pane.pane
                );
            }
        }
        Ok(())
    }
}

/// Revokes an unclaimed resume even when the daemon aborts its worker.
/// The extension must win the unlink before it can submit the message.
struct PendingResume(PathBuf);

impl Drop for PendingResume {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// What Tern holds at the pane a launch started in.
enum Seat {
    Gone,
    /// The pane runs a command line that does not name the launch.
    Foreign,
    Exited(i64),
    Alive,
}

impl Tern {
    /// A client for runs in `session`. Calls nothing; a missing `tern` or
    /// session daemon surfaces on first use.
    pub fn new(session: &str, runs_dir: &Path) -> Result<Tern> {
        Ok(Tern::with_programs(
            Programs::installed()?,
            session,
            runs_dir,
            READY_TIMEOUT,
        ))
    }

    /// A client that runs `programs` and gives omp `ready_timeout` to
    /// report its conversation after a start.
    pub fn with_programs(
        programs: Programs,
        session: &str,
        runs_dir: &Path,
        ready_timeout: Duration,
    ) -> Tern {
        Tern {
            inner: Arc::new(Inner {
                programs,
                session: session.to_string(),
                runs_dir: runs_dir.to_path_buf(),
                ready_timeout,
                opening: tokio::sync::Mutex::new(()),
                inspected: tokio::sync::Mutex::new(None),
            }),
        }
    }

    /// Hand off a macOS notification: Tern has no notification command.
    pub async fn notify(
        &self,
        message: &str,
    ) -> std::result::Result<(), crate::notify::FailureKind> {
        crate::notify::show(&self.inner.programs.osascript, message).await
    }

    /// Whether Tern answers: nothing can start in it otherwise.
    pub async fn reachable(&self) -> Result<()> {
        self.inspect().await.map(drop)
    }

    pub(crate) fn executable(&self) -> &Path {
        &self.inner.programs.tern
    }

    pub(crate) async fn configured_session_exists(&self) -> Result<bool> {
        Ok(self
            .inspect()
            .await?
            .sessions
            .iter()
            .any(|session| session.name == self.inner.session))
    }

    /// Run one `tern` command and return its standard output.
    async fn run(&self, args: &[&str]) -> Result<String> {
        let output = tokio::process::Command::new(&self.inner.programs.tern)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .output();
        let output = tokio::time::timeout(CALL_TIMEOUT, output)
            .await
            .map_err(|_| eyre!("tern {} timed out after {CALL_TIMEOUT:?}", args[0]))?
            .wrap_err_with(|| format!("run {}", self.inner.programs.tern.display()))?;
        if !output.status.success() {
            bail!(
                "tern {} failed: {}",
                args[0],
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        String::from_utf8(output.stdout).wrap_err("tern output is not UTF-8")
    }

    /// Change something in Tern. What was inspected before no longer holds.
    async fn mutate(&self, args: &[&str]) -> Result<String> {
        let result = self.run(args).await;
        *self.inner.inspected.lock().await = None;
        result
    }

    async fn inspect(&self) -> Result<Arc<Inspect>> {
        let mut inspected = self.inner.inspected.lock().await;
        if let Some((at, inspect)) = inspected.as_ref()
            && at.elapsed() < INSPECT_TTL
        {
            return Ok(Arc::clone(inspect));
        }
        let output = self.run(&["inspect", "--window", WINDOW, "--json"]).await?;
        let inspect: Arc<Inspect> =
            Arc::new(serde_json::from_str(&output).wrap_err("unexpected tern inspect output")?);
        *inspected = Some((Instant::now(), Arc::clone(&inspect)));
        Ok(inspect)
    }

    async fn seat(&self, pane: u64, target: &TernTarget) -> Result<Seat> {
        let inspect = self.inspect().await?;
        let Some(found) = inspect.panes.iter().find(|found| found.pane == pane) else {
            return Ok(Seat::Gone);
        };
        let dir = target.launch_dir.to_string_lossy();
        if !found.args.iter().any(|arg| arg.contains(dir.as_ref())) {
            return Ok(Seat::Foreign);
        }
        Ok(match found.exited {
            Some(status) => Seat::Exited(status),
            None => Seat::Alive,
        })
    }

    /// Reserve a launch for the run. Nothing exists in Tern yet: the tab is
    /// created with the agent's command, by [`Tern::start_agent`] or
    /// [`Tern::resume_agent`], so the saved target already names whatever
    /// those create.
    pub fn create_tab(&self, run: &RunRecord) -> Result<TernTarget> {
        let launches = self.inner.runs_dir.join(&run.id).join("launches");
        private_dir(&launches)?;
        let launch_id = ulid::Ulid::generate().to_string().to_lowercase();
        Ok(TernTarget {
            window: WINDOW.into(),
            session: self.inner.session.clone(),
            launch_dir: launches.join(&launch_id),
            launch_id,
        })
    }

    /// Start a fresh interactive omp conversation for `target` in a new tab,
    /// working in `cwd`, and wait until omp reports it. When supplied, `settings`
    /// replace both task values; absent values are left to omp.
    pub async fn start_agent(
        &self,
        target: &TernTarget,
        task: &Task,
        cwd: &Path,
        overlay_path: &Path,
        settings: Option<&ModelSettings>,
    ) -> Result<AgentObservation> {
        let mut args = vec![
            "--cwd".to_string(),
            text(
                &std::fs::canonicalize(cwd)
                    .wrap_err_with(|| format!("canonicalize {}", cwd.display()))?,
            )?,
            "--config".to_string(),
            text(overlay_path)?,
            "--session-dir".to_string(),
            text(&sessions_dir(target)?)?,
        ];
        let (model, thinking) = match settings {
            Some(settings) => (&settings.model, &settings.thinking),
            None => (&task.model, &task.thinking),
        };
        if let Some(model) = model {
            args.extend(["--model".to_string(), model.clone()]);
        }
        if let Some(thinking) = thinking {
            args.extend(["--thinking".to_string(), thinking.clone()]);
        }
        let pane = self.launch(target, cwd, args, &task.id, None).await?;
        self.wait_ready(target, Some(pane), None).await
    }

    /// Resume the run's saved conversation: in the agent `target` already
    /// runs, or in a new tab when `target` was not launched yet. Never
    /// starts a fresh conversation.
    pub async fn resume_agent(
        &self,
        target: &TernTarget,
        run: &RunRecord,
        cwd: &Path,
        overlay_path: &Path,
    ) -> Result<AgentObservation> {
        let expected = saved_session(run)?;
        if target.launch_dir.exists() {
            return self.wait_ready(target, None, Some(expected)).await;
        }
        let transcript = Path::new(&expected.value);
        let sessions = transcript
            .parent()
            .ok_or_else(|| eyre!("saved conversation {} has no directory", expected.value))?;
        let args = vec![
            "--cwd".to_string(),
            text(
                &std::fs::canonicalize(cwd)
                    .wrap_err_with(|| format!("canonicalize {}", cwd.display()))?,
            )?,
            "--config".to_string(),
            text(overlay_path)?,
            "--session-dir".to_string(),
            text(sessions)?,
            "--resume".to_string(),
            expected.value.clone(),
        ];
        let pane = self
            .launch(target, cwd, args, &run.task_id, Some(transcript))
            .await?;
        self.wait_ready(target, Some(pane), Some(expected)).await
    }

    /// Permit the launch and create its tab. Returns the tab's pane.
    async fn launch(
        &self,
        target: &TernTarget,
        cwd: &Path,
        omp_args: Vec<String>,
        task_id: &str,
        resume: Option<&Path>,
    ) -> Result<u64> {
        let mut script = format!("exec {}", quote(&self.inner.programs.omp));
        for arg in &omp_args {
            script.push(' ');
            script.push_str(&quote(arg));
        }
        let mut command = self.inner.programs.shell.clone();
        command.push(script);
        let line = launch::permit(
            &self.inner.programs.reveil,
            &target.launch_dir,
            &target.launch_id,
            &command,
        )?;
        let cwd = text(cwd)?;
        let created = async {
            let _opening = self.inner.opening.lock().await;
            *self.inner.inspected.lock().await = None;
            let inspect = self.inspect().await?;
            if let Some(transcript) = resume {
                inspect.ensure_unclaimed(transcript)?;
            }
            let exists = inspect
                .sessions
                .iter()
                .any(|session| session.name == target.session);
            let mut args = vec![
                "new",
                if exists { "tab" } else { "session" },
                target.session.as_str(),
                "--window",
                target.window.as_str(),
                "--cwd",
                cwd.as_str(),
                "--keep-open",
                "--json",
                "--",
            ];
            // Tern quotes each word for the shell it runs the command in.
            args.extend(line.iter().map(String::as_str));
            let output = self.mutate(&args).await?;
            serde_json::from_str::<Created>(&output).wrap_err("unexpected tern new output")
        }
        .await;
        let created = match created {
            Ok(created) => created,
            Err(error) => {
                // Whatever Tern did with the command, it must not start later.
                launch::revoke(&target.launch_dir);
                return Err(error);
            }
        };
        let pane = created.block.to_string();
        if let Err(error) = self
            .mutate(&[
                "rename",
                "--window",
                &target.window,
                &pane,
                &format!("reveil {task_id}"),
            ])
            .await
        {
            tracing::debug!(%error, "run tab keeps its default name");
        }
        Ok(created.block)
    }

    /// Wait until the launch's omp reports its conversation. `pane` is the
    /// tab's pane when the caller created it; otherwise the pane the guard
    /// recorded is used once it exists.
    async fn wait_ready(
        &self,
        target: &TernTarget,
        pane: Option<u64>,
        expected: Option<&NativeSession>,
    ) -> Result<AgentObservation> {
        let deadline = tokio::time::Instant::now() + self.inner.ready_timeout;
        loop {
            let started = launch::started(&target.launch_dir)?;
            if started.is_none()
                && let Some(refusal) = launch::refusals(&target.launch_dir)?.first()
            {
                bail!("the launch guard refused the start: {}", refusal.reason);
            }
            let pane = match &started {
                Some(started) => Some(recorded_pane(started)?),
                None => pane,
            };
            if let Some(pane) = pane {
                match self.seat(pane, target).await? {
                    Seat::Alive => {}
                    Seat::Gone => bail!("the run tab disappeared before omp was ready"),
                    Seat::Foreign => bail!("the run tab's pane runs another command"),
                    Seat::Exited(status) => {
                        bail!("omp exited with status {status} before it was ready")
                    }
                }
            }
            if started.is_some() {
                match observation(target, expected)? {
                    Observation::Live(agent) if agent.native_session.is_some() => return Ok(agent),
                    Observation::IdentityChanged => {
                        bail!("omp runs another conversation than the run's")
                    }
                    _ => {}
                }
            }
            if tokio::time::Instant::now() >= deadline {
                bail!(
                    "omp did not report its conversation within {:?}; reveil's omp extension may not have loaded",
                    self.inner.ready_timeout
                );
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    /// The pane the launch runs in and what Tern holds there, or `None`
    /// when the guard never started the launch.
    async fn located(&self, target: &TernTarget) -> Result<Option<(u64, Seat)>> {
        let Some(started) = launch::started(&target.launch_dir)? else {
            return Ok(None);
        };
        if started.launch_id != target.launch_id {
            bail!(
                "{} records launch {}, not {}",
                target.launch_dir.display(),
                started.launch_id,
                target.launch_id
            );
        }
        let pane = recorded_pane(&started)?;
        Ok(Some((pane, self.seat(pane, target).await?)))
    }

    /// Resolve the run agent and check its identity. `expected` restricts
    /// the conversation when set.
    pub async fn observe(
        &self,
        target: &TernTarget,
        expected: Option<&NativeSession>,
    ) -> Result<Observation> {
        Ok(match self.located(target).await? {
            None | Some((_, Seat::Gone)) => Observation::Gone,
            Some((_, Seat::Foreign)) => Observation::IdentityChanged,
            Some((_, Seat::Exited(_))) => Observation::Exited,
            Some((_, Seat::Alive)) => observation(target, expected)?,
        })
    }

    /// The live agent's pane, or an error naming why input cannot go there.
    async fn live_pane(
        &self,
        target: &TernTarget,
        expected: Option<&NativeSession>,
    ) -> Result<u64> {
        match self.located(target).await? {
            Some((pane, Seat::Alive)) => match observation(target, expected)? {
                Observation::Live(_) => Ok(pane),
                _ => bail!("omp runs another conversation than the run's"),
            },
            Some((_, Seat::Exited(status))) => bail!("omp exited with status {status}"),
            Some((_, Seat::Foreign)) => bail!("the run tab's pane runs another command"),
            None | Some((_, Seat::Gone)) => bail!("the run tab is gone"),
        }
    }

    /// Submit a prompt to the run agent and wait until omp reports activity
    /// for it. The text is pasted once. Enter is repeated while omp reports
    /// nothing: in a Tern window omp's composer takes a paste as soon as it
    /// can be edited but drops Enter until it can send, which is some time
    /// after omp starts. A repeated Enter cannot submit twice, since the
    /// first one that works empties the composer and Enter on an empty
    /// composer sends nothing. When no activity shows in time, the
    /// submission is uncertain and is reported.
    pub async fn prompt(&self, target: &TernTarget, prompt: &str) -> Result<()> {
        let pane = self.live_pane(target, None).await?;
        let before = launch::state(&target.launch_dir, &target.launch_id)?
            .ok_or_else(|| eyre!("omp has not reported its state"))?;
        if !before.approvals.is_empty() {
            bail!("omp is waiting for an approval and is not ready for prompts");
        }
        let block = pane.to_string();
        self.mutate(&["send", "--window", &target.window, &block, "paste", prompt])
            .await?;
        self.mutate(&["send", "--window", &target.window, &block, "keys", "Enter"])
            .await?;
        let submitted = tokio::time::Instant::now();
        let deadline = submitted + PROMPT_GATE_TIMEOUT;
        let mut again = submitted + ENTER_INTERVAL;
        let mut repeats = 0u32;
        // Set once the pane was checked for a repeated Enter. Checking asks
        // Tern and can take seconds, so the state and the deadline are read
        // again before that Enter goes out.
        let mut checked = false;
        loop {
            let state = launch::state(&target.launch_dir, &target.launch_id)?;
            if state.is_some_and(|state| state.seq > before.seq) {
                if repeats > 0 {
                    tracing::info!(
                        launch = %target.launch_dir.display(),
                        repeats,
                        waited = ?submitted.elapsed(),
                        "omp took the prompt after Enter was repeated"
                    );
                }
                return Ok(());
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                bail!(
                    "omp reported no activity within {PROMPT_GATE_TIMEOUT:?} of the submission (Enter repeated {repeats} times)"
                );
            }
            if checked {
                self.mutate(&["send", "--window", &target.window, &block, "keys", "Enter"])
                    .await?;
                checked = false;
                repeats += 1;
                again = tokio::time::Instant::now() + ENTER_INTERVAL;
            } else if now >= again {
                if self.live_pane(target, None).await? != pane {
                    bail!("the run's pane changed during the submission");
                }
                checked = true;
                continue;
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    /// Submit a resume to the verified extension, not to the editor: omp
    /// may have put a withdrawn prompt there, alongside the user's draft.
    pub async fn prompt_resume(
        &self,
        target: &TernTarget,
        run: &RunRecord,
        prompt: &str,
    ) -> Result<()> {
        self.live_pane(target, Some(saved_session(run)?)).await?;
        let dir = &target.launch_dir;
        let before = launch::state(dir, &target.launch_id)?
            .ok_or_else(|| eyre!("omp has not reported its state"))?;
        let key = resume_key(&before)?;
        let now = Utc::now();
        let latest = now + TimeDelta::from_std(PROMPT_GATE_TIMEOUT)?;
        let expires = run.deadline.map_or(latest, |end| end.min(latest));
        if expires <= now {
            bail!("run deadline passed before resume submission");
        }
        let deadline = tokio::time::Instant::now() + (expires - now).to_std()?;
        let request = dir.join(format!("resume-{key}-{}", expires.timestamp_millis()));
        let partial = dir.join(format!(".resume-{key}.tmp"));
        std::fs::write(&partial, prompt)?;
        std::fs::rename(&partial, &request)?;
        let _pending = PendingResume(request);
        loop {
            let state = launch::state(dir, &target.launch_id)?;
            if state.is_some_and(|s| s.resume_key.is_some() && s.resume_key != before.resume_key) {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                bail!("omp did not acknowledge the resume before its deadline");
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    /// Interrupt the run agent with one Escape, after identity checks. Omp
    /// aborts the active turn on Escape; on an open approval it is a refusal.
    pub async fn interrupt(
        &self,
        target: &TernTarget,
        expected: Option<&NativeSession>,
    ) -> Result<()> {
        let pane = self.live_pane(target, expected).await?.to_string();
        self.mutate(&["send", "--window", &target.window, &pane, "keys", "Escape"])
            .await?;
        Ok(())
    }

    /// Show the run's tab in its window, after identity checks. Nothing is
    /// sent to the pane. A pane whose agent exited is still the run's: its
    /// tab stays for a human to read.
    pub async fn focus(&self, target: &TernTarget, expected: Option<&NativeSession>) -> Result<()> {
        let pane = match self.located(target).await? {
            None | Some((_, Seat::Gone)) => bail!("the run tab is gone"),
            Some((_, Seat::Foreign)) => bail!("the run tab's pane runs another command"),
            Some((pane, Seat::Exited(_))) => pane,
            Some((pane, Seat::Alive)) => match observation(target, expected)? {
                Observation::IdentityChanged => {
                    bail!("omp runs another conversation than the run's")
                }
                _ => pane,
            },
        };
        self.mutate(&["focus", "--window", &target.window, &pane.to_string()])
            .await?;
        Ok(())
    }

    /// Close the run's tab, and the panes in which the guard refused a copy
    /// of the launch (`/fork`). Closes nothing and fails when the tab holds
    /// a pane reveil did not start, or when the run's own pane is gone and
    /// its tab can no longer be told: a human who split the tab may be
    /// working in the run's worktree, which the caller removes after a
    /// successful close.
    pub async fn close_tab(
        &self,
        target: &TernTarget,
        expected: Option<&NativeSession>,
    ) -> Result<()> {
        self.close_tab_checked(target, expected, false).await
    }

    /// Cleanup must not close a run that a human started working in again
    /// after the successful result was recorded.
    pub(crate) async fn close_idle_tab_for_cleanup(
        &self,
        target: &TernTarget,
        expected: &NativeSession,
    ) -> Result<()> {
        self.close_tab_checked(target, Some(expected), true).await
    }

    pub(crate) async fn verify_cleanup_unclaimed(&self, native: &NativeSession) -> Result<()> {
        *self.inner.inspected.lock().await = None;
        self.inspect()
            .await?
            .ensure_unclaimed(Path::new(&native.value))
    }

    async fn close_tab_checked(
        &self,
        target: &TernTarget,
        expected: Option<&NativeSession>,
        require_idle: bool,
    ) -> Result<()> {
        // Decide on what Tern holds now, not on a cached inspection.
        *self.inner.inspected.lock().await = None;
        let own = match self.located(target).await? {
            None | Some((_, Seat::Gone)) => {
                bail!("the run's pane is gone; what remains of its tab cannot be checked")
            }
            Some((_, Seat::Foreign)) => bail!("the run tab's pane runs another command"),
            Some((pane, Seat::Exited(_))) if require_idle => match observation(target, expected)? {
                Observation::Live(AgentObservation {
                    native_session: Some(_),
                    ..
                }) => pane,
                _ => bail!("the exited agent's conversation cannot be confirmed"),
            },
            Some((pane, Seat::Exited(_))) => pane,
            Some((pane, Seat::Alive)) => match observation(target, expected)? {
                Observation::IdentityChanged => {
                    bail!("omp runs another conversation than the run's")
                }
                Observation::Live(AgentObservation { status, .. })
                    if require_idle && status != "idle" =>
                {
                    bail!(
                        "the run's agent is not idle; wait for it to finish before retrying cleanup"
                    )
                }
                Observation::Live(_) => pane,
                _ if require_idle => bail!("the run's agent state cannot be confirmed"),
                _ => pane,
            },
        };
        let mut ours = vec![own];
        for refusal in launch::refusals(&target.launch_dir)? {
            let Some(pane) = refusal.tern_pane.and_then(|pane| pane.parse::<u64>().ok()) else {
                continue;
            };
            if !ours.contains(&pane)
                && matches!(self.seat(pane, target).await?, Seat::Exited(status) if status == i64::from(launch::REFUSED))
            {
                ours.push(pane);
            }
        }
        let inspect = self.inspect().await?;
        if require_idle
            && !inspect.sessions.iter().any(|session| {
                session.name == target.session
                    && session
                        .tabs
                        .iter()
                        .any(|tab| tab.blocks.iter().any(|block| block.id == own))
            })
        {
            bail!("the run's pane is no longer in its recorded Tern session");
        }
        let shared = inspect
            .sessions
            .iter()
            .flat_map(|session| &session.tabs)
            .filter(|tab| tab.blocks.iter().any(|block| ours.contains(&block.id)))
            .flat_map(|tab| &tab.blocks)
            .any(|block| !ours.contains(&block.id));
        if shared {
            bail!("the run tab holds a pane reveil did not start; nothing was closed");
        }
        if require_idle && let Some(expected) = expected {
            inspect.ensure_unclaimed_except(Path::new(&expected.value), Some(own))?;
        }
        self.mutate(&["close", "--window", &target.window, &own.to_string()])
            .await?;
        for pane in &ours[1..] {
            if let Err(error) = self
                .mutate(&["close", "--window", &target.window, &pane.to_string()])
                .await
            {
                if require_idle {
                    return Err(error).wrap_err("another launch pane could not be safely closed");
                }
                tracing::warn!(pane, %error, "refused launch pane retained");
            }
        }
        Ok(())
    }

    /// Check before reserving a segment, and again when selecting its tab.
    pub(crate) async fn check_resume(&self, run: &RunRecord) -> Result<Observation> {
        let expected = saved_session(run)?;
        let observation = if let Some(old) = &run.target {
            let observation = self.observe(old, Some(expected)).await?;
            if let Observation::Live(agent) = &observation {
                if agent.status == "idle" {
                    let state = launch::state(&old.launch_dir, &old.launch_id)?
                        .ok_or_else(|| eyre!("omp has not reported its state"))?;
                    resume_key(&state)?;
                }
                return Ok(observation);
            }
            observation
        } else {
            Observation::Gone
        };
        let transcript = Path::new(&expected.value);
        let sessions = self.inner.runs_dir.join(&run.id).join("sessions");
        if has_second_transcript(&sessions, transcript)? {
            bail!("multiple conversations in this run; inspect the session files before resuming");
        }
        self.inspect().await?.ensure_unclaimed(transcript)?;
        Ok(observation)
    }

    /// The target a resume continues in: the run's own while its agent is
    /// alive, otherwise a new launch. A tab whose agent exited is closed
    /// first; its conversation is in the transcript, not in the pane.
    pub async fn resume_target(&self, run: &RunRecord) -> Result<TernTarget> {
        let observation = self.check_resume(run).await?;
        if let Some(old) = &run.target {
            match observation {
                Observation::Live(_) => return Ok(old.clone()),
                Observation::Exited => {
                    if let Err(error) = self.close_tab(old, run.native_session.as_ref()).await {
                        tracing::warn!(run = %run.id, %error, "exited run tab retained");
                    }
                }
                Observation::Gone | Observation::IdentityChanged => {}
            }
        }
        self.create_tab(run)
    }
}

fn saved_session(run: &RunRecord) -> Result<&NativeSession> {
    run.native_session
        .as_ref()
        .filter(|native| native.agent == "omp" && native.kind == "path")
        .ok_or_else(|| eyre!("run has no saved omp conversation to resume"))
}

fn resume_key(state: &State) -> Result<&str> {
    if state.phase != Phase::Idle || !state.approvals.is_empty() {
        bail!("omp is not idle; inspect its Tern tab before resuming");
    }
    state
        .resume_key
        .as_deref()
        .filter(|key| !key.is_empty() && !key.contains('/'))
        .ok_or_else(|| {
            eyre!("this launch cannot receive a direct resume; close its idle tab and resume again")
        })
}

/// What the launch's omp last reported, as the daemon's observation. Only
/// meaningful while the launch's pane is alive.
pub(crate) fn observation(
    target: &TernTarget,
    expected: Option<&NativeSession>,
) -> Result<Observation> {
    let Some(state) = launch::state(&target.launch_dir, &target.launch_id)? else {
        return Ok(unknown());
    };
    if !state.moved.is_empty() {
        return Ok(Observation::IdentityChanged);
    }
    let Some(transcript) = &state.session_file else {
        return Ok(unknown());
    };
    let native = NativeSession {
        source: "reveil:omp".into(),
        agent: "omp".into(),
        kind: "path".into(),
        value: text(transcript)?,
    };
    if expected.is_some_and(|expected| {
        (&expected.agent, &expected.kind, &expected.value)
            != (&native.agent, &native.kind, &native.value)
    }) || has_second_transcript(&sessions_dir(target)?, transcript)?
    {
        return Ok(Observation::IdentityChanged);
    }
    Ok(Observation::Live(AgentObservation {
        status: status(&state).into(),
        native_session: Some(native),
        approval: state.approval(),
    }))
}

fn unknown() -> Observation {
    Observation::Live(AgentObservation {
        status: "unknown".into(),
        native_session: None,
        approval: None,
    })
}

fn status(state: &State) -> &'static str {
    match state.phase {
        Phase::Working if !state.approvals.is_empty() => "blocked",
        Phase::Working => "working",
        // omp may start another loop right after one ends (a retry, a
        // queued message). Only a loop end that has lasted counts as idle.
        Phase::Idle if state.turns > 0 && Utc::now() - state.updated_at < IDLE_SETTLE => "working",
        Phase::Idle => "idle",
        // The pane outlives omp's shutdown by a moment; its exit follows.
        Phase::Shutdown => "unknown",
    }
}

/// Where a run's fresh conversations are saved: one directory per run, so
/// a second transcript there means the conversation was replaced.
fn sessions_dir(target: &TernTarget) -> Result<PathBuf> {
    target
        .launch_dir
        .parent()
        .and_then(Path::parent)
        .map(|run| run.join("sessions"))
        .ok_or_else(|| {
            eyre!(
                "launch directory {} is not inside a run",
                target.launch_dir.display()
            )
        })
}

/// Whether the run's own sessions directory holds a transcript besides
/// `transcript`. This catches a replaced conversation even when the
/// extension did not see the switch. Subagent transcripts live in
/// subdirectories and do not count.
fn has_second_transcript(sessions: &Path, transcript: &Path) -> Result<bool> {
    if transcript.parent() != Some(sessions) {
        return Ok(false);
    }
    let entries = match std::fs::read_dir(sessions) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).wrap_err_with(|| format!("read {}", sessions.display())),
    };
    for entry in entries {
        let path = entry?.path();
        if path
            .extension()
            .is_some_and(|extension| extension == "jsonl")
            && path != transcript
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn recorded_pane(started: &launch::Started) -> Result<u64> {
    started
        .tern_pane
        .as_deref()
        .and_then(|pane| pane.parse().ok())
        .ok_or_else(|| eyre!("the launch did not start in a Tern pane"))
}

/// `tern` from `PATH`, else the application's own copy. When neither
/// exists, every command fails naming the application's path.
fn find_tern() -> PathBuf {
    let app = PathBuf::from("/Applications/Tern.app/Contents/MacOS/tern");
    std::env::var_os("PATH")
        .iter()
        .flat_map(std::env::split_paths)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("tern"))
        .find(|candidate| candidate.is_file())
        .unwrap_or(app)
}

/// `word` as one word of a POSIX shell command.
fn quote(word: &str) -> String {
    let plain = !word.is_empty()
        && word
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&byte));
    if plain {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

fn text(path: &Path) -> Result<String> {
    path.to_str()
        .map(str::to_string)
        .ok_or_else(|| eyre!("path is not UTF-8: {}", path.display()))
}
