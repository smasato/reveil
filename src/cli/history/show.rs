//! One run and its events: the run whole, or its events alone.
//!
//! A run with many events outgrows one daemon reply, so both are read a page
//! at a time from the daemon, or from the store when no daemon runs.

use eyre::{Result, bail};
use serde::Deserialize;
use serde_json::Value;

use super::{Source, invalid, names, read_page};
use crate::cli::ShowCmd;
use crate::model::{Command, CommandError};
use crate::paths::Paths;
use crate::store::history::{ShowQuery, check_event_fields};

/// Most events in a page that names no limit: as many as `history` lists
/// runs by default.
const PAGE_EVENTS: usize = 20;

/// One page of a run as it was read.
struct Page {
    events: Vec<Value>,
    /// Where the next page continues, when one follows.
    next_cursor: Option<String>,
    /// The run itself, which only the last page of a whole run holds.
    run: Option<Value>,
}

async fn read_reply(
    paths: &Paths,
    query: &ShowQuery,
    source: &mut Option<Source>,
) -> Result<Value> {
    read_page(
        paths,
        source,
        || Command::ShowPage(query.clone()),
        |store| store.show_page(query, |run| Ok(serde_json::to_value(run)?)),
    )
    .await
}

/// The next page of `query`, from where its first page came.
async fn read(paths: &Paths, query: &ShowQuery, source: &mut Option<Source>) -> Result<Page> {
    let mut page = read_reply(paths, query, source).await?;
    let Some(Value::Array(events)) = page.get_mut("events").map(Value::take) else {
        bail!("show page without events");
    };
    let next_cursor = match page.get_mut("next_cursor").map(Value::take) {
        Some(Value::String(cursor)) => Some(cursor),
        _ => None,
    };
    Ok(Page {
        events,
        next_cursor,
        run: page.get_mut("run").map(Value::take),
    })
}

#[derive(Deserialize)]
pub(in crate::cli) struct RunSnapshot {
    pub run: Value,
    pub origin: Option<Value>,
    pub update: Option<Value>,
    pub cursor: Option<String>,
}

/// The current run plus any new state update and the cursor of any new event.
pub(in crate::cli) async fn snapshot(
    paths: &Paths,
    run_id: &str,
    after: Option<&str>,
) -> Result<RunSnapshot> {
    let reply = read_reply(paths, &ShowQuery::snapshot(run_id, after), &mut None).await?;
    Ok(serde_json::from_value(reply)?)
}

#[derive(Deserialize)]
pub(in crate::cli) struct EventPage {
    pub events: Vec<Value>,
    pub first_cursor: Option<String>,
    pub next_cursor: Option<String>,
}

/// An explicitly requested page of audit records, newest first.
pub(in crate::cli) async fn event_page(
    paths: &Paths,
    run_id: &str,
    before: Option<&str>,
    limit: usize,
) -> Result<EventPage> {
    let query = ShowQuery::newest_events(run_id, before, limit);
    Ok(serde_json::from_value(
        read_reply(paths, &query, &mut None).await?,
    )?)
}

/// A fresh run for actions that must never act on a stale target.
pub(in crate::cli) async fn state(paths: &Paths, run_id: &str) -> Result<Value> {
    read_page(
        paths,
        &mut None,
        || Command::RunState {
            run_id: run_id.to_owned(),
        },
        |store| {
            let run = store
                .get(run_id)?
                .ok_or_else(|| CommandError::run_not_found(run_id))?;
            Ok(serde_json::to_value(run)?)
        },
    )
    .await
}

/// Add the events of one more `page` to `all` that were read before it.
fn collect(all: &mut Vec<Value>, mut page: Vec<Value>) {
    if all.is_empty() {
        *all = page;
    } else {
        all.append(&mut page);
    }
}

/// The run `run_id` with all of its events, oldest first, as
/// `{"run", "events"}`, however many pages they take.
pub(in crate::cli) async fn run(run_id: &str, paths: &Paths) -> Result<Value> {
    let mut query = ShowQuery {
        run_id: run_id.to_owned(),
        ..ShowQuery::default()
    };
    let mut events = Vec::new();
    let mut source = None;
    loop {
        let page = read(paths, &query, &mut source).await?;
        collect(&mut events, page.events);
        if let Some(run) = page.run {
            return Ok(Value::from_iter([
                ("run", run),
                ("events", Value::Array(events)),
            ]));
        }
        if page.next_cursor.is_none() {
            bail!("show ended without the run");
        }
        query.cursor = page.next_cursor;
    }
}

