mod actions;
mod attention;
pub(super) mod dashboard;
pub(super) mod detail;
mod filters;
pub(super) mod insights;
mod lists;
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

/// Use exactly the dashboard's attention filters and run action eligibility.
pub(super) fn attention_rows(runs: &[Value], online: bool, all: bool) -> Value {
    Value::Array(
        runs.iter()
            .filter_map(|run| {
                let category = attention::Category::of(run)?;
                if !all && !category.needs_action() {
                    return None;
                }
                Some(serde_json::json!({
                    "run_id": run["id"], "task_id": run["task_id"], "status": run["status"],
                    "segment": run["segment"], "category": category.filter(),
                    "blocks_task": category != attention::Category::Released,
                    "available_actions": actions::commands(run, online),
                    "summary": run["summary"], "artifacts": run["artifacts"],
                }))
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

fn run_tone(status: &str) -> Tone {
    match status {
        "success" | "no_changes" => Tone::Success,
        "failed" | "timed_out" => Tone::Error,
        "attention" | "interrupted" | "missed" | "unknown" => Tone::Warning,
        "working" | "starting" => Tone::Info,
        "queued" => Tone::Pending,
        _ => Tone::Neutral,
    }
}

fn timestamp(value: &Value) -> Option<DateTime<Utc>> {
    value.as_str()?.parse().ok()
}

fn local_time(at: DateTime<Utc>) -> String {
    at.with_timezone(&Local)
        .format("%Y-%m-%d %H:%M:%S")
        .to_string()
}

fn short_time(at: DateTime<Utc>) -> String {
    at.with_timezone(&Local).format("%m/%d %H:%M").to_string()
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

fn time_cell(at: DateTime<Utc>, now: DateTime<Utc>) -> TextCell {
    TextCell::new(format!("{} · {}", short_time(at), relative(at, now))).title(local_time(at))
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
    lists::runs(ui::col(), value, None, Utc::now())
}

pub(super) fn show(value: &Value) -> View {
    run_detail::view(value)
}
