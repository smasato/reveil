//! TOML configuration: load, validate, and edit the user-wide config file
//! and the task files next to it.
//!
//! Main file (`config.toml`, no repository-local discovery):
//!
//! ```toml
//! [settings]
//! max_concurrent = 2
//! max_preflight_concurrent = 2 # screening checks before execution slots (0 disables)
//! tern_session = "reveil" # the Tern session whose tabs hold the runs
//!
//! [settings.resource_limits]  # optional; file-only
//! browser = 1           # runs that may hold the resource at once, >= 1
//!
//! [defaults]            # inheritable task fields only
//! repo = "~/src/example"          # absolute or ~/-prefixed
//! base_branch = "main"            # required effective (task or defaults)
//! base_remote = "origin"
//! timezone = "Asia/Tokyo"
//! timeout = "2h"
//! # max_start_delay = "30m" skips a scheduled run that cannot start in time
//! # max_unchecked = "48h" flags a task that goes too long without a check
//! # model / "thinking" optional; omission means omp native inheritance
//! # advisor_model = "anthropic/claude-opus-5-5:high" sets omp's advisor role
//! # for the run (file-only, like preflight)
//! # advisor_enabled = true
//! # advisor_review_mode = "turn"  # turn or agent-end
//! # advisor_review_interval = 5   # every fifth eligible update
//! # advisor_sync_backlog = "off"  # off, 1, 3, 5, or strict
//! # fallback_chains = { "openai-codex/*" = ["anthropic/claude-opus-5-5:high"] }
//! # reschedule = true lets the agent choose the next run, within
//! # reschedule_min (default 15m) and reschedule_max (default 7d)
//! # follow_up = true permits up to 3 extra checks per chain within 7 days
//! # loop_limit = 3             # up to three runs per occurrence, including the first
//! # usage_defer = false keeps scheduled runs from waiting on [usage]
//! # pull = false keeps [usage] from starting the task early
//! # probe = ["check-for-work"] runs in repo before reserving named resources
//! # resources = ["browser"] names the [settings.resource_limits] entries a
//! # run holds while it runs; a full resource keeps the run queued (file-only)
//! # auto_clear_merged_pr = true releases a run that waits for a human once
//! # the one pull request it reported is merged (file-only)
//!
//! [usage]               # optional; main file only
//! command = ["omp", "usage", "--json"]  # default
//! refresh = "5m"                        # default
//! defer_margin = "5m"                   # default; wait after a reset
//! pull_lookahead = "5h"                 # default
//! advisor_provider = "openai-codex"     # for tasks without advisor_model
//! [usage.windows."anthropic/5h"]        # <provider>/<window id>
//! defer_below = 15                      # percent left
//! pull_within = "2h"                    # with pull_min_remaining
//! pull_min_remaining = 30
//! pull_floor = 50                       # no early runs below this percent
//!
//! [tasks.my-task]
//! description = "display label"
//! prompt = "inline prompt text"   # inline only; no prompt_file
//! enabled = false                 # task-local only; omitted means false
//! rrule = "FREQ=DAILY"
//! dtstart = "2025-01-01T08:00:04" # fixed local anchor, seconds preserved
//! # poll_interval = "5m"         # task-local; can replace rrule and dtstart
//! # poll_windows = [{ days = ["MO", "TU"], start = "09:00", end = "18:00" }]
//! #   automatic checks and the runs they queue start only inside these
//! #   windows (task-local, file-only; requires poll_interval)
//! # max_poll_unchecked = "1h"    # alert after this long without a conclusive
//! #   check; longer than poll_interval (task-local)
//! # max_poll_failures = 3        # alert after this many failed checks in a row
//! # loop_interval = "10m"        # wait after a successful run before the next
//! #   loop run; needs loop_limit above 1 (task-local)
//! # loop_windows = [{ days = ["SA"], start = "00:00", end = "06:00" }]
//! #   loop runs after the first start only inside these windows (file-only)
//! ```
//!
//! Task files (`tasks/*.toml` beside the main file, read in name order) group
//! related tasks. Each may hold `[defaults]` that override the main file's
//! defaults for its tasks only, a `[prompt]` table whose `header`/`footer`
//! wrap every task prompt in that file, and `[tasks.<id>]` tables. Task keys
//! are unique across all files.
//!
//! Prompt text shared across files lives in `snippets/<name>.md` beside the
//! main file. A prompt, header, or footer line that reads exactly
//! `{{include <name>}}` (surrounding whitespace allowed) is replaced by that
//! snippet; snippets cannot include other snippets.
//!
//! `Config` merges shared defaults into each task so consumers always see the
//! effective values. Edits go through `toml_edit` to preserve comments, key
//! order, and quoting; every mutation locks a stable sibling sidecar (`fs2`),
//! opens and re-reads the target under the lock, validates the merged result
//! of all files, then atomically replaces the symlink-resolved target and
//! syncs it. A preview runs the same checks and the same edit in memory and
//! stops before the lock and the write.

pub(crate) mod explain;

use chrono::{DateTime, TimeDelta, Utc};
use chrono_tz::Tz;
use eyre::{Context, Result, eyre};
use fs2::FileExt;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use crate::model::delegation::{Link, Placement, Policy};
use crate::model::{
    AdvisorReviewMode, AdvisorSyncBacklog, Budget, CommandError, ErrorCode, LoopLimit,
    ModelSettings, Reschedule, Settings, Task,
};
use crate::usage::{Pull, UsagePolicy, WindowPolicy};
use crate::windows::ExecutionWindows;
use explain::{IncludedSnippet, PromptPartKind, Scope, Trace};

/// Loaded configuration with task defaults already merged in.
#[derive(Clone, Debug)]
pub struct Config {
    pub settings: Settings,
    pub tasks: BTreeMap<String, Task>,
    /// File that defines each task: the main config or a task file.
    pub sources: BTreeMap<String, PathBuf>,
}

/// Directory of task files, beside the main config file.
const TASKS_DIR: &str = "tasks";

/// Directory of prompt snippets, beside the main config file.
const SNIPPETS_DIR: &str = "snippets";

/// Marker that starts an include line; any line containing it must be a
/// well-formed include, so a typo fails loudly instead of reaching omp.
const INCLUDE_MARK: &str = "{{include";

/// Fields accepted in `[settings]`.
pub(crate) const SETTINGS_FIELDS: &[&str] = &[
    "max_concurrent",
    "max_preflight_concurrent",
    "tern_session",
    "worker_id",
    "worker_name",
];

/// Fields accepted in `[defaults]` and also overridable per task.
pub(crate) const COMMON_FIELDS: &[&str] = &[
    "repo",
    "base_remote",
    "base_branch",
    "timezone",
    "timeout",
    "max_start_delay",
    "max_unchecked",
    "model",
    "thinking",
    "advisor_enabled",
    "advisor_review_mode",
    "advisor_review_interval",
    "advisor_sync_backlog",
    "reschedule",
    "reschedule_min",
    "reschedule_max",
    "follow_up",
    "loop_limit",
];

/// Default bounds on an agent's `next_run` request: 15 minutes and 7 days.
const RESCHEDULE_MIN_SECS: u64 = 15 * 60;
const RESCHEDULE_MAX_SECS: u64 = 7 * 24 * 60 * 60;

/// omp `--thinking` accepts exactly these values.
pub(crate) const THINKING_VALUES: &[&str] = &[
    "off",
    "minimal",
    "low",
    "medium",
    "high",
    "xhigh",
    "max",
    "persistent",
    "auto",
];

/// Editable task fields, in the order used when writing a new task.
pub(crate) const TASK_FIELDS: &[&str] = &[
    "description",
    "prompt",
    "enabled",
    "repo",
    "base_remote",
    "base_branch",
    "timezone",
    "timeout",
    "max_start_delay",
    "max_unchecked",
    "model",
    "thinking",
    "advisor_enabled",
    "advisor_review_mode",
    "advisor_review_interval",
    "advisor_sync_backlog",
    "reschedule",
    "reschedule_min",
    "reschedule_max",
    "follow_up",
    "loop_limit",
    "loop_interval",
    "rrule",
    "dtstart",
    "poll_interval",
    "max_poll_unchecked",
    "max_poll_failures",
];

/// Task tables that hold lists of windows: read from the file, never set as
/// a scalar.
const WINDOW_FIELDS: [&str; 2] = ["poll_windows", "loop_windows"];

/// Task fields that mean nothing without `poll_interval`.
const POLL_OPTIONS: [&str; 3] = ["poll_windows", "max_poll_unchecked", "max_poll_failures"];

/// Task fields that mean nothing when a loop cannot repeat.
const LOOP_CONTROLS: [&str; 2] = ["loop_interval", "loop_windows"];

/// `task add` may seed a detector but a scalar edit must not replace a list.
const ADD_TASK_COMMANDS: &[&str] = &["probe", "preflight"];

/// Only `task set` uses empty strings to delete timing fields.
const TIMING_FIELDS: [&str; 3] = ["rrule", "dtstart", "poll_interval"];

// ---------------------------------------------------------------------------
// Raw file shape (serde). Unknown fields are denied so typos fail loudly.
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFile {
    #[serde(default)]
    settings: RawSettings,
    #[serde(default)]
    defaults: RawDefaults,
    usage: Option<RawUsage>,
    #[serde(default)]
    delegation: RawDelegation,
    worker: Option<RawWorker>,
    #[serde(default)]
    tasks: BTreeMap<String, TaskEntry>,
}

/// How this machine lends runs to the workers its tasks name.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDelegation {
    grace: Option<RawDuration>,
    shared_locks: Option<Vec<String>>,
    #[serde(default)]
    placement: Placement,
}

/// Where this machine takes runs from.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawWorker {
    origin: String,
    binary: Option<String>,
    require_ac: Option<bool>,
    max_runs: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawUsage {
    command: Option<Vec<String>>,
    refresh: Option<RawDuration>,
    defer_margin: Option<RawDuration>,
    pull_lookahead: Option<RawDuration>,
    advisor_provider: Option<String>,
    #[serde(default)]
    windows: BTreeMap<String, RawUsageWindow>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawUsageWindow {
    defer_below: Option<f64>,
    pull_within: Option<RawDuration>,
    pull_min_remaining: Option<f64>,
    pull_floor: Option<f64>,
}

/// A `tasks/*.toml` file: no `[settings]`, optional shared prompt parts.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTaskFile {
    #[serde(default)]
    defaults: RawDefaults,
    #[serde(default)]
    prompt: RawPrompt,
    #[serde(default)]
    tasks: BTreeMap<String, TaskEntry>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPrompt {
    header: Option<String>,
    footer: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSettings {
    max_concurrent: Option<i64>,
    max_preflight_concurrent: Option<i64>,
    tern_session: Option<String>,
    worker_id: Option<String>,
    worker_name: Option<String>,
    #[serde(default)]
    resource_limits: BTreeMap<String, i64>,
}

/// A duration field accepts a duration string ("2h") or bare integer seconds.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawDuration {
    String(String),
    Seconds(i64),
}

/// omp counts eligible updates using JavaScript safe integers.
#[derive(Debug, Deserialize)]
#[serde(try_from = "i64")]
struct ReviewInterval(u64);

impl TryFrom<i64> for ReviewInterval {
    type Error = &'static str;

    fn try_from(value: i64) -> Result<Self, Self::Error> {
        if !(1..=9_007_199_254_740_991).contains(&value) {
            return Err("advisor_review_interval must be between 1 and 9007199254740991");
        }
        Ok(Self(value as u64))
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDefaults {
    workers: Option<Vec<String>>,
    reclaim_checks: Option<Vec<String>>,
    repo: Option<String>,
    base_remote: Option<String>,
    base_branch: Option<String>,
    timezone: Option<String>,
    timeout: Option<RawDuration>,
    max_start_delay: Option<RawDuration>,
    max_unchecked: Option<RawDuration>,
    model: Option<String>,
    thinking: Option<String>,
    advisor_model: Option<String>,
    advisor_enabled: Option<bool>,
    advisor_review_mode: Option<AdvisorReviewMode>,
    advisor_review_interval: Option<ReviewInterval>,
    advisor_sync_backlog: Option<AdvisorSyncBacklog>,
    fallback_chains: Option<BTreeMap<String, Vec<String>>>,
    probe: Option<Vec<String>>,
    preflight: Option<Vec<String>>,
    worktree_preflight: Option<Vec<String>>,
    reschedule: Option<bool>,
    reschedule_min: Option<RawDuration>,
    reschedule_max: Option<RawDuration>,
    follow_up: Option<bool>,
    loop_limit: Option<LoopLimit>,
    usage_defer: Option<bool>,
    pull: Option<bool>,
    resources: Option<Vec<String>>,
    sources: Option<Vec<String>>,
    inputs: Option<Vec<String>>,
    budget: Option<Budget>,
    auto_clear_merged_pr: Option<bool>,
}

/// Keep a bad field local to its named task. Errors outside a task, including
/// TOML syntax and duplicate definitions, still reject the entire file.
#[derive(Debug)]
struct TaskEntry(Result<RawTask, toml::de::Error>);

impl<'de> Deserialize<'de> for TaskEntry {
    fn deserialize<D: serde::Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        Ok(Self(toml::Value::deserialize(input)?.try_into()))
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTask {
    workers: Option<Vec<String>>,
    reclaim_checks: Option<Vec<String>>,
    description: Option<String>,
    prompt: Option<String>,
    enabled: Option<bool>,
    rrule: Option<String>,
    dtstart: Option<String>,
    poll_interval: Option<RawDuration>,
    poll_windows: Option<ExecutionWindows>,
    max_poll_unchecked: Option<RawDuration>,
    max_poll_failures: Option<std::num::NonZeroU32>,
    loop_interval: Option<RawDuration>,
    loop_windows: Option<ExecutionWindows>,
    repo: Option<String>,
    base_remote: Option<String>,
    base_branch: Option<String>,
    timezone: Option<String>,
    timeout: Option<RawDuration>,
    max_start_delay: Option<RawDuration>,
    max_unchecked: Option<RawDuration>,
    model: Option<String>,
    thinking: Option<String>,
    advisor_model: Option<String>,
    advisor_enabled: Option<bool>,
    advisor_review_mode: Option<AdvisorReviewMode>,
    advisor_review_interval: Option<ReviewInterval>,
    advisor_sync_backlog: Option<AdvisorSyncBacklog>,
    fallback_chains: Option<BTreeMap<String, Vec<String>>>,
    probe: Option<Vec<String>>,
    preflight: Option<Vec<String>>,
    worktree_preflight: Option<Vec<String>>,
    reschedule: Option<bool>,
    reschedule_min: Option<RawDuration>,
    reschedule_max: Option<RawDuration>,
    follow_up: Option<bool>,
    loop_limit: Option<LoopLimit>,
    usage_defer: Option<bool>,
    pull: Option<bool>,
    resources: Option<Vec<String>>,
    sources: Option<Vec<String>>,
    inputs: Option<Vec<String>>,
    budget: Option<Budget>,
    auto_clear_merged_pr: Option<bool>,
}

// ---------------------------------------------------------------------------
// Loading / parsing
// ---------------------------------------------------------------------------

/// Read and validate the main config and every task file, resolving
/// symlinks first.
pub fn load(path: &Path) -> Result<Config> {
    load_with(path, None, None, None)
}

/// Keep scheduling valid tasks without mistaking invalid siblings for removals.
pub(crate) fn load_for_scheduler(path: &Path) -> Result<(Config, BTreeMap<String, String>)> {
    let mut errors = BTreeMap::new();
    let config = load_with(path, None, None, Some(&mut errors))?;
    Ok((config, errors))
}

/// `replace` substitutes the text of one resolved file so an edit can be
/// validated before writing. `trace` records how one task was resolved.
fn load_with(
    path: &Path,
    replace: Option<(&Path, &str)>,
    mut trace: Option<&mut Trace<'_>>,
    errors: Option<&mut BTreeMap<String, String>>,
) -> Result<Config> {
    let (raw, files) = read_files(path, replace, trace.as_deref_mut(), None)?;
    let mut snippets = Snippets::new(Some(snippets_dir(path)));
    build_config(path, &raw, &files, &mut snippets, trace, errors)
}

/// Read and parse the main config and every task file, in merge order.
/// When reviewing a task, keep the resolved path actually read rather than
/// following the link a second time after parsing all the other files.
fn read_files(
    path: &Path,
    replace: Option<(&Path, &str)>,
    mut trace: Option<&mut Trace<'_>>,
    mut reviewed: Option<(&str, &mut PathBuf)>,
) -> Result<(RawFile, Vec<(PathBuf, RawTaskFile)>)> {
    let read = |file: &Path| -> Result<(String, PathBuf)> {
        let target = resolve(file)?;
        let text = if let Some((replaced, text)) = replace
            && replaced == target
        {
            text.to_owned()
        } else {
            std::fs::read_to_string(&target)
                .wrap_err_with(|| format!("read config {}", target.display()))?
        };
        Ok((text, target))
    };
    let mut record = |tasks: &BTreeMap<String, TaskEntry>, target: PathBuf| {
        if let Some((id, resolved)) = &mut reviewed
            && tasks.contains_key(*id)
        {
            **resolved = target;
        }
    };
    let (main_text, target) = read(path)?;
    let raw: RawFile = toml::from_str(&main_text)
        .wrap_err("invalid TOML config")
        .wrap_err_with(|| format!("invalid config {}", path.display()))?;
    record(&raw.tasks, target);
    if let Some(trace) = trace.as_deref_mut() {
        trace.main_text = main_text;
    }
    let mut files = Vec::new();
    for file in task_files(path)? {
        let (text, target) = read(&file)?;
        let parsed: RawTaskFile = toml::from_str(&text)
            .wrap_err("invalid TOML task file")
            .wrap_err_with(|| format!("invalid task file {}", file.display()))?;
        record(&parsed.tasks, target);
        if let Some(trace) = trace.as_deref_mut()
            && parsed.tasks.contains_key(trace.id)
        {
            trace.task_file_text = Some(text);
        }
        files.push((file, parsed));
    }
    Ok((raw, files))
}

/// Parse main config text alone (no task files) into a validated `Config`.
/// Without a config path there is no snippet directory, so includes fail.
pub fn parse(text: &str) -> Result<Config> {
    let raw: RawFile = toml::from_str(text).wrap_err("invalid TOML config")?;
    build_config(
        Path::new("config.toml"),
        &raw,
        &[],
        &mut Snippets::new(None),
        None,
        None,
    )
}

/// The task directory that belongs to the main config at `path`.
pub fn tasks_dir(path: &Path) -> PathBuf {
    path.parent()
        .unwrap_or_else(|| Path::new("."))
        .join(TASKS_DIR)
}

/// The snippet directory that belongs to the main config at `path`.
pub fn snippets_dir(path: &Path) -> PathBuf {
    path.parent()
        .unwrap_or_else(|| Path::new("."))
        .join(SNIPPETS_DIR)
}

/// Task files in name order: visible `*.toml` entries of the task
/// directory that are (or link to) regular files. A missing directory means
/// no task files.
pub fn task_files(path: &Path) -> Result<Vec<PathBuf>> {
    visible_files(&tasks_dir(path), ".toml")
}

/// Snippet files in name order: visible `*.md` entries of the snippet
/// directory that are (or link to) regular files.
pub fn snippet_files(path: &Path) -> Result<Vec<PathBuf>> {
    visible_files(&snippets_dir(path), ".md")
}

fn visible_files(dir: &Path, extension: &str) -> Result<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error).wrap_err_with(|| format!("read directory {}", dir.display()));
        }
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.wrap_err_with(|| format!("read directory {}", dir.display()))?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') || !name.ends_with(extension) {
            continue;
        }
        let file = entry.path();
        // A dangling link, or an entry removed after listing, counts as
        // absent: failing here would stop the daemon's reload stamp. A
        // snippet that is still referenced fails `load` as a config error.
        match std::fs::metadata(&file) {
            Ok(meta) if meta.is_file() => files.push(file),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).wrap_err_with(|| format!("stat {}", file.display()));
            }
        }
    }
    files.sort();
    Ok(files)
}

/// Lazily read, validated snippets, each read once per load.
struct Snippets {
    dir: Option<PathBuf>,
    loaded: BTreeMap<String, Snippet>,
}

struct Snippet {
    text: String,
    // Leading newlines are omitted in the prompt but count in source lines.
    start: usize,
}

impl Snippets {
    fn new(dir: Option<PathBuf>) -> Self {
        Self {
            dir,
            loaded: BTreeMap::new(),
        }
    }

    fn path(&self, name: &str) -> Result<PathBuf> {
        let dir = self
            .dir
            .as_ref()
            .ok_or_else(|| eyre!("snippet '{name}': includes need a config file"))?;
        Ok(dir.join(format!("{name}.md")))
    }

    fn get(&mut self, name: &str) -> Result<&Snippet> {
        if !self.loaded.contains_key(name) {
            let file = self.path(name)?;
            let mut text = std::fs::read_to_string(&file)
                .wrap_err_with(|| format!("snippet '{name}': read {}", file.display()))?;
            if text.contains(INCLUDE_MARK) {
                return Err(eyre!(
                    "snippet '{name}': snippets cannot include other snippets"
                ));
            }
            if text.trim().is_empty() {
                return Err(eyre!("snippet '{name}': {} is empty", file.display()));
            }
            let start = text.len() - text.trim_start_matches('\n').len();
            text.truncate(text.trim_end_matches('\n').len());
            self.loaded
                .insert(name.to_string(), Snippet { text, start });
        }
        Ok(&self.loaded[name])
    }
}

/// A snippet name is the stem of its file in the snippet directory.
fn valid_snippet_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The snippet that an include line names; `None` for any other line.
fn include_name(line: &str) -> Result<Option<&str>> {
    if !line.contains(INCLUDE_MARK) {
        return Ok(None);
    }
    line.trim()
        .strip_prefix(INCLUDE_MARK)
        .and_then(|rest| rest.strip_suffix("}}"))
        .filter(|rest| rest.starts_with(char::is_whitespace))
        .map(str::trim)
        .filter(|name| valid_snippet_name(name))
        .map(Some)
        .ok_or_else(|| {
            eyre!(
                "an include must be a line of its own, `{{{{include NAME}}}}` with NAME \
                 made of ASCII letters, digits, '-' or '_'; got: {}",
                line.trim()
            )
        })
}

