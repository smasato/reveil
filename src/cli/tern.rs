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

/// Allow-list the only fields sent over a fleet connection. Never forward run
/// contents, task names, config paths or the text of a suspension or error.
pub(super) fn worker_snapshot(status: &Value) -> Result<Value> {
    let runs = status["runs"]
        .as_array()
        .ok_or_else(|| eyre::eyre!("missing runs in daemon status"))?;
    let (mut queued, mut blocked, mut recovery, mut merging) = (0, 0, 0, 0);
    for run in runs {
        if run["status"] == "queued" {
            queued += 1;
        }
        match attention::Category::of(run) {
            None | Some(attention::Category::Released) => continue,
            Some(attention::Category::NeedsRecovery) => recovery += 1,
            Some(attention::Category::WaitingForMerge) => merging += 1,
            _ => {}
        }
        blocked += 1;
    }
    Ok(serde_json::json!({
        "online": true,
        "worker_id": status["worker_id"],
        "worker_name": status["worker_name"],
        "occupied_slots": status["occupied_slots"],
        "max_concurrent": status["max_concurrent"],
        "queued": queued, "blocked": blocked, "recovery": recovery, "merging": merging,
        "config_error": !status["config_error"].is_null()
            || status["task_config_errors"].as_object().is_some_and(|errors| !errors.is_empty()),
        "suspended": !status["dispatch_suspended"].is_null(),
        "partial": !items(&status["dispatch_suspensions"]).is_empty(),
        "backend_uncertain": status["backend_uncertain"] == true,
        "retrying": status["outbox"]["retrying"].as_u64().unwrap_or(0) > 0,
    }))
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
    assert_eq!(snapshot["partial"], true);
    assert_eq!(snapshot["suspended"], false);
    assert_eq!(snapshot["config_error"], true);
    assert!(!snapshot.to_string().contains("private"));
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
