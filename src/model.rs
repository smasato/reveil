use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fmt::Write, path::PathBuf};

pub mod delegation;
mod error;
mod manual;
pub(crate) use error::CommandError;
pub use error::ErrorCode;
pub use manual::{ManualGuard, ModelSettings};

/// Size of compact JSON on the wire without allocating another encoded copy.
pub(crate) fn json_len(value: &(impl Serialize + ?Sized)) -> serde_json::Result<usize> {
    struct Length(usize);
    impl std::io::Write for Length {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 += buf.len();
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut length = Length(0);
    serde_json::to_writer(&mut length, value)?;
    Ok(length.0)
}

struct HashWriter(Sha256);

impl std::io::Write for HashWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn digest(value: &(impl Serialize + ?Sized), suffix: &[u8]) -> String {
    let mut hash = HashWriter(Sha256::new());
    serde_json::to_writer(&mut hash, value).expect("writing task inputs into a digest cannot fail");
    hash.0.update(suffix);
    let mut hex = String::with_capacity(64);
    for byte in hash.0.finalize() {
        write!(hex, "{byte:02x}").unwrap();
    }
    hex
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Settings {
    pub max_concurrent: usize,
    /// Concurrent pre-launch screening checks (`probe`, resource-free
    /// `preflight`, and `sources` comparisons) that run outside execution slots.
    #[serde(default = "max_preflight_concurrent_default")]
    pub max_preflight_concurrent: usize,
    /// The Tern session whose tabs hold the runs.
    #[serde(default = "tern_session_default")]
    pub tern_session: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_name: Option<String>,
    /// Usage-aware deferral and pull-forward; `None` when `[usage]` is absent.
    #[serde(default)]
    pub usage: Option<crate::usage::UsagePolicy>,
    /// How many runs may hold each named resource at once. Tasks name the
    /// resources their runs hold in `resources`.
    #[serde(default)]
    pub resource_limits: BTreeMap<String, usize>,
    /// How this machine lends its runs to other workers.
    #[serde(default)]
    pub delegation: delegation::Policy,
    /// The daemon this machine takes runs from; `None` without `[worker]`.
    #[serde(default)]
    pub worker: Option<delegation::Link>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AdvisorReviewMode {
    Turn,
    AgentEnd,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AdvisorSyncBacklog {
    Off,
    #[serde(rename = "1")]
    One,
    #[serde(rename = "3")]
    Three,
    #[serde(rename = "5")]
    Five,
    Strict,
}

/// Maximum number of runs in one chain, including the first run.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(expecting = "loop_limit must be a positive integer or \"unlimited\"")]
pub enum LoopLimit {
    #[serde(rename = "unlimited")]
    Unlimited,
    #[serde(untagged)]
    Count(std::num::NonZeroU32),
}

impl Default for LoopLimit {
    fn default() -> Self {
        Self::Count(std::num::NonZeroU32::MIN)
    }
}

impl LoopLimit {
    pub(crate) fn allows_more(self, iteration: u64) -> bool {
        match self {
            Self::Unlimited => true,
            Self::Count(limit) => iteration < u64::from(limit.get()),
        }
    }
}

/// Only the first run can be manual. Replacing an unstarted run keeps its place.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoopState {
    pub iteration: u64,
    pub limit: LoopLimit,
    pub parent_run: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_before: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_end: Option<DateTime<Utc>>,
    /// Identifies the timing rules that originated a repeat, including across restarts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) policy: Option<String>,
}

impl LoopState {
    pub(crate) fn first(limit: LoopLimit) -> Self {
        Self {
            iteration: 1,
            limit,
            parent_run: None,
            not_before: None,
            window_end: None,
            policy: None,
        }
    }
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
    /// Alert when a scheduled task goes this long without a completed check.
    #[serde(default)]
    pub max_unchecked_secs: Option<u64>,
    /// How late an automatic occurrence may reserve its first execution slot.
    #[serde(default)]
    pub max_start_delay_secs: Option<u64>,
    pub model: Option<String>,
    pub thinking: Option<String>,
    /// omp model for the advisor role of this task's runs; `None` keeps the
    /// user's omp settings.
    #[serde(default)]
    pub advisor_model: Option<String>,
    /// Each unset advisor option inherits independently from omp.
    #[serde(default)]
    pub advisor_enabled: Option<bool>,
    #[serde(default)]
    pub advisor_review_mode: Option<AdvisorReviewMode>,
    #[serde(default)]
    pub advisor_review_interval: Option<u64>,
    #[serde(default)]
    pub advisor_sync_backlog: Option<AdvisorSyncBacklog>,
    /// Ordered omp retry selectors by role or model. Omission keeps omp's chains.
    #[serde(default)]
    pub fallback_chains: Option<BTreeMap<String, Vec<String>>>,
    /// Both schedule fields are empty for a polling-only task.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub rrule: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub dtstart: String,
    /// Delay between checks for work, independent of regular occurrences.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poll_interval_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poll_windows: Option<crate::windows::ExecutionWindows>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_poll_failures: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_poll_unchecked_secs: Option<u64>,
    /// Lightweight repository checks that need a slot but no named resources.
    #[serde(default)]
    pub probe: Vec<String>,
    /// Shell commands that must all succeed in `repo` before a run is
    /// prepared; otherwise the occurrence is skipped.
    #[serde(default)]
    pub preflight: Vec<String>,
    /// Shell commands with the same contract, run in the fresh worktree
    /// after setup and before the run's tab exists.
    #[serde(default)]
    pub worktree_preflight: Vec<String>,
    /// Repository-relative globs whose committed inputs matter for this task.
    #[serde(default)]
    pub sources: Vec<String>,
    /// Local files that invalidate a reused check, not the task's saved context.
    #[serde(default)]
    pub inputs: Vec<PathBuf>,
    /// Stop automatic launches at either calendar limit. Manual runs still count.
    #[serde(default)]
    pub budget: Option<Budget>,
    /// Present when the agent may choose when the task runs next.
    #[serde(default)]
    pub reschedule: Option<Reschedule>,
    /// Permit an extra, keyed check without moving a regular occurrence.
    #[serde(default)]
    pub follow_up: bool,
    /// A regular occurrence may queue another run after a successful change.
    #[serde(default)]
    pub loop_limit: LoopLimit,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub loop_interval_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loop_windows: Option<crate::windows::ExecutionWindows>,
    /// Whether a usage window below its `defer_below` may delay scheduled
    /// runs. Only meaningful with `[usage]`.
    #[serde(default = "usage_defer_default")]
    pub usage_defer: bool,
    /// Whether a usage window that resets soon with room left may start
    /// the task early. Only meaningful with `[usage]`.
    #[serde(default = "pull_default")]
    pub pull: bool,
    /// Entries of `settings.resource_limits` that a run of this task holds
    /// while it occupies an execution slot.
    #[serde(default)]
    pub resources: Vec<String>,
    /// Whether the daemon releases the task lock of a run that asked for
    /// attention with one GitHub pull request as its only artifact, once it
    /// verifies that the pull request was merged.
    #[serde(default)]
    pub auto_clear_merged_pr: bool,
    /// Workers that take this task's runs before this machine does, in order
    /// of preference.
    #[serde(default)]
    pub workers: Vec<String>,
    /// Shell commands that look for work a lent run left behind before this
    /// machine repeats it.
    #[serde(default)]
    pub reclaim_checks: Vec<String>,
}

/// USD per local calendar day and ISO week, in the task's timezone.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Budget {
    pub daily_usd: Option<f64>,
    pub weekly_usd: Option<f64>,
}

fn usage_defer_default() -> bool {
    true
}

fn pull_default() -> bool {
    true
}

/// Bounds on the delay an agent may request through `next_run`, counted
/// from when reveil reads its report.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Reschedule {
    pub min_secs: u64,
    pub max_secs: u64,
}

/// A task's last useful decisions, not instructions for the next session.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Memory {
    pub decision: String,
    pub watch: Vec<String>,
    pub next_check: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TaskMemory {
    #[serde(flatten)]
    pub memory: Memory,
    pub source_run: String,
    pub updated_at: DateTime<Utc>,
    /// Whether the task's execution inputs differ from those `source_run`
    /// worked with. Derived when read; ignored when saved.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub task_changed: bool,
}

/// A later report from the same conversation is a new revision even if the
/// decision text is unchanged.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryGuard {
    pub source_run: String,
    pub revision: i64,
}

