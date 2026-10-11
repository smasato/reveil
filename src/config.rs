//! TOML configuration: load, validate, and edit the user-wide config file.
//!
//! Layout (one file, no repository-local discovery):
//!
//! ```toml
//! [settings]
//! max_concurrent = 2
//! herdr_session = "default"
//!
//! [defaults]            # inheritable task fields only
//! repo = "~/src/example"          # absolute or ~/-prefixed
//! base_branch = "main"            # required effective (task or defaults)
//! base_remote = "origin"
//! timezone = "Asia/Tokyo"
//! timeout = "2h"
//! # model / "thinking" optional; omission means omp native inheritance
//!
//! [tasks.my-task]
//! description = "display label"
//! prompt = "inline prompt text"   # inline only; no prompt_file
//! enabled = false                 # task-local only; omitted means false
//! rrule = "FREQ=DAILY"
//! dtstart = "2025-01-01T08:00:04" # fixed local anchor, seconds preserved
//! ```
//!
//! `Config` merges shared defaults into each task so consumers always see the
//! effective values. Edits go through `toml_edit` to preserve comments, key
//! order, and quoting; every mutation locks a stable sibling sidecar (`fs2`),
//! opens and re-reads the target under the lock, validates the merged result,
//! then atomically replaces the symlink-resolved target and syncs it.

use chrono::{DateTime, TimeDelta, Utc};
use chrono_tz::Tz;
use eyre::{Context, Result, eyre};
use fs2::FileExt;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use crate::model::{Settings, Task};

/// Loaded configuration with task defaults already merged in.
#[derive(Clone, Debug)]
pub struct Config {
    pub settings: Settings,
    pub tasks: BTreeMap<String, Task>,
}

/// Fields accepted in `[settings]`.
const SETTINGS_FIELDS: &[&str] = &["max_concurrent", "herdr_session"];

/// Fields accepted in `[defaults]` and also overridable per task.
const COMMON_FIELDS: &[&str] = &[
    "repo",
    "base_remote",
    "base_branch",
    "timezone",
    "timeout",
    "model",
    "thinking",
];

/// Fields that exist only inside `[tasks.<id>]` and are never inherited.
const TASK_LOCAL_FIELDS: &[&str] = &["description", "prompt", "enabled", "rrule", "dtstart"];

/// omp `--thinking` accepts exactly these values.
const THINKING_VALUES: &[&str] = &[
    "off", "minimal", "low", "medium", "high", "xhigh", "max", "auto",
];

/// Key order used when materializing a `[tasks.<id>]` table.
const TASK_WRITE_ORDER: &[&str] = &[
    "description",
    "prompt",
    "enabled",
    "repo",
    "base_remote",
    "base_branch",
    "timezone",
    "timeout",
    "model",
    "thinking",
    "rrule",
    "dtstart",
];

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
    #[serde(default)]
    tasks: BTreeMap<String, RawTask>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSettings {
    max_concurrent: Option<i64>,
    herdr_session: Option<String>,
}

