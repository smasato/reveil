//! Read-only fan-out. Worker payloads must never contain raw daemon or schedule data.
mod forecast;
mod transport;

use super::{FleetSub, STDOUT_CLOSED, field, print_table, tern, write_stdout};
use crate::{ipc, model::Command, paths::Paths};
use chrono::{DateTime, Utc};
use eyre::{Result, bail};
use serde_json::{Value, json};
use std::{io::IsTerminal, sync::atomic::Ordering, time::Duration};
use tokio::task::JoinSet;

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// `tasks` also names the running tasks, for a reader that may see them.
pub(super) async fn local_snapshot(
    paths: &Paths,
    next: Option<&str>,
    tasks: bool,
) -> Result<Value> {
    let Some(status) = ipc::call_opt(paths, Command::Status).await? else {
        return Ok(json!({"online": false, "cli_version": VERSION}));
    };
    if let Some(next) = next {
        let mut snapshot = forecast::snapshot(paths, next)?;
        snapshot["online"] = true.into();
        snapshot["worker_id"] = status["worker_id"].clone();
        return Ok(snapshot);
    }
    let mut snapshot = tern::worker_snapshot(&status)?;
    if tasks {
        snapshot["running"] = tern::running_tasks(&status, Utc::now()).into();
    }
    snapshot["cli_version"] = VERSION.into();
    snapshot["daemon_version"] = status["daemon_version"].clone();
    Ok(snapshot)
}

const COUNTS: [&str; 6] = [
    "occupied_slots",
    "max_concurrent",
    "queued",
    "blocked",
    "recovery",
    "merging",
];
const CATEGORIES: [&str; 5] = [
    "needs_reply",
    "manual_review",
    "check_unavailable",
    "pr_closed",
    "unclassified",
];
const HEALTH: [(&str, &str); 5] = [
    ("config_error", "Config error"),
    ("suspended", "Dispatch suspended"),
    ("backend_uncertain", "Waiting for Tern"),
    ("partial", "Partially paused"),
    ("retrying", "Notification retry"),
];

fn version(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| {
        !s.is_empty()
            && s.len() <= 64
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b))
    })
}

fn count(v: &Value, key: &str) -> Option<u64> {
    v[key].as_u64().filter(|n| *n <= u32::MAX as u64)
}

// Normalize older workers without making an unknown breakdown look like zero.
fn status_row(v: &Value) -> Option<Value> {
    let mut row = json!({"online": true, "worker_id": v["worker_id"],
        "cli_version": version(&v["cli_version"]), "daemon_version": version(&v["daemon_version"])});
    for key in COUNTS {
        row[key] = count(v, key)?.into();
    }
    let actions = count(v, "blocked")?.checked_sub(count(v, "merging")?)?;
    let recovery = count(v, "recovery")?;
    if recovery > actions || count(v, "max_concurrent")? == 0 {
        return None;
    }
    row["needs_action"] = actions.into();
    if v.get("needs_action").is_some() {
        let mut total = recovery;
        for key in CATEGORIES {
            let n = count(v, key)?;
            row[key] = n.into();
            total += n;
        }
        if actions != total || actions != count(v, "needs_action")? {
            return None;
        }
        row["oldest_action_secs"] = v["oldest_action_secs"].as_u64().into();
    }
    if v.get("occupied_preflight_slots").is_some() || v.get("max_preflight_concurrent").is_some() {
        row["occupied_preflight_slots"] = count(v, "occupied_preflight_slots")?.into();
        row["max_preflight_concurrent"] = count(v, "max_preflight_concurrent")?.into();
    }
    for (key, _) in HEALTH {
        row[key] = v[key].as_bool()?.into();
    }
    // Older workers send neither. A run is named by a token on both machines.
    if let Some(lent) = v.get("lent") {
        let tokens: Option<Vec<&str>> = lent.as_array()?.iter().map(Value::as_str).collect();
        row["lent"] = tokens?.into();
    }
    if let Some(borrowed) = v.get("borrowed") {
        let mut runs = Vec::new();
        for run in borrowed.as_array()? {
            let kind = run["kind"].as_str()?;
            if kind != "merging" && kind != "recovery" && !CATEGORIES.contains(&kind) {
                return None;
            }
            runs.push(json!({"run": run["run"].as_str()?, "kind": kind}));
            // Each one is among the counts above, so a total never drops below 0.
            let same = runs.iter().filter(|other| other["kind"] == kind).count();
            if same as u64 > row[kind].as_u64()? {
                return None;
            }
        }
        row["borrowed"] = runs.into();
    }
    Some(row)
}

