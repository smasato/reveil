//! A worker's hourly slot forecast, as the only fields a fleet reader gets:
//! timestamps, counts and amounts. Nothing here names a task, a resource
//! or a run, or carries the text of an error.

use crate::paths::Paths;
use chrono::{DateTime, Local, TimeZone, Utc};
use eyre::Result;
use serde_json::{Map, Value, json};
use std::fmt::{Display, Write};

/// The projection's own bound for a pool that has no room left.
const EPS: f64 = 1e-9;
const EMPTY: &str = "—";

/// Keys a fleet row adds to a snapshot.
const IDENTITY: [&str; 2] = ["worker_id", "online"];
const TOP: [&str; 7] = [
    "now",
    "until",
    "slots",
    "resources",
    "waits",
    "unknown",
    "hours",
];
const SLOTS: [&str; 6] = [
    "limit",
    "use",
    "peak",
    "peak_at",
    "full_secs",
    "waiting_secs",
];
const RESOURCES: [&str; 3] = ["limited", "full", "waiting_secs"];
const WAITS: [&str; 5] = [
    "expected_runs",
    "expected_secs",
    "longest_secs",
    "unstarted_runs",
    "skipped_runs",
];
const UNKNOWN: [&str; 6] = [
    "occurrences",
    "follow_ups",
    "running",
    "queued",
    "schedules",
    "history",
];
const HOUR: [&str; 8] = [
    "start",
    "slot_use",
    "slot_peak",
    "slots_full",
    "resources_full",
    "waiting_secs",
    "queue",
    "unknown",
];

/// This worker's schedule through `next` ahead, by local clock hour, held
/// against its execution slots: what `reveil schedule --group-by hour
/// --estimate-load` answers, cut down to what [`validate`] lets through.
pub(super) fn snapshot(paths: &Paths, next: &str) -> Result<Value> {
    let schedule = crate::cli::tern::upcoming::schedule_json(paths, next, Some("hour"), true)?;
    Ok(safe(&schedule))
}

/// A number of `value`, and nothing else of it.
fn number(value: &Value) -> Value {
    if value.is_number() {
        value.clone()
    } else {
        Value::Null
    }
}

fn instant(value: &Value) -> Option<DateTime<Utc>> {
    value.as_str()?.parse().ok()
}

/// Whether a pool that held at most `peak` runs at once reached `limit`.
fn at_limit(peak: &Value, limit: &Value) -> bool {
    matches!((peak.as_f64(), limit.as_f64()), (Some(peak), Some(limit)) if peak > limit - EPS)
}

/// An amount of a pool that may be absent.
fn amount(pool: &Value, key: &str) -> f64 {
    pool[key].as_f64().unwrap_or(0.0)
}

