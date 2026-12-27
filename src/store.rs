//! Durable SQLite runtime and history store.
//!
//! Run state, its audit event and scheduler cursors are stored durably.
//! Unsupported schemas and corruption are errors, never empty history.

mod budget;
mod candidates;
mod claims;
pub(crate) mod cleanup;
pub(crate) mod compare;
mod continuity;
pub(crate) mod delegation;
pub(crate) mod dispatch;
mod events;
pub(crate) mod follow_timeline;
pub(crate) mod freshness;
pub(crate) use events::{Baseline, RunEvent};
pub mod history;
pub(crate) mod insights;
pub(crate) mod outbox;
pub(crate) mod periodic;
pub(crate) mod poll;
pub(crate) mod pr_watch;
mod requests;
pub(crate) mod timeline;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, TimeZone, Utc};
use eyre::{Context, Result, eyre};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::model::{
    LockRecord, NativeSession, Override, RunAction, RunControls, RunGuard, RunRecord, RunStatus,
    TernTarget,
};

/// Opening an unsupported schema is a hard error, never a reset.
const SCHEMA_VERSION: u32 = 8;

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// A submitted first prompt or a later segment proves omp started. Use the
/// same criterion for history filters and scheduled launch estimates.
const AGENT_STARTED: &str = "(prompt_submitted = 1 OR segment > 0)";

/// Flags of potential schedule occurrences, before and after polling support.
/// Queries also check the audit trail for extra runs such as loop iterations.
const SCHEDULE_FLAGS: [&str; 2] = ["manual = 0", "manual = 0 AND polled = 0"];

const LOCK_HELD: &str = "EXISTS (SELECT 1 FROM runs WHERE id = locks.run_id
                          AND (status IN ('starting', 'working') OR awaiting_stop = 1))";

/// The fields Tasks displays from the head of a task's history.
pub(crate) struct LatestRun {
    pub created_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub status: String,
}

pub(crate) enum RunSelection {
    History,
    Action(RunAction, RunGuard),
    Running,
}

const SCHEMA: &str = "\
CREATE TABLE IF NOT EXISTS runs (
    id TEXT PRIMARY KEY,
    task_id TEXT NOT NULL,
    scheduled_at INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    started_at INTEGER,
    first_started_at INTEGER,
    finished_at INTEGER,
    status TEXT NOT NULL,
    blocked INTEGER NOT NULL GENERATED ALWAYS AS (
        status IN ('queued','starting','working','attention','failed','timed_out','interrupted','unknown')
    ) VIRTUAL,
    repo TEXT NOT NULL,
    timeout_secs INTEGER NOT NULL,
    branch TEXT NOT NULL,
    worktree TEXT,
    cleanup TEXT,
    result_path TEXT NOT NULL,
    target TEXT,
    native_session TEXT,
    deadline INTEGER,
    summary TEXT,
    artifacts TEXT NOT NULL,
    released INTEGER NOT NULL DEFAULT 0,
    prompt_submitted INTEGER NOT NULL DEFAULT 0,
    saw_activity INTEGER NOT NULL DEFAULT 0,
    tab_closed INTEGER NOT NULL DEFAULT 0,
    segment INTEGER NOT NULL DEFAULT 1,
    report_stamp TEXT,
    awaiting_stop INTEGER NOT NULL DEFAULT 0,
    manual INTEGER NOT NULL DEFAULT 0,
    interrupt_sent INTEGER NOT NULL DEFAULT 0,
    preflight_key TEXT,
    rescheduled INTEGER NOT NULL DEFAULT 0,
    approval TEXT,
    worker_id TEXT,
     requested_worker TEXT,
     loop_state TEXT,
     polled INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_runs_task_created ON runs (task_id, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_runs_task_blocked ON runs (task_id, blocked, released);
CREATE INDEX IF NOT EXISTS idx_runs_tracked ON runs (released, tab_closed, awaiting_stop);
CREATE UNIQUE INDEX IF NOT EXISTS idx_runs_branch ON runs (branch) WHERE branch != '';
CREATE TABLE IF NOT EXISTS events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id TEXT NOT NULL REFERENCES runs (id),
    at INTEGER NOT NULL,
    reason TEXT NOT NULL,
    data TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_events_run ON events (run_id, id);
CREATE TABLE IF NOT EXISTS cursors (
    task_id TEXT PRIMARY KEY,
    value INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS locks (
    name TEXT PRIMARY KEY,
    run_id TEXT NOT NULL REFERENCES runs (id),
    acquired_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS overrides (
    task_id TEXT PRIMARY KEY,
    due_at INTEGER NOT NULL,
    source_run TEXT REFERENCES runs (id),
    reason TEXT,
    created_at INTEGER NOT NULL,
    schedule TEXT NOT NULL
);";

/// Every RunRecord field persisted, in schema order.
const RUN_COLUMNS: &[&str] = &[
    "id",
    "task_id",
    "scheduled_at",
    "created_at",
    "updated_at",
    "started_at",
    "first_started_at",
    "finished_at",
    "status",
    "repo",
    "timeout_secs",
    "branch",
    "worktree",
    "cleanup",
    "result_path",
    "target",
    "native_session",
    "deadline",
    "summary",
    "artifacts",
    "released",
    "prompt_submitted",
    "saw_activity",
    "tab_closed",
    "segment",
    "report_stamp",
    "awaiting_stop",
    "manual",
    "interrupt_sent",
    "preflight_key",
    "rescheduled",
    "approval",
    "worker_id",
    "requested_worker",
    "loop_state",
    "polled",
];

/// Columns added to v8 databases after their creation, and how a reader of a
/// database without one selects it.
const ADDED_COLUMNS: &[(&str, &str)] = &[
    ("approval", "NULL AS approval"),
    ("worker_id", "NULL AS worker_id"),
    ("requested_worker", "NULL AS requested_worker"),
    ("loop_state", "NULL AS loop_state"),
    ("polled", "0 AS polled"),
];

fn run_column(name: &'static str, missing: &[&'static str]) -> &'static str {
    if missing.contains(&name) {
        ADDED_COLUMNS
            .iter()
            .find_map(|&(added, fallback)| (added == name).then_some(fallback))
            .expect("only added columns may be missing")
    } else {
        name
    }
}

/// Timestamps use integer microseconds since the Unix epoch.
fn encode_time(value: DateTime<Utc>) -> i64 {
    value.timestamp_micros()
}

fn decode_time(raw: i64) -> Result<DateTime<Utc>> {
    Utc.timestamp_micros(raw)
        .single()
        .ok_or_else(|| eyre!("stored timestamp {raw}µs is out of range"))
}

fn decode_opt_time(raw: Option<i64>) -> Result<Option<DateTime<Utc>>> {
    raw.map(decode_time).transpose()
}

fn encode_opt_time(value: Option<DateTime<Utc>>) -> Option<i64> {
    value.map(encode_time)
}

fn encode_path(value: &Path) -> String {
    value.to_string_lossy().into_owned()
}

fn encode_status(status: RunStatus) -> Result<String> {
    match serde_json::to_value(status)? {
        serde_json::Value::String(name) => Ok(name),
        other => Err(eyre!("run status serialized to non-string {other}")),
    }
}

fn decode_status(raw: &str) -> Result<RunStatus> {
    let input = serde::de::value::StrDeserializer::<serde::de::value::Error>::new(raw);
    RunStatus::deserialize(input)
        .wrap_err_with(|| format!("stored run status {raw:?} is not a known RunStatus"))
}

fn json_string<T: Serialize>(value: &T, field: &str) -> Result<String> {
    serde_json::to_string(value).wrap_err_with(|| format!("serialize {field}"))
}

fn decode_json<T: DeserializeOwned>(raw: &str, field: &str) -> Result<T> {
    serde_json::from_str(raw).wrap_err_with(|| format!("stored {field} is not valid JSON"))
}

fn user_version(conn: &Connection) -> Result<u32> {
    conn.query_row("PRAGMA user_version", [], |row| row.get::<_, u32>(0))
        .wrap_err("read schema version")
}

fn apply_schema(conn: &Connection) -> Result<()> {
    let transaction = conn
        .unchecked_transaction()
        .wrap_err("begin schema initialization")?;
    transaction.execute_batch(SCHEMA).wrap_err("apply schema")?;
    poll::initialize(&transaction)?;
    transaction
        .pragma_update(None, "user_version", SCHEMA_VERSION)
        .wrap_err("record schema version")?;
    transaction
        .commit()
        .wrap_err("commit schema initialization")
}

fn check_version(path: &Path, version: u32) -> Result<()> {
    if version != SCHEMA_VERSION {
        return Err(eyre!(
            "{} uses unsupported schema version {version} (this build understands {SCHEMA_VERSION}); refusing to touch it",
            path.display()
        ));
    }
    Ok(())
}

/// Check required v8 objects and report which added columns do not exist yet.
fn check_required_schema(conn: &Connection) -> Result<Vec<&'static str>> {
    for table in ["runs", "events", "cursors", "locks", "overrides"] {
        let count: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                [table],
                |row| row.get(0),
            )
            .wrap_err("inspect sqlite_master")?;
        if count == 0 {
            return Err(eyre!(
                "database declares schema v{SCHEMA_VERSION} but table {table:?} is missing"
            ));
        }
    }
    let index: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_runs_branch'",
            [],
            |row| row.get(0),
        )
        .wrap_err("inspect sqlite_master")?;
    if index == 0 {
        return Err(eyre!(
            "database declares schema v{SCHEMA_VERSION} but the branch uniqueness index is missing"
        ));
    }
    let declared: Vec<String> = conn
        .prepare("SELECT name FROM pragma_table_info('runs')")
        .wrap_err("inspect runs columns")?
        .query_map([], |row| row.get(0))
        .wrap_err("read runs columns")?
        .collect::<rusqlite::Result<Vec<String>>>()
        .wrap_err("collect runs columns")?;
    let (added, missing): (Vec<&str>, Vec<&str>) = RUN_COLUMNS
        .iter()
        .copied()
        .filter(|name| !declared.iter().any(|d| d == name))
        .partition(|name| ADDED_COLUMNS.iter().any(|(added, _)| added == name));
    if missing.is_empty() {
        Ok(added)
    } else {
        Err(eyre!("runs table is missing required columns {missing:?}"))
    }
}

