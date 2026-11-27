use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Settings {
    pub max_concurrent: usize,
    /// Where new runs execute. A run keeps the backend it started in.
    #[serde(default)]
    pub backend: BackendKind,
    pub herdr_session: String,
    /// The Tern session whose tabs hold the runs.
    #[serde(default = "tern_session_default")]
    pub tern_session: String,
    /// Usage-aware deferral and pull-forward; `None` when `[usage]` is absent.
    #[serde(default)]
    pub usage: Option<crate::usage::UsagePolicy>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    pub description: String,
    pub enabled: bool,
    pub prompt: String,
    pub repo: PathBuf,
    pub base_remote: String,
    pub base_branch: String,
    pub timezone: String,
    pub timeout_secs: u64,
    pub model: Option<String>,
    pub thinking: Option<String>,
    /// omp model for the advisor role of this task's runs; `None` keeps the
    /// user's omp settings.
    #[serde(default)]
    pub advisor_model: Option<String>,
    pub rrule: String,
    pub dtstart: String,
    /// Shell commands that must all succeed in `repo` before a run is
    /// prepared; otherwise the occurrence is skipped.
    #[serde(default)]
    pub preflight: Vec<String>,
    /// Shell commands with the same contract, run in the fresh worktree
    /// after setup and before the Herdr tab exists.
    #[serde(default)]
    pub worktree_preflight: Vec<String>,
    /// Present when the agent may choose when the task runs next.
    #[serde(default)]
    pub reschedule: Option<Reschedule>,
    /// Whether a usage window below its `defer_below` may delay scheduled
    /// runs. Only meaningful with `[usage]`.
    #[serde(default = "usage_defer_default")]
    pub usage_defer: bool,
}

fn usage_defer_default() -> bool {
    true
}

/// Bounds on the delay an agent may request through `next_run`, counted
/// from when reveil reads its report.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Reschedule {
    pub min_secs: u64,
    pub max_secs: u64,
}

/// A one-time replacement for a task's next scheduled run: reveil skips the
/// regular occurrences until `due_at`, starts the task once, then returns
/// to the regular schedule.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Override {
    pub task_id: String,
    pub due_at: DateTime<Utc>,
    /// The run whose report requested it; `None` when a human set it.
    pub source_run: Option<String>,
    pub reason: Option<String>,
    pub created_at: DateTime<Utc>,
    /// Schedule fields of the task when the override was saved; a mismatch
    /// means the schedule changed and the override no longer applies.
    pub schedule: String,
}

impl Override {
    /// Why this override no longer applies to `task`, if it does not.
    pub fn invalid_for(&self, task: Option<&Task>) -> Option<&'static str> {
        let Some(task) = task else {
            return Some("task removed from the configuration");
        };
        if !task.enabled {
            return Some("task disabled");
        }
        if self.schedule != task.schedule_fingerprint() {
            return Some("task schedule changed");
        }
        if self.source_run.is_some() {
            let Some(bounds) = task.reschedule else {
                return Some("task no longer lets the agent reschedule it");
            };
            let max = i64::try_from(bounds.max_secs).unwrap_or(i64::MAX);
            if (self.due_at - self.created_at).num_seconds() > max {
                return Some("requested time is beyond the task's reschedule_max");
            }
        }
        None
    }
}

impl Task {
    /// The fields that define the task's occurrences.
    pub fn schedule_fingerprint(&self) -> String {
        format!(
            "timezone={}\ndtstart={}\nrrule={}",
            self.timezone, self.dtstart, self.rrule
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Queued,
    Starting,
    Working,
    Attention,
    Success,
    NoChanges,
    Failed,
    TimedOut,
    Interrupted,
    Unknown,
    Missed,
    Skipped,
    Cancelled,
}

impl RunStatus {
    pub fn holds_slot(self) -> bool {
        matches!(self, Self::Starting | Self::Working)
    }

    pub fn blocks_task(self) -> bool {
        matches!(
            self,
            Self::Queued
                | Self::Starting
                | Self::Working
                | Self::Attention
                | Self::Failed
                | Self::TimedOut
                | Self::Interrupted
                | Self::Unknown
        )
    }

    pub fn is_success(self) -> bool {
        matches!(self, Self::Success | Self::NoChanges)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct NativeSession {
    pub source: String,
    pub agent: String,
    pub kind: String,
    pub value: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HerdrTarget {
    pub server_identity: String,
    pub workspace_id: String,
    pub tab_id: String,
    pub pane_id: String,
    pub terminal_id: String,
    pub agent_name: String,
}

/// One launch of the run's agent in a Tern tab. The launch directory is the
/// identity: reveil created it for this launch alone, the launch guard
/// records in it the pane it ran in, and that pane's command line names it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TernTarget {
    /// Key of the Tern window whose sessions hold the tab.
    pub window: String,
    pub session: String,
    pub launch_id: String,
    pub launch_dir: PathBuf,
}

/// Where a run's agent lives. The two shapes share no field, so stored
/// targets need no tag and earlier databases read as Herdr targets.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Target {
    Herdr(HerdrTarget),
    Tern(TernTarget),
}

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendKind {
    #[default]
    Herdr,
    Tern,
}

impl BackendKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Herdr => "herdr",
            Self::Tern => "tern",
        }
    }