/// A pull request a run left open on purpose for a later run of its task, as
/// that run reported it: a lead to re-check, never the pull request's current
/// state and never an approval.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskHold {
    /// URL of the pull request.
    pub pr: String,
    /// Full ID of the commit at the pull request's head when it was held.
    pub head: String,
    pub reason: String,
    pub source_run: String,
    pub updated_at: DateTime<Utc>,
}

pub(crate) const FOLLOW_UP_LIFETIME: chrono::TimeDelta = chrono::TimeDelta::days(7);

/// The deadline is shared by every check in a chain, not reset on each report.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FollowUp {
    pub task_id: String,
    pub key: String,
    pub reason: String,
    #[serde(rename = "ref")]
    pub reference: Option<String>,
    pub due_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub source_run: String,
    pub attempt: u32,
}

/// A one-time replacement for a task's next scheduled run: reveil skips the
/// regular occurrences until `due_at`, starts the task once, then returns
/// to the regular schedule.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Override {
    pub task_id: String,
    pub due_at: DateTime<Utc>,
    /// Set only when an agent's report requested the change.
    pub source_run: Option<String>,
    #[serde(default)]
    pub usage_deferred: bool,
    pub reason: Option<String>,
    pub created_at: DateTime<Utc>,
    /// Schedule fields of the task when the override was saved; a mismatch
    /// means the schedule changed and the override no longer applies.
    pub schedule: String,
}

