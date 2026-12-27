//! One run and its events, read in pages that each fit one daemon reply.

use eyre::{Context, Result};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{PAGE_BYTES, PAGE_ROWS, invalid, json_len};
use crate::model::{CommandError, RunRecord};
use crate::store::{Store, decode_json, events::KIND};

/// Every field an event has at its top level: those all events share, those
/// a kind adds, and the `data` of a note.
const FIELDS: [&str; 19] = [
    "version",
    "kind",
    "at",
    "status",
    "reason",
    "run",
    "window",
    "remaining",
    "resets_at",
    "follow_up",
    "guard",
    "settings",
    "last_due",
    "probe_micros",
    "fingerprint",
    "due_at",
    "source_run",
    "base_sha",
    "data",
];

/// Which part of a run one page of `show` holds. An unknown field is refused,
/// so an option this build does not know is never silently ignored.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShowQuery {
    pub run_id: String,
    /// Leave out the run itself, which the last page holds otherwise.
    #[serde(default)]
    pub events_only: bool,
    /// Only these fields of every event, in this order; the whole event
    /// when `None`. An event has `null` for a field its kind lacks.
    pub fields: Option<Vec<String>>,
    /// Most events in the page, which may hold fewer and still continue; as
    /// many as fit when `None`.
    pub limit: Option<usize>,
    /// `next_cursor` of the page this one continues, or the last observed
    /// event in snapshot mode.
    pub cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<ShowMode>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShowMode {
    Snapshot,
    NewestEvents,
}

impl ShowQuery {
    pub(crate) fn snapshot(run_id: &str, after: Option<&str>) -> Self {
        Self {
            run_id: run_id.to_owned(),
            cursor: after.map(str::to_owned),
            mode: Some(ShowMode::Snapshot),
            ..Self::default()
        }
    }

    pub(crate) fn newest_events(run_id: &str, before: Option<&str>, limit: usize) -> Self {
        Self {
            run_id: run_id.to_owned(),
            events_only: true,
            cursor: before.map(str::to_owned),
            limit: Some(limit),
            mode: Some(ShowMode::NewestEvents),
            ..Self::default()
        }
    }
}

/// The SQL of an event cut down to `names`, each once and in that order.
/// Naming none, or a field that no event has, is refused.
fn projection(names: &[String]) -> Result<String> {
    let mut fields: Vec<&str> = Vec::with_capacity(names.len());
    for name in names {
        let Some(field) = FIELDS.into_iter().find(|field| *field == name.as_str()) else {
            return Err(invalid(format!(
                "unknown field '{name}'; an event has {}",
                FIELDS.join(", ")
            )));
        };
        if !fields.contains(&field) {
            fields.push(field);
        }
    }
    if fields.is_empty() {
        return Err(invalid(
            "fields names at least one field of an event".into(),
        ));
    }
    // Only the fixed names above make up the text. `->` keeps a field as the
    // JSON it is and yields `null` for one that the event lacks.
    let pairs: Vec<String> = fields
        .iter()
        .map(|field| format!("'{field}', events.data -> '$.{field}'"))
        .collect();
    Ok(format!("json_object({})", pairs.join(", ")))
}

/// Refuse `names` unless an event can be cut down to them.
pub(crate) fn check_event_fields(names: &[String]) -> Result<()> {
    projection(names).map(drop)
}

/// The event that a cursor of the run `run_id` continues after.
fn parse_cursor(run_id: &str, raw: &str) -> Result<i64> {
    raw.rsplit_once('.')
        .filter(|(run, _)| *run == run_id)
        .and_then(|(_, event)| event.parse().ok())
        .ok_or_else(|| {
            invalid(format!(
                "cursor {raw:?} does not continue the events of run {run_id}"
            ))
        })
}

