mod actions;
mod attention;
mod checks;
pub(super) mod dashboard;
pub(super) mod detail;
mod display;
mod facets;
mod filters;
pub(super) mod freshness;
pub(super) mod insights;
mod layout;
mod lists;
mod operations;
mod overview;
mod resources;
mod run_detail;
pub(super) mod tasks;
pub(super) mod upcoming;
mod workers;

use super::scalar_text;
pub(super) use attention::needs_action;
use chrono::{DateTime, Local, Utc};
use eyre::Result;
use filters::Filters;
use serde_json::Value;
use tern_sdk::ui::{self, TextCell, Tone};
use tern_sdk::{Session, View};

const EMPTY: &str = "—";

/// Replace state in one rename so concurrent dashboards never read a partial file.
fn save_state(path: &std::path::Path, text: &[u8]) -> std::io::Result<()> {
    use std::{fs::OpenOptions, io::Write, os::unix::fs::OpenOptionsExt};
    let partial = path.with_extension(format!("{}.tmp", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&partial)?;
    file.write_all(text)?;
    drop(file);
    std::fs::rename(&partial, path)
}

#[cfg(test)]
fn worker_snapshot(status: &Value) -> Result<Value> {
    worker_snapshot_at(status, Utc::now())
}

/// What a run that blocks its task waits for, as named in a snapshot.
fn blocked_kind(category: attention::Category) -> Option<&'static str> {
    use attention::Category;
    // Every category is named: a new one cannot leave the totals apart.
    Some(match category {
        Category::Released => return None,
        Category::WaitingForMerge => "merging",
        // As in the CLI's reply filter, a permission request is a reply.
        Category::NeedsApproval | Category::NeedsReply => "needs_reply",
        Category::ManualReview => "manual_review",
        Category::CheckUnavailable => "check_unavailable",
        Category::PrClosed => "pr_closed",
        Category::Unclassified => "unclassified",
        Category::NeedsRecovery => "recovery",
    })
}

/// The workers this machine delegates to, without the text of a stop.
fn lent_workers(status: &Value) -> Vec<Value> {
    use crate::model::delegation::{INVALID_CONFIG, NO_TERN, NOT_ON_AC};
    items(&status["workers"])
        .iter()
        .map(|worker| {
            let unavailable = worker["unavailable"].as_str().map(|why| match why {
                NOT_ON_AC => "on battery",
                INVALID_CONFIG => "config error",
                NO_TERN => "waiting for Tern",
                _ => "paused",
            });
            serde_json::json!({
                "id": worker["id"],
                "online": worker["online"],
                "runs": items(&worker["runs"]).len(),
                "capacity": worker["capacity"],
                "unavailable": unavailable,
                "low_providers": worker["low_providers"],
            })
        })
        .collect()
}

