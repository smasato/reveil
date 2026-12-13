//! History beyond the newest runs: filters, projection and paging.
//!
//! The daemon, or the store when no daemon runs, selects and orders the runs
//! a page at a time and cuts each down to the fields the caller wants. What
//! only the CLI knows is applied here: whether a run needs action, as Tern
//! judges it.

pub(super) mod show;

use chrono::{DateTime, TimeDelta, Utc};
use eyre::{Result, bail};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::{HistoryCmd, offline_store, select_fields, tern};
use crate::ipc;
use crate::model::{Command, CommandError, ErrorCode, RunStatus};
use crate::paths::Paths;
use crate::store::Store;
use crate::store::history::{HistoryQuery, TimeField, check_run_fields};

/// What Tern reads of a run to tell whether it needs action.
const JUDGED_BY: [&str; 8] = [
    "status",
    "released",
    "awaiting_stop",
    "finished_at",
    "artifacts",
    "auto_clear_candidate",
    "pr_closed_unmerged",
    "pr_check",
];

fn invalid(message: impl Into<String>) -> eyre::Report {
    CommandError::new(ErrorCode::InvalidArguments, message).into()
}

/// The names a `--fields` value lists.
fn names(fields: &str) -> Vec<String> {
    fields
        .split(',')
        .map(|name| name.trim().to_owned())
        .collect()
}

/// `raw` as an instant: an RFC 3339 time, or how long before `now`.
fn instant(flag: &str, raw: &str, now: DateTime<Utc>) -> Result<DateTime<Utc>> {
    let raw = raw.trim();
    if let Ok(at) = DateTime::parse_from_rfc3339(raw) {
        return Ok(at.with_timezone(&Utc));
    }
    humantime::parse_duration(raw)
        .ok()
        .and_then(|ago| TimeDelta::from_std(ago).ok())
        .and_then(|ago| now.checked_sub_signed(ago))
        .ok_or_else(|| {
            invalid(format!(
                "{flag} takes an RFC 3339 time like 2026-11-03T09:00:00+09:00 \
                 or a duration ago like 7d, not {raw:?}"
            ))
        })
}

/// The value whose serialized name is `name`, as `flag` takes it.
fn named<T: DeserializeOwned>(flag: &str, name: &str) -> Result<T> {
    serde_json::from_value(Value::String(name.to_owned()))
        .map_err(|error| invalid(format!("{flag}: {error}")))
}

/// The store query `command` asks for; `now` anchors its durations.
fn plan(command: &HistoryCmd, now: DateTime<Utc>) -> Result<HistoryQuery> {
    let bound = |flag, raw: &Option<String>| {
        raw.as_deref()
            .map(|raw| instant(flag, raw, now))
            .transpose()
    };
    let since = bound("--since", &command.since)?;
    let until = bound("--until", &command.until)?;
    if let (Some(since), Some(until)) = (since, until)
        && since >= until
    {
        return Err(invalid("--since must be earlier than --until"));
    }
    let statuses: Vec<RunStatus> = match &command.status {
        Some(names) => names
            .split(',')
            .map(|name| named("--status", name.trim()))
            .collect::<Result<_>>()?,
        None => Vec::new(),
    };
    let time_field = match &command.time_field {
        Some(name) => named::<TimeField>("--time-field", name.trim())?,
        None => TimeField::default(),
    };
    let fields = match &command.fields {
        Some(fields) => {
            let mut fields = names(fields);
            check_run_fields(&fields)?;
            // Tern judges a run by these whether or not the caller wants them.
            if command.needs_action {
                fields.extend(JUDGED_BY.map(String::from));
            }
            Some(fields)
        }
        None => None,
    };
    Ok(HistoryQuery {
        task_id: command.task.clone(),
        time_field,
        since,
        until,
        statuses,
        reason: command.reason.as_deref().map(|kind| kind.trim().to_owned()),
        agent_started: command.agent_started,
        // Tern alone says which runs need action. The store only leaves out
        // those that cannot: a run that needs action holds its task's lock.
        unreleased: command.needs_action,
        fields,
        limit: command.limit,
        cursor: command.cursor.clone(),
    })
}

