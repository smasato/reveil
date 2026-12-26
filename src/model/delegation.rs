//! What two daemons exchange when one lends its runs to the other.
//!
//! The origin owns schedules, configuration, history and task context. A
//! worker takes one run at a time from it, executes it under the same run ID
//! and reports back until the origin says the run is settled. Every exchange
//! is started by the worker, which may be offline at any time, and every
//! message can be repeated without changing its effect.

use super::{Approval, FollowUp, ModelSettings, RunRecord, RunStatus, Task, TaskHold, TaskMemory};
use chrono::{DateTime, Utc};
use eyre::{Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Rejected by the other side when it differs; bump on incompatible changes.
pub const PROTOCOL: u32 = 4;

/// Why a worker takes no runs. A stop set by the user sends its own text
/// instead, which may be private.
pub(crate) const NOT_ON_AC: &str = "not on AC power";
pub(crate) const INVALID_CONFIG: &str = "its configuration is invalid";
pub(crate) const NO_TERN: &str = "its Tern does not answer";

/// How a run gets its machine when several could take it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Placement {
    /// The first of the task's `workers` that can take the run.
    #[default]
    Preferred,
    /// The least busy machine, this one included. The order of `workers`
    /// decides between machines that are about equally busy.
    Load,
}

/// Use of one machine, in percent of all its cores and of its memory.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Load {
    pub cpu: f64,
    pub memory: f64,
}

/// How this machine lends runs to other workers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Policy {
    /// How long a worker may work without reaching this machine.
    pub grace_secs: u64,
    /// Locks of `reveil lock` that a lent run takes here, not on its worker.
    pub shared_locks: Vec<String>,
    #[serde(default)]
    pub placement: Placement,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            grace_secs: 60 * 60,
            shared_locks: Vec::new(),
            placement: Placement::default(),
        }
    }
}

/// Where a worker takes its runs from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Link {
    /// ssh destination of the origin.
    pub origin: String,
    /// Absolute path of the origin's reveil, when it is not in `~/.local/bin`.
    pub binary: Option<String>,
    /// Take new runs only on AC power.
    pub require_ac: bool,
    /// Most lent runs at once.
    pub max_runs: usize,
}

impl Link {
    /// The destination and the path become ssh and remote shell words.
    pub(crate) fn check(&self) -> Result<()> {
        let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
        let destination = self.origin.as_bytes();
        if !destination.first().is_some_and(|&b| word(b))
            || !destination.iter().all(|&b| word(b) || b".@-".contains(&b))
        {
            bail!(
                "worker.origin must be a host alias or user@host without spaces or options, got '{}'",
                self.origin
            );
        }
        if let Some(binary) = &self.binary
            && (binary.len() < 2
                || !binary.starts_with('/')
                || !binary.bytes().all(|b| word(b) || b"./-".contains(&b)))
        {
            bail!("worker.binary must be an absolute path of letters, digits and _ . / -");
        }
        if self.max_runs == 0 {
            bail!("worker.max_runs must be >= 1");
        }
        Ok(())
    }
}

impl Task {
    /// Why no other machine may execute this task, if so. The origin finishes
    /// every check before it lends a run; these need the checkout or the
    /// resources of the machine that executes it.
    pub(crate) fn check_delegable(&self) -> Result<(), &'static str> {
        if !self.worktree_preflight.is_empty() {
            Err("worktree_preflight runs only on this machine")
        } else if !self.sources.is_empty() {
            Err("sources are compared only on this machine")
        } else if !self.preflight.is_empty() && !self.resources.is_empty() {
            Err("preflight of a task with resources runs only on this machine; use probe")
        } else {
            Ok(())
        }
    }
}

