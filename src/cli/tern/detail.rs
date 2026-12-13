//! One task: schedule, recent runs and effective configuration.

use super::{
    EMPTY, OMP_DEFAULT, actions::Action, field, items, local_time, model_name, relative, run_table,
    run_tone, status_label, timestamp, upcoming::Origin,
};
use crate::cli::{
    configured_task, load_history, plural, saved_overrides, task_config, task_json, task_next,
    task_store,
};
use crate::paths::Paths;
use chrono::{DateTime, Local, NaiveDate, TimeZone, Timelike, Utc};
use eyre::Result;
use serde_json::{Value, json};
use std::time::Duration;
use tern_sdk::ui::{self, SelectOption, StatItem, Tone};
use tern_sdk::{Event, View};

/// Runs listed under a task.
const HISTORY_LIMIT: usize = 10;

pub(super) const CLEAR_MEMORY: &str = "Clear-memory";

/// The task detail remains useful even when saved state or runs cannot be read.
pub(crate) async fn load(paths: &Paths, id: &str) -> Result<Value> {
    let mut value = task_snapshot(paths, id)?;
    match load_history(paths, Some(id), HISTORY_LIMIT).await {
        Ok(history) => value["history"] = history,
        Err(error) => value["history_error"] = format!("{error:#}").into(),
    }
    Ok(value)
}

fn task_snapshot(paths: &Paths, id: &str) -> Result<Value> {
    let config = task_config(paths)?;
    let task = configured_task(&config, id)?;
    let store = task_store(paths);
    let overrides = saved_overrides(&store);
    let now = Utc::now();
    let scheduled = overrides.into_iter().find(|value| {
        value.task_id == id && value.is_future_at(now) && value.invalid_for(Some(task)).is_none()
    });
    let (next, label) = task_next(task, scheduled.as_ref(), now);
    let mut value = json!({
        "task": task_json(task, &config, paths),
        "next_run": {
            "at": next,
            "label": label,
            "rescheduled": scheduled.is_some(),
            "override": scheduled,
        },
        "history": [],
        "memory": null,
        "hold": null,
        "follow_ups": [],
    });
    match store {
        Ok(Some(store)) => {
            match store.task_memory(task) {
                Ok(memory) => value["memory"] = serde_json::to_value(memory)?,
                Err(error) => value["memory_error"] = format!("{error:#}").into(),
            }
            match store.task_hold(task) {
                Ok(hold) => value["hold"] = serde_json::to_value(hold)?,
                Err(error) => value["hold_error"] = format!("{error:#}").into(),
            }
            match store.follow_ups(task) {
                Ok(follow_ups) => value["follow_ups"] = serde_json::to_value(follow_ups)?,
                Err(error) => value["follow_ups_error"] = format!("{error:#}").into(),
            }
        }
        Ok(None) => (),
        Err(error) => value["task_state_error"] = format!("{error:#}").into(),
    }
    Ok(value)
}

fn duration(secs: u64) -> String {
    humantime::format_duration(Duration::from_secs(secs)).to_string()
}

/// Who set the override `value`, the `override` of a `next_run`.
fn origin(value: &Value) -> Origin {
    Origin::of(
        value["source_run"].as_str(),
        value["usage_deferred"] == true,
    )
}

/// What the dashboard does after the next-run form took an event.
pub(super) enum Step {
    /// Not the form's event.
    Ignored,
    /// A field or the form's error changed.
    Edited,
    /// A time that lies ahead was submitted: confirm, then run this.
    Confirm(Action),
}

/// The fields that set a task's next run to any minute. A part nobody
/// picked follows the task's current next run.
#[derive(Default)]
pub(super) struct NextRun {
    day: Option<NaiveDate>,
    hour: Option<u32>,
    minute: Option<u32>,
    /// Why the last submission was refused.
    error: Option<&'static str>,
}

