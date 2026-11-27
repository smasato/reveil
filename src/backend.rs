//! The execution backend of a run: Herdr or Tern.
//!
//! A run keeps the backend it started in, and its saved target has that
//! backend's shape. A target of the other shape is refused, never
//! reinterpreted.

use std::path::Path;

use eyre::{Result, bail};
use tokio::sync::mpsc;

use crate::herdr::Herdr;
use crate::model::{AgentObservation, NativeSession, Observation, RunRecord, Target, Task};
use crate::tern::Tern;

#[derive(Clone)]
pub enum Backend {
    Herdr(Herdr),
    Tern(Tern),
}

fn mismatch<T>() -> Result<T> {
    bail!("the run's saved target belongs to another backend")
}

impl Backend {
    /// The target of a fresh run's agent, before the agent starts.
    pub async fn create_tab(&self, run: &RunRecord, cwd: &Path) -> Result<Target> {
        match self {
            Self::Herdr(herdr) => herdr.create_tab(run, cwd).await.map(Target::Herdr),
            Self::Tern(tern) => tern.create_tab(run).map(Target::Tern),
        }
    }

    /// Start a fresh omp conversation at `target`, ready for a prompt.
    pub async fn start_agent(
        &self,
        target: &Target,
        task: &Task,
        cwd: &Path,
        overlay: &Path,
    ) -> Result<AgentObservation> {
        match (self, target) {
            (Self::Herdr(herdr), Target::Herdr(target)) => {
                herdr.start_agent(target, task, cwd, overlay).await
            }
            (Self::Tern(tern), Target::Tern(target)) => {
                tern.start_agent(target, task, cwd, overlay).await
            }
            _ => mismatch(),
        }
    }

    pub async fn prompt(&self, target: &Target, text: &str) -> Result<()> {
        match (self, target) {
            (Self::Herdr(herdr), Target::Herdr(target)) => herdr.prompt(target, text).await,
            (Self::Tern(tern), Target::Tern(target)) => tern.prompt(target, text).await,
            _ => mismatch(),
        }
    }

    pub async fn observe(
        &self,
        target: &Target,
        expected: Option<&NativeSession>,
    ) -> Result<Observation> {
        match (self, target) {
            (Self::Herdr(herdr), Target::Herdr(target)) => herdr.observe(target, expected).await,
            (Self::Tern(tern), Target::Tern(target)) => tern.observe(target, expected).await,
            _ => mismatch(),
        }
    }

    /// Find the target of a run whose startup was cut off before the target
    /// was saved. A Tern target is saved before anything exists in Tern, so
    /// there is never one to find.
    pub async fn recover_target(&self, run: &RunRecord) -> Result<Option<Target>> {
        match self {
            Self::Herdr(herdr) => Ok(herdr.recover_target(run).await?.map(Target::Herdr)),
            Self::Tern(_) => Ok(None),
        }
    }

    /// Whether a run can start now. Herdr is not asked: its absence shows
    /// when the run's tab is created.
    pub async fn reachable(&self) -> Result<()> {
        match self {
            Self::Herdr(_) => Ok(()),
            Self::Tern(tern) => tern.reachable().await,
        }
    }

    /// The target a resume of `run` continues in: the saved one while it
    /// can still host the agent, otherwise a new one.
    pub async fn resume_target(&self, run: &RunRecord, cwd: &Path) -> Result<Target> {
        match self {
            Self::Herdr(herdr) => {
                if let Some(Target::Herdr(target)) = &run.target
                    && matches!(
                        herdr.observe(target, run.native_session.as_ref()).await?,
                        Observation::Live(_) | Observation::Exited
                    )
                {
                    return Ok(Target::Herdr(target.clone()));
                }
                herdr.create_tab(run, cwd).await.map(Target::Herdr)
            }
            Self::Tern(tern) => tern.resume_target(run).await.map(Target::Tern),
        }
    }

    /// Resume the run's saved conversation at `target`, ready for a prompt.
    pub async fn resume_agent(
        &self,
        target: &Target,
        run: &RunRecord,
        cwd: &Path,
        overlay: &Path,
    ) -> Result<AgentObservation> {
        match (self, target) {
            (Self::Herdr(herdr), Target::Herdr(target)) => {
                herdr.resume_agent(target, run, cwd, overlay).await
            }
            (Self::Tern(tern), Target::Tern(target)) => {
                tern.resume_agent(target, run, cwd, overlay).await
            }
            _ => mismatch(),
        }
    }

    pub async fn interrupt(&self, target: &Target, expected: Option<&NativeSession>) -> Result<()> {
        match (self, target) {
            (Self::Herdr(herdr), Target::Herdr(target)) => herdr.interrupt(target, expected).await,
            (Self::Tern(tern), Target::Tern(target)) => tern.interrupt(target, expected).await,
            _ => mismatch(),
        }
    }

    pub async fn close_tab(&self, target: &Target, expected: Option<&NativeSession>) -> Result<()> {
        match (self, target) {
            (Self::Herdr(herdr), Target::Herdr(target)) => herdr.close_tab(target, expected).await,
            (Self::Tern(tern), Target::Tern(target)) => tern.close_tab(target, expected).await,
            _ => mismatch(),
        }
    }

    /// Tell the human. Returns why the notification was not shown, when the
    /// backend can tell; `None` means it was handed over.
    pub async fn notify(&self, message: &str, target: Option<&Target>) -> Result<Option<String>> {
        match self {
            Self::Herdr(herdr) => {
                let target = match target {
                    Some(Target::Herdr(target)) => Some(target),
                    _ => None,
                };
                herdr.notify(message, target).await
            }
            Self::Tern(tern) => tern.notify(message).await.map(|()| None),
        }
    }

    /// Forward one signal per backend event until the event stream ends.
    /// Tern runs report through files the daemon reads on every tick, so
    /// there is no stream and this never returns.
    pub async fn subscribe(&self, sender: mpsc::Sender<()>) -> Result<()> {
        match self {
            Self::Herdr(herdr) => herdr.subscribe(sender).await,
            Self::Tern(_) => std::future::pending().await,
        }
    }
}
