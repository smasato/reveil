//! Durable SQLite runtime and history store.
//!
//! Run state, its audit event and scheduler cursors are stored durably.
//! Unsupported schemas and corruption are errors, never empty history.

use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, TimeZone, Utc};
use eyre::{Context, Result, eyre};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::model::{LockRecord, NativeSession, Override, RunRecord, RunStatus, TernTarget};

/// On-disk schema generation. Bump only with a deliberate migration; opening
/// a database written by a newer build is a hard error, never a reset.
const SCHEMA_VERSION: u32 = 8;

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) enum RunSelection {
    History,
    Resumable,
    Interruptible,
    Clearable,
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
    rescheduled INTEGER NOT NULL DEFAULT 0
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

/// Version 1 stored a per-run ULID branch at queue time and let the agent
/// create the worktree; version 2 records the daemon-created worktree and
/// guarantees work branch uniqueness across all runs.
const MIGRATE_V1_TO_V2: &str = "\
ALTER TABLE runs ADD COLUMN worktree TEXT;
ALTER TABLE runs ADD COLUMN cleanup TEXT;
CREATE UNIQUE INDEX IF NOT EXISTS idx_runs_branch ON runs (branch) WHERE branch != '';";

/// Columns added by version 2; a version-1 database lacks exactly these.
const V2_COLUMNS: &[&str] = &["worktree", "cleanup"];

/// Version 3 keeps the first segment's start next to the current one.
const MIGRATE_V2_TO_V3: &str = "ALTER TABLE runs ADD COLUMN first_started_at INTEGER;";

/// Columns added by version 3; a version-2 database lacks exactly these.
const V3_COLUMNS: &[&str] = &["first_started_at"];

/// Version 4 adds named locks that active runs hold for shared resources.
const MIGRATE_V3_TO_V4: &str = "\
CREATE TABLE IF NOT EXISTS locks (
    name TEXT PRIMARY KEY,
    run_id TEXT NOT NULL REFERENCES runs (id),
    acquired_at INTEGER NOT NULL
);";

/// Version 5 keeps the state preflight checks reported for each run.
const MIGRATE_V4_TO_V5: &str = "ALTER TABLE runs ADD COLUMN preflight_key TEXT;";

/// Columns added by version 5; a version-4 database lacks exactly these.
const V5_COLUMNS: &[&str] = &["preflight_key"];

/// Version 6 adds one-time next-run overrides and marks the runs they start.
const MIGRATE_V5_TO_V6: &str = "\
ALTER TABLE runs ADD COLUMN rescheduled INTEGER NOT NULL DEFAULT 0;
CREATE TABLE IF NOT EXISTS overrides (
    task_id TEXT PRIMARY KEY,
    due_at INTEGER NOT NULL,
    source_run TEXT REFERENCES runs (id),
    reason TEXT,
    created_at INTEGER NOT NULL,
    schedule TEXT NOT NULL
);";

/// Columns added by version 6; a version-5 database lacks exactly these.
const V6_COLUMNS: &[&str] = &["rescheduled"];

/// Version 7 recorded which execution backend ran each run. The default is
/// the one backend every earlier run used.
const MIGRATE_V6_TO_V7: &str = "ALTER TABLE runs ADD COLUMN backend TEXT NOT NULL DEFAULT 'herdr';";

/// Columns added by version 7; a version-6 database lacks exactly these.
const V7_COLUMNS: &[&str] = &["backend"];

/// Version 8 runs every task in Tern and drops the two columns that said
/// where a run ran. The stored target of a Herdr run has a shape this build
/// no longer reads, so it is cleared; the run's status, summary and events
/// stay as history.
const MIGRATE_V7_TO_V8: &str = "\
UPDATE runs SET target = NULL WHERE backend = 'herdr';
ALTER TABLE runs DROP COLUMN backend;
ALTER TABLE runs DROP COLUMN herdr_session;";

/// Columns dropped by version 8: `herdr_session` from every earlier version
/// and `backend` from version 7.
const V8_DROPPED_COLUMNS: &[&str] = &["herdr_session", "backend"];

/// The Herdr runs a version-7 database still tracks, by the condition
/// [`Store::tracked`] had in that version.
const V7_TRACKED_HERDR_RUNS: &str = "\
SELECT id FROM runs WHERE backend = 'herdr' AND (
    (blocked = 1 AND released = 0)
    OR awaiting_stop = 1
    OR (target IS NOT NULL AND tab_closed = 0)
) ORDER BY scheduled_at ASC, rowid ASC";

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
];

fn run_projection() -> &'static str {
    static PROJECTION: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| RUN_COLUMNS.join(", "));
    &PROJECTION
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
    serde_json::from_value(serde_json::Value::String(raw.to_string()))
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
    transaction
        .pragma_update(None, "user_version", SCHEMA_VERSION)
        .wrap_err("record schema version")?;
    transaction
        .commit()
        .wrap_err("commit schema initialization")
}

/// Upgrade a verified version-1 database to version 2. Existing branch values
/// are unique ULID names, so the unique index cannot reject them.
fn migrate_v1(conn: &Connection) -> Result<()> {
    check_tables(conn, 1)?;
    let v1_columns: Vec<&str> = v7_columns()
        .into_iter()
        .filter(|name| {
            !V2_COLUMNS.contains(name)
                && !V3_COLUMNS.contains(name)
                && !V5_COLUMNS.contains(name)
                && !V6_COLUMNS.contains(name)
                && !V7_COLUMNS.contains(name)
        })
        .collect();
    check_runs_columns(conn, &v1_columns)?;
    let transaction = conn
        .unchecked_transaction()
        .wrap_err("begin schema migration")?;
    transaction
        .execute_batch(MIGRATE_V1_TO_V2)
        .wrap_err("migrate schema v1 to v2")?;
    transaction
        .pragma_update(None, "user_version", 2)
        .wrap_err("record schema version")?;
    transaction.commit().wrap_err("commit schema migration")
}

