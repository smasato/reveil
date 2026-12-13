//! Filtered run history, read in pages that each fit one daemon reply.

use chrono::{DateTime, Utc};
use eyre::{Context, Result};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::events::{KIND, KINDS};
use super::{
    AGENT_STARTED, RUN_COLUMNS, Store, decode_opt_time, encode_opt_time, json_string, run_from_row,
    run_projection,
};
use crate::model::{CommandError, ErrorCode, RunRecord, RunStatus};

/// Most runs in one page.
const PAGE_ROWS: usize = 2_000;

/// Most bytes of serialized runs in one page, which keeps the daemon's reply
/// well below the 4 MiB its clients accept. Only a run that is larger by
/// itself exceeds it, alone in its page.
const PAGE_BYTES: usize = 3 * 1024 * 1024;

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
            Self::FirstResultAt => "first_result_at",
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
    /// Add `first_result_at` to every run. Ordering by it adds it as well.
    pub first_result: bool,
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

/// The length of `value` as compact JSON, without building the text.
fn json_len(value: &Value) -> Result<usize> {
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
    serde_json::to_writer(&mut length, value).wrap_err("measure run")?;
    Ok(length.0)
}

impl Store {
    /// One page of the runs matching `query` as `{"runs", "next_cursor"}`:
    /// newest first by its time field and, within one instant, latest
    /// recorded first. `to_value` renders each run. `next_cursor` is null
    /// after the last matching run; runs recorded later never shift a page.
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

        // Ordering by the first result already yields it as the key.
        let lookup = query.first_result && !first;
        let mut read = self
            .conn
            .prepare(&format!(
                "SELECT {}, {} FROM runs WHERE rowid = ?1",
                run_projection(),
                if lookup { FIRST_RESULT } else { "NULL" }
            ))
            .wrap_err("prepare history run query")?;
        let mut runs = Vec::new();
        let mut bytes = 0;
        for &(position, at) in keys.iter().take(limit) {
            let (run, looked_up) = read
                .query_row([position], |row| {
                    let first_result: Option<i64> = row.get(RUN_COLUMNS.len())?;
                    Ok((run_from_row(row)?, first_result))
                })
                .wrap_err("read history run")?;
            let mut value = to_value(&run)?;
            if query.first_result || first {
                let first_result = decode_opt_time(if first { Some(at) } else { looked_up })?;
                value["first_result_at"] = json!(first_result);
            }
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
                first_result: true,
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
    }
}