/// Opaque comparison token for the schedule and action shown in a review.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ScheduleGuard(String);

impl ScheduleGuard {
    pub(crate) fn for_review(
        task: &Task,
        due_at: Option<DateTime<Utc>>,
        saved: Option<&Override>,
        times: &impl Serialize,
    ) -> Self {
        Self(digest(
            &(
                &task.id,
                task.enabled,
                &task.timezone,
                &task.dtstart,
                &task.rrule,
                task.reschedule,
                due_at,
                saved,
                times,
            ),
            b"reveil-schedule-review-v1",
        ))
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ReschedulePreview {
    pub guard: ScheduleGuard,
    pub current_at: Option<DateTime<Utc>>,
    pub proposed_at: Option<DateTime<Utc>>,
    pub timezone: String,
    pub skipped: Vec<DateTime<Utc>>,
    pub more_skipped: bool,
    pub current_override: Option<Override>,
}

impl Override {
    /// Whether the override is still ahead of a forecast's reference time.
    /// An elapsed override can still be needed by the daemon to record a miss.
    pub(crate) fn is_future_at(&self, now: DateTime<Utc>) -> bool {
        self.due_at > now
    }

    /// Why this override no longer applies to `task`, if it does not.
    pub fn invalid_for(&self, task: Option<&Task>) -> Option<&'static str> {
        let Some(task) = task else {
            return Some("task removed from the configuration");
        };
        if !task.enabled {
            return Some("task disabled");
        }
        if !task.has_schedule() || self.schedule != task.schedule_fingerprint() {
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
    pub fn has_schedule(&self) -> bool {
        !self.rrule.is_empty() && !self.dtstart.is_empty()
    }

    pub(crate) fn has_advisor_overrides(&self) -> bool {
        self.advisor_enabled.is_some()
            || self.advisor_review_mode.is_some()
            || self.advisor_review_interval.is_some()
            || self.advisor_sync_backlog.is_some()
    }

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

fn tern_session_default() -> String {
    "reveil".into()
}

fn max_preflight_concurrent_default() -> usize {
    2
}

/// What caused a run to be queued, independent of its current segment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RunTrigger {
    Regular,
    Manual,
    Rescheduled,
    Poll,
    PulledForward,
    FollowUp,
    Loop,
}

impl RunTrigger {
    /// `pulled` comes from the run's audit history; `follow_up` from its bound check.
    pub(crate) fn from_launch(run: &RunRecord, pulled: bool, follow_up: bool) -> Self {
        if pulled {
            Self::PulledForward
        } else if follow_up {
            Self::FollowUp
        } else if run.is_loop_continuation() {
            Self::Loop
        } else {
            Self::from_run_flags(run.manual, run.rescheduled, run.polled)
        }
    }

    /// Origins that can be read without the run's audit history.
    pub(crate) fn from_run_flags(manual: bool, rescheduled: bool, polled: bool) -> Self {
        if manual {
            Self::Manual
        } else if rescheduled {
            Self::Rescheduled
        } else if polled {
            Self::Poll
        } else {
            Self::Regular
        }
    }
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
    /// Run-unique work branch, allocated when the daemon prepares the
    /// worktree. Empty until then and for runs that never started.
    pub branch: String,
    /// Worktree the daemon created for this run; the agent's working directory.
    pub worktree: Option<PathBuf>,
    /// Outcome of the post-success worktree cleanup, for inspection.
    pub cleanup: Option<String>,
    pub result_path: PathBuf,
    pub target: Option<TernTarget>,
    pub native_session: Option<NativeSession>,
    /// Only while omp is waiting. Past requests remain in event snapshots.
    #[serde(default)]
    pub approval: Option<Approval>,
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
    /// Queued by an automatic poll, not by a later iteration of its loop.
    #[serde(default)]
    pub polled: bool,
    /// A nonempty check key, or an empty marker for an inconclusive check.
    /// `None` means the run did not contribute a key. The `inputs` event
    /// identifies the task definition, local inputs and checked Git revision.
    #[serde(default)]
    pub preflight_key: Option<String>,
    /// `worker_id` of the machine that executed the run. `None` until it
    /// starts, and where the machine has no `worker_id`.
    #[serde(default)]
    pub worker_id: Option<String>,
    /// The only worker allowed to execute this run, when its request named one.
    #[serde(default)]
    pub requested_worker: Option<String>,
    #[serde(default)]
    pub loop_state: Option<LoopState>,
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

/// Safe labels for the oldest outstanding request, not the command or prompt.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Approval {
    pub tool: Option<String>,
    pub target: Option<String>,
    pub requested_at: DateTime<Utc>,
    pub pending: usize,
}

#[derive(Clone, Debug)]
pub struct AgentObservation {
    pub status: String,
    pub native_session: Option<NativeSession>,
    pub approval: Option<Approval>,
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

/// A work item outside reveil that one run at a time may work on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claim {
    pub key: String,
    pub run_id: String,
    pub task_id: String,
    /// What the run recorded for whoever takes over, such as the item's
    /// state before the run changed it.
    pub note: Option<String>,
    pub claimed_at: DateTime<Utc>,
    /// The run is over and did not finish the item.
    pub abandoned: bool,
}

/// A pair on the wire, preserving the dashboard's status/segment guard.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RunGuard(pub Option<RunStatus>, pub Option<u32>);

impl RunGuard {
    pub(crate) fn matches(self, status: RunStatus, segment: u32) -> bool {
        self.0.is_none_or(|s| s == status) && self.1.is_none_or(|n| n == segment)
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum RunAction {
    Resume,
    Interrupt,
    Clear,
}

impl RunAction {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Resume => "resume",
            Self::Interrupt => "interrupt",
            Self::Clear => "clear",
        }
    }
}

/// The same eligibility rules apply to commands, Tern snapshots and completion
/// rows. A caller's optional guard can restrict these rules, never bypass them.
pub(crate) struct RunControls {
    pub status: RunStatus,
    pub finished: bool,
    pub awaiting_stop: bool,
    pub tab_closed: bool,
    pub released: bool,
    pub has_conversation_and_worktree: bool,
}

impl RunControls {
    /// A live approval waits for input; a completed needs_attention report
    /// survives the agent and its terminal.
    pub(crate) fn has_live_turn(&self) -> bool {
        !self.finished && (self.status.holds_slot() || self.status == RunStatus::Attention)
    }

    pub(crate) fn allows(&self, action: RunAction) -> bool {
        use RunStatus::*;
        if self.awaiting_stop {
            return false;
        }
        match action {
            RunAction::Interrupt => {
                (!self.finished && self.status == Queued)
                    || (!self.tab_closed && self.has_live_turn())
            }
            RunAction::Resume => {
                self.status.needs_recovery(self.finished) && self.has_conversation_and_worktree
            }
            RunAction::Clear => self.status.needs_recovery(self.finished) && !self.released,
        }
    }
}

impl RunStatus {
    /// A live approval is not a completed needs_attention report.
    pub(crate) fn needs_recovery(self, finished: bool) -> bool {
        matches!(
            self,
            Self::Failed | Self::Interrupted | Self::TimedOut | Self::Unknown
        ) || (self == Self::Attention && finished)
    }
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

impl Task {
    pub(crate) fn tz(&self) -> chrono_tz::Tz {
        self.timezone.parse().expect("validated task timezone")
    }

    pub(crate) fn first_loop(&self) -> LoopState {
        LoopState {
            policy: self.loop_policy(),
            ..LoopState::first(self.loop_limit)
        }
    }

    pub(crate) fn loop_policy(&self) -> Option<String> {
        if self.loop_interval_secs == 0 && self.loop_windows.is_none() {
            return None;
        }
        Some(digest(
            &(
                self.loop_limit,
                self.loop_interval_secs,
                &self.loop_windows,
                &self.timezone,
                &self.rrule,
                &self.dtstart,
                self.poll_interval_secs,
                &self.poll_windows,
            ),
            b"loop-v1",
        ))
    }
}

impl RunRecord {
    pub(crate) fn loop_wait_until(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.loop_state.as_ref()?.not_before.filter(|at| *at > now)
    }

    pub(crate) fn is_loop_continuation(&self) -> bool {
        self.loop_state
            .as_ref()
            .is_some_and(|state| state.iteration > 1)
    }

    pub(crate) fn controls(&self) -> RunControls {
        RunControls {
            status: self.status,
            finished: self.finished_at.is_some(),
            awaiting_stop: self.awaiting_stop,
            tab_closed: self.tab_closed,
            released: self.released,
            has_conversation_and_worktree: self.native_session.is_some() && self.worktree.is_some(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    Status,
    Doctor,
    TestNotification,
    CleanupList,
    CleanupInspect {
        run_id: String,
    },
    CleanupRetry {
        run_id: String,
    },
    /// Check for work without scheduling or launching a run.
    Check {
        task_id: String,
    },
    Run {
        task_id: String,
    },
    RunIfCurrent {
        task_id: String,
        guard: ManualGuard,
    },
    /// A separate method keeps older daemons from ignoring one-run settings.
    RunWithSettings {
        task_id: String,
        guard: ManualGuard,
        settings: ModelSettings,
    },
    /// Queue at most one run per `key`. A repeated request returns the run it
    /// already created. An absent `choice` value keeps the task's setting and
    /// an empty one leaves it to omp.
    RunOnce {
        key: String,
        task_id: String,
        choice: ModelSettings,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        guard: Option<ManualGuard>,
    },
    /// Queue a manual run that only `worker` may execute. A separate method
    /// keeps older daemons from running it on the wrong machine. `choice` is
    /// read as in `RunOnce`.
    RunOn {
        worker: String,
        task_id: String,
        choice: ModelSettings,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        guard: Option<ManualGuard>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<String>,
    },
    /// A distinct method prevents an old daemon from accepting a single run instead.
    RunLoop {
        task_id: String,
        choice: ModelSettings,
        guard: Option<ManualGuard>,
        worker: Option<String>,
        key: Option<String>,
    },
    /// One exchange with a worker: its state for the runs it holds, and the
    /// next run for it.
    WorkerSync(Box<delegation::Request>),
    /// Install a staged conversation only after validating its transcript.
    InstallWorkerSessions {
        run_id: String,
        upload: String,
        transcript: PathBuf,
    },
    RunPreview {
        task_id: String,
    },
    RunLoopPreview {
        task_id: String,
    },
    Resume {
        run_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected: Option<RunGuard>,
    },
    /// A separate method keeps older daemons from resuming without the message.
    ResumeWithMessage {
        run_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected: Option<RunGuard>,
        message: String,
    },
    Interrupt {
        run_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected: Option<RunGuard>,
    },
    Clear {
        run_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected: Option<RunGuard>,
    },
    /// The operator checked the worker after it lost a pending stop.
    ConfirmStopped {
        run_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected: Option<RunGuard>,
    },
    HistoryPage(crate::store::history::HistoryQuery),
    RunState {
        run_id: String,
    },
    History {
        task_id: Option<String>,
        limit: usize,
    },
    /// A run and its events in pages that each fit one reply.
    ShowPage(crate::store::history::ShowQuery),
    Reload,
    Stop,
    /// Resume automatic dispatch suspended after repeated startup failures.
    ResumeDispatch,
    /// Resume just the repository or task named by `status`.
    ResumeScope {
        scope: String,
        key: String,
    },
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
    /// Claim a work item for an active run; never waits. `take_over` instead
    /// takes the abandoned claim of that run, and nothing else.
    ClaimAcquire {
        key: String,
        run_id: String,
        note: Option<String>,
        take_over: Option<String>,
    },
    /// Give a claim back. Without `force` only its run may do so.
    ClaimRelease {
        key: String,
        run_id: Option<String>,
        force: bool,
    },
    ClaimList,
    ClearMemory {
        task_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected: Option<MemoryGuard>,
    },
    CancelFollowUp {
        task_id: String,
        key: String,
    },
    /// Cancel only the reservation the caller reviewed, not a later reuse of its key.
    CancelFollowUpIfCurrent {
        task_id: String,
        key: String,
        reservation: String,
    },
    /// Replace the task's next run with `due_at`, or with `None` remove the
    /// override so the regular schedule applies.
    Reschedule {
        task_id: String,
        due_at: Option<DateTime<Utc>>,
        reason: Option<String>,
    },
    /// Review a replacement or restoration without modifying the schedule.
    PreviewReschedule {
        task_id: String,
        due_at: Option<DateTime<Utc>>,
    },
    /// Apply only the action the user reviewed, while its schedule is current.
    RescheduleIfCurrent {
        task_id: String,
        due_at: Option<DateTime<Utc>>,
        reason: Option<String>,
        expected: ScheduleGuard,
    },
}

const MAX_RESUME_MESSAGE_BYTES: usize = 64 * 1024;

pub(crate) fn check_resume_message(message: &str) -> Result<(), CommandError> {
    if message.trim().is_empty() || message.len() > MAX_RESUME_MESSAGE_BYTES {
        return Err(CommandError::new(
            ErrorCode::InvalidArguments,
            format!(
                "the resume message must be nonblank and at most {MAX_RESUME_MESSAGE_BYTES} bytes"
            ),
        ));
    }
    Ok(())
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<ErrorCode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocking_run_id: Option<String>,
}