/// `timeout` accepts a duration string ("2h") or bare integer seconds.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawTimeout {
    String(String),
    Seconds(i64),
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDefaults {
    repo: Option<String>,
    base_remote: Option<String>,
    base_branch: Option<String>,
    timezone: Option<String>,
    timeout: Option<RawTimeout>,
    model: Option<String>,
    thinking: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTask {
    description: Option<String>,
    prompt: Option<String>,
    enabled: Option<bool>,
    rrule: Option<String>,
    dtstart: Option<String>,
    repo: Option<String>,
    base_remote: Option<String>,
    base_branch: Option<String>,
    timezone: Option<String>,
    timeout: Option<RawTimeout>,
    model: Option<String>,
    thinking: Option<String>,
}

// ---------------------------------------------------------------------------
// Loading / parsing
// ---------------------------------------------------------------------------

/// Read and validate the config file, resolving symlinks first.
pub fn load(path: &Path) -> Result<Config> {
    let target = resolve(path)?;
    let text = std::fs::read_to_string(&target)
        .wrap_err_with(|| format!("read config {}", target.display()))?;
    parse(&text).wrap_err_with(|| format!("invalid config {}", target.display()))
}

/// Parse config text into a merged, validated `Config`.
pub fn parse(text: &str) -> Result<Config> {
    let raw: RawFile = toml::from_str(text).wrap_err("invalid TOML config")?;
    build_config(&raw)
}

fn build_config(raw: &RawFile) -> Result<Config> {
    let settings = build_settings(&raw.settings)?;
    if let Some(timeout) = &raw.defaults.timeout {
        match timeout {
            RawTimeout::String(value) => {
                parse_timeout(value)?;
            }
            RawTimeout::Seconds(seconds) => {
                check_timeout_secs(u64::try_from(*seconds).unwrap_or(0), Utc::now())?;
            }
        }
    }
    let mut tasks = BTreeMap::new();
    for (id, raw_task) in &raw.tasks {
        check_task_id(id)?;
        tasks.insert(id.clone(), build_task(id, raw_task, &raw.defaults)?);
    }
    Ok(Config { settings, tasks })
}

fn build_settings(raw: &RawSettings) -> Result<Settings> {
    let max_concurrent = match raw.max_concurrent {
        None => 2,
        Some(v) if v >= 1 => usize::try_from(v).wrap_err("max_concurrent out of range")?,
        Some(v) => return Err(eyre!("settings.max_concurrent must be >= 1, got {v}")),
    };
    let herdr_session = match &raw.herdr_session {
        None => "default".to_string(),
        Some(s) => check_nonempty("settings.herdr_session", s)?,
    };
    Ok(Settings {
        max_concurrent,
        herdr_session,
    })
}

fn build_task(id: &str, raw: &RawTask, defaults: &RawDefaults) -> Result<Task> {
    let fail = |msg: &str| eyre!("task '{id}': {msg}");

    fn pick<'a>(
        task_value: &'a Option<String>,
        default_value: &'a Option<String>,
    ) -> Option<&'a str> {
        task_value.as_deref().or(default_value.as_deref())
    }

    let repo_raw = pick(&raw.repo, &defaults.repo)
        .ok_or_else(|| fail("repo is required (set it in the task or in [defaults])"))?;
    let base_remote = pick(&raw.base_remote, &defaults.base_remote)
        .map(|s| check_nonempty("base_remote", s))
        .transpose()
        .map_err(|e| fail(&e.to_string()))?
        .unwrap_or_else(|| "origin".to_string());
    let base_branch = pick(&raw.base_branch, &defaults.base_branch)
        .ok_or_else(|| fail("base_branch is required (set it in the task or in [defaults])"))
        .and_then(|s| check_nonempty("base_branch", s).map_err(|e| fail(&e.to_string())))?;
    let timezone = pick(&raw.timezone, &defaults.timezone)
        .map(check_timezone)
        .transpose()
        .map_err(|e| fail(&e.to_string()))?
        .unwrap_or_else(|| "Asia/Tokyo".to_string());
    let raw_timeout = raw.timeout.as_ref().or(defaults.timeout.as_ref());
    let timeout_secs = match raw_timeout {
        None => 2 * 60 * 60,
        Some(RawTimeout::String(s)) => parse_timeout(s)
            .map(|(_, secs)| secs)
            .map_err(|e| fail(&e.to_string()))?,
        Some(RawTimeout::Seconds(n)) if *n > 0 => {
            u64::try_from(*n).map_err(|_| fail("timeout is out of range"))?
        }
        Some(RawTimeout::Seconds(n)) => {
            return Err(fail(&format!("timeout must be positive, got {n}")));
        }
    };
    check_timeout_secs(timeout_secs, Utc::now()).map_err(|e| fail(&e.to_string()))?;
    let model = pick(&raw.model, &defaults.model)
        .map(|s| check_nonempty("model", s))
        .transpose()
        .map_err(|e| fail(&e.to_string()))?;
    let thinking = pick(&raw.thinking, &defaults.thinking)
        .map(check_thinking)
        .transpose()
        .map_err(|e| fail(&e.to_string()))?;

    // Task-local fields: present only on the task itself, never inherited.
    let description = raw.description.clone().unwrap_or_default();
    let prompt = raw
        .prompt
        .as_deref()
        .ok_or_else(|| fail("prompt is required"))?
        .to_string();
    if prompt.trim().is_empty() {
        return Err(fail("prompt must not be empty"));
    }
    let enabled = raw.enabled.unwrap_or(false);
    let rrule = raw
        .rrule
        .as_deref()
        .ok_or_else(|| fail("rrule is required"))?
        .to_string();
    let dtstart = raw
        .dtstart
        .as_deref()
        .ok_or_else(|| fail("dtstart is required"))?
        .to_string();

    crate::schedule::validate_task_schedule(&timezone, &dtstart, &rrule)
        .map_err(|e| fail(&e.to_string()))?;

    Ok(Task {
        id: id.to_string(),
        description,
        enabled,
        prompt,
        repo: expand_repo(repo_raw).map_err(|e| fail(&e.to_string()))?,
        base_remote,
        base_branch,
        timezone,
        timeout_secs,
        model,
        thinking,
        rrule,
        dtstart,
    })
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