/// Upgrade a verified version-2 database to version 3. The first start of
/// existing runs is recovered from their audit events, which snapshot the
/// whole record on every save; runs without such an event fall back to
/// their current `started_at`.
fn migrate_v2(conn: &Connection) -> Result<()> {
    check_tables(conn, 2)?;
    let v2_columns: Vec<&str> = v7_columns()
        .into_iter()
        .filter(|name| {
            !V3_COLUMNS.contains(name)
                && !V5_COLUMNS.contains(name)
                && !V6_COLUMNS.contains(name)
                && !V7_COLUMNS.contains(name)
        })
        .collect();
    check_runs_columns(conn, &v2_columns)?;
    let transaction = conn
        .unchecked_transaction()
        .wrap_err("begin schema migration")?;
    transaction
        .execute_batch(MIGRATE_V2_TO_V3)
        .wrap_err("migrate schema v2 to v3")?;
    let mut first = std::collections::HashMap::<String, i64>::new();
    {
        let mut events = transaction
            .prepare("SELECT run_id, data FROM events ORDER BY id")
            .wrap_err("read events for migration")?;
        let rows = events
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .wrap_err("query events for migration")?;
        for row in rows {
            let (run_id, data) = row.wrap_err("read event for migration")?;
            if first.contains_key(&run_id) {
                continue;
            }
            let event: serde_json::Value = decode_json(&data, "event")?;
            let started = &event["run"]["started_at"];
            if started.is_null() {
                continue;
            }
            let started: DateTime<Utc> = serde_json::from_value(started.clone())
                .wrap_err_with(|| format!("event of run {run_id} has an invalid started_at"))?;
            first.insert(run_id, encode_time(started));
        }
    }
    for (run_id, started) in &first {
        transaction
            .execute(
                "UPDATE runs SET first_started_at = ?1 WHERE id = ?2",
                params![started, run_id],
            )
            .wrap_err("backfill first_started_at")?;
    }
    transaction
        .execute(
            "UPDATE runs SET first_started_at = started_at WHERE first_started_at IS NULL",
            [],
        )
        .wrap_err("backfill first_started_at from started_at")?;
    transaction
        .pragma_update(None, "user_version", 3)
        .wrap_err("record schema version")?;
    transaction.commit().wrap_err("commit schema migration")
}

/// Upgrade a verified version-3 database to version 4 (empty lock table).
fn migrate_v3(conn: &Connection) -> Result<()> {
    check_tables(conn, 3)?;
    check_runs_columns(conn, &v4_columns())?;
    let transaction = conn
        .unchecked_transaction()
        .wrap_err("begin schema migration")?;
    transaction
        .execute_batch(MIGRATE_V3_TO_V4)
        .wrap_err("migrate schema v3 to v4")?;
    transaction
        .pragma_update(None, "user_version", 4)
        .wrap_err("record schema version")?;
    transaction.commit().wrap_err("commit schema migration")
}

/// Upgrade a verified version-4 database to version 5. Existing runs have no
/// preflight key, so the first keyed run of each task always starts omp.
fn migrate_v4(conn: &Connection) -> Result<()> {
    check_tables(conn, 4)?;
    check_runs_columns(conn, &v4_columns())?;
    let transaction = conn
        .unchecked_transaction()
        .wrap_err("begin schema migration")?;
    transaction
        .execute_batch(MIGRATE_V4_TO_V5)
        .wrap_err("migrate schema v4 to v5")?;
    transaction
        .pragma_update(None, "user_version", 5)
        .wrap_err("record schema version")?;
    transaction.commit().wrap_err("commit schema migration")
}

/// Upgrade a verified version-5 database to version 6. Existing runs were
/// all started by the regular schedule or by hand, and no override exists.
fn migrate_v5(conn: &Connection) -> Result<()> {
    check_tables(conn, 5)?;
    let v5_columns: Vec<&str> = v7_columns()
        .into_iter()
        .filter(|name| !V6_COLUMNS.contains(name) && !V7_COLUMNS.contains(name))
        .collect();
    check_runs_columns(conn, &v5_columns)?;
    let transaction = conn
        .unchecked_transaction()
        .wrap_err("begin schema migration")?;
    transaction
        .execute_batch(MIGRATE_V5_TO_V6)
        .wrap_err("migrate schema v5 to v6")?;
    transaction
        .pragma_update(None, "user_version", 6)
        .wrap_err("record schema version")?;
    transaction.commit().wrap_err("commit schema migration")
}

/// Upgrade a verified version-6 database to version 7. The column default
/// records where every existing run ran.
fn migrate_v6(conn: &Connection) -> Result<()> {
    check_tables(conn, 6)?;
    let v6_columns: Vec<&str> = v7_columns()
        .into_iter()
        .filter(|name| !V7_COLUMNS.contains(name))
        .collect();
    check_runs_columns(conn, &v6_columns)?;
    let transaction = conn
        .unchecked_transaction()
        .wrap_err("begin schema migration")?;
    transaction
        .execute_batch(MIGRATE_V6_TO_V7)
        .wrap_err("migrate schema v6 to v7")?;
    transaction
        .pragma_update(None, "user_version", 7)
        .wrap_err("record schema version")?;
    transaction.commit().wrap_err("commit schema migration")
}