/// Where one query reads all of its pages. A query never continues in the
/// store what it began with the daemon.
enum Source {
    Daemon,
    Store(Store),
}

/// The next page of one query: `request` asks the daemon for it and `stored`
/// reads it from the store. Only the first read may find the daemon absent
/// and turn to the store; a daemon that fails or stops later is an error.
async fn read_page(
    paths: &Paths,
    source: &mut Option<Source>,
    request: impl Fn() -> Command,
    stored: impl FnOnce(&Store) -> Result<Value>,
) -> Result<Value> {
    read_page_or(paths, source, request, stored, None).await
}

async fn read_page_or(
    paths: &Paths,
    source: &mut Option<Source>,
    request: impl Fn() -> Command,
    stored: impl FnOnce(&Store) -> Result<Value>,
    empty: Option<fn() -> Value>,
) -> Result<Value> {
    if source.is_none() {
        match ipc::call_opt(paths, request()).await? {
            Some(page) => {
                *source = Some(Source::Daemon);
                return Ok(page);
            }
            None => {
                if let Some(empty) = empty
                    && !paths.database.try_exists()?
                {
                    return Ok(empty());
                }
                *source = Some(Source::Store(offline_store(paths)?));
            }
        }
    }
    match source {
        Some(Source::Store(store)) => stored(store),
        _ => ipc::call(paths, request()).await,
    }
}

#[derive(Default)]
pub(super) struct HistoryPage {
    pub runs: Vec<Value>,
    pub next_cursor: Option<String>,
}

/// A sequence of history pages read from the same daemon or store.
#[derive(Default)]
pub(super) struct HistoryReader(Option<Source>);

impl HistoryReader {
    /// An empty state directory has no dashboard history and needs no DB.
    pub(super) async fn page(
        &mut self,
        paths: &Paths,
        query: &HistoryQuery,
    ) -> Result<HistoryPage> {
        history_page(paths, &mut self.0, query, Some(|| json!({"runs": []}))).await
    }
}

async fn history_page(
    paths: &Paths,
    source: &mut Option<Source>,
    query: &HistoryQuery,
    empty: Option<fn() -> Value>,
) -> Result<HistoryPage> {
    let mut page = read_page_or(
        paths,
        source,
        || Command::HistoryPage(query.clone()),
        |store| store.history_page(query, |run| Ok(serde_json::to_value(run)?)),
        empty,
    )
    .await?;
    let Some(Value::Array(runs)) = page.get_mut("runs").map(Value::take) else {
        bail!("history page without runs");
    };
    let next_cursor = match page.get_mut("next_cursor").map(Value::take) {
        Some(Value::String(cursor)) => Some(cursor),
        _ => None,
    };
    Ok(HistoryPage { runs, next_cursor })
}