/// Append a prompt part, replacing every `{{include <name>}}` line.
fn expand_includes(
    prompt: &str,
    snippets: &mut Snippets,
    out: &mut String,
    mut includes: Option<&mut Vec<IncludedSnippet>>,
) -> Result<()> {
    if !prompt.contains(INCLUDE_MARK) {
        out.push_str(prompt);
        return Ok(());
    }
    for (index, line) in prompt.split('\n').enumerate() {
        if index > 0 {
            out.push('\n');
        }
        let Some(name) = include_name(line)? else {
            out.push_str(line);
            continue;
        };
        let snippet = snippets.get(name)?;
        out.push_str(&snippet.text[snippet.start..]);
        if let Some(includes) = includes.as_deref_mut() {
            let line = snippet.start + 1;
            includes.push(IncludedSnippet {
                file: snippets.path(name)?,
                line,
            });
        }
    }
    Ok(())
}

/// Change detector for the main config and the task files, including files
/// added or removed. `None` when the main config does not exist.
pub fn stamp(path: &Path) -> Result<Option<String>> {
    use std::os::unix::fs::MetadataExt;
    let describe = |file: &Path| -> Result<Option<String>> {
        match std::fs::metadata(file) {
            Ok(meta) => Ok(Some(format!(
                "{}:{}:{}:{}:{}:{}",
                file.display(),
                meta.dev(),
                meta.ino(),
                meta.mtime(),
                meta.mtime_nsec(),
                meta.len()
            ))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).wrap_err_with(|| format!("stat {}", file.display())),
        }
    };
    let Some(mut out) = describe(path)? else {
        return Ok(None);
    };
    for file in task_files(path)?.into_iter().chain(snippet_files(path)?) {
        if let Some(part) = describe(&file)? {
            out.push('|');
            out.push_str(&part);
        }
    }
    Ok(Some(out))
}

fn build_config(
    path: &Path,
    raw: &RawFile,
    files: &[(PathBuf, RawTaskFile)],
    snippets: &mut Snippets,
    mut trace: Option<&mut Trace<'_>>,
    mut errors: Option<&mut BTreeMap<String, String>>,
) -> Result<Config> {
    let mut settings = build_settings(&raw.settings, raw.usage.as_ref())?;
    settings.delegation = build_delegation(&raw.delegation)?;
    settings.worker = raw
        .worker
        .as_ref()
        .map(|worker| build_worker(worker, &settings))
        .transpose()?;
    let limits = &settings.resource_limits;
    check_defaults(&raw.defaults, limits)?;
    let mut tasks = BTreeMap::new();
    let mut sources: BTreeMap<String, PathBuf> = BTreeMap::new();
    let main = std::iter::once((path, &raw.tasks, None));
    let filed = files
        .iter()
        .map(|(file, data)| (file.as_path(), &data.tasks, Some(data)));
    for (file, entries, shared) in main.chain(filed) {
        if let Some(data) = shared {
            check_defaults(&data.defaults, limits)
                .wrap_err_with(|| format!("invalid task file {}", file.display()))?;
        }
        for (id, entry) in entries {
            check_task_id(id).wrap_err_with(|| format!("invalid task id in {}", file.display()))?;
            if let Some(previous) = sources.insert(id.clone(), file.to_owned()) {
                return Err(eyre!(
                    "task '{id}' is defined in both {} and {}",
                    previous.display(),
                    file.display()
                ));
            }
            let mut trace = trace.as_deref_mut().filter(|trace| trace.id == id.as_str());
            let resolved = (|| -> Result<Task> {
                let raw_task = entry.0.as_ref().map_err(|err| eyre!("{err}"))?;
                let mut task = build_task(
                    id,
                    raw_task,
                    &raw.defaults,
                    shared.map(|data| &data.defaults),
                    &settings,
                    trace.as_deref_mut(),
                )?;
                task.prompt = render_prompt(
                    task.prompt,
                    shared.map(|data| &data.prompt),
                    snippets,
                    trace,
                )?;
                Ok(task)
            })()
            .wrap_err_with(|| format!("task '{id}' in {}", file.display()));
            match (resolved, errors.as_deref_mut()) {
                (Ok(task), _) => {
                    tasks.insert(id.clone(), task);
                }
                (Err(error), Some(errors)) => {
                    errors.insert(id.clone(), format!("{error:#}"));
                }
                (Err(error), None) => return Err(error),
            }
        }
    }
    if let Some(errors) = errors {
        for id in errors.keys() {
            sources.remove(id);
        }
    }
    Ok(Config {
        settings,
        tasks,
        sources,
    })
}

/// Check the `[defaults]` values that are validated on their own, so a
/// mistake fails even when no task inherits it.
fn check_defaults(defaults: &RawDefaults, limits: &BTreeMap<String, usize>) -> Result<()> {
    for (field, value) in [
        ("timeout", &defaults.timeout),
        ("max_start_delay", &defaults.max_start_delay),
        ("max_unchecked", &defaults.max_unchecked),
        ("reschedule_min", &defaults.reschedule_min),
        ("reschedule_max", &defaults.reschedule_max),
    ] {
        if let Some(value) = value {
            duration_secs(field, value)?;
        }
    }
    if let Some(chains) = &defaults.fallback_chains {
        check_fallback_chains(chains).wrap_err("defaults")?;
    }
    if let Some(resources) = &defaults.resources {
        check_resources(resources, limits).map_err(|e| eyre!("defaults: {e}"))?;
    }
    if let Some(sources) = &defaults.sources {
        check_sources(sources).wrap_err("defaults")?;
    }
    if let Some(inputs) = &defaults.inputs {
        resolve_inputs(inputs).wrap_err("defaults")?;
    }
    if let Some(budget) = defaults.budget {
        validate_budget(budget).wrap_err("defaults")?;
    }
    Ok(())
}

/// The parts of a task prompt in prompt order: its file's header, its own
/// text and its file's footer. A blank shared part is absent; next to a
/// shared part the task's text loses its surrounding newlines.
fn prompt_parts<'a>(
    prompt: &'a str,
    shared: Option<&'a RawPrompt>,
) -> [(PromptPartKind, Option<&'a str>); 3] {
    fn shared_part(part: Option<&str>) -> Option<&str> {
        part.map(|text| text.trim_matches('\n'))
            .filter(|text| !text.trim().is_empty())
    }

    let header = shared_part(shared.and_then(|shared| shared.header.as_deref()));
    let footer = shared_part(shared.and_then(|shared| shared.footer.as_deref()));
    let body = if header.is_some() || footer.is_some() {
        prompt.trim_matches('\n')
    } else {
        prompt
    };
    [
        (PromptPartKind::Header, header),
        (PromptPartKind::Body, Some(body)),
        (PromptPartKind::Footer, footer),
    ]
}

/// Join the prompt parts one blank line apart, expanding includes in order.
/// With no shared parts the task prompt keeps its original surrounding lines.
fn render_prompt(
    prompt: String,
    shared: Option<&RawPrompt>,
    snippets: &mut Snippets,
    mut trace: Option<&mut Trace<'_>>,
) -> Result<String> {
    let parts @ [(_, header), _, (_, footer)] = prompt_parts(&prompt, shared);
    if header.is_none() && footer.is_none() && !prompt.contains(INCLUDE_MARK) {
        if let Some(trace) = trace {
            trace.prompt_part(PromptPartKind::Body);
        }
        return Ok(prompt);
    }
    let mut out = String::with_capacity(
        parts
            .iter()
            .flat_map(|(_, part)| *part)
            .map(|part| part.len() + 2)
            .sum(),
    );
    for (kind, part) in parts {
        let Some(part) = part else { continue };
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        let includes = trace.as_deref_mut().map(|trace| trace.prompt_part(kind));
        expand_includes(part, snippets, &mut out, includes)?;
    }
    Ok(out)
}

/// Where one snippet is used.
pub(crate) struct SnippetUse {
    /// The valid config the uses were read from.
    pub(crate) config: Config,
    /// The snippet file.
    pub(crate) file: PathBuf,
    /// Each task whose prompt includes the snippet, with the prompt parts
    /// that include it, in prompt order.
    pub(crate) tasks: BTreeMap<String, Vec<PromptPartKind>>,
}

/// Find the tasks whose prompt includes snippet `name`, in their own text
/// or through the header or footer of their file. The config must be valid
/// and the snippet usable, so the include lines counted are exactly the ones
/// a load expands. A name that is no usable snippet is an argument error.
pub(crate) fn snippet_use(path: &Path, name: &str) -> Result<SnippetUse> {
    if !valid_snippet_name(name) {
        let message = format!(
            "snippet name '{name}' is invalid; give the NAME of `{{{{include NAME}}}}`, \
             made of ASCII letters, digits, '-' or '_'"
        );
        return Err(CommandError::new(ErrorCode::InvalidArguments, message).into());
    }
    let (raw, files) = read_files(path, None, None, None)?;
    let mut snippets = Snippets::new(Some(snippets_dir(path)));
    let config = build_config(path, &raw, &files, &mut snippets, None, None)?;
    // The load read only the snippets that a task includes, so a failure
    // here is about a snippet that no task uses.
    snippets
        .get(name)
        .map_err(|error| CommandError::from_report(error, ErrorCode::InvalidArguments))?;
    let includes = |part: &str| {
        part.split('\n')
            .any(|line| matches!(include_name(line), Ok(Some(included)) if included == name))
    };
    let main = raw.tasks.iter().map(|task| (task, None));
    let filed = files.iter().flat_map(|(_, file)| {
        file.tasks
            .iter()
            .map(move |task| (task, Some(&file.prompt)))
    });
    let mut tasks = BTreeMap::new();
    for ((id, task), shared) in main.chain(filed) {
        let task = task.0.as_ref().expect("a loaded task was validated");
        let prompt = task.prompt.as_deref().expect("a loaded task has a prompt");
        let parts: Vec<_> = prompt_parts(prompt, shared)
            .into_iter()
            .filter(|(_, part)| part.is_some_and(includes))
            .map(|(kind, _)| kind)
            .collect();
        if !parts.is_empty() {
            tasks.insert(id.clone(), parts);
        }
    }
    Ok(SnippetUse {
        file: snippets.path(name)?,
        config,
        tasks,
    })
}

fn build_settings(raw: &RawSettings, usage: Option<&RawUsage>) -> Result<Settings> {
    let max_concurrent = match raw.max_concurrent {
        None => 2,
        Some(v) if v >= 1 => usize::try_from(v).wrap_err("max_concurrent out of range")?,
        Some(v) => return Err(eyre!("settings.max_concurrent must be >= 1, got {v}")),
    };
    let max_preflight_concurrent = match raw.max_preflight_concurrent {
        None => 2,
        Some(v) if v >= 0 => {
            usize::try_from(v).wrap_err("max_preflight_concurrent out of range")?
        }
        Some(v) => {
            return Err(eyre!(
                "settings.max_preflight_concurrent must be >= 0, got {v}"
            ));
        }
    };
    let mut resource_limits = BTreeMap::new();
    for (name, &limit) in &raw.resource_limits {
        check_resource_name(name)?;
        let limit = match usize::try_from(limit) {
            Ok(limit) if limit >= 1 => limit,
            _ => {
                return Err(eyre!(
                    "settings.resource_limits.{name} must be >= 1, got {limit}"
                ));
            }
        };
        resource_limits.insert(name.clone(), limit);
    }
    let usage = usage.map(build_usage).transpose()?;
    // Tern widget ids are ASCII, at most 32 bytes. Keep the default and fleet slots distinct.
    if let Some(id) = &raw.worker_id
        && !valid_worker_id(id)
    {
        return Err(eyre!(
            "settings.worker_id must match [a-z][a-z0-9-]{{0,31}} and cannot be status or fleet"
        ));
    }
    if let Some(name) = &raw.worker_name
        && (name.trim().is_empty() || name.chars().count() > 64 || name.contains(char::is_control))
    {
        return Err(eyre!(
            "settings.worker_name must be 1–64 printable characters"
        ));
    }
    Ok(Settings {
        worker_id: raw.worker_id.clone(),
        worker_name: raw.worker_name.clone(),
        max_concurrent,
        max_preflight_concurrent,
        tern_session: match &raw.tern_session {
            None => "reveil".to_string(),
            Some(s) => check_nonempty("settings.tern_session", s)?,
        },
        usage,
        resource_limits,
        delegation: Policy::default(),
        worker: None,
    })
}

pub(crate) fn valid_worker_id(id: &str) -> bool {
    id.len() <= 32
        && id.starts_with(|c: char| c.is_ascii_lowercase())
        && id
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        && !matches!(id, "status" | "fleet")
}

fn build_delegation(raw: &RawDelegation) -> Result<Policy> {
    let mut policy = Policy {
        placement: raw.placement,
        ..Policy::default()
    };
    if let Some(grace) = &raw.grace {
        policy.grace_secs = duration_secs("delegation.grace", grace)?;
        // A worker reports every ten seconds; leave room for a few misses.
        if !(60..=7 * 24 * 60 * 60).contains(&policy.grace_secs) {
            return Err(eyre!("delegation.grace must be between 1m and 7d"));
        }
    }
    for name in raw.shared_locks.iter().flatten() {
        check_resource_name(name).wrap_err("delegation.shared_locks")?;
        policy.shared_locks.push(name.clone());
    }
    Ok(policy)
}

fn build_worker(raw: &RawWorker, settings: &Settings) -> Result<Link> {
    if settings.worker_id.is_none() {
        return Err(eyre!("[worker] needs settings.worker_id"));
    }
    let link = Link {
        origin: raw.origin.clone(),
        binary: raw.binary.clone(),
        require_ac: raw.require_ac.unwrap_or(true),
        max_runs: raw.max_runs.unwrap_or(settings.max_concurrent),
    };
    link.check()?;
    Ok(link)
}

/// Resource names share the task key alphabet.
fn check_resource_name(name: &str) -> Result<()> {
    let valid = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if valid {
        Ok(())
    } else {
        Err(eyre!(
            "settings.resource_limits name '{name}' is invalid; use letters, digits and ._- only"
        ))
    }
}

/// Each listed resource has a limit in `[settings.resource_limits]` and is
/// listed once.
fn check_resources(resources: &[String], limits: &BTreeMap<String, usize>) -> Result<()> {
    for (index, name) in resources.iter().enumerate() {
        if !limits.contains_key(name) {
            return Err(eyre!(
                "resource '{name}' is not defined in [settings.resource_limits]"
            ));
        }
        if resources[..index].contains(name) {
            return Err(eyre!("resource '{name}' is listed more than once"));
        }
    }
    Ok(())
}

/// Source patterns are repo-relative globs using `/` as the separator.
fn check_sources(patterns: &[String]) -> Result<()> {
    for pattern in patterns {
        let bytes = pattern.as_bytes();
        let drive = bytes.get(1) == Some(&b':') && bytes[0].is_ascii_alphabetic();
        if pattern.trim() != pattern
            || pattern.chars().any(char::is_control)
            || pattern.starts_with('~')
            || pattern.starts_with("\\\\")
            || drive
            || pattern
                .split('/')
                .any(|part| matches!(part, "" | "." | ".."))
        {
            return Err(eyre!(
                "sources pattern {pattern:?} must be a non-empty repo-relative glob \
                 without empty, '.' or '..' path components"
            ));
        }
        let mut chars = pattern.chars();
        while let Some(c) = chars.next() {
            if c == '\\'
                && chars
                    .next()
                    .is_some_and(|escaped| !"\\*?[]{},".contains(escaped))
            {
                return Err(eyre!(
                    "sources pattern {pattern:?} must use '/' as its path separator"
                ));
            }
        }
    }
    if !patterns.is_empty() {
        crate::worktree::compile_sources(patterns).wrap_err("sources")?;
    }
    Ok(())
}

/// Shortest accepted `usage.refresh`: the report command itself takes seconds.
const USAGE_REFRESH_MIN_SECS: u64 = 60;

fn build_usage(raw: &RawUsage) -> Result<UsagePolicy> {
    let secs = |field: &str, value: &Option<RawDuration>, default: u64| {
        value
            .as_ref()
            .map(|value| duration_secs(&format!("usage.{field}"), value))
            .transpose()
            .map(|secs| secs.unwrap_or(default))
    };
    let command = match &raw.command {
        None => vec!["omp".into(), "usage".into(), "--json".into()],
        Some(command) => {
            if command
                .first()
                .is_none_or(|program| program.trim().is_empty())
            {
                return Err(eyre!("usage.command must start with a program"));
            }
            command.clone()
        }
    };
    let refresh_secs = secs("refresh", &raw.refresh, 5 * 60)?;
    if refresh_secs < USAGE_REFRESH_MIN_SECS {
        return Err(eyre!(
            "usage.refresh must be at least {USAGE_REFRESH_MIN_SECS}s"
        ));
    }
    let advisor_provider = raw
        .advisor_provider
        .as_deref()
        .map(|provider| check_usage_name("usage.advisor_provider", provider))
        .transpose()?;
    let mut windows = BTreeMap::new();
    for (key, window) in &raw.windows {
        let fail = |msg: &str| eyre!("usage.windows.\"{key}\": {msg}");
        let valid_key = key.split_once('/').is_some_and(|(provider, id)| {
            check_usage_name("", provider).is_ok() && check_usage_name("", id).is_ok()
        });
        if !valid_key {
            return Err(fail(
                "name it <provider>/<window>, such as \"anthropic/5h\"",
            ));
        }
        let percent = |field: &str, value: Option<f64>| match value {
            Some(value) if !(0.0..=100.0).contains(&value) => Err(fail(&format!(
                "{field} must be a percent from 0 to 100, got {value}"
            ))),
            _ => Ok(value),
        };
        let defer_below = percent("defer_below", window.defer_below)?;
        let pull = match (
            &window.pull_within,
            percent("pull_min_remaining", window.pull_min_remaining)?,
        ) {
            (None, None) => None,
            (Some(within), Some(min_remaining)) => Some(Pull {
                within_secs: duration_secs("pull_within", within)
                    .map_err(|e| fail(&e.to_string()))?,
                min_remaining,
            }),
            _ => {
                return Err(fail("set pull_within and pull_min_remaining together"));
            }
        };
        let pull_floor = percent("pull_floor", window.pull_floor)?;
        if defer_below.is_none() && pull.is_none() && pull_floor.is_none() {
            return Err(fail(
                "set defer_below, pull_floor, or pull_within with pull_min_remaining",
            ));
        }
        windows.insert(
            key.clone(),
            WindowPolicy {
                defer_below,
                pull,
                pull_floor,
            },
        );
    }
    if windows.is_empty() {
        return Err(eyre!("usage.windows must name at least one window"));
    }
    Ok(UsagePolicy {
        command,
        refresh_secs,
        defer_margin_secs: secs("defer_margin", &raw.defer_margin, 5 * 60)?,
        pull_lookahead_secs: secs("pull_lookahead", &raw.pull_lookahead, 5 * 60 * 60)?,
        advisor_provider,
        windows,
    })
}

/// A provider or window id: non-empty, without `/` or whitespace.
fn check_usage_name(field: &str, value: &str) -> Result<String> {
    if value.is_empty()
        || value
            .chars()
            .any(|c| c == '/' || c.is_whitespace() || c.is_control())
    {
        Err(eyre!(
            "{field} '{value}' must be a name without '/' or spaces"
        ))
    } else {
        Ok(value.to_string())
    }
}

fn build_task(
    id: &str,
    raw: &RawTask,
    main_defaults: &RawDefaults,
    file_defaults: Option<&RawDefaults>,
    settings: &Settings,
    mut trace: Option<&mut Trace<'_>>,
) -> Result<Task> {
    let fail = |msg: &str| eyre!("task '{id}': {msg}");

    macro_rules! pick {
        (local $field:ident) => {
            Trace::selected(
                trace.as_deref_mut(),
                stringify!($field),
                raw.$field.as_ref().map(|value| (value, Scope::Task)),
                Scope::BuiltIn,
            )
        };
        // A field with no built-in value: traced only where the task sets it.
        (set $field:ident) => {
            if raw.$field.is_some() {
                pick!(local $field)
            } else {
                None
            }
        };
        ($field:ident) => {
            pick!($field, BuiltIn)
        };
        ($field:ident, $fallback:ident) => {
            Trace::selected(
                trace.as_deref_mut(),
                stringify!($field),
                raw.$field
                    .as_ref()
                    .map(|value| (value, Scope::Task))
                    .or_else(|| {
                        file_defaults
                            .and_then(|defaults| defaults.$field.as_ref())
                            .map(|value| (value, Scope::TaskFileDefaults))
                    })
                    .or_else(|| {
                        main_defaults
                            .$field
                            .as_ref()
                            .map(|value| (value, Scope::MainDefaults))
                    }),
                Scope::$fallback,
            )
        };
    }

    let repo_raw = pick!(repo)
        .ok_or_else(|| fail("repo is required (set it in the task or in [defaults])"))?;
    let base_remote = pick!(base_remote)
        .map(|s| check_nonempty("base_remote", s))
        .transpose()
        .map_err(|e| fail(&e.to_string()))?
        .unwrap_or_else(|| "origin".to_string());
    let base_branch = pick!(base_branch)
        .ok_or_else(|| fail("base_branch is required (set it in the task or in [defaults])"))
        .and_then(|s| check_nonempty("base_branch", s).map_err(|e| fail(&e.to_string())))?;
    let timezone = pick!(timezone)
        .map(|s| check_timezone(s))
        .transpose()
        .map_err(|e| fail(&e.to_string()))?
        .unwrap_or_else(|| "Asia/Tokyo".to_string());
    let duration = |field: &str, value: Option<&RawDuration>| {
        value
            .map(|value| duration_secs(field, value).map_err(|e| fail(&e.to_string())))
            .transpose()
    };
    let timeout_secs = duration("timeout", pick!(timeout))?.unwrap_or(2 * 60 * 60);
    let max_start_delay_secs = duration("max_start_delay", pick!(max_start_delay))?;
    let max_unchecked_secs = duration("max_unchecked", pick!(max_unchecked))?;
    let model = pick!(model, Omp)
        .map(|s| check_nonempty("model", s))
        .transpose()
        .map_err(|e| fail(&e.to_string()))?;
    let thinking = pick!(thinking, Omp)
        .map(|s| check_thinking(s))
        .transpose()
        .map_err(|e| fail(&e.to_string()))?;
    let advisor_model = pick!(advisor_model, Omp)
        .map(|s| check_model_ref("advisor_model", s).map(|()| s.clone()))
        .transpose()
        .map_err(|e| fail(&e.to_string()))?;
    if let Some(chains) = &raw.fallback_chains {
        check_fallback_chains(chains).map_err(|e| fail(&e.to_string()))?;
    }
    let fallback_chains = pick!(fallback_chains, Omp).cloned();
    let checks = |field: &str, commands: Option<&Vec<String>>| {
        if commands.is_some_and(|commands| commands.iter().any(|c| c.trim().is_empty())) {
            return Err(fail(&format!("{field} commands must not be empty")));
        }
        Ok(commands.cloned().unwrap_or_default())
    };
    let workers = pick!(workers).cloned().unwrap_or_default();
    for (index, worker) in workers.iter().enumerate() {
        if !valid_worker_id(worker) || workers[..index].contains(worker) {
            return Err(fail(&format!(
                "workers: '{worker}' is not a worker_id or is listed twice"
            )));
        }
    }
    let reclaim_checks = checks("reclaim_checks", pick!(reclaim_checks))?;
    let probe = checks("probe", pick!(probe))?;
    let preflight = checks("preflight", pick!(preflight))?;
    let worktree_preflight = checks("worktree_preflight", pick!(worktree_preflight))?;
    // Inherited lists were already checked with their `[defaults]`.
    if let Some(own) = &raw.resources {
        check_resources(own, &settings.resource_limits).map_err(|e| fail(&e.to_string()))?;
    }
    let resources = pick!(resources).cloned().unwrap_or_default();
    if let Some(own) = &raw.sources {
        check_sources(own).wrap_err_with(|| format!("task '{id}'"))?;
    }
    let sources = pick!(sources).cloned().unwrap_or_default();
    let inputs = pick!(inputs)
        .map(|paths| resolve_inputs(paths))
        .transpose()
        .wrap_err_with(|| format!("task '{id}'"))?
        .unwrap_or_default();
    let budget = pick!(budget).copied();
    if let Some(own) = raw.budget {
        validate_budget(own).wrap_err_with(|| format!("task '{id}'"))?;
    }
    let reschedule = if pick!(reschedule).copied().unwrap_or(false) && raw.rrule.is_some() {
        let min_secs =
            duration("reschedule_min", pick!(reschedule_min))?.unwrap_or(RESCHEDULE_MIN_SECS);
        let max_secs =
            duration("reschedule_max", pick!(reschedule_max))?.unwrap_or(RESCHEDULE_MAX_SECS);
        if min_secs > max_secs {
            return Err(fail(&format!(
                "reschedule_min ({}) must not exceed reschedule_max ({})",
                humantime::format_duration(std::time::Duration::from_secs(min_secs)),
                humantime::format_duration(std::time::Duration::from_secs(max_secs)),
            )));
        }
        Some(Reschedule { min_secs, max_secs })
    } else {
        None
    };

    // Task-local fields: present only on the task itself, never inherited.
    let description = pick!(local description).cloned().unwrap_or_default();
    let prompt = pick!(local prompt)
        .cloned()
        .ok_or_else(|| fail("prompt is required"))?;
    if prompt.trim().is_empty() {
        return Err(fail("prompt must not be empty"));
    }
    let enabled = pick!(local enabled).copied().unwrap_or(false);
    let poll_interval_secs = duration("poll_interval", pick!(set poll_interval))?;
    let max_poll_unchecked_secs = duration("max_poll_unchecked", pick!(set max_poll_unchecked))?;
    let max_poll_failures = pick!(set max_poll_failures).map(|limit| limit.get());
    let poll_windows = pick!(set poll_windows).cloned();
    let loop_interval_secs = pick!(local loop_interval)
        .map(|value| wait_secs("loop_interval", value).map_err(|e| fail(&e.to_string())))
        .transpose()?
        .unwrap_or(0);
    let loop_windows = pick!(set loop_windows).cloned();
    let (rrule, dtstart) = if raw.rrule.is_some() || raw.dtstart.is_some() {
        let rrule = pick!(local rrule).ok_or_else(|| fail("rrule is required with dtstart"))?;
        let dtstart = pick!(local dtstart).ok_or_else(|| fail("dtstart is required with rrule"))?;
        crate::schedule::validate_task_schedule(&timezone, dtstart, rrule)
            .map_err(|e| fail(&e.to_string()))?;
        (rrule.clone(), dtstart.clone())
    } else if poll_interval_secs.is_some() {
        (String::new(), String::new())
    } else {
        return Err(fail(
            "a task requires rrule and dtstart, poll_interval, or both",
        ));
    };

    let task = Task {
        id: id.to_string(),
        description,
        enabled,
        prompt,
        repo: expand_repo(repo_raw).map_err(|e| fail(&e.to_string()))?,
        base_remote,
        base_branch,
        timezone,
        timeout_secs,
        max_start_delay_secs,
        max_unchecked_secs,
        model,
        thinking,
        advisor_model,
        advisor_enabled: pick!(advisor_enabled, Omp).copied(),
        advisor_review_mode: pick!(advisor_review_mode, Omp).copied(),
        advisor_review_interval: pick!(advisor_review_interval, Omp).map(|n| n.0),
        advisor_sync_backlog: pick!(advisor_sync_backlog, Omp).copied(),
        fallback_chains,
        rrule,
        dtstart,
        poll_interval_secs,
        poll_windows,
        max_poll_unchecked_secs,
        max_poll_failures,
        probe,
        preflight,
        worktree_preflight,
        reschedule,
        follow_up: pick!(follow_up).copied().unwrap_or(false),
        loop_limit: pick!(loop_limit).copied().unwrap_or_default(),
        loop_interval_secs,
        loop_windows,
        usage_defer: pick!(usage_defer).copied().unwrap_or(true),
        pull: pick!(pull).copied().unwrap_or(true),
        resources,
        sources,
        inputs,
        budget,
        auto_clear_merged_pr: pick!(auto_clear_merged_pr).copied().unwrap_or(false),
        workers,
        reclaim_checks,
    };
    if let Some(interval) = task.poll_interval_secs {
        if interval < 60 {
            return Err(fail("poll_interval must be at least 1m (60 seconds)"));
        }
        if settings.max_preflight_concurrent == 0 {
            return Err(fail(
                "poll_interval requires settings.max_preflight_concurrent > 0",
            ));
        }
        if !task.has_detector() {
            return Err(fail(
                "poll_interval requires a non-empty probe or a non-empty preflight without resources",
            ));
        }
        if task
            .max_poll_unchecked_secs
            .is_some_and(|limit| limit <= interval)
        {
            return Err(fail(
                "max_poll_unchecked must be greater than poll_interval",
            ));
        }
    } else {
        for (field, set) in POLL_OPTIONS.into_iter().zip([
            task.poll_windows.is_some(),
            task.max_poll_unchecked_secs.is_some(),
            task.max_poll_failures.is_some(),
        ]) {
            if set {
                return Err(fail(&format!("{field} requires poll_interval")));
            }
        }
    }
    if !task.loop_limit.allows_more(1) {
        for (field, set) in LOOP_CONTROLS
            .into_iter()
            .zip([task.loop_interval_secs > 0, task.loop_windows.is_some()])
        {
            if set {
                return Err(fail(&format!(
                    "{field} requires loop_limit greater than 1 or \"unlimited\""
                )));
            }
        }
    }
    if !task.workers.is_empty() {
        task.check_delegable()
            .map_err(|why| fail(&format!("workers: {why}")))?;
    }
    Ok(task)
}

// ---------------------------------------------------------------------------
// Validation helpers
// ---------------------------------------------------------------------------

fn check_nonempty(field: &str, value: &str) -> Result<String> {
    if value.trim().is_empty() {
        Err(eyre!("{field} must not be empty"))
    } else {
        Ok(value.to_string())
    }
}

fn resolve_inputs(paths: &[String]) -> Result<Vec<PathBuf>> {
    let mut resolved = Vec::with_capacity(paths.len());
    for value in paths {
        if value.trim() != value
            || value.contains('\0')
            || !(value.starts_with('/') || value.starts_with("~/"))
        {
            return Err(eyre!(
                "inputs: expected an absolute or ~/ file path, got {value:?}"
            ));
        }
        let path = crate::paths::absolute(Path::new(value))?;
        if resolved.contains(&path) {
            return Err(eyre!("inputs: duplicate path {value:?}"));
        }
        resolved.push(path);
    }
    Ok(resolved)
}

fn validate_budget(budget: Budget) -> Result<()> {
    if budget.daily_usd.is_none() && budget.weekly_usd.is_none() {
        return Err(eyre!("budget requires daily_usd or weekly_usd"));
    }
    for (field, amount) in [
        ("daily_usd", budget.daily_usd),
        ("weekly_usd", budget.weekly_usd),
    ] {
        if amount.is_some_and(|usd| !usd.is_finite() || usd <= 0.0) {
            return Err(eyre!("budget.{field} must be a positive finite USD amount"));
        }
    }
    Ok(())
}

fn check_timezone(value: &str) -> Result<String> {
    let tz = Tz::from_str(value.trim())
        .map_err(|_| eyre!("unknown timezone '{value}' (expected an IANA name like Asia/Tokyo)"))?;
    Ok(tz.name().to_string())
}

fn check_thinking(value: &str) -> Result<String> {
    if THINKING_VALUES.contains(&value) {
        Ok(value.to_string())
    } else {
        Err(eyre!(
            "thinking '{value}' is not a native omp value; expected one of {}",
            THINKING_VALUES.join("|")
        ))
    }
}

fn check_fallback_chains(chains: &BTreeMap<String, Vec<String>>) -> Result<()> {
    for (key, models) in chains {
        check_model_ref("fallback_chains key", key)?;
        for model in models {
            check_model_ref("fallback_chains entry", model)?;
        }
    }
    Ok(())
}

// omp resolves roles, provider wildcards and model selectors against its own registry.
fn check_model_ref(field: &str, value: &str) -> Result<()> {
    if value.is_empty() || value.chars().any(|c| c.is_whitespace() || c.is_control()) {
        Err(eyre!(
            "{field} '{value}' must be a model reference such as \
             'anthropic/claude-opus-5-5:high' (no spaces)"
        ))
    } else {
        Ok(())
    }
}

/// Parse a humantime duration or bare integer seconds. Return the seconds
/// and the trimmed spelling when it already contains units.
fn parse_duration<'a>(field: &str, value: &'a str) -> Result<(u64, Option<&'a str>)> {
    let trimmed = value.trim();
    let (secs, spelling) = if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()) {
        let secs = trimmed
            .parse()
            .wrap_err_with(|| format!("{field} is out of range"))?;
        (secs, None)
    } else {
        let d = humantime::parse_duration(trimmed)
            .map_err(|_| eyre!("{field} '{value}' is not a duration like 2h or 30m"))?;
        (d.as_secs(), Some(trimmed))
    };
    check_duration_secs(field, secs, Utc::now())?;
    Ok((secs, spelling))
}