/// A worker's side of one exchange.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Request {
    pub protocol: u32,
    pub worker: String,
    /// Runs the worker could start now.
    pub capacity: usize,
    /// Why `capacity` is zero, for the origin's status.
    #[serde(default)]
    pub unavailable: Option<String>,
    /// Model providers on which the worker has too little usage left.
    #[serde(default)]
    pub low_providers: Vec<String>,
    /// Resource use by this machine's own runs. The origin counts the
    /// assignments it has already reserved on this worker separately.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub local_resources: BTreeMap<String, usize>,
    /// `None` from a worker that has not measured it yet, or cannot.
    #[serde(default)]
    pub load: Option<Load>,
    /// Every lent run the worker still tracks.
    pub runs: Vec<Progress>,
    /// Runs the worker could not accept, with the reason.
    #[serde(default)]
    pub refused: BTreeMap<String, String>,
}

/// A result can still be in transit after the next segment starts. The
/// current state always travels alongside it, even when the body does not fit.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReportSegment {
    pub segment: u32,
    pub status: RunStatus,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: DateTime<Utc>,
    pub prompt_submitted: bool,
    pub saw_activity: bool,
}

/// The state of a lent run as its worker sees it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Progress {
    pub id: String,
    /// The worker stopped the agent because it could not reach the origin,
    /// and resumes it as soon as the origin confirms the run. The remaining
    /// fields then describe the interruption, not an outcome.
    pub paused: bool,
    /// The agent has not yet confirmed an interruption. Its task stays locked.
    #[serde(default)]
    pub awaiting_stop: bool,
    pub status: RunStatus,
    pub branch: String,
    pub started_at: Option<DateTime<Utc>>,
    pub deadline: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    pub summary: Option<String>,
    pub approval: Option<Approval>,
    pub segment: u32,
    pub prompt_submitted: bool,
    pub saw_activity: bool,
    /// Someone cleared the run on the worker.
    pub released: bool,
    /// The run's branch was pushed, whether or not the remote still has it.
    pub published: bool,
    /// The oldest unconfirmed result belongs to a previous segment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<ReportSegment>,
    /// At least one result still awaits transfer after this exchange.
    #[serde(default)]
    pub report_pending: bool,
    /// The oldest unconfirmed `result.json`, for `previous` or the current segment.
    pub report: Option<String>,
}

/// What the worker does with a run it reported.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Order {
    /// Go on; the origin recorded the reported state.
    Keep,
    /// A report is still pending. Send the next batch without waiting a full interval.
    SendReport,
    /// The origin could not commit a result. Retry at the normal interval.
    RetryReport,
    /// This segment's result is committed. Keep sending progress, not the report.
    Reported(u32),
    /// Interrupt the agent, then go on reporting.
    Stop,
    /// The origin needs nothing more from this run.
    Settled,
    /// The origin gave the work to another run: stop and report nothing.
    Revoked,
}

/// The origin's side of one exchange.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Reply {
    pub protocol: u32,
    pub origin: String,
    /// Agreed for this assignment only. Renewals never shorten existing leases.
    pub grace_secs: u64,
    pub orders: BTreeMap<String, Order>,
    pub assignment: Option<Box<Assignment>>,
    /// The origin's CLI could not deliver the assignment. Return the run ID
    /// and the reason through the same channel as a worker-side refusal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<(String, String)>,
    /// Files the assignment's prompt relies on. Filled by the CLI, which is
    /// not bound by the size of one daemon reply.
    #[serde(default)]
    pub files: Vec<SharedFile>,
}

/// Everything a worker needs to execute one run.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Assignment {
    pub run: RunRecord,
    /// The task with the checks already done removed. Its `repo` starts with
    /// `~/` when it is in the origin's home directory.
    pub task: Task,
    pub memory: Option<TaskMemory>,
    pub hold: Option<TaskHold>,
    pub follow_up: Option<FollowUp>,
    pub pulled: bool,
    pub settings: Option<ModelSettings>,
    /// `pending-candidates.json`, when the checks offered candidates.
    pub candidates: Option<String>,
    /// Check logs by file name; prompts may point the agent to them.
    pub logs: BTreeMap<String, String>,
    /// Per-machine limits for this task's resources at assignment time.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub resource_limits: BTreeMap<String, usize>,
    pub shared_locks: Vec<String>,
}

/// One file of the origin's configuration directory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedFile {
    /// Relative to the configuration directory: `bin/<name>`.
    pub path: String,
    pub executable: bool,
    pub text: String,
}