/// The JSON output. The run tokens only serve the totals.
fn report(mut rows: Vec<Value>, totals: Value) -> Value {
    for row in rows.iter_mut().filter_map(Value::as_object_mut) {
        row.remove("lent");
        row.remove("borrowed");
    }
    json!({"summary":totals,"workers":rows})
}

#[derive(Default)]
struct Observation {
    last_seen: Option<DateTime<Utc>>,
    disconnected: bool,
    reconnects: u64,
}

impl Observation {
    fn record(&mut self, row: &mut Value, now: DateTime<Utc>) {
        if row["online"] == true {
            if self.disconnected && self.last_seen.is_some() {
                self.reconnects += 1;
            }
            self.last_seen = Some(now);
            self.disconnected = false;
        } else {
            self.disconnected = true;
        }
        row["last_seen"] = json!(self.last_seen);
        row["reconnects"] = self.reconnects.into();
    }
}

fn checked(id: &str, result: Result<Value, &'static str>, schedule: bool) -> Value {
    let failed = |reason: &str| json!({"online":false, "worker_id":id, "problem":reason});
    let v = match result {
        Ok(v) => v,
        Err(reason) => return failed(reason),
    };
    if v["online"] == false {
        let mut row = failed("Daemon offline");
        row["cli_version"] = json!(version(&v["cli_version"]));
        return row;
    }
    if v["online"] != true {
        return failed("Invalid response");
    }
    if v["worker_id"] != id {
        let mut row = failed("Worker ID mismatch");
        row["cli_version"] = json!(version(&v["cli_version"]));
        row["daemon_version"] = json!(version(&v["daemon_version"]));
        return row;
    }
    if schedule {
        if forecast::validate(&v) {
            return v;
        }
    } else if let Some(row) = status_row(&v) {
        return row;
    }
    failed("Invalid response")
}

fn diagnose(row: &mut Value, remote: bool) {
    let problem = row["problem"].as_str();
    let mut checks = Vec::new();
    let mut check = |name: &str, result: &str, detail: &str| {
        checks.push(json!({"name":name,"result":result,"detail":detail}));
    };
    if remote && !problem.is_some_and(|p| p.starts_with("SSH") || p == "Timed out") {
        check("SSH", "OK", "");
    }
    match problem {
        Some("Timed out") if remote => check("SSH / CLI", "FAIL", "Timed out"),
        Some(p) if p.starts_with("SSH") => check("SSH", "FAIL", p),
        Some(p) if !matches!(p, "Daemon offline" | "Worker ID mismatch") => check("CLI", "FAIL", p),
        _ => {
            let cli = version(&row["cli_version"]);
            let daemon = version(&row["daemon_version"]);
            check(
                "CLI",
                if cli == Some(VERSION) { "OK" } else { "WARN" },
                cli.unwrap_or("version unknown"),
            );
            if problem == Some("Daemon offline") {
                check("Daemon", "FAIL", "offline");
            } else {
                check("Daemon", "OK", daemon.unwrap_or("version unknown"));
                if let Some(p) = problem {
                    check("Identity", "FAIL", p);
                } else {
                    check("Identity", "OK", "");
                }
                match (cli, daemon) {
                    (Some(a), Some(b)) if a == b => check("CLI / daemon", "OK", "same version"),
                    (Some(_), Some(_)) => check("CLI / daemon", "FAIL", "version mismatch"),
                    _ => check("CLI / daemon", "WARN", "cannot compare versions"),
                }
                for (key, label) in HEALTH {
                    if row[key] == true {
                        check("Health", "WARN", label);
                    }
                }
            }
        }
    }
    row["checks"] = Value::Array(checks);
}

fn summary(rows: &[Value]) -> Value {
    let online = rows.iter().filter(|r| r["online"] == true);
    // A run that both its origin and its worker report counts at the origin.
    let lent: Vec<&Value> = online
        .clone()
        .filter_map(|r| r["lent"].as_array())
        .flatten()
        .collect();
    let shared: Vec<&str> = online
        .clone()
        .filter_map(|r| r["borrowed"].as_array())
        .flatten()
        .filter(|run| lent.contains(&&run["run"]))
        .filter_map(|run| run["kind"].as_str())
        .collect();
    let mut totals = json!({"workers":rows.len(),"online":online.clone().count()});
    for key in COUNTS.into_iter().chain([
        "needs_action",
        "occupied_preflight_slots",
        "max_preflight_concurrent",
    ]) {
        let twice = shared
            .iter()
            .filter(|kind| match key {
                "blocked" => true,
                "needs_action" => **kind != "merging",
                _ => **kind == key,
            })
            .count() as u64;
        let sum: u64 = online.clone().filter_map(|r| r[key].as_u64()).sum();
        totals[key] = (sum - twice).into();
    }
    totals["oldest_action_secs"] = online
        .filter_map(|r| r["oldest_action_secs"].as_u64())
        .max()
        .into();
    totals
}