/// Allow-list the only fields sent over a fleet connection. Never forward run
/// contents, task names, config paths or the text of a suspension or error.
/// Runs are identified only by opaque tokens.
pub(super) fn worker_snapshot_at(status: &Value, now: DateTime<Utc>) -> Result<Value> {
    use attention::Category;
    let runs = status["runs"]
        .as_array()
        .ok_or_else(|| eyre::eyre!("missing runs in daemon status"))?;
    let mut queued = 0u64;
    let mut kinds = std::collections::BTreeMap::from(
        [
            "merging",
            "recovery",
            "needs_reply",
            "manual_review",
            "check_unavailable",
            "pr_closed",
            "unclassified",
        ]
        .map(|kind| (kind, 0u64)),
    );
    let (mut lent, mut borrowed) = (Vec::new(), Vec::new());
    let mut oldest = None;
    let mut oldest_non_borrowed = None;
    let mut action_tokens = Vec::new();
    for run in runs {
        if run["status"] == "queued" {
            queued += 1;
        }
        let Some(category) = Category::of(run) else {
            continue;
        };
        let Some(kind) = blocked_kind(category) else {
            continue;
        };
        *kinds.get_mut(kind).expect("every kind has a count") += 1;
        let age = if category == Category::WaitingForMerge {
            None
        } else {
            action_tokens.push(action_token(run, category));
            // The daemon's clock may run ahead of this one.
            action_since(run).map(|since| (now - since).num_seconds().max(0) as u64)
        };
        oldest = oldest.max(age);
        if items(&status["origin"]["runs"]).contains(&run["id"]) {
            let mut entry = serde_json::json!({"run": run_token(run), "kind": kind});
            if let Some(age) = age {
                entry["age_secs"] = age.into();
            }
            borrowed.push(entry);
        } else {
            oldest_non_borrowed = oldest_non_borrowed.max(age);
            if !run["worker_id"].is_null() && run["worker_id"] != status["worker_id"] {
                lent.push(run_token(run));
            }
        }
    }
    // The order of the runs says nothing a reader needs.
    action_tokens.sort_unstable();
    lent.sort_unstable();
    // Fleet readers reject a worker whose totals disagree:
    // needs_action = blocked - merging = recovery + the five other kinds.
    let blocked: u64 = kinds.values().sum();
    let mut snapshot = serde_json::json!({
        "online": true,
        "worker_id": status["worker_id"],
        "worker_name": status["worker_name"],
        "occupied_slots": status["occupied_slots"],
        "max_concurrent": status["max_concurrent"],
        "queued": queued,
        "blocked": blocked,
        "needs_action": blocked - kinds["merging"],
        "oldest_action_secs": oldest,
        "action_tokens": action_tokens,
        "config_error": !status["config_error"].is_null()
            || status["task_config_errors"].as_object().is_some_and(|errors| !errors.is_empty()),
        "suspended": !status["dispatch_suspended"].is_null(),
        "partial": !items(&status["dispatch_suspensions"]).is_empty(),
        "backend_uncertain": status["backend_uncertain"] == true,
        "retrying": status["outbox"]["retrying"].as_u64().unwrap_or(0) > 0,
        "workers": lent_workers(status),
        // A delegated run can block its task on both machines. A reader counts it
        // once when both report it; either may learn of it first.
        "lent": lent,
        "borrowed": borrowed,
    });
    // A reader may discard any subset of the worker's copies of delegated waits.
    if !borrowed.is_empty() {
        snapshot["oldest_non_borrowed_action_secs"] = oldest_non_borrowed.into();
    }
    for (kind, count) in kinds {
        snapshot[kind] = count.into();
    }
    if let (Some(occupied), Some(max)) = (
        status["occupied_preflight_slots"].as_u64(),
        status["max_preflight_concurrent"].as_u64(),
    ) {
        snapshot["occupied_preflight_slots"] = occupied.into();
        snapshot["max_preflight_concurrent"] = max.into();
    }
    Ok(snapshot)
}

/// The tasks of the runs that hold a slot on this machine, and for how many
/// seconds. A snapshot has them only on request: task names may be private.
pub(super) fn running_tasks(status: &Value, now: DateTime<Utc>) -> Vec<Value> {
    items(&status["runs"])
        .iter()
        .filter(|run| run["holds_slot"] == true)
        .map(|run| {
            let since = timestamp(&run["started_at"]);
            let secs = since.map_or(0, |at| u64::try_from((now - at).num_seconds()).unwrap_or(0));
            serde_json::json!({"task": run["task_id"], "secs": secs})
        })
        .collect()
}

/// Since when the run has waited for a human: its report or failure, the
/// oldest pending approval of a live wait, or else its last change.
fn action_since(run: &Value) -> Option<DateTime<Utc>> {
    timestamp(&run["finished_at"])
        .or_else(|| timestamp(&attention::approval(run)?["requested_at"]))
        .or_else(|| timestamp(&run["updated_at"]))
}

