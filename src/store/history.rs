//! Filtered run history, read in pages that each fit one daemon reply.

mod show;

use chrono::{DateTime, Utc};
use eyre::{Context, Result};
use rusqlite::{OptionalExtension, params};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

pub use show::ShowQuery;
pub(crate) use show::check_event_fields;

use super::events::{KIND, KINDS};
use super::{
    AGENT_STARTED, RUN_COLUMNS, Store, decode_json, decode_opt_time, decode_status,
    encode_opt_time, json_string, run_from_row,
};
use crate::model::{
    CommandError, ErrorCode, NativeSession, RunRecord, RunStatus, TernTarget, json_len,
};

/// Most runs, or events of one run, in one page.
const PAGE_ROWS: usize = 2_000;

/// Most bytes of serialized runs or events in one page, which keeps the
/// daemon's reply well below the 4 MiB its clients accept. Only a run or an
/// event that is larger by itself exceeds it, alone in its page.
const PAGE_BYTES: usize = 3 * 1024 * 1024;

/// When a run's first result was recorded. No run holds it; its events do.
const FIRST_RESULT_AT: &str = "first_result_at";

/// Whether the daemon releases the run once its pull request is merged.
const CANDIDATE: &str = "auto_clear_candidate";

/// Whether that pull request was closed without merging.
const CLOSED: &str = "pr_closed_unmerged";

/// Derived fields that need the run record rather than an individual column.
const WHOLE_RUN_FIELDS: [&str; 5] = [
    CANDIDATE,
    CLOSED,
    "pr_check",
    "start_deadline",
    "loop_outcome",
];

/// When the first event that shows the run finished was saved. A resume
/// clears `finished_at` and the next result replaces it; this stays.
const FIRST_RESULT: &str = "(SELECT at FROM events WHERE run_id = runs.id \
     AND json_extract(data, '$.run.finished_at') IS NOT NULL ORDER BY id LIMIT 1)";

/// The timestamp of a run that a query filters, orders and pages by.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimeField {
    #[default]
    CreatedAt,
    /// End of the latest segment; a resume clears it until the next result.
    FinishedAt,
    /// When the run's first result was recorded; later segments keep it.
    FirstResultAt,
}

impl TimeField {
    fn name(self) -> &'static str {
        match self {
            Self::CreatedAt => "created_at",
            Self::FinishedAt => "finished_at",
            Self::FirstResultAt => FIRST_RESULT_AT,
        }
    }

    /// The timestamp of a `runs` row in microseconds, NULL when it has none.
    fn sql(self) -> &'static str {
        match self {
            Self::CreatedAt => "created_at",
            Self::FinishedAt => "finished_at",
            Self::FirstResultAt => FIRST_RESULT,
        }
    }
}

/// Which runs one page of history holds. An unknown field is refused, so a
/// filter this build does not know is never silently ignored.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HistoryQuery {
    /// Only runs of this task.
    pub task_id: Option<String>,
    /// The timestamp `since`, `until`, the order and the cursor refer to.
    /// Runs without it are left out.
    pub time_field: TimeField,
    /// Inclusive lower bound of `time_field`.
    pub since: Option<DateTime<Utc>>,
    /// Exclusive upper bound of `time_field`.
    pub until: Option<DateTime<Utc>>,
    /// Only runs in one of these statuses; any status when empty.
    pub statuses: Vec<RunStatus>,
    /// Only runs with an event of this kind.
    pub reason: Option<String>,
    /// Only runs that started omp.
    pub agent_started: bool,
    /// Only runs that still hold their task's lock.
    pub unreleased: bool,
    /// Only these fields of every run, in this order: any field a run has,
    /// `first_result_at`, `loop_outcome`, and the `auto_clear_candidate`, `pr_closed_unmerged`
    /// and `pr_check` a daemon judges. `None` returns the entire run, including
    /// `first_result_at` when ordering by that timestamp.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fields: Option<Vec<String>>,
    /// Most runs in the page; the page may hold fewer and still continue.
    pub limit: usize,
    /// `next_cursor` of the page this one continues.
    pub cursor: Option<String>,
}

fn invalid(message: String) -> eyre::Report {
    CommandError::new(ErrorCode::InvalidArguments, message).into()
}