fn run_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RunRecord> {
    let field = |r: eyre::Report| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Null, r.into())
    };
    Ok(RunRecord {
        id: row.get("id")?,
        task_id: row.get("task_id")?,
        scheduled_at: decode_time(row.get("scheduled_at")?).map_err(field)?,
        created_at: decode_time(row.get("created_at")?).map_err(field)?,
        updated_at: decode_time(row.get("updated_at")?).map_err(field)?,
        started_at: decode_opt_time(row.get("started_at")?).map_err(field)?,
        first_started_at: decode_opt_time(row.get("first_started_at")?).map_err(field)?,
        finished_at: decode_opt_time(row.get("finished_at")?).map_err(field)?,
        status: decode_status(&row.get::<_, String>("status")?).map_err(field)?,
        repo: PathBuf::from(row.get::<_, String>("repo")?),
        timeout_secs: row.get::<_, i64>("timeout_secs")? as u64,
        branch: row.get("branch")?,
        worktree: row.get::<_, Option<String>>("worktree")?.map(PathBuf::from),
        cleanup: row.get("cleanup")?,
        result_path: PathBuf::from(row.get::<_, String>("result_path")?),
        target: row
            .get::<_, Option<String>>("target")?
            .map(|raw| decode_json::<TernTarget>(&raw, "target"))
            .transpose()
            .map_err(field)?,
        native_session: row
            .get::<_, Option<String>>("native_session")?
            .map(|raw| decode_json::<NativeSession>(&raw, "native_session"))
            .transpose()
            .map_err(field)?,
        approval: row
            .get::<_, Option<String>>("approval")?
            .map(|raw| decode_json(&raw, "approval"))
            .transpose()
            .map_err(field)?,
        deadline: decode_opt_time(row.get("deadline")?).map_err(field)?,
        summary: row.get("summary")?,
        artifacts: decode_json(&row.get::<_, String>("artifacts")?, "artifacts").map_err(field)?,
        released: row.get("released")?,
        prompt_submitted: row.get("prompt_submitted")?,
        saw_activity: row.get("saw_activity")?,
        tab_closed: row.get("tab_closed")?,
        segment: row.get::<_, i64>("segment")? as u32,
        report_stamp: row.get("report_stamp")?,
        awaiting_stop: row.get("awaiting_stop")?,
        manual: row.get("manual")?,
        interrupt_sent: row.get("interrupt_sent")?,
        preflight_key: row.get("preflight_key")?,
        rescheduled: row.get("rescheduled")?,
        polled: row.get("polled")?,
        worker_id: row.get("worker_id")?,
        requested_worker: row.get("requested_worker")?,
        loop_state: row
            .get::<_, Option<String>>("loop_state")?
            .map(|raw| decode_json(&raw, "loop_state"))
            .transpose()
            .map_err(field)?,
    })
}

/// SQLite-backed durable store. Single writer (the daemon) by contract; WAL
/// allows read-only CLI readers alongside it.
pub struct Store {
    conn: Connection,
    /// A reader may open an older v8 database before the first new daemon start.
    has_continuity: bool,
    /// Added columns this database does not have; always empty for a writer.
    missing_columns: Vec<&'static str>,
    projection: String,
}