/// Name one wait of one run without revealing the run, so a fleet reader can
/// tell a new request from one it has already shown, also when the counts
/// stay the same. A resume, another category, a final report and another
/// approval request each start a new wait.
fn action_token(run: &Value, category: attention::Category) -> String {
    use sha2::{Digest, Sha256};
    let requested_at = attention::approval(run)
        .and_then(|approval| approval["requested_at"].as_str())
        .unwrap_or_default();
    let mut hash = Sha256::new();
    hash.update(b"reveil-fleet-action-v1");
    for field in [
        run["id"].as_str().unwrap_or_default(),
        category.filter(),
        requested_at,
    ] {
        hash.update((field.len() as u64).to_le_bytes());
        hash.update(field);
    }
    hash.update(run["segment"].as_u64().unwrap_or(0).to_le_bytes());
    hash.update([u8::from(!run["finished_at"].is_null())]);
    token(hash)
}

/// Name a run without revealing it, the same on its origin and its worker.
fn run_token(run: &Value) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update(b"reveil-fleet-run-v1");
    hash.update(run["id"].as_str().unwrap_or_default());
    token(hash)
}

fn token(hash: sha2::Sha256) -> String {
    use sha2::Digest;
    use std::fmt::Write as _;
    // 64 bits tell the few waits of one worker apart; more would only add bytes.
    let mut token = String::with_capacity(16);
    for byte in hash.finalize().into_iter().take(8) {
        write!(token, "{byte:02x}").expect("writing to a String cannot fail");
    }
    token
}

#[test]
fn worker_counts_exclude_released_and_stopping_runs_and_omit_private_data() {
    let snapshot = worker_snapshot(&serde_json::json!({
        "worker_id": "studio", "worker_name": "Studio",
        "occupied_slots": 1, "max_concurrent": 4,
        "config_error": "private", "dispatch_suspensions": [{"scope": "task", "key": "private"}],
        "runs": [
            {"status": "queued"}, {"status": "working"},
            {"status": "failed", "summary": "private"},
            {"status": "attention", "auto_clear_candidate": true},
            {"status": "attention", "approval": {"tool": "private"}},
            {"status": "interrupted", "awaiting_stop": true},
            {"status": "timed_out", "released": true}
        ]
    }))
    .unwrap();
    assert_eq!(snapshot["blocked"], 3);
    assert_eq!(snapshot["recovery"], 1);
    assert_eq!(snapshot["merging"], 1);
    assert_eq!(snapshot["queued"], 1);
    // The merge wait blocks its task but asks nothing of anyone.
    assert_eq!(snapshot["needs_action"], 2);
    assert_eq!(snapshot["needs_reply"], 1);
    assert_eq!(items(&snapshot["action_tokens"]).len(), 2);
    // No run says when it stopped.
    assert_eq!(snapshot["oldest_action_secs"], Value::Null);
    assert_eq!(snapshot["partial"], true);
    assert_eq!(snapshot["suspended"], false);
    assert_eq!(snapshot["config_error"], true);
    assert!(!snapshot.to_string().contains("private"));
    assert!(snapshot.get("occupied_preflight_slots").is_none());

    let with_preflight = worker_snapshot(&serde_json::json!({
        "worker_id": "studio",
        "occupied_slots": 1, "max_concurrent": 2,
        "occupied_preflight_slots": 1, "max_preflight_concurrent": 3,
        "runs": []
    }))
    .unwrap();
    assert_eq!(with_preflight["occupied_preflight_slots"], 1);
    assert_eq!(with_preflight["max_preflight_concurrent"], 3);
}