/// A menu of the two-digit numbers below `count`.
fn clock(key: &str, placeholder: &str, value: Option<u32>, count: u32) -> ui::Select<()> {
    let select = ui::select().key(key).placeholder(placeholder).options(
        (0..count)
            .map(|number| SelectOption::from(format!("{number:02}")))
            .collect::<Vec<_>>(),
    );
    match value {
        Some(value) => select.value(format!("{value:02}")),
        None => select,
    }
}

impl NextRun {
    /// The fields as shown on `tz`'s clock.
    fn parts<Tz: TimeZone>(
        &self,
        next: &Value,
        tz: &Tz,
    ) -> (Option<NaiveDate>, Option<u32>, Option<u32>) {
        let current = timestamp(&next["at"]).map(|at| at.with_timezone(tz));
        let current = current.as_ref();
        (
            self.day.or_else(|| current.map(|at| at.date_naive())),
            self.hour.or_else(|| current.map(|at| at.hour())),
            self.minute.or_else(|| current.map(|at| at.minute())),
        )
    }

    /// The instant the fields name on `tz`'s clock, if it lies ahead.
    fn due<Tz: TimeZone>(
        &self,
        next: &Value,
        now: DateTime<Utc>,
        tz: &Tz,
    ) -> Result<DateTime<Utc>, &'static str> {
        let (Some(day), Some(hour), Some(minute)) = self.parts(next, tz) else {
            return Err("Pick a date, an hour and a minute.");
        };
        let at = day
            .and_hms_opt(hour, minute, 0)
            // A time the clock shows twice means its first showing.
            .and_then(|local| tz.from_local_datetime(&local).earliest())
            .ok_or("The clock skips that time on that day.")?
            .with_timezone(&Utc);
        if at <= now {
            return Err("Pick a time in the future.");
        }
        Ok(at)
    }

    fn form(&self, task: &Value, next: &Value, online: bool, now: DateTime<Utc>) -> ui::Field<()> {
        let (day, hour, minute) = self.parts(next, &Local);
        let mut date = ui::date()
            .key("next-day")
            .placeholder("Date")
            .min(now.with_timezone(&Local).date_naive().to_string());
        if let Some(day) = day {
            date = date.value(day.to_string());
        }
        let button = ui::button("Set next run").key("Set-next-run");
        let button = if task["enabled"] != true {
            button.disabled("Enable the task to set its next run.")
        } else if online {
            button.on_click(())
        } else {
            button.disabled("Start the daemon to use this action.")
        };
        let form = ui::field("Next run at")
            .key("next-run")
            .hint(
                "Local time. Replaces the next run once; \
                 earlier scheduled occurrences are skipped.",
            )
            .child(
                ui::row()
                    .gap("sm")
                    .align("center")
                    .wrap(true)
                    .child(date)
                    .child(clock("next-hour", "Hour", hour, 24))
                    .child(ui::text(":"))
                    .child(clock("next-minute", "Minute", minute, 60))
                    .child(button),
            );
        match self.error {
            Some(error) => form.error(error),
            None => form,
        }
    }

    /// Take an event of the form's controls. Only a submitted time that lies
    /// ahead, for a task and a daemon that can take it, asks to be confirmed.
    pub fn event(
        &mut self,
        event: &Event,
        value: &Value,
        online: bool,
        now: DateTime<Utc>,
    ) -> Step {
        match event {
            Event::Change(change) => {
                let Some(text) = change.value.as_str() else {
                    return Step::Ignored;
                };
                match change.id.rsplit('.').next() {
                    Some("next-day") => match NaiveDate::parse_from_str(text, "%Y-%m-%d") {
                        Ok(day) => self.day = Some(day),
                        Err(_) => return Step::Ignored,
                    },
                    Some("next-hour") => match text.parse::<u32>() {
                        Ok(hour) if hour < 24 => self.hour = Some(hour),
                        _ => return Step::Ignored,
                    },
                    Some("next-minute") => match text.parse::<u32>() {
                        Ok(minute) if minute < 60 => self.minute = Some(minute),
                        _ => return Step::Ignored,
                    },
                    _ => return Step::Ignored,
                }
                self.error = None;
                Step::Edited
            }
            Event::Action(click) if click.act == "click" && click.id.ends_with(".Set-next-run") => {
                self.error = None;
                match self.due(&value["next_run"], now, &Local) {
                    Ok(at) => {
                        Action::at(&value["task"], at, online).map_or(Step::Ignored, Step::Confirm)
                    }
                    Err(error) => {
                        self.error = Some(error);
                        Step::Edited
                    }
                }
            }
            _ => Step::Ignored,
        }
    }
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
        stat.sub(format!("{wait} · {}", origin(&next["override"]).label()))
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
        let by = origin(rescheduled);
        schedule = schedule.item(
            "Rescheduled",
            match rescheduled["source_run"].as_str() {
                Some(run) => format!("{} · Run {run}", by.label()),
                None => by.label().to_owned(),
            },
        );
        if let Some(reason) = rescheduled["reason"].as_str() {
            // The daemon's marker says who deferred the run, not why.
            let why = reason
                .strip_prefix("usage: ")
                .filter(|_| by == Origin::Usage)
                .unwrap_or(reason);
            schedule = schedule.item("Reason", why);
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
        .item(
            "Agent follow-ups",
            if task["follow_up"] == true {
                "On"
            } else {
                "Off"
            },
        )
}

