//! One task: schedule, recent runs and effective configuration.

use super::{
    EMPTY, OMP_DEFAULT, field, items, local_time, model_name, relative, run_table, run_tone,
    status_label, timestamp,
};
use crate::cli::{load_history, plural, task_data, task_json, task_next};
use crate::paths::Paths;
use chrono::{DateTime, Utc};
use eyre::{Result, bail};
use serde_json::{Value, json};
use std::time::Duration;
use tern_sdk::View;
use tern_sdk::ui::{self, StatItem, Tone};

/// Runs listed under a task.
const HISTORY_LIMIT: usize = 10;

/// `{task, next_run, history}` for task `id`, plus `history_error` when the
/// runs could not be read: the config half stays useful without them.
pub(crate) async fn load(paths: &Paths, id: &str) -> Result<Value> {
    let (config, overrides) = task_data(paths)?;
    let Some(task) = config.tasks.get(id) else {
        bail!("no task {id} in {}", paths.config.display());
    };
    let scheduled = overrides.get(id);
    let (next, label) = task_next(task, scheduled, Utc::now());
    let mut value = json!({
        "task": task_json(task, &config, paths),
        "next_run": {
            "at": next,
            "label": label,
            "rescheduled": scheduled.is_some(),
            "override": scheduled,
        },
        "history": [],
    });
    match load_history(paths, Some(id), HISTORY_LIMIT).await {
        Ok(history) => value["history"] = history,
        Err(error) => value["history_error"] = format!("{error:#}").into(),
    }
    Ok(value)
}

fn duration(secs: u64) -> String {
    humantime::format_duration(Duration::from_secs(secs)).to_string()
}

fn effort_label(model: &str, thinking: Option<&str>) -> String {
    if let Some(level) = thinking {
        return level.to_owned();
    }
    // omp resolves exact model IDs before interpreting a :level suffix.
    // Only its live catalog can disambiguate e.g. nanogpt/coding-router:max.
    match model.rsplit_once(':') {
        Some((_, level)) if crate::config::THINKING_VALUES.contains(&level) => {
            format!("{level} (unless part of the model ID)")
        }
        _ => OMP_DEFAULT.to_owned(),
    }
}

fn next_stat(next: &Value, now: DateTime<Utc>) -> StatItem {
    let Some(at) = timestamp(&next["at"]) else {
        return match next["label"].as_str() {
            Some("disabled") => StatItem::new("Next run", "Disabled"),
            Some("invalid schedule") => {
                StatItem::new("Next run", "Invalid schedule").tone(Tone::Error)
            }
            Some("never") => StatItem::new("Next run", "No scheduled run"),
            _ => StatItem::new("Next run", field(next, "label")),
        };
    };
    let stat = StatItem::new("Next run", local_time(at));
    let wait = relative(at, now);
    if next["rescheduled"] == true {
        stat.sub(format!("{wait} · Rescheduled"))
            .tone(Tone::Warning)
    } else {
        stat.sub(wait)
    }
}

fn last_stat(runs: &[Value], unavailable: bool, now: DateTime<Utc>) -> StatItem {
    let Some(run) = runs.first() else {
        return if unavailable {
            StatItem::new("Last run", "Unavailable").tone(Tone::Error)
        } else {
            StatItem::new("Last run", EMPTY)
        };
    };
    let status = run["status"].as_str().unwrap_or(EMPTY);
    let stat = StatItem::new("Last run", status_label(status)).tone(run_tone(status));
    // A run that never started (queued, missed) still has a creation time.
    match timestamp(&run["started_at"]).or_else(|| timestamp(&run["created_at"])) {
        Some(at) => stat.sub(format!("{} · {}", local_time(at), relative(at, now))),
        None => stat,
    }
}