#[test]
fn worker_snapshot_separates_borrowed_runs_and_hides_why_a_worker_is_paused() {
    use serde_json::json;
    let snapshot = worker_snapshot(&json!({
        "worker_id": "studio",
        "origin": {"origin": "private-host", "runs": ["lent", "lent-merge", "done"]},
        "workers": [
            {"id": "mini", "online": true, "capacity": 1, "runs": ["private-run"],
                "unavailable": null, "low_providers": ["anthropic"], "last_seen_at": "x"},
            {"id": "desk", "online": true, "capacity": 0, "runs": [],
                "unavailable": "private reason", "low_providers": []},
            {"id": "laptop", "online": true, "capacity": 0, "runs": [],
                "unavailable": crate::model::delegation::NOT_ON_AC, "low_providers": []},
        ],
        "runs": [
            {"id": "own", "status": "failed", "worker_id": "studio"},
            {"id": "sent", "status": "failed", "worker_id": "mini"},
            {"id": "lent", "status": "attention"},
            {"id": "lent-merge", "status": "attention", "auto_clear_candidate": true},
            {"id": "done", "status": "failed", "released": true},
        ]
    }))
    .unwrap();
    assert_eq!(snapshot["needs_action"], 3);
    assert_eq!(snapshot["merging"], 1);
    assert_eq!(snapshot["lent"], json!([run_token(&json!({"id": "sent"}))]));
    assert_eq!(
        snapshot["borrowed"],
        json!([
            {"run": run_token(&json!({"id": "lent"})), "kind": "needs_reply"},
            {"run": run_token(&json!({"id": "lent-merge"})), "kind": "merging"},
        ])
    );
    assert_eq!(
        snapshot["workers"][0],
        json!({"id": "mini", "online": true, "runs": 1, "capacity": 1,
            "unavailable": null, "low_providers": ["anthropic"]})
    );
    assert_eq!(snapshot["workers"][1]["unavailable"], "paused");
    assert_eq!(snapshot["workers"][2]["unavailable"], "on battery");
    assert!(!snapshot.to_string().contains("private"));
}

#[test]
fn running_tasks_are_named_only_on_request_and_only_where_they_run() {
    use serde_json::json;
    let long_id = "a".repeat(201);
    let status = json!({"runs": [
        {"id": "a", "task_id": long_id, "status": "working", "holds_slot": true,
            "started_at": "2030-04-07T09:00:00Z", "summary": "private"},
        {"id": "b", "task_id": "lent", "status": "working", "holds_slot": false,
            "started_at": "2030-04-07T09:00:00Z"},
        {"id": "c", "task_id": "ahead", "status": "starting", "holds_slot": true,
            "started_at": "2030-04-07T09:10:00Z"},
        {"id": "d", "task_id": "waiting", "status": "queued", "holds_slot": false},
    ]});
    let now = "2030-04-07T09:05:00Z".parse().unwrap();
    assert_eq!(
        json!(running_tasks(&status, now)),
        json!([{"task": long_id, "secs": 300}, {"task": "ahead", "secs": 0}])
    );
    let plain = worker_snapshot(&status).unwrap().to_string();
    assert!(!plain.contains(&long_id));
}