fn duration_secs(field: &str, value: &RawDuration) -> Result<u64> {
    match value {
        RawDuration::String(text) => parse_duration(field, text).map(|(secs, _)| secs),
        RawDuration::Seconds(n) if *n > 0 => {
            let secs = u64::try_from(*n).map_err(|_| eyre!("{field} is out of range"))?;
            check_duration_secs(field, secs, Utc::now())?;
            Ok(secs)
        }
        RawDuration::Seconds(n) => Err(eyre!("{field} must be positive, got {n}")),
    }
}

/// Like [`parse_duration`] for a wait, where zero is a value: no wait.
fn parse_wait<'a>(field: &str, value: &'a str) -> Result<(u64, Option<&'a str>)> {
    let trimmed = value.trim();
    let zero = match trimmed.parse::<u64>() {
        Ok(secs) => secs == 0,
        Err(_) => humantime::parse_duration(trimmed).is_ok_and(|d| d.is_zero()),
    };
    if zero {
        Ok((0, None))
    } else {
        parse_duration(field, value)
    }
}

fn wait_secs(field: &str, value: &RawDuration) -> Result<u64> {
    match value {
        RawDuration::String(text) => parse_wait(field, text).map(|(secs, _)| secs),
        RawDuration::Seconds(0) => Ok(0),
        RawDuration::Seconds(n) if *n < 0 => Err(eyre!("{field} must not be negative, got {n}")),
        seconds => duration_secs(field, seconds),
    }
}

fn check_duration_secs(field: &str, secs: u64, now: DateTime<Utc>) -> Result<()> {
    if secs == 0 {
        return Err(eyre!("{field} must be greater than zero"));
    }
    let seconds =
        i64::try_from(secs).wrap_err_with(|| format!("{field} exceeds supported duration"))?;
    let duration = TimeDelta::try_seconds(seconds)
        .ok_or_else(|| eyre!("{field} exceeds supported duration"))?;
    now.checked_add_signed(duration)
        .ok_or_else(|| eyre!("{field} deadline is outside supported dates"))?;
    Ok(())
}

/// `repo` must be absolute or `~/`-prefixed; `~` is expanded now so the
/// merged `Task` always carries an absolute path.
fn expand_repo(value: &str) -> Result<PathBuf> {
    if value.trim() != value {
        return Err(eyre!("repo '{value}' must not have surrounding whitespace"));
    }
    if !(value.starts_with('/') || value == "~" || value.starts_with("~/")) {
        return Err(eyre!(
            "repo '{value}' must be an absolute path or start with ~/"
        ));
    }
    crate::paths::absolute(Path::new(value))
}

fn check_task_id(id: &str) -> Result<()> {
    let valid = !id.is_empty()
        && id == id.trim()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if valid {
        Ok(())
    } else {
        Err(eyre!(
            "task id '{id}' is invalid; use letters, digits and ._- only"
        ))
    }
}

// ---------------------------------------------------------------------------
// Initialization
// ---------------------------------------------------------------------------

/// Create a new config file with `[settings]`/`[defaults]`/empty `[tasks]`.
///
/// Missing parent directories are created. Never overwrites: the call fails
/// if `path` already exists or is a symlink.
pub fn initialize(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .wrap_err_with(|| format!("create config directory {}", parent.display()))?;
    }
    let mut file = std::fs::File::create_new(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            eyre!(
                "config already exists at {} (never overwritten)",
                path.display()
            )
        } else {
            eyre!("create config {}: {e}", path.display())
        }
    })?;
    file.write_all(INITIAL_CONFIG.as_bytes())
        .wrap_err_with(|| format!("write config {}", path.display()))?;
    Ok(())
}

const INITIAL_CONFIG: &str = r#"# reveil configuration — user-wide; tasks are defined below or in
# tasks/*.toml next to this file.
# See `reveil task add --help` for task fields; all keys are validated on load.

[settings]
max_concurrent = 2
max_preflight_concurrent = 2
tern_session = "reveil"

# Shared task defaults. Each task can override these fields independently.
[defaults]
# repo = "~/src/example"
# base_branch = "main"          # required per task, here or in the task
base_remote = "origin"
timezone = "Asia/Tokyo"
timeout = "2h"
# max_start_delay = "30m"      # omit to allow scheduled runs to wait
# max_unchecked = "48h"        # omit to disable overdue-check alerts
# loop_limit = 1               # total runs per occurrence, or "unlimited"; only success repeats
#   a task with a higher limit may add loop_interval = "10m" and loop_windows
# model = "claude-opus-4.1"     # omit to inherit normal omp settings
# thinking = "medium"           # off|minimal|low|medium|high|xhigh|max|persistent|auto
# advisor_enabled = true        # omit to inherit omp's advisor settings
# advisor_review_mode = "turn"  # turn|agent-end
# advisor_review_interval = 5   # review every fifth eligible update
# advisor_sync_backlog = "off"  # "off"|"1"|"3"|"5"|"strict"

# Per-task overrides under [tasks.<id>]. Task-local-only fields:
# description / prompt / enabled / rrule / dtstart / poll_interval
#   poll_windows / max_poll_unchecked / max_poll_failures / loop_interval / loop_windows
#   dtstart is a fixed local anchor "YYYY-MM-DDTHH:MM:SS" (seconds preserved);
#   rrule is a single iCalendar RRULE body such as "FREQ=DAILY;INTERVAL=2".
[tasks]
"#;

// ---------------------------------------------------------------------------
// Locked, comment-preserving edits
// ---------------------------------------------------------------------------

/// Resolve symlinks to the real config target (edits must not replace links).
fn resolve(path: &Path) -> Result<PathBuf> {
    std::fs::canonicalize(path).wrap_err_with(|| {
        format!(
            "config {} does not exist (run `reveil config init`)",
            path.display()
        )
    })
}

/// Perform `mutate` on the parsed document of `file` (the main config at
/// `config` or one of its task files) under an exclusive lock, then validate
/// the merged result of all files and atomically replace `file`.
fn edit(
    config: &Path,
    file: &Path,
    mutate: impl FnOnce(&mut toml_edit::DocumentMut) -> Result<()>,
) -> Result<()> {
    let target = resolve(file)?;
    with_edit_lock(&target, || edit_locked(config, &target, mutate))
}

fn with_edit_lock(target: &Path, edit: impl FnOnce() -> Result<()>) -> Result<()> {
    let lock = open_edit_lock(target)?;
    lock.lock_exclusive()
        .wrap_err_with(|| format!("lock config {}", target.display()))?;

    let result = edit();

    let _ = lock.unlock();
    result
}

fn open_edit_lock(target: &Path) -> Result<std::fs::File> {
    let name = target
        .file_name()
        .ok_or_else(|| eyre!("config {} has no file name", target.display()))?;
    let mut lock_name = std::ffi::OsString::from(".");
    lock_name.push(name);
    lock_name.push(".lock");
    let lock_path = target.with_file_name(lock_name);
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .wrap_err_with(|| format!("open config lock {}", lock_path.display()))
}

fn edit_locked(
    config: &Path,
    target: &Path,
    mutate: impl FnOnce(&mut toml_edit::DocumentMut) -> Result<()>,
) -> Result<()> {
    let (_, out, _) = edited(config, target, mutate)?;
    atomic_write(target, out.as_bytes())
}

fn edit_document(target: &Path) -> Result<(String, toml_edit::DocumentMut)> {
    // A writer opens the file only after acquiring the sidecar lock: a
    // waiting editor must not retain the inode that the preceding editor
    // replaces.
    let mut text = String::new();
    std::fs::File::open(target)
        .and_then(|mut file| file.read_to_string(&mut text))
        .wrap_err_with(|| format!("read config {}", target.display()))?;
    let doc = text
        .parse::<toml_edit::DocumentMut>()
        .wrap_err_with(|| format!("config {} is not valid TOML", target.display()))?;
    Ok((text, doc))
}

/// Apply `mutate` to the text of `target` in memory. Returns the text before
/// and after, and the valid config that the new text gives with every other
/// file.
fn edited(
    config: &Path,
    target: &Path,
    mutate: impl FnOnce(&mut toml_edit::DocumentMut) -> Result<()>,
) -> Result<(String, String, Config)> {
    let (text, mut doc) = edit_document(target)?;
    mutate(&mut doc)?;

    // The mutated file must still load, with every other file, as a fully
    // valid config before write.
    let out = doc.to_string();
    let merged = load_with(config, Some((target, &out)), None, None)
        .wrap_err("refusing to write: resulting config is invalid")?;
    Ok((text, out, merged))
}

/// Same-filesystem atomic replace: sibling temp file, flush+sync, rename.
fn atomic_write(target: &Path, contents: &[u8]) -> Result<()> {
    let dir = target
        .parent()
        .ok_or_else(|| eyre!("config {} has no parent directory", target.display()))?;
    let file_name = target
        .file_name()
        .ok_or_else(|| eyre!("config {} has no file name", target.display()))?
        .to_string_lossy();
    let permissions = std::fs::metadata(target)
        .wrap_err_with(|| format!("stat config {}", target.display()))?
        .permissions();

    let mut tmp_path = None;
    for _ in 0..16 {
        let candidate = dir.join(format!(".{file_name}.tmp-{}", ulid::Ulid::generate()));
        match std::fs::File::create_new(&candidate) {
            Ok(mut tmp) => {
                if let Err(e) = tmp
                    .write_all(contents)
                    .and_then(|()| tmp.set_permissions(permissions.clone()))
                    .and_then(|()| tmp.sync_all())
                {
                    drop(tmp);
                    let _ = std::fs::remove_file(&candidate);
                    return Err(e).wrap_err_with(|| format!("write {}", candidate.display()));
                }
                tmp_path = Some(candidate);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(e).wrap_err_with(|| format!("create temp file in {}", dir.display()));
            }
        }
    }
    let tmp_path =
        tmp_path.ok_or_else(|| eyre!("could not allocate a temp file in {}", dir.display()))?;

    if let Err(e) = std::fs::rename(&tmp_path, target) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e).wrap_err_with(|| format!("replace config {}", target.display()));
    }
    // Best-effort directory durability; not all filesystems support fsync on dirs.
    if let Ok(d) = std::fs::File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