fn projection(missing: &[&'static str]) -> String {
    RUN_COLUMNS
        .iter()
        .map(|name| run_column(name, missing))
        .collect::<Vec<_>>()
        .join(", ")
}

impl Store {
    fn run_projection(&self) -> &str {
        &self.projection
    }

    /// Open a writable store, initializing only an empty database.
    pub fn open(path: &Path) -> Result<Store> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .wrap_err_with(|| format!("create {}", parent.display()))?;
        }
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_FULL_MUTEX
            | OpenFlags::SQLITE_OPEN_URI;
        let conn = Connection::open_with_flags(path, flags)
            .wrap_err_with(|| format!("open {}", path.display()))?;
        conn.busy_timeout(BUSY_TIMEOUT)
            .wrap_err("set busy timeout")?;

        let version = user_version(&conn)?;
        if version == 0 {
            let objects: i64 = conn.query_row(
                "SELECT count(*) FROM sqlite_schema WHERE name NOT LIKE 'sqlite_%'",
                [],
                |row| row.get(0),
            )?;
            if objects != 0 {
                return Err(eyre!(
                    "{} contains an unversioned nonempty database; refusing to initialize over it",
                    path.display()
                ));
            }
            apply_schema(&conn)?;
        } else {
            check_version(path, version)?;
        }
        let missing = check_required_schema(&conn)?;
        conn.pragma_update(None, "journal_mode", "WAL")
            .wrap_err("enable WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")
            .wrap_err("enable foreign keys")?;
        conn.pragma_update(None, "synchronous", "FULL")
            .wrap_err("set synchronous")?;
        continuity::initialize(&conn)?;
        for column in missing {
            if column == "polled" {
                // The flag and its side tables become visible to readers together.
                let tx = conn.unchecked_transaction()?;
                tx.execute_batch("ALTER TABLE runs ADD COLUMN polled INTEGER NOT NULL DEFAULT 0")?;
                poll::initialize(&tx)?;
                tx.commit()?;
            } else {
                conn.execute_batch(&format!("ALTER TABLE runs ADD COLUMN {column} TEXT"))?;
            }
        }
        delegation::initialize(&conn)?;
        claims::initialize(&conn)?;
        outbox::initialize(&conn)?;
        freshness::initialize(&conn)?;
        dispatch::initialize(&conn)?;
        pr_watch::initialize(&conn)?;
        follow_timeline::initialize(&conn)?;
        requests::initialize(&conn)?;
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_runs_queued ON runs(manual, scheduled_at)
                WHERE status='queued' AND released=0;
             CREATE TABLE IF NOT EXISTS budget_alerts (
                task_id TEXT NOT NULL,
                period TEXT NOT NULL,
                start TEXT NOT NULL,
                PRIMARY KEY (task_id, period)
            );",
        )?;
        Ok(Store {
            conn,
            has_continuity: true,
            missing_columns: Vec::new(),
            projection: projection(&[]),
        })
    }

    /// Read committed history without creating or repairing a missing database.
    pub fn open_readonly(path: &Path) -> Result<Store> {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_FULL_MUTEX;
        let conn = Connection::open_with_flags(path, flags).wrap_err_with(|| {
            format!(
                "open {} read-only; no state is synthesized if the database is missing or damaged",
                path.display()
            )
        })?;
        Self::validate_reader(path, conn)
    }

    /// Only for diagnostics on a checkpointed database with no WAL. SQLite's
    /// ordinary read-only open can create the WAL and shared-memory files.
    pub(crate) fn open_readonly_checkpoint(path: &Path) -> Result<Store> {
        use std::fmt::Write;
        let mut uri = String::from("file:");
        for byte in path.as_os_str().as_encoded_bytes() {
            if *byte == b'/' || byte.is_ascii_alphanumeric() {
                uri.push(*byte as char);
            } else {
                write!(uri, "%{byte:02X}").unwrap();
            }
        }
        uri.push_str("?immutable=1");
        let conn = Connection::open_with_flags(
            uri,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        )?;
        Self::validate_reader(path, conn)
    }

    fn validate_reader(path: &Path, conn: Connection) -> Result<Store> {
        conn.busy_timeout(BUSY_TIMEOUT)
            .wrap_err("set busy timeout")?;
        check_version(path, user_version(&conn)?)?;
        let missing_columns = check_required_schema(&conn)?;
        let has_continuity = continuity::available(&conn)?;
        Ok(Store {
            conn,
            has_continuity,
            projection: projection(&missing_columns),
            missing_columns,
        })
    }

    /// Persist the full run record and append an audit event for this state
    /// transition in one transaction: either both land or neither does.
    pub fn save(&mut self, run: &RunRecord, reason: &str) -> Result<()> {
        self.save_event(run, reason, RunEvent::State)
    }

    pub(crate) fn save_event(
        &mut self,
        run: &RunRecord,
        reason: &str,
        event: RunEvent<'_>,
    ) -> Result<()> {
        let target = run
            .target
            .as_ref()
            .map(|target| json_string(target, "run.target"))
            .transpose()?;
        let native_session = run
            .native_session
            .as_ref()
            .map(|native| json_string(native, "run.native_session"))
            .transpose()?;
        let approval = run
            .approval
            .as_ref()
            .map(|value| json_string(value, "run.approval"))
            .transpose()?;
        let loop_state = run
            .loop_state
            .as_ref()
            .map(|value| json_string(value, "run.loop_state"))
            .transpose()?;
        let artifacts = json_string(&run.artifacts, "run.artifacts")?;
        let reopened = matches!(event, RunEvent::PrReopened);
        // A savepoint, so a save can join a caller's `atomically` block.
        let tx = self.conn.savepoint().wrap_err("begin save transaction")?;
        tx.execute(
            "INSERT INTO runs (id, task_id, scheduled_at, created_at, updated_at, \
             started_at, finished_at, status, repo, timeout_secs, branch, \
             worktree, cleanup, \
             result_path, target, native_session, deadline, summary, artifacts, released, \
             prompt_submitted, saw_activity, tab_closed, segment, report_stamp, awaiting_stop, manual, interrupt_sent, \
             first_started_at, preflight_key, rescheduled, approval, worker_id, requested_worker, loop_state, polled) \
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28,?29,?30,?31,?32,?33,?34,?35,?36) \
             ON CONFLICT (id) DO UPDATE SET \
             task_id=excluded.task_id, scheduled_at=excluded.scheduled_at, \
             created_at=excluded.created_at, updated_at=excluded.updated_at, \
             started_at=excluded.started_at, finished_at=excluded.finished_at, \
             status=excluded.status, repo=excluded.repo, timeout_secs=excluded.timeout_secs, \
             branch=excluded.branch, \
             worktree=excluded.worktree, cleanup=excluded.cleanup, \
             result_path=excluded.result_path, target=excluded.target, \
             native_session=excluded.native_session, deadline=excluded.deadline, \
             summary=excluded.summary, artifacts=excluded.artifacts, \
             released=excluded.released, prompt_submitted=excluded.prompt_submitted, \
             saw_activity=excluded.saw_activity, tab_closed=excluded.tab_closed, \
             segment=excluded.segment, report_stamp=excluded.report_stamp, \
             awaiting_stop=excluded.awaiting_stop, manual=excluded.manual, interrupt_sent=excluded.interrupt_sent, \
             first_started_at=excluded.first_started_at, preflight_key=excluded.preflight_key, \
             rescheduled=excluded.rescheduled, approval=excluded.approval, \
             worker_id=excluded.worker_id, requested_worker=excluded.requested_worker, \
             loop_state=excluded.loop_state, polled=excluded.polled",
            params![
                run.id,
                run.task_id,
                encode_time(run.scheduled_at),
                encode_time(run.created_at),
                encode_time(run.updated_at),
                encode_opt_time(run.started_at),
                encode_opt_time(run.finished_at),
                encode_status(run.status)?,
                encode_path(&run.repo),
                i64::try_from(run.timeout_secs).wrap_err("timeout exceeds SQLite integer range")?,
                run.branch,
                run.worktree.as_deref().map(encode_path),
                run.cleanup,
                encode_path(&run.result_path),
                target,
                native_session,
                encode_opt_time(run.deadline),
                run.summary,
                artifacts,
                run.released,
                run.prompt_submitted,
                run.saw_activity,
                run.tab_closed,
                run.segment as i64,
                run.report_stamp,
                run.awaiting_stop,
                run.manual,
                run.interrupt_sent,
                encode_opt_time(run.first_started_at),
                run.preflight_key,
                run.rescheduled,
                approval,
                run.worker_id,
                run.requested_worker,
                loop_state,
                 run.polled,
            ],
        )
        .wrap_err("insert run row")?;
        events::append_snapshot(&tx, run, run.updated_at, reason, event)?;
        pr_watch::reconcile_run(&tx, run)?;
        outbox::reconcile_run(&tx, run, reopened)?;
        // An interrupt records intent before delivery. Withdraw this run's
        // earlier success only once the agent has actually stopped.
        if run.segment > 0
            && !run.awaiting_stop
            && run.status.needs_recovery(run.finished_at.is_some())
        {
            continuity::withdraw(&tx, &run.task_id, &run.id, run.updated_at)?;
        }
        tx.commit().wrap_err("commit save transaction")
    }

    /// Start a group of changes that commit together or not at all: end it
    /// with [`Store::commit_group`] or [`Store::rollback_group`]. Groups and
    /// saves may nest inside one.
    pub fn begin_group(&self) -> Result<()> {
        self.conn
            .execute_batch("SAVEPOINT grouped")
            .wrap_err("begin grouped store update")
    }

    pub fn commit_group(&self) -> Result<()> {
        self.conn
            .execute_batch("RELEASE grouped")
            .wrap_err("commit grouped store update")
    }

    pub fn rollback_group(&self) -> Result<()> {
        self.conn
            .execute_batch("ROLLBACK TO grouped; RELEASE grouped")
            .wrap_err("roll back grouped store update")
    }

    /// Whether any run, in any state, already owns `branch`.
    pub fn branch_taken(&self, branch: &str) -> Result<bool> {
        self.conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM runs WHERE branch = ?1)",
                [branch],
                |row| row.get(0),
            )
            .wrap_err("read branch ownership")
    }

    pub fn get(&self, run_id: &str) -> Result<Option<RunRecord>> {
        self.conn
            .query_row(
                &format!("SELECT {} FROM runs WHERE id = ?1", self.run_projection()),
                [run_id],
                run_from_row,
            )
            .optional()
            .wrap_err("read run")
    }

    /// Read only the fields shown in shell completion, including older runs
    /// whose tabs are no longer tracked by the daemon.
    pub(crate) fn run_choices(
        &self,
        selection: RunSelection,
        prefix: &str,
        can_resume: impl Fn(&str, Option<&str>) -> Result<bool>,
    ) -> Result<Vec<(String, String, RunStatus)>> {
        let order = match selection {
            RunSelection::History => "created_at DESC, rowid DESC",
            _ => "scheduled_at ASC, rowid ASC",
        };
        let (condition, fields) = match selection {
            RunSelection::History => ("1", ""),
            RunSelection::Action(..) => (
                "blocked = 1",
                ", segment, finished_at IS NOT NULL, awaiting_stop, tab_closed, released, \
                 native_session IS NOT NULL AND worktree IS NOT NULL",
            ),
            RunSelection::Running => ("status IN ('starting','working')", ""),
        };
        let worker = if matches!(selection, RunSelection::Action(RunAction::Resume, _)) {
            if self.missing_columns.contains(&"worker_id") {
                ", NULL"
            } else {
                ", worker_id"
            }
        } else {
            ""
        };
        let mut stmt = self.conn.prepare(&format!(
            "SELECT id, task_id, status{fields}{worker} FROM runs WHERE ({condition})
             AND (?1 = '' OR instr(id, ?1) = 1) ORDER BY {order}"
        ))?;
        let mut rows = stmt.query([prefix])?;
        let mut choices = Vec::new();
        while let Some(row) = rows.next()? {
            let status = decode_status(row.get_ref(2)?.as_str()?)?;
            if let RunSelection::Action(action, guard) = selection {
                let controls = RunControls {
                    status,
                    finished: row.get(4)?,
                    awaiting_stop: row.get(5)?,
                    tab_closed: row.get(6)?,
                    released: row.get(7)?,
                    has_conversation_and_worktree: row.get(8)?,
                };
                if !guard.matches(status, row.get(3)?) || !controls.allows(action) {
                    continue;
                }
                if action == RunAction::Resume
                    && !can_resume(row.get_ref(0)?.as_str()?, row.get_ref(9)?.as_str_or_null()?)?
                {
                    continue;
                }
            }
            choices.push((row.get(0)?, row.get(1)?, status));
        }
        Ok(choices)
    }

    /// Includes task keys whose definitions have since been removed.
    pub(crate) fn history_task_ids(&self, prefix: &str) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT DISTINCT task_id FROM runs WHERE instr(task_id, ?1) = 1")?;
        let ids = stmt.query_map([prefix], |row| row.get(0))?;
        Ok(ids.collect::<rusqlite::Result<_>>()?)
    }

    /// Most recent runs first; `task_id` filters to one task.
    pub fn history(&self, task_id: Option<&str>, limit: usize) -> Result<Vec<RunRecord>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut stmt = self
            .conn
            .prepare(&format!(
                "SELECT {} FROM runs {} ORDER BY created_at DESC, rowid DESC LIMIT ?1",
                self.run_projection(),
                if task_id.is_some() {
                    "WHERE task_id = ?2"
                } else {
                    ""
                }
            ))
            .wrap_err("prepare history query")?;
        let mapped = match task_id {
            Some(task) => stmt.query_map(params![limit as i64, task], run_from_row),
            None => stmt.query_map(params![limit as i64], run_from_row),
        }
        .wrap_err("run history query")?;
        mapped
            .collect::<rusqlite::Result<Vec<_>>>()
            .wrap_err("read run history")
    }

    /// Count each run once, even if it resumed or produced several events.
    pub(crate) fn outcome_counts(
        &self,
        since: DateTime<Utc>,
        until: DateTime<Utc>,
    ) -> Result<HashMap<String, i64>> {
        let mut stmt = self.conn.prepare(
            "SELECT status, COUNT(*) FROM runs \
             WHERE created_at >= ?1 AND created_at < ?2 GROUP BY status",
        )?;
        stmt.query_map(params![encode_time(since), encode_time(until)], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?
        .collect::<rusqlite::Result<_>>()
        .wrap_err("count recent runs")
    }

    /// The first history entry for each requested task that has a run.
    pub(crate) fn latest_runs<'a>(
        &self,
        task_ids: impl IntoIterator<Item = &'a str>,
    ) -> Result<HashMap<String, LatestRun>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT created_at, started_at, status FROM runs WHERE task_id = ?1 \
                 ORDER BY created_at DESC, rowid DESC LIMIT 1",
            )
            .wrap_err("prepare latest run query")?;
        let mut latest = HashMap::new();
        for task_id in task_ids {
            let run = stmt
                .query_row([task_id], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get::<_, String>(2)?))
                })
                .optional()
                .wrap_err_with(|| format!("read latest run for {task_id}"))?;
            if let Some((created_at, started_at, status)) = run {
                decode_status(&status)?;
                latest.insert(
                    task_id.to_owned(),
                    LatestRun {
                        created_at: decode_time(created_at)?,
                        started_at: decode_opt_time(started_at)?,
                        status,
                    },
                );
            }
        }
        Ok(latest)
    }

    /// Active or blocked runs and retained terminals that can be resumed manually.
    pub fn tracked(&self) -> Result<Vec<RunRecord>> {
        let mut stmt = self
            .conn
            .prepare(&format!(
                "SELECT {} FROM runs \
                 WHERE (blocked = 1 AND released = 0) OR awaiting_stop = 1 \
                 OR (target IS NOT NULL AND tab_closed = 0) \
                 ORDER BY scheduled_at ASC, rowid ASC",
                self.run_projection()
            ))
            .wrap_err("prepare tracked query")?;
        let mapped = stmt
            .query_map([], run_from_row)
            .wrap_err("run tracked query")?;
        mapped
            .collect::<rusqlite::Result<Vec<_>>>()
            .wrap_err("read tracked runs")
    }

    /// Limit maintenance to the queue, without loading retained terminals.
    pub(crate) fn queued(&self, manual: bool) -> Result<Vec<RunRecord>> {
        self.conn
            .prepare_cached(&format!(
                "SELECT {} FROM runs WHERE status='queued' AND released=0 AND manual=?1
             ORDER BY scheduled_at, rowid",
                self.run_projection()
            ))?
            .query_map([manual], run_from_row)?
            .collect::<rusqlite::Result<_>>()
            .wrap_err("read queued runs")
    }

    /// An unreleased task lock or unsettled interruption, optionally excluding
    /// the queued/resumed run whose eligibility the caller is checking.
    pub fn blocking(&self, task_id: &str, except: Option<&str>) -> Result<Option<RunRecord>> {
        self.conn
            .query_row(
                &format!(
                    "SELECT {} FROM runs \
                     WHERE task_id = ?1 AND ((blocked = 1 AND released = 0) OR awaiting_stop = 1) \
                     AND (?2 IS NULL OR id != ?2) \
                     ORDER BY scheduled_at ASC, rowid ASC LIMIT 1",
                    self.run_projection()
                ),
                params![task_id, except],
                run_from_row,
            )
            .optional()
            .wrap_err("read blocking run")
    }

    pub fn cursor(&self, task_id: &str) -> Result<Option<DateTime<Utc>>> {
        let raw: Option<i64> = self
            .conn
            .query_row(
                "SELECT value FROM cursors WHERE task_id = ?1",
                [task_id],
                |row| row.get(0),
            )
            .optional()
            .wrap_err("read cursor")?;
        decode_opt_time(raw).wrap_err("decode cursor")
    }

    /// Persist the furthest scheduled instant the scheduler has evaluated for
    /// `task_id`, so restarts continue from it without resetting anchors.
    pub fn set_cursor(&mut self, task_id: &str, value: DateTime<Utc>) -> Result<()> {
        self.conn
            .execute(
                "INSERT INTO cursors (task_id, value) VALUES (?1, ?2) \
                 ON CONFLICT (task_id) DO UPDATE SET value = excluded.value",
                params![task_id, encode_time(value)],
            )
            .wrap_err("write cursor")?;
        Ok(())
    }

    /// Audit events for a run in insertion order, one per `save`.
    pub fn events(&self, run_id: &str) -> Result<Vec<serde_json::Value>> {
        let mut stmt = self
            .conn
            .prepare("SELECT data FROM events WHERE run_id = ?1 ORDER BY id ASC")
            .wrap_err("prepare events query")?;
        let raws = stmt
            .query_map([run_id], |row| row.get::<_, String>(0))
            .wrap_err("run events query")?
            .collect::<rusqlite::Result<Vec<String>>>()
            .wrap_err("read events")?;
        raws.iter()
            .map(|raw| decode_json::<serde_json::Value>(raw, "event"))
            .collect()
    }

    /// Append an audit event to `run_id` that does not change the run, such
    /// as what became of the next run its report requested.
    pub fn note(
        &mut self,
        run_id: &str,
        at: DateTime<Utc>,
        reason: &str,
        data: serde_json::Value,
    ) -> Result<()> {
        events::append_note(&self.conn, run_id, at, reason, data)
    }

    /// Every saved next-run override, by task.
    pub fn overrides(&self) -> Result<Vec<Override>> {
        self.conn
            .prepare(
                // A deferral and its skipped run commit together with the
                // same timestamp. A manual reason can say anything.
                "SELECT task_id, due_at, source_run, reason, created_at, schedule, \
                    EXISTS (SELECT 1 FROM runs r JOIN events e ON e.run_id = r.id \
                        WHERE r.task_id = o.task_id AND r.finished_at = o.created_at \
                        AND r.status = 'skipped' AND CASE WHEN json_type(e.data, '$.kind') IS NULL \
                            THEN e.reason = 'occurrence deferred for usage' \
                            ELSE json_extract(e.data, '$.version') = 1 \
                                AND json_extract(e.data, '$.kind') = 'usage_deferred' END) \
                 FROM overrides o ORDER BY task_id",
            )
            .wrap_err("prepare overrides query")?
            .query_map([], override_from_row)
            .wrap_err("run overrides query")?
            .collect::<rusqlite::Result<Vec<_>>>()
            .wrap_err("read overrides")
    }

    /// Save `value`, replacing any override of the same task.
    pub fn put_override(&mut self, value: &Override) -> Result<()> {
        self.conn
            .execute(
                "INSERT INTO overrides (task_id, due_at, source_run, reason, created_at, schedule) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
                 ON CONFLICT (task_id) DO UPDATE SET due_at = excluded.due_at, \
                 source_run = excluded.source_run, reason = excluded.reason, \
                 created_at = excluded.created_at, schedule = excluded.schedule",
                params![
                    value.task_id,
                    encode_time(value.due_at),
                    value.source_run,
                    value.reason,
                    encode_time(value.created_at),
                    value.schedule,
                ],
            )
            .wrap_err("write override")?;
        Ok(())
    }

    /// Remove the override of `task_id`; `false` when there was none.
    pub fn delete_override(&mut self, task_id: &str) -> Result<bool> {
        let removed = self
            .conn
            .execute("DELETE FROM overrides WHERE task_id = ?1", [task_id])
            .wrap_err("delete override")?;
        Ok(removed > 0)
    }

    pub fn lock(&self, name: &str) -> Result<Option<LockRecord>> {
        self.conn
            .query_row(
                "SELECT name, run_id, acquired_at FROM locks WHERE name = ?1",
                [name],
                lock_from_row,
            )
            .optional()
            .wrap_err("read lock")
    }

    pub fn locks(&self) -> Result<Vec<LockRecord>> {
        self.conn
            .prepare_cached(&format!(
                "SELECT name, run_id, acquired_at FROM locks WHERE {LOCK_HELD} ORDER BY name"
            ))
            .wrap_err("prepare locks query")?
            .query_map([], lock_from_row)
            .wrap_err("run locks query")?
            .collect::<rusqlite::Result<Vec<_>>>()
            .wrap_err("read locks")
    }

    /// Give lock `name` to `run_id`, replacing any previous holder.
    pub fn put_lock(&mut self, name: &str, run_id: &str, at: DateTime<Utc>) -> Result<()> {
        self.conn
            .execute(
                "INSERT INTO locks (name, run_id, acquired_at) VALUES (?1, ?2, ?3) \
                 ON CONFLICT (name) DO UPDATE SET run_id = excluded.run_id, \
                 acquired_at = excluded.acquired_at",
                params![name, run_id, encode_time(at)],
            )
            .wrap_err("write lock")?;
        Ok(())
    }

    /// Remove lock `name`; `false` when nobody held it.
    pub fn delete_lock(&mut self, name: &str) -> Result<bool> {
        let removed = self
            .conn
            .execute("DELETE FROM locks WHERE name = ?1", [name])
            .wrap_err("delete lock")?;
        Ok(removed > 0)
    }

    /// Release every lock whose run no longer holds an execution slot.
    pub fn release_inactive_locks(&mut self) -> Result<usize> {
        self.conn
            .execute(&format!("DELETE FROM locks WHERE NOT {LOCK_HELD}"), [])
            .wrap_err("release inactive locks")
    }
}

