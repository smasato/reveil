//! One run and its events, read in pages that each fit one daemon reply.

use eyre::{Context, Result};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{PAGE_BYTES, PAGE_ROWS, invalid, json_len};
use crate::model::{CommandError, RunRecord};
use crate::store::{Store, decode_json};

/// Every field an event has at its top level: those all events share, those
/// a kind adds, and the `data` of a note.
const FIELDS: [&str; 15] = [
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
    /// `next_cursor` of the page this one continues.
    pub cursor: Option<String>,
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
    /// One page of the run `query` names as `{"events", "next_cursor"}`: its
    /// events, oldest first, after those of the page it continues.
    /// `next_cursor` is null after the last event. Unless only events are
    /// asked for, that last page also holds the `"run"` as `to_value`
    /// renders it, so the run is never older than an event read before it.
    /// A run that does not fit beside its last events follows alone.
    pub fn show_page(
        &self,
        query: &ShowQuery,
        to_value: impl FnOnce(&RunRecord) -> Result<Value>,
    ) -> Result<Value> {
        if query.limit == Some(0) {
            return Err(invalid("a page of events holds at least one event".into()));
        }
        let cut = query.fields.as_deref().map(projection).transpose()?;
        let after = match &query.cursor {
            Some(raw) => parse_cursor(&query.run_id, raw)?,
            None => 0,
        };
        let limit = query.limit.unwrap_or(PAGE_ROWS).min(PAGE_ROWS);

        // The run's own row tells a run without a further event from a run
        // nobody recorded.
        let mut read = self
            .conn
            .prepare(&format!(
                "SELECT events.id, {} FROM runs LEFT JOIN events \
                 ON events.run_id = runs.id AND events.id > ?2 \
                 WHERE runs.id = ?1 ORDER BY events.id LIMIT ?3",
                cut.as_deref().unwrap_or("events.data")
            ))
            .wrap_err("prepare events page query")?;
        // One event more than the page holds tells whether another follows.
        let mut rows = read
            .query(params![query.run_id, after, limit as i64 + 1])
            .wrap_err("run events page query")?;
        let mut events = Vec::new();
        let mut bytes = 0;
        let mut last = after;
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
    use crate::model::{ErrorCode, FOLLOW_UP_LIFETIME, FollowUp, RunStatus};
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
        let events = [
            RunEvent::State,
            RunEvent::UsagePulledForward {
                window: "provider/5h",
                remaining: 1.0,
                resets_at: at,
            },
            RunEvent::FollowUpQueued {
                follow_up: &follow_up,
            },
            RunEvent::Launch {
                fingerprint: "fingerprint",
            },
            RunEvent::TaskLocked,
            RunEvent::BudgetExceeded,
            RunEvent::MergeWait,
            RunEvent::HumanWait,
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