#[test]
fn worker_action_counts_follow_the_attention_categories_and_add_up() {
    use serde_json::json;
    const PR: &str = "https://github.com/acme/app/pull/12";
    let runs = json!([
        {"id": "reply", "status": "attention"},
        {"id": "approval", "status": "attention",
            "approval": {"requested_at": "2030-04-07T09:00:00Z"}},
        {"id": "manual", "status": "attention", "auto_clear_candidate": true,
            "pr_check": {"state": "manual"}},
        {"id": "check", "status": "attention", "auto_clear_candidate": true,
            "pr_check": {"state": "unavailable"}},
        {"id": "closed", "status": "attention", "auto_clear_candidate": false,
            "pr_closed_unmerged": true},
        {"id": "unsure", "status": "attention", "finished_at": "2030-04-07T09:00:00Z",
            "artifacts": [PR]},
        {"id": "unknown", "status": "unknown"},
        {"id": "timed-out", "status": "timed_out"},
        {"id": "merge", "status": "attention", "auto_clear_candidate": true,
            "pr_check": {"state": "waiting"}},
        {"id": "released", "status": "failed", "released": true},
        {"id": "stopping", "status": "interrupted", "awaiting_stop": true},
        {"id": "working", "status": "working"},
    ]);
    let snapshot = worker_snapshot(&json!({"runs": runs})).unwrap();
    for (key, expected) in [
        ("needs_reply", 2),
        ("manual_review", 1),
        ("check_unavailable", 1),
        ("pr_closed", 1),
        ("unclassified", 1),
        ("recovery", 2),
        ("merging", 1),
        ("needs_action", 8),
        ("blocked", 9),
    ] {
        assert_eq!(snapshot[key], expected, "{key}");
    }
    // What a fleet reader checks before it trusts a worker's counts.
    let count = |key: &str| snapshot[key].as_u64().unwrap();
    assert_eq!(count("needs_action"), count("blocked") - count("merging"));
    let kinds = [
        "recovery",
        "needs_reply",
        "manual_review",
        "check_unavailable",
        "pr_closed",
        "unclassified",
    ];
    assert_eq!(
        count("needs_action"),
        kinds.into_iter().map(count).sum::<u64>()
    );
    // The dashboard's own filter selects the same runs, one token each.
    let needing = items(&runs).iter().filter(|run| needs_action(run)).count();
    assert_eq!(count("needs_action"), needing as u64);
    assert_eq!(items(&snapshot["action_tokens"]).len(), needing);
}

#[test]
fn action_tokens_tell_a_new_wait_from_a_known_one_without_naming_its_run() {
    use serde_json::json;
    let tokens = |runs: Value| -> Vec<String> {
        let snapshot = worker_snapshot(&json!({"runs": runs})).unwrap();
        serde_json::from_value(snapshot["action_tokens"].clone()).unwrap()
    };
    let failed =
        |id: &str| json!({"id": id, "status": "failed", "segment": 0, "task_id": "private"});
    let (first, second) = ("01jprivate0000000000000001", "01jprivate0000000000000002");
    let known = tokens(json!([failed(first)]));
    assert_eq!(known.len(), 1);
    assert!(known[0].len() == 16 && known[0].bytes().all(|byte| byte.is_ascii_hexdigit()));
    // Neither the run nor its task can be read from what a worker sends.
    let sent = worker_snapshot(&json!({"runs": [failed(first)]})).unwrap();
    assert!(!sent.to_string().contains("private"));

    // The same wait keeps its token, whatever else the run records meanwhile.
    let mut later = failed(first);
    later["summary"] = json!("retried cleanup");
    later["updated_at"] = json!("2030-04-07T09:03:12Z");
    assert_eq!(tokens(json!([later])), known);

    // One run was cleared while another stopped: the count is the same.
    let replaced = tokens(json!([failed(second)]));
    assert_eq!(replaced.len(), known.len());
    assert_ne!(replaced, known);

    // The order of the runs is not part of what a reader compares.
    let both = tokens(json!([failed(first), failed(second)]));
    assert_eq!(both, tokens(json!([failed(second), failed(first)])));
    assert!(both.contains(&known[0]) && both.contains(&replaced[0]));

    // A resume, another category, a final report and another approval request
    // each ask for something new of the same run.
    let wait = |change: Value| {
        let mut run = json!({"id": first, "status": "attention", "segment": 0});
        for (key, value) in change.as_object().unwrap() {
            run[key] = value.clone();
        }
        tokens(json!([run])).remove(0)
    };
    let waits = [
        wait(json!({})),
        wait(json!({"segment": 1})),
        wait(json!({"status": "failed"})),
        wait(json!({"finished_at": "2030-04-07T09:03:12Z"})),
        wait(json!({"approval": {"requested_at": "2030-04-07T09:03:12Z"}})),
        wait(json!({"approval": {"requested_at": "2030-04-07T09:04:00Z"}})),
    ];
    let distinct: std::collections::BTreeSet<_> = waits.iter().collect();
    assert_eq!(distinct.len(), waits.len());

    // A merge wait and a released run ask nothing, so they have no token.
    assert!(
        tokens(json!([
            {"id": first, "status": "attention", "auto_clear_candidate": true},
            {"id": second, "status": "failed", "released": true},
        ]))
        .is_empty()
    );
}