/// Upgrade a verified version-7 database to version 8. Refuses, changing
/// nothing, while a Herdr run is still tracked: this build could neither
/// observe nor stop it.
fn migrate_v7(conn: &Connection) -> Result<()> {
    check_tables(conn, 7)?;
    check_runs_columns(conn, &v7_columns())?;
    let transaction = conn
        .unchecked_transaction()
        .wrap_err("begin schema migration")?;
    let tracked = transaction
        .prepare(V7_TRACKED_HERDR_RUNS)
        .wrap_err("inspect tracked Herdr runs")?
        .query_map([], |row| row.get(0))
        .wrap_err("read tracked Herdr runs")?
        .collect::<rusqlite::Result<Vec<String>>>()
        .wrap_err("collect tracked Herdr runs")?;
    if !tracked.is_empty() {
        return Err(eyre!(
            "cannot upgrade the database to schema v{SCHEMA_VERSION}: Herdr run(s) {} are still tracked, and this build runs only Tern. \
             Finish or clear them and close their tabs with the previous reveil version, then start this one again",
            tracked.join(", ")
        ));
    }
    transaction
        .execute_batch(MIGRATE_V7_TO_V8)
        .wrap_err("migrate schema v7 to v8")?;
    transaction
        .pragma_update(None, "user_version", SCHEMA_VERSION)
        .wrap_err("record schema version")?;
    transaction.commit().wrap_err("commit schema migration")
}

/// Run columns of versions 3 and 4, which share the runs layout.
fn v4_columns() -> Vec<&'static str> {
    v7_columns()
        .into_iter()
        .filter(|name| {
            !V5_COLUMNS.contains(name) && !V6_COLUMNS.contains(name) && !V7_COLUMNS.contains(name)
        })
        .collect()
}

/// Run columns of version 7: the current ones and those version 8 dropped.
/// Earlier layouts are this one without the columns added since.
fn v7_columns() -> Vec<&'static str> {
    RUN_COLUMNS
        .iter()
        .chain(V8_DROPPED_COLUMNS)
        .copied()
        .collect()
}

/// The tables, columns and branch uniqueness index the current schema requires.
fn check_required_schema(conn: &Connection) -> Result<()> {
    check_tables(conn, SCHEMA_VERSION)?;
    check_runs_columns(conn, RUN_COLUMNS)?;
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
    Ok(())
}

fn check_tables(conn: &Connection, version: u32) -> Result<()> {
    let tables: &[&str] = if version >= 6 {
        &["runs", "events", "cursors", "locks", "overrides"]
    } else if version >= 4 {
        &["runs", "events", "cursors", "locks"]
    } else {
        &["runs", "events", "cursors"]
    };
    for table in tables {
        let count: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                [table],
                |row| row.get(0),
            )
            .wrap_err("inspect sqlite_master")?;
        if count == 0 {
            return Err(eyre!(
                "database declares schema v{version} but table {table:?} is missing"
            ));
        }
    }
    Ok(())
}

/// A runs table stamped with a known version but missing columns that
/// version persists is corruption, not an empty history.
fn check_runs_columns(conn: &Connection, required: &[&str]) -> Result<()> {
    let declared: Vec<String> = conn
        .prepare("SELECT name FROM pragma_table_info('runs')")
        .wrap_err("inspect runs columns")?
        .query_map([], |row| row.get(0))
        .wrap_err("read runs columns")?
        .collect::<rusqlite::Result<Vec<String>>>()
        .wrap_err("collect runs columns")?;
    let missing: Vec<&str> = required
        .iter()
        .copied()
        .filter(|name| !declared.iter().any(|d| d == name))
        .collect();
    if missing.is_empty() {
        Ok(())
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
    })
}

/// SQLite-backed durable store. Single writer (the daemon) by contract; WAL
/// allows read-only CLI readers alongside it.
pub struct Store {
    conn: Connection,
}

impl Store {
    /// Open (creating and migrating as needed) a writable store at `path`.
    /// Refuses databases from a newer or inconsistent schema instead of
    /// silently resetting them.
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