/// The runs `command` selects, newest first: an array, or with `--page` or
/// `--cursor` one page of them as `{"runs", "next_cursor"}`. `--limit`
/// counts the runs returned, however many pages it takes to find them.
pub(super) async fn query(command: &HistoryCmd, paths: &Paths) -> Result<Value> {
    let paged = command.page || command.cursor.is_some();
    if command.all && paged {
        return Err(invalid(
            "--all reads every page; it takes neither --page nor --cursor",
        ));
    }
    if paged && command.limit == 0 {
        return Err(invalid("a page takes a --limit of at least 1"));
    }
    let mut query = plan(command, Utc::now())?;
    // Read with what Tern judges a run by, a run is cut down once more.
    let asked = command.fields.as_deref().filter(|_| command.needs_action);
    let wanted = if command.all {
        usize::MAX
    } else {
        command.limit
    };
    let mut runs = Vec::new();
    let mut source = None;
    while runs.len() < wanted {
        query.limit = wanted - runs.len();
        let page = history_page(paths, &mut source, &query, None).await?;
        for mut run in page.runs {
            if command.needs_action && !tern::needs_action(&run) {
                continue;
            }
            if let Some(fields) = asked {
                select_fields(&mut run, fields)?;
            }
            runs.push(run);
        }
        query.cursor = page.next_cursor;
        if query.cursor.is_none() {
            break;
        }
    }
    let runs = Value::Array(runs);
    Ok(if paged {
        Value::from_iter([("runs", runs), ("next_cursor", query.cursor.into())])
    } else {
        runs
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::RunRecord;
    use crate::store::{RunEvent, timeline::testing::run};
    use serde_json::json;
    use std::path::Path;

    const PR: &str = "https://github.com/acme/app/pull/12";

    pub(super) fn minute(minute: i64) -> DateTime<Utc> {
        "2026-10-11T00:00:00Z".parse::<DateTime<Utc>>().unwrap() + TimeDelta::minutes(minute)
    }

    fn command() -> HistoryCmd {
        HistoryCmd {
            interactive: false,
            task: None,
            limit: 20,
            since: None,
            until: None,
            time_field: None,
            status: None,
            reason: None,
            agent_started: false,
            needs_action: false,
            all: false,
            page: false,
            cursor: None,
            fields: None,
        }
    }

    /// A state directory no daemon serves.
    pub(super) fn paths(dir: &Path) -> Paths {
        Paths {
            config: dir.join("config.toml"),
            state_dir: dir.to_owned(),
            socket: dir.join("daemon.sock"),
            database: dir.join("state.sqlite3"),
            runs_dir: dir.join("runs"),
        }
    }

    /// Such a directory whose store holds `runs`, recorded in that order.
    pub(super) fn state(dir: &Path, runs: &[RunRecord]) -> Paths {
        let paths = paths(dir);
        let mut store = Store::open(&paths.database).unwrap();
        for run in runs {
            store.save(run, "recorded").unwrap();
        }
        paths
    }

    /// A run that still holds its task's lock.
    fn blocking(id: &str, at: i64, status: RunStatus) -> RunRecord {
        let mut run = run(id, "job", minute(at), status);
        run.released = false;
        run
    }

    fn ids(runs: &Value) -> Vec<&str> {
        runs.as_array()
            .unwrap()
            .iter()
            .map(|run| run["id"].as_str().unwrap())
            .collect()
    }

    pub(super) fn is_invalid(error: &eyre::Report) -> bool {
        matches!(
            error.downcast_ref::<CommandError>(),
            Some(CommandError {
                code: ErrorCode::InvalidArguments,
                ..
            })
        )
    }

    #[tokio::test]
    async fn needs_action_is_judged_as_in_tern_and_counted_after_the_judgement() {
        let dir = tempfile::tempdir().unwrap();
        let cleared = run("cleared", "job", minute(2), RunStatus::Failed);
        // It reported a pull request. Without a daemon nobody knows whether
        // that merge would release the task, so a human still has to look.
        let mut unclassified = blocking("unclassified", 4, RunStatus::Attention);
        unclassified.finished_at = Some(minute(4));
        unclassified.artifacts = vec![PR.into()];
        let mut stopping = blocking("stopping", 6, RunStatus::Interrupted);
        stopping.awaiting_stop = true;
        let paths = state(
            dir.path(),
            &[
                blocking("broken", 1, RunStatus::Failed),
                cleared,
                blocking("asking", 3, RunStatus::Attention),
                unclassified,
                run("done", "job", minute(5), RunStatus::Success),
                stopping,
                blocking("queued", 7, RunStatus::Queued),
            ],
        );

        // The two newest runs that hold a lock need nobody, so the two that
        // are asked for lie beyond the first page of two.
        let mut command = HistoryCmd {
            needs_action: true,
            limit: 2,
            ..command()
        };
        let newest = query(&command, &paths).await.unwrap();
        assert_eq!(ids(&newest), ["unclassified", "asking"]);
        command.all = true;
        let all = query(&command, &paths).await.unwrap();
        assert_eq!(ids(&all), ["unclassified", "asking", "broken"]);

        // A caller paging by itself gets the same runs, cut down to the
        // fields it names; a cursor alone continues.
        command.all = false;
        command.page = true;
        command.fields = Some("id, first_result_at".into());
        let page = query(&command, &paths).await.unwrap();
        assert_eq!(
            page["runs"],
            json!([
                {"id": "unclassified", "first_result_at": minute(4)},
                {"id": "asking", "first_result_at": null},
            ])
        );
        command.page = false;
        command.cursor = page["next_cursor"].as_str().map(str::to_owned);
        assert!(command.cursor.is_some());
        let rest = query(&command, &paths).await.unwrap();
        assert_eq!(
            rest,
            json!({
                "runs": [{"id": "broken", "first_result_at": null}],
                "next_cursor": null,
            })
        );

        // What only a daemon judges can be asked for without one.
        command.cursor = None;
        command.limit = 1;
        command.fields = Some("id,auto_clear_candidate,pr_closed_unmerged,pr_check".into());
        let unjudged = query(&command, &paths).await.unwrap();
        assert_eq!(
            unjudged,
            json!([{
                "id": "unclassified",
                "auto_clear_candidate": null,
                "pr_closed_unmerged": null,
                "pr_check": null,
            }])
        );

        // Tern judges a run by more than it is cut down to, and none of
        // that is returned unasked.
        command.fields = Some("id".into());
        assert_eq!(
            query(&command, &paths).await.unwrap(),
            json!([{"id": "unclassified"}])
        );
    }

    #[tokio::test]
    async fn a_start_deadline_reason_composes_with_status_task_and_agent_filters() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let mut store = Store::open(&paths.database).unwrap();
        for (id, task) in [("expired", "job"), ("other", "other-job")] {
            let mut expired = run(id, task, minute(2), RunStatus::Queued);
            expired.released = false;
            store.save(&expired, "queued").unwrap();
            expired.status = RunStatus::Skipped;
            expired.released = true;
            expired.finished_at = Some(minute(3));
            expired.updated_at = minute(3);
            store
                .save_event(
                    &expired,
                    "start deadline exceeded",
                    RunEvent::StartDeadlineExceeded,
                )
                .unwrap();
        }
        let locked = run("locked", "job", minute(1), RunStatus::Skipped);
        store.save(&locked, "same-task overlap skipped").unwrap();
        drop(store);

        let mut command = HistoryCmd {
            reason: Some(" start_deadline_exceeded ".into()),
            status: Some("skipped,success".into()),
            task: Some("job".into()),
            ..command()
        };
        assert_eq!(ids(&query(&command, &paths).await.unwrap()), ["expired"]);

        command.agent_started = true;
        assert!(ids(&query(&command, &paths).await.unwrap()).is_empty());

        command.agent_started = false;
        command.reason = Some("task_locked".into());
        assert_eq!(ids(&query(&command, &paths).await.unwrap()), ["locked"]);
    }

    #[tokio::test]
    async fn a_field_no_run_has_is_refused_even_when_no_run_matches() {
        let dir = tempfile::tempdir().unwrap();
        let paths = state(
            dir.path(),
            &[run("done", "job", minute(0), RunStatus::Success)],
        );
        let nothing = |fields: &str| HistoryCmd {
            status: Some("failed".into()),
            fields: Some(fields.into()),
            ..command()
        };
        assert_eq!(query(&nothing("id"), &paths).await.unwrap(), json!([]));
        for fields in ["id,prompt", "", "id,"] {
            let error = query(&nothing(fields), &paths).await.unwrap_err();
            assert!(is_invalid(&error), "{fields:?}: {error:#}");
        }
        // Each field once, however it is spaced and repeated.
        let done = HistoryCmd {
            fields: Some(" status ,id,status".into()),
            ..command()
        };
        assert_eq!(
            query(&done, &paths).await.unwrap(),
            json!([{"status": "success", "id": "done"}])
        );
    }

    #[tokio::test]
    async fn a_limit_alone_reads_what_the_plain_history_reads() {
        let dir = tempfile::tempdir().unwrap();
        let runs: Vec<RunRecord> = (0..5)
            .map(|at| run(&format!("run-{at}"), "job", minute(at), RunStatus::Success))
            .collect();
        let paths = state(dir.path(), &runs);
        let command = HistoryCmd {
            limit: 3,
            ..command()
        };
        let listed = query(&command, &paths).await.unwrap();
        let plain = Store::open_readonly(&paths.database)
            .unwrap()
            .history(None, 3)
            .unwrap();
        assert_eq!(listed, serde_json::to_value(plain).unwrap());
    }

    #[tokio::test]
    async fn options_that_contradict_or_cannot_be_read_are_refused_before_any_read() {
        let dir = tempfile::tempdir().unwrap();
        // Neither a daemon nor a store: reading would fail in another way.
        let paths = paths(dir.path());
        for command in [
            HistoryCmd {
                all: true,
                page: true,
                ..command()
            },
            HistoryCmd {
                all: true,
                cursor: Some("created_at.1.1".into()),
                ..command()
            },
            HistoryCmd {
                page: true,
                limit: 0,
                ..command()
            },
            HistoryCmd {
                since: Some("1h".into()),
                until: Some("2h".into()),
                ..command()
            },
            HistoryCmd {
                since: Some("yesterday".into()),
                ..command()
            },
            HistoryCmd {
                status: Some("failed,done".into()),
                ..command()
            },
            HistoryCmd {
                fields: Some("id,summery".into()),
                ..command()
            },
            HistoryCmd {
                needs_action: true,
                fields: Some(String::new()),
                ..command()
            },
        ] {
            let error = query(&command, &paths).await.unwrap_err();
            assert!(is_invalid(&error), "{command:?}: {error:#}");
        }
    }

    #[test]
    fn a_time_is_an_instant_or_a_duration_before_now() {
        let now: DateTime<Utc> = "2026-12-13T12:00:00Z".parse().unwrap();
        assert_eq!(
            instant("--since", "7d", now).unwrap(),
            now - TimeDelta::days(7)
        );
        assert_eq!(
            instant("--until", " 90m ", now).unwrap(),
            now - TimeDelta::minutes(90)
        );
        assert_eq!(
            instant("--since", "2026-12-01T09:00:00+09:00", now).unwrap(),
            "2026-12-01T00:00:00Z".parse::<DateTime<Utc>>().unwrap()
        );
        for raw in ["", "7", "yesterday", "2026-12-01"] {
            let error = instant("--since", raw, now).unwrap_err();
            assert!(is_invalid(&error), "{raw:?}");
        }

        let command = HistoryCmd {
            since: Some("2d".into()),
            until: Some("2026-12-13T00:00:00Z".into()),
            status: Some("failed, timed_out".into()),
            time_field: Some("first_result_at".into()),
            ..command()
        };
        let query = plan(&command, now).unwrap();
        assert_eq!(
            (query.since, query.until),
            (
                Some(now - TimeDelta::days(2)),
                Some(now - TimeDelta::hours(12))
            )
        );
        assert_eq!(query.statuses, [RunStatus::Failed, RunStatus::TimedOut]);
        assert_eq!(query.time_field, TimeField::FirstResultAt);
    }

    /// The store leaves out the runs that hold no lock before Tern judges
    /// the rest, so it must never leave out one Tern would have kept.
    #[test]
    fn every_run_that_needs_action_holds_its_task_s_lock() {
        for status in [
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
        ] {
            for released in [false, true] {
                for awaiting_stop in [false, true] {
                    // What a daemon may add to the run, or nothing without one.
                    for judged in [
                        json!({}),
                        json!({"auto_clear_candidate": true}),
                        json!({"auto_clear_candidate": false}),
                        json!({"auto_clear_candidate": false, "pr_closed_unmerged": true}),
                    ] {
                        let mut run = json!({
                            "status": status,
                            "released": released,
                            "awaiting_stop": awaiting_stop,
                            "finished_at": "2030-04-07T09:03:12Z",
                            "artifacts": [PR],
                        });
                        run.as_object_mut()
                            .unwrap()
                            .extend(judged.as_object().unwrap().clone());
                        assert!(
                            !tern::needs_action(&run) || (status.blocks_task() && !released),
                            "{run}"
                        );
                    }
                }
            }
        }
    }
}