#[test]
fn the_oldest_action_counts_from_when_its_run_stopped_for_a_human() {
    use serde_json::json;
    let now: DateTime<Utc> = "2030-04-07T12:00:00Z".parse().unwrap();
    let oldest = |runs: Value| {
        worker_snapshot_at(&json!({"runs": runs}), now).unwrap()["oldest_action_secs"].clone()
    };
    assert_eq!(oldest(json!([])), Value::Null);
    // Older runs that ask nothing of anyone do not count.
    assert_eq!(
        oldest(json!([
            {"status": "attention", "auto_clear_candidate": true,
                "finished_at": "2030-04-01T00:00:00Z"},
            {"status": "failed", "released": true, "finished_at": "2030-04-01T00:00:00Z"},
            {"status": "working", "updated_at": "2030-04-01T00:00:00Z"},
        ])),
        Value::Null
    );
    // A report or failure, the oldest pending approval, else the last change.
    assert_eq!(
        oldest(json!([
            {"status": "failed", "finished_at": "2030-04-07T11:00:00Z",
                "updated_at": "2030-04-07T11:59:00Z"},
            {"status": "attention", "updated_at": "2030-04-07T11:59:30Z",
                "approval": {"requested_at": "2030-04-07T10:00:00Z"}},
            {"status": "attention", "updated_at": "2030-04-07T11:30:00Z"},
        ])),
        7200
    );
    assert_eq!(
        oldest(json!([{"status": "attention", "updated_at": "2030-04-07T11:30:00Z"}])),
        1800
    );
    // The daemon's clock runs ahead of the reader's.
    assert_eq!(
        oldest(json!([{"status": "failed", "finished_at": "2030-04-07T12:00:05Z"}])),
        0
    );
    // A run that does not say when it stopped is counted, not timed.
    assert_eq!(oldest(json!([{"status": "failed"}])), Value::Null);
}

/// Use exactly the dashboard's attention filters and run action eligibility.
pub(super) fn attention_rows(runs: &[Value], online: bool, all: bool) -> Value {
    Value::Array(
        runs.iter()
            .filter_map(|run| {
                let category = attention::Category::of(run)?;
                if !all && !category.needs_action() {
                    return None;
                }
                let mut row = serde_json::json!({
                    "run_id": run["id"], "task_id": run["task_id"], "status": run["status"],
                    "segment": run["segment"], "category": category.reply_group().filter(),
                    "blocks_task": category != attention::Category::Released,
                    "available_actions": actions::commands(run, online),
                    "summary": run["summary"], "artifacts": run["artifacts"],
                });
                if let Some(approval) = attention::approval(run) {
                    row["approval"] = approval.clone();
                }
                if let Some(check) = run.get("pr_check") {
                    row["pr_check"] = check.clone();
                }
                Some(row)
            })
            .collect(),
    )
}

fn field(value: &Value, key: &str) -> String {
    match &value[key] {
        Value::Null => EMPTY.to_owned(),
        Value::String(s) if s.is_empty() => EMPTY.to_owned(),
        v => scalar_text(v),
    }
}

pub(super) fn connect() -> Result<Option<Session<()>>> {
    // The SDK checks both TTYs and negotiates TSP even over SSH or tmux.
    Ok(Session::connect(
        tern_sdk::Options::new()
            .app("reveil")
            .bracketed_paste(false)
            .kitty_keyboard(false),
    )?)
}

pub(super) fn render(mut session: Session<()>, view: View) -> Result<()> {
    let surface = session.open(
        tern_sdk::SurfaceOptions::flow()
            .listen(false)
            .font(tern_sdk::Font::Sans),
    )?;
    session.render(surface, view)?;
    session.close()?;
    Ok(())
}

