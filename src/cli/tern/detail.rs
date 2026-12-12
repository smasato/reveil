//! One task in full: effective config, next run and recent runs.

use super::{OMP_DEFAULT, items, local_time, model_name, run_table, run_tone, timestamp};
use crate::cli::{field, load_history, plural, scalar_text, task_data, task_json, task_next};
use crate::paths::Paths;
use chrono::Utc;
use eyre::{Result, bail};
use serde_json::{Value, json};
use std::time::Duration;
use tern_sdk::View;
use tern_sdk::ui::{self, Preview, StatItem, Tone};

/// Runs listed under a task.
const HISTORY_LIMIT: usize = 10;
/// Prompt lines a folded prompt card keeps visible; longer prompts start
/// folded so the recent runs stay near the top.
const PROMPT_PREVIEW: u32 = 12;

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

fn next_stat(next: &Value) -> StatItem {
    let Some(at) = timestamp(&next["at"]) else {
        return StatItem::new("Next run", field(next, "label"));
    };
    let wait = match (at - Utc::now()).to_std().map(|wait| wait.as_secs()) {
        Ok(0) | Err(_) => "due now".to_string(),
        // Seconds are noise once the wait is minutes long.
        Ok(secs) if secs >= 60 => format!("in {}", duration(secs - secs % 60)),
        Ok(secs) => format!("in {}", duration(secs)),
    };
    let stat = StatItem::new("Next run", local_time(at)).sub(wait);
    if next["rescheduled"] == true {
        stat.tone(Tone::Warning)
    } else {
        stat
    }
}

fn last_stat(runs: &[Value], unavailable: bool) -> StatItem {
    let Some(run) = runs.first() else {
        return if unavailable {
            StatItem::new("Last run", "Unavailable").tone(Tone::Error)
        } else {
            StatItem::new("Last run", "None")
        };
    };
    let status = field(run, "status");
    let tone = run_tone(&status);
    let stat = StatItem::new("Last run", status).tone(tone);
    // A run that never started (queued, missed) still has a creation time.
    match timestamp(&run["started_at"]).or_else(|| timestamp(&run["created_at"])) {
        Some(at) => stat.sub(local_time(at)),
        None => stat,
    }
}

pub(crate) fn view(value: &Value, selected: Option<&str>) -> View {
    let task = &value["task"];
    let next = &value["next_run"];
    let runs = items(&value["history"]);
    let history_error = value["history_error"].as_str();

    let (status, tone) = if task["enabled"] == false {
        ("Disabled", Tone::Neutral)
    } else if next["rescheduled"] == true {
        ("Rescheduled", Tone::Warning)
    } else {
        ("Enabled", Tone::Success)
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
        .map_or_else(|| "-".to_string(), duration);
    overview = overview.child(ui::stats([
        next_stat(next),
        last_stat(runs, history_error.is_some()),
        StatItem::new("Timeout", timeout.as_str()),
    ]));

    let model = model_name(task["model"].as_str());
    let advisor = model_name(task["advisor_model"].as_str());
    overview = overview.child(
        ui::kv()
            .item("Model", model)
            .item("Effort", effort_label(model, task["thinking"].as_str()))
            .item("Advisor model", advisor)
            .item("Advisor effort", effort_label(advisor, None)),
    );

    let mut schedule = ui::kv();
    let rescheduled = &next["override"];
    if rescheduled.is_object() {
        schedule = schedule.item(
            "Rescheduled by",
            match rescheduled["source_run"].as_str() {
                Some(run) => format!("run {run}"),
                None => "manual request".to_string(),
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
    schedule = schedule
        .item("Recurrence", field(task, "rrule"))
        .item("Start", field(task, "dtstart"))
        .item("Timezone", field(task, "timezone"))
        .item(
            "Agent reschedule",
            match (bounds["min_secs"].as_u64(), bounds["max_secs"].as_u64()) {
                (Some(min), Some(max)) => format!("{} to {}", duration(min), duration(max)),
                _ => "off".to_string(),
            },
        );

    let mut settings = ui::kv().item("Repo", field(task, "repo")).item(
        "Base",
        format!(
            "{}/{}",
            field(task, "base_remote"),
            field(task, "base_branch")
        ),
    );
    settings = settings
        .item("Usage defer", field(task, "usage_defer"))
        .item("Pull forward", field(task, "pull"));
    for (key, label) in [
        ("preflight", "Preflight"),
        ("worktree_preflight", "Worktree preflight"),
    ] {
        for command in items(&task[key]) {
            settings = settings.item(label, scalar_text(command));
        }
    }

    let prompt = task["prompt"].as_str().unwrap_or_default();
    let lines = prompt.lines().count();
    let prompt = ui::card()
        .head("Prompt")
        .meta(format!("{lines} line{}", plural(lines)))
        .collapsible(true)
        .collapsed(lines > PROMPT_PREVIEW as usize)
        .preview(Preview::Lines(PROMPT_PREVIEW))
        .child(ui::code(prompt).lang("markdown").wrap(true));

    let mut table = run_table(runs, "No runs recorded for this task");
    if let Some(id) = selected {
        table = table.key("runs").selectable(true).selected(id);
    }
    let mut page = ui::col()
        .child(overview)
        .child(ui::card().head("Schedule").child(schedule))
        .child(
            ui::card()
                .head("Config")
                .collapsible(true)
                .collapsed(selected.is_some())
                .child(settings),
        )
        .child(prompt);
    if let Some(error) = history_error {
        page = page.child(ui::text(format!("Recent runs unavailable: {error}")).tone(Tone::Error));
    }
    View::new().main(
        page.child(
            ui::card()
                .head("Recent runs")
                .meta(format!("latest {HISTORY_LIMIT}"))
                .inset(true)
                .child(table),
        ),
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
        let text = view(&task, Some("")).plain(120);
        let field = |label: &str, value: &str| {
            text.lines()
                .any(|line| line.contains(label) && line.ends_with(value))
        };
        assert!(field("Model", "local/llama:8b"));
        assert!(field("Effort", "off"));
        assert!(field("Advisor model", "nanogpt/coding-router:max"));
        assert!(field("Advisor effort", "max (unless part of the model ID)"));

        let inherited = view(&json!({"task": {"id": "other"}}), Some("")).plain(120);
        assert!(
            inherited
                .lines()
                .any(|line| line.contains("Advisor effort") && line.ends_with("omp default"))
        );
    }
}