/// The run `command` names with all of its events. What cuts down or pages
/// events is refused: only `--events-only` returns them by themselves.
pub(in crate::cli) async fn whole(command: &ShowCmd, paths: &Paths) -> Result<Value> {
    if command.page
        || command.limit.is_some()
        || command.cursor.is_some()
        || command.fields.is_some()
    {
        return Err(invalid(
            "--page, --limit, --cursor and --fields take --events-only",
        ));
    }
    run(&command.run, paths).await
}

/// The events of the run `command` names, oldest first: an array, or with
/// `--page` or `--cursor` one page of them as `{"events", "next_cursor"}`.
/// `--limit` counts the events returned, however many reads they take.
/// Without it only a page is limited, so the array holds every event.
pub(in crate::cli) async fn events(command: &ShowCmd, paths: &Paths) -> Result<Value> {
    let paged = command.page || command.cursor.is_some();
    if command.limit == Some(0) {
        return Err(invalid("--limit takes at least 1"));
    }
    let wanted = command.limit.or(paged.then_some(PAGE_EVENTS));
    let fields = command.fields.as_deref().map(names);
    if let Some(fields) = &fields {
        check_event_fields(fields)?;
    }
    let mut query = ShowQuery {
        run_id: command.run.clone(),
        events_only: true,
        fields,
        limit: None,
        cursor: command.cursor.clone(),
        mode: None,
    };
    let mut events = Vec::new();
    let mut source = None;
    loop {
        query.limit = wanted.map(|wanted| wanted - events.len());
        let page = read(paths, &query, &mut source).await?;
        collect(&mut events, page.events);
        query.cursor = page.next_cursor;
        if query.cursor.is_none() || wanted.is_some_and(|wanted| events.len() >= wanted) {
            break;
        }
    }
    let events = Value::Array(events);
    Ok(if paged {
        Value::from_iter([("events", events), ("next_cursor", query.cursor.into())])
    } else {
        events
    })
}

#[cfg(test)]
mod tests {
    use super::super::tests::{is_invalid, minute, paths, state};
    use super::*;
    use crate::model::{CommandError, ErrorCode, RunStatus};
    use crate::store::Store;
    use crate::store::timeline::testing::run as recorded;
    use serde_json::json;

    /// The events of the run `run`, as `show RUN --events-only` asks for them.
    fn only(run: &str) -> ShowCmd {
        ShowCmd {
            run: run.into(),
            events_only: true,
            limit: None,
            page: false,
            cursor: None,
            fields: None,
        }
    }

    #[tokio::test]
    async fn a_run_is_shown_whole_however_many_pages_its_events_take() {
        let dir = tempfile::tempdir().unwrap();
        // Every event holds the run, so these four outgrow a daemon reply.
        let mut large = recorded("large", "job", minute(0), RunStatus::Success);
        large.summary = Some("x".repeat(1024 * 1024 + 1024));
        let saves = [large.clone(), large.clone(), large.clone(), large.clone()];
        let paths = state(dir.path(), &saves);

        let shown = run("large", &paths).await.unwrap();
        let events = Store::open_readonly(&paths.database)
            .unwrap()
            .events("large")
            .unwrap();
        assert_eq!(events.len(), 4);
        assert!(serde_json::to_vec(&events).unwrap().len() > 4 * 1024 * 1024);
        assert_eq!(shown, json!({"run": large, "events": events}));
    }