pub(super) fn emit(json: bool, value: &Value, view: fn(&Value) -> View) -> Result<()> {
    if !json && let Some(session) = connect()? {
        return render(session, view(value));
    }
    super::emit(json, value, || super::print_value(value))
}

fn items(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn status_label(status: &str) -> String {
    let mut label = status.replace('_', " ");
    if let Some(first) = label.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    label
}

fn status_tone(status: crate::model::RunStatus) -> Tone {
    use crate::model::RunStatus::*;
    match status {
        Success => Tone::Success,
        Failed | TimedOut => Tone::Error,
        Attention | Interrupted | Missed | Unknown => Tone::Warning,
        Working | Starting => Tone::Info,
        Queued | NoChanges | Skipped | Cancelled => Tone::Neutral,
    }
}

fn run_tone(status: &str) -> Tone {
    facets::run_status(status)
        .map(status_tone)
        .unwrap_or(Tone::Neutral)
}

fn timestamp(value: &Value) -> Option<DateTime<Utc>> {
    value.as_str()?.parse().ok()
}

fn local_time(at: DateTime<Utc>) -> String {
    at.with_timezone(&Local)
        .format("%Y-%m-%d %H:%M:%S")
        .to_string()
}

fn local_time_tz(at: DateTime<Utc>) -> String {
    at.with_timezone(&Local)
        .format("%Y-%m-%d %H:%M:%S %:z")
        .to_string()
}

/// Unified human-readable duration (e.g. `45s`, `30m`, `15m 39s`, `2h`, `1d 2h`).
fn format_duration(secs: u64) -> String {
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3_600;
    let minutes = (secs % 3_600) / 60;
    let rem = secs % 60;
    if days > 0 {
        if hours > 0 {
            format!("{days}d {hours}h")
        } else {
            format!("{days}d")
        }
    } else if hours > 0 {
        if minutes > 0 {
            format!("{hours}h {minutes}m")
        } else {
            format!("{hours}h")
        }
    } else if minutes > 0 {
        if rem > 0 {
            format!("{minutes}m {rem}s")
        } else {
            format!("{minutes}m")
        }
    } else {
        format!("{rem}s")
    }
}

/// Unified USD formatting: 2 decimals (with thousands separators) for `$1.00+` or `$0.00`,
/// and 4 decimals for non-zero sub-dollar amounts.
fn format_usd(amount: f64) -> String {
    let sign = if amount < 0.0 { "-" } else { "" };
    let abs = amount.abs();
    if abs > 0.0 && abs < 1.0 {
        return format!("{sign}${abs:.4}");
    }
    let text = format!("{abs:.2}");
    let (whole, cents) = text.split_at(text.len() - 3);
    let mut out = String::with_capacity(sign.len() + 1 + text.len() + whole.len() / 3);
    out.push_str(sign);
    out.push('$');
    for (index, digit) in whole.char_indices() {
        if index > 0 && (whole.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out.push_str(cents);
    out
}

/// OSC 52 sequence copying UTF-8 text to the terminal clipboard.
fn osc52_clipboard(text: &str) -> Vec<u8> {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(8 + bytes.len().div_ceil(3) * 4);
    out.extend_from_slice(b"\x1b]52;c;");
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(TABLE[(b0 >> 2) as usize]);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize]);
        out.push(if chunk.len() > 1 {
            TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize]
        } else {
            b'='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(b2 & 0x3f) as usize]
        } else {
            b'='
        });
    }
    out.push(0x07);
    out
}

fn relative(at: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let delta = (at - now).num_seconds();
    let secs = delta.unsigned_abs();
    let (amount, unit) = match secs {
        0 => return "now".into(),
        1..60 => (secs, "s"),
        60..3600 => (secs / 60, "m"),
        3600..86400 => (secs / 3600, "h"),
        _ => (secs / 86400, "d"),
    };
    if delta < 0 {
        format!("{amount}{unit} ago")
    } else {
        format!("in {amount}{unit}")
    }
}