fn render(rows: &[Value], totals: &Value, command: &FleetSub) {
    let available = totals["online"] != 0;
    let actions = if available {
        field(totals, "needs_action")
    } else {
        "-".into()
    };
    outln!(
        "Reveil Fleet   {}/{} online   Needs action: {actions}   {}",
        totals["online"],
        rows.len(),
        chrono::Local::now().format("%H:%M:%S")
    );
    if matches!(command, FleetSub::Doctor(_)) {
        outln!("Collector CLI {VERSION} · reconnects since watch started");
        for row in rows {
            outln!(
                "\n{}   last seen: {}   reconnects: {}",
                field(row, "worker_id"),
                field(row, "last_seen"),
                row["reconnects"]
            );
            for check in row["checks"].as_array().unwrap() {
                outln!(
                    "  {:4}  {:16} {}",
                    field(check, "result"),
                    field(check, "name"),
                    field(check, "detail")
                );
            }
        }
        return;
    }
    if !matches!(command, FleetSub::Attention(_)) {
        let entries = rows
            .iter()
            .map(|row| {
                let status = row["problem"]
                    .as_str()
                    .or_else(|| {
                        HEALTH
                            .iter()
                            .find(|(k, _)| row[*k] == true)
                            .map(|(_, s)| *s)
                    })
                    .unwrap_or("Online");
                let slots = if row["online"] == true {
                    match (
                        row["occupied_preflight_slots"].as_u64(),
                        row["max_preflight_concurrent"].as_u64(),
                    ) {
                        (Some(pre_used), Some(pre_max)) if pre_max > 0 => format!(
                            "{}/{} (pre {pre_used}/{pre_max})",
                            row["occupied_slots"], row["max_concurrent"]
                        ),
                        _ => format!("{}/{}", row["occupied_slots"], row["max_concurrent"]),
                    }
                } else {
                    "-".into()
                };
                let seen = row["last_seen"]
                    .as_str()
                    .and_then(|s| s.parse::<DateTime<Utc>>().ok())
                    .map(|t| format!("{}s ago", (Utc::now() - t).num_seconds().max(0)))
                    .unwrap_or_else(|| "-".into());
                vec![
                    field(row, "worker_id"),
                    status.into(),
                    slots,
                    field(row, "queued"),
                    field(row, "needs_action"),
                    seen,
                ]
            })
            .collect::<Vec<_>>();
        if available {
            if totals["max_preflight_concurrent"].as_u64().unwrap_or(0) > 0 {
                outln!(
                    "\nSlots {}/{} · Preflight {}/{} · {} queued",
                    totals["occupied_slots"],
                    totals["max_concurrent"],
                    totals["occupied_preflight_slots"],
                    totals["max_preflight_concurrent"],
                    totals["queued"]
                );
            } else {
                outln!(
                    "\nSlots {}/{} · {} queued",
                    totals["occupied_slots"],
                    totals["max_concurrent"],
                    totals["queued"]
                );
            }
        } else {
            outln!("\nNo worker data available");
        }
        print_table(
            &["WORKER", "STATUS", "SLOTS", "QUEUE", "ACTION", "LAST SEEN"],
            &entries,
            "",
        );
    }
    outln!("\nAttention · merge waits excluded from actions");
    let mut entries = Vec::new();
    for row in rows {
        if let Some(problem) = row["problem"].as_str() {
            if matches!(command, FleetSub::Attention(_)) {
                outln!("{}: {problem}", field(row, "worker_id"));
            }
            continue;
        }
        let mut cells: Vec<_> = [
            "worker_id",
            "needs_reply",
            "recovery",
            "manual_review",
            "check_unavailable",
            "pr_closed",
            "unclassified",
            "merging",
        ]
        .into_iter()
        .map(|key| field(row, key))
        .collect();
        cells.push(
            row["oldest_action_secs"]
                .as_u64()
                .map(|s| humantime::format_duration(Duration::from_secs(s)).to_string())
                .unwrap_or_else(|| "-".into()),
        );
        entries.push(cells);
    }
    if !entries.is_empty() {
        print_table(
            &[
                "WORKER", "REPLY", "RECOVERY", "REVIEW", "CHECK", "CLOSED", "UNKNOWN", "MERGE",
                "OLDEST",
            ],
            &entries,
            "",
        );
    }
}