fn memory_card(value: &Value, online: Option<bool>) -> ui::Card<()> {
    let mut card = ui::card().head("Task memory").key("memory");
    if let Some(error) = value["memory_error"].as_str() {
        return card.child(ui::text(format!("Task memory unavailable: {error}")).tone(Tone::Error));
    }
    let memory = &value["memory"];
    if memory.is_null() {
        return card.child(ui::text("No task memory saved.").tone(Tone::Muted));
    }
    let mut info = ui::kv();
    for (key, label) in [("decision", "Decision"), ("next_check", "Next check")] {
        if let Some(text) = memory[key].as_str().filter(|text| !text.is_empty()) {
            info = info.item(label, text);
        }
    }
    for url in items(&memory["watch"]).iter().filter_map(Value::as_str) {
        info = info.item("Watch", url);
    }
    card = card.child(
        info.item("Source run", field(memory, "source_run"))
            .item("Updated", super::run_field(memory, "updated_at")),
    );
    if let Some(online) = online {
        let button = ui::button("Clear memory")
            .key(CLEAR_MEMORY)
            .variant("danger");
        card = card.child(if online {
            button.on_click(())
        } else {
            button.disabled("Start the daemon to clear saved memory.")
        });
    }
    card
}

fn hold_card(value: &Value) -> Option<ui::Card<()>> {
    let card = ui::card().key("hold").head("Held pull request");
    if let Some(error) = value["hold_error"].as_str() {
        return Some(card.child(ui::text(format!("Hold unavailable: {error}")).tone(Tone::Error)));
    }
    let hold = &value["hold"];
    hold.is_object().then(|| {
        card.child(
            ui::kv()
                .item("PR", field(hold, "pr"))
                .item("Head", field(hold, "head"))
                .item("Reason", field(hold, "reason"))
                .item("Source run", field(hold, "source_run"))
                .item("Updated", super::run_field(hold, "updated_at")),
        )
    })
}

fn follow_ups_card(value: &Value) -> ui::Card<()> {
    let card = ui::card().head("Pending follow-ups");
    if let Some(error) = value["follow_ups_error"].as_str() {
        return card.child(ui::text(format!("Follow-ups unavailable: {error}")).tone(Tone::Error));
    }
    let pending = items(&value["follow_ups"]);
    if pending.is_empty() {
        return card.child(ui::text("No pending follow-ups.").tone(Tone::Muted));
    }
    card.children(pending.iter().map(|item| {
        ui::kv()
            .item("Key", field(item, "key"))
            .item("Due", super::run_field(item, "due_at"))
            .item("Attempt", field(item, "attempt"))
            .item("Reason", field(item, "reason"))
            .item("Ref", field(item, "ref"))
    }))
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
        ("daily_usd", "Daily budget"),
        ("weekly_usd", "Weekly budget"),
    ] {
        if let Some(limit) = task["budget"][key].as_f64() {
            settings = settings.item(label, format!("${limit}"));
        }
    }
    for (key, label) in [
        ("preflight", "Preflight"),
        ("sources", "Sources"),
        ("inputs", "Inputs"),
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
    render(ui::col(), value, selected, None, None)
}