fn calendar_time(at: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let local = at.with_timezone(&Local);
    let today = now.with_timezone(&Local).date_naive();
    let pattern = match (local.date_naive() - today).num_days() {
        0 => "Today %H:%M",
        1 => "Tomorrow %H:%M",
        _ => "%m/%d %H:%M",
    };
    local.format(pattern).to_string()
}

fn time_cell(at: DateTime<Utc>, now: DateTime<Utc>) -> TextCell {
    TextCell::new(format!(
        "{} · {}",
        calendar_time(at, now),
        relative(at, now)
    ))
    .title(
        at.with_timezone(&Local)
            .format("%Y-%m-%d %H:%M:%S %:z")
            .to_string(),
    )
}

fn dashboard_config(
    paths: &crate::paths::Paths,
) -> Result<(
    crate::config::Config,
    std::collections::BTreeMap<String, String>,
)> {
    use eyre::WrapErr;
    crate::config::load_for_scheduler(&paths.config)
        .wrap_err_with(|| format!("cannot load config {}", paths.config.display()))
        .map_err(|error| super::config_error(error).into())
}

const OMP_DEFAULT: &str = "omp default";

fn model_name(model: Option<&str>) -> &str {
    model.unwrap_or(OMP_DEFAULT)
}

fn model_label(model: Option<&str>, thinking: Option<&str>) -> String {
    let name = model_name(model);
    match thinking {
        Some(effort) => format!("{name} · {effort}"),
        None => name.to_owned(),
    }
}

fn run_field(run: &Value, key: &str) -> String {
    if (key.ends_with("_at") || key == "deadline")
        && let Some(at) = timestamp(&run[key])
    {
        return local_time(at);
    }
    field(run, key)
}

fn run_table(runs: &[Value], empty: &str) -> ui::Table<()> {
    lists::run_table(runs.iter(), empty, false, Utc::now())
}

pub(super) fn history(value: &Value) -> View {
    View::new().main(ui::col().child(run_table(items(value), "No runs recorded")))
}

pub(super) fn status(value: &Value) -> View {
    View::new().main(lists::runs(ui::col(), value, None, Utc::now(), false))
}

pub(super) fn show(value: &Value) -> View {
    run_detail::view(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn today_and_tomorrow_follow_local_midnight_not_elapsed_hours() {
        let at = |day, hour, minute| {
            Local
                .with_ymd_and_hms(2026, 1, day, hour, minute, 0)
                .earliest()
                .unwrap()
                .with_timezone(&Utc)
        };
        let now = at(15, 23, 59);
        assert_eq!(calendar_time(at(15, 0, 0), now), "Today 00:00");
        assert_eq!(calendar_time(at(16, 0, 1), now), "Tomorrow 00:01");
        assert_eq!(calendar_time(at(17, 0, 0), now), "01/17 00:00");
    }

    #[test]
    fn unified_duration_usd_and_osc52_helpers() {
        assert_eq!(format_duration(0), "0s");
        assert_eq!(format_duration(45), "45s");
        assert_eq!(format_duration(1800), "30m");
        assert_eq!(format_duration(939), "15m 39s");
        assert_eq!(format_duration(7200), "2h");
        assert_eq!(format_duration(93_720), "1d 2h");

        assert_eq!(format_usd(0.0), "$0.00");
        assert_eq!(format_usd(0.0425), "$0.0425");
        assert_eq!(format_usd(0.9999), "$0.9999");
        assert_eq!(format_usd(1.0), "$1.00");
        assert_eq!(format_usd(12.42), "$12.42");
        assert_eq!(format_usd(1234.5), "$1,234.50");
        assert_eq!(format_usd(-3.2), "-$3.20");

        assert_eq!(osc52_clipboard("hi!"), b"\x1b]52;c;aGkh\x07");
        assert_eq!(osc52_clipboard("a"), b"\x1b]52;c;YQ==\x07");
    }
}