/// The timestamp and row a cursor of `field` continues after.
fn parse_cursor(field: TimeField, raw: &str) -> Result<(i64, i64)> {
    raw.strip_prefix(field.name())
        .and_then(|rest| rest.strip_prefix('.'))
        .and_then(|rest| rest.split_once('.'))
        .and_then(|(at, position)| Some((at.parse().ok()?, position.parse().ok()?)))
        .ok_or_else(|| {
            invalid(format!(
                "cursor {raw:?} does not continue a history ordered by {}",
                field.name()
            ))
        })
}

/// ` WHERE a AND b` of the wanted conditions; nothing when none is wanted.
fn filter(conditions: &[(bool, &str)]) -> String {
    let wanted: Vec<&str> = conditions
        .iter()
        .filter(|(wanted, _)| *wanted)
        .map(|(_, condition)| *condition)
        .collect();
    if wanted.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", wanted.join(" AND "))
    }
}

/// The fields `names` cuts every run down to, each once and in that order.
/// Naming none, or one that no run has, is refused whether or not any run
/// matches.
fn run_fields(names: &[String]) -> Result<Vec<&'static str>> {
    let mut fields = Vec::with_capacity(names.len());
    for name in names {
        let known = RUN_COLUMNS
            .iter()
            .copied()
            .chain([FIRST_RESULT_AT])
            .chain(WHOLE_RUN_FIELDS)
            .find(|known| *known == name.as_str());
        let Some(field) = known else {
            return Err(invalid(format!(
                "unknown field '{name}'; a run has {}, {FIRST_RESULT_AT}, {}",
                RUN_COLUMNS.join(", "),
                WHOLE_RUN_FIELDS.join(", ")
            )));
        };
        if !fields.contains(&field) {
            fields.push(field);
        }
    }
    if fields.is_empty() {
        return Err(invalid("fields names at least one field of a run".into()));
    }
    Ok(fields)
}

/// Refuse `names` unless a run can be cut down to them.
pub(crate) fn check_run_fields(names: &[String]) -> Result<()> {
    run_fields(names).map(drop)
}

/// A column holding a `T` as JSON, or nothing, as the run's field reads.
fn stored_json<T: DeserializeOwned + Serialize>(
    row: &rusqlite::Row<'_>,
    index: usize,
    column: &str,
) -> Result<Value> {
    let stored = row
        .get_ref(index)?
        .as_str_or_null()?
        .map(|raw| decode_json::<T>(raw, column))
        .transpose()?;
    Ok(json!(stored))
}

/// Column `index` of `row`, which holds `column` of `runs`, as the
/// `RunRecord` field of that name serializes.
fn column_json(row: &rusqlite::Row<'_>, index: usize, column: &str) -> Result<Value> {
    Ok(match column {
        "scheduled_at" | "created_at" | "updated_at" | "started_at" | "first_started_at"
        | "finished_at" | "deadline" => json!(decode_opt_time(row.get(index)?)?),
        "status" => json!(decode_status(row.get_ref(index)?.as_str()?)?),
        "timeout_secs" => json!(row.get::<_, i64>(index)? as u64),
        "segment" => json!(row.get::<_, i64>(index)? as u32),
        "released" | "prompt_submitted" | "saw_activity" | "tab_closed" | "awaiting_stop"
        | "manual" | "interrupt_sent" | "rescheduled" | "polled" => {
            json!(row.get::<_, bool>(index)?)
        }
        "target" => stored_json::<TernTarget>(row, index, column)?,
        "native_session" => stored_json::<NativeSession>(row, index, column)?,
        "approval" => stored_json::<crate::model::Approval>(row, index, column)?,
        "loop_state" => stored_json::<crate::model::LoopState>(row, index, column)?,
        "artifacts" => stored_json::<Vec<String>>(row, index, column)?,
        _ => json!(row.get::<_, Option<String>>(index)?),
    })
}