impl Store {
    /// Run state plus small audit deltas, independent of the size of history.
    fn show_snapshot(
        &self,
        run_id: &str,
        after: Option<i64>,
        to_value: impl FnOnce(&RunRecord) -> Result<Value>,
    ) -> Result<Value> {
        // An offline read can race a daemon coming up and appending events.
        let tx = self.conn.unchecked_transaction()?;
        let run = self
            .get(run_id)?
            .ok_or_else(|| CommandError::run_not_found(run_id))?;
        let mut snapshot = to_value(&run)?;
        self.add_loop_outcome(&run, &mut snapshot)?;
        let newest = tx
            .query_row(
                "SELECT id FROM events WHERE run_id = ?1 AND id > ?2 ORDER BY id DESC LIMIT 1",
                params![run_id, after.unwrap_or(0)],
                |row| row.get::<_, i64>(0),
            )
            .optional()?;

        let mut page = Map::new();
        page.insert("run".to_owned(), snapshot);
        if let Some(newest) = newest {
            let cursor = format!("{run_id}.{newest}");
            page.insert("cursor".to_owned(), cursor.into());
            // Notes may be newer than the last state change. They advance
            // the history cursor without replacing the reason for that state.
            if let Some(update) = tx
                .query_row(
                    "SELECT json_object('at', data -> '$.at', 'reason', reason, \
                                        'status', data -> '$.status', \
                                        'source_run', data -> '$.source_run') \
                     FROM events WHERE run_id = ?1 AND id > ?2 \
                       AND json_type(data, '$.status') = 'text' \
                     ORDER BY id DESC LIMIT 1",
                    params![run_id, after.unwrap_or(0)],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
            {
                page.insert("update".to_owned(), decode_json(&update, "run update")?);
            }

            // The queue, pull, or follow-up binding is recorded before any
            // later segment starts. Only the first read needs the origin.
            if after.is_none() {
                let origin: String = tx.query_row(
                    &format!(
                        "SELECT json_object('version', 1, 'kind', {KIND}, \
                                            'reason', reason, 'source_run', \
                                            COALESCE(data ->> '$.follow_up.source_run', \
                                                     data ->> '$.source_run'), \
                                            'settings', data -> '$.settings') \
                         FROM events WHERE run_id = ?1 ORDER BY id LIMIT 1",
                    ),
                    [run_id],
                    |row| row.get(0),
                )?;
                page.insert("origin".to_owned(), decode_json(&origin, "run origin")?);
            }
        }
        tx.commit()?;
        Ok(Value::Object(page))
    }

    /// One page of the run `query` names. By default its events are oldest
    /// first, with the run attached to the last page when requested. It may
    /// follow its last events alone if they do not fit together. The dashboard
    /// instead reads either an independent snapshot or a newest-first page
    /// whose `first_cursor` identifies its first event.
    pub fn show_page(
        &self,
        query: &ShowQuery,
        to_value: impl FnOnce(&RunRecord) -> Result<Value>,
    ) -> Result<Value> {
        if query.limit == Some(0) {
            return Err(invalid("a page of events holds at least one event".into()));
        }
        let cursor = query
            .cursor
            .as_deref()
            .map(|raw| parse_cursor(&query.run_id, raw))
            .transpose()?;
        if query.mode == Some(ShowMode::Snapshot) {
            if query.events_only || query.fields.is_some() || query.limit.is_some() {
                return Err(invalid("a run snapshot does not page events".into()));
            }
            return self.show_snapshot(&query.run_id, cursor, to_value);
        }
        let newest = query.mode == Some(ShowMode::NewestEvents);
        if newest && !query.events_only {
            return Err(invalid("newest-first pages contain events only".into()));
        }
        let cut = query.fields.as_deref().map(projection).transpose()?;
        let (bound, order) = match (newest, cursor.is_some()) {
            (true, true) => ("AND events.id < ?2", "DESC"),
            (true, false) => ("", "DESC"),
            (false, true) => ("AND events.id > ?2", "ASC"),
            (false, false) => ("", "ASC"),
        };
        let limit = query.limit.unwrap_or(PAGE_ROWS).min(PAGE_ROWS);

        // The run's own row tells a run without a further event from a run
        // nobody recorded.
        let mut read = self
            .conn
            .prepare(&format!(
                "SELECT events.id, {} FROM runs LEFT JOIN events \
                 ON events.run_id = runs.id {bound} \
                 WHERE runs.id = ?1 ORDER BY events.id {order} LIMIT ?3",
                cut.as_deref().unwrap_or("events.data")
            ))
            .wrap_err("prepare events page query")?;
        // One event more than the page holds tells whether another follows.
        let mut rows = read
            .query(params![query.run_id, cursor, limit as i64 + 1])
            .wrap_err("run events page query")?;
        let mut events = Vec::new();
        let mut bytes = 0;
        let mut first = None;
        let mut last = 0;
        let mut recorded = false;
        let mut more = false;
        while let Some(row) = rows.next().wrap_err("read events page")? {
            recorded = true;
            let Some(id) = row.get::<_, Option<i64>>(0)? else {
                break;
            };
            let raw = row.get_ref(1)?.as_str()?;
            if events.len() == limit || (!events.is_empty() && bytes + raw.len() > PAGE_BYTES) {
                more = true;
                break;
            }
            bytes += raw.len();
            events.push(decode_json::<Value>(raw, "event")?);
            first.get_or_insert(id);
            last = id;
        }
        if !recorded {
            return Err(CommandError::run_not_found(&query.run_id).into());
        }

        let mut page = Map::new();
        if !more && !query.events_only {
            let run = self
                .get(&query.run_id)?
                .ok_or_else(|| CommandError::run_not_found(&query.run_id))?;
            let run = to_value(&run)?;
            if events.is_empty() || bytes + json_len(&run)? <= PAGE_BYTES {
                page.insert("run".to_owned(), run);
            } else {
                more = true;
            }
        }
        if newest {
            let first_cursor = first.map(|id| format!("{}.{id}", query.run_id));
            page.insert("first_cursor".to_owned(), first_cursor.into());
        }
        // Whatever the limit or the size left out follows the last event here.
        let next_cursor = more.then(|| format!("{}.{last}", query.run_id));
        page.insert("events".to_owned(), Value::Array(events));
        page.insert("next_cursor".to_owned(), next_cursor.into());
        Ok(Value::Object(page))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ErrorCode, FOLLOW_UP_LIFETIME, FollowUp, ModelSettings, RunStatus};
    use crate::store::RunEvent;
    use crate::store::events::KINDS;
    use crate::store::timeline::testing::run;
    use chrono::{DateTime, TimeDelta, Utc};
    use serde_json::json;

    fn minute(minute: i64) -> DateTime<Utc> {
        "2026-10-11T00:00:00Z".parse::<DateTime<Utc>>().unwrap() + TimeDelta::minutes(minute)
    }

    fn store(dir: &tempfile::TempDir) -> Store {
        Store::open(&dir.path().join("state.sqlite3")).unwrap()
    }

    /// The whole of the run `run_id`.
    fn query(run_id: &str) -> ShowQuery {
        ShowQuery {
            run_id: run_id.into(),
            ..ShowQuery::default()
        }
    }

    /// The events of the run `run_id`, cut down to `names`.
    fn cut_to(run_id: &str, names: &[&str]) -> ShowQuery {
        ShowQuery {
            events_only: true,
            fields: Some(names.iter().map(|name| (*name).to_owned()).collect()),
            ..query(run_id)
        }
    }

    /// A run as a store read without a daemon renders it.
    fn stored(run: &RunRecord) -> Result<Value> {
        Ok(serde_json::to_value(run)?)
    }

    /// Every page of `query` in order.
    fn pages(store: &Store, mut query: ShowQuery) -> Vec<Value> {
        let mut pages = Vec::new();
        loop {
            let page = store.show_page(&query, stored).unwrap();
            // No page may outgrow what a daemon reply carries.
            assert!(serde_json::to_vec(&page).unwrap().len() < 4 * 1024 * 1024);
            let next = page["next_cursor"].as_str().map(str::to_owned);
            pages.push(page);
            let Some(next) = next else {
                return pages;
            };
            query.cursor = Some(next);
        }
    }

    /// The reason of every event in `page`.
    fn reasons(page: &Value) -> Vec<&str> {
        page["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|event| event["reason"].as_str().unwrap())
            .collect()
    }

    fn code(store: &Store, query: &ShowQuery) -> ErrorCode {
        let error = store.show_page(query, stored).unwrap_err();
        error.downcast_ref::<CommandError>().unwrap().code
    }

    #[test]
    fn pages_continue_in_the_order_of_the_events_and_the_last_holds_the_run() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let mut shown = run("shown", "job", minute(0), RunStatus::Queued);
        let other = run("other", "job", minute(0), RunStatus::Queued);
        for reason in ["a", "b", "c"] {
            store.save(&shown, reason).unwrap();
            // The events of another run lie between those of this one.
            store.save(&other, reason).unwrap();
        }
        assert_eq!(
            store.show_page(&query("shown"), stored).unwrap(),
            json!({
                "run": shown,
                "events": store.events("shown").unwrap(),
                "next_cursor": null,
            })
        );

        let mut paged = ShowQuery {
            limit: Some(2),
            ..query("shown")
        };
        let first = store.show_page(&paged, stored).unwrap();
        assert_eq!(reasons(&first), ["a", "b"]);
        assert!(first.get("run").is_none());
        // What is recorded meanwhile follows, and the run is as that left it.
        shown.status = RunStatus::Skipped;
        store.save(&shown, "d").unwrap();
        paged.cursor = first["next_cursor"].as_str().map(str::to_owned);
        let second = store.show_page(&paged, stored).unwrap();
        assert_eq!(reasons(&second), ["c", "d"]);
        assert_eq!(second["run"], json!(shown));
        assert_eq!(second["next_cursor"], Value::Null);

        // Asked for events only, no page holds the run.
        let only = ShowQuery {
            events_only: true,
            limit: Some(3),
            ..query("shown")
        };
        let read = pages(&store, only);
        assert_eq!(
            read.iter().map(reasons).collect::<Vec<_>>(),
            [vec!["a", "b", "c"], vec!["d"]]
        );
        assert!(read.iter().all(|page| page.get("run").is_none()));

        // A cursor continues the run it came from and no other.
        let foreign = ShowQuery {
            cursor: paged.cursor.clone(),
            ..query("other")
        };
        assert!(matches!(
            code(&store, &foreign),
            ErrorCode::InvalidArguments
        ));
        let empty = ShowQuery {
            limit: Some(0),
            ..query("shown")
        };
        assert!(matches!(code(&store, &empty), ErrorCode::InvalidArguments));
        // A run nobody recorded is no run without events.
        for events_only in [false, true] {
            let missing = ShowQuery {
                events_only,
                ..query("missing")
            };
            assert!(matches!(code(&store, &missing), ErrorCode::RunNotFound));
        }
    }

    #[test]
    fn newest_event_pages_continue_at_the_boundary_even_if_more_events_arrive() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let shown = run("report.daily", "job", minute(0), RunStatus::Queued);
        let other = run("other", "job", minute(0), RunStatus::Queued);
        for reason in ["first", "second", "third", "fourth"] {
            store.save(&shown, reason).unwrap();
            store.save(&other, "not part of this run").unwrap();
        }
        let first = store
            .show_page(&ShowQuery::newest_events(&shown.id, None, 2), stored)
            .unwrap();
        assert_eq!(reasons(&first), ["fourth", "third"]);
        store.save(&shown, "fifth").unwrap();

        let cursor = first["next_cursor"].as_str().unwrap();
        let older = store
            .show_page(
                &ShowQuery::newest_events(&shown.id, Some(cursor), 2),
                stored,
            )
            .unwrap();
        assert_eq!(reasons(&older), ["second", "first"]);
        assert_eq!(older["next_cursor"], Value::Null);
        assert!(matches!(
            code(
                &store,
                &ShowQuery::newest_events(&other.id, Some(cursor), 2)
            ),
            ErrorCode::InvalidArguments
        ));
    }