fn overview(
    task: &Value,
    next: &Value,
    last: StatItem,
    occurrence: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> ui::Card<()> {
    let (status, tone) = if task["enabled"] == true {
        ("Enabled", Tone::Success)
    } else {
        ("Disabled", Tone::Neutral)
    };
    let mut overview = ui::card()
        .head(field(task, "id"))
        .end(ui::badge(status).tone(tone));
    if let Some(source) = task["source"].as_str() {
        overview = overview.meta(source);
    }
    if let Some(description) = task["description"].as_str().filter(|text| !text.is_empty()) {
        overview = overview.child(ui::text(description));
    }
    let timeout = task["timeout_secs"]
        .as_u64()
        .map_or_else(|| EMPTY.to_owned(), duration);
    let selected_occurrence = occurrence
        .map(|at| StatItem::new("Selected occurrence", local_time(at)).sub(relative(at, now)));
    let model = model_name(task["model"].as_str());
    let advisor = model_name(task["advisor_model"].as_str());
    overview
        .child(ui::stats(selected_occurrence.into_iter().chain([
            next_stat(next, now),
            last,
            StatItem::new("Timeout", timeout),
        ])))
        .child(
            ui::kv()
                .item("Model", model)
                .item("Effort", effort_label(model, task["thinking"].as_str()))
                .item("Advisor model", advisor)
                .item("Advisor effort", effort_label(advisor, None)),
        )
}

fn schedule(task: &Value, next: &Value) -> ui::Kv<()> {
    let mut schedule = ui::kv();
    let rescheduled = &next["override"];
    if rescheduled.is_object() {
        schedule = schedule.item(
            "Rescheduled by",
            match rescheduled["source_run"].as_str() {
                Some(run) => format!("Run {run}"),
                None => "Manual request".to_owned(),
            },
        );
        if let Some(reason) = rescheduled["reason"].as_str() {
            schedule = schedule.item("Reason", reason);
        }
        if let Some(at) = timestamp(&rescheduled["created_at"]) {
            schedule = schedule.item("Rescheduled at", local_time(at));
        }
    }
    let bounds = &task["reschedule"];
    schedule
        .item("Recurrence", field(task, "rrule"))
        .item("Start", field(task, "dtstart"))
        .item("Timezone", field(task, "timezone"))
        .item(
            "Agent reschedule",
            match (bounds["min_secs"].as_u64(), bounds["max_secs"].as_u64()) {
                (Some(min), Some(max)) => format!("{} to {}", duration(min), duration(max)),
                _ => "Off".to_owned(),
            },
        )
}

fn settings(task: &Value) -> ui::Kv<()> {
    let switch = |key: &str| match task[key].as_bool() {
        Some(true) => "On",
        Some(false) => "Off",
        None => EMPTY,
    };
    let base = task["base_remote"]
        .as_str()
        .zip(task["base_branch"].as_str())
        .map_or_else(
            || EMPTY.to_owned(),
            |(remote, branch)| format!("{remote}/{branch}"),
        );
    let mut settings = ui::kv()
        .item("Repo", field(task, "repo"))
        .item("Base", base)
        .item("Usage defer", switch("usage_defer"))
        .item("Pull forward", switch("pull"));
    for (key, label) in [
        ("preflight", "Preflight"),
        ("worktree_preflight", "Worktree preflight"),
    ] {
        for command in items(&task[key]).iter().filter_map(Value::as_str) {
            settings = settings.item(label, command);
        }
    }
    settings
}

fn recent_runs(
    runs: &[Value],
    error: Option<&str>,
    selected: Option<&str>,
    interactive: bool,
) -> ui::Card<()> {
    let card = ui::card().head("Recent runs");
    if let Some(error) = error {
        return card.child(ui::text(format!("Recent runs unavailable: {error}")).tone(Tone::Error));
    }
    let mut table = run_table(runs, "No runs recorded for this task");
    if interactive {
        table = table.key("runs").selectable(true);
    }
    if let Some(id) = selected.filter(|id| !id.is_empty()) {
        table = table.selected(id);
    }
    card.meta(format!("Latest {HISTORY_LIMIT}"))
        .inset(true)
        .child(table)
}

pub(crate) fn view(value: &Value, selected: Option<&str>) -> View {
    render(ui::col(), value, selected, None, false)
}

pub(super) fn page(
    page: ui::Col<()>,
    value: &Value,
    selected: Option<&str>,
    occurrence: Option<DateTime<Utc>>,
) -> View {
    render(page, value, selected, occurrence, true)
}

fn render(
    page: ui::Col<()>,
    value: &Value,
    selected: Option<&str>,
    occurrence: Option<DateTime<Utc>>,
    interactive: bool,
) -> View {
    let task = &value["task"];
    let next = &value["next_run"];
    let runs = items(&value["history"]);
    let history_error = value["history_error"].as_str();
    let now = Utc::now();

    let prompt = task["prompt"].as_str().unwrap_or_default();
    let lines = prompt.lines().count();
    let prompt_card = ui::card()
        .head("Prompt")
        .meta(format!("{lines} line{}", plural(lines)))
        .collapsible(interactive)
        .collapsed(interactive);
    let prompt_card = if prompt.is_empty() {
        prompt_card.child(ui::text(EMPTY).tone(Tone::Muted))
    } else {
        prompt_card.child(ui::code(prompt).lang("markdown").wrap(true))
    };

    View::new().main(
        page.child(overview(
            task,
            next,
            last_stat(runs, history_error.is_some(), now),
            occurrence,
            now,
        ))
        .child(recent_runs(runs, history_error, selected, interactive))
        .child(ui::card().head("Schedule").child(schedule(task, next)))
        .child(
            ui::card()
                .head("Config")
                .collapsible(interactive)
                .collapsed(interactive)
                .child(settings(task)),
        )
        .child(prompt_card),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_tags_are_not_effort_and_missing_overrides_inherit_omp_settings() {
        let task = json!({
            "task": {
                "id": "report",
                "model": "local/llama:8b",
                "thinking": "off",
                "advisor_model": "nanogpt/coding-router:max"
            }
        });
        let text = view(&task, None).plain(120);
        let field = |label: &str, value: &str| {
            text.lines()
                .any(|line| line.contains(label) && line.ends_with(value))
        };
        assert!(field("Model", "local/llama:8b"));
        assert!(field("Effort", "off"));
        assert!(field("Advisor model", "nanogpt/coding-router:max"));
        assert!(field("Advisor effort", "max (unless part of the model ID)"));

        let inherited = view(&json!({"task": {"id": "other"}}), None).plain(120);
        assert!(
            inherited
                .lines()
                .any(|line| line.contains("Advisor effort") && line.ends_with("omp default"))
        );
    }

    #[test]
    fn a_later_selected_occurrence_does_not_replace_the_rescheduled_next_run() {
        let next: DateTime<Utc> = "2030-04-07T09:03:12Z".parse().unwrap();
        let selected: DateTime<Utc> = "2030-04-09T11:00:00Z".parse().unwrap();
        let value = json!({
            "task": {"id": "report", "enabled": true},
            "next_run": {"at": next, "rescheduled": true},
        });
        let text = page(ui::col(), &value, None, Some(selected)).plain(240);

        assert!(text.contains("[Enabled]"));
        assert!(!text.contains("[Rescheduled]"));
        assert!(text.contains(&format!("Selected occurrence: {}", local_time(selected))));
        let next_stat = text.split_once("Next run: ").unwrap().1;
        assert!(next_stat.starts_with(&local_time(next)));
        assert!(next_stat.contains(" · Rescheduled)"));
        assert!(text.find("Recent runs").unwrap() < text.find("Schedule\n").unwrap());
    }

    #[test]
    fn a_run_that_never_started_shows_when_it_was_created() {
        let created: DateTime<Utc> = "2030-04-07T09:03:12Z".parse().unwrap();
        let now = created + chrono::TimeDelta::hours(2);
        let runs = [json!({"status": "timed_out", "created_at": created, "started_at": null})];
        let view: View =
            View::new().main(ui::col().child(ui::stats([last_stat(&runs, false, now)])));
        let text = view.plain(120);

        assert!(text.contains(&format!(
            "Last run: Timed out ({} · 2h ago)",
            local_time(created)
        )));
    }

    #[test]
    fn history_errors_are_not_reported_as_empty_history() {
        let value = json!({"task": {"id": "report"}, "history_error": "store unavailable"});
        let text = view(&value, None).plain(120);

        assert!(text.contains("Last run: Unavailable"));
        assert!(text.contains("Recent runs unavailable: store unavailable"));
        assert!(!text.contains("No runs recorded"));
    }
}