    #[tokio::test]
    async fn events_alone_are_cut_down_limited_and_paged() {
        let dir = tempfile::tempdir().unwrap();
        let stages = [RunStatus::Queued, RunStatus::Working, RunStatus::Success]
            .map(|status| recorded("shown", "job", minute(0), status));
        let paths = state(dir.path(), &stages);
        let mut command = only("shown");

        // By themselves they are every event, whole and oldest first.
        let whole = Store::open_readonly(&paths.database)
            .unwrap()
            .events("shown")
            .unwrap();
        assert_eq!(events(&command, &paths).await.unwrap(), json!(whole));

        command.fields = Some("status, reason".into());
        assert_eq!(
            events(&command, &paths).await.unwrap(),
            json!([
                {"status": "queued", "reason": "recorded"},
                {"status": "working", "reason": "recorded"},
                {"status": "success", "reason": "recorded"},
            ])
        );

        // A limit alone returns the oldest events; a page says where the
        // rest continues, and a cursor alone continues there.
        command.fields = Some("status".into());
        command.limit = Some(2);
        assert_eq!(
            events(&command, &paths).await.unwrap(),
            json!([{"status": "queued"}, {"status": "working"}])
        );
        command.page = true;
        let page = events(&command, &paths).await.unwrap();
        assert_eq!(
            page["events"],
            json!([{"status": "queued"}, {"status": "working"}])
        );
        command.page = false;
        command.cursor = page["next_cursor"].as_str().map(str::to_owned);
        assert!(command.cursor.is_some());
        assert_eq!(
            events(&command, &paths).await.unwrap(),
            json!({"events": [{"status": "success"}], "next_cursor": null})
        );
    }

    #[tokio::test]
    async fn only_a_page_is_limited_when_no_limit_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let saves = vec![recorded("shown", "job", minute(0), RunStatus::Queued); 22];
        let paths = state(dir.path(), &saves);
        let mut command = ShowCmd {
            page: true,
            fields: Some("reason".into()),
            ..only("shown")
        };
        let page = events(&command, &paths).await.unwrap();
        assert_eq!(page["events"].as_array().unwrap().len(), PAGE_EVENTS);
        command.page = false;
        command.cursor = page["next_cursor"].as_str().map(str::to_owned);
        let rest = events(&command, &paths).await.unwrap();
        assert_eq!(rest["events"].as_array().unwrap().len(), 2);
        assert_eq!(rest["next_cursor"], Value::Null);
        // By themselves, the events still come all at once.
        command.cursor = None;
        let all = events(&command, &paths).await.unwrap();
        assert_eq!(all.as_array().unwrap().len(), 22);
    }

    #[tokio::test]
    async fn options_that_contradict_or_name_no_field_are_refused_before_any_read() {
        let dir = tempfile::tempdir().unwrap();
        // Neither a daemon nor a store: reading would fail in another way.
        let paths = paths(dir.path());
        for command in [
            ShowCmd {
                limit: Some(0),
                ..only("r")
            },
            ShowCmd {
                page: true,
                limit: Some(0),
                ..only("r")
            },
            ShowCmd {
                fields: Some("at,summary".into()),
                ..only("r")
            },
            ShowCmd {
                fields: Some(String::new()),
                ..only("r")
            },
        ] {
            let error = events(&command, &paths).await.unwrap_err();
            assert!(is_invalid(&error), "{command:?}: {error:#}");
        }
        // Only events by themselves are cut down or paged.
        let with_run = || ShowCmd {
            events_only: false,
            ..only("r")
        };
        for command in [
            ShowCmd {
                limit: Some(1),
                ..with_run()
            },
            ShowCmd {
                page: true,
                ..with_run()
            },
            ShowCmd {
                cursor: Some("r.1".into()),
                ..with_run()
            },
            ShowCmd {
                fields: Some("at".into()),
                ..with_run()
            },
        ] {
            let error = whole(&command, &paths).await.unwrap_err();
            assert!(is_invalid(&error), "{command:?}: {error:#}");
        }
    }

    #[tokio::test]
    async fn a_run_nobody_recorded_is_unknown_with_or_without_its_events() {
        let dir = tempfile::tempdir().unwrap();
        let known = recorded("known", "job", minute(0), RunStatus::Queued);
        let paths = state(dir.path(), &[known]);
        for error in [
            run("missing", &paths).await.unwrap_err(),
            events(&only("missing"), &paths).await.unwrap_err(),
        ] {
            assert!(
                matches!(
                    error.downcast_ref::<CommandError>(),
                    Some(CommandError {
                        code: ErrorCode::RunNotFound,
                        ..
                    })
                ),
                "{error:#}"
            );
        }
    }
}