    #[test]
    fn snapshot_keeps_the_legacy_pull_reason_and_does_not_treat_a_note_as_state() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let mut shown = run("report", "job", minute(0), RunStatus::Queued);
        let pull = "run pulled forward for usage: provider/5h has time left";
        store.save(&shown, pull).unwrap();
        store
            .conn
            .execute(
                "UPDATE events SET data = json_remove(data, '$.kind', '$.version')",
                [],
            )
            .unwrap();
        shown.status = RunStatus::Working;
        store.save(&shown, "started").unwrap();
        let first = store
            .show_page(&ShowQuery::snapshot(&shown.id, None), stored)
            .unwrap();
        assert_eq!(first["run"]["status"], "working");
        assert_eq!(first["origin"]["kind"], "usage_pulled_forward");
        assert_eq!(first["origin"]["reason"], pull);
        assert_eq!(first["update"]["reason"], "started");

        shown.status = RunStatus::Success;
        store.save(&shown, "result saved").unwrap();
        store
            .note(&shown.id, minute(1), "next run accepted", json!({}))
            .unwrap();
        let delta = store
            .show_page(
                &ShowQuery::snapshot(&shown.id, first["cursor"].as_str()),
                stored,
            )
            .unwrap();
        assert_eq!(delta["run"]["status"], "success");
        assert_eq!(delta["update"]["reason"], "result saved");