fn lock_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<LockRecord> {
    Ok(LockRecord {
        name: row.get(0)?,
        run_id: row.get(1)?,
        acquired_at: decode_time(row.get(2)?).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                2,
                rusqlite::types::Type::Integer,
                error.into(),
            )
        })?,
    })
}

fn override_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Override> {
    let time = |index: usize| {
        decode_time(row.get(index)?).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                index,
                rusqlite::types::Type::Integer,
                error.into(),
            )
        })
    };
    Ok(Override {
        task_id: row.get(0)?,
        due_at: time(1)?,
        source_run: row.get(2)?,
        usage_deferred: row.get(6)?,
        reason: row.get(3)?,
        created_at: time(4)?,
        schedule: row.get(5)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration as ChronoDuration;

    const T0: &str = "2026-10-11T00:00:00Z";

    fn base() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(T0)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn fixture(id: &str) -> RunRecord {
        RunRecord {
            id: id.into(),
            task_id: "nightly".into(),
            scheduled_at: base() + ChronoDuration::seconds(4),
            created_at: base() + ChronoDuration::seconds(4) + ChronoDuration::milliseconds(250),
            updated_at: base() + ChronoDuration::seconds(5) + ChronoDuration::microseconds(123_456),
            started_at: Some(base() + ChronoDuration::seconds(6)),
            first_started_at: Some(base() + ChronoDuration::seconds(6)),
            finished_at: None,
            status: RunStatus::Working,
            repo: PathBuf::from("/Users/test/dev/repo"),
            timeout_secs: 7200,
            branch: "omp/1791000004-nightly".into(),
            worktree: Some(PathBuf::from("/Users/test/dev/repo.omp-1791000004-nightly")),
            cleanup: None,
            result_path: PathBuf::from("/Users/test/.local/state/reveil/runs/run-1/result.json"),
            target: Some(TernTarget {
                window: String::new(),
                session: "reveil".into(),
                launch_id: "01launch".into(),
                launch_dir: PathBuf::from(
                    "/Users/test/.local/state/reveil/runs/run-1/launches/01launch",
                ),
            }),
            native_session: Some(NativeSession {
                source: "omp".into(),
                agent: "rv-01arxexampleulid0000000".into(),
                kind: "session".into(),
                value: "ses_123".into(),
            }),
            deadline: Some(base() + ChronoDuration::hours(2) + ChronoDuration::microseconds(7)),
            summary: None,
            artifacts: vec!["https://example.test/pr/1".into()],
            released: false,
            prompt_submitted: true,
            saw_activity: true,
            tab_closed: false,
            segment: 1,
            report_stamp: Some("2026-10-11T02:00:00Z".into()),
            awaiting_stop: false,
            interrupt_sent: false,
            manual: false,
            rescheduled: false,
            polled: false,
            approval: None,
            preflight_key: Some("pino 10.4.0>10.4.1~".into()),
            worker_id: Some("studio".into()),
            requested_worker: Some("studio".into()),
            loop_state: None,
        }
    }

    fn run_with(id: &str, task: &str, status: RunStatus, scheduled: DateTime<Utc>) -> RunRecord {
        RunRecord {
            target: None,
            native_session: None,
            deadline: None,
            summary: None,
            artifacts: Vec::new(),
            report_stamp: None,
            ..RunRecord {
                id: id.into(),
                task_id: task.into(),
                scheduled_at: scheduled,
                created_at: scheduled,
                updated_at: scheduled,
                started_at: None,
                finished_at: None,
                status,
                repo: PathBuf::from("/repo"),
                timeout_secs: 120,
                branch: String::new(),
                result_path: PathBuf::from("/tmp/r.json"),
                released: false,
                prompt_submitted: false,
                saw_activity: false,
                tab_closed: false,
                segment: 1,
                ..fixture("unused")
            }
        }
    }

    fn store(dir: &tempfile::TempDir) -> (Store, PathBuf) {
        let path = dir.path().join("state.sqlite3");
        let store = Store::open(&path).unwrap();
        (store, path)
    }

    #[test]
    fn pull_recovery_uses_structured_marks_and_only_parses_untyped_history() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, path) = store(&dir);
        let reset = base() + ChronoDuration::hours(4);
        let modern = run_with("new", "job", RunStatus::Success, base());
        store
            .save_event(
                &modern,
                "reworded",
                RunEvent::UsagePulledForward {
                    window: "provider/5h",
                    remaining: 23.0,
                    resets_at: reset,
                },
            )
            .unwrap();
        store
            .save_event(&modern, "translated", RunEvent::PromptSubmissionIntent)
            .unwrap();
        let old_message = "run pulled forward for usage: old/7d has 58% left and resets at 2026-11-27 04:00:00 UTC";
        for id in ["legacy", "misleading"] {
            let run = run_with(id, id, RunStatus::Success, base());
            store.save(&run, old_message).unwrap();
            store
                .save(&run, "prompt submission intent committed")
                .unwrap();
        }
        store.conn.execute(
             "UPDATE events SET data = json_remove(data, '$.kind', '$.version') WHERE run_id = 'legacy'", []
         ).unwrap();
        drop(store);
        let reader = Store::open_readonly(&path).unwrap();
        assert_eq!(
            reader.pull_marks(base()).unwrap(),
            [
                ("job".into(), "provider/5h".into(), reset),
                (
                    "legacy".into(),
                    "old/7d".into(),
                    "2026-11-27T04:00:00Z".parse().unwrap()
                ),
            ]
        );
        assert!(reader.was_pulled("new").unwrap());
        assert!(reader.was_pulled("legacy").unwrap());
        assert!(!reader.was_pulled("misleading").unwrap());
        assert_eq!(
            reader
                .last_submitted_pull("job", base())
                .unwrap()
                .unwrap()
                .id,
            "new"
        );
        assert_eq!(
            reader
                .last_submitted_pull("legacy", base())
                .unwrap()
                .unwrap()
                .id,
            "legacy"
        );
        assert!(
            reader
                .last_submitted_pull("misleading", base())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn sources_require_the_most_recent_started_run_and_matching_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, _) = store(&dir);
        let mut prior = run_with("a", "job", RunStatus::Success, base());
        prior.first_started_at = Some(base());
        prior.preflight_key = None;
        let mut current = run_with("b", "job", RunStatus::Starting, base());
        current.preflight_key = None;
        let inputs = || RunEvent::Inputs {
            fingerprint: "fp",
            base_sha: Some("abc"),
        };
        store.save_event(&prior, "inputs", inputs()).unwrap();
        let mut attempt = run_with(
            "c",
            "job",
            RunStatus::Skipped,
            base() + ChronoDuration::seconds(1),
        );
        attempt.first_started_at = None;
        store.save(&attempt, "overlapping occurrence").unwrap();
        let previous = store.baseline(&current, "fp", true).unwrap().unwrap();
        assert_eq!(previous.base_sha.as_deref(), Some("abc"));
        assert!(store.baseline(&current, "changed", true).unwrap().is_none());
        current.manual = true;
        assert!(store.baseline(&current, "fp", true).unwrap().is_none());
        current.manual = false;
        current.rescheduled = true;
        assert!(store.baseline(&current, "fp", true).unwrap().is_none());
        current.rescheduled = false;
        prior.preflight_key = Some("key".into());
        store.save(&prior, "also checked external state").unwrap();
        current.preflight_key = prior.preflight_key.clone();
        assert!(
            store.baseline(&current, "fp", true).unwrap().is_none(),
            "keyed success must be reconsidered"
        );
        prior.status = RunStatus::NoChanges;
        store.save(&prior, "nothing new").unwrap();
        assert!(store.baseline(&current, "fp", true).unwrap().is_some());
        current.preflight_key = Some("changed".into());
        assert!(store.baseline(&current, "fp", true).unwrap().is_none());
        current.preflight_key = prior.preflight_key.clone();
        attempt.first_started_at = Some(attempt.created_at);
        attempt.preflight_key = prior.preflight_key;
        attempt.status = RunStatus::Failed;
        store
            .save_event(&attempt, "attempt failed", inputs())
            .unwrap();
        assert!(store.baseline(&current, "fp", true).unwrap().is_none());

        // The same sources and key are insufficient if a different model decided.
        let mut manual = run_with(
            "d",
            "job",
            RunStatus::Queued,
            base() + ChronoDuration::seconds(2),
        );
        manual.manual = true;
        let guard = serde_json::from_value(serde_json::json!({"model":"digest"})).unwrap();
        let settings = crate::model::ModelSettings {
            model: Some("provider/once".into()),
            thinking: None,
        };
        store
            .save_event(
                &manual,
                "manual run queued",
                RunEvent::ManualQueued {
                    guard: &guard,
                    settings: Some(&settings),
                },
            )
            .unwrap();
        manual.first_started_at = Some(manual.created_at);
        manual.preflight_key = current.preflight_key.clone();
        manual.status = RunStatus::NoChanges;
        store.save_event(&manual, "inputs", inputs()).unwrap();
        assert!(store.baseline(&current, "fp", true).unwrap().is_none());
    }

    #[test]
    fn save_is_atomic_and_events_are_ordered() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, path) = store(&dir);
        let mut run = run_with("run-a", "nightly", RunStatus::Queued, base());
        store.save(&run, "queued").unwrap();

        // Fail inside the transaction after the run insert succeeds: a NULL
        // reason violates events.reason NOT NULL, so the whole tx rolls back.
        {
            let tx = store.conn.transaction().unwrap();
            tx.execute("UPDATE runs SET status = 'working' WHERE id = 'run-a'", [])
                .unwrap();
            let bad = tx.execute(
                "INSERT INTO events (run_id, at, reason, data) VALUES ('run-a', 0, NULL, '{}')",
                [],
            );
            assert!(bad.is_err());
        } // tx drops -> rollback

        let after = store.get("run-a").unwrap().unwrap();
        assert_eq!(
            after.status,
            RunStatus::Queued,
            "run write must roll back with the failed event"
        );
        assert_eq!(
            store.events("run-a").unwrap().len(),
            1,
            "failed event must not persist"
        );

        run.status = RunStatus::Working;
        store.save(&run, "started").unwrap();
        let events = store.events("run-a").unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["reason"], "queued");
        assert_eq!(events[0]["status"], "queued");
        assert_eq!(events[1]["reason"], "started");
        assert_eq!(events[1]["status"], "working");
        assert_eq!(events[1]["run"]["id"], "run-a");

        // A second writable connection proves the committed rows are durable
        // mid-process (not only after process exit).
        let other = Store::open(&path).unwrap();
        assert_eq!(other.events("run-a").unwrap().len(), 2);
    }

    #[test]
    fn reopen_preserves_state_and_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, path) = store(&dir);
        let mut run = fixture("run-1");
        run.status = RunStatus::TimedOut;
        run.finished_at = Some(base() + ChronoDuration::hours(2));
        run.awaiting_stop = true;
        store.save(&run, "timed out").unwrap();
        store
            .set_cursor(
                "nightly",
                base() + ChronoDuration::days(1) + ChronoDuration::seconds(4),
            )
            .unwrap();
        drop(store);

        let reopened = Store::open(&path).unwrap();
        let got = reopened.get("run-1").unwrap().unwrap();
        assert_eq!(got.status, RunStatus::TimedOut);
        assert!(got.awaiting_stop, "awaiting_stop must survive restart");
        assert_eq!(
            got.deadline, run.deadline,
            "deadline must survive restart unchanged"
        );
        assert_eq!(got.target, run.target);
        assert_eq!(got.native_session, run.native_session);
        assert_eq!(
            reopened.cursor("nightly").unwrap(),
            Some(base() + ChronoDuration::days(1) + ChronoDuration::seconds(4))
        );
        assert!(reopened.cursor("other").unwrap().is_none());
    }

    #[test]
    fn tracked_and_blocking_follow_release_and_tab_state() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, _) = store(&dir);

        let mut retained = run_with("run-term", "nightly", RunStatus::Failed, base());
        retained.released = true;
        retained.finished_at = Some(base());
        retained.target = fixture("x").target.clone();
        store.save(&retained, "cleared but tab kept").unwrap();

        let queued = run_with(
            "run-queued",
            "nightly",
            RunStatus::Queued,
            base() + ChronoDuration::minutes(1),
        );
        store.save(&queued, "queued").unwrap();

        let mut gone = run_with(
            "run-closed",
            "nightly",
            RunStatus::Success,
            base() + ChronoDuration::minutes(2),
        );
        gone.released = false;
        gone.tab_closed = true;
        gone.target = Some(fixture("y").target.unwrap());
        store.save(&gone, "done").unwrap();

        // Released, tab already closed, but the stop signal has not settled:
        // the run still holds its execution slot and must stay tracked.
        let mut settling = run_with(
            "run-stopping",
            "nightly",
            RunStatus::TimedOut,
            base() + ChronoDuration::minutes(3),
        );
        settling.released = true;
        settling.tab_closed = true;
        settling.awaiting_stop = true;
        store.save(&settling, "interrupt sent").unwrap();

        let mut foreign = run_with("run-other", "other", RunStatus::Failed, base());
        foreign.released = false;
        store.save(&foreign, "failed").unwrap();

        let tracked: Vec<String> = store
            .tracked()
            .unwrap()
            .iter()
            .map(|r| r.id.clone())
            .collect();
        assert_eq!(
            tracked,
            ["run-term", "run-other", "run-queued", "run-stopping"],
            "released+retained tab, queued and awaiting-stop runs must stay tracked"
        );

        let blocking = store.blocking("nightly", None).unwrap().unwrap();
        assert_eq!(
            blocking.id, "run-queued",
            "released failed run must not block"
        );
        assert_eq!(
            store.blocking("other", None).unwrap().unwrap().id,
            "run-other"
        );
        assert!(store.blocking("empty-task", None).unwrap().is_none());
    }

    #[test]
    fn history_orders_newest_first_and_filters() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, _) = store(&dir);
        for (i, id) in ["h1", "h2", "h3"].iter().enumerate() {
            let mut run = run_with(
                id,
                "nightly",
                RunStatus::Success,
                base() + ChronoDuration::seconds(i as i64),
            );
            run.released = true;
            store.save(&run, "done").unwrap();
        }
        store
            .save(
                &run_with(
                    "x1",
                    "other",
                    RunStatus::Missed,
                    base() - ChronoDuration::seconds(1),
                ),
                "missed",
            )
            .unwrap();

        let all: Vec<String> = store
            .history(None, 10)
            .unwrap()
            .iter()
            .map(|r| r.id.clone())
            .collect();
        assert_eq!(all, ["h3", "h2", "h1", "x1"]);
        let one: Vec<String> = store
            .history(Some("nightly"), 2)
            .unwrap()
            .iter()
            .map(|r| r.id.clone())
            .collect();
        assert_eq!(one, ["h3", "h2"]);
        assert!(store.history(Some("nightly"), 0).unwrap().is_empty());
        assert_eq!(
            store
                .outcome_counts(base(), base() + ChronoDuration::seconds(2))
                .unwrap(),
            HashMap::from([("success".to_owned(), 2)])
        );
    }

    #[test]
    fn latest_runs_match_history_order_for_requested_tasks() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, path) = store(&dir);
        let at = base();
        let first = run_with("z-first", "nightly", RunStatus::Failed, at);
        let mut second = run_with("a-second", "nightly", RunStatus::TimedOut, at);
        second.started_at = Some(at + ChronoDuration::seconds(1));
        let mut older = run_with(
            "older",
            "nightly",
            RunStatus::Success,
            at + ChronoDuration::seconds(2),
        );
        older.created_at = at - ChronoDuration::seconds(1);
        let other = run_with("other", "other", RunStatus::Queued, at);
        let removed = run_with("removed", "removed", RunStatus::Success, at);
        for run in [first, second, older, other, removed] {
            store.save(&run, "created").unwrap();
        }
        drop(store);

        let reader = Store::open_readonly(&path).unwrap();
        let latest = reader.latest_runs(["nightly", "other", "missing"]).unwrap();
        assert_eq!(latest.len(), 2);
        assert_eq!(latest["nightly"].status, "timed_out");
        assert_eq!(latest["nightly"].created_at, at);
        assert_eq!(
            latest["nightly"].started_at,
            Some(at + ChronoDuration::seconds(1))
        );
        assert_eq!(latest["other"].status, "queued");
    }

    #[test]
    fn work_branches_are_unique_except_for_empty_names() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, _) = store(&dir);
        for id in ["queued-1", "queued-2"] {
            store
                .save(
                    &run_with(id, "nightly", RunStatus::Queued, base()),
                    "queued",
                )
                .unwrap();
        }
        let mut first = run_with("first", "nightly", RunStatus::Starting, base());
        first.branch = "omp/1791000000-nightly".into();
        store.save(&first, "reserved").unwrap();
        assert!(store.branch_taken("omp/1791000000-nightly").unwrap());
        assert!(!store.branch_taken("omp/1791000000-nightly-2").unwrap());
        let mut second = run_with("second", "other", RunStatus::Starting, base());
        second.branch = first.branch.clone();
        assert!(
            store.save(&second, "duplicate").is_err(),
            "the index rejects a second owner even if a caller skips branch_taken"
        );
    }

    #[test]
    fn previous_v8_history_stays_readable_before_and_after_opening_a_writer() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, path) = store(&dir);
        db.save(&fixture("legacy"), "preserved").unwrap();
        db.conn
            .execute_batch(
                "DROP TABLE follow_ups; DROP TABLE task_memory; \
                ALTER TABLE runs DROP COLUMN approval; ALTER TABLE runs DROP COLUMN loop_state; \
                 DROP TABLE poll_state; DROP TABLE poll_daily; DROP INDEX idx_runs_polled; \
                 ALTER TABLE runs DROP COLUMN polled; \
                DROP TABLE notification_outbox;",
            )
            .unwrap();
        drop(db);
        let reader = Store::open_readonly(&path).unwrap();
        assert_eq!(reader.events("legacy").unwrap()[0]["reason"], "preserved");
        assert!(reader.get("legacy").unwrap().unwrap().approval.is_none());
        assert!(reader.get("legacy").unwrap().unwrap().loop_state.is_none());
        assert!(!reader.get("legacy").unwrap().unwrap().polled);
        assert!(reader.poll_states().unwrap().is_empty());
        assert!(reader.poll_stats(base().date_naive()).unwrap().is_empty());
        let sample = reader
            .launch_history(timeline::Sampled::Occurrences, ["nightly"], base(), 10)
            .unwrap();
        assert!(sample.is_empty());
        let page = reader
            .history_page(
                &history::HistoryQuery {
                    fields: Some(vec!["id".into(), "approval".into(), "polled".into()]),
                    limit: 1,
                    ..Default::default()
                },
                |run| Ok(serde_json::to_value(run)?),
            )
            .unwrap();
        assert_eq!(
            page["runs"],
            serde_json::json!([{"id":"legacy","approval":null,"polled":false}])
        );
        assert!(!continuity::available(&reader.conn).unwrap());
        drop(reader);

        let writer = Store::open(&path).unwrap();
        assert_eq!(writer.events("legacy").unwrap()[0]["reason"], "preserved");
        assert!(writer.get("legacy").unwrap().unwrap().approval.is_none());
        assert!(writer.get("legacy").unwrap().unwrap().loop_state.is_none());
        assert!(!writer.get("legacy").unwrap().unwrap().polled);
        writer.record_poll("nightly", base(), false).unwrap();
        assert_eq!(
            writer.poll_stats(base().date_naive()).unwrap()["nightly"].checks,
            1
        );
        assert_eq!(writer.outbox_status(Utc::now()).unwrap()["pending"], 0);
        assert!(writer.due_follow_ups(Utc::now()).unwrap().is_empty());
        writer.conn.execute_batch("DROP TABLE task_memory").unwrap();
        // A missing half of the extension is damage, not a fresh database.
        assert!(Store::open(&path).is_err());
        assert!(Store::open_readonly(&path).is_err());
    }

    #[test]
    fn unsupported_schema_versions_leave_history_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, path) = store(&dir);
        store.save(&fixture("run-1"), "created").unwrap();
        drop(store);

        let conn = Connection::open(&path).unwrap();
        for version in (1..SCHEMA_VERSION).chain([99]) {
            conn.pragma_update(None, "user_version", version).unwrap();
            assert!(Store::open(&path).is_err());
            assert!(Store::open_readonly(&path).is_err());
            assert_eq!(user_version(&conn).unwrap(), version);
        }
        conn.pragma_update(None, "user_version", SCHEMA_VERSION)
            .unwrap();
        let reader = Store::open_readonly(&path).unwrap();
        assert_eq!(reader.events("run-1").unwrap()[0]["reason"], "created");
    }

    #[test]
    fn corruption_surfaces_as_error_not_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite3");
        {
            let mut store = Store::open(&path).unwrap();
            store.save(&fixture("run-1"), "created").unwrap();
        }
        // Break the schema behind the store's back: reopening must fail.
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("PRAGMA writable_schema = ON; DROP TABLE events;")
                .unwrap();
        }
        let store = Store::open(&path);
        assert!(
            store.is_err(),
            "a database missing required tables must fail open"
        );

        // Dropping a table out from under a live handle must error on read,
        // never silently read as empty.
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(SCHEMA).unwrap();
        }
        let mut store = Store::open(&path).unwrap();
        store.save(&fixture("run-1"), "created").unwrap();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("DROP TABLE events;").unwrap();
        }
        assert!(
            store.events("run-1").is_err(),
            "missing table must error, not read as empty"
        );
        assert!(
            store.get("run-1").unwrap().is_some(),
            "runs table still intact"
        );
    }

    #[test]
    fn readonly_opens_beside_writer_and_releases_locks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite3");
        let mut writer = Store::open(&path).unwrap();
        writer.save(&fixture("run-1"), "created").unwrap();
        writer.set_cursor("nightly", base()).unwrap();

        let reader = Store::open_readonly(&path).unwrap();
        assert_eq!(
            reader.get("run-1").unwrap().unwrap().status,
            RunStatus::Working
        );
        assert_eq!(reader.cursor("nightly").unwrap(), Some(base()));

        // Writer keeps working while a reader holds the database open (WAL).
        let mut run = fixture("run-1");
        run.status = RunStatus::Success;
        run.released = true;
        writer.save(&run, "finished").unwrap();
        assert_eq!(
            reader.get("run-1").unwrap().unwrap().status,
            RunStatus::Success
        );

        // Dropping handles releases locks: a fresh exclusive writer proceeds.
        drop(reader);
        drop(writer);
        let mut again = Store::open(&path).unwrap();
        again
            .set_cursor("nightly", base() + ChronoDuration::seconds(1))
            .unwrap();
        assert_eq!(
            again.cursor("nightly").unwrap().unwrap(),
            base() + ChronoDuration::seconds(1)
        );
    }

    #[test]
    fn readonly_refuses_missing_or_uninitialized_state_without_creating_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("never-created.sqlite3");
        assert!(Store::open_readonly(&path).is_err());
        assert!(!path.exists());
        std::fs::write(&path, "").unwrap();
        assert!(Store::open_readonly(&path).is_err());
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
    }

    #[test]
    fn initialization_refuses_an_unversioned_nonempty_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("foreign.sqlite3");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE unrelated (value TEXT); INSERT INTO unrelated VALUES ('preserve');",
        )
        .unwrap();
        drop(conn);
        assert!(Store::open(&path).is_err());
        let conn = Connection::open(&path).unwrap();
        let value: String = conn
            .query_row("SELECT value FROM unrelated", [], |row| row.get(0))
            .unwrap();
        assert_eq!(value, "preserve");
        assert_eq!(user_version(&conn).unwrap(), 0);
    }
}