/// Rebuild the forecast of `schedule` from its times and numbers alone, so
/// that no text of it can pass, whatever it comes to hold.
fn safe(schedule: &Value) -> Value {
    let forecast = &schedule["forecast"];
    let slots = &forecast["slots"];
    let empty = Map::new();
    let pools = forecast["resources"].as_object().unwrap_or(&empty);
    let (now, until) = (instant(&schedule["now"]), instant(&schedule["until"]));
    let buckets = schedule["buckets"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let starts: Vec<_> = buckets
        .iter()
        .map(|bucket| instant(&bucket["start"]))
        .collect();
    let hours: Vec<Value> = buckets
        .iter()
        .enumerate()
        .map(|(index, bucket)| {
            // The window cuts its first and its last hour short.
            let from = if index == 0 { now } else { starts[index] };
            let to = starts.get(index + 1).map_or(until, |start| *start);
            let elapsed = from
                .zip(to)
                .map(|(from, to)| (to - from).as_seconds_f64())
                .filter(|secs| *secs > 0.0);
            let hour = &bucket["forecast"];
            let queue = hour["waiting_secs"]
                .as_f64()
                .zip(elapsed)
                .map(|(waiting, elapsed)| waiting / elapsed);
            let resources_full = pools
                .iter()
                .filter(|(name, pool)| {
                    at_limit(&hour["resources"][name.as_str()]["peak"], &pool["limit"])
                })
                .count();
            json!({
                "start": starts[index],
                "slot_use": number(&hour["slots"]["use"]),
                "slot_peak": number(&hour["slots"]["peak"]),
                "slots_full": at_limit(&hour["slots"]["peak"], &slots["limit"]),
                "resources_full": resources_full,
                "waiting_secs": number(&hour["waiting_secs"]),
                "queue": queue,
                "unknown": number(&bucket["unestimated"]),
            })
        })
        .collect();
    let waits = &forecast["waits"];
    let unknown = &forecast["unknown"];
    json!({
        "now": now,
        "until": until,
        "slots": {
            "limit": number(&slots["limit"]),
            "use": number(&slots["use"]),
            "peak": number(&slots["peak"]),
            "peak_at": instant(&slots["peak_at"]),
            "full_secs": number(&slots["full_secs"]),
            "waiting_secs": number(&slots["waiting_secs"]),
        },
        "resources": {
            "limited": pools.len(),
            "full": pools.values().filter(|pool| amount(pool, "full_secs") > 0.0).count(),
            "waiting_secs": pools.values().map(|pool| amount(pool, "waiting_secs")).sum::<f64>(),
        },
        "waits": {
            "expected_runs": number(&waits["expected_runs"]),
            "expected_secs": number(&waits["expected_secs"]),
            // The longest comes first; no run that waits leaves none.
            "longest_secs": number(&waits["longest"][0]["wait_secs"]),
            "unstarted_runs": number(&forecast["beyond"]["waiting_runs"]),
            "skipped_runs": number(&forecast["skipped"]),
        },
        "unknown": {
            "occurrences": number(&unknown["occurrences"]),
            "follow_ups": number(&unknown["follow_ups"]),
            "running": number(&unknown["running"]),
            "queued": number(&unknown["queued"]),
            // Tasks left out whole because their schedule cannot be read.
            "schedules": schedule["errors"].as_array().map_or(0, Vec::len),
            "history": !schedule["load"]["error"].is_null(),
        },
        "hours": hours,
    })
}

/// `value` as an object of exactly `keys`.
fn exact<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Map<String, Value>> {
    value
        .as_object()
        .filter(|map| map.len() == keys.len() && keys.iter().all(|key| map.contains_key(*key)))
}

fn is_count(value: &Value) -> bool {
    value.is_u64()
}

fn is_amount(value: &Value) -> bool {
    value.is_number()
}

fn is_instant(value: &Value) -> bool {
    instant(value).is_some()
}

fn or_null(check: fn(&Value) -> bool) -> impl Fn(&Value) -> bool {
    move |value| value.is_null() || check(value)
}

/// Whether `value` is a [`snapshot`] and nothing more: every key of it and
/// of the objects in it is one this module writes, with a value of its
/// kind. A fleet row may add `worker_id` and `online: true`.
pub(super) fn validate(value: &Value) -> bool {
    let Some(top) = value.as_object() else {
        return false;
    };
    let known = |key: &String| TOP.contains(&key.as_str()) || IDENTITY.contains(&key.as_str());
    if !top.keys().all(known) || !TOP.iter().all(|key| top.contains_key(*key)) {
        return false;
    }
    let identity = top.get("worker_id").is_none_or(Value::is_string)
        && top.get("online").is_none_or(|online| online == true);
    let slots = exact(&top["slots"], &SLOTS).is_some_and(|slots| {
        is_count(&slots["limit"])
            && or_null(is_amount)(&slots["use"])
            && is_amount(&slots["peak"])
            && or_null(is_instant)(&slots["peak_at"])
            && is_amount(&slots["full_secs"])
            && is_amount(&slots["waiting_secs"])
    });
    let resources = exact(&top["resources"], &RESOURCES).is_some_and(|resources| {
        is_count(&resources["limited"])
            && is_count(&resources["full"])
            && is_amount(&resources["waiting_secs"])
    });
    let waits = exact(&top["waits"], &WAITS).is_some_and(|waits| {
        or_null(is_amount)(&waits["longest_secs"])
            && WAITS
                .iter()
                .filter(|key| **key != "longest_secs")
                .all(|key| is_amount(&waits[*key]))
    });
    let unknown = exact(&top["unknown"], &UNKNOWN).is_some_and(|unknown| {
        unknown["history"].is_boolean()
            && UNKNOWN
                .iter()
                .filter(|key| **key != "history")
                .all(|key| is_count(&unknown[*key]))
    });
    let hours = top["hours"].as_array().is_some_and(|hours| {
        hours.iter().all(|hour| {
            exact(hour, &HOUR).is_some_and(|hour| {
                is_instant(&hour["start"])
                    && or_null(is_amount)(&hour["slot_use"])
                    && is_amount(&hour["slot_peak"])
                    && hour["slots_full"].is_boolean()
                    && is_count(&hour["resources_full"])
                    && is_amount(&hour["waiting_secs"])
                    && or_null(is_amount)(&hour["queue"])
                    && is_count(&hour["unknown"])
            })
        })
    });
    identity
        && is_instant(&top["now"])
        && is_instant(&top["until"])
        && slots
        && resources
        && waits
        && unknown
        && hours
}

fn percent(share: f64) -> String {
    let pct = share * 100.0;
    if pct > 0.0 && pct < 1.0 {
        "<1%".to_owned()
    } else {
        format!("{pct:.0}%")
    }
}

/// An expected number of runs, which is seldom whole.
fn runs(count: f64) -> String {
    if count > 0.0 && count < 0.05 {
        "<0.1".to_owned()
    } else {
        format!("{count:.1}")
    }
}

fn span(secs: f64) -> String {
    if secs > 0.0 && secs < 1.0 {
        return "<1s".to_owned();
    }
    let secs = secs.round() as u64;
    let (days, hours) = (secs / 86_400, secs % 86_400 / 3_600);
    let (minutes, secs) = (secs % 3_600 / 60, secs % 60);
    match (days, hours, minutes, secs) {
        (0, 0, 0, _) => format!("{secs}s"),
        (0, 0, _, 0) => format!("{minutes}m"),
        (0, 0, ..) => format!("{minutes}m {secs}s"),
        (0, _, 0, _) => format!("{hours}h"),
        (0, ..) => format!("{hours}h {minutes}m"),
        (_, 0, ..) => format!("{days}d"),
        _ => format!("{days}d {hours}h"),
    }
}

fn plural(count: u64, one: &str) -> String {
    if count == 1 {
        format!("1 {one}")
    } else {
        format!("{count} {one}s")
    }
}

/// `value` when it is an amount above zero.
fn positive(value: &Value) -> Option<f64> {
    value.as_f64().filter(|amount| *amount > 0.0)
}

fn clock<Tz: TimeZone>(value: &Value, tz: &Tz, format: &str) -> String
where
    Tz::Offset: Display,
{
    instant(value).map_or_else(
        || EMPTY.to_owned(),
        |at| at.with_timezone(tz).format(format).to_string(),
    )
}

/// The forecasts of `workers`, one block for each in the order given, with
/// every time on this machine's clock. A worker is a [`snapshot`] with its
/// `worker_id`, or `{worker_id, online: false, problem}` when it gave none.
/// Hours in which nothing runs, waits or lacks an estimate are left out.
pub(super) fn render(workers: &[Value]) -> String {
    render_in(workers, &Local)
}

fn render_in<Tz: TimeZone>(workers: &[Value], tz: &Tz) -> String
where
    Tz::Offset: Display,
{
    let blocks: Vec<String> = workers.iter().map(|worker| block(worker, tz)).collect();
    blocks.join("\n\n")
}

fn block<Tz: TimeZone>(worker: &Value, tz: &Tz) -> String
where
    Tz::Offset: Display,
{
    let id = worker["worker_id"].as_str().unwrap_or(EMPTY);
    if worker["online"] != true {
        let problem = worker["problem"].as_str().unwrap_or("Offline");
        return format!("{id} · {problem}");
    }
    let mut out = format!(
        "{id} · {} – {}",
        clock(&worker["now"], tz, "%m/%d %H:%M"),
        clock(&worker["until"], tz, "%m/%d %H:%M %:z"),
    );
    let mut line = |label: &str, parts: Vec<String>| {
        if !parts.is_empty() {
            let _ = write!(out, "\n  {label:<11}  {}", parts.join(" · "));
        }
    };

    let slots = &worker["slots"];
    let mut parts = vec![slots["use"].as_f64().map_or_else(
        || "use unknown".to_owned(),
        |used| format!("{} used", percent(used)),
    )];
    if let (Some(peak), Some(limit)) = (slots["peak"].as_f64(), slots["limit"].as_u64()) {
        let mut text = format!("peak {} of {limit}", runs(peak));
        if !slots["peak_at"].is_null() {
            let _ = write!(text, " at {}", clock(&slots["peak_at"], tz, "%m/%d %H:%M"));
        }
        parts.push(text);
    }
    if let Some(full) = positive(&slots["full_secs"]) {
        parts.push(format!("at limit {}", span(full)));
    }
    line("Slots", parts);

    let waits = &worker["waits"];
    let mut parts = Vec::new();
    if let Some(late) = positive(&waits["expected_runs"]) {
        parts.push(format!("{} runs late", runs(late)));
    }
    if let Some(waiting) = positive(&waits["expected_secs"]) {
        parts.push(format!("{} in all", span(waiting)));
    }
    if let Some(longest) = positive(&waits["longest_secs"]) {
        parts.push(format!("longest {}", span(longest)));
    }
    if let Some(unstarted) = positive(&waits["unstarted_runs"]) {
        parts.push(format!("{} still waiting at the end", runs(unstarted)));
    }
    if let Some(skipped) = positive(&waits["skipped_runs"]) {
        parts.push(format!("{} skipped", runs(skipped)));
    }
    if parts.is_empty() {
        parts.push("none expected".to_owned());
    }
    line("Waits", parts);

    let resources = &worker["resources"];
    if let Some(limited) = resources["limited"].as_u64().filter(|limited| *limited > 0) {
        let full = resources["full"].as_u64().unwrap_or(0);
        let mut parts = vec![format!("{full} of {limited} limited at limit")];
        if let Some(waiting) = positive(&resources["waiting_secs"]) {
            parts.push(format!("{} waiting", span(waiting)));
        }
        line("Resources", parts);
    }

    let unknown = &worker["unknown"];
    let count = |key: &str| unknown[key].as_u64().filter(|count| *count > 0);
    let mut parts: Vec<String> = [
        ("occurrences", "scheduled"),
        ("follow_ups", "follow-up"),
        ("running", "running"),
        ("queued", "queued"),
    ]
    .into_iter()
    .filter_map(|(key, label)| Some(format!("{} {label}", count(key)?)))
    .collect();
    if let Some(schedules) = count("schedules") {
        parts.push(format!("{} unreadable", plural(schedules, "schedule")));
    }
    if unknown["history"] == true {
        parts.push("run history unreadable".to_owned());
    }
    line("No estimate", parts);

    let rows: Vec<[String; 6]> = worker["hours"]
        .as_array()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .filter(|hour| {
            ["slot_use", "slot_peak", "waiting_secs", "unknown"]
                .iter()
                .any(|key| positive(&hour[*key]).is_some())
        })
        .map(|hour| {
            let amount = |key: &str, text: fn(f64) -> String| {
                positive(&hour[key]).map_or_else(|| EMPTY.to_owned(), text)
            };
            let mut full = Vec::new();
            if hour["slots_full"] == true {
                full.push("slots".to_owned());
            }
            if let Some(resources) = hour["resources_full"].as_u64().filter(|full| *full > 0) {
                full.push(plural(resources, "resource"));
            }
            [
                clock(&hour["start"], tz, "%m/%d %H:%M"),
                hour["slot_use"]
                    .as_f64()
                    .map_or_else(|| EMPTY.to_owned(), percent),
                amount("queue", runs),
                amount("waiting_secs", span),
                if full.is_empty() {
                    EMPTY.to_owned()
                } else {
                    full.join(" + ")
                },
                amount("unknown", |count| format!("{count:.0}")),
            ]
        })
        .collect();
    if rows.is_empty() {
        out.push_str("\n  No load expected.");
        return out;
    }
    let header = ["Hour", "Use", "Queue", "Wait", "At limit", "No estimate"];
    let widths: [usize; 6] = std::array::from_fn(|column| {
        rows.iter()
            .map(|row| row[column].chars().count())
            .chain([header[column].len()])
            .max()
            .unwrap_or(0)
    });
    let mut table = |cells: [&str; 6]| {
        let mut text = String::from("\n ");
        for (cell, width) in cells.into_iter().zip(widths) {
            let _ = write!(text, " {cell:<width$} ");
        }
        out.push_str(text.trim_end());
    };
    table(header);
    for row in &rows {
        table(std::array::from_fn(|column| row[column].as_str()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `schedule_json` answers for two hours on two slots and one
    /// limited resource, with private text wherever it has any.
    fn schedule() -> Value {
        json!({
            "now": "2026-12-01T09:30:00Z",
            "until": "2026-12-01T10:15:00Z",
            "total": {"count": 3, "unestimated": 1},
            "errors": [{"task": "private-task", "error": "private rrule"}],
            "load": {
                "max_concurrent": 2,
                "error": "open /private/state.sqlite3",
                "tasks": {"private-task": {"count": 3, "missing": "no_history"}},
            },
            "follow_ups": {"count": 1, "pending": [{"task_id": "private-task", "reason": "private"}]},
            "forecast": {
                "slots": {
                    "limit": 2, "busy_secs": 2700.0, "use": 0.5, "peak": 2.0,
                    "peak_at": "2026-12-01T09:40:00Z", "full_secs": 600.0, "waiting_secs": 0.0,
                },
                "resources": {
                    "private-pool": {"limit": 1, "busy_secs": 900.0, "use": 0.33, "peak": 1.0,
                                     "peak_at": "2026-12-01T09:40:00Z", "full_secs": 900.0,
                                     "waiting_secs": 540.0},
                    "idle-pool": {"limit": 3, "busy_secs": 0.0, "use": 0.0, "peak": 0.0,
                                  "peak_at": null, "full_secs": 0.0, "waiting_secs": 0.0},
                },
                "waits": {
                    "expected_runs": 1.0, "expected_secs": 540.0,
                    "longest": [
                        {"task": "private-task", "due": "2026-12-01T09:40:00Z", "kind": "regular",
                         "wait_secs": 540.0, "for": "private-pool"},
                        {"task": "private-task", "wait_secs": 10.0, "for": "private-pool"},
                    ],
                },
                "skipped": 0.3,
                "beyond": {"busy_secs": 120.0, "waiting_runs": 0.5},
                "running": [{"run": "private-run", "task": "private-task", "remaining_secs": null}],
                "queued": [{"run": "private-run", "task": "private-task"}],
                "locked": [{"run": "private-run", "task": "private-task", "status": "failed"}],
                "unknown": {"occurrences": 1, "follow_ups": 0, "running": 1, "queued": 0},
                "not_projected": ["usage"],
            },
            "group_by": "hour",
            "buckets": [
                {"start": "2026-12-01T09:00:00Z", "local": "private-local", "count": 2,
                 "unestimated": 1, "slot_use": 0.4, "follow_ups": 1,
                 "forecast": {
                     "slots": {"busy_secs": 2880.0, "use": 0.4, "peak": 2.0},
                     "resources": {"private-pool": {"busy_secs": 900.0, "use": 0.25, "peak": 1.0},
                                   "idle-pool": {"busy_secs": 0.0, "use": 0.0, "peak": 0.0}},
                     "waiting_secs": 540.0,
                 }},
                {"start": "2026-12-01T10:00:00Z", "local": "private-local", "count": 0,
                 "unestimated": 0, "slot_use": 0.0, "follow_ups": 0,
                 "forecast": {
                     "slots": {"busy_secs": 0.0, "use": 0.0, "peak": 0.0},
                     "resources": {"private-pool": {"busy_secs": 0.0, "use": 0.0, "peak": 0.0},
                                   "idle-pool": {"busy_secs": 0.0, "use": 0.0, "peak": 0.0}},
                     "waiting_secs": 0.0,
                 }},
            ],
        })
    }

    #[test]
    fn a_snapshot_keeps_the_times_and_numbers_of_a_schedule_and_none_of_its_text() {
        let snapshot = safe(&schedule());
        assert_eq!(
            snapshot,
            json!({
                "now": "2026-12-01T09:30:00Z",
                "until": "2026-12-01T10:15:00Z",
                "slots": {"limit": 2, "use": 0.5, "peak": 2.0, "peak_at": "2026-12-01T09:40:00Z",
                          "full_secs": 600.0, "waiting_secs": 0.0},
                "resources": {"limited": 2, "full": 1, "waiting_secs": 540.0},
                "waits": {"expected_runs": 1.0, "expected_secs": 540.0, "longest_secs": 540.0,
                          "unstarted_runs": 0.5, "skipped_runs": 0.3},
                "unknown": {"occurrences": 1, "follow_ups": 0, "running": 1, "queued": 0,
                            "schedules": 1, "history": true},
                "hours": [
                    // Half an hour of the first hour is in the window, and
                    // a quarter of the last.
                    {"start": "2026-12-01T09:00:00Z", "slot_use": 0.4, "slot_peak": 2.0,
                     "slots_full": true, "resources_full": 1, "waiting_secs": 540.0,
                     "queue": 0.3, "unknown": 1},
                    {"start": "2026-12-01T10:00:00Z", "slot_use": 0.0, "slot_peak": 0.0,
                     "slots_full": false, "resources_full": 0, "waiting_secs": 0.0,
                     "queue": 0.0, "unknown": 0},
                ],
            })
        );
        assert!(validate(&snapshot));
        let text = snapshot.to_string();
        assert!(
            !text.contains("private") && !text.contains("idle-pool"),
            "{text}"
        );
    }

    #[test]
    fn a_schedule_without_a_forecast_gives_a_snapshot_that_is_refused() {
        // An hour that holds no time has no queue to average; that alone is
        // no fault.
        let mut schedule = schedule();
        schedule["until"] = json!("2026-12-01T10:00:00Z");
        let snapshot = safe(&schedule);
        assert_eq!(snapshot["hours"][1]["queue"], Value::Null);
        assert!(validate(&snapshot));
        // Nobody waits: there is no longest wait.
        schedule["forecast"]["waits"]["longest"] = json!([]);
        let snapshot = safe(&schedule);
        assert_eq!(snapshot["waits"]["longest_secs"], Value::Null);
        assert!(validate(&snapshot));
        // Text where a number belongs is dropped, not passed on.
        schedule["forecast"]["slots"]["peak"] = json!("private");
        let snapshot = safe(&schedule);
        assert_eq!(snapshot["slots"]["peak"], Value::Null);
        assert!(!validate(&snapshot));
        assert!(!validate(&safe(&json!({"occurrences": []}))));
    }

    #[test]
    fn only_a_snapshot_and_the_identity_of_its_worker_are_valid() {
        let snapshot = safe(&schedule());
        let mut row = snapshot.clone();
        row["worker_id"] = "studio".into();
        row["online"] = true.into();
        assert!(validate(&row));

        let refused = |change: &dyn Fn(&mut Value)| {
            let mut value = row.clone();
            change(&mut value);
            !validate(&value)
        };
        assert!(refused(&|value| value["online"] = false.into()));
        assert!(refused(&|value| value["worker_id"] = json!(["studio"])));
        assert!(refused(&|value| value["errors"] = json!([])));
        assert!(refused(&|value| value["slots"]["task"] = "private".into()));
        assert!(refused(&|value| value["waits"]["longest"] = json!([])));
        assert!(refused(&|value| value["unknown"]["tasks"] = json!({})));
        assert!(refused(
            &|value| value["resources"]["private-pool"] = json!(1)
        ));
        assert!(refused(
            &|value| value["hours"][1]["local"] = "private".into()
        ));
        assert!(refused(&|value| {
            value["hours"][0].as_object_mut().unwrap().remove("queue");
        }));
        assert!(refused(&|value| {
            value.as_object_mut().unwrap().remove("unknown");
        }));
        assert!(refused(&|value| value["now"] = "private".into()));
        assert!(refused(&|value| value["hours"][0]["start"] = json!(9)));
        assert!(refused(&|value| value["hours"][0]["slot_peak"] = "2".into()));
        assert!(refused(&|value| value["hours"][0]["slots_full"] = json!(1)));
        assert!(refused(&|value| value["unknown"]["queued"] = json!(-1)));
        assert!(refused(
            &|value| value["unknown"]["history"] = "private".into()
        ));
        assert!(refused(&|value| value["hours"] = json!({})));
        assert!(!validate(
            &json!({"worker_id": "studio", "online": false, "problem": "Stale"})
        ));
        assert!(!validate(&json!([])));
    }

    #[test]
    fn a_worker_forecasts_its_own_schedule_without_naming_its_tasks() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths {
            config: dir.path().join("config.toml"),
            state_dir: dir.path().to_owned(),
            socket: dir.path().join("daemon.sock"),
            database: dir.path().join("state.sqlite3"),
            runs_dir: dir.path().join("runs"),
        };
        std::fs::write(
            &paths.config,
            "[settings]\nmax_concurrent = 3\n\
             [defaults]\nrepo = \"/tmp\"\nbase_branch = \"main\"\ntimezone = \"UTC\"\n\
             [tasks.private-task]\nenabled = true\nprompt = \"Private prompt\"\n\
             dtstart = \"2020-01-01T00:00:00\"\nrrule = \"FREQ=HOURLY\"\n",
        )
        .unwrap();
        drop(crate::store::Store::open(&paths.database).unwrap());

        let own = snapshot(&paths, "6h").unwrap();
        assert!(validate(&own), "{own}");
        assert_eq!(own["slots"]["limit"], 3);
        // Six hours touch six or seven clock hours.
        let hours = own["hours"].as_array().unwrap();
        assert!((6..=7).contains(&hours.len()), "{}", hours.len());
        // A task that never ran has no estimate: its load is unknown, not none.
        assert_eq!(own["unknown"]["occurrences"], 6);
        assert_eq!(
            hours
                .iter()
                .filter_map(|hour| hour["unknown"].as_u64())
                .sum::<u64>(),
            6
        );
        let text = own.to_string().to_lowercase();
        for private in ["private", "prompt", "tmp", "sqlite", "main"] {
            assert!(!text.contains(private), "{private} in {text}");
        }
        assert!(snapshot(&paths, "soon").is_err());
    }

    #[test]
    fn workers_are_listed_apart_with_only_the_hours_that_hold_something() {
        let mut busy = safe(&schedule());
        busy["worker_id"] = "studio".into();
        busy["online"] = true.into();
        // What the fleet adds to a row is not shown.
        busy["last_seen"] = "2026-12-01T09:30:00Z".into();
        let mut idle = busy.clone();
        idle["worker_id"] = "mini".into();
        idle["hours"] = json!([busy["hours"][1]]);
        idle["resources"] = json!({"limited": 0, "full": 0, "waiting_secs": 0.0});
        idle["waits"] = json!({"expected_runs": 0.0, "expected_secs": 0.0, "longest_secs": null,
                               "unstarted_runs": 0.0, "skipped_runs": 0.0});
        idle["unknown"] = json!({"occurrences": 0, "follow_ups": 0, "running": 0, "queued": 0,
                                 "schedules": 0, "history": false});
        let offline = json!({"worker_id": "air", "online": false, "problem": "Disconnected"});

        let text = render_in(&[busy, offline, idle], &Utc);
        let lines = [
            "studio · 12/01 09:30 – 12/01 10:15 +00:00",
            "  Slots        50% used · peak 2.0 of 2 at 12/01 09:40 · at limit 10m",
            "  Waits        1.0 runs late · 9m in all · longest 9m · \
             0.5 still waiting at the end · 0.3 skipped",
            "  Resources    1 of 2 limited at limit · 9m waiting",
            "  No estimate  1 scheduled · 1 running · 1 schedule unreadable · \
             run history unreadable",
            "  Hour         Use  Queue  Wait  At limit            No estimate",
            "  12/01 09:00  40%  0.3    9m    slots + 1 resource  1",
            "",
            "air · Disconnected",
            "",
            "mini · 12/01 09:30 – 12/01 10:15 +00:00",
            "  Slots        50% used · peak 2.0 of 2 at 12/01 09:40 · at limit 10m",
            "  Waits        none expected",
            "  No load expected.",
        ];
        assert_eq!(text, lines.join("\n"));
        assert_eq!(render_in(&[], &Utc), "");
    }
}