/// `run`, rendered whole, cut down to `fields`. What a daemon judges is
/// spelled out where the run lacks it, so that it can be asked for by name:
/// these fields are unknown without a daemon, and a daemon that judged the
/// run names a closed pull request only if it saw one.
fn cut(mut run: Value, fields: &[&'static str]) -> Value {
    let judged = run.get(CANDIDATE).is_some();
    let mut kept = Map::with_capacity(fields.len());
    for &name in fields {
        let value = match run.get_mut(name) {
            Some(value) => value.take(),
            None if judged && name == CLOSED => Value::Bool(false),
            None => Value::Null,
        };
        kept.insert(name.to_owned(), value);
    }
    Value::Object(kept)
}

impl Store {
    /// Keep the business summary independent of the loop decision. The
    /// note is durable even when a later run update replaces the snapshot.
    fn add_loop_outcome(&self, record: &RunRecord, run: &mut Value) -> Result<()> {
        if record.loop_state.is_some() && record.status == RunStatus::Success {
            let reason: Option<String> = self.conn.prepare_cached(
                "SELECT reason FROM events WHERE run_id = ?1 AND json_extract(data, '$.kind') = 'note' \
                 AND json_type(data, '$.data.loop_stop') = 'text' ORDER BY id DESC LIMIT 1"
            )?.query_row([&record.id], |row| row.get(0)).optional()?;
            if let Some(reason) = reason {
                run["loop_outcome"] = reason.into();
            }
        }
        Ok(())
    }

    /// One page of the runs matching `query` as `{"runs", "next_cursor"}`:
    /// newest first by its time field and, within one instant, latest
    /// recorded first. `to_value` renders a whole run; a run cut down to
    /// fields is read whole only for what a daemon judges of it.
    /// `next_cursor` is null after the last matching run; runs recorded
    /// later never shift a page.
    pub fn history_page(
        &self,
        query: &HistoryQuery,
        to_value: impl Fn(&RunRecord) -> Result<Value>,
    ) -> Result<Value> {
        if query.limit == 0 {
            return Err(invalid("a history page holds at least one run".into()));
        }
        if let Some(kind) = &query.reason
            && !KINDS.contains(&kind.as_str())
        {
            return Err(invalid(format!(
                "unknown reason {kind:?}; expected one of {}",
                KINDS.join(", ")
            )));
        }
        let fields = query.fields.as_deref().map(run_fields).transpose()?;
        let field = query.time_field;
        let first = field == TimeField::FirstResultAt;
        let cursor = query
            .cursor
            .as_deref()
            .map(|raw| parse_cursor(field, raw))
            .transpose()?;
        let (after_at, after_position) = cursor.unzip();
        let since = encode_opt_time(query.since);
        let until = encode_opt_time(query.until);
        let statuses = json_string(&query.statuses, "statuses")?;
        let limit = query.limit.min(PAGE_ROWS);
        // One key more than the page holds tells whether another page follows.
        let keys_limit = limit as i64 + 1;

        // Every value is bound; only these fixed fragments make up the text.
        let reason =
            format!("EXISTS (SELECT 1 FROM events WHERE run_id = runs.id AND {KIND} = ?6)");
        let sql = format!(
            "WITH keyed AS {} (SELECT rowid AS position, {} AS at FROM runs{}) \
             SELECT position, at FROM keyed{} ORDER BY at DESC, position DESC LIMIT ?8",
            // The event scan runs once for a run, not once for each use.
            if first {
                "MATERIALIZED"
            } else {
                "NOT MATERIALIZED"
            },
            field.sql(),
            filter(&[
                (query.task_id.is_some(), "task_id = ?1"),
                (
                    !query.statuses.is_empty(),
                    "status IN (SELECT value FROM json_each(?7))"
                ),
                (query.reason.is_some(), reason.as_str()),
                (query.agent_started, AGENT_STARTED),
                (query.unreleased, "blocked = 1 AND released = 0"),
                // A first result is recorded between the run's creation and
                // its last update, which spares most runs the event scan.
                (first && since.is_some(), "updated_at >= ?2"),
                (first && until.is_some(), "created_at < ?3"),
                (first && cursor.is_some(), "created_at <= ?4"),
            ]),
            filter(&[
                (true, "at IS NOT NULL"),
                (since.is_some(), "at >= ?2"),
                (until.is_some(), "at < ?3"),
                (cursor.is_some(), "(at, position) < (?4, ?5)"),
            ]),
        );
        let keys = self
            .conn
            .prepare(&sql)
            .wrap_err("prepare history page query")?
            .query_map(
                params![
                    query.task_id,
                    since,
                    until,
                    after_at,
                    after_position,
                    query.reason,
                    statuses,
                    keys_limit
                ],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
            .wrap_err("run history page query")?
            .collect::<rusqlite::Result<Vec<_>>>()
            .wrap_err("read history page")?;

        // A daemon judges a run as a whole, so its judgement takes all of
        // the run. Any other field is read by itself.
        let judged = fields
            .as_ref()
            .is_some_and(|fields| fields.iter().any(|name| WHOLE_RUN_FIELDS.contains(name)));
        let direct = fields.as_deref().filter(|_| !judged);
        let wants_first = match &fields {
            Some(fields) => fields.contains(&FIRST_RESULT_AT),
            None => first,
        };
        let mut selected: Vec<&str> = match direct {
            Some(fields) => fields
                .iter()
                .copied()
                .filter(|name| *name != FIRST_RESULT_AT)
                .map(|name| super::run_column(name, &self.missing_columns))
                .collect(),
            None => vec![self.run_projection()],
        };
        // The first result follows what is read of the run itself.
        let after_run = match direct {
            Some(_) => selected.len(),
            None => RUN_COLUMNS.len(),
        };
        // Ordering by the first result already yields it as the key.
        selected.push(if wants_first && !first {
            FIRST_RESULT
        } else {
            "NULL"
        });
        let mut read = self
            .conn
            .prepare(&format!(
                "SELECT {} FROM runs WHERE rowid = ?1",
                selected.join(", ")
            ))
            .wrap_err("prepare history run query")?;
        let render = |row: &rusqlite::Row<'_>, at: i64| -> Result<Value> {
            let mut first_result = if wants_first {
                let raw = if first { Some(at) } else { row.get(after_run)? };
                json!(decode_opt_time(raw)?)
            } else {
                Value::Null
            };
            if let Some(fields) = direct {
                let mut run = Map::with_capacity(fields.len());
                let mut column = 0;
                for &name in fields {
                    let value = if name == FIRST_RESULT_AT {
                        first_result.take()
                    } else {
                        column += 1;
                        column_json(row, column - 1, name)?
                    };
                    run.insert(name.to_owned(), value);
                }
                return Ok(Value::Object(run));
            }
            let record = run_from_row(row)?;
            let mut run = to_value(&record)?;
            if fields
                .as_ref()
                .is_none_or(|fields| fields.contains(&"loop_outcome"))
            {
                self.add_loop_outcome(&record, &mut run)?;
            }
            if wants_first {
                run[FIRST_RESULT_AT] = first_result;
            }
            Ok(match &fields {
                Some(fields) => cut(run, fields),
                None => run,
            })
        };
        let mut runs = Vec::new();
        let mut bytes = 0;
        for &(position, at) in keys.iter().take(limit) {
            let value = read
                .query_row([position], |row| Ok(render(row, at)))
                .wrap_err("read history run")??;
            let size = json_len(&value)?;
            if !runs.is_empty() && bytes + size > PAGE_BYTES {
                break;
            }
            bytes += size;
            runs.push(value);
        }
        // Whatever the limit or the size left out follows the last run here.
        let next_cursor = (runs.len() < keys.len()).then(|| {
            let (position, at) = keys[runs.len() - 1];
            format!("{}.{at}.{position}", field.name())
        });
        Ok(Value::from_iter([
            ("runs", Value::Array(runs)),
            ("next_cursor", next_cursor.into()),
        ]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Command;
    use crate::store::RunEvent;
    use crate::store::timeline::testing::{launched, run};
    use chrono::TimeDelta;

    fn minute(minute: i64) -> DateTime<Utc> {
        "2026-10-11T00:00:00Z".parse::<DateTime<Utc>>().unwrap() + TimeDelta::minutes(minute)
    }

    fn store(dir: &tempfile::TempDir) -> Store {
        Store::open(&dir.path().join("state.sqlite3")).unwrap()
    }

    fn query() -> HistoryQuery {
        HistoryQuery {
            limit: 100,
            ..HistoryQuery::default()
        }
    }

    /// A run as a store read without a daemon renders it.
    fn stored(run: &RunRecord) -> Result<Value> {
        Ok(serde_json::to_value(run)?)
    }

    /// `query()`, with every run cut down to `names`.
    fn cut_to(names: &[&str]) -> HistoryQuery {
        HistoryQuery {
            fields: Some(names.iter().map(|name| (*name).to_owned()).collect()),
            ..query()
        }
    }

    /// Fails a read that asks for the whole of a run.
    fn unread(_: &RunRecord) -> Result<Value> {
        Err(eyre::eyre!("the whole run was read"))
    }

    fn read(store: &Store, query: &HistoryQuery) -> Value {
        store.history_page(query, stored).unwrap()
    }

    fn ids(page: &Value) -> Vec<String> {
        page["runs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|run| run["id"].as_str().unwrap().to_owned())
            .collect()
    }

    /// Every page of `query` in order, as the ids each holds.
    fn pages(store: &Store, mut query: HistoryQuery) -> Vec<Vec<String>> {
        let mut pages = Vec::new();
        loop {
            let page = read(store, &query);
            // No page may outgrow what a daemon reply carries.
            assert!(serde_json::to_vec(&page).unwrap().len() < 4 * 1024 * 1024);
            pages.push(ids(&page));
            let Some(next) = page["next_cursor"].as_str() else {
                return pages;
            };
            query.cursor = Some(next.to_owned());
        }
    }

    fn rejected(store: &Store, query: &HistoryQuery) -> bool {
        let error = store.history_page(query, stored).unwrap_err();
        matches!(
            error.downcast_ref::<CommandError>(),
            Some(CommandError {
                code: ErrorCode::InvalidArguments,
                ..
            })
        )
    }

    #[test]
    fn history_projects_the_loop_decision_separately_from_the_summary() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let mut done = run("done", "job", minute(1), RunStatus::Success);
        done.summary = Some("Processed one item".into());
        done.loop_state = Some(crate::model::LoopState::first(
            crate::model::LoopLimit::Unlimited,
        ));
        store.save(&done, "recorded").unwrap();
        store
            .note(
                &done.id,
                minute(2),
                "Loop stopped by result",
                json!({"loop_stop":"result"}),
            )
            .unwrap();
        store
            .note(&done.id, minute(3), "other note", json!({}))
            .unwrap();
        let page = read(&store, &cut_to(&["summary", "loop_outcome"]));
        assert_eq!(
            page["runs"][0],
            json!({"summary":"Processed one item","loop_outcome":"Loop stopped by result"})
        );
        assert_eq!(
            read(&store, &query())["runs"][0]["loop_outcome"],
            "Loop stopped by result"
        );
    }

    #[test]
    fn pages_continue_the_newest_first_order_while_runs_are_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        // `c` and `d` are recorded in the same instant, where a page ends.
        for (id, at) in [("a", 0), ("b", 1), ("c", 2), ("d", 2), ("e", 3), ("f", 4)] {
            let run = run(id, "job", minute(at), RunStatus::Success);
            store.save(&run, "recorded").unwrap();
        }
        let newest_first: Vec<String> = store
            .history(None, 100)
            .unwrap()
            .into_iter()
            .map(|run| run.id)
            .collect();
        assert_eq!(newest_first, ["f", "e", "d", "c", "b", "a"]);

        let mut query = HistoryQuery {
            limit: 3,
            ..HistoryQuery::default()
        };
        let mut seen = Vec::new();
        let mut pages = 0;
        loop {
            let page = read(&store, &query);
            seen.extend(ids(&page));
            pages += 1;
            // A run recorded meanwhile is newer than every page still to come.
            let late = run(
                &format!("late-{pages}"),
                "job",
                minute(9),
                RunStatus::Success,
            );
            store.save(&late, "recorded").unwrap();
            let Some(next) = page["next_cursor"].as_str() else {
                break;
            };
            query.cursor = Some(next.to_owned());
        }
        assert_eq!(seen, newest_first);
        // The last page is full and still knows that nothing follows it.
        assert_eq!(pages, 2);
    }

    #[test]
    fn a_page_ends_before_the_reply_limit_and_a_larger_run_travels_alone() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let fits_twice = PAGE_BYTES * 2 / 5;
        for (id, at, summary) in [
            ("a", 0, fits_twice),
            ("b", 1, fits_twice),
            ("c", 2, fits_twice),
            ("huge", 3, PAGE_BYTES),
        ] {
            let mut run = run(id, "job", minute(at), RunStatus::Success);
            run.summary = Some("x".repeat(summary));
            store.save(&run, "recorded").unwrap();
        }
        assert_eq!(
            pages(&store, query()),
            [vec!["huge"], vec!["c", "b"], vec!["a"]]
        );
        // Cut down to a small field, the same runs fit one page.
        assert_eq!(
            pages(&store, cut_to(&["id"])),
            [vec!["huge", "c", "b", "a"]]
        );
    }

    #[test]
    fn a_run_cut_down_to_fields_reads_each_as_the_whole_run_has_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        // The one sets nothing that a run may lack, the other everything.
        let bare = run("bare", "job", minute(0), RunStatus::Queued);
        store.save(&bare, "queued").unwrap();
        let mut full = launched("full", "job", minute(1), 60);
        full.updated_at = minute(3);
        full.branch = "omp/1-job".into();
        full.worktree = Some("/worktrees/full".into());
        full.cleanup = Some("removed".into());
        full.target = Some(TernTarget {
            window: "window".into(),
            session: "reveil".into(),
            launch_id: "launch".into(),
            launch_dir: "/launches/full".into(),
        });
        full.native_session = Some(NativeSession {
            source: "omp".into(),
            agent: "agent".into(),
            kind: "session".into(),
            value: "s-1".into(),
        });
        full.deadline = Some(minute(9));
        full.summary = Some("done".into());
        full.artifacts = vec!["https://example.test/pull/1".into()];
        full.released = false;
        full.saw_activity = true;
        full.tab_closed = true;
        full.segment = 2;
        full.report_stamp = Some("stamp".into());
        full.awaiting_stop = true;
        full.interrupt_sent = true;
        full.manual = true;
        full.rescheduled = true;
        full.polled = true;
        full.preflight_key = Some("key".into());
        store.save(&full, "finished").unwrap();

        // What a run itself holds is read without reading the whole run.
        let every = store.history_page(&cut_to(RUN_COLUMNS), unread).unwrap();
        assert_eq!(every["runs"], json!([full, bare]));
        let some = store
            .history_page(&cut_to(&["status", "id", "status", "summary"]), unread)
            .unwrap();
        assert_eq!(
            some["runs"],
            json!([
                {"status": "success", "id": "full", "summary": "done"},
                {"status": "queued", "id": "bare", "summary": null},
            ])
        );

        // The first result is a field like any other: there when named, and
        // only then, in whatever order the runs come.
        let named = store
            .history_page(&cut_to(&["id", "first_result_at"]), unread)
            .unwrap();
        assert_eq!(
            named["runs"],
            json!([
                {"id": "full", "first_result_at": minute(3)},
                {"id": "bare", "first_result_at": null},
            ])
        );
        let by_first = |names: &[&str]| HistoryQuery {
            time_field: TimeField::FirstResultAt,
            ..cut_to(names)
        };
        assert_eq!(
            store
                .history_page(&by_first(&["first_result_at"]), unread)
                .unwrap()["runs"],
            json!([{"first_result_at": minute(3)}])
        );
        assert_eq!(
            store.history_page(&by_first(&["id"]), unread).unwrap()["runs"],
            json!([{"id": "full"}])
        );
    }

    #[test]
    fn what_a_daemon_judges_is_spelled_out_for_a_run_cut_down_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let asking = run("asking", "job", minute(0), RunStatus::Attention);
        store.save(&asking, "asked").unwrap();
        let both = cut_to(&["id", "pr_closed_unmerged", "auto_clear_candidate"]);
        // The run as a daemon that judged it so replies with it.
        let judged = |flags: Value| {
            let page = store
                .history_page(&both, |run| {
                    let mut value = serde_json::to_value(run)?;
                    for (name, flag) in flags.as_object().unwrap() {
                        value[name.as_str()] = flag.clone();
                    }
                    Ok(value)
                })
                .unwrap();
            page["runs"][0].clone()
        };
        // Without a daemon nobody knows either.
        assert_eq!(
            judged(json!({})),
            json!({"id": "asking", "pr_closed_unmerged": null, "auto_clear_candidate": null})
        );
        // A daemon names a closed pull request only if it saw one.
        assert_eq!(
            judged(json!({"auto_clear_candidate": true})),
            json!({"id": "asking", "pr_closed_unmerged": false, "auto_clear_candidate": true})
        );
        assert_eq!(
            judged(json!({"auto_clear_candidate": false, "pr_closed_unmerged": true})),
            json!({"id": "asking", "pr_closed_unmerged": true, "auto_clear_candidate": false})
        );
        // Asked for one of the two, a run gains only that one.
        assert_eq!(
            read(&store, &cut_to(&["pr_closed_unmerged"]))["runs"],
            json!([{"pr_closed_unmerged": null}])
        );
    }

    #[test]
    fn a_field_no_run_has_is_refused_even_when_no_run_matches() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(&dir);
        assert_eq!(read(&store, &cut_to(&["id"]))["runs"], json!([]));
        for names in [&["id", "prompt"][..], &[""], &["id", " status"], &[]] {
            assert!(rejected(&store, &cut_to(names)), "{names:?}");
        }
    }

    #[test]
    fn the_first_result_stays_when_a_resume_replaces_the_finish() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let mut save = |run: &mut RunRecord, at: i64, reason: &str| {
            run.updated_at = minute(at);
            store.save(run, reason).unwrap();
        };
        // Asked for help at minute 10, was resumed and finished at minute 50.
        let mut resumed = launched("resumed", "job", minute(0), 600);
        resumed.status = RunStatus::Attention;
        save(&mut resumed, 10, "asked");
        resumed.status = RunStatus::Working;
        resumed.segment = 1;
        resumed.finished_at = None;
        save(&mut resumed, 40, "resumed");
        resumed.status = RunStatus::Success;
        resumed.finished_at = Some(minute(50));
        save(&mut resumed, 50, "finished");
        let mut plain = launched("plain", "job", minute(20), 600);
        save(&mut plain, 30, "finished");
        // Has not reported anything yet.
        let mut working = launched("working", "job", minute(35), 0);
        working.status = RunStatus::Working;
        working.finished_at = None;
        save(&mut working, 35, "working");

        let by = |time_field, since: Option<i64>, until: Option<i64>| HistoryQuery {
            time_field,
            since: since.map(minute),
            until: until.map(minute),
            ..query()
        };
        let first = TimeField::FirstResultAt;
        let asked = read(&store, &by(first, Some(10), Some(30)));
        // The bounds are [since, until): `plain` reported at minute 30.
        assert_eq!(ids(&asked), ["resumed"]);
        assert_eq!(asked["runs"][0]["first_result_at"], json!(minute(10)));
        assert_eq!(asked["runs"][0]["finished_at"], json!(minute(50)));
        // The finish after the resume is no first result.
        assert_eq!(ids(&read(&store, &by(first, Some(30), None))), ["plain"]);
        let finished = TimeField::FinishedAt;
        assert_eq!(
            ids(&read(&store, &by(finished, Some(45), None))),
            ["resumed"]
        );
        assert_eq!(ids(&read(&store, &by(finished, None, Some(45)))), ["plain"]);
        // A run without the timestamp is in no order by it.
        assert_eq!(
            pages(&store, by(first, None, None)),
            [vec!["plain", "resumed"]]
        );
        assert_eq!(
            pages(&store, by(TimeField::CreatedAt, None, None)),
            [vec!["working", "plain", "resumed"]]
        );

        // On request the first result joins any order, and only on request:
        // otherwise a run reads exactly as the plain history has it.
        let listed = read(
            &store,
            &HistoryQuery {
                fields: Some(vec![FIRST_RESULT_AT.into()]),
                ..query()
            },
        );
        let firsts: Vec<&Value> = listed["runs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|run| &run["first_result_at"])
            .collect();
        assert_eq!(
            firsts,
            [&Value::Null, &json!(minute(30)), &json!(minute(10))]
        );
        assert_eq!(
            read(&store, &query())["runs"],
            serde_json::to_value(store.history(None, 100).unwrap()).unwrap()
        );

        let mut paged = HistoryQuery {
            limit: 1,
            ..by(first, None, None)
        };
        assert_eq!(
            pages(&store, paged.clone()),
            [vec!["plain"], vec!["resumed"]]
        );
        // A position in one order means nothing in another.
        paged.cursor = read(&store, &paged)["next_cursor"]
            .as_str()
            .map(str::to_owned);
        paged.time_field = TimeField::CreatedAt;
        assert!(rejected(&store, &paged));
    }

    #[test]
    fn filters_select_by_task_status_reason_and_launch() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let unchanged = "preflight key unchanged since the last no_changes run; omp not started";
        let ran = launched("ran", "job", minute(0), 60);
        store.save(&ran, "finished").unwrap();
        let typed = run("typed", "job", minute(1), RunStatus::NoChanges);
        store
            .save_event(&typed, "reworded", RunEvent::PreflightUnchanged)
            .unwrap();
        // Written before events had a kind: only its text says what it was.
        let old = run("old", "job", minute(2), RunStatus::NoChanges);
        store.save(&old, unchanged).unwrap();
        store
            .conn
            .execute(
                "UPDATE events SET data = json_remove(data, '$.version', '$.kind') \
                 WHERE run_id = 'old'",
                [],
            )
            .unwrap();
        // The same text on an event that has a kind is only a text.
        let worded = run("worded", "job", minute(3), RunStatus::NoChanges);
        store.save(&worded, unchanged).unwrap();
        // A resume clears `prompt_submitted` until the new prompt is sent.
        let mut resumed = run("resumed", "other", minute(4), RunStatus::Failed);
        resumed.segment = 1;
        store.save(&resumed, "failed").unwrap();

        let only = |query: HistoryQuery| ids(&read(&store, &query));
        assert_eq!(
            only(HistoryQuery {
                task_id: Some("other".into()),
                ..query()
            }),
            ["resumed"]
        );
        assert_eq!(
            only(HistoryQuery {
                statuses: vec![RunStatus::Failed, RunStatus::Success],
                ..query()
            }),
            ["resumed", "ran"]
        );
        assert_eq!(
            only(HistoryQuery {
                reason: Some("preflight_unchanged".into()),
                ..query()
            }),
            ["old", "typed"]
        );
        assert_eq!(
            only(HistoryQuery {
                agent_started: true,
                ..query()
            }),
            ["resumed", "ran"]
        );
        // A misspelt kind or an empty page is an error, not an empty history.
        let misspelt = HistoryQuery {
            reason: Some("preflight-unchanged".into()),
            ..query()
        };
        assert!(rejected(&store, &misspelt));
        assert!(rejected(&store, &HistoryQuery::default()));
    }

    #[test]
    fn the_lock_filter_keeps_exactly_the_runs_that_still_block_their_task() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let mut blocking = Vec::new();
        for (index, status) in [
            RunStatus::Queued,
            RunStatus::Starting,
            RunStatus::Working,
            RunStatus::Attention,
            RunStatus::Success,
            RunStatus::NoChanges,
            RunStatus::Failed,
            RunStatus::TimedOut,
            RunStatus::Interrupted,
            RunStatus::Unknown,
            RunStatus::Missed,
            RunStatus::Skipped,
            RunStatus::Cancelled,
        ]
        .into_iter()
        .enumerate()
        {
            for released in [false, true] {
                let id = format!("{index}-{released}");
                let mut run = run(&id, "job", minute(index as i64), status);
                run.released = released;
                store.save(&run, "recorded").unwrap();
                if status.blocks_task() && !released {
                    blocking.push(id);
                }
            }
        }
        blocking.reverse();
        let unreleased = HistoryQuery {
            unreleased: true,
            ..query()
        };
        assert_eq!(ids(&read(&store, &unreleased)), blocking);
    }

    #[test]
    fn a_filter_this_build_does_not_know_is_refused_over_the_socket() {
        let request = |filter: &str| {
            serde_json::from_str::<Command>(&format!(
                r#"{{"method":"history_page","limit":5,{filter}}}"#
            ))
        };
        assert!(matches!(
            request(r#""statuses":["failed"]"#),
            Ok(Command::HistoryPage(query))
                if query.limit == 5 && query.statuses == [RunStatus::Failed]
        ));
        assert!(request(r#""label":"nightly""#).is_err());
        // A daemon that knows no fields still answers for whole runs.
        let whole = serde_json::to_value(Command::HistoryPage(query())).unwrap();
        assert!(whole.get("fields").is_none());
        let cut = serde_json::to_value(Command::HistoryPage(cut_to(&["id"]))).unwrap();
        assert_eq!(cut["fields"], json!(["id"]));
    }
}