/// Build the `Item` for a field/value pair, or `None` when an empty value
/// removes an optional field.
fn scalar_item(scope_label: &str, field: &str, value: &str) -> Result<Option<toml_edit::Item>> {
    use toml_edit::{Item, Value};

    let optional = matches!(
        field,
        "model"
            | "thinking"
            | "rrule"
            | "dtstart"
            | "poll_interval"
            | "max_start_delay"
            | "max_unchecked"
            | "max_poll_unchecked"
            | "max_poll_failures"
            | "loop_limit"
            | "loop_interval"
            | "advisor_enabled"
            | "advisor_review_mode"
            | "advisor_review_interval"
            | "advisor_sync_backlog"
    );
    if value.is_empty() {
        return if optional {
            Ok(None)
        } else {
            Err(eyre!("{scope_label}.{field} requires a non-empty value"))
        };
    }

    let item = match field {
        "enabled" | "reschedule" | "follow_up" | "advisor_enabled" => {
            let b = match value {
                "true" => true,
                "false" => false,
                _ => {
                    return Err(eyre!(
                        "{scope_label}.{field} must be true or false, got '{value}'"
                    ));
                }
            };
            Item::Value(Value::from(b))
        }
        "loop_limit" => {
            if value == "unlimited" {
                Item::Value(Value::from(value))
            } else {
                let limit: std::num::NonZeroU32 = value.trim().parse().map_err(|_| {
                    eyre!("{scope_label}.loop_limit must be a positive integer or \"unlimited\"")
                })?;
                Item::Value(Value::from(i64::from(limit.get())))
            }
        }
        "max_poll_failures" => {
            let limit: std::num::NonZeroU32 = value.trim().parse().map_err(|_| {
                eyre!("{scope_label}.max_poll_failures must be a positive integer, got '{value}'")
            })?;
            Item::Value(Value::from(i64::from(limit.get())))
        }
        "max_concurrent" | "advisor_review_interval" => {
            let n: i64 = value
                .trim()
                .parse()
                .map_err(|_| eyre!("{scope_label}.{field} must be an integer, got '{value}'"))?;
            if n < 1 {
                return Err(eyre!("{scope_label}.{field} must be >= 1, got {n}"));
            }
            Item::Value(Value::from(n))
        }
        "max_preflight_concurrent" => {
            let n: i64 = value.trim().parse().map_err(|_| {
                eyre!("{scope_label}.max_preflight_concurrent must be an integer, got '{value}'")
            })?;
            if n < 0 {
                return Err(eyre!(
                    "{scope_label}.max_preflight_concurrent must be >= 0, got {n}"
                ));
            }
            Item::Value(Value::from(n))
        }
        "timeout" | "max_start_delay" | "max_unchecked" | "reschedule_min" | "reschedule_max"
        | "poll_interval" | "max_poll_unchecked" | "loop_interval" => {
            let parsed = if field == "loop_interval" {
                parse_wait(field, value)
            } else {
                parse_duration(field, value)
            };
            let (secs, spelling) = parsed.map_err(|e| eyre!("{scope_label}.{e}"))?;
            Item::Value(match spelling {
                Some(spelling) => Value::from(spelling),
                None => Value::from(format!("{secs}s")),
            })
        }
        "timezone" => {
            let canonical =
                check_timezone(value).map_err(|e| eyre!("{scope_label}.timezone: {}", e))?;
            Item::Value(Value::from(canonical))
        }
        "thinking" => {
            let v = check_thinking(value).map_err(|e| eyre!("{scope_label}.thinking: {}", e))?;
            Item::Value(Value::from(v))
        }
        "repo" => {
            expand_repo(value).map_err(|e| eyre!("{scope_label}.repo: {}", e))?;
            Item::Value(Value::from(value))
        }
        "dtstart" => {
            crate::schedule::check_dtstart(value)
                .map_err(|e| eyre!("{scope_label}.dtstart: {}", e))?;
            Item::Value(Value::from(value))
        }
        "rrule" => {
            // Full RRULE validation needs the effective dtstart/timezone; the
            // post-mutation `parse` in `edit_locked` performs it. Basic sanity
            // here so obviously malformed values fail fast.
            if value.trim().is_empty() || value.trim().lines().count() != 1 {
                return Err(eyre!(
                    "{scope_label}.rrule must be a single RRULE body like FREQ=DAILY"
                ));
            }
            Item::Value(Value::from(value))
        }
        // String fields, including advisor enums checked on merged config load.
        _ => {
            check_nonempty(&format!("{scope_label}.{field}"), value)?;
            Item::Value(Value::from(value))
        }
    };
    Ok(Some(item))
}

/// Remove `key` from `table`, moving any leading comment/blank-line decor to
/// the following key so comments above the removed entry are not dropped.
fn remove_value(table: &mut dyn toml_edit::TableLike, key: &str) {
    let prefix = table
        .key_mut(key)
        .and_then(|mut k| k.leaf_decor_mut().prefix().cloned());
    let next_key = table
        .iter()
        .skip_while(|(k, _)| *k != key)
        .nth(1)
        .map(|(k, _)| k.to_string());
    if table.remove(key).is_none() {
        return;
    }
    if let (Some(prefix), Some(next)) = (prefix, next_key)
        && let Some(mut next_mut) = table.key_mut(&next)
    {
        let existing = next_mut.leaf_decor().prefix().and_then(|p| p.as_str());
        let combined = format!(
            "{}{}",
            prefix.as_str().unwrap_or_default(),
            existing.unwrap_or_default()
        );
        next_mut.leaf_decor_mut().set_prefix(combined);
    }
}

/// Put `item` under `key` inside `table`, preserving the previous value's
/// inline comment/whitespace decor; `None` removes the key entirely.
fn put_value(table: &mut dyn toml_edit::TableLike, key: &str, item: Option<toml_edit::Item>) {
    match item {
        Some(mut new_item) => {
            if let Some(old) = table.get_mut(key) {
                if let (Some(old_value), Some(new_value)) =
                    (old.as_value(), new_item.as_value_mut())
                {
                    let old_decor = old_value.decor();
                    if let Some(prefix) = old_decor.prefix() {
                        new_value.decor_mut().set_prefix(prefix.clone());
                    }
                    if let Some(suffix) = old_decor.suffix() {
                        new_value.decor_mut().set_suffix(suffix.clone());
                    }
                }
                *old = new_item;
            } else {
                table.insert(key, new_item);
            }
        }
        None => {
            remove_value(table, key);
        }
    }
}

fn scope_label(scope: &str, task_id: Option<&str>) -> String {
    match task_id {
        Some(id) => format!("tasks.{id}"),
        None => scope.to_string(),
    }
}

/// Root section `name` as a writable table, creating an implicit table when
/// the section is missing (e.g. `[settings]` commented out or absent).
fn table_for_write<'a>(
    doc: &'a mut toml_edit::DocumentMut,
    name: &str,
) -> Result<&'a mut toml_edit::Table> {
    match doc.get(name) {
        Some(item) if item.is_table() => {}
        Some(item) if item.is_none() => {
            doc[name] = toml_edit::Item::Table(toml_edit::Table::new());
        }
        Some(_) => return Err(eyre!("config '{name}' must be a table")),
        None => {
            let mut table = toml_edit::Table::new();
            table.set_implicit(true);
            doc[name] = toml_edit::Item::Table(table);
        }
    }
    doc.get_mut(name)
        .and_then(|i| i.as_table_mut())
        .ok_or_else(|| eyre!("config '{name}' must be a table"))
}

/// Change one field in `[settings]`, `[defaults]`, or `[tasks.<id>]`.
///
/// `scope` is `settings`, `defaults`, or `task` (`tasks` accepted). `task_id`
/// must be `Some` exactly for the `task` scope. `value` is a typed scalar
/// spelling (bool/integer/duration/IANA tz/etc.). An empty `value` removes
/// an optional field. Schedule fields are validated together after the edit.
/// Unknown fields and scopes are rejected before any write.
///
/// On a task, removing `poll_interval` also removes the options that depend
/// on polling, and `loop_limit = 1` removes the loop controls, unless the
/// same call sets them (which the validation then refuses).
pub fn set_value(
    path: &Path,
    scope: &str,
    task_id: Option<&str>,
    field: &str,
    value: &str,
) -> Result<()> {
    set_values(path, scope, task_id, &[(field, value)])
}

/// Like [`set_value`] for several fields of one table. They are validated
/// together and written in one edit, or not at all.
pub(crate) fn set_values(
    path: &Path,
    scope: &str,
    task_id: Option<&str>,
    changes: &[(&str, &str)],
) -> Result<()> {
    let (file, mutate) = planned_set(path, scope, task_id, changes)?;
    edit(path, &file, mutate)
}

/// What a `set_values` call would do.
pub(crate) struct SetPreview {
    /// The file it would rewrite.
    pub(crate) file: PathBuf,
    /// Whether the text of that file would change.
    pub(crate) file_changed: bool,
    /// The effective config afterwards.
    pub(crate) config: Config,
}

/// Run the checks and the edit of `set_values` in memory only: no lock is
/// taken and nothing is written. Fails whenever `set_values` would refuse
/// the change.
pub(crate) fn preview_set_values(
    path: &Path,
    scope: &str,
    task_id: Option<&str>,
    changes: &[(&str, &str)],
) -> Result<SetPreview> {
    let (file, mutate) = planned_set(path, scope, task_id, changes)?;
    let (before, after, config) = edited(path, &resolve(&file)?, mutate)?;
    Ok(SetPreview {
        file,
        file_changed: before != after,
        config,
    })
}

/// Check a `set_values` request; returns the file it edits and the edit to
/// make there.
fn planned_set<'a>(
    path: &Path,
    scope: &'a str,
    task_id: Option<&'a str>,
    changes: &[(&'a str, &str)],
) -> Result<(
    PathBuf,
    impl FnOnce(&mut toml_edit::DocumentMut) -> Result<()> + use<'a>,
)> {
    let allowed = match scope {
        "task" | "tasks" => {
            if task_id.is_none() {
                return Err(eyre!("task scope requires a task id"));
            }
            TASK_FIELDS
        }
        "settings" | "defaults" => {
            if task_id.is_some() {
                return Err(eyre!("scope '{scope}' does not take a task id"));
            }
            if scope == "settings" {
                SETTINGS_FIELDS
            } else {
                COMMON_FIELDS
            }
        }
        other => {
            return Err(eyre!(
                "unknown scope '{other}'; expected settings, defaults or task"
            ));
        }
    };

    let label = scope_label(scope, task_id);
    let mut items = Vec::with_capacity(changes.len());
    for &(field, value) in changes {
        if task_id.is_some() && WINDOW_FIELDS.contains(&field) {
            return Err(CommandError::new(
                ErrorCode::InvalidArguments,
                format!("{field} is a list of windows; edit it in the task's TOML file"),
            )
            .into());
        }
        if !allowed.contains(&field) {
            return Err(eyre!(
                "unknown {scope} field '{field}'; allowed: {}",
                allowed.join(", ")
            ));
        }
        if items.iter().any(|(seen, _)| *seen == field) {
            return Err(CommandError::new(
                ErrorCode::InvalidArguments,
                format!("field '{field}' is given more than once"),
            )
            .into());
        }
        items.push((field, scalar_item(&label, field, value)?));
    }
    let mut dependents = Vec::new();
    if task_id.is_some() {
        for (switch, fields) in [
            ("poll_interval", &POLL_OPTIONS[..]),
            ("loop_limit", &LOOP_CONTROLS[..]),
        ] {
            let off = items.iter().any(|(field, item)| {
                *field == switch
                    && match item {
                        None => switch == "poll_interval",
                        Some(item) => item.as_integer() == Some(1),
                    }
            });
            if off {
                dependents.extend(
                    fields
                        .iter()
                        .copied()
                        .filter(|name| !items.iter().any(|(field, _)| field == name)),
                );
            }
        }
    }

    let file = match (scope, task_id) {
        ("task" | "tasks", Some(id)) => task_file(path, id)?,
        _ => path.to_path_buf(),
    };
    let mutate = move |doc: &mut toml_edit::DocumentMut| -> Result<()> {
        match scope {
            "settings" | "defaults" => {
                let table = table_for_write(doc, scope)?;
                for (field, item) in items {
                    put_value(table, field, item);
                }
            }
            _ => {
                let id = task_id.expect("task scope checked above");
                let task_table = doc
                    .get_mut("tasks")
                    .and_then(|tasks| tasks.get_mut(id))
                    .and_then(toml_edit::Item::as_table_like_mut)
                    .ok_or_else(|| CommandError::task_not_found(id))?;
                for (field, item) in items {
                    put_value(task_table, field, item);
                }
                for field in dependents {
                    remove_value(task_table, field);
                }
            }
        }
        Ok(())
    };
    Ok((file, mutate))
}

/// The source users reviewed and the actual file whose sidecar we must lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TaskEditTarget {
    pub file: PathBuf,
    pub resolved: PathBuf,
}

fn task_changed(id: &str) -> CommandError {
    CommandError::new(
        ErrorCode::StateChanged,
        format!("Task '{id}' changed. Reload the task and reopen the editor."),
    )
}

fn is_not_found(error: &eyre::Report) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|cause| cause.kind() == std::io::ErrorKind::NotFound)
}

fn missing_task_file(id: &str, error: eyre::Report) -> eyre::Report {
    if is_not_found(&error)
        || matches!(
            error.downcast_ref::<CommandError>().map(|e| e.code),
            Some(ErrorCode::TaskNotFound)
        )
    {
        task_changed(id).into()
    } else {
        error
    }
}

impl TaskEditTarget {
    fn new(file: PathBuf) -> Result<Self> {
        Ok(Self {
            resolved: resolve(&file)?,
            file,
        })
    }

    fn check_path(&self, id: &str) -> Result<()> {
        if resolve(&self.file).map_err(|error| missing_task_file(id, error))? != self.resolved {
            return Err(task_changed(id).into());
        }
        Ok(())
    }

    fn save(&self, id: &str, prepare: impl FnOnce() -> Result<Option<String>>) -> Result<()> {
        let result = with_edit_lock(&self.resolved, || {
            self.check_path(id)?;
            if let Some(out) = prepare()? {
                self.check_path(id)?;
                atomic_write(&self.resolved, out.as_bytes())?;
            }
            Ok(())
        });
        // The sidecar's directory itself may have disappeared. Don't turn
        // unrelated missing files (e.g. snippets) into conflicts.
        if result.as_ref().is_err_and(is_not_found) {
            self.check_path(id)?;
        }
        result
    }

    fn edited(
        &self,
        path: &Path,
        id: &str,
        mutate: impl FnOnce(&mut dyn toml_edit::TableLike) -> Result<()>,
    ) -> Result<EditedTask> {
        let (_, mut doc) =
            edit_document(&self.resolved).map_err(|error| missing_task_file(id, error))?;
        let task = doc
            .get_mut("tasks")
            .and_then(|tasks| tasks.get_mut(id))
            .and_then(toml_edit::Item::as_table_like_mut)
            .ok_or_else(|| task_changed(id))?;
        mutate(task)?;
        let out = doc.to_string();
        let mut resolved = PathBuf::new();
        let (raw, files) = read_files(
            path,
            Some((&self.resolved, &out)),
            None,
            Some((id, &mut resolved)),
        )
        .wrap_err("refusing to write: resulting config is invalid")?;
        if resolved != self.resolved {
            return Err(task_changed(id).into());
        }
        Ok(EditedTask { out, raw, files })
    }
}

struct EditedTask {
    out: String,
    raw: RawFile,
    files: Vec<(PathBuf, RawTaskFile)>,
}

impl EditedTask {
    // Check uniqueness before the general merge reports a duplicate as
    // an invalid config, and against the very files used by that merge.
    fn check_source<'a>(
        &'a self,
        path: &'a Path,
        id: &'a str,
        target: &TaskEditTarget,
    ) -> Result<Option<&'a RawDefaults>> {
        let mut entries = task_entries(path, &self.raw, &self.files, id);
        let (file, _, defaults) = entries.next().ok_or_else(|| task_changed(id))?;
        if file != target.file || entries.next().is_some() {
            return Err(task_changed(id).into());
        }
        Ok(defaults)
    }

    fn config(&self, path: &Path) -> Result<Config> {
        let mut snippets = Snippets::new(Some(snippets_dir(path)));
        build_config(path, &self.raw, &self.files, &mut snippets, None, None)
            .wrap_err("refusing to write: resulting config is invalid")
    }
}

/// Replace the three timing fields as a unit, checking the same document
/// that will be edited, after taking its lock on the write path. Without a
/// `poll_interval` the options that depend on polling go with it.
fn edited_task_timing(
    path: &Path,
    target: &TaskEditTarget,
    expected: &Task,
    rrule: Option<&str>,
    dtstart: Option<&str>,
    poll_interval: Option<&str>,
) -> Result<(String, Task)> {
    let id = expected.id.as_str();
    let changed = || task_changed(id);
    let edited = target.edited(path, id, |task| {
        let matches = |field: &str, expected: &str| {
            task.get(field).map(toml_edit::Item::as_str)
                == (!expected.is_empty()).then_some(Some(expected))
        };
        // Both bare integer seconds and duration strings are valid in TOML.
        let interval = task.get("poll_interval").map(|value| {
            value
                .as_integer()
                .and_then(|n| u64::try_from(n).ok())
                .or_else(|| {
                    parse_duration("poll_interval", value.as_str()?)
                        .ok()
                        .map(|(secs, _)| secs)
                })
        });
        if !matches("rrule", &expected.rrule)
            || !matches("dtstart", &expected.dtstart)
            || interval != expected.poll_interval_secs.map(Some)
        {
            return Err(changed().into());
        }
        // Disabling polling must not erase options added or changed since
        // the review. Compare the same locked document we are about to edit.
        if poll_interval.is_none() && expected.poll_interval_secs.is_some() {
            let mut options = toml_edit::DocumentMut::new();
            for key in POLL_OPTIONS {
                if let Some(item) = task.get(key) {
                    options[key] = item.clone();
                }
            }
            let current: RawTask = toml::from_str(&options.to_string()).map_err(|_| changed())?;
            let unchecked = current
                .max_poll_unchecked
                .as_ref()
                .map(|value| duration_secs("max_poll_unchecked", value))
                .transpose()
                .map_err(|_| changed())?;
            if current.poll_windows != expected.poll_windows
                || current.max_poll_failures.map(|n| n.get()) != expected.max_poll_failures
                || unchecked != expected.max_poll_unchecked_secs
            {
                return Err(changed().into());
            }
        }
        let label = scope_label("task", Some(id));
        for (field, value) in TIMING_FIELDS
            .into_iter()
            .zip([rrule, dtstart, poll_interval])
        {
            if value == Some("") {
                return Err(eyre!("{field} requires a non-empty value"));
            }
            put_value(
                task,
                field,
                scalar_item(&label, field, value.unwrap_or_default())?,
            );
        }
        if poll_interval.is_none() {
            for field in POLL_OPTIONS {
                remove_value(task, field);
            }
        }
        Ok(())
    })?;
    edited.check_source(path, id, target)?;
    let mut config = edited.config(path)?;
    // Check what the review displays, including inherited timezone.
    let task = config.tasks.remove(id).ok_or_else(changed)?;
    if config.sources.get(id) != Some(&target.file)
        || task.timezone != expected.timezone
        || task.enabled != expected.enabled
    {
        return Err(changed().into());
    }
    Ok((edited.out, task))
}

pub(crate) fn preview_task_timing(
    path: &Path,
    expected: &Task,
    rrule: Option<&str>,
    dtstart: Option<&str>,
    poll_interval: Option<&str>,
) -> Result<(Task, TaskEditTarget)> {
    let target = task_file(path, &expected.id)
        .and_then(TaskEditTarget::new)
        .map_err(|error| missing_task_file(&expected.id, error))?;
    let (_, task) = edited_task_timing(path, &target, expected, rrule, dtstart, poll_interval)?;
    Ok((task, target))
}

pub(crate) fn set_task_timing(
    path: &Path,
    target: &TaskEditTarget,
    expected: &Task,
    rrule: Option<&str>,
    dtstart: Option<&str>,
    poll_interval: Option<&str>,
) -> Result<()> {
    target.save(&expected.id, || {
        let (out, _) = edited_task_timing(path, target, expected, rrule, dtstart, poll_interval)?;
        Ok(Some(out))
    })
}

/// The file that defines task `id`: the main config at `path` or a task
/// file. Only TOML syntax is required, so a task can still be edited while
/// another part of the config is invalid.
pub fn task_file(path: &Path, id: &str) -> Result<PathBuf> {
    find_task_file(path, id)?.ok_or_else(|| CommandError::task_not_found(id).into())
}

fn find_task_file(path: &Path, id: &str) -> Result<Option<PathBuf>> {
    for file in std::iter::once(path.to_path_buf()).chain(task_files(path)?) {
        let text = std::fs::read_to_string(&file)
            .wrap_err_with(|| format!("read config {}", file.display()))?;
        let table: toml::Table = toml::from_str(&text)
            .wrap_err_with(|| format!("config {} is not valid TOML", file.display()))?;
        if table
            .get("tasks")
            .and_then(|tasks| tasks.as_table())
            .is_some_and(|tasks| tasks.contains_key(id))
        {
            return Ok(Some(file));
        }
    }
    Ok(None)
}

/// Task-local values and the defaults they override, from the defining file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TaskModelSettings {
    pub target: TaskEditTarget,
    pub local: ModelSettings,
    pub defaults: ModelSettings,
}

fn task_entries<'a>(
    path: &'a Path,
    raw: &'a RawFile,
    files: &'a [(PathBuf, RawTaskFile)],
    id: &'a str,
) -> impl Iterator<Item = (&'a Path, &'a TaskEntry, Option<&'a RawDefaults>)> {
    std::iter::once((path, &raw.tasks, None))
        .chain(
            files
                .iter()
                .map(|(file, data)| (file.as_path(), &data.tasks, Some(&data.defaults))),
        )
        .filter_map(move |(file, tasks, defaults)| Some((file, tasks.get(id)?, defaults)))
}

fn inherited_model_values<'a>(
    main: &'a RawDefaults,
    file: Option<&'a RawDefaults>,
) -> (Option<&'a str>, Option<&'a str>) {
    (
        file.and_then(|d| d.model.as_deref())
            .or(main.model.as_deref()),
        file.and_then(|d| d.thinking.as_deref())
            .or(main.thinking.as_deref()),
    )
}

pub(crate) fn task_model_settings(path: &Path, id: &str) -> Result<TaskModelSettings> {
    let mut resolved = PathBuf::new();
    let (raw, files) = read_files(path, None, None, Some((id, &mut resolved)))?;
    let mut entries = task_entries(path, &raw, &files, id);
    let (file, task, defaults) = entries
        .next()
        .ok_or_else(|| CommandError::task_not_found(id))?;
    if let Some((other, ..)) = entries.next() {
        return Err(eyre!(
            "task '{id}' is defined in both {} and {}",
            file.display(),
            other.display()
        ));
    }
    let task = task
        .0
        .as_ref()
        .map_err(|error| eyre!("task '{id}': {error}"))?;
    let (model, thinking) = inherited_model_values(&raw.defaults, defaults);
    Ok(TaskModelSettings {
        target: TaskEditTarget {
            file: file.to_path_buf(),
            resolved,
        },
        local: ModelSettings {
            model: task.model.clone(),
            thinking: task.thinking.clone(),
        },
        defaults: ModelSettings {
            model: model.map(str::to_owned),
            thinking: thinking.map(str::to_owned),
        },
    })
}

pub(crate) fn save_task_model_settings(
    path: &Path,
    id: &str,
    expected: &TaskModelSettings,
    values: &ModelSettings,
) -> Result<()> {
    let model_changed = values.model != expected.local.model;
    let thinking_changed = values.thinking != expected.local.thinking;

    values.validate(expected.local.model.as_deref())?;

    let changed = || task_changed(id);
    expected.target.save(id, || {
        let edited = expected.target.edited(path, id, |task| {
            let matches = |field, value: Option<&str>| {
                task.get(field).map(toml_edit::Item::as_str) == value.map(Some)
            };
            if !matches("model", expected.local.model.as_deref())
                || !matches("thinking", expected.local.thinking.as_deref())
            {
                return Err(changed().into());
            }

            let label = scope_label("tasks", Some(id));
            for (field, is_changed, value) in [
                ("model", model_changed, values.model.as_deref()),
                ("thinking", thinking_changed, values.thinking.as_deref()),
            ] {
                if is_changed {
                    put_value(
                        task,
                        field,
                        scalar_item(&label, field, value.unwrap_or_default())?,
                    );
                }
            }

            Ok(())
        })?;
        let defaults = edited.check_source(path, id, &expected.target)?;
        if inherited_model_values(&edited.raw.defaults, defaults)
            != (
                expected.defaults.model.as_deref(),
                expected.defaults.thinking.as_deref(),
            )
        {
            return Err(changed().into());
        }
        if !model_changed && !thinking_changed {
            return Ok(None);
        }
        edited.config(path)?;
        Ok(Some(edited.out))
    })
}