        store
            .note(&shown.id, minute(1), "override recorded", json!({}))
            .unwrap();
        let notes_only = store
            .show_page(
                &ShowQuery::snapshot(&shown.id, delta["cursor"].as_str()),
                stored,
            )
            .unwrap();
        assert_ne!(notes_only["cursor"], delta["cursor"]);
        assert!(notes_only.get("update").is_none());
    }

    #[test]
    fn a_page_ends_before_the_reply_limit_and_a_run_without_room_follows_alone() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        // Every event holds the run, so each is as large as the run is.
        let mut large = run("large", "job", minute(0), RunStatus::Success);
        large.summary = Some("x".repeat(PAGE_BYTES * 2 / 5));
        for reason in ["a", "b", "c", "d"] {
            store.save(&large, reason).unwrap();
        }
        let read = pages(&store, query("large"));
        assert_eq!(
            read.iter().map(reasons).collect::<Vec<_>>(),
            [vec!["a", "b"], vec!["c", "d"], vec![]]
        );
        assert!(read[..2].iter().all(|page| page.get("run").is_none()));
        assert_eq!(read[2]["run"], json!(large));

        // With room beside the last events, the run comes with them.
        store.save(&large, "e").unwrap();
        let read = pages(&store, query("large"));
        assert_eq!(
            read.iter().map(reasons).collect::<Vec<_>>(),
            [vec!["a", "b"], vec!["c", "d"], vec!["e"]]
        );
        assert_eq!(read[2]["run"], json!(large));

        // Cut down to a small field, every event fits one page.
        assert_eq!(
            pages(&store, cut_to("large", &["reason"])),
            [json!({
                "events": [
                    {"reason": "a"},
                    {"reason": "b"},
                    {"reason": "c"},
                    {"reason": "d"},
                    {"reason": "e"},
                ],
                "next_cursor": null,
            })]
        );
    }

    #[test]
    fn an_event_cut_down_to_fields_keeps_them_as_they_are_and_has_null_for_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let shown = run("shown", "job", minute(0), RunStatus::Queued);
        let launch = RunEvent::Launch { fingerprint: "f-1" };
        store.save_event(&shown, "launched", launch).unwrap();
        let noted = json!({"override": {"kept": true, "tries": 1}});
        store.note("shown", minute(1), "noted", noted).unwrap();
        // Written before events had a kind.
        store.save(&shown, "old").unwrap();
        store
            .conn
            .execute(
                "UPDATE events SET data = json_remove(data, '$.version', '$.kind') \
                 WHERE reason = 'old'",
                [],
            )
            .unwrap();

        let names = ["reason", "kind", "fingerprint", "data", "run", "reason"];
        let cut = store.show_page(&cut_to("shown", &names), stored).unwrap();
        // Each field is what the whole event has for it.
        let whole = store.events("shown").unwrap();
        let expected: Vec<Value> = whole
            .iter()
            .map(|event| {
                Value::from_iter(
                    names.map(|name| (name, event.get(name).cloned().unwrap_or_default())),
                )
            })
            .collect();
        assert_eq!(cut["events"], json!(expected));
        assert_eq!(
            cut["events"][0],
            json!({
                "reason": "launched",
                "kind": "launch",
                "fingerprint": "f-1",
                "data": null,
                "run": shown,
            })
        );
        assert_eq!(
            cut["events"][1],
            json!({
                "reason": "noted",
                "kind": "note",
                "fingerprint": null,
                "data": {"override": {"kept": true, "tries": 1}},
                "run": null,
            })
        );
        assert_eq!(cut["events"][2]["kind"], Value::Null);

        // A field of the run is no field of its events, and none is no cut.
        for names in [&["reason", "summary"][..], &[""], &[]] {
            assert!(
                matches!(
                    code(&store, &cut_to("shown", names)),
                    ErrorCode::InvalidArguments
                ),
                "{names:?}"
            );
        }
        // That is refused before the run is looked for.
        assert!(matches!(
            code(&store, &cut_to("missing", &["summary"])),
            ErrorCode::InvalidArguments
        ));
    }

    #[test]
    fn every_field_an_event_is_saved_with_can_be_asked_for() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store(&dir);
        let at = minute(0);
        let shown = run("shown", "job", at, RunStatus::Queued);
        let follow_up = FollowUp {
            task_id: "job".into(),
            key: "ci".into(),
            reason: "Check CI".into(),
            reference: None,
            due_at: at,
            expires_at: at + FOLLOW_UP_LIFETIME,
            source_run: "source".into(),
            attempt: 1,
        };
        let guard = serde_json::from_value(json!({"repo":"digest"})).unwrap();
        let settings = ModelSettings::default();
        let events = [
            RunEvent::State,
            RunEvent::LoopQueued,
            RunEvent::PollQueued,
            RunEvent::ManualQueued {
                guard: &guard,
                settings: Some(&settings),
            },
            RunEvent::MissedInterval { last_due: at },
            RunEvent::StartDeadlineExceeded,
            RunEvent::UsagePulledForward {
                window: "provider/5h",
                remaining: 1.0,
                resets_at: at,
            },
            RunEvent::FollowUpQueued {
                follow_up: &follow_up,
            },
            RunEvent::ProbeStarted,
            RunEvent::ProbePassed { probe_micros: 42 },
            RunEvent::Launch {
                fingerprint: "fingerprint",
            },
            RunEvent::WorktreePrepared { base_sha: "sha" },
            RunEvent::AgentLaunchRequested {
                settings: &settings,
            },
            RunEvent::TaskLocked,
            RunEvent::BudgetExceeded,
            RunEvent::MergeWait,
            RunEvent::HumanWait,
            RunEvent::OmpReady,
            RunEvent::PromptSubmissionIntent,
            RunEvent::UsageDeferred { due_at: at },
            RunEvent::EarlyCovered {
                source_run: "run".into(),
            },
            RunEvent::Inputs {
                fingerprint: "fingerprint",
                base_sha: Some("sha"),
            },
            RunEvent::PreflightFailed,
            RunEvent::PreflightInconclusive,
            RunEvent::PreflightEmpty,
            RunEvent::PreflightUnchanged,
            RunEvent::SourcesUnchanged,
            RunEvent::AgentNoChanges,
            RunEvent::AgentResult,
            RunEvent::PrClosed,
            RunEvent::PrReopened,
        ];
        for event in events {
            store.save_event(&shown, "saved", event).unwrap();
        }
        store.note("shown", at, "noted", json!({})).unwrap();

        let saved = store.events("shown").unwrap();
        // An event of a new kind is saved above, and what it holds is added
        // to FIELDS, or `show --fields` refuses to return it.
        for kind in KINDS {
            assert!(saved.iter().any(|event| event["kind"] == kind), "{kind}");
        }
        for event in &saved {
            for name in event.as_object().unwrap().keys() {
                assert!(FIELDS.contains(&name.as_str()), "{name}");
            }
        }
    }
}