    /// The name a prompt calls the terminal by.
    pub fn title(self) -> &'static str {
        match self {
            Self::Herdr => "Herdr",
            Self::Tern => "Tern",
        }
    }

    pub fn parse(name: &str) -> eyre::Result<Self> {
        match name {
            "herdr" => Ok(Self::Herdr),
            "tern" => Ok(Self::Tern),
            other => Err(eyre::eyre!(
                "unknown backend {other:?}; expected \"herdr\" or \"tern\""
            )),
        }
    }
}

fn tern_session_default() -> String {
    "reveil".into()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunRecord {
    pub id: String,
    pub task_id: String,
    pub scheduled_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Start of the current segment; a resume overwrites it.
    pub started_at: Option<DateTime<Utc>>,
    /// Start of the first segment; never changes once set.
    #[serde(default)]
    pub first_started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    pub status: RunStatus,
    pub repo: PathBuf,
    pub timeout_secs: u64,
    pub herdr_session: String,
    /// Run-unique work branch, allocated when the daemon prepares the
    /// worktree. Empty until then and for runs that never started.
    pub branch: String,
    /// Worktree the daemon created for this run; the agent's working directory.
    pub worktree: Option<PathBuf>,
    /// Outcome of the post-success worktree cleanup, for inspection.
    pub cleanup: Option<String>,
    pub result_path: PathBuf,
    pub target: Option<Target>,
    pub native_session: Option<NativeSession>,
    pub deadline: Option<DateTime<Utc>>,
    pub summary: Option<String>,
    pub artifacts: Vec<String>,
    pub released: bool,
    pub prompt_submitted: bool,
    pub saw_activity: bool,
    pub tab_closed: bool,
    pub segment: u32,
    pub report_stamp: Option<String>,
    pub awaiting_stop: bool,
    pub interrupt_sent: bool,
    pub manual: bool,
    /// Started by an override instead of the regular schedule.
    #[serde(default)]
    pub rescheduled: bool,
    /// State the preflight checks reported; an unchanged key after a
    /// `no_changes` run lets the next scheduled run skip omp.
    #[serde(default)]
    pub preflight_key: Option<String>,
    /// The backend the run started in; resume and cleanup stay there.
    #[serde(default)]
    pub backend: BackendKind,
}

/// The business fields of `result.json`. `next_run` is parsed separately so
/// a malformed request cannot discard the outcome.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunResult {
    pub outcome: Outcome,
    pub summary: String,
    #[serde(default)]
    pub artifacts: Vec<String>,
}

/// An agent's request for when its task runs next.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NextRun {
    /// Duration such as "30m", "6h" or "2d".
    pub after: String,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Success,
    NoChanges,
    NeedsAttention,
    Failed,
}

#[derive(Clone, Debug)]
pub struct AgentObservation {
    pub status: String,
    pub native_session: Option<NativeSession>,
}

#[derive(Clone, Debug)]
pub enum Observation {
    Live(AgentObservation),
    Exited,
    Gone,
    IdentityChanged,
}

/// A named lock an active run holds for a shared resource.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LockRecord {
    pub name: String,
    pub run_id: String,
    pub acquired_at: DateTime<Utc>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    Status,
    Run {
        task_id: String,
    },
    Resume {
        run_id: String,
    },
    Interrupt {
        run_id: String,
    },
    Clear {
        run_id: String,
    },
    History {
        task_id: Option<String>,
        limit: usize,
    },
    Show {
        run_id: String,
    },
    Reload,
    Stop,
    /// Resume automatic dispatch suspended after repeated startup failures.
    ResumeDispatch,
    /// Take the named lock for an active run; never waits.
    LockAcquire {
        name: String,
        run_id: String,
    },
    /// Return a named lock. Without `force` only its holder may release it.
    LockRelease {
        name: String,
        run_id: Option<String>,
        force: bool,
    },
    LockList,
    /// Replace the task's next run with `due_at`, or with `None` remove the
    /// override so the regular schedule applies.
    Reschedule {
        task_id: String,
        due_at: Option<DateTime<Utc>>,
        reason: Option<String>,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RpcRequest {
    pub id: String,
    pub command: Command,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RpcResponse {
    pub id: String,
    pub result: Option<serde_json::Value>,
    pub error: Option<String>,
}