pub(super) fn page(
    page: ui::Col<()>,
    value: &Value,
    selected: Option<&str>,
    occurrence: Option<DateTime<Utc>>,
    next_run: &NextRun,
    online: bool,
) -> View {
    render(page, value, selected, occurrence, Some((next_run, online)))
}

/// `form` is the next-run form and whether the daemon is online; a page
/// without one is a printout that takes no input.
fn render(
    page: ui::Col<()>,
    value: &Value,
    selected: Option<&str>,
    occurrence: Option<DateTime<Utc>>,
    form: Option<(&NextRun, bool)>,
) -> View {
    let interactive = form.is_some();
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

    let page = page
        .child(overview(
            task,
            next,
            last_stat(runs, history_error.is_some(), now),
            occurrence,
            now,
        ))
        .child(recent_runs(runs, history_error, selected, interactive))
        .child(
            ui::card()
                .key("schedule")
                .head("Schedule")
                .child(schedule(task, next))
                .children(form.map(|(form, online)| form.form(task, next, online, now))),
        );
    let page = if let Some(error) = value["task_state_error"].as_str() {
        page.child(
            ui::text(format!(
                "Task memory, held pull request and follow-ups unavailable: {error}"
            ))
            .tone(Tone::Error),
        )
    } else {
        page.child(memory_card(value, form.map(|(_, online)| online)))
            .children(hold_card(value))
            .child(follow_ups_card(value))
    };
    View::new().main(
        page.child(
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
    use chrono::TimeDelta;
    use chrono_tz::{America::New_York, Asia::Tokyo};
    use tern_sdk::wire::Change;

    fn at(text: &str) -> DateTime<Utc> {
        text.parse().unwrap()
    }

    fn day(year: i32, month: u32, day: u32) -> Option<NaiveDate> {
        NaiveDate::from_ymd_opt(year, month, day)
    }

    fn change(key: &str, value: Value) -> Event {
        Event::Change(Change {
            id: format!("main.schedule.next-run.0.{key}"),
            value,
            ..Default::default()
        })
    }

    fn submit() -> Event {
        Event::Action(tern_sdk::wire::Action {
            id: "main.schedule.next-run.0.Set-next-run".to_owned(),
            act: "click".to_owned(),
            ..Default::default()
        })
    }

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
            "next_run": {
                "at": next,
                "rescheduled": true,
                "override": {"source_run": null, "reason": null},
            },
        });
        let form = NextRun::default();
        let text = page(ui::col(), &value, None, Some(selected), &form, true).plain(240);

        assert!(text.contains("[Enabled]"));
        assert!(!text.contains("[Rescheduled]"));
        assert!(text.contains(&format!("Selected occurrence: {}", local_time(selected))));
        let next_stat = text.split_once("Next run: ").unwrap().1;
        assert!(next_stat.starts_with(&local_time(next)));
        assert!(next_stat.contains(" · Manual change)"));
        assert!(text.find("Recent runs").unwrap() < text.find("Schedule\n").unwrap());
    }

    #[test]
    fn the_schedule_names_who_moved_the_next_run() {
        let usage = json!({
            "task": {"id": "report", "enabled": true},
            "next_run": {
                "at": "2030-04-07T09:03:12Z",
                "rescheduled": true,
                "override": {
                    "source_run": null,
                     "usage_deferred": true,
                    "reason": "usage: anthropic/5h 3% left < 10%",
                },
            },
        });
        let text = view(&usage, None).plain(240);
        let row = |text: &str, key: &str, value: &str| {
            text.lines()
                .any(|line| line.trim_start().starts_with(key) && line.ends_with(value))
        };
        assert!(text.contains(" · Usage deferral)"));
        assert!(row(&text, "Rescheduled ", "Usage deferral"));
        // The marker told who deferred the run; what is left tells why.
        assert!(row(&text, "Reason", "  anthropic/5h 3% left < 10%"));

        let mut asked = usage;
        asked["next_run"]["override"]["source_run"] = json!("r9");
        let text = view(&asked, None).plain(240);
        assert!(text.contains(" · Agent request)"));
        assert!(row(&text, "Rescheduled ", "Agent request · Run r9"));
        // A run's own words are not the daemon's marker.
        assert!(row(&text, "Reason", "usage: anthropic/5h 3% left < 10%"));
    }

    #[test]
    fn the_form_shows_the_current_next_run_until_a_part_is_picked() {
        let next = json!({"at": "2030-04-07T09:03:12Z"});
        let mut form = NextRun::default();
        assert_eq!(
            form.parts(&next, &Tokyo),
            (day(2030, 4, 7), Some(18), Some(3))
        );
        // The same instant is early morning in New York.
        assert_eq!(
            form.parts(&next, &New_York),
            (day(2030, 4, 7), Some(5), Some(3))
        );
        form.hour = Some(0);
        assert_eq!(
            form.parts(&next, &Tokyo),
            (day(2030, 4, 7), Some(0), Some(3))
        );
        // Without a next run there is nothing to start from.
        let never = json!({"at": null, "label": "never"});
        assert_eq!(form.parts(&never, &Tokyo), (None, Some(0), None));
        assert_eq!(
            form.due(&never, at("2026-01-01T00:00:00Z"), &Tokyo),
            Err("Pick a date, an hour and a minute.")
        );
    }

    #[test]
    fn a_picked_time_is_read_on_the_local_clock_and_must_lie_ahead() {
        // 20:17 in Tokyo; the task runs next at 09:00 there.
        let now = at("2026-12-13T11:17:00Z");
        let next = json!({"at": "2026-12-14T00:00:30Z"});
        let mut form = NextRun::default();
        // Untouched, the form names the minute of the current next run.
        assert_eq!(form.due(&next, now, &Tokyo), Ok(at("2026-12-14T00:00:00Z")));

        form.day = day(2026, 12, 13);
        form.hour = Some(20);
        form.minute = Some(17);
        assert_eq!(
            form.due(&next, now, &Tokyo),
            Err("Pick a time in the future.")
        );
        form.minute = Some(18);
        assert_eq!(form.due(&next, now, &Tokyo), Ok(at("2026-12-13T11:18:00Z")));
        // The same fields mean another instant on another clock.
        assert_eq!(
            form.due(&next, now, &New_York),
            Ok(at("2026-12-14T01:18:00Z"))
        );
    }

    #[test]
    fn a_time_the_clock_skips_is_refused_and_one_it_repeats_means_the_first() {
        let now = at("2026-01-01T00:00:00Z");
        let none = json!({});
        // New York springs forward from 02:00 to 03:00 on 2026-03-08.
        let mut form = NextRun {
            day: day(2026, 3, 8),
            hour: Some(2),
            minute: Some(30),
            error: None,
        };
        assert_eq!(
            form.due(&none, now, &New_York),
            Err("The clock skips that time on that day.")
        );
        form.hour = Some(3);
        assert_eq!(
            form.due(&none, now, &New_York),
            Ok(at("2026-03-08T07:30:00Z"))
        );
        // It falls back on 2026-11-01: 01:30 comes at 05:30 and at 06:30 UTC.
        form.day = day(2026, 11, 1);
        form.hour = Some(1);
        assert_eq!(
            form.due(&none, now, &New_York),
            Ok(at("2026-11-01T05:30:00Z"))
        );
    }

    #[test]
    fn only_a_valid_submission_asks_for_confirmation() {
        let now = Utc::now();
        let value = json!({
            "task": {"id": "report", "enabled": true},
            "next_run": {"at": now + TimeDelta::days(3)},
        });
        let mut form = NextRun::default();

        // Other controls' events, and values no field can hold, are not taken.
        for event in [
            change("status", json!("Enabled")),
            change("next-day", json!("tomorrow")),
            change("next-day", json!(20300407)),
            change("next-hour", json!("24")),
            change("next-minute", json!("60")),
            change("next-minute", json!("-1")),
        ] {
            assert!(matches!(
                form.event(&event, &value, true, now),
                Step::Ignored
            ));
        }
        assert!(form.day.is_none() && form.hour.is_none() && form.minute.is_none());

        // Untouched, the form re-submits the current next run.
        let Step::Confirm(action) = form.event(&submit(), &value, true, now) else {
            panic!("a future next run must ask for confirmation");
        };
        assert!(action.prompt(None).starts_with("Run report next at "));
        // Nothing can run it while the daemon is away or the task is off.
        assert!(matches!(
            form.event(&submit(), &value, false, now),
            Step::Ignored
        ));
        let mut disabled = value.clone();
        disabled["task"]["enabled"] = json!(false);
        assert!(matches!(
            form.event(&submit(), &disabled, true, now),
            Step::Ignored
        ));

        // A past day is refused where the user picked it, until they pick again.
        assert!(matches!(
            form.event(&change("next-day", json!("2001-06-15")), &value, true, now),
            Step::Edited
        ));
        assert!(matches!(
            form.event(&submit(), &value, true, now),
            Step::Edited
        ));
        let text = page(ui::col(), &value, None, None, &form, true).plain(240);
        assert!(text.contains("Pick a time in the future."));
        assert!(text.contains("2001-06-15"));
        assert!(matches!(
            form.event(&change("next-hour", json!("07")), &value, true, now),
            Step::Edited
        ));
        assert_eq!(form.hour, Some(7));
        let text = page(ui::col(), &value, None, None, &form, true).plain(240);
        assert!(!text.contains("Pick a time in the future."));
    }

    #[test]
    fn a_hold_is_visible_even_without_task_memory_or_a_running_daemon() {
        let value = json!({
            "task": {"id": "review", "budget": {"daily_usd": 1.5}, "inputs": ["/opt/check"]},
            "hold": {
                "pr": "https://example.test/repo/pull/10",
                "head": "ab".repeat(20),
                "reason": "Waiting for release",
                "source_run": "source",
                "updated_at": "2026-12-11T12:00:00Z"
            }
        });
        let text = view(&value, None).plain(240);
        assert!(
            text.contains("https://example.test/repo/pull/10")
                && text.contains("Waiting for release"),
            "{text}"
        );
        assert!(
            text.contains("/opt/check") && text.contains("$1.5"),
            "{text}"
        );
        assert!(!text.contains("Clear memory"));
    }

    #[test]
    fn the_form_belongs_to_the_interactive_page_and_starts_at_the_next_run() {
        let next = at("2030-04-07T09:03:12Z");
        let value = json!({
            "task": {"id": "report", "enabled": true},
            "next_run": {"at": next},
        });
        let shown = next.with_timezone(&Local);
        let fields = format!(
            "{} {} : {} [Set next run]",
            shown.format("%Y-%m-%d"),
            shown.format("%H"),
            shown.format("%M")
        );
        let form = NextRun::default();
        let text = page(ui::col(), &value, None, None, &form, true).plain(240);
        assert!(text.contains("Next run at"));
        assert!(text.lines().any(|line| line.trim() == fields));

        // A printed task takes no input.
        let printed = view(&value, None).plain(240);
        assert!(!printed.contains("Set next run"));

        // Without a next run the fields wait to be picked.
        let never = json!({
            "task": {"id": "report", "enabled": true},
            "next_run": {"at": null, "label": "never"},
        });
        let text = page(ui::col(), &never, None, None, &form, true).plain(240);
        assert!(
            text.lines()
                .any(|line| line.trim() == "Date Hour : Minute [Set next run]")
        );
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
