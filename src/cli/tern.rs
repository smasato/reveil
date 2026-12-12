mod actions;
pub(super) mod dashboard;
pub(super) mod detail;
pub(super) mod tasks;
mod upcoming;

use super::{field, scalar_text};
use chrono::{DateTime, Local, Utc};
use eyre::Result;
use serde_json::Value;
use tern_sdk::ui::{self, BadgeSpec, Column, StatItem, TableRow, Tone, TreeItem};
use tern_sdk::{Session, View};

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

fn scheduler_notice(status: &Value) -> Option<ui::TextNode<()>> {
    if status.is_null() {
        Some(ui::text("Daemon offline").tone(Tone::Muted))
    } else if !status["dispatch_suspended"].is_null()
        || !status["config_error"].is_null()
        || status["backend_uncertain"] == true
    {
        Some(ui::text("Check scheduler health in Runs").tone(Tone::Warning))
    } else {
        None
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
    let now = Utc::now();
    let rows = runs.iter().map(|run| {
        let status = field(run, "status");
        let tone = run_tone(&status);
        let started = timestamp(&run["started_at"]);
        // Resuming resets started_at, so measure only the current segment.
        let end = timestamp(&run["finished_at"])
            .or_else(|| matches!(status.as_str(), "working" | "starting").then_some(now));
        let duration = started
            .zip(end)
            .and_then(|(from, to)| (to - from).to_std().ok())
            .map(|d| {
                humantime::format_duration(std::time::Duration::from_secs(d.as_secs())).to_string()
            })
            .unwrap_or_else(|| "-".into());
        let id = field(run, "id");
        TableRow::new(&id)
            .cell("id", id)
            .cell("task", field(run, "task_id"))
            .cell("status", BadgeSpec::new(status).tone(tone))
            .cell(
                "started",
                started.map(local_time).unwrap_or_else(|| "-".into()),
            )
            .cell("duration", duration)
            .cell("branch", field(run, "branch"))
            .cell("scheduled", run_field(run, "scheduled_at"))
            .cell("deadline", run_field(run, "deadline"))
            .cell("released", field(run, "released"))
    });
    ui::table()
        .col(Column::new("task", "Task").priority(9.0).grow(1.0))
        .col(Column::new("status", "Status").priority(8.0))
        .col(Column::new("started", "Started").priority(7.0))
        .col(Column::new("duration", "Duration").priority(5.0))
        .col(Column::new("id", "Run ID").priority(6.0))
        .col(Column::new("branch", "Branch").priority(4.0))
        .col(Column::new("scheduled", "Scheduled").priority(3.0))
        .col(Column::new("deadline", "Deadline").priority(2.0))
        .col(Column::new("released", "Released").priority(1.0))
        .empty(empty)
        .rows(rows.collect::<Vec<_>>())
}

pub(super) fn history(value: &Value) -> View {
    View::new().main(ui::col().child(run_table(items(value), "No runs recorded")))
}

pub(super) fn status(value: &Value) -> View {
    status_view(value, None)
}

fn status_view(value: &Value, selected: Option<&str>) -> View {
    let runs = items(&value["runs"]);
    let stats = ui::stats([
        StatItem::new(
            "Occupied slots",
            format!("{} / {}", value["occupied_slots"], value["max_concurrent"]),
        ),
        StatItem::new("Tracked runs", runs.len().to_string()),
        StatItem::new(
            "Queued",
            runs.iter()
                .filter(|run| run["status"] == "queued")
                .count()
                .to_string(),
        ),
    ]);
    let paused = !value["dispatch_suspended"].is_null() || !value["config_error"].is_null();
    let mut badges = ui::row()
        .wrap(true)
        .child(ui::badge(format!("Daemon · PID {}", value["pid"])).tone(Tone::Success))
        .child(if paused {
            ui::badge("Dispatch paused").tone(Tone::Warning)
        } else {
            ui::badge("Dispatch enabled").tone(Tone::Success)
        });
    if value["backend_uncertain"] == true {
        badges = badges.child(ui::badge("Backend uncertain").tone(Tone::Warning));
    }
    let mut page = ui::col().child(stats).child(badges);
    for (label, reason) in [
        ("Config error", &value["config_error"]),
        ("Dispatch suspended", &value["dispatch_suspended"]),
        ("Usage error", &value["usage"]["error"]),
    ] {
        if let Some(message) = reason.as_str() {
            page = page.child(ui::text(format!("{label}: {message}")).tone(Tone::Error));
        }
    }
    let mut details = ui::kv()
        .item("Config", field(value, "config"))
        .item("State", field(value, "state_dir"));
    if !value["usage"].is_null() {
        details = details.item("Usage", field(value, "usage"));
    }
    for entry in items(&value["overrides"]) {
        details = details.item("Override", scalar_text(entry));
    }
    View::new().main(
        page.child(match selected {
            Some(id) => run_table(runs, "No tracked runs")
                .key("runs")
                .selectable(true)
                .selected(id),
            None => run_table(runs, "No tracked runs"),
        })
        .child(
            ui::card()
                .head("Scheduler details")
                .collapsible(true)
                .collapsed(true)
                .child(details),
        ),
    )
}

fn event_item(index: usize, event: &Value) -> TreeItem {
    let time = timestamp(&event["at"])
        .map(local_time)
        .unwrap_or_else(|| field(event, "at"));
    let mut label = format!("{time} · {}", field(event, "reason"));
    if let Some(status) = event["status"].as_str() {
        label.push_str(" · ");
        label.push_str(status);
    }
    let mut node = TreeItem::new(index.to_string(), label);
    if let Some(fields) = event.as_object() {
        for (key, value) in fields {
            if matches!(key.as_str(), "reason" | "status") {
                continue;
            }
            let id = format!("{index}.{key}");
            let child = if let Some(object) = value.as_object() {
                let mut group = TreeItem::new(&id, key.as_str());
                for (name, v) in object {
                    group = group.child(TreeItem::new(
                        format!("{id}.{name}"),
                        format!("{name}: {}", scalar_text(v)),
                    ));
                }
                group
            } else {
                TreeItem::new(id, format!("{key}: {}", scalar_text(value)))
            };
            node = node.child(child);
        }
    }
    node
}

pub(super) fn show(value: &Value) -> View {
    let run = &value["run"];
    let status = field(run, "status");
    let tone = run_tone(&status);
    let mut card = ui::card()
        .head(field(run, "task_id"))
        .child(ui::badge(status).tone(tone));
    if let Some(summary) = run["summary"].as_str().filter(|s| !s.is_empty()) {
        card = card.child(ui::text(summary));
    }
    let mut info = ui::kv();
    for (key, label) in [
        ("id", "Run ID"),
        ("scheduled_at", "Scheduled"),
        ("started_at", "Started"),
        ("finished_at", "Finished"),
        ("deadline", "Deadline"),
        ("repo", "Repo"),
        ("branch", "Branch"),
        ("worktree", "Worktree"),
    ] {
        if !run[key].is_null() && run[key] != "" {
            info = info.item(label, run_field(run, key));
        }
    }
    let mut details = ui::kv();
    for key in [
        "manual",
        "rescheduled",
        "created_at",
        "first_started_at",
        "segment",
        "timeout_secs",
        "cleanup",
        "released",
        "awaiting_stop",
        "interrupt_sent",
        "prompt_submitted",
        "saw_activity",
        "tab_closed",
        "artifacts",
        "target",
        "native_session",
    ] {
        if !run[key].is_null() && run[key] != "" && !run[key].as_array().is_some_and(Vec::is_empty)
        {
            details = details.item(key, run_field(run, key));
        }
    }
    let mut page = ui::col().child(card.child(info)).child(
        ui::card()
            .head("Run details")
            .collapsible(true)
            .collapsed(true)
            .child(details),
    );
    let events = items(&value["events"]);
    if !events.is_empty() {
        let tree = ui::tree().nodes(
            events
                .iter()
                .enumerate()
                .map(|(i, event)| event_item(i, event))
                .collect::<Vec<_>>(),
        );
        page = page.child(
            ui::card()
                .head(format!("Events · {}", events.len()))
                .collapsible(true)
                .child(tree),
        );
    }
    View::new().main(page)
}
