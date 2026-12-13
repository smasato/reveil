//! History beyond the newest runs: filters, projection and paging.
//!
//! The daemon, or the store when no daemon runs, selects and orders the runs
//! a page at a time. What only the CLI knows is applied here: whether a run
//! needs action, as Tern judges it, and which fields the caller wants.

use chrono::{DateTime, TimeDelta, Utc};
use eyre::{Result, bail};
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::{HistoryCmd, offline_store, select_fields, tern};
use crate::ipc;
use crate::model::{Command, CommandError, ErrorCode, RunStatus};
use crate::paths::Paths;
use crate::store::Store;
use crate::store::history::{HistoryQuery, TimeField};

fn invalid(message: impl Into<String>) -> eyre::Report {
    CommandError::new(ErrorCode::InvalidArguments, message).into()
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

/// Whether `--fields` names `field`.
fn asks_for(command: &HistoryCmd, field: &str) -> bool {
    command
        .fields
        .as_deref()
        .is_some_and(|fields| fields.split(',').any(|name| name.trim() == field))
}

/// Spell out the daemon's judgements where `run` lacks them, so that they
/// can be asked for by name: both are unknown without a daemon, and a
/// daemon that judged the run names a closed pull request only if it saw one.
fn judgements(run: &mut Value, candidate: bool, closed: bool) {
    let Some(run) = run.as_object_mut() else {
        return;
    };
    if closed {
        let unseen = if run.contains_key("auto_clear_candidate") {
            Value::Bool(false)
        } else {
            Value::Null
        };
        run.entry("pr_closed_unmerged").or_insert(unseen);
    }
    if candidate {
        run.entry("auto_clear_candidate").or_insert(Value::Null);
    }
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
        first_result: asks_for(command, "first_result_at"),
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

/// The next page of `query`. Only the first read may find the daemon absent
/// and turn to the store; a daemon that fails or stops later is an error.
async fn read_page(
    paths: &Paths,
    query: &HistoryQuery,
    source: &mut Option<Source>,
) -> Result<Value> {
    let request = || Command::HistoryPage(query.clone());
    if source.is_none() {
        match ipc::call_opt(paths, request()).await? {
            Some(page) => {
                *source = Some(Source::Daemon);
                return Ok(page);
            }
            None => *source = Some(Source::Store(offline_store(paths)?)),
        }
    }
    match source {
        Some(Source::Store(store)) => {
            store.history_page(query, |run| Ok(serde_json::to_value(run)?))
        }
        _ => ipc::call(paths, request()).await,
    }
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
    let candidate = asks_for(command, "auto_clear_candidate");
    let closed = asks_for(command, "pr_closed_unmerged");
    let wanted = if command.all {
        usize::MAX
    } else {
        command.limit
    };
    let mut runs = Vec::new();
    let mut source = None;
    while runs.len() < wanted {
        query.limit = wanted - runs.len();
        let mut page = read_page(paths, &query, &mut source).await?;
        let Some(Value::Array(rows)) = page.get_mut("runs").map(Value::take) else {
            bail!("history page without runs");
        };
        for mut run in rows {
            if command.needs_action && !tern::needs_action(&run) {
                continue;
            }
            if let Some(fields) = &command.fields {
                if candidate || closed {
                    judgements(&mut run, candidate, closed);
                }
                select_fields(&mut run, fields)?;
            }
            runs.push(run);
        }
        query.cursor = match page.get_mut("next_cursor").map(Value::take) {
            Some(Value::String(cursor)) => Some(cursor),
            _ => None,
        };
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
    use crate::store::timeline::testing::run;
    use serde_json::json;
    use std::path::Path;

    const PR: &str = "https://github.com/acme/app/pull/12";

    fn minute(minute: i64) -> DateTime<Utc> {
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
    fn paths(dir: &Path) -> Paths {
        Paths {
            config: dir.join("config.toml"),
            state_dir: dir.to_owned(),
            socket: dir.join("daemon.sock"),
            database: dir.join("state.sqlite3"),
            runs_dir: dir.join("runs"),
        }
    }

    /// Such a directory whose store holds `runs`.
    fn state(dir: &Path, runs: &[RunRecord]) -> Paths {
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

    fn is_invalid(error: &eyre::Report) -> bool {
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
        command.fields = Some("id,auto_clear_candidate,pr_closed_unmerged".into());
        let unjudged = query(&command, &paths).await.unwrap();
        assert_eq!(
            unjudged,
            json!([{
                "id": "unclassified",
                "auto_clear_candidate": null,
                "pr_closed_unmerged": null,
            }])
        );
    }

    #[test]
    fn a_daemon_that_judged_a_run_names_a_closed_pull_request_only_if_it_saw_one() {
        let spelled_out = |mut run: Value| {
            judgements(&mut run, true, true);
            run
        };
        assert_eq!(
            spelled_out(json!({"auto_clear_candidate": true})),
            json!({"auto_clear_candidate": true, "pr_closed_unmerged": false})
        );
        let closed = json!({"auto_clear_candidate": false, "pr_closed_unmerged": true});
        assert_eq!(spelled_out(closed.clone()), closed);
        // Asked for one of the two, a run gains only that one.
        let mut unjudged = json!({});
        judgements(&mut unjudged, false, true);
        assert_eq!(unjudged, json!({"pr_closed_unmerged": null}));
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