/// `timeout` accepts a humantime duration ("2h", "90m", "3600s") or a bare
/// integer meaning seconds. Returns the normalized file spelling and seconds.
fn parse_timeout(value: &str) -> Result<(String, u64)> {
    let trimmed = value.trim();
    let (normalized, secs) = if trimmed.chars().all(|c| c.is_ascii_digit()) {
        let secs: u64 = trimmed.parse().wrap_err("timeout is out of range")?;
        (format!("{secs}s"), secs)
    } else {
        let d = humantime::parse_duration(trimmed)
            .map_err(|_| eyre!("timeout '{value}' is not a duration like 2h or 30m"))?;
        (trimmed.to_string(), d.as_secs())
    };
    check_timeout_secs(secs, Utc::now())?;
    Ok((normalized, secs))
}

fn check_timeout_secs(secs: u64, now: DateTime<Utc>) -> Result<()> {
    if secs == 0 {
        return Err(eyre!("timeout must be greater than zero"));
    }
    let seconds = i64::try_from(secs).wrap_err("timeout exceeds supported duration")?;
    let duration = TimeDelta::try_seconds(seconds)
        .ok_or_else(|| eyre!("timeout exceeds supported duration"))?;
    now.checked_add_signed(duration)
        .ok_or_else(|| eyre!("timeout deadline is outside supported dates"))?;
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

const INITIAL_CONFIG: &str = r#"# reveil configuration — a single user-wide file; tasks are defined below.
# See `reveil task add --help` for task fields; all keys are validated on load.

[settings]
max_concurrent = 2
herdr_session = "default"

# Shared task defaults. Only these fields may live here:
# repo / base_remote / base_branch / timezone / timeout / model / thinking
[defaults]
# repo = "~/src/example"
# base_branch = "main"          # required per task, here or in the task
base_remote = "origin"
timezone = "Asia/Tokyo"
timeout = "2h"
# model = "claude-opus-4.1"     # omit to inherit normal omp settings
# thinking = "medium"           # off|minimal|low|medium|high|xhigh|max|auto

# Per-task overrides under [tasks.<id>]. Task-local-only fields:
# description / prompt / enabled / rrule / dtstart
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

/// Perform `mutate` on the parsed document under an exclusive lock, then
/// validate the merged result and atomically replace the file.
fn edit(path: &Path, mutate: impl FnOnce(&mut toml_edit::DocumentMut) -> Result<()>) -> Result<()> {
    let target = resolve(path)?;
    let lock = open_edit_lock(&target)?;
    lock.lock_exclusive()
        .wrap_err_with(|| format!("lock config {}", target.display()))?;

    let result = edit_locked(&target, mutate);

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
    target: &Path,
    mutate: impl FnOnce(&mut toml_edit::DocumentMut) -> Result<()>,
) -> Result<()> {
    // Open only after acquiring the sidecar lock: a waiting editor must not
    // retain the inode that the preceding editor replaces.
    let mut text = String::new();
    std::fs::File::open(target)
        .and_then(|mut file| file.read_to_string(&mut text))
        .wrap_err_with(|| format!("read config {}", target.display()))?;

    let mut doc = text
        .parse::<toml_edit::DocumentMut>()
        .wrap_err_with(|| format!("config {} is not valid TOML", target.display()))?;

    mutate(&mut doc)?;

    // The mutated file must still load as a fully valid config before write.
    let out = doc.to_string();
    parse(&out).wrap_err("refusing to write: resulting config is invalid")?;

    atomic_write(target, out.as_bytes())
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
        let candidate = dir.join(format!(".{file_name}.tmp-{}", ulid::Ulid::new()));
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

/// Build the `Item` for a field/value pair, or `None` when the value clears
/// the field (empty string on `model`/`thinking` only).
fn scalar_item(scope_label: &str, field: &str, value: &str) -> Result<Option<toml_edit::Item>> {
    use toml_edit::{Item, Value};

    let optional = field == "model" || field == "thinking";
    if value.is_empty() {
        return if optional {
            Ok(None)
        } else {
            Err(eyre!("{scope_label}.{field} requires a non-empty value"))
        };
    }

    let item = match field {
        "enabled" => {
            let b = match value {
                "true" => true,
                "false" => false,
                _ => {
                    return Err(eyre!(
                        "{scope_label}.enabled must be true or false, got '{value}'"
                    ));
                }
            };
            Item::Value(Value::from(b))
        }
        "max_concurrent" => {
            let n: i64 = value.trim().parse().map_err(|_| {
                eyre!("{scope_label}.max_concurrent must be an integer, got '{value}'")
            })?;
            if n < 1 {
                return Err(eyre!("{scope_label}.max_concurrent must be >= 1, got {n}"));
            }
            Item::Value(Value::from(n))
        }
        "timeout" => {
            let (normalized, _) =
                parse_timeout(value).map_err(|e| eyre!("{scope_label}.timeout: {}", e))?;
            Item::Value(Value::from(normalized))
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
        // herdr_session, base_remote, base_branch, model, description, prompt
        _ => {
            check_nonempty(&format!("{scope_label}.{field}"), value)?;
            Item::Value(Value::from(value))
        }
    };
    Ok(Some(item))
}

/// Remove `key` from `table`, moving any leading comment/blank-line decor to
/// the following key so comments above the removed entry are not dropped.
fn remove_value(table: &mut toml_edit::Table, key: &str) {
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
fn put_value(table: &mut toml_edit::Table, key: &str, item: Option<toml_edit::Item>) {
    match item {
        Some(mut new_item) => {
            if let Some(old) = table.get(key)
                && let (Some(old_value), Some(new_value)) =
                    (old.as_value(), new_item.as_value_mut())
            {
                let old_decor = old_value.decor();
                let prefix = old_decor.prefix().cloned();
                let suffix = old_decor.suffix().cloned();
                if let Some(prefix) = prefix {
                    new_value.decor_mut().set_prefix(prefix);
                }
                if let Some(suffix) = suffix {
                    new_value.decor_mut().set_suffix(suffix);
                }
            }
            table[key] = new_item;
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
/// spelling (bool/integer/duration/IANA tz/etc.); an empty `value` clears
/// `model`/`thinking` and is an error for every other field. Unknown fields
/// and scopes are rejected before any write.
pub fn set_value(
    path: &Path,
    scope: &str,
    task_id: Option<&str>,
    field: &str,
    value: &str,
) -> Result<()> {
    match scope {
        "task" | "tasks" => {
            if task_id.is_none() {
                return Err(eyre!("task scope requires a task id"));
            }
            if !(COMMON_FIELDS.contains(&field) || TASK_LOCAL_FIELDS.contains(&field)) {
                return Err(eyre!(
                    "unknown task field '{field}'; allowed: {}",
                    TASK_WRITE_ORDER.join(", ")
                ));
            }
        }
        "settings" | "defaults" => {
            if task_id.is_some() {
                return Err(eyre!("scope '{scope}' does not take a task id"));
            }
            let allowed = if scope == "settings" {
                SETTINGS_FIELDS
            } else {
                COMMON_FIELDS
            };
            if !allowed.contains(&field) {
                return Err(eyre!(
                    "unknown {scope} field '{field}'; allowed: {}",
                    allowed.join(", ")
                ));
            }
        }
        other => {
            return Err(eyre!(
                "unknown scope '{other}'; expected settings, defaults or task"
            ));
        }
    }

    let label = scope_label(scope, task_id);
    let item = scalar_item(&label, field, value)?;

    edit(path, |doc| {
        match scope {
            "settings" | "defaults" => {
                let table = table_for_write(doc, scope)?;
                put_value(table, field, item);
            }
            _ => {
                let id = task_id.expect("task scope checked above");
                let tasks = doc
                    .get_mut("tasks")
                    .and_then(|i| i.as_table_mut())
                    .ok_or_else(|| eyre!("config is missing a [tasks] table"))?;
                let task_table = tasks
                    .get_mut(id)
                    .and_then(|i| i.as_table_mut())
                    .ok_or_else(|| eyre!("task '{id}' does not exist"))?;
                put_value(task_table, field, item);
            }
        }
        Ok(())
    })
}

/// Add a new `[tasks.<id>]` table. `fields` must include `prompt`, `rrule`
/// and `dtstart`; any other listed task field (including `enabled`) may be
/// supplied. The merged result is validated before writing.
pub fn add_task(path: &Path, id: &str, fields: &BTreeMap<String, String>) -> Result<()> {
    check_task_id(id)?;
    for field in fields.keys() {
        if !(COMMON_FIELDS.contains(&field.as_str()) || TASK_LOCAL_FIELDS.contains(&field.as_str()))
        {
            return Err(eyre!(
                "unknown task field '{field}'; allowed: {}",
                TASK_WRITE_ORDER.join(", ")
            ));
        }
    }
    for required in ["prompt", "rrule", "dtstart"] {
        if !fields.contains_key(required) {
            return Err(eyre!(
                "add_task requires fields: prompt, rrule, dtstart (missing '{required}')"
            ));
        }
    }

    // Convert values once, up front, so nothing mutates on a later error.
    let label = scope_label("tasks", Some(id));
    let mut items: Vec<(&str, toml_edit::Item)> = Vec::with_capacity(fields.len());
    for &field in TASK_WRITE_ORDER {
        if let Some(value) = fields.get(field)
            && let Some(item) = scalar_item(&label, field, value)?
        {
            items.push((field, item));
        }
    }

    edit(path, |doc| {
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
    })
}

/// Remove `[tasks.<id>]`. Fails when the task does not exist.
pub fn remove_task(path: &Path, id: &str) -> Result<()> {
    edit(path, |doc| {
        let tasks = doc
            .get_mut("tasks")
            .and_then(|i| i.as_table_mut())
            .ok_or_else(|| eyre!("config is missing a [tasks] table"))?;
        if !tasks.contains_key(id) {
            return Err(eyre!("task '{id}' does not exist"));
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
        assert_eq!(config.settings.herdr_session, "default");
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
                "relative repo",
                "[tasks.a]\nprompt='p'\nrrule='FREQ=DAILY'\ndtstart='2025-01-01T00:00:00'\nrepo='rel/dir'\n[defaults]\nbase_branch='m'\n",
            ),
            (
                "bad thinking",
                "[tasks.a]\nprompt='p'\nrrule='FREQ=DAILY'\ndtstart='2025-01-01T00:00:00'\nthinking='ultra'\n[defaults]\nrepo='/x'\nbase_branch='m'\n",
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
        ] {
            assert!(parse(text).is_err(), "expected error: {name}");
        }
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
    fn timeout_validation_uses_chrono_duration_and_deadline_ranges() {
        use chrono::TimeZone;

        let now = Utc.with_ymd_and_hms(2025, 1, 1, 0, 0, 0).unwrap();
        let last_seconds = u64::try_from(
            DateTime::<Utc>::MAX_UTC
                .signed_duration_since(now)
                .num_seconds(),
        )
        .unwrap();
        assert!(check_timeout_secs(last_seconds, now).is_ok());
        assert!(check_timeout_secs(last_seconds + 1, now).is_err());
        assert!(
            check_timeout_secs(u64::try_from(TimeDelta::MAX.num_seconds()).unwrap(), now).is_err()
        );
        assert!(check_timeout_secs(u64::try_from(i64::MAX).unwrap(), now).is_err());
        assert!(check_timeout_secs(u64::MAX, now).is_err());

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
            edit_locked(&target, |doc| {
                doc["settings"]["herdr_session"] = toml_edit::value("ops");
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
            edit_locked(&second_path, |doc| {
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
        assert_eq!(config.settings.herdr_session, "ops");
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

        // Empty clears model/thinking only.
        set_value(&path, "task", Some("a"), "model", "claude").unwrap();
        set_value(&path, "task", Some("a"), "model", "").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("model"));
        assert_eq!(load(&path).unwrap().tasks["a"].model, None);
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
        add_task(&path, "new-task", &fields).unwrap();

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
        assert!(add_task(&path, "b", &bad).is_err());
        assert!(add_task(&path, "new-task", &fields).is_err());
        let mut extra = fields.clone();
        extra.insert("argv".to_string(), "--yolo".to_string());
        assert!(add_task(&path, "c", &extra).is_err());
        assert!(add_task(&path, "bad id!", &fields).is_err());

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

        set_value(&link, "settings", None, "herdr_session", "ops").unwrap();

        // The symlink is still a symlink; the target holds the change.
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        let c = load(&link).unwrap();
        assert_eq!(c.settings.herdr_session, "ops");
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
}