pub(super) async fn run(paths: &Paths, command: FleetSub, json: bool) -> Result<()> {
    let watch = match &command {
        FleetSub::Dashboard => true,
        FleetSub::Status(c) | FleetSub::Attention(c) | FleetSub::Doctor(c) => c.watch,
        FleetSub::Schedule(_) => false,
    };
    let next = if let FleetSub::Schedule(c) = &command {
        let duration = tern::upcoming::ahead(&c.next)?;
        if duration.subsec_nanos() != 0 {
            bail!("fleet schedule requires a whole number of seconds");
        }
        Some(format!("{}s", duration.num_seconds()))
    } else {
        None
    };
    let workers = transport::load(paths)?;
    let mut history: Vec<_> = workers.iter().map(|_| Observation::default()).collect();
    let mut interval = tokio::time::interval(Duration::from_secs(5));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        let mut tasks = JoinSet::new();
        for (i, worker) in workers.iter().enumerate() {
            let (worker, paths, next) = (worker.clone(), paths.clone(), next.clone());
            tasks.spawn(async move {
                let result = transport::probe(&worker, &paths, next.as_deref()).await;
                (i, checked(&worker.id, result, next.is_some()), Utc::now())
            });
        }
        let mut rows = vec![Value::Null; workers.len()];
        while let Some(result) = tasks.join_next().await {
            let (i, mut row, now) = result?;
            if next.is_none() {
                history[i].record(&mut row, now);
                if matches!(command, FleetSub::Doctor(_)) {
                    diagnose(&mut row, workers[i].ssh.is_some());
                }
            }
            rows[i] = row;
        }
        let failed = matches!(command, FleetSub::Doctor(_))
            && rows.iter().any(|r| {
                r["checks"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|c| c["result"] == "FAIL")
            });
        if watch && !json && std::io::stdout().is_terminal() {
            out!("\x1b[H\x1b[2J");
        }
        if next.is_some() {
            if json {
                outln!("{}", json!({"workers":rows}));
            } else {
                outln!("{}", forecast::render(&rows));
            }
        } else {
            let totals = summary(&rows);
            if json {
                outln!("{}", report(rows, totals));
            } else {
                render(&rows, &totals, &command);
            }
        }
        if !watch || STDOUT_CLOSED.load(Ordering::Relaxed) {
            if failed {
                std::process::exit(1);
            }
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_counts_never_survive_a_disconnect_or_identity_change() {
        let mut history = Observation::default();
        let now = Utc::now();
        let legacy = json!({
            "worker_id":"mini", "online":true, "occupied_slots":1, "max_concurrent":2,
            "blocked":4, "merging":3, "recovery":1, "queued":2, "config_error":false,
            "suspended":false, "partial":false, "retrying":false, "backend_uncertain":false,
            "private":"hidden"
        });
        let mut row = checked("mini", Ok(legacy.clone()), false);
        history.record(&mut row, now);
        assert_eq!(row["needs_action"], 1);
        assert!(row["needs_reply"].is_null());
        assert!(row.get("private").is_none());
        let mut offline = checked("mini", Err("SSH connection failed"), false);
        history.record(&mut offline, now + chrono::TimeDelta::seconds(5));
        assert_eq!(offline["last_seen"], json!(now));
        let wrong = checked("studio", Ok(legacy.clone()), false);
        let totals = summary(&[offline, wrong]);
        assert_eq!(totals["max_concurrent"], 0);
        assert_eq!(totals["needs_action"], 0);
        history.record(&mut row, now + chrono::TimeDelta::seconds(10));
        history.record(&mut row, now + chrono::TimeDelta::seconds(15));
        assert_eq!(row["reconnects"], 1);
        let mut bad = legacy.clone();
        bad["merging"] = 5.into();
        assert_eq!(
            checked("mini", Ok(bad), false)["problem"],
            "Invalid response"
        );

        let mut modern = legacy;
        modern["occupied_preflight_slots"] = 1.into();
        modern["max_preflight_concurrent"] = 2.into();
        let modern_row = checked("mini", Ok(modern), false);
        assert_eq!(modern_row["occupied_preflight_slots"], 1);
        assert_eq!(modern_row["max_preflight_concurrent"], 2);
        let totals = summary(&[modern_row]);
        assert_eq!(totals["occupied_preflight_slots"], 1);
        assert_eq!(totals["max_preflight_concurrent"], 2);
    }

    #[test]
    fn a_lent_run_counts_once_only_when_both_machines_report_it() {
        let worker = |id: &str, replies: u64, merging: u64, extra: Value| {
            let mut value = json!({
                "worker_id":id, "online":true, "occupied_slots":1, "max_concurrent":2,
                "blocked":replies + merging, "merging":merging, "recovery":0, "queued":0,
                "needs_action":replies, "needs_reply":replies, "manual_review":0,
                "check_unavailable":0, "pr_closed":0, "unclassified":0, "config_error":false,
                "suspended":false, "partial":false, "retrying":false, "backend_uncertain":false
            });
            for (key, field) in extra.as_object().unwrap() {
                value[key] = field.clone();
            }
            checked(id, Ok(value), false)
        };
        let reply = |run: &str| json!({"run":run, "kind":"needs_reply"});
        let studio = worker("studio", 1, 0, json!({"borrowed":[reply("a")]}));

        let knows = worker("mini", 1, 0, json!({"lent":["a"]}));
        assert_eq!(summary(&[knows, studio.clone()])["needs_action"], 1);

        // The origin still shows the run as working: only the worker knows.
        let behind = worker(
            "mini",
            0,
            0,
            json!({"lent":[], "workers":[{"id":"studio"}]}),
        );
        assert_eq!(summary(&[behind, studio.clone()])["needs_action"], 1);

        // Another run waits at the origin.
        let other = worker("mini", 1, 0, json!({"lent":["b"]}));
        assert_eq!(summary(&[other, studio.clone()])["needs_action"], 2);

        // The origin watches the pull request that the worker reported.
        let merging = worker("mini", 0, 1, json!({"lent":["a"]}));
        let totals = summary(&[merging, studio.clone()]);
        assert_eq!(totals["needs_action"], 0);
        assert_eq!(totals["merging"], 1);
        assert_eq!(totals["blocked"], 1);

        let gone = checked("mini", Err("SSH connection failed"), false);
        assert_eq!(summary(&[gone, studio])["needs_action"], 1);
        let impossible = worker("studio", 1, 0, json!({"borrowed":[reply("a"), reply("b")]}));
        assert_eq!(impossible["problem"], "Invalid response");
    }

    #[test]
    fn shared_runs_are_checked_and_stay_out_of_the_output() {
        let probe = |lent: Value, borrowed: Value| {
            let value = json!({
                "worker_id":"mini", "online":true, "occupied_slots":0, "max_concurrent":2,
                "blocked":1, "merging":1, "recovery":0, "queued":0, "needs_action":0,
                "needs_reply":0, "manual_review":0, "check_unavailable":0, "pr_closed":0,
                "unclassified":0, "config_error":false, "suspended":false, "partial":false,
                "retrying":false, "backend_uncertain":false, "lent":lent, "borrowed":borrowed
            });
            checked("mini", Ok(value), false)
        };
        let shared = json!([{"run":"token", "kind":"merging", "prompt":"private"}]);
        let row = probe(json!(["token"]), shared);
        assert!(!row.to_string().contains("private"));
        let totals = summary(std::slice::from_ref(&row));
        let output = report(vec![row], totals);
        assert_eq!(output["workers"][0]["merging"], 1);
        assert!(!output.to_string().contains("token"), "{output}");

        for (lent, borrowed) in [
            (json!({"prompt":"private"}), json!([])),
            (json!([{"prompt":"private"}]), json!([])),
            (json!([]), json!("private")),
            (json!([]), json!([{"run":1, "kind":"merging"}])),
            (json!([]), json!([{"run":"a", "kind":"private"}])),
        ] {
            let row = probe(lent, borrowed);
            assert_eq!(row["problem"], "Invalid response");
            assert!(!row.to_string().contains("private"));
        }
    }

    #[test]
    fn doctor_distinguishes_missing_cli_ssh_failure_and_version_skew() {
        for (reason, stage) in [
            ("SSH authentication failed", "SSH"),
            ("Remote CLI missing", "CLI"),
        ] {
            let mut row = checked("mini", Err(reason), false);
            diagnose(&mut row, true);
            let last = row["checks"].as_array().unwrap().last().unwrap();
            assert_eq!(last["name"], stage);
            assert_eq!(last["result"], "FAIL");
        }
        let mut row = json!({"cli_version":VERSION, "daemon_version":"0.0.0"});
        diagnose(&mut row, false);
        assert!(
            row["checks"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["detail"] == "version mismatch" && c["result"] == "FAIL")
        );
    }
}