pub(crate) fn valid_task_file_stem(stem: &str) -> bool {
    !stem.is_empty()
        && !stem.starts_with('.')
        && stem
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Task file path for a `--file` name such as `deps` or `deps.toml`.
fn named_task_file(path: &Path, name: &str) -> Result<PathBuf> {
    let stem = name.strip_suffix(".toml").unwrap_or(name);
    if !valid_task_file_stem(stem) {
        return Err(eyre!(
            "task file name '{name}' is invalid; use letters, digits and ._- only"
        ));
    }
    Ok(tasks_dir(path).join(format!("{stem}.toml")))
}

/// Add a new `[tasks.<id>]` table to the main config, or to the task file
/// `file` (created when missing). Supply a prompt and a schedule, polling
/// interval, or both. The merged result is validated before writing.
pub fn add_task(
    path: &Path,
    id: &str,
    fields: &BTreeMap<String, String>,
    file: Option<&str>,
) -> Result<()> {
    check_task_id(id)?;
    for field in fields.keys() {
        if !TASK_FIELDS.contains(&field.as_str()) && !ADD_TASK_COMMANDS.contains(&field.as_str()) {
            return Err(eyre!(
                "unknown task field '{field}'; allowed: {}, {}",
                TASK_FIELDS.join(", "),
                ADD_TASK_COMMANDS.join(", ")
            ));
        }
    }

    for field in TIMING_FIELDS {
        if fields.get(field).is_some_and(String::is_empty) {
            return Err(eyre!("{field} requires a non-empty value"));
        }
    }

    // Convert values once, up front, so nothing mutates on a later error.
    let label = scope_label("tasks", Some(id));
    let mut items: Vec<(&str, toml_edit::Item)> = Vec::with_capacity(fields.len());
    for &field in TASK_FIELDS {
        if let Some(value) = fields.get(field)
            && let Some(item) = scalar_item(&label, field, value)?
        {
            items.push((field, item));
        }
    }
    for &field in ADD_TASK_COMMANDS {
        if let Some(command) = fields.get(field) {
            let mut commands = toml_edit::Array::new();
            commands.push(command.as_str());
            items.push((field, toml_edit::value(commands)));
        }
    }
    if let Some(existing) = find_task_file(path, id)? {
        return Err(eyre!(
            "task '{id}' already exists in {}",
            existing.display()
        ));
    }
    let (target, created) = match file {
        None => (path.to_path_buf(), false),
        Some(name) => {
            let target = named_task_file(path, name)?;
            let dir = tasks_dir(path);
            std::fs::create_dir_all(&dir)
                .wrap_err_with(|| format!("create task directory {}", dir.display()))?;
            let created = match std::fs::File::create_new(&target) {
                Ok(_) => true,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => false,
                Err(error) => {
                    return Err(error)
                        .wrap_err_with(|| format!("create task file {}", target.display()));
                }
            };
            (target, created)
        }
    };

    let result = edit(path, &target, |doc| {
        let tasks = table_for_write(doc, "tasks")?;
        if tasks.contains_key(id) {
            return Err(eyre!("task '{id}' already exists"));
        }
        if tasks.is_empty() {
            // A bare `[tasks]` header only introduces the namespace; make it
            // implicit so new tasks render as `[tasks.<id>]` tables.
            tasks.set_implicit(true);
        }
        let mut task_table = toml_edit::Table::new();
        for (field, item) in items {
            task_table.insert(field, item);
        }
        tasks.insert(id, toml_edit::Item::Table(task_table));
        Ok(())
    });
    if result.is_err() && created {
        let _ = std::fs::remove_file(&target);
    }
    result
}

/// Remove `[tasks.<id>]` from the file that defines it. Fails when the task
/// does not exist.
pub fn remove_task(path: &Path, id: &str) -> Result<()> {
    let file = task_file(path, id)?;
    edit(path, &file, |doc| {
        let tasks = doc
            .get_mut("tasks")
            .and_then(|i| i.as_table_mut())
            .ok_or_else(|| eyre!("config is missing a [tasks] table"))?;
        if !tasks.contains_key(id) {
            return Err(CommandError::task_not_found(id).into());
        }
        remove_value(tasks, id);
        Ok(())
    })
}

// ---------------------------------------------------------------------------
// Tests: consumer-visible behavior only (merge/inherit, validation, edits).
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn dir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn base_file(dir: &Path) -> PathBuf {
        let p = dir.join("config.toml");
        std::fs::write(
            &p,
            r#"# top comment
[settings]
max_concurrent = 2

[defaults]
repo = "~/src/example"   # keep me
base_branch = "main"
timeout = '2h'

[tasks]

[tasks.a]
prompt = "do a"   # trailing
rrule = "FREQ=DAILY"
dtstart = "2025-01-01T08:00:04"
"#,
        )
        .unwrap();
        p
    }

    #[test]
    fn parse_merges_defaults_and_validates() {
        let dir = dir();
        let path = base_file(dir.path());
        let config = load(&path).unwrap();
        assert_eq!(config.settings.max_concurrent, 2);
        assert_eq!(config.settings.tern_session, "reveil");
        let t = &config.tasks["a"];
        assert_eq!(t.base_remote, "origin");
        assert_eq!(t.base_branch, "main");
        assert_eq!(t.timezone, "Asia/Tokyo");
        assert_eq!(t.timeout_secs, 7200);
        assert!(!t.enabled);
        assert!(t.repo.is_absolute());
        assert_eq!(t.rrule, "FREQ=DAILY");
        assert_eq!(t.dtstart, "2025-01-01T08:00:04");
        assert_eq!(t.id, "a");
    }

    #[test]
    fn polling_is_local_but_uses_inherited_detectors() {
        let text = format!(
            "{RESOURCE_LIMITS}{TASK_DEFAULTS}preflight=['check']\nreschedule=true\n\
             [tasks.poll]\nprompt='p'\npoll_interval='1m'\n{}{}",
            task_text(
                "both",
                "poll_interval=90\nprobe=['probe']\nresources=['browser']\n"
            ),
            task_text("scheduled", ""),
        );
        let config = parse(&text).unwrap();
        let poll = &config.tasks["poll"];
        assert!(!poll.has_schedule());
        assert!(!poll.enabled);
        assert!(poll.reschedule.is_none());
        assert_eq!(poll.poll_interval_secs, Some(60));
        let value = serde_json::to_value(poll).unwrap();
        assert!(value.get("rrule").is_none() && value.get("dtstart").is_none());
        let restored: Task = serde_json::from_value(value).unwrap();
        assert!(!restored.has_schedule());
        assert_eq!(restored.poll_interval_secs, Some(60));

        let both = &config.tasks["both"];
        assert!(both.has_schedule());
        assert!(both.reschedule.is_some());
        assert_eq!(both.poll_interval_secs, Some(90));
        let scheduled = serde_json::to_value(&config.tasks["scheduled"]).unwrap();
        assert!(scheduled.get("poll_interval_secs").is_none());
        let restored: Task = serde_json::from_value(scheduled).unwrap();
        assert!(restored.has_schedule());
        assert_eq!(restored.poll_interval_secs, None);

        assert!(parse(&format!("{TASK_DEFAULTS}poll_interval='5m'\n")).is_err());
    }

    #[test]
    fn polling_does_not_bypass_schedule_or_detector_validation() {
        let header = format!("{RESOURCE_LIMITS}{TASK_DEFAULTS}[tasks.a]\nprompt='p'\n");
        for (extra, why) in [
            ("probe=['x']", "poll_interval"),
            (
                "poll_interval='1m'\nprobe=['x']\nrrule='FREQ=DAILY'",
                "dtstart",
            ),
            (
                "poll_interval='1m'\nprobe=['x']\ndtstart='2025-01-01T00:00:00'",
                "rrule",
            ),
            (
                "poll_interval='1m'\nprobe=['x']\nrrule=''\ndtstart=''",
                "dtstart",
            ),
            (
                "poll_interval='1m'\nprobe=['x']\ntimezone='X/Y'",
                "timezone",
            ),
            ("poll_interval='59s'\nprobe=['x']", "poll_interval"),
            ("poll_interval=0\nprobe=['x']", "poll_interval"),
            ("poll_interval='later'\nprobe=['x']", "poll_interval"),
            (
                "poll_interval='1m'\nprobe=[]\nworktree_preflight=['x']",
                "probe",
            ),
            (
                "poll_interval='1m'\npreflight=['x']\nresources=['db']",
                "probe",
            ),
        ] {
            let err = parse(&format!("{header}{extra}")).unwrap_err();
            assert!(format!("{err:#}").contains(why), "{extra}: {err:#}");
        }
        for extra in [
            "poll_interval=90\n",
            "poll_interval=50\nprobe=['x']\n",
            "poll_interval=90\npreflight=['x']\nresources=['db']\n",
        ] {
            let text = format!("{RESOURCE_LIMITS}{TASK_DEFAULTS}{}", task_text("a", extra));
            assert!(parse(&text).is_err(), "{extra}");
        }

        let dir = dir();
        let path = dir.path().join("config.toml");
        let text = format!(
            "[settings]\nmax_preflight_concurrent=0\n{TASK_DEFAULTS}probe=['x']\n{}{}",
            task_text("scheduled", ""),
            task_text("both", "poll_interval=90\n"),
        );
        std::fs::write(&path, text).unwrap();
        let (config, errors) = load_for_scheduler(&path).unwrap();
        assert!(errors["both"].contains("max_preflight_concurrent"));
        assert!(config.tasks.contains_key("scheduled"));
    }

    #[test]
    fn input_and_budget_defaults_are_inherited_or_replaced_as_a_unit() {
        let dir = dir();
        let path = base_file(dir.path());
        let config = std::fs::read_to_string(&path).unwrap().replace(
            "[defaults]",
            "[defaults]\ninputs = ['~/checks/scan']\nbudget = { weekly_usd = 10 }",
        );
        std::fs::write(&path, &config).unwrap();
        let loaded = load(&path).unwrap();
        let task = &loaded.tasks["a"];
        assert!(task.inputs[0].is_absolute() && task.inputs[0].ends_with("checks/scan"));
        assert_eq!(task.budget.unwrap().weekly_usd, Some(10.0));
        std::fs::write(
            &path,
            format!("{config}\ninputs = []\nbudget = {{ daily_usd = 0.5 }}"),
        )
        .unwrap();
        let loaded = load(&path).unwrap();
        assert!(loaded.tasks["a"].inputs.is_empty());
        assert_eq!(
            loaded.tasks["a"].budget,
            Some(Budget {
                daily_usd: Some(0.5),
                weekly_usd: None
            })
        );
        for bad in [
            "inputs = ['local.sh']",
            "inputs = ['/a', '/a']",
            "budget = {}",
            "budget = {daily_usd = 0}",
            "budget = {weekly_usd = nan}",
            "budget = {daily_usd = inf}",
        ] {
            std::fs::write(&path, format!("{config}\n{bad}")).unwrap();
            assert!(load(&path).is_err(), "{bad}");
        }
    }

    #[test]
    fn parse_rejects_missing_required_and_unknown_fields() {
        for (name, text) in [
            (
                "missing prompt",
                "[tasks.a]\nrrule='FREQ=DAILY'\ndtstart='2025-01-01T00:00:00'\n[defaults]\nrepo='/x'\nbase_branch='m'\n",
            ),
            (
                "missing repo",
                "[tasks.a]\nprompt='p'\nrrule='FREQ=DAILY'\ndtstart='2025-01-01T00:00:00'\n[defaults]\nbase_branch='m'\n",
            ),
            (
                "missing base_branch",
                "[tasks.a]\nprompt='p'\nrrule='FREQ=DAILY'\ndtstart='2025-01-01T00:00:00'\n[defaults]\nrepo='/x'\n",
            ),
            (
                "unknown task field",
                "[tasks.a]\nprompt='p'\nrrule='FREQ=DAILY'\ndtstart='2025-01-01T00:00:00'\nprompt_file='x'\n[defaults]\nrepo='/x'\nbase_branch='m'\n",
            ),
            (
                "defaults.enabled",
                "[tasks.a]\nprompt='p'\nrrule='FREQ=DAILY'\ndtstart='2025-01-01T00:00:00'\n[defaults]\nrepo='/x'\nbase_branch='m'\nenabled=true\n",
            ),
            ("unknown settings", "[settings]\nfoo=1\n"),
            (
                "blank chain key",
                "[defaults]\nfallback_chains = { '' = ['p/m'] }",
            ),
            (
                "bad fallback",
                "[defaults]\nfallback_chains = { default = ['a b'] }",
            ),
            (
                "relative repo",
                "[tasks.a]\nprompt='p'\nrrule='FREQ=DAILY'\ndtstart='2025-01-01T00:00:00'\nrepo='rel/dir'\n[defaults]\nbase_branch='m'\n",
            ),
            (
                "bad thinking",
                "[tasks.a]\nprompt='p'\nrrule='FREQ=DAILY'\ndtstart='2025-01-01T00:00:00'\nthinking='ultra'\n[defaults]\nrepo='/x'\nbase_branch='m'\n",
            ),
            (
                "bad advisor_model",
                "[tasks.a]\nprompt='p'\nrrule='FREQ=DAILY'\ndtstart='2025-01-01T00:00:00'\nadvisor_model='a b'\n[defaults]\nrepo='/x'\nbase_branch='m'\n",
            ),
            (
                "bad timeout",
                "[tasks.a]\nprompt='p'\nrrule='FREQ=DAILY'\ndtstart='2025-01-01T00:00:00'\ntimeout='xyz'\n[defaults]\nrepo='/x'\nbase_branch='m'\n",
            ),
            (
                "bad dtstart",
                "[tasks.a]\nprompt='p'\nrrule='FREQ=DAILY'\ndtstart='2025-01-01'\n[defaults]\nrepo='/x'\nbase_branch='m'\n",
            ),
            (
                "bad rrule",
                "[tasks.a]\nprompt='p'\nrrule='FREQ=NOPE'\ndtstart='2025-01-01T00:00:00'\n[defaults]\nrepo='/x'\nbase_branch='m'\n",
            ),
            ("zero concurrency", "[settings]\nmax_concurrent=0\n"),
            (
                "removed backend setting",
                "[settings]\nbackend = \"tern\"\n",
            ),
        ] {
            assert!(parse(text).is_err(), "expected error: {name}");
        }
    }

    #[test]
    fn worker_identity_reserves_widget_slots_and_limits_labels() {
        for id in [
            "",
            "fleet",
            "status",
            "Studio",
            "-a",
            "a/b",
            &"x".repeat(33),
        ] {
            assert!(parse(&format!("[settings]\nworker_id = '{id}'")).is_err());
        }
        for name in [" ", "two\\nlines", &"x".repeat(65)] {
            assert!(parse(&format!("[settings]\nworker_name = \"{name}\"")).is_err());
        }
        let config = parse("[settings]\nworker_id='studio-2'\nworker_name='開発機'").unwrap();
        assert_eq!(config.settings.worker_id.as_deref(), Some("studio-2"));
        assert_eq!(config.settings.worker_name.as_deref(), Some("開発機"));
    }

    #[test]
    fn tern_session_defaults_to_reveil_and_must_not_be_empty() {
        let settings = parse("[settings]\n").unwrap().settings;
        assert_eq!(settings.tern_session, "reveil");
        let settings = parse("[settings]\ntern_session = \"jobs\"\n")
            .unwrap()
            .settings;
        assert_eq!(settings.tern_session, "jobs");
        assert!(parse("[settings]\ntern_session = \"\"\n").is_err());
    }

    #[test]
    fn task_override_beats_defaults() {
        let text = r#"
[defaults]
repo = "/def"
base_branch = "main"
timeout = "2h"
model = "m1"

[tasks.a]
prompt = "p"
rrule = "FREQ=DAILY"
dtstart = "2025-01-01T00:00:00"
repo = "/task"
timeout = "30m"
model = "m2"
thinking = "low"
enabled = true
"#;
        let c = parse(text).unwrap();
        let t = &c.tasks["a"];
        assert_eq!(t.repo, PathBuf::from("/task"));
        assert_eq!(t.timeout_secs, 1800);
        assert_eq!(t.model.as_deref(), Some("m2"));
        assert_eq!(t.thinking.as_deref(), Some("low"));
        assert!(t.enabled);
    }

    #[test]
    fn duration_validation_uses_chrono_duration_and_deadline_ranges() {
        use chrono::TimeZone;

        let now = Utc.with_ymd_and_hms(2025, 1, 1, 0, 0, 0).unwrap();
        let last_seconds = u64::try_from(
            DateTime::<Utc>::MAX_UTC
                .signed_duration_since(now)
                .num_seconds(),
        )
        .unwrap();
        assert!(check_duration_secs("timeout", last_seconds, now).is_ok());
        for secs in [
            last_seconds + 1,
            u64::try_from(TimeDelta::MAX.num_seconds()).unwrap(),
            u64::try_from(i64::MAX).unwrap(),
            u64::MAX,
        ] {
            assert!(check_duration_secs("timeout", secs, now).is_err());
        }

        let dir = dir();
        let path = base_file(dir.path());
        let original = std::fs::read_to_string(&path).unwrap();
        for spelling in [
            i64::MAX.to_string(),
            format!("\"{}s\"", u64::MAX),
            format!("\"{}s\"", TimeDelta::MAX.num_seconds()),
        ] {
            let text = original.replace("timeout = '2h'", &format!("timeout = {spelling}"));
            assert!(parse(&text).is_err());
            assert!(parse(&format!("[defaults]\ntimeout = {spelling}\n[tasks]\n")).is_err());
        }
        assert!(set_value(&path, "defaults", None, "timeout", &u64::MAX.to_string()).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        // Large but representable durations are accepted, without a product limit.
        set_value(&path, "defaults", None, "timeout", "31536000000").unwrap();
        assert_eq!(load(&path).unwrap().tasks["a"].timeout_secs, 31_536_000_000);
    }

    #[test]
    fn optional_durations_reject_nonpositive_and_out_of_range_values() {
        let dir = dir();
        let path = base_file(dir.path());
        let original = std::fs::read_to_string(&path).unwrap();
        for field in ["max_start_delay", "max_unchecked"] {
            for spelling in [
                "0",
                "-1",
                "'0s'",
                "'500ms'",
                "''",
                "'invalid'",
                "9223372036854775807",
                "'18446744073709551615s'",
            ] {
                for text in [
                    format!("[defaults]\n{field} = {spelling}\n"),
                    format!("{original}{field} = {spelling}\n"),
                ] {
                    let error = parse(&text).unwrap_err();
                    assert!(format!("{error:#}").contains(field), "{error:#}");
                }
                let value = spelling.trim_matches('\'');
                if !value.is_empty() {
                    for (scope, id) in [("defaults", None), ("task", Some("a"))] {
                        let error = set_value(&path, scope, id, field, value).unwrap_err();
                        assert!(format!("{error:#}").contains(field), "{error:#}");
                    }
                }
            }
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn optional_durations_resolve_main_task_file_and_task_values() {
        let dir = dir();
        let path = base_file(dir.path());
        set_value(&path, "defaults", None, "max_start_delay", "3600").unwrap();
        set_value(&path, "defaults", None, "max_unchecked", "2d").unwrap();
        let tasks = tasks_dir(&path);
        std::fs::create_dir(&tasks).unwrap();
        std::fs::write(
            tasks.join("report.toml"),
            r#"[defaults]
max_start_delay = 900
max_unchecked = "12h"

[tasks.report]
prompt = "Review reports"
rrule = "FREQ=DAILY"
dtstart = "2025-01-01T08:00:00"
max_start_delay = "1m"
"#,
        )
        .unwrap();

        let config = load(&path).unwrap();
        assert_eq!(config.tasks["a"].max_start_delay_secs, Some(3600));
        assert_eq!(config.tasks["a"].max_unchecked_secs, Some(172800));
        assert_eq!(config.tasks["report"].max_start_delay_secs, Some(60));
        assert_eq!(config.tasks["report"].max_unchecked_secs, Some(43200));

        set_value(&path, "task", Some("report"), "max_start_delay", "").unwrap();
        set_value(&path, "defaults", None, "max_unchecked", "").unwrap();
        let config = load(&path).unwrap();
        assert_eq!(config.tasks["report"].max_start_delay_secs, Some(900));
        assert_eq!(config.tasks["report"].max_unchecked_secs, Some(43200));
        assert_eq!(config.tasks["a"].max_unchecked_secs, None);
    }

    #[test]
    fn concurrent_edits_reopen_after_the_stable_lock() {
        use std::os::unix::fs::MetadataExt;
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = dir();
        let path = base_file(dir.path());
        let link = dir.path().join("link.toml");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        let original_inode = std::fs::metadata(&path).unwrap().ino();
        let (locked_tx, locked_rx) = mpsc::channel();
        let (write_tx, write_rx) = mpsc::channel();
        let (replaced_tx, replaced_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let first = std::thread::spawn(move || -> Result<()> {
            let target = resolve(&link)?;
            let lock = open_edit_lock(&target)?;
            lock.lock_exclusive()?;
            edit_locked(&target, &target, |doc| {
                doc["settings"]["tern_session"] = toml_edit::value("ops");
                locked_tx.send(()).unwrap();
                write_rx.recv().unwrap();
                Ok(())
            })?;
            replaced_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            Ok(())
        });
        locked_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // This editor opens its lock before the first editor replaces the
        // config inode. Both the real path and its symlink share this lock.
        let second_lock = open_edit_lock(&resolve(&path).unwrap()).unwrap();
        let already_locked = second_lock.try_lock_exclusive().is_err();
        if !already_locked {
            second_lock.unlock().unwrap();
        }
        let second_path = path.clone();
        let second = std::thread::spawn(move || {
            second_lock.lock_exclusive().unwrap();
            edit_locked(&second_path, &second_path, |doc| {
                doc["settings"]["max_concurrent"] = toml_edit::value(5);
                Ok(())
            })
        });
        write_tx.send(()).unwrap();
        replaced_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let replacement_inode = std::fs::metadata(&path).unwrap().ino();
        // A newly opened editor must still contend after the target inode
        // changes, while the first edit retains its lock through replacement.
        let fresh_lock = open_edit_lock(&resolve(&path).unwrap()).unwrap();
        let locked_after_replacement = fresh_lock.try_lock_exclusive().is_err();
        if !locked_after_replacement {
            fresh_lock.unlock().unwrap();
        }
        release_tx.send(()).unwrap();
        first.join().unwrap().unwrap();
        second.join().unwrap().unwrap();

        assert!(already_locked);
        assert_ne!(original_inode, replacement_inode);
        assert!(locked_after_replacement);
        let config = load(&path).unwrap();
        assert_eq!(config.settings.tern_session, "ops");
        assert_eq!(config.settings.max_concurrent, 5);
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("# keep me")
        );
        assert!(std::fs::read_dir(dir.path()).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".tmp-")
        }));
    }

    #[test]
    fn clearing_model_preserves_both_keys_leading_comments() {
        let dir = dir();
        let path = base_file(dir.path());
        let before = std::fs::read_to_string(&path).unwrap().replace(
            "timeout = '2h'",
            "# inherited model note\nmodel = 'claude'\n# independent timeout note\ntimeout = '2h'",
        );
        std::fs::write(&path, &before).unwrap();
        set_value(&path, "defaults", None, "model", "").unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        assert_eq!(after, before.replace("model = 'claude'\n", ""));
        let config = load(&path).unwrap();
        assert_eq!(config.tasks["a"].model, None);
        assert_eq!(config.tasks["a"].timeout_secs, 7200);
    }

    #[test]
    fn saves_explicit_model_and_thinking_without_replacing_main_config_symlink() {
        let dir = dir();
        let target = base_file(dir.path());
        let path = dir.path().join("settings.toml");
        std::os::unix::fs::symlink(&target, &path).unwrap();
        let before = std::fs::read_to_string(&target).unwrap().replace(
            "rrule = \"FREQ=DAILY\"",
            "model = 'old' # model comment\nthinking = 'low' # effort comment\nrrule = \"FREQ=DAILY\"",
        ).replace("[defaults]", "[defaults]\nmodel = 'default'");
        std::fs::write(&target, before).unwrap();

        let original = task_model_settings(&path, "a").unwrap();
        assert_eq!(original.target.file, path);
        assert_eq!(original.defaults.model.as_deref(), Some("default"));
        assert_eq!(original.defaults.thinking, None);
        set_value(&path, "task", Some("a"), "description", "edited elsewhere").unwrap();

        let values = ModelSettings {
            model: Some("default".into()),
            thinking: Some("high".into()),
        };
        save_task_model_settings(&path, "a", &original, &values).unwrap();
        let after = task_model_settings(&path, "a").unwrap();
        assert_eq!(after.local, values);
        assert!(path.symlink_metadata().unwrap().is_symlink());
        let text = std::fs::read_to_string(&target).unwrap();
        assert!(text.contains("model = \"default\" # model comment"));
        assert!(text.contains("thinking = \"high\" # effort comment"));
        assert!(text.contains("timeout = '2h'"));
        assert_eq!(
            load(&path).unwrap().tasks["a"].description,
            "edited elsewhere"
        );

        save_task_model_settings(&path, "a", &after, &ModelSettings::default()).unwrap();
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.tasks["a"].model.as_deref(), Some("default"));
        assert_eq!(loaded.tasks["a"].thinking, None);
        assert_eq!(
            task_model_settings(&path, "a").unwrap().local,
            ModelSettings::default()
        );
    }

    #[test]
    fn removes_each_split_file_override_without_materializing_its_default() {
        let dir = dir();
        let path = base_file(dir.path());
        set_value(&path, "defaults", None, "model", "base").unwrap();
        set_value(&path, "defaults", None, "thinking", "medium").unwrap();
        let main = std::fs::read_to_string(&path).unwrap();
        let tasks = tasks_dir(&path);
        std::fs::create_dir(&tasks).unwrap();
        let target = dir.path().join("actual.toml");
        let file = tasks.join("workers.toml");
        std::os::unix::fs::symlink(&target, &file).unwrap();
        std::fs::write(
            &target,
            r#"[defaults]
thinking = 'low'

[tasks.worker]
# Model note
model = 'custom'
# Effort note
thinking = 'max'
prompt = 'Work'
rrule = 'FREQ=DAILY'
dtstart = '2025-01-01T08:00:00'
"#,
        )
        .unwrap();
        let original = task_model_settings(&path, "worker").unwrap();
        assert_eq!(original.target.file, file);
        assert_eq!(original.defaults.model.as_deref(), Some("base"));
        assert_eq!(original.defaults.thinking.as_deref(), Some("low"));

        let mut values = original.local.clone();
        values.model = None;
        save_task_model_settings(&path, "worker", &original, &values).unwrap();
        let after = task_model_settings(&path, "worker").unwrap();
        assert_eq!(after.local, values);
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.tasks["worker"].model.as_deref(), Some("base"));
        assert_eq!(loaded.tasks["worker"].thinking.as_deref(), Some("max"));

        values.thinking = None;
        values.model = Some("override".into());
        save_task_model_settings(&path, "worker", &after, &values).unwrap();
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.tasks["worker"].model.as_deref(), Some("override"));
        assert_eq!(loaded.tasks["worker"].thinking.as_deref(), Some("low"));
        assert_eq!(loaded.tasks["a"].thinking.as_deref(), Some("medium"));
        assert_eq!(task_model_settings(&path, "worker").unwrap().local, values);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), main);
        assert!(file.symlink_metadata().unwrap().is_symlink());
        let text = std::fs::read_to_string(&target).unwrap();
        assert!(text.contains("# Model note\n# Effort note\nprompt = 'Work'"));
    }

    #[test]
    fn rejects_stale_local_settings_defaults_and_task_moves() {
        let dir = dir();
        let path = base_file(dir.path());
        let source = std::fs::read_to_string(&path).unwrap();
        let (main, task) = source.split_once("[tasks.a]").unwrap();
        std::fs::write(&path, main).unwrap();
        let tasks = tasks_dir(&path);
        std::fs::create_dir(&tasks).unwrap();
        let file = tasks.join("original.toml");
        let source = format!("[defaults]\nthinking = 'medium'\n\n[tasks.a]{task}");
        std::fs::write(&file, &source).unwrap();

        let values = ModelSettings {
            model: Some("chosen".into()),
            thinking: Some("max".into()),
        };
        let guard = task_model_settings(&path, "a").unwrap();
        let assert_conflict = |guard: &TaskModelSettings| {
            let error = save_task_model_settings(&path, "a", guard, &values).unwrap_err();
            assert!(matches!(
                error.downcast_ref::<CommandError>().map(|error| error.code),
                Some(ErrorCode::StateChanged)
            ));
        };
        set_value(&path, "task", Some("a"), "thinking", "medium").unwrap();
        assert_conflict(&guard);
        assert_eq!(
            task_model_settings(&path, "a")
                .unwrap()
                .local
                .thinking
                .as_deref(),
            Some("medium")
        );

        let guard = task_model_settings(&path, "a").unwrap();
        std::fs::write(
            &file,
            source.replace("'medium'", "'low'") + "thinking = 'medium'\n",
        )
        .unwrap();
        assert_conflict(&guard);
        assert_eq!(
            task_model_settings(&path, "a")
                .unwrap()
                .defaults
                .thinking
                .as_deref(),
            Some("low")
        );

        let guard = task_model_settings(&path, "a").unwrap();
        set_value(&path, "defaults", None, "model", "new-default").unwrap();
        let before = std::fs::read_to_string(&file).unwrap();
        assert_conflict(&guard);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), before);

        let guard = task_model_settings(&path, "a").unwrap();
        let moved = tasks.join("moved.toml");
        std::fs::write(&moved, &before).unwrap();
        std::fs::write(&file, "").unwrap();
        assert_conflict(&guard);
        std::fs::remove_file(&file).unwrap();
        assert_conflict(&guard);
        assert_eq!(std::fs::read_to_string(moved).unwrap(), before);
        assert!(!file.exists());
    }

    fn assert_reviewed_edits_conflict(
        path: &Path,
        id: &str,
        files: &[&Path],
        change: impl FnOnce(),
    ) {
        let task = &load(path).unwrap().tasks[id];
        let rule = Some("FREQ=WEEKLY");
        let start = Some(task.dtstart.as_str());
        let (_, target) = preview_task_timing(path, task, rule, start, None).unwrap();
        let models = task_model_settings(path, id).unwrap();
        let values = ModelSettings {
            model: Some("chosen".into()),
            thinking: Some("high".into()),
        };
        change();

        let snapshot = || {
            files
                .iter()
                .map(|file| {
                    if !file.try_exists().unwrap() {
                        assert!(!file.is_symlink());
                        return None;
                    }
                    let link = file.is_symlink().then(|| std::fs::read_link(file).unwrap());
                    Some((std::fs::read(file).unwrap(), link))
                })
                .collect::<Vec<_>>()
        };
        let before = snapshot();
        let assert_conflict = |result: Result<()>| {
            let error = result.unwrap_err();
            assert!(
                matches!(
                    error.downcast_ref::<CommandError>().map(|e| e.code),
                    Some(ErrorCode::StateChanged)
                ),
                "{error:#}"
            );
            assert_eq!(snapshot(), before);
        };
        assert_conflict(set_task_timing(path, &target, task, rule, start, None));
        assert_conflict(save_task_model_settings(path, id, &models, &values));
    }

    #[test]
    fn reviewed_target_rejects_moves_removals_and_duplicate_definitions() {
        let task = task_text("b", "");
        for (original, moved) in [
            (None, true),
            (Some(String::new()), true),
            (Some(task_text("sibling", "")), true),
            (None, false),
            (Some(task_text("sibling", "")), false),
            (Some(task.clone()), true),
        ] {
            let dir = dir();
            let path = base_file(dir.path());
            let file = task_file_at(dir.path(), "a.toml", &task);
            let other = tasks_dir(&path).join("b.toml");
            assert_reviewed_edits_conflict(&path, "b", &[&path, &file, &other], || {
                if let Some(text) = original {
                    std::fs::write(&file, text).unwrap();
                } else {
                    std::fs::remove_file(&file).unwrap();
                }
                if moved {
                    std::fs::write(&other, &task).unwrap();
                }
            });
        }
    }

    #[test]
    fn reviewed_target_rejects_retargeted_main_config_symlink() {
        let dir = dir();
        let original = base_file(dir.path());
        let other = dir.path().join("other.toml");
        std::fs::copy(&original, &other).unwrap();
        let link = dir.path().join("link.toml");
        std::os::unix::fs::symlink(&original, &link).unwrap();
        assert_reviewed_edits_conflict(&link, "a", &[&link, &original, &other], || {
            std::fs::remove_file(&link).unwrap();
            std::os::unix::fs::symlink(&other, &link).unwrap();
        });
    }

    #[test]
    fn reviewed_target_accepts_atomic_replacement_and_preserves_unrelated_edits() {
        let dir = dir();
        let original = base_file(dir.path());
        let path = dir.path().join("link.toml");
        std::os::unix::fs::symlink(&original, &path).unwrap();
        let task = &load(&path).unwrap().tasks["a"];
        let rule = Some("FREQ=WEEKLY");
        let start = Some(task.dtstart.as_str());
        let (_, target) = preview_task_timing(&path, task, rule, start, None).unwrap();
        let models = task_model_settings(&path, "a").unwrap();
        let revised = std::fs::read_to_string(&original)
            .unwrap()
            .replace("\"do a\"   # trailing", "'revised' # keep this note");
        atomic_write(&original, revised.as_bytes()).unwrap();
        set_task_timing(&path, &target, task, rule, start, None).unwrap();
        let values = ModelSettings {
            model: Some("chosen".into()),
            thinking: None,
        };
        save_task_model_settings(&path, "a", &models, &values).unwrap();
        assert_eq!(std::fs::read_link(&path).unwrap(), original);
        let text = std::fs::read_to_string(&original).unwrap();
        assert!(text.contains("prompt = 'revised' # keep this note"));
        let saved = &load(&path).unwrap().tasks["a"];
        assert_eq!(saved.rrule, "FREQ=WEEKLY");
        assert_eq!(saved.model, values.model);
    }

    #[test]
    fn reviewed_target_keeps_unrelated_toml_errors_distinct_from_conflicts() {
        let dir = dir();
        let path = base_file(dir.path());
        let task = &load(&path).unwrap().tasks["a"];
        let rule = Some("FREQ=WEEKLY");
        let start = Some(task.dtstart.as_str());
        let (_, target) = preview_task_timing(&path, task, rule, start, None).unwrap();
        let models = task_model_settings(&path, "a").unwrap();
        let values = ModelSettings {
            model: Some("chosen".into()),
            thinking: None,
        };
        let before = std::fs::read(&path).unwrap();
        task_file_at(dir.path(), "broken.toml", "[invalid");
        for result in [
            set_task_timing(&path, &target, task, rule, start, None),
            save_task_model_settings(&path, "a", &models, &values),
        ] {
            let error = result.unwrap_err();
            assert!(
                error.downcast_ref::<toml::de::Error>().is_some(),
                "{error:#}"
            );
            assert_eq!(std::fs::read(&path).unwrap(), before);
        }
    }

    #[test]
    fn invalid_model_or_thinking_leaves_both_fields_unchanged() {
        let dir = dir();
        let path = base_file(dir.path());
        let before = std::fs::read_to_string(&path)
            .unwrap()
            .replace("[defaults]", "[defaults]\nthinking = 'invalid-default'")
            + "model = 'legacy model'\nthinking = 'low'\n";
        std::fs::write(&path, &before).unwrap();
        let original = task_model_settings(&path, "a").unwrap();

        for (model, thinking) in [
            (Some("other"), Some("invalid")),
            (Some("invalid model"), Some("high")),
            (Some("other"), None), // Clearing effort would expose an invalid default.
        ] {
            let values = ModelSettings {
                model: model.map(str::to_owned),
                thinking: thinking.map(str::to_owned),
            };
            assert!(save_task_model_settings(&path, "a", &original, &values).is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        }

        let mut values = original.local.clone();
        values.thinking = Some("persistent".into());
        save_task_model_settings(&path, "a", &original, &values).unwrap();
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.tasks["a"].model.as_deref(), Some("legacy model"));
        assert_eq!(loaded.tasks["a"].thinking.as_deref(), Some("persistent"));
    }

    #[test]
    fn initialize_creates_and_never_overwrites() {
        let dir = dir();
        let path = dir.path().join("nested").join("config.toml");
        initialize(&path).unwrap();
        assert!(path.exists());
        // Result must be a valid empty config.
        let c = load(&path).unwrap();
        assert!(c.tasks.is_empty());
        assert_eq!(c.settings.max_concurrent, 2);
        // Second call fails; contents untouched.
        assert!(initialize(&path).is_err());
    }

    #[test]
    fn set_value_preserves_comments_and_updates() {
        let dir = dir();
        let path = base_file(dir.path());
        set_value(&path, "settings", None, "max_concurrent", "5").unwrap();
        set_value(&path, "task", Some("a"), "enabled", "true").unwrap();
        set_value(&path, "defaults", None, "timeout", "90m").unwrap();

        let after = std::fs::read_to_string(&path).unwrap();
        assert!(after.contains("# top comment"));
        assert!(after.contains("# keep me"));
        assert!(after.contains("# trailing"));
        assert!(after.contains("max_concurrent = 5"));
        assert!(after.contains("enabled = true"));
        assert!(after.contains("timeout = \"90m\""));
        // Untouched keys keep original quoting.
        assert!(after.contains("prompt = \"do a\""));

        let c = load(&path).unwrap();
        assert_eq!(c.settings.max_concurrent, 5);
        assert!(c.tasks["a"].enabled);
        assert_eq!(c.tasks["a"].timeout_secs, 5400);
    }

    #[test]
    fn set_value_typed_scalars_and_rejections() {
        let dir = dir();
        let path = base_file(dir.path());

        // Unknown fields / scopes / arity.
        assert!(set_value(&path, "settings", None, "nope", "1").is_err());
        assert!(set_value(&path, "settings", None, "backend", "tern").is_err());
        assert!(set_value(&path, "bogus", None, "x", "1").is_err());
        assert!(set_value(&path, "defaults", None, "enabled", "true").is_err());
        assert!(set_value(&path, "task", None, "enabled", "true").is_err());
        assert!(set_value(&path, "settings", Some("a"), "max_concurrent", "3").is_err());
        assert!(set_value(&path, "task", Some("missing"), "enabled", "true").is_err());
        assert!(set_value(&path, "task", Some("a"), "enabled", "yes").is_err());
        assert!(set_value(&path, "settings", None, "max_concurrent", "0").is_err());
        assert!(set_value(&path, "task", Some("a"), "dtstart", "2025-01-01").is_err());
        assert!(set_value(&path, "task", Some("a"), "repo", "relative/x").is_err());
        assert!(set_value(&path, "task", Some("a"), "prompt", "").is_err());

        // Timeout bare seconds normalize; humantime kept verbatim.
        set_value(&path, "defaults", None, "timeout", "3600").unwrap();
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("timeout = \"3600s\"")
        );
        assert_eq!(load(&path).unwrap().tasks["a"].timeout_secs, 3600);

        // An empty value clears the explicit override.
        set_value(&path, "task", Some("a"), "model", "claude").unwrap();
        set_value(&path, "task", Some("a"), "model", "").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("model"));
        assert_eq!(load(&path).unwrap().tasks["a"].model, None);
    }

    #[test]
    fn timing_edits_validate_the_whole_change_and_remove_unused_fields() {
        let dir = dir();
        let path = base_file(dir.path());
        let file = task_file_at(
            dir.path(),
            "team.toml",
            &task_text("b", "probe=['check']\n"),
        );
        let original = std::fs::read_to_string(&file).unwrap();
        let changes = [("poll_interval", "300"), ("rrule", ""), ("dtstart", "")];
        assert!(set_values(&path, "task", Some("b"), &changes[..2]).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), original);
        set_values(&path, "task", Some("b"), &changes).unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(!text.contains("rrule") && !text.contains("dtstart"));
        assert!(text.contains("poll_interval = \"300s\""));
        let trace = explain::load(&path, "b").unwrap();
        assert!(trace.fields["poll_interval"].line.is_some());
        assert!(!trace.fields.contains_key("rrule") && !trace.fields.contains_key("dtstart"));
        assert!(set_value(&path, "task", Some("b"), "poll_interval", "").is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), text);

        let scheduled = [
            ("rrule", "FREQ=WEEKLY"),
            ("dtstart", "2025-01-01T00:00:00"),
            ("poll_interval", ""),
        ];
        set_values(&path, "task", Some("b"), &scheduled).unwrap();
        assert!(
            !std::fs::read_to_string(&file)
                .unwrap()
                .contains("poll_interval")
        );
        assert!(load(&path).unwrap().tasks["b"].has_schedule());
    }

    #[test]
    fn timing_review_rejects_changes_to_any_reviewed_field_but_keeps_unrelated_edits() {
        let dir = dir();
        let path = base_file(dir.path());
        let file = task_file_at(
            dir.path(),
            "team.toml",
            &task_text("b", "probe=['check']\npoll_interval=60\n"),
        );
        let task = &load(&path).unwrap().tasks["b"];
        let original = std::fs::read_to_string(&file).unwrap();
        let (proposed, target) = preview_task_timing(&path, task, None, None, Some("5m")).unwrap();
        assert!(!proposed.has_schedule());
        assert_eq!(proposed.poll_interval_secs, Some(300));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), original);
        for (field, value) in [
            ("rrule", "FREQ=WEEKLY"),
            ("dtstart", "2025-02-01T00:00:00"),
            ("enabled", "true"),
            ("poll_interval", "2m"),
        ] {
            std::fs::write(&file, &original).unwrap();
            set_value(&path, "task", Some("b"), field, value).unwrap();
            let before = std::fs::read_to_string(&file).unwrap();
            let error = set_task_timing(&path, &target, task, None, None, Some("5m")).unwrap_err();
            assert!(matches!(
                error.downcast_ref::<CommandError>().map(|error| error.code),
                Some(ErrorCode::StateChanged)
            ));
            assert_eq!(std::fs::read_to_string(&file).unwrap(), before);
        }
        set_value(&path, "task", Some("b"), "poll_interval", "1m").unwrap();
        set_value(&path, "defaults", None, "timezone", "UTC").unwrap();
        let before = std::fs::read(&file).unwrap();
        for error in [
            preview_task_timing(&path, task, None, None, Some("5m")).unwrap_err(),
            set_task_timing(&path, &target, task, None, None, Some("5m")).unwrap_err(),
        ] {
            assert!(matches!(
                error.downcast_ref::<CommandError>().map(|error| error.code),
                Some(ErrorCode::StateChanged)
            ));
        }
        assert_eq!(std::fs::read(&file).unwrap(), before);
        set_value(&path, "defaults", None, "timezone", &task.timezone).unwrap();
        set_value(&path, "task", Some("b"), "prompt", "revised").unwrap();
        set_task_timing(&path, &target, task, None, None, Some("5m")).unwrap();
        let saved = &load(&path).unwrap().tasks["b"];
        assert_eq!(saved.prompt, "revised");
        assert!(!saved.has_schedule());
        assert_eq!(saved.poll_interval_secs, Some(300));
    }

    const WINDOWS: &str = "[{days=['MO','TU'],start='09:00',end='18:00'}]";

    #[test]
    fn poll_and_loop_controls_are_task_local_and_need_their_switch() {
        let task = |defaults: &str, extra: &str| {
            parse(&format!(
                "{TASK_DEFAULTS}{defaults}[tasks.t]\nprompt='p'\nprobe=['x']\n{extra}\n"
            ))
            .map(|mut config| config.tasks.remove("t").unwrap())
        };
        let full = task(
            "",
            &format!(
                "poll_interval='5m'\npoll_windows={WINDOWS}\nmax_poll_unchecked=301\n\
                 max_poll_failures=1\nloop_limit=2\nloop_interval=0\nloop_windows={WINDOWS}"
            ),
        )
        .unwrap();
        assert!(full.poll_windows.is_some() && full.loop_windows.is_some());
        assert_eq!(
            (
                full.max_poll_unchecked_secs,
                full.max_poll_failures,
                full.loop_interval_secs
            ),
            (Some(301), Some(1), 0)
        );
        let plain = task("", "poll_interval='5m'\nloop_interval='0s'").unwrap();
        assert!(plain.poll_windows.is_none() && plain.loop_windows.is_none());
        assert_eq!(
            (
                plain.max_poll_unchecked_secs,
                plain.max_poll_failures,
                plain.loop_interval_secs
            ),
            (None, None, 0)
        );
        // The limit that permits a loop control may be inherited.
        for (defaults, extra) in [
            ("loop_limit=3\n", "loop_interval='90s'"),
            ("", "loop_limit='unlimited'\nloop_interval=90"),
        ] {
            let looped = task(defaults, &format!("poll_interval='5m'\n{extra}")).unwrap();
            assert_eq!(looped.loop_interval_secs, 90, "{extra}");
        }

        let scheduled = "rrule='FREQ=DAILY'\ndtstart='2025-01-01T00:00:00'\n";
        let polled = "poll_interval='5m'\n";
        for (timing, extra, why) in [
            (
                scheduled,
                format!("poll_windows={WINDOWS}"),
                "poll_windows requires",
            ),
            (
                scheduled,
                "max_poll_unchecked='1h'".into(),
                "max_poll_unchecked requires",
            ),
            (
                scheduled,
                "max_poll_failures=3".into(),
                "max_poll_failures requires",
            ),
            (polled, "max_poll_unchecked='5m'".into(), "greater than"),
            (polled, "max_poll_unchecked=299".into(), "greater than"),
            (polled, "max_poll_unchecked=0".into(), "max_poll_unchecked"),
            (polled, "max_poll_failures=0".into(), ""),
            (polled, "max_poll_failures=-1".into(), ""),
            (polled, "max_poll_failures='3'".into(), ""),
            (polled, "loop_interval=-1".into(), "loop_interval"),
            (polled, "loop_interval='later'".into(), "loop_interval"),
            (polled, "loop_interval='1m'".into(), "loop_limit"),
            (polled, format!("loop_windows={WINDOWS}"), "loop_limit"),
            (
                polled,
                "loop_limit=1\nloop_interval=60".into(),
                "loop_limit",
            ),
        ] {
            let defaults = if why == "loop_limit" && !extra.contains("loop_limit") {
                // An inherited limit of one is as final as a local one.
                "loop_limit=1\n"
            } else {
                ""
            };
            let err = task(defaults, &format!("{timing}{extra}")).unwrap_err();
            assert!(format!("{err:#}").contains(why), "{extra}: {err:#}");
        }
        for field in [
            "loop_interval='1m'".to_string(),
            "max_poll_unchecked='1h'".to_string(),
            "max_poll_failures=3".to_string(),
            format!("poll_windows={WINDOWS}"),
            format!("loop_windows={WINDOWS}"),
        ] {
            assert!(
                parse(&format!("{TASK_DEFAULTS}loop_limit=3\n{field}\n")).is_err(),
                "{field}"
            );
        }
    }

    #[test]
    fn task_set_edits_poll_and_loop_scalars_and_drops_what_a_switch_turns_off() {
        let dir = dir();
        let path = base_file(dir.path());
        let file = task_file_at(
            dir.path(),
            "team.toml",
            &task_text(
                "b",
                &format!(
                    "probe=['check']\npoll_interval='5m'\npoll_windows={WINDOWS}\n\
                     loop_limit=3\nloop_windows={WINDOWS}\n"
                ),
            ),
        );
        let text = || std::fs::read_to_string(&file).unwrap();
        let task = || load(&path).unwrap().tasks.remove("b").unwrap();
        let set = |changes: &[(&str, &str)]| set_values(&path, "task", Some("b"), changes);

        set(&[
            ("max_poll_unchecked", "10m"),
            ("max_poll_failures", "3"),
            ("loop_interval", "90"),
        ])
        .unwrap();
        let saved = task();
        assert_eq!(
            (
                saved.max_poll_unchecked_secs,
                saved.max_poll_failures,
                saved.loop_interval_secs
            ),
            (Some(600), Some(3), 90)
        );
        let trace = explain::load(&path, "b").unwrap();
        for field in POLL_OPTIONS.into_iter().chain(LOOP_CONTROLS) {
            assert!(trace.fields[field].line.is_some(), "{field}");
        }
        assert!(
            !explain::load(&path, "a")
                .unwrap()
                .fields
                .contains_key("poll_windows")
        );

        let before = text();
        for change in [
            ("max_poll_unchecked", "5m"),
            ("max_poll_unchecked", "0"),
            ("max_poll_failures", "0"),
            ("max_poll_failures", "-1"),
            ("max_poll_failures", "many"),
            ("loop_interval", "-1"),
            ("loop_interval", "soon"),
            ("poll_windows", "[]"),
            ("loop_windows", ""),
            // The saved alert threshold must stay above the interval.
            ("poll_interval", "10m"),
            // Falling back to an inherited limit of one is not a request to
            // drop the loop controls.
            ("loop_limit", ""),
        ] {
            assert!(set(&[change]).is_err(), "{change:?}");
            assert_eq!(text(), before, "{change:?}");
        }
        for changes in [
            [("loop_limit", "1"), ("loop_interval", "5m")],
            [("poll_interval", ""), ("max_poll_unchecked", "1h")],
        ] {
            assert!(set(&changes).is_err(), "{changes:?}");
            assert_eq!(text(), before, "{changes:?}");
        }

        set(&[("loop_interval", "0"), ("max_poll_failures", "")]).unwrap();
        assert!(text().contains("loop_interval = \"0s\""));
        assert!(!text().contains("max_poll_failures"));
        assert_eq!(task().loop_interval_secs, 0);

        set(&[("loop_interval", "5m"), ("max_poll_failures", "2")]).unwrap();
        set(&[("loop_limit", "1")]).unwrap();
        let saved = task();
        assert!(LOOP_CONTROLS.iter().all(|field| !text().contains(field)));
        assert_eq!(saved.loop_interval_secs, 0);
        assert!(saved.loop_windows.is_none() && saved.poll_windows.is_some());
        assert_eq!(saved.max_poll_failures, Some(2));

        set(&[("poll_interval", "")]).unwrap();
        let saved = task();
        assert!(POLL_OPTIONS.iter().all(|field| !text().contains(field)));
        assert!(saved.has_schedule() && saved.poll_interval_secs.is_none());
        assert!(saved.poll_windows.is_none());
    }

    #[test]
    fn timing_edit_that_ends_polling_drops_the_poll_options_with_it() {
        let dir = dir();
        let path = base_file(dir.path());
        let file = task_file_at(
            dir.path(),
            "team.toml",
            &task_text(
                "b",
                &format!(
                    "probe=['check']\npoll_interval='5m'\npoll_windows={WINDOWS}\n\
                     max_poll_unchecked='1h'\nmax_poll_failures=3\n"
                ),
            ),
        );
        let task = &load(&path).unwrap().tasks["b"];
        let (rrule, dtstart) = (Some(task.rrule.as_str()), Some(task.dtstart.as_str()));
        let original = std::fs::read_to_string(&file).unwrap();
        assert!(preview_task_timing(&path, task, rrule, dtstart, Some("1h")).is_err());
        let (kept, _) = preview_task_timing(&path, task, rrule, dtstart, Some("10m")).unwrap();
        assert_eq!(kept.max_poll_failures, Some(3));
        assert!(kept.poll_windows.is_some());

        let (proposed, target) = preview_task_timing(&path, task, rrule, dtstart, None).unwrap();
        assert!(proposed.poll_interval_secs.is_none() && proposed.poll_windows.is_none());
        assert_eq!(
            (proposed.max_poll_unchecked_secs, proposed.max_poll_failures),
            (None, None)
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), original);

        // A later edit to an option that would be cleared invalidates the review.
        set_value(&path, "task", Some("b"), "max_poll_failures", "4").unwrap();
        let error = set_task_timing(&path, &target, task, rrule, dtstart, None).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<CommandError>().map(|error| error.code),
            Some(ErrorCode::StateChanged)
        ));
        std::fs::write(&file, &original).unwrap();
        set_value(&path, "task", Some("b"), "poll_interval", "2m").unwrap();
        let error = set_task_timing(&path, &target, task, rrule, dtstart, None).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<CommandError>().map(|error| error.code),
            Some(ErrorCode::StateChanged)
        ));
        std::fs::write(&file, &original).unwrap();
        set_task_timing(&path, &target, task, rrule, dtstart, None).unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(!text.contains("poll_"));
        assert!(load(&path).unwrap().tasks["b"].has_schedule());
    }

    #[test]
    fn add_polling_task_preserves_each_detector_as_one_shell_command() {
        let dir = dir();
        let path = base_file(dir.path());
        let fields = BTreeMap::from([
            ("prompt".into(), "p".into()),
            ("poll_interval".into(), "3m".into()),
            ("probe".into(), "test -f 'two words'".into()),
            ("preflight".into(), "run --arg \"$value\"".into()),
        ]);
        add_task(&path, "new", &fields, None).unwrap();
        let task = &load(&path).unwrap().tasks["new"];
        assert_eq!(task.probe, ["test -f 'two words'"]);
        assert_eq!(task.preflight, ["run --arg \"$value\""]);
        assert_eq!(task.poll_interval_secs, Some(180));
        assert!(!task.has_schedule());
        assert!(set_value(&path, "task", Some("new"), "probe", "replacement").is_err());
    }

    #[test]
    fn add_and_remove_task_roundtrip() {
        let dir = dir();
        let path = base_file(dir.path());

        let mut fields = BTreeMap::new();
        fields.insert("prompt".to_string(), "ship it".to_string());
        fields.insert("rrule".to_string(), "FREQ=WEEKLY;INTERVAL=2".to_string());
        fields.insert("dtstart".to_string(), "2025-03-01T09:30:00".to_string());
        fields.insert("description".to_string(), "weekly thing".to_string());
        fields.insert("enabled".to_string(), "true".to_string());
        fields.insert("timezone".to_string(), "UTC".to_string());
        add_task(&path, "new-task", &fields, None).unwrap();

        let c = load(&path).unwrap();
        let t = &c.tasks["new-task"];
        assert_eq!(t.description, "weekly thing");
        assert!(t.enabled);
        assert_eq!(t.timezone, "UTC");
        assert_eq!(
            t.repo,
            PathBuf::from(format!("{}/src/example", std::env::var("HOME").unwrap()))
        );
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("[tasks.new-task]")
        );

        // Missing required / duplicate / unknown field.
        let mut bad = BTreeMap::new();
        bad.insert("rrule".to_string(), "FREQ=DAILY".to_string());
        assert!(add_task(&path, "b", &bad, None).is_err());
        assert!(add_task(&path, "new-task", &fields, None).is_err());
        let mut extra = fields.clone();
        extra.insert("argv".to_string(), "--yolo".to_string());
        assert!(add_task(&path, "c", &extra, None).is_err());
        assert!(add_task(&path, "bad id!", &fields, None).is_err());

        remove_task(&path, "new-task").unwrap();
        assert!(!load(&path).unwrap().tasks.contains_key("new-task"));
        assert!(remove_task(&path, "new-task").is_err());
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("# trailing")
        );
    }

    #[test]
    fn edits_follow_symlink_to_real_file() {
        let dir = dir();
        let real = base_file(dir.path());
        let link = dir.path().join("link.toml");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        set_value(&link, "settings", None, "tern_session", "ops").unwrap();

        // The symlink is still a symlink; the target holds the change.
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        let c = load(&link).unwrap();
        assert_eq!(c.settings.tern_session, "ops");
    }

    #[test]
    fn atomic_write_preserves_mode_and_leaves_no_tempfiles() {
        let dir = dir();
        let path = base_file(dir.path());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();

        set_value(&path, "settings", None, "max_concurrent", "9").unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn reload_picks_up_external_changes() {
        // Simulates the daemon pattern: load, external edit, load again.
        let dir = dir();
        let path = base_file(dir.path());
        let first = load(&path).unwrap();
        set_value(&path, "task", Some("a"), "rrule", "FREQ=DAILY;INTERVAL=3").unwrap();
        let second = load(&path).unwrap();
        assert_eq!(first.tasks["a"].rrule, "FREQ=DAILY");
        assert_eq!(second.tasks["a"].rrule, "FREQ=DAILY;INTERVAL=3");
    }

    #[test]
    fn reschedule_is_opt_in_and_bounds_layer_like_defaults() {
        let dir = dir();
        let path = base_file(dir.path());
        task_file_at(
            dir.path(),
            "deps.toml",
            r#"
[defaults]
reschedule = true
reschedule_max = "2d"

[tasks.b]
prompt = "Update b."
rrule = "FREQ=DAILY"
dtstart = "2025-01-01T08:00:00"

[tasks.c]
prompt = "Update c."
reschedule_min = 1800
rrule = "FREQ=DAILY"
dtstart = "2025-01-01T09:00:00"

[tasks.d]
prompt = "Update d."
reschedule = false
rrule = "FREQ=DAILY"
dtstart = "2025-01-01T10:00:00"
"#,
        );
        let config = load(&path).unwrap();
        assert_eq!(config.tasks["a"].reschedule, None, "off unless enabled");
        assert_eq!(
            config.tasks["b"].reschedule,
            Some(Reschedule {
                min_secs: RESCHEDULE_MIN_SECS,
                max_secs: 2 * 24 * 3600
            })
        );
        assert_eq!(
            config.tasks["c"].reschedule.map(|bounds| bounds.min_secs),
            Some(1800)
        );
        assert_eq!(config.tasks["d"].reschedule, None);

        set_value(&path, "task", Some("a"), "reschedule", "true").unwrap();
        set_value(&path, "task", Some("a"), "reschedule_min", "3d").unwrap();
        assert_eq!(
            load(&path).unwrap().tasks["a"].reschedule,
            Some(Reschedule {
                min_secs: 3 * 24 * 3600,
                max_secs: RESCHEDULE_MAX_SECS
            })
        );
        let error = set_value(&path, "task", Some("a"), "reschedule_min", "8d").unwrap_err();
        assert!(
            format!("{error:#}")
                .contains("reschedule_min (8days) must not exceed reschedule_max (7days)"),
            "{error:#}"
        );
    }

    fn task_file_at(dir: &Path, name: &str, text: &str) -> PathBuf {
        let tasks = dir.join(TASKS_DIR);
        std::fs::create_dir_all(&tasks).unwrap();
        let file = tasks.join(name);
        std::fs::write(&file, text).unwrap();
        file
    }

    #[test]
    fn task_files_wrap_prompts_and_layer_defaults() {
        let dir = dir();
        let path = base_file(dir.path());
        let deps = task_file_at(
            dir.path(),
            "deps.toml",
            r#"
[defaults]
timeout = "3h"
base_branch = "staging"
preflight = ["pnpm exec portless doctor"]
advisor_model = "anthropic/claude-opus-5-5:high"
fallback_chains = { default = ["p/first:high", "p/second"] }

[prompt]
header = """
Shared rules."""
footer = """
Shared report.
"""

[tasks.b]
prompt = """
Update b."""
rrule = "FREQ=DAILY"
dtstart = "2025-01-01T08:00:00"

[tasks.c]
prompt = "Update c."
timeout = "10m"
preflight = []
advisor_model = "openai-codex/gpt-6.2-astra"
fallback_chains = { advisor = [] }
rrule = "FREQ=DAILY"
dtstart = "2025-01-01T09:00:00"
"#,
        );
        task_file_at(dir.path(), "notes.txt", "not toml");
        task_file_at(dir.path(), ".hidden.toml", "garbage = [");

        let config = load(&path).unwrap();
        assert_eq!(
            config.tasks["a"].prompt, "do a",
            "main tasks are not wrapped"
        );
        assert_eq!(config.tasks["a"].timeout_secs, 7200);
        let b = &config.tasks["b"];
        assert_eq!(b.prompt, "Shared rules.\n\nUpdate b.\n\nShared report.");
        assert_eq!(b.timeout_secs, 3 * 3600, "file defaults beat main defaults");
        assert_eq!(b.base_branch, "staging");
        assert!(
            b.repo.ends_with("src/example"),
            "unset file defaults inherit main ones"
        );
        assert_eq!(
            config.tasks["c"].timeout_secs, 600,
            "task beats file defaults"
        );
        assert_eq!(b.preflight, ["pnpm exec portless doctor"]);
        assert!(
            config.tasks["c"].preflight.is_empty(),
            "a task replaces inherited preflight"
        );
        assert!(config.tasks["a"].preflight.is_empty());
        assert_eq!(
            b.advisor_model.as_deref(),
            Some("anthropic/claude-opus-5-5:high")
        );
        assert_eq!(
            config.tasks["c"].advisor_model.as_deref(),
            Some("openai-codex/gpt-6.2-astra"),
            "a task overrides the inherited advisor model"
        );
        assert_eq!(config.tasks["a"].advisor_model, None);
        assert_eq!(config.tasks["a"].fallback_chains, None);
        assert_eq!(
            b.fallback_chains.as_ref().unwrap()["default"],
            ["p/first:high", "p/second"]
        );
        assert_eq!(
            config.tasks["c"].fallback_chains,
            Some(BTreeMap::from([("advisor".into(), vec![])]))
        );
        assert_eq!(config.sources["a"], path);
        assert_eq!(config.sources["b"], deps);
    }

    #[test]
    fn loop_limits_inherit_and_only_explicit_unlimited_removes_the_cap() {
        let dir = dir();
        let path = base_file(dir.path());
        let limit =
            |id: &str| serde_json::to_value(load(&path).unwrap().tasks[id].loop_limit).unwrap();
        assert_eq!(limit("a"), 1);
        set_value(&path, "defaults", None, "loop_limit", "3").unwrap();
        task_file_at(
            dir.path(),
            "loop.toml",
            r#"
[defaults]
loop_limit = "unlimited"
[tasks.review]
prompt = "Review"
rrule = "FREQ=DAILY"
dtstart = "2025-01-01T08:00:00"
loop_limit = 1
"#,
        );
        assert_eq!(limit("a"), 3);
        assert_eq!(limit("review"), 1);
        set_value(&path, "task", Some("review"), "loop_limit", "").unwrap();
        assert_eq!(limit("review"), "unlimited");
        let original = std::fs::read_to_string(&path).unwrap();
        for bad in ["0", "-1", "1.5", "4294967296", "forever"] {
            assert!(set_value(&path, "task", Some("a"), "loop_limit", bad).is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        }
        for bad in ["0", "-1", "1.5", "4294967296", "'3'", "'forever'", "true"] {
            assert!(
                parse(&format!("[defaults]\nloop_limit = {bad}")).is_err(),
                "{bad}"
            );
            std::fs::write(&path, format!("{original}\nloop_limit = {bad}")).unwrap();
            let (config, errors) = load_for_scheduler(&path).unwrap();
            assert!(
                errors.contains_key("a") && config.tasks.contains_key("review"),
                "{bad}"
            );
        }
    }

    #[test]
    fn advisor_overrides_inherit_per_field_and_clear_back_to_omp() {
        let dir = dir();
        let path = base_file(dir.path());
        set_value(&path, "defaults", None, "advisor_enabled", "true").unwrap();
        set_value(&path, "defaults", None, "advisor_review_interval", "5").unwrap();
        task_file_at(
            dir.path(),
            "reviews.toml",
            r#"
[defaults]
advisor_review_mode = "turn"
advisor_review_interval = 3
advisor_sync_backlog = "strict"

[tasks.review]
prompt = "Review"
rrule = "FREQ=DAILY"
dtstart = "2025-01-01T08:00:00"
advisor_enabled = false
advisor_sync_backlog = "off"
"#,
        );
        let config = load(&path).unwrap();
        let task = &config.tasks["review"];
        assert_eq!(task.advisor_enabled, Some(false));
        assert_eq!(task.advisor_review_mode, Some(AdvisorReviewMode::Turn));
        assert_eq!(task.advisor_review_interval, Some(3));
        assert_eq!(task.advisor_sync_backlog, Some(AdvisorSyncBacklog::Off));
        assert_eq!(config.tasks["a"].advisor_review_interval, Some(5));
        assert_eq!(config.tasks["a"].advisor_review_mode, None);

        set_values(
            &path,
            "task",
            Some("review"),
            &[("advisor_enabled", ""), ("advisor_sync_backlog", "")],
        )
        .unwrap();
        let config = load(&path).unwrap();
        let task = &config.tasks["review"];
        assert_eq!(task.advisor_enabled, Some(true));
        assert_eq!(task.advisor_sync_backlog, Some(AdvisorSyncBacklog::Strict));
        set_value(&path, "defaults", None, "advisor_enabled", "").unwrap();
        assert_eq!(load(&path).unwrap().tasks["review"].advisor_enabled, None);
    }

    #[test]
    fn invalid_advisor_values_reject_unused_defaults_but_isolate_bad_tasks() {
        let dir = dir();
        let path = base_file(dir.path());
        let valid = std::fs::read_to_string(&path).unwrap();
        for bad in [
            "advisor_enabled = 'false'",
            "advisor_review_mode = 'session'",
            "advisor_review_interval = 0",
            "advisor_review_interval = -1",
            "advisor_review_interval = 1.5",
            "advisor_review_interval = 9007199254740992",
            "advisor_sync_backlog = '2'",
        ] {
            assert!(parse(&format!("[defaults]\n{bad}")).is_err(), "{bad}");
            std::fs::write(&path, format!("{valid}\n{bad}")).unwrap();
            let (config, errors) = load_for_scheduler(&path).unwrap();
            assert!(!config.tasks.contains_key("a"), "{bad}");
            assert!(errors.contains_key("a"), "{bad}");
        }
        for backlog in ["1", "3", "5"] {
            let input = format!(
                "{valid}\nadvisor_review_interval = 9007199254740991\nadvisor_sync_backlog = '{backlog}'"
            );
            let config = parse(&input).unwrap();
            assert_eq!(
                config.tasks["a"].advisor_review_interval,
                Some(9_007_199_254_740_991)
            );
        }
    }

    #[test]
    fn task_keys_are_unique_across_files() {
        let dir = dir();
        let path = base_file(dir.path());
        let task =
            "[tasks.a]\nprompt = 'p'\nrrule = 'FREQ=DAILY'\ndtstart = '2025-01-01T00:00:00'\n";
        task_file_at(dir.path(), "dup.toml", task);
        let error = format!("{:#}", load(&path).unwrap_err());
        assert!(error.contains("task 'a' is defined in both"), "{error}");
    }

    #[test]
    fn edits_target_the_file_that_defines_the_task() {
        let dir = dir();
        let path = base_file(dir.path());
        let main_before = std::fs::read_to_string(&path).unwrap();
        let mut fields = BTreeMap::new();
        fields.insert("prompt".to_string(), "Update d.".to_string());
        fields.insert("rrule".to_string(), "FREQ=DAILY".to_string());
        fields.insert("dtstart".to_string(), "2025-01-01T08:00:00".to_string());

        add_task(&path, "d", &fields, Some("deps")).unwrap();
        let deps = tasks_dir(&path).join("deps.toml");
        assert_eq!(task_file(&path, "d").unwrap(), deps);
        set_value(&path, "task", Some("d"), "enabled", "true").unwrap();
        assert!(
            std::fs::read_to_string(&deps)
                .unwrap()
                .contains("enabled = true")
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), main_before);
        assert!(load(&path).unwrap().tasks["d"].enabled);

        // A key used in another file is rejected, and a failed add into a new
        // file leaves no empty file behind.
        assert!(add_task(&path, "a", &fields, Some("other")).is_err());
        assert!(!tasks_dir(&path).join("other.toml").exists());
        assert!(add_task(&path, "d", &fields, None).is_err());
        assert!(add_task(&path, "e", &fields, Some("../escape")).is_err());

        // Main edits are validated with the task files: d needs a repo.
        std::fs::write(
            &path,
            main_before.replace("repo = \"~/src/example\"   # keep me\n", ""),
        )
        .unwrap();
        assert!(load(&path).is_err());
        assert!(set_value(&path, "settings", None, "max_concurrent", "3").is_err());

        std::fs::write(&path, &main_before).unwrap();
        remove_task(&path, "d").unwrap();
        assert!(
            !std::fs::read_to_string(&deps)
                .unwrap()
                .contains("[tasks.d]")
        );
        assert!(!load(&path).unwrap().tasks.contains_key("d"));
    }

    #[test]
    fn stamp_changes_when_a_task_or_snippet_file_appears() {
        let dir = dir();
        let path = base_file(dir.path());
        let before = stamp(&path).unwrap();
        assert!(before.is_some());
        task_file_at(dir.path(), "new.toml", "");
        let with_task = stamp(&path).unwrap();
        assert_ne!(with_task, before);
        snippet_at(dir.path(), "rules.md", "Rules.");
        assert_ne!(stamp(&path).unwrap(), with_task);
        assert!(stamp(&dir.path().join("missing.toml")).unwrap().is_none());
    }

    fn snippet_at(dir: &Path, name: &str, text: &str) {
        let snippets = dir.join(SNIPPETS_DIR);
        std::fs::create_dir_all(&snippets).unwrap();
        std::fs::write(snippets.join(name), text).unwrap();
    }

    #[test]
    fn include_lines_expand_snippets_in_prompts_headers_and_footers() {
        let dir = dir();
        let path = base_file(dir.path());
        snippet_at(
            dir.path(),
            "rules.md",
            "\nShared rule 1.\nShared rule 2.\n\n",
        );
        snippet_at(dir.path(), "report.md", "Report.");
        task_file_at(
            dir.path(),
            "deps.toml",
            r#"
[prompt]
header = """
{{include rules}}"""
footer = "  {{include  report }}  "

[tasks.b]
prompt = """
Step 1.
{{include rules}}
Step 2. Keep ${{ secrets.X }} as is."""
rrule = "FREQ=DAILY"
dtstart = "2025-01-01T08:00:00"
"#,
        );
        let config = load(&path).unwrap();
        assert_eq!(
            config.tasks["b"].prompt,
            "Shared rule 1.\nShared rule 2.\n\nStep 1.\nShared rule 1.\nShared rule 2.\n\
             Step 2. Keep ${{ secrets.X }} as is.\n\nReport."
        );
    }

    #[test]
    fn dangling_snippet_link_is_absent_until_referenced_and_reloads_when_restored() {
        let dir = dir();
        let path = base_file(dir.path());
        let target = dir.path().join("shared-rules.md");
        std::fs::write(&target, "Rules.").unwrap();
        let snippets = dir.path().join(SNIPPETS_DIR);
        std::fs::create_dir_all(&snippets).unwrap();
        std::os::unix::fs::symlink(&target, snippets.join("rules.md")).unwrap();
        std::fs::remove_file(&target).unwrap();

        stamp(&path).expect("an unreferenced dangling link must not fail the stamp");
        assert!(snippet_files(&path).unwrap().is_empty());
        load(&path).expect("an unreferenced dangling link is not a config error");

        task_file_at(
            dir.path(),
            "deps.toml",
            "[tasks.b]\nprompt = '{{include rules}}'\nrrule = 'FREQ=DAILY'\ndtstart = '2025-01-01T08:00:00'\n",
        );
        let dangling = stamp(&path).unwrap();
        let error = format!("{:#}", load(&path).unwrap_err());
        assert!(error.contains("snippet 'rules'"), "{error}");

        std::fs::write(&target, "Rules.").unwrap();
        assert_ne!(
            stamp(&path).unwrap(),
            dangling,
            "restoring the target triggers a reload"
        );
        assert_eq!(load(&path).unwrap().tasks["b"].prompt, "Rules.");
    }

    #[test]
    fn broken_includes_fail_the_whole_config() {
        let cases = [
            ("missing snippet", "{{include absent}}", "snippet 'absent'"),
            (
                "inline include",
                "Read {{include rules}} first.",
                "line of its own",
            ),
            ("bad name", "{{include ../rules}}", "line of its own"),
            ("no name", "{{include}}", "line of its own"),
            (
                "nested include",
                "{{include nested}}",
                "cannot include other snippets",
            ),
            ("empty snippet", "{{include blank}}", "is empty"),
        ];
        for (name, line, expected) in cases {
            let dir = dir();
            let path = base_file(dir.path());
            snippet_at(dir.path(), "rules.md", "Rules.");
            snippet_at(dir.path(), "nested.md", "{{include rules}}");
            snippet_at(dir.path(), "blank.md", "\n  \n");
            task_file_at(
                dir.path(),
                "deps.toml",
                &format!(
                    "[tasks.b]\nprompt = '{line}'\nrrule = 'FREQ=DAILY'\ndtstart = '2025-01-01T08:00:00'\n"
                ),
            );
            let error = format!("{:#}", load(&path).unwrap_err());
            assert!(error.contains(expected), "{name}: {error}");
            assert!(error.contains("task 'b'"), "{name}: {error}");
        }
    }

    #[test]
    fn usage_table_fills_defaults_and_rejects_mistakes() {
        let base = "[defaults]\nrepo = '~/src/example'\nbase_branch = 'main'\nusage_defer = false\n\
                    [tasks.a]\nprompt = 'p'\nrrule = 'FREQ=DAILY'\ndtstart = '2025-01-01T00:00:00'\n\
                    [tasks.b]\nprompt = 'p'\nusage_defer = true\nrrule = 'FREQ=DAILY'\ndtstart = '2025-01-01T00:00:00'\n";
        let config = parse(&format!(
            "{base}[usage]\nadvisor_provider = 'openai-codex'\n\
             [usage.windows.\"anthropic/5h\"]\ndefer_below = 15\npull_within = '2h'\npull_min_remaining = 30\npull_floor = 50\n"
        ))
        .unwrap();
        let usage = config.settings.usage.unwrap();
        assert_eq!(usage.command, ["omp", "usage", "--json"]);
        assert_eq!(usage.refresh_secs, 300);
        assert_eq!(usage.defer_margin_secs, 300);
        assert_eq!(usage.pull_lookahead_secs, 5 * 3600);
        assert_eq!(usage.advisor_provider.as_deref(), Some("openai-codex"));
        let window = &usage.windows["anthropic/5h"];
        assert_eq!(window.defer_below, Some(15.0));
        assert_eq!(window.pull_floor, Some(50.0));
        assert_eq!(
            window.pull,
            Some(Pull {
                within_secs: 7200,
                min_remaining: 30.0
            })
        );
        assert!(!config.tasks["a"].usage_defer, "inherited from [defaults]");
        assert!(
            config.tasks["b"].usage_defer,
            "the task overrides [defaults]"
        );
        assert!(parse(base).unwrap().settings.usage.is_none());

        let window = "[usage.windows.\"anthropic/5h\"]\ndefer_below = 15\n";
        for (bad, expected) in [
            (
                "[usage.windows.\"anthropic\"]\ndefer_below = 15\n".to_string(),
                "<provider>/<window>",
            ),
            (
                "[usage.windows.\"anthropic/5h\"]\ndefer_below = 150\n".into(),
                "percent from 0 to 100",
            ),
            (
                "[usage.windows.\"anthropic/5h\"]\npull_within = '2h'\n".into(),
                "together",
            ),
            (
                "[usage.windows.\"anthropic/5h\"]\n".into(),
                "set defer_below",
            ),
            ("[usage]\n".into(), "at least one window"),
            (
                format!("[usage]\nrefresh = '10s'\n{window}"),
                "at least 60s",
            ),
            (
                format!("[usage]\ncommand = []\n{window}"),
                "start with a program",
            ),
            (
                format!("[usage]\nadvisor_provider = 'a/b'\n{window}"),
                "without '/'",
            ),
            (format!("[usage]\nrefesh = '5m'\n{window}"), "unknown field"),
        ] {
            let error = format!("{:#}", parse(&format!("{base}{bad}")).unwrap_err());
            assert!(error.contains(expected), "{bad}: {error}");
        }
    }

    #[test]
    fn pull_is_on_unless_the_task_or_its_defaults_turn_it_off() {
        let task = |id: &str, pull: &str| {
            format!(
                "[tasks.{id}]\nprompt = 'p'\n{pull}rrule = 'FREQ=DAILY'\ndtstart = '2025-01-01T00:00:00'\n"
            )
        };
        let defaults = "[defaults]\nrepo = '~/src/example'\nbase_branch = 'main'\n";
        let config = parse(&format!(
            "{defaults}{}{}",
            task("a", ""),
            task("b", "pull = false\n")
        ))
        .unwrap();
        assert!(config.tasks["a"].pull, "omitted means on");
        assert!(!config.tasks["b"].pull);

        let dir = dir();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            format!(
                "{defaults}pull = false\n{}{}",
                task("a", ""),
                task("b", "pull = true\n")
            ),
        )
        .unwrap();
        task_file_at(
            dir.path(),
            "deps.toml",
            &format!(
                "[defaults]\npull = true\n{}{}",
                task("c", ""),
                task("d", "pull = false\n")
            ),
        );
        let config = load(&path).unwrap();
        assert!(!config.tasks["a"].pull, "inherited from [defaults]");
        assert!(config.tasks["b"].pull, "the task overrides [defaults]");
        assert!(config.tasks["c"].pull, "file defaults beat main defaults");
        assert!(
            !config.tasks["d"].pull,
            "the task overrides its file's defaults"
        );
    }

    #[test]
    fn usage_belongs_to_the_main_file_only() {
        let dir = dir();
        let path = base_file(dir.path());
        task_file_at(
            dir.path(),
            "deps.toml",
            "[usage.windows.\"anthropic/5h\"]\ndefer_below = 15\n",
        );
        let error = format!("{:#}", load(&path).unwrap_err());
        assert!(error.contains("unknown field `usage`"), "{error}");
    }

    const RESOURCE_LIMITS: &str = "[settings.resource_limits]\nbrowser = 1\ndb = 2\n";
    const TASK_DEFAULTS: &str = "[defaults]\nrepo = '~/src/example'\nbase_branch = 'main'\n";

    /// A `[tasks.<id>]` table with the required fields and the `extra` lines.
    fn task_text(id: &str, extra: &str) -> String {
        format!(
            "[tasks.{id}]\nprompt = 'p'\n{extra}rrule = 'FREQ=DAILY'\ndtstart = '2025-01-01T00:00:00'\n"
        )
    }

    #[test]
    fn resource_limits_take_task_key_names_and_positive_integers() {
        let valid = "[settings.resource_limits]\nbrowser = 1\n'db.main_2' = 30\n";
        let limits = parse(valid).unwrap().settings.resource_limits;
        assert_eq!(limits["browser"], 1);
        assert_eq!(limits["db.main_2"], 30);

        for (bad, expected) in [
            ("browser = 0", "browser must be >= 1, got 0"),
            ("browser = -1", "browser must be >= 1, got -1"),
            ("browser = 1.5", "invalid type"),
            ("browser = '1'", "invalid type"),
            ("'' = 1", "name '' is invalid"),
            ("'two words' = 1", "name 'two words' is invalid"),
            ("browser = 1\nbrowser = 2", "duplicate key"),
        ] {
            let text = format!("[settings.resource_limits]\n{bad}\n");
            let error = format!("{:#}", parse(&text).unwrap_err());
            assert!(error.contains(expected), "{bad}: {error}");
        }
    }

    #[test]
    fn task_resources_need_a_limit_and_are_listed_once() {
        let base = format!("{RESOURCE_LIMITS}{TASK_DEFAULTS}");
        let config = parse(&format!(
            "{base}{}{}",
            task_text("a", ""),
            task_text("b", "resources = ['db', 'browser']\n")
        ))
        .unwrap();
        assert!(config.tasks["a"].resources.is_empty(), "none unless set");
        assert!(!config.tasks["a"].auto_clear_merged_pr, "off unless set");
        assert_eq!(config.tasks["b"].resources, ["db", "browser"]);

        for (bad, expected) in [
            (
                "resources = ['gpu']\n",
                "task 'a': resource 'gpu' is not defined",
            ),
            (
                "resources = ['db', 'browser', 'db']\n",
                "task 'a': resource 'db' is listed more than once",
            ),
            ("resources = ['']\n", "resource '' is not defined"),
            ("resources = 'db'\n", "invalid type"),
        ] {
            let text = format!("{base}{}", task_text("a", bad));
            let error = format!("{:#}", parse(&text).unwrap_err());
            assert!(error.contains(expected), "{bad}: {error}");
        }
        // Only a limit defines a name.
        let unlimited = task_text("a", "resources = ['db']\n");
        assert!(parse(&format!("{TASK_DEFAULTS}{unlimited}")).is_err());
    }

    #[test]
    fn resources_and_auto_clear_layer_like_other_defaults() {
        let dir = dir();
        let path = dir.path().join("config.toml");
        let defaults = "resources = ['db']\nauto_clear_merged_pr = true\nfollow_up = true\n";
        std::fs::write(
            &path,
            format!(
                "{RESOURCE_LIMITS}{TASK_DEFAULTS}{defaults}{}{}",
                task_text("a", ""),
                task_text(
                    "b",
                    "resources = []\nauto_clear_merged_pr = false\nfollow_up = false\n"
                )
            ),
        )
        .unwrap();
        let deps = task_file_at(
            dir.path(),
            "deps.toml",
            &format!(
                "[defaults]\nresources = ['browser']\n{}{}",
                task_text("c", ""),
                task_text("d", "resources = ['browser', 'db']\n")
            ),
        );
        let tasks = load(&path).unwrap().tasks;
        assert_eq!(tasks["a"].resources, ["db"], "inherited");
        assert!(tasks["a"].auto_clear_merged_pr, "inherited");
        assert!(tasks["a"].follow_up);
        assert!(!tasks["b"].follow_up);
        assert!(tasks["b"].resources.is_empty(), "[] opts out");
        assert!(!tasks["b"].auto_clear_merged_pr, "the task wins");
        assert_eq!(tasks["c"].resources, ["browser"], "its file's list");
        assert!(tasks["c"].auto_clear_merged_pr, "main defaults remain");
        assert_eq!(tasks["d"].resources, ["browser", "db"]);

        // A list in [defaults] is checked even when no task inherits it.
        std::fs::write(&deps, "[defaults]\nresources = ['gpu']\n").unwrap();
        let error = format!("{:#}", load(&path).unwrap_err());
        assert!(error.contains("deps.toml"), "{error}");
        assert!(error.contains("defaults: resource 'gpu'"), "{error}");
    }

    #[test]
    fn sources_inherit_through_task_files_and_can_be_cleared() {
        let dir = dir();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, format!("{TASK_DEFAULTS}sources = ['.env']\n")).unwrap();
        task_file_at(dir.path(), "inherit.toml", &task_text("inherited", ""));
        task_file_at(
            dir.path(),
            "override.toml",
            &format!(
                "[defaults]\nsources = ['config/**/*.env']\n{}{}",
                task_text("file", ""),
                task_text("task", "sources = ['.env.local']\n")
            ),
        );
        task_file_at(
            dir.path(),
            "clear.toml",
            &format!("[defaults]\nsources = []\n{}", task_text("clear", "")),
        );

        let tasks = load(&path).unwrap().tasks;
        assert_eq!(tasks["inherited"].sources, [".env"]);
        assert_eq!(tasks["file"].sources, ["config/**/*.env"]);
        assert_eq!(tasks["task"].sources, [".env.local"]);
        assert!(tasks["clear"].sources.is_empty());
    }

    #[test]
    fn sources_reject_invalid_and_nonrelative_patterns_in_every_scope() {
        for pattern in [
            "''",
            "' '",
            "'/tmp/env'",
            "'~/env'",
            "'C:/env'",
            "'./env'",
            "'config/../env'",
            "'config//env'",
            r"'config\env'",
            "'config/['",
        ] {
            let sources = format!("sources = [{pattern}]\n");
            let error = format!(
                "{:#}",
                parse(&format!("{TASK_DEFAULTS}{sources}")).unwrap_err()
            );
            assert!(error.contains("defaults: sources"), "{pattern}: {error}");
            let error = format!(
                "{:#}",
                parse(&format!("{TASK_DEFAULTS}{}", task_text("a", &sources))).unwrap_err()
            );
            assert!(error.contains("task 'a': sources"), "{pattern}: {error}");
        }
    }

    #[test]
    fn resource_settings_are_file_only_and_survive_cli_edits() {
        let dir = dir();
        let path = dir.path().join("config.toml");
        let text = format!(
            "[settings]\nmax_concurrent = 2\n\n{RESOURCE_LIMITS}{TASK_DEFAULTS}{}",
            task_text("a", "resources = ['browser'] # one profile\n")
        );
        std::fs::write(&path, &text).unwrap();
        assert!(set_value(&path, "settings", None, "resource_limits", "2").is_err());
        assert!(set_value(&path, "task", Some("a"), "resources", "db").is_err());
        assert!(set_value(&path, "defaults", None, "auto_clear_merged_pr", "true").is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);

        set_value(&path, "settings", None, "max_concurrent", "4").unwrap();
        set_value(&path, "task", Some("a"), "enabled", "true").unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(after.contains("resources = ['browser'] # one profile"));
        let config = load(&path).unwrap();
        assert_eq!(config.settings.max_concurrent, 4);
        assert_eq!(config.settings.resource_limits["db"], 2);
        assert_eq!(config.tasks["a"].resources, ["browser"]);
    }

    #[test]
    fn a_task_names_workers_only_when_its_checks_can_finish_here() {
        let limits = "[settings.resource_limits]\ndb = 1\n";
        let load = |extra: &str| {
            let text = format!("{limits}{TASK_DEFAULTS}{}", task_text("a", extra));
            parse(&text).map(|config| config.tasks["a"].workers.clone())
        };
        let named = "workers = ['studio', 'mini']\n";
        assert_eq!(load(named).unwrap(), ["studio", "mini"]);
        assert!(load("").unwrap().is_empty());
        assert!(load(&format!("{named}probe = ['true']\nresources = ['db']\n")).is_ok());
        assert!(load(&format!("{named}preflight = ['true']\n")).is_ok());
        for refused in [
            "workers = ['Studio']\n".to_owned(),
            "workers = ['studio', 'studio']\n".to_owned(),
            format!("{named}sources = ['src/**']\n"),
            format!("{named}worktree_preflight = ['true']\n"),
            format!("{named}preflight = ['true']\nresources = ['db']\n"),
        ] {
            assert!(load(&refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn reclaim_checks_are_inherited_and_never_blank() {
        let load = |defaults: &str, extra: &str| {
            let text = format!("{TASK_DEFAULTS}{defaults}{}", task_text("a", extra));
            parse(&text).map(|config| config.tasks["a"].reclaim_checks.clone())
        };
        let shared = "reclaim_checks = ['published']\n";
        assert_eq!(load(shared, "").unwrap(), ["published"]);
        assert!(load(shared, "reclaim_checks = []\n").unwrap().is_empty());
        assert!(load("", "reclaim_checks = [' ']\n").is_err());
    }

    #[test]
    fn a_worker_needs_an_id_and_a_destination_that_is_one_word() {
        let load = |text: &str| parse(text).map(|config| config.settings);
        let settings =
            load("[settings]\nworker_id = 'studio'\n[worker]\norigin = 'me@mini.example'\n")
                .unwrap();
        let link = settings.worker.unwrap();
        assert!(link.require_ac);
        assert_eq!(link.max_runs, settings.max_concurrent);
        assert!(load("[worker]\norigin = 'mini.example'\n").is_err());
        for bad in [
            "origin = '-oProxyCommand=x'",
            "origin = 'mini example'",
            "origin = 'mini.example'\nbinary = 'bin/reveil'",
            "origin = 'mini.example'\nbinary = '/bin/x; y'",
            "origin = 'mini.example'\nmax_runs = 0",
        ] {
            let text = format!("[settings]\nworker_id = 'studio'\n[worker]\n{bad}\n");
            assert!(load(&text).is_err(), "{bad}");
        }
        assert_eq!(load("").unwrap().delegation.grace_secs, 3600);
        assert_eq!(
            load("[delegation]\ngrace = '90m'\nshared_locks = ['merge']\n")
                .unwrap()
                .delegation
                .grace_secs,
            5400
        );
        assert!(load("[delegation]\ngrace = '10s'\n").is_err());
        let placement = |text: &str| load(text).map(|settings| settings.delegation.placement);
        assert_eq!(placement("").unwrap(), Placement::Preferred);
        assert_eq!(
            placement("[delegation]\nplacement = 'load'\n").unwrap(),
            Placement::Load
        );
        assert!(placement("[delegation]\nplacement = 'cpu'\n").is_err());
    }

    #[test]
    fn max_preflight_concurrent_defaults_to_two_accepts_zero_and_rejects_negative() {
        let dir = dir();
        let path = dir.path().join("config.toml");
        let text = format!("[settings]\nmax_concurrent = 2\n\n{TASK_DEFAULTS}");
        std::fs::write(&path, &text).unwrap();
        assert_eq!(load(&path).unwrap().settings.max_preflight_concurrent, 2);

        set_value(&path, "settings", None, "max_preflight_concurrent", "0").unwrap();
        assert_eq!(load(&path).unwrap().settings.max_preflight_concurrent, 0);

        set_value(&path, "settings", None, "max_preflight_concurrent", "4").unwrap();
        assert_eq!(load(&path).unwrap().settings.max_preflight_concurrent, 4);

        assert!(set_value(&path, "settings", None, "max_preflight_concurrent", "-1").is_err());
        assert!(
            parse(&format!(
                "[settings]\nmax_preflight_concurrent = -1\n\n{TASK_DEFAULTS}"
            ))
            .is_err()
        );
    }
}