        match user_version(&conn)? {
            0 => {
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
                check_required_schema(&conn)?;
            }
            1 => {
                migrate_v1(&conn)?;
                migrate_v2(&conn)?;
                migrate_v3(&conn)?;
                migrate_v4(&conn)?;
                migrate_v5(&conn)?;
                migrate_v6(&conn)?;
                migrate_v7(&conn)?;
                check_required_schema(&conn)?;
            }
            2 => {
                migrate_v2(&conn)?;
                migrate_v3(&conn)?;
                migrate_v4(&conn)?;
                migrate_v5(&conn)?;
                migrate_v6(&conn)?;
                migrate_v7(&conn)?;
                check_required_schema(&conn)?;
            }
            3 => {
                migrate_v3(&conn)?;
                migrate_v4(&conn)?;
                migrate_v5(&conn)?;
                migrate_v6(&conn)?;
                migrate_v7(&conn)?;
                check_required_schema(&conn)?;
            }
            4 => {
                migrate_v4(&conn)?;
                migrate_v5(&conn)?;
                migrate_v6(&conn)?;
                migrate_v7(&conn)?;
                check_required_schema(&conn)?;
            }
            5 => {
                migrate_v5(&conn)?;
                migrate_v6(&conn)?;
                migrate_v7(&conn)?;
                check_required_schema(&conn)?;
            }
            6 => {
                migrate_v6(&conn)?;
                migrate_v7(&conn)?;
                check_required_schema(&conn)?;
            }
            7 => {
                migrate_v7(&conn)?;
                check_required_schema(&conn)?;
            }
            SCHEMA_VERSION => check_required_schema(&conn)?,
            other => {
                return Err(eyre!(
                    "{} uses unsupported schema version {other} (this build understands {SCHEMA_VERSION}); refusing to touch it",
                    path.display()
                ));
            }
        }
        conn.pragma_update(None, "journal_mode", "WAL")
            .wrap_err("enable WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")
            .wrap_err("enable foreign keys")?;
        conn.pragma_update(None, "synchronous", "FULL")
            .wrap_err("set synchronous")?;
        Ok(Store { conn })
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
        conn.busy_timeout(BUSY_TIMEOUT)
            .wrap_err("set busy timeout")?;
        let version = user_version(&conn)?;
        if version != SCHEMA_VERSION {
            return Err(eyre!(
                "{} uses unsupported schema version {version} (this build understands {SCHEMA_VERSION}); restart the daemon with this build to migrate it",
                path.display()
            ));
        }
        check_required_schema(&conn)?;
        Ok(Store { conn })
    }

    /// Persist the full run record and append an audit event for this state
    /// transition in one transaction: either both land or neither does.
    pub fn save(&mut self, run: &RunRecord, reason: &str) -> Result<()> {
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
        let artifacts = json_string(&run.artifacts, "run.artifacts")?;
        let event = json_string(
            &serde_json::json!({
                "at": run.updated_at,
                "reason": reason,
                "status": run.status,
                "run": run,
            }),
            "event",
        )?;
        // A savepoint, so a save can join a caller's `atomically` block.
        let tx = self.conn.savepoint().wrap_err("begin save transaction")?;
        tx.execute(
            "INSERT INTO runs (id, task_id, scheduled_at, created_at, updated_at, \
             started_at, finished_at, status, repo, timeout_secs, branch, \
             worktree, cleanup, \
             result_path, target, native_session, deadline, summary, artifacts, released, \
             prompt_submitted, saw_activity, tab_closed, segment, report_stamp, awaiting_stop, manual, interrupt_sent, \
             first_started_at, preflight_key, rescheduled) \
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28,?29,?30,?31) \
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
             rescheduled=excluded.rescheduled",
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
            ],
        )
        .wrap_err("insert run row")?;
        tx.execute(
            "INSERT INTO events (run_id, at, reason, data) VALUES (?1, ?2, ?3, ?4)",
            params![run.id, encode_time(run.updated_at), reason, event],
        )
        .wrap_err("insert run event")?;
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
                &format!("SELECT {} FROM runs WHERE id = ?1", run_projection()),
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
    ) -> Result<Vec<(String, String, RunStatus)>> {
        let order = match selection {
            RunSelection::History => "created_at DESC, rowid DESC",
            _ => "scheduled_at ASC, rowid ASC",
        };
        let condition = match selection {
            RunSelection::History => "1",
            RunSelection::Resumable => {
                "native_session IS NOT NULL AND worktree IS NOT NULL AND awaiting_stop = 0
                 AND (status IN ('failed','interrupted','timed_out','unknown')
                      OR (status = 'attention' AND finished_at IS NOT NULL))"
            }
            RunSelection::Interruptible => {
                "awaiting_stop = 0 AND (status = 'queued' OR
                 (status IN ('starting','working','attention') AND finished_at IS NULL AND tab_closed = 0))"
            }
            RunSelection::Clearable => {
                "blocked = 1 AND released = 0 AND awaiting_stop = 0
                 AND status NOT IN ('queued','starting','working')
                 AND (status != 'attention' OR finished_at IS NOT NULL)"
            }
            RunSelection::Running => "status IN ('starting','working')",
        };
        let mut stmt = self.conn.prepare(&format!(
            "SELECT id, task_id, status FROM runs WHERE ({condition})
             AND (?1 = '' OR instr(id, ?1) = 1) ORDER BY {order}"
        ))?;
        let mut rows = stmt.query([prefix])?;
        let mut choices = Vec::new();
        while let Some(row) = rows.next()? {
            choices.push((
                row.get(0)?,
                row.get(1)?,
                decode_status(row.get_ref(2)?.as_str()?)?,
            ));
        }
        Ok(choices)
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
                run_projection(),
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

    /// Active or blocked runs and retained terminals that can be resumed manually.
    pub fn tracked(&self) -> Result<Vec<RunRecord>> {
        let mut stmt = self
            .conn
            .prepare(&format!(
                "SELECT {} FROM runs \
                 WHERE (blocked = 1 AND released = 0) OR awaiting_stop = 1 \
                 OR (target IS NOT NULL AND tab_closed = 0) \
                 ORDER BY scheduled_at ASC, rowid ASC",
                run_projection()
            ))
            .wrap_err("prepare tracked query")?;
        let mapped = stmt
            .query_map([], run_from_row)
            .wrap_err("run tracked query")?;
        mapped
            .collect::<rusqlite::Result<Vec<_>>>()
            .wrap_err("read tracked runs")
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
                    run_projection()
                ),
                params![task_id, except],
                run_from_row,
            )
            .optional()
            .wrap_err("read blocking run")
    }

    /// The newest run of `task_id`, other than `except`, that recorded a
    /// preflight key.
    pub fn last_keyed(&self, task_id: &str, except: &str) -> Result<Option<RunRecord>> {
        self.conn
            .query_row(
                &format!(
                    "SELECT {} FROM runs \
                     WHERE task_id = ?1 AND id != ?2 AND preflight_key IS NOT NULL \
                     ORDER BY created_at DESC, rowid DESC LIMIT 1",
                    run_projection()
                ),
                params![task_id, except],
                run_from_row,
            )
            .optional()
            .wrap_err("read last keyed run")
    }

    /// The newest run of `task_id` created at or after `since` that has,
    /// for each of `prefixes`, an event whose reason starts with it.
    pub fn last_with_events(
        &self,
        task_id: &str,
        since: DateTime<Utc>,
        prefixes: [&str; 2],
    ) -> Result<Option<RunRecord>> {
        self.conn
            .query_row(
                &format!(
                    "SELECT {} FROM runs \
                     WHERE task_id = ?1 AND created_at >= ?2 \
                     AND EXISTS (SELECT 1 FROM events WHERE run_id = runs.id \
                     AND substr(reason, 1, length(?3)) = ?3) \
                     AND EXISTS (SELECT 1 FROM events WHERE run_id = runs.id \
                     AND substr(reason, 1, length(?4)) = ?4) \
                     ORDER BY created_at DESC, rowid DESC LIMIT 1",
                    run_projection()
                ),
                params![task_id, encode_time(since), prefixes[0], prefixes[1]],
                run_from_row,
            )
            .optional()
            .wrap_err("read last run with events")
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
        let event = json_string(
            &serde_json::json!({"at": at, "reason": reason, "data": data}),
            "event",
        )?;
        self.conn
            .execute(
                "INSERT INTO events (run_id, at, reason, data) VALUES (?1, ?2, ?3, ?4)",
                params![run_id, encode_time(at), reason, event],
            )
            .wrap_err("insert run note")?;
        Ok(())
    }

    /// `(task_id, reason)` of the events since `since` whose reason starts
    /// with `prefix`, oldest first.
    pub fn event_reasons(
        &self,
        prefix: &str,
        since: DateTime<Utc>,
    ) -> Result<Vec<(String, String)>> {
        self.conn
            .prepare(
                "SELECT runs.task_id, events.reason FROM events \
                 JOIN runs ON runs.id = events.run_id \
                 WHERE events.at >= ?2 AND substr(events.reason, 1, length(?1)) = ?1 \
                 ORDER BY events.id",
            )
            .wrap_err("prepare event reasons query")?
            .query_map(params![prefix, encode_time(since)], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .wrap_err("run event reasons query")?
            .collect::<rusqlite::Result<Vec<_>>>()
            .wrap_err("read event reasons")
    }

    /// Whether `run_id` has an event whose reason starts with `prefix`.
    pub fn run_has_event(&self, run_id: &str, prefix: &str) -> Result<bool> {
        self.conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM events WHERE run_id = ?1 \
                 AND substr(reason, 1, length(?2)) = ?2)",
                params![run_id, prefix],
                |row| row.get(0),
            )
            .wrap_err("query run events")
    }

    /// Every saved next-run override, by task.
    pub fn overrides(&self) -> Result<Vec<Override>> {
        self.conn
            .prepare(
                "SELECT task_id, due_at, source_run, reason, created_at, schedule \
                 FROM overrides ORDER BY task_id",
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
            .prepare("SELECT name, run_id, acquired_at FROM locks ORDER BY name")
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
            .execute(
                "DELETE FROM locks WHERE run_id NOT IN \
                 (SELECT id FROM runs WHERE status IN ('starting', 'working'))",
                [],
            )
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
            repo: PathBuf::from("/Users/smasato/dev/repo"),
            timeout_secs: 7200,
            branch: "omp/1791000004-nightly".into(),
            worktree: Some(PathBuf::from(
                "/Users/smasato/dev/repo.omp-1791000004-nightly",
            )),
            cleanup: None,
            result_path: PathBuf::from("/Users/smasato/.local/state/reveil/runs/run-1/result.json"),
            target: Some(TernTarget {
                window: String::new(),
                session: "reveil".into(),
                launch_id: "01launch".into(),
                launch_dir: PathBuf::from(
                    "/Users/smasato/.local/state/reveil/runs/run-1/launches/01launch",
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
            preflight_key: Some("pino 10.4.0>10.4.1~".into()),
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
    }

    /// The version-1 `runs` layout, as written by earlier builds.
    const V1_SCHEMA: &str = "\
CREATE TABLE runs (
    id TEXT PRIMARY KEY, task_id TEXT NOT NULL, scheduled_at INTEGER NOT NULL,
    created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, started_at INTEGER,
    finished_at INTEGER, status TEXT NOT NULL,
    blocked INTEGER NOT NULL GENERATED ALWAYS AS (
        status IN ('queued','starting','working','attention','failed','timed_out','interrupted','unknown')
    ) VIRTUAL,
    repo TEXT NOT NULL, timeout_secs INTEGER NOT NULL, herdr_session TEXT NOT NULL,
    branch TEXT NOT NULL, result_path TEXT NOT NULL, target TEXT, native_session TEXT,
    deadline INTEGER, summary TEXT, artifacts TEXT NOT NULL,
    released INTEGER NOT NULL DEFAULT 0, prompt_submitted INTEGER NOT NULL DEFAULT 0,
    saw_activity INTEGER NOT NULL DEFAULT 0, tab_closed INTEGER NOT NULL DEFAULT 0,
    segment INTEGER NOT NULL DEFAULT 1, report_stamp TEXT,
    awaiting_stop INTEGER NOT NULL DEFAULT 0, manual INTEGER NOT NULL DEFAULT 0,
    interrupt_sent INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE events (id INTEGER PRIMARY KEY AUTOINCREMENT, run_id TEXT NOT NULL REFERENCES runs (id),
    at INTEGER NOT NULL, reason TEXT NOT NULL, data TEXT NOT NULL);
CREATE TABLE cursors (task_id TEXT PRIMARY KEY, value INTEGER NOT NULL);
INSERT INTO runs (id, task_id, scheduled_at, created_at, updated_at, status, repo,
    timeout_secs, herdr_session, branch, result_path, artifacts)
    VALUES ('old', 'nightly', 0, 0, 0, 'success', '/repo', 60, 'default',
    'reveil/nightly/01old', '/tmp/r.json', '[]');
PRAGMA user_version = 1;";

    #[test]
    fn version_one_history_migrates_and_work_branches_stay_unique() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite3");
        Connection::open(&path)
            .unwrap()
            .execute_batch(V1_SCHEMA)
            .unwrap();
        assert!(
            Store::open_readonly(&path).is_err(),
            "readers never migrate"
        );
        let store = Store::open(&path).unwrap();
        let old = store.get("old").unwrap().unwrap();
        assert_eq!(old.branch, "reveil/nightly/01old");
        assert!(old.worktree.is_none() && old.cleanup.is_none());
        drop(store);
        let mut store = Store::open(&path).unwrap();
        assert_eq!(user_version(&store.conn).unwrap(), SCHEMA_VERSION);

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
    fn version_two_history_recovers_the_first_start_of_resumed_runs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite3");
        let first = base() + ChronoDuration::minutes(1);
        let resumed = base() + ChronoDuration::hours(5);
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(V1_SCHEMA).unwrap();
            migrate_v1(&conn).unwrap();
            assert_eq!(user_version(&conn).unwrap(), 2);
            conn.execute(
                // The failed run was cleared: one that still blocked its task
                // would stop the upgrade at version 7.
                "INSERT INTO runs (id, task_id, scheduled_at, created_at, updated_at, started_at, \
                 status, released, repo, timeout_secs, herdr_session, branch, result_path, artifacts) \
                 VALUES ('resumed', 'nightly', 0, 0, 0, ?1, 'success', 0, '/repo', 60, 'default', \
                 'omp/1-nightly', '/tmp/r.json', '[]'), \
                 ('no-events', 'nightly', 0, 0, 0, ?2, 'failed', 1, '/repo', 60, 'default', \
                 'omp/2-nightly', '/tmp/r.json', '[]')",
                params![encode_time(resumed), encode_time(first)],
            )
            .unwrap();
            for started in [None, Some(first), Some(resumed)] {
                let data = serde_json::json!({ "run": { "started_at": started } }).to_string();
                conn.execute(
                    "INSERT INTO events (run_id, at, reason, data) VALUES ('resumed', 0, 'save', ?1)",
                    [data],
                )
                .unwrap();
            }
        }
        let store = Store::open(&path).unwrap();
        assert_eq!(user_version(&store.conn).unwrap(), SCHEMA_VERSION);
        let run = store.get("resumed").unwrap().unwrap();
        assert_eq!(
            run.started_at,
            Some(resumed),
            "current segment start is kept"
        );
        assert_eq!(
            run.first_started_at,
            Some(first),
            "first start comes from events"
        );
        let fallback = store.get("no-events").unwrap().unwrap();
        assert_eq!(fallback.first_started_at, Some(first));
        assert!(
            store
                .get("old")
                .unwrap()
                .unwrap()
                .first_started_at
                .is_none()
        );
    }

    #[test]
    fn schema_version_is_enforced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite3");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("CREATE TABLE stray (x); PRAGMA user_version = 99")
                .unwrap();
        }
        assert!(Store::open(&path).is_err());
        assert!(Store::open_readonly(&path).is_err());

        // Version matches but required tables are gone -> still an error.
        let path2 = dir.path().join("half.sqlite3");
        {
            let conn = Connection::open(&path2).unwrap();
            conn.execute_batch("CREATE TABLE runs (id TEXT PRIMARY KEY); PRAGMA user_version = 1")
                .unwrap();
        }
        assert!(Store::open(&path2).is_err());
        assert!(Store::open_readonly(&path2).is_err());
    }

    /// The schema a version-7 build created, with the two columns version 8
    /// drops.
    const V7_SCHEMA: &str = "\
CREATE TABLE runs (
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
    herdr_session TEXT NOT NULL,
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
    backend TEXT NOT NULL DEFAULT 'herdr'
);
CREATE INDEX idx_runs_task_created ON runs (task_id, created_at DESC);
CREATE INDEX idx_runs_task_blocked ON runs (task_id, blocked, released);
CREATE INDEX idx_runs_tracked ON runs (released, tab_closed, awaiting_stop);
CREATE UNIQUE INDEX idx_runs_branch ON runs (branch) WHERE branch != '';
CREATE TABLE events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id TEXT NOT NULL REFERENCES runs (id),
    at INTEGER NOT NULL,
    reason TEXT NOT NULL,
    data TEXT NOT NULL
);
CREATE INDEX idx_events_run ON events (run_id, id);
CREATE TABLE cursors (task_id TEXT PRIMARY KEY, value INTEGER NOT NULL);
CREATE TABLE locks (
    name TEXT PRIMARY KEY,
    run_id TEXT NOT NULL REFERENCES runs (id),
    acquired_at INTEGER NOT NULL
);
CREATE TABLE overrides (
    task_id TEXT PRIMARY KEY,
    due_at INTEGER NOT NULL,
    source_run TEXT REFERENCES runs (id),
    reason TEXT,
    created_at INTEGER NOT NULL,
    schedule TEXT NOT NULL
);
PRAGMA user_version = 7;";

    const HERDR_TARGET: &str = r#"{"server_identity":"dev:1 ino:2 ctime:3","workspace_id":"ws-9","tab_id":"tab-3","pane_id":"pane-4","terminal_id":"42","agent_name":"rv-01arx"}"#;
    const TERN_TARGET: &str = r#"{"window":"","session":"reveil","launch_id":"01launch","launch_dir":"/state/runs/tern-working/launches/01launch"}"#;
    const NATIVE_SESSION: &str =
        r#"{"source":"herdr:omp","agent":"omp","kind":"path","value":"/sessions/run.jsonl"}"#;

    /// A run row of a version-7 database.
    struct V7Run {
        id: &'static str,
        backend: &'static str,
        status: &'static str,
        released: bool,
        tab_closed: bool,
        awaiting_stop: bool,
        target: Option<&'static str>,
    }

    /// Insert `run` as a version-7 build saved it and return the event of
    /// that save, which snapshots the record with its backend and target.
    fn insert_v7(conn: &Connection, run: &V7Run) -> serde_json::Value {
        conn.execute(
            "INSERT INTO runs (id, task_id, scheduled_at, created_at, updated_at, status, repo, \
             timeout_secs, herdr_session, branch, result_path, target, native_session, summary, \
             artifacts, released, tab_closed, awaiting_stop, backend) \
             VALUES (?1, 'nightly', 0, 0, 0, ?2, '/repo', 60, 'default', ?3, '/tmp/r.json', ?4, \
             ?5, ?6, '[]', ?7, ?8, ?9, ?10)",
            params![
                run.id,
                run.status,
                format!("omp/{}", run.id),
                run.target,
                NATIVE_SESSION,
                format!("{} summary", run.id),
                run.released,
                run.tab_closed,
                run.awaiting_stop,
                run.backend,
            ],
        )
        .unwrap();
        let target: Option<serde_json::Value> =
            run.target.map(|raw| serde_json::from_str(raw).unwrap());
        let event = serde_json::json!({
            "at": T0,
            "reason": "saved",
            "status": run.status,
            "run": {
                "id": run.id,
                "backend": run.backend,
                "herdr_session": "default",
                "target": target,
            },
        });
        conn.execute(
            "INSERT INTO events (run_id, at, reason, data) VALUES (?1, 0, 'saved', ?2)",
            params![run.id, event.to_string()],
        )
        .unwrap();
        event
    }

    fn runs_columns(conn: &Connection) -> Vec<String> {
        conn.prepare("SELECT name FROM pragma_table_info('runs')")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    /// The schema version, the schema and every run and event row.
    fn dump(path: &Path) -> Vec<String> {
        let conn = Connection::open(path).unwrap();
        let mut lines = vec![format!("user_version = {}", user_version(&conn).unwrap())];
        for query in [
            "SELECT name, sql FROM sqlite_master ORDER BY name",
            "SELECT * FROM runs ORDER BY id",
            "SELECT * FROM events ORDER BY id",
        ] {
            let mut statement = conn.prepare(query).unwrap();
            let width = statement.column_count();
            let mut rows = statement.query([]).unwrap();
            while let Some(row) = rows.next().unwrap() {
                let cells: Vec<String> = (0..width)
                    .map(|index| {
                        format!("{:?}", row.get::<_, rusqlite::types::Value>(index).unwrap())
                    })
                    .collect();
                lines.push(cells.join(" | "));
            }
        }
        lines
    }

    #[test]
    fn version_seven_history_migrates_and_herdr_runs_lose_only_their_target() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite3");
        let herdr = [
            // Finished normally: never released, and reveil closed its tab.
            V7Run {
                id: "herdr-done",
                backend: "herdr",
                status: "success",
                released: false,
                tab_closed: true,
                awaiting_stop: false,
                target: Some(HERDR_TARGET),
            },
            // Failed, then cleared, and a human closed its tab.
            V7Run {
                id: "herdr-cleared",
                backend: "herdr",
                status: "failed",
                released: true,
                tab_closed: true,
                awaiting_stop: false,
                target: Some(HERDR_TARGET),
            },
            // Never started, so it never had a target.
            V7Run {
                id: "herdr-missed",
                backend: "herdr",
                status: "missed",
                released: true,
                tab_closed: false,
                awaiting_stop: false,
                target: None,
            },
        ];
        let saved: Vec<serde_json::Value> = {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(V7_SCHEMA).unwrap();
            insert_v7(
                &conn,
                &V7Run {
                    id: "tern-working",
                    backend: "tern",
                    status: "working",
                    released: false,
                    tab_closed: false,
                    awaiting_stop: false,
                    target: Some(TERN_TARGET),
                },
            );
            herdr.iter().map(|run| insert_v7(&conn, run)).collect()
        };
        assert!(
            Store::open_readonly(&path).is_err(),
            "readers never migrate"
        );

        let store = Store::open(&path).unwrap();
        assert_eq!(user_version(&store.conn).unwrap(), 8);
        let columns = runs_columns(&store.conn);
        assert!(
            !columns
                .iter()
                .any(|name| name == "backend" || name == "herdr_session"),
            "{columns:?}"
        );
        for (run, event) in herdr.iter().zip(&saved) {
            let migrated = store.get(run.id).unwrap().unwrap();
            assert_eq!(encode_status(migrated.status).unwrap(), run.status);
            assert_eq!(migrated.summary, Some(format!("{} summary", run.id)));
            assert_eq!(migrated.released, run.released, "{}", run.id);
            assert_eq!(migrated.tab_closed, run.tab_closed, "{}", run.id);
            assert!(migrated.native_session.is_some(), "{}", run.id);
            assert_eq!(migrated.target, None, "{}", run.id);
            // The event still shows the record as version 7 saved it.
            assert_eq!(
                store.events(run.id).unwrap(),
                std::slice::from_ref(event),
                "{}",
                run.id
            );
        }
        let tern = store.get("tern-working").unwrap().unwrap();
        assert_eq!(tern.status, RunStatus::Working);
        assert_eq!(
            tern.target,
            Some(TernTarget {
                window: String::new(),
                session: "reveil".into(),
                launch_id: "01launch".into(),
                launch_dir: PathBuf::from("/state/runs/tern-working/launches/01launch"),
            })
        );
        let ids = |runs: Vec<RunRecord>| runs.into_iter().map(|run| run.id).collect::<Vec<_>>();
        assert_eq!(ids(store.tracked().unwrap()), ["tern-working"]);
        assert_eq!(store.history(None, 10).unwrap().len(), 4);
        drop(store);
        let reader = Store::open_readonly(&path).unwrap();
        assert_eq!(reader.history(Some("nightly"), 10).unwrap().len(), 4);
    }

    #[test]
    fn version_seven_with_a_tracked_herdr_run_is_refused_and_left_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite3");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(V7_SCHEMA).unwrap();
            for run in [
                V7Run {
                    id: "herdr-done",
                    backend: "herdr",
                    status: "success",
                    released: false,
                    tab_closed: true,
                    awaiting_stop: false,
                    target: Some(HERDR_TARGET),
                },
                // Cleared, but its tab is still open.
                V7Run {
                    id: "herdr-tab",
                    backend: "herdr",
                    status: "interrupted",
                    released: true,
                    tab_closed: false,
                    awaiting_stop: false,
                    target: Some(HERDR_TARGET),
                },
                // Still blocks its task.
                V7Run {
                    id: "herdr-blocking",
                    backend: "herdr",
                    status: "failed",
                    released: false,
                    tab_closed: true,
                    awaiting_stop: false,
                    target: None,
                },
                // Its agent has not stopped yet.
                V7Run {
                    id: "herdr-stopping",
                    backend: "herdr",
                    status: "timed_out",
                    released: true,
                    tab_closed: true,
                    awaiting_stop: true,
                    target: Some(HERDR_TARGET),
                },
                // A tracked Tern run is no obstacle.
                V7Run {
                    id: "tern-working",
                    backend: "tern",
                    status: "working",
                    released: false,
                    tab_closed: false,
                    awaiting_stop: false,
                    target: Some(TERN_TARGET),
                },
            ] {
                insert_v7(&conn, &run);
            }
        }
        let before = dump(&path);
        assert_eq!(before[0], "user_version = 7");

        let Err(error) = Store::open(&path) else {
            panic!("a tracked Herdr run must stop the migration");
        };
        let message = format!("{error:#}");
        for id in ["herdr-tab", "herdr-blocking", "herdr-stopping"] {
            assert!(message.contains(id), "{message}");
        }
        assert!(
            !message.contains("herdr-done") && !message.contains("tern-working"),
            "{message}"
        );
        assert!(message.contains("previous reveil version"), "{message}");
        assert_eq!(dump(&path), before);

        // What the previous version records once the runs ended and their
        // tabs closed.
        Connection::open(&path)
            .unwrap()
            .execute_batch(
                "UPDATE runs SET released = 1, tab_closed = 1, awaiting_stop = 0 \
                 WHERE backend = 'herdr'",
            )
            .unwrap();
        let store = Store::open(&path).unwrap();
        assert_eq!(user_version(&store.conn).unwrap(), 8);
    }

    /// A version-6 database: the version-1 layout taken through every
    /// migration up to it.
    fn version_six(path: &Path) -> Connection {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(V1_SCHEMA).unwrap();
        for migrate in [migrate_v1, migrate_v2, migrate_v3, migrate_v4, migrate_v5] {
            migrate(&conn).unwrap();
        }
        assert_eq!(user_version(&conn).unwrap(), 6);
        conn
    }

    #[test]
    fn version_six_history_migrates_through_seven_to_eight() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite3");
        // A finished run of the one backend version 6 had.
        version_six(&path)
            .execute(
                "INSERT INTO runs (id, task_id, scheduled_at, created_at, updated_at, status, repo, \
                 timeout_secs, herdr_session, branch, result_path, target, summary, artifacts, \
                 tab_closed) \
                 VALUES ('done', 'nightly', 0, 0, 0, 'success', '/repo', 60, 'default', \
                 'omp/1-nightly', '/tmp/r.json', ?1, 'merged', '[]', 1)",
                [HERDR_TARGET],
            )
            .unwrap();
        assert!(
            Store::open_readonly(&path).is_err(),
            "readers never migrate"
        );

        let mut store = Store::open(&path).unwrap();
        assert_eq!(user_version(&store.conn).unwrap(), 8);
        let done = store.get("done").unwrap().unwrap();
        assert_eq!(done.status, RunStatus::Success);
        assert_eq!(done.summary.as_deref(), Some("merged"));
        assert_eq!(done.target, None);
        assert!(store.get("old").unwrap().is_some());

        // The migrated layout takes new runs.
        let run = fixture("run-2");
        store.save(&run, "created").unwrap();
        assert_eq!(store.get("run-2").unwrap().unwrap().target, run.target);
    }

    #[test]
    fn an_older_database_with_a_tracked_run_stops_at_version_seven() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite3");
        version_six(&path)
            .execute_batch("UPDATE runs SET status = 'failed' WHERE id = 'old'")
            .unwrap();

        let Err(error) = Store::open(&path) else {
            panic!("a tracked run of the removed backend must stop the migration");
        };
        assert!(format!("{error:#}").contains("run(s) old "), "{error:#}");
        // Version 7 is what the previous build opens to settle the run.
        let conn = Connection::open(&path).unwrap();
        assert_eq!(user_version(&conn).unwrap(), 7);
        assert!(
            runs_columns(&conn).iter().any(|name| name == "backend"),
            "the layout is version 7's"
        );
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
            "declared v1 schema missing tables must fail open"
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
