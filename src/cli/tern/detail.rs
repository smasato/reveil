//! Task detail, with sectioned controls for the dashboard and a full printout.

use super::{
    EMPTY, OMP_DEFAULT,
    actions::{Action, OFFLINE, timing::Mode},
    checks, field, format_duration, freshness, items, layout, local_time, model_name, relative,
    run_table, run_tone, status_label, timestamp,
    upcoming::Origin,
};
use crate::{
    cli::{
        config_error, configured_task, load_history, plural, saved_overrides, source_label,
        task_config, task_json, task_next, task_store,
    },
    config::explain::{self, Scope},
    model::Task,
    paths::Paths,
    windows::ExecutionWindows,
};
use chrono::{DateTime, Local, NaiveDate, TimeZone, Timelike, Utc};
use chrono_tz::Tz;
use eyre::{Context, Result};
use serde::Deserialize;
use serde_json::{Value, json};
use tern_sdk::ui::{self, Icon, Span, StatItem, Text, Tone};
use tern_sdk::{Event, Node, View};

/// Runs listed under a task.
const HISTORY_LIMIT: usize = 10;

pub(super) const CLEAR_MEMORY: &str = "Clear-memory";
pub(super) const CHECK_NOW: &str = "Check-now";
const SECTION: &str = "detail-section";
const CANCEL_FOLLOW_UP: &str = "cancel-follow-up-";
const DELAY_PRESETS: [(&str, &str, i64); 3] = [
    ("Preset-delay-30", "In 30m", 30),
    ("Preset-delay-60", "In 1h", 60),
    ("Preset-delay-1440", "In 1d", 1440),
];
const RESTORE_PRESET: &str = "Preset-restore";

/// The task detail remains useful even when saved state or runs cannot be read.
pub(crate) async fn load(paths: &Paths, id: &str) -> Result<Value> {
    let config = task_config(paths)?;
    let task = configured_task(&config, id)?;
    let mut value = snapshot(
        paths,
        task,
        task_json(task, &config, paths),
        Snapshot::Plain,
    )?;
    if task.poll_interval_secs.is_some() {
        match crate::cli::task_polling(paths, task).await {
            Ok(polling) => value["polling"] = polling,
            Err(error) => value["polling_error"] = format!("{error:#}").into(),
        }
    }
    Ok(with_history(paths, id, value).await)
}

pub(super) fn task_snapshot(paths: &Paths, id: &str) -> Result<Value> {
    let (config, _) = super::dashboard_config(paths)?;
    let task = configured_task(&config, id)?;
    snapshot(
        paths,
        task,
        task_json(task, &config, paths),
        Snapshot::Plain,
    )
}

/// Explain the same config resolution used by the daemon, without adding
/// UI-only provenance or cancellation tokens to `task show --json`.
pub(super) async fn load_dashboard(
    paths: &Paths,
    id: &str,
    online: bool,
    reported: Option<freshness::Reported<'_>>,
) -> Result<Value> {
    let explanation = explain::load_for_scheduler(&paths.config, id)
        .wrap_err_with(|| format!("cannot explain task {id} from {}", paths.config.display()))
        .map_err(config_error)?;
    let task = &explanation.task;
    let task_file = source_label(paths, &explanation.task_file);
    let main_file = source_label(paths, &paths.config);
    let mut task_value = serde_json::to_value(task)?;
    let sources = explanation
        .fields
        .into_iter()
        .map(|(key, source)| {
            let (scope, file) = match source.scope {
                Scope::Task => ("task", &task_file),
                Scope::TaskFileDefaults => ("task-file defaults", &task_file),
                Scope::MainDefaults => ("main defaults", &main_file),
                Scope::BuiltIn => return (key.into(), "reveil built-in".into()),
                Scope::Omp => return (key.into(), "omp settings".into()),
            };
            let line = source.line.expect("declared setting has a source line");
            (key.into(), format!("{file}:{line} ({scope})").into())
        })
        .collect::<serde_json::Map<String, Value>>();
    task_value["source"] = task_file.into();
    let mut value = snapshot(
        paths,
        task,
        task_value,
        Snapshot::Dashboard { online, reported },
    )?;
    value["configuration_sources"] = Value::Object(sources);
    Ok(with_history(paths, id, value).await)
}

async fn with_history(paths: &Paths, id: &str, mut value: Value) -> Value {
    match load_history(paths, Some(id), HISTORY_LIMIT).await {
        Ok(history) => value["history"] = history,
        Err(error) => value["history_error"] = format!("{error:#}").into(),
    }
    value
}

enum Snapshot<'a> {
    Plain,
    Dashboard {
        online: bool,
        reported: Option<freshness::Reported<'a>>,
    },
}

fn snapshot(paths: &Paths, task: &Task, task_value: Value, kind: Snapshot<'_>) -> Result<Value> {
    let store = task_store(paths);
    let overrides = saved_overrides(&store);
    let now = Utc::now();
    let scheduled = overrides.into_iter().find(|value| {
        value.task_id == task.id
            && value.is_future_at(now)
            && value.invalid_for(Some(task)).is_none()
    });
    let (next, label) = task_next(task, scheduled.as_ref(), now);
    let mut value = json!({
        "task": task_value,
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
        "freshness": null,
    });
    if let Ok(store) = &store {
        // Dashboard refresh already reads daemon status. Keep saved results
        // for offline use without issuing a second status request.
        if matches!(kind, Snapshot::Dashboard { online: false, .. })
            && task.poll_interval_secs.is_some()
        {
            match crate::cli::offline_task_polling(task, store.as_ref()) {
                Ok(polling) => value["polling"] = polling,
                Err(error) => value["polling_error"] = format!("{error:#}").into(),
            }
        }
        let inputs = crate::ipc::FreshnessInputs {
            enabled: task.enabled,
            max_unchecked_secs: task.max_unchecked_secs,
            next,
        };
        let current = match kind {
            Snapshot::Dashboard {
                reported: Some(report),
                ..
            } => report.get(&task.id, &inputs),
            _ => None,
        };
        let local = || {
            crate::store::freshness::snapshot(
                store.as_ref(),
                &task.id,
                inputs.enabled,
                inputs.max_unchecked_secs,
                inputs.next,
                now,
            )
        };
        match current.map_or_else(local, Ok) {
            Ok(data) => value["freshness"] = serde_json::to_value(data)?,
            Err(error) => value["freshness_error"] = format!("{error:#}").into(),
        }
    }
    match store {
        Ok(Some(store)) => {
            match store.memory_snapshot(task) {
                Ok(memory) => value["memory"] = serde_json::to_value(memory)?,
                Err(error) => value["memory_error"] = format!("{error:#}").into(),
            }
            match store.task_hold(task) {
                Ok(hold) => value["hold"] = serde_json::to_value(hold)?,
                Err(error) => value["hold_error"] = format!("{error:#}").into(),
            }
            let follow_ups = if matches!(kind, Snapshot::Dashboard { .. }) {
                store
                    .follow_up_reservations(task)
                    .and_then(|checks| Ok(serde_json::to_value(checks)?))
            } else {
                store
                    .follow_ups(task)
                    .and_then(|checks| Ok(serde_json::to_value(checks)?))
            };
            match follow_ups {
                Ok(follow_ups) => value["follow_ups"] = follow_ups,
                Err(error) => value["follow_ups_error"] = format!("{error:#}").into(),
            }
        }
        Ok(None) => (),
        Err(error) => value["task_state_error"] = format!("{error:#}").into(),
    }
    Ok(value)
}

fn duration(secs: u64) -> String {
    format_duration(secs)
}

pub(super) fn task_time(task: &Value, at: DateTime<Utc>) -> Option<String> {
    let zone = task["timezone"].as_str()?.parse::<Tz>().ok()?;
    Some(format!(
        "{} ({zone})",
        at.with_timezone(&zone).format("%Y-%m-%d %H:%M:%S %:z")
    ))
}

/// Who set the override `value`, the `override` of a `next_run`.
fn origin(value: &Value) -> Origin {
    Origin::of(
        value["source_run"].as_str(),
        value["usage_deferred"] == true,
    )
}

/// What the dashboard does after a detail control took an event.
pub(super) enum Step {
    Ignored,
    Edited,
    Confirm(Action),
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Section {
    #[default]
    Overview,
    Runs,
    Schedule,
    Context,
    Configuration,
}

impl Section {
    const ALL: [Self; 5] = [
        Self::Overview,
        Self::Runs,
        Self::Schedule,
        Self::Context,
        Self::Configuration,
    ];

    fn tab(self) -> (&'static str, &'static str) {
        match self {
            Self::Overview => ("overview", "Overview"),
            Self::Runs => ("runs", "Runs"),
            Self::Schedule => ("schedule", "Schedule"),
            Self::Context => ("context", "Context"),
            Self::Configuration => ("configuration", "Configuration"),
        }
    }
}

/// Detail controls, including the next-run form. A field nobody picked
/// follows the task's current next run.
#[derive(Default)]
pub(super) struct NextRun {
    section: Section,
    day: Option<NaiveDate>,
    hour: Option<u32>,
    minute: Option<u32>,
    error: Option<&'static str>,
}

fn schedule_presets(task: &Value, next: &Value, online: bool) -> ui::Row<()> {
    let disabled = if task["enabled"] != true {
        Some("Enable the task to reschedule it.")
    } else if !online {
        Some(OFFLINE)
    } else {
        None
    };
    let button = |key, label| {
        let button = ui::button(label).key(key);
        match disabled {
            Some(reason) => button.disabled(reason),
            None => button.on_click(()),
        }
    };
    let mut row = layout::toolbar()
        .key("schedule-presets")
        .child(ui::text("From now:").tone(Tone::Muted));
    for (key, label, _) in DELAY_PRESETS {
        row = row.child(button(key, label));
    }
    if next["rescheduled"] == true {
        row = row.child(button(RESTORE_PRESET, "Restore schedule"));
    }
    row
}

impl NextRun {
    pub(super) fn switch(&mut self, backwards: bool) {
        let count = Section::ALL.len();
        let step = if backwards { count - 1 } else { 1 };
        self.section = Section::ALL[(self.section as usize + step) % count];
    }

    pub(super) fn shows_runs(&self) -> bool {
        matches!(self.section, Section::Overview | Section::Runs)
    }

    pub(super) fn reset_form(&mut self) {
        *self = Self {
            section: self.section,
            ..Self::default()
        };
    }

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
        let button = ui::button("Set next run")
            .key("Set-next-run")
            .icon(Icon::Clock);
        let button = if task["enabled"] != true {
            button.disabled("Enable the task to set its next run.")
        } else if online {
            button.on_click(())
        } else {
            button.disabled(OFFLINE)
        };
        let form = ui::field("Next run at")
            .key("next-run")
            .hint(
                "Local time. Replaces the next run once; \
                 earlier scheduled occurrences are skipped.",
            )
            .child(
                layout::toolbar()
                    .child(date)
                    .child(layout::clock("next-hour", "Hour", hour, 24))
                    .child(ui::text(":"))
                    .child(layout::clock("next-minute", "Minute", minute, 60))
                    .child(button),
            );
        let form = match self
            .due(next, now, &Local)
            .ok()
            .and_then(|at| task_time(task, at))
        {
            Some(at) => form.child(ui::text(format!("Task time: {at}")).tone(Tone::Muted)),
            None => form,
        };
        match self.error {
            Some(error) => form.error(error),
            None => form,
        }
    }

    /// Take native tab and schedule control events before global shortcuts.
    pub fn event(
        &mut self,
        event: &Event,
        value: &Value,
        online: bool,
        now: DateTime<Utc>,
    ) -> Step {
        match event {
            Event::Select(tab) if tab.id.rsplit('.').next() == Some(SECTION) => {
                if let Some(section) = Section::ALL
                    .into_iter()
                    .find(|section| section.tab().0 == tab.item)
                    && self.section != section
                {
                    self.section = section;
                    Step::Edited
                } else {
                    Step::Ignored
                }
            }
            _ if self.section != Section::Schedule => Step::Ignored,
            Event::Change(change) if Mode::of(&value["task"]) != Mode::Polling => {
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
            Event::Action(click)
                if click.act == "click"
                    && click.id.ends_with(".Set-next-run")
                    && Mode::of(&value["task"]) != Mode::Polling =>
            {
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
            Event::Action(click) if click.act == "click" => {
                let key = click.id.rsplit('.').next().unwrap_or_default();
                let task = &value["task"];
                let action = if let Some((_, _, minutes)) = DELAY_PRESETS
                    .into_iter()
                    .find(|(preset, _, _)| *preset == key)
                {
                    Action::delay(task, minutes, online)
                } else if key == RESTORE_PRESET {
                    Action::restore(task, value["next_run"]["rescheduled"] == true, online)
                } else if online && let Some(reservation) = key.strip_prefix(CANCEL_FOLLOW_UP) {
                    items(&value["follow_ups"])
                        .iter()
                        .find(|check| check["reservation"].as_str() == Some(reservation))
                        .and_then(|check| Action::cancel_follow_up(task, check))
                } else {
                    None
                };
                action.map_or(Step::Ignored, Step::Confirm)
            }
            _ => Step::Ignored,
        }
    }
}

pub(super) fn effort_label(model: &str, thinking: Option<&str>) -> String {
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
            Some("disabled") => StatItem::new(layout::NEXT_RUN, "Disabled"),
            Some("invalid schedule") => {
                StatItem::new(layout::NEXT_RUN, "Invalid schedule").tone(Tone::Error)
            }
            Some("never") => StatItem::new(layout::NEXT_RUN, "No scheduled run"),
            Some("on poll") => StatItem::new(layout::NEXT_RUN, "When polling finds work"),
            _ => StatItem::new(layout::NEXT_RUN, field(next, "label")),
        };
    };
    let stat = StatItem::new(layout::NEXT_RUN, local_time(at));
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

fn detail_card(title: &str, icon: Icon, interactive: bool) -> ui::Card<()> {
    if interactive {
        layout::card(title, icon)
    } else {
        ui::card().head(title)
    }
}

fn identity(task: &Value, interactive: bool) -> ui::Card<()> {
    let (status, tone) = if task["enabled"] == true {
        ("Enabled", Tone::Success)
    } else {
        ("Disabled", Tone::Neutral)
    };
    let card = detail_card(&field(task, "id"), Icon::ListChecks, interactive)
        .end(ui::badge(status).tone(tone));
    let card = match task["source"].as_str() {
        Some(source) => card.meta(source),
        None => card,
    };
    if interactive {
        card.key("task-identity")
    } else {
        card
    }
}

fn overview(
    value: &Value,
    last: StatItem,
    occurrence: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    interactive: bool,
) -> ui::Card<()> {
    let task = &value["task"];
    let next = &value["next_run"];
    let mut overview = if interactive {
        layout::card("Task overview", Icon::Gauge).key("task-overview")
    } else {
        identity(task, false)
    };
    if let Some(description) = task["description"].as_str().filter(|text| !text.is_empty()) {
        overview = overview.child(ui::text(description));
    }
    let timeout = task["timeout_secs"]
        .as_u64()
        .map_or_else(|| EMPTY.to_owned(), duration);
    let selected_occurrence = occurrence
        .map(|at| StatItem::new("Selected occurrence", local_time(at)).sub(relative(at, now)));
    let model = model_name(task["model"].as_str());
    let models = ui::kv()
        .item("Model", model)
        .item("Effort", effort_label(model, task["thinking"].as_str()));
    let models = if task["advisor_enabled"] == false {
        models.item("Advisor", "Off")
    } else {
        let advisor = model_name(task["advisor_model"].as_str());
        models
            .item("Advisor model", advisor)
            .item("Advisor effort", effort_label(advisor, None))
    };
    overview
        .child(ui::stats(selected_occurrence.into_iter().chain([
            next_stat(next, now),
            last,
            StatItem::new("Timeout", timeout),
        ])))
        .child(freshness::details(
            &value["freshness"],
            value["freshness_error"]
                .as_str()
                .or(value["task_state_error"].as_str()),
            now,
        ))
        .child(models)
}

pub(super) fn detector(task: &Value) -> Option<&'static str> {
    if !items(&task["probe"]).is_empty() {
        Some("probe")
    } else if items(&task["resources"]).is_empty() && !items(&task["preflight"]).is_empty() {
        Some("preflight")
    } else {
        None
    }
}

/// The daemon evaluates a task's windows in the task's own timezone.
fn windows(task: &Value, key: &str) -> Option<(ExecutionWindows, Tz)> {
    Some((
        ExecutionWindows::deserialize(&task[key]).ok()?,
        task["timezone"].as_str()?.parse().ok()?,
    ))
}

fn windows_text(task: &Value, key: &str) -> Option<String> {
    windows(task, key).map(|(windows, zone)| format!("{windows} · {zone}"))
}

/// What notifies the user about a polling task, if anything does.
fn poll_thresholds(task: &Value) -> Option<String> {
    let failures = task["max_poll_failures"]
        .as_u64()
        .map(|limit| format!("{limit} consecutive failure{}", plural(limit as usize)));
    let unchecked = task["max_poll_unchecked_secs"]
        .as_u64()
        .map(|secs| format!("{} without a conclusive poll", duration(secs)));
    let parts: Vec<_> = failures.into_iter().chain(unchecked).collect();
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// A task that never repeats has no use for its loop timing.
fn loop_timing(task: &Value, mut info: ui::Kv<()>) -> ui::Kv<()> {
    if task["loop_limit"].is_null() || task["loop_limit"] == 1 {
        return info;
    }
    if let Some(secs) = task["loop_interval_secs"].as_u64().filter(|&secs| secs > 0) {
        info = info.item(
            "Loop interval",
            format!("{} after a successful run", duration(secs)),
        );
    }
    if let Some(text) = windows_text(task, "loop_windows") {
        info = info.item("Loop windows (runs 2+)", text);
    }
    info
}

fn polling(
    value: &Value,
    connection: Option<Connection<'_>>,
    interval: u64,
    now: DateTime<Utc>,
) -> ui::Kv<()> {
    let task = &value["task"];
    let id = value["task"]["id"].as_str().unwrap_or_default();
    let saved = &value["polling"];
    let (poll, unavailable) = match connection {
        Some(Connection::Online(Some(status))) => {
            let live = &status["polling"][id];
            if live["interval_secs"] == interval {
                (live, None)
            } else {
                (saved, Some("No matching daemon status"))
            }
        }
        Some(Connection::Online(None)) => (saved, Some("No fresh daemon status")),
        Some(Connection::Offline) => (saved, Some("Daemon offline")),
        None => (saved, None),
    };
    let when = |key: &str| timestamp(&poll[key]).map_or_else(|| EMPTY.to_owned(), local_time);
    let windows = windows(task, "poll_windows");
    let mut info = ui::kv().item(
        "Poll interval",
        humantime::format_duration(std::time::Duration::from_secs(interval)).to_string(),
    );
    if let Some((windows, zone)) = &windows {
        info = info.item("Poll windows", format!("{windows} · {zone}"));
    }
    info = info
        .item("Next poll (local)", when("next_check_at"))
        .item("Last poll (local)", when("last_checked_at"));
    if let Some(at) = timestamp(&poll["last_conclusive_at"]) {
        info = info.item("Last conclusive poll (local)", local_time(at));
    }
    info = info
        .item("Last poll result", field(poll, "last_result"))
        .item("Consecutive errors", field(poll, "consecutive_errors"));
    if let Some(error) = poll["last_error"].as_str() {
        let label = if poll["last_result"] == "inconclusive" {
            "Last detail"
        } else {
            "Last error"
        };
        info = info.item(label, error);
    }
    if let Some(health) = poll["health"].as_str() {
        info = info.item("Poll health", status_label(health));
    }
    let against = |count: String, limit: Option<String>| match limit {
        Some(limit) => format!("{count} / {limit}"),
        None => count,
    };
    if let Some(failures) = poll["consecutive_failures"].as_u64().filter(|&n| n > 0) {
        info = info.item(
            "Consecutive failures",
            against(
                failures.to_string(),
                task["max_poll_failures"].as_u64().map(|n| n.to_string()),
            ),
        );
    }
    if let Some(unchecked) = poll["unchecked_secs"].as_u64() {
        info = info.item(
            "Without a conclusive poll",
            against(
                duration(unchecked),
                task["max_poll_unchecked_secs"].as_u64().map(duration),
            ),
        );
    }
    if let Some(reason) = super::tasks::poll_alert(poll) {
        info = info.item("Alert", reason);
    }
    if let Some(thresholds) = poll_thresholds(task) {
        info = info.item("Notify after", thresholds);
    }
    if let Some(reason) = unavailable {
        info = info.item("Polling status", reason);
    } else if poll["checking"] == true {
        info = info.item("Polling status", "Checking now");
    } else if poll["waiting"].is_null()
        && task["enabled"] != false
        && windows.is_some_and(|(windows, zone)| windows.containing(now, zone).is_none())
    {
        info = info.item("Polling status", "Outside poll windows");
    }
    if let Some(wait) = poll["waiting"].as_str()
        && (unavailable.is_none() || wait == "Disabled")
    {
        info = info.item("Waiting", wait);
    }
    if (connection.is_none() || unavailable.is_some())
        && let Some(error) = state_error(value, "polling_error")
    {
        info = info.item("Polling unavailable", error);
    }
    info
}

fn timing_controls(task: &Value, online: bool) -> ui::Row<()> {
    let mut row = layout::toolbar().key("timing").children(
        Mode::of(task)
            .commands()
            .map(|(key, label)| ui::button(label).key(key).on_click(())),
    );
    if detector(task).is_some() {
        let check = ui::button("Check now")
            .key(CHECK_NOW)
            .title("Run the detector once without starting omp or changing automatic checks");
        row = row.child(if online {
            check.on_click(())
        } else {
            check.disabled(OFFLINE)
        });
    }
    row
}

fn schedule(task: &Value, next: &Value) -> ui::Kv<()> {
    let mode = Mode::of(task);
    let mut schedule = ui::kv().item("Mode", mode.label());
    if let Some(detector) = detector(task) {
        schedule = schedule.item("Detector", detector);
    }
    schedule = loop_timing(task, schedule);
    if mode == Mode::Polling {
        return schedule.item(
            "Agent follow-ups",
            if task["follow_up"] == true {
                "On"
            } else {
                "Off"
            },
        );
    }
    if let Some(at) = timestamp(&next["at"]) {
        schedule = schedule.item("Next run (local)", local_time(at));
        if let Some(at) = task_time(task, at) {
            schedule = schedule.item("Next run (task)", at);
        }
    }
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
            schedule = schedule.item("Rescheduled at (local)", local_time(at));
            if let Some(at) = task_time(task, at) {
                schedule = schedule.item("Rescheduled at (task)", at);
            }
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

fn state_error<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value[key]
        .as_str()
        .or_else(|| value["task_state_error"].as_str())
}

fn source_run_button(record: &Value) -> Option<ui::Button<()>> {
    let id = record["source_run"].as_str()?;
    Some(
        ui::button("Open source run")
            .key(format!("jump-run-{id}"))
            .icon(Icon::History)
            .on_click(()),
    )
}

fn reference(value: &str) -> Text {
    if value.split_once("://").is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
    }) {
        Span::new(value).href(value).into()
    } else {
        value.into()
    }
}

fn empty_state(
    card: ui::Card<()>,
    title: &str,
    icon: Icon,
    hint: &str,
    interactive: bool,
) -> ui::Card<()> {
    if interactive {
        card.child(layout::empty(title, icon, hint))
    } else {
        card.child(ui::text(format!("{title}.")).tone(Tone::Muted))
    }
}

fn memory_card(value: &Value, online: Option<bool>) -> ui::Card<()> {
    let interactive = online.is_some();
    let card = detail_card("Task memory", Icon::Message, interactive).key("memory");
    if let Some(error) = state_error(value, "memory_error") {
        return card.child(ui::text(format!("Task memory unavailable: {error}")).tone(Tone::Error));
    }
    let memory = &value["memory"];
    let card = if memory.is_null() {
        empty_state(
            card,
            "No task memory saved",
            Icon::Message,
            "Context appears here when a run saves memory for this task.",
            interactive,
        )
    } else {
        let mut info = ui::kv();
        for (key, label) in [("decision", "Decision"), ("next_check", "Next check")] {
            if let Some(text) = memory[key].as_str().filter(|text| !text.is_empty()) {
                info = info.item(label, text);
            }
        }
        for url in items(&memory["watch"]).iter().filter_map(Value::as_str) {
            info = info.item("Watch", reference(url));
        }
        if let Some(revision) = memory["revision"].as_i64() {
            info = info.item("Revision", revision.to_string());
        }
        if memory["task_changed"] == true {
            info = info.item("Task", "Changed since this memory's run started");
        }
        card.child(
            info.item("Source run", field(memory, "source_run"))
                .item("Updated", super::run_field(memory, "updated_at")),
        )
    };
    let card = card.child(
        ui::text("Older conversations cannot overwrite newer task memory or restore it after you clear it.")
            .tone(Tone::Muted),
    );
    if let Some(online) = online.filter(|_| !memory.is_null()) {
        let button = ui::button("Clear memory")
            .key(CLEAR_MEMORY)
            .icon(Icon::X)
            .variant("danger");
        card.child(
            layout::toolbar()
                .children(source_run_button(memory))
                .child(if !online {
                    button.disabled("Start the daemon to clear saved memory.")
                } else if !memory["revision"].is_i64() {
                    button.disabled("Reload task memory to review its current revision.")
                } else {
                    button.on_click(())
                }),
        )
    } else {
        card
    }
}

fn hold_card(value: &Value, interactive: bool) -> ui::Card<()> {
    let card = detail_card("Held pull request", Icon::Merge, interactive).key("hold");
    if let Some(error) = state_error(value, "hold_error") {
        return card.child(ui::text(format!("Hold unavailable: {error}")).tone(Tone::Error));
    }
    let hold = &value["hold"];
    if hold.is_null() {
        return empty_state(
            card,
            "No held pull request recorded",
            Icon::Merge,
            "Check recent runs for pull requests reported by this task.",
            interactive,
        );
    }
    card.meta("As reported by the source run")
        .child(
            ui::kv()
                .item("PR", reference(hold["pr"].as_str().unwrap_or(EMPTY)))
                .item("Head", field(hold, "head"))
                .item("Reason", field(hold, "reason"))
                .item("Source run", field(hold, "source_run"))
                .item("Updated", super::run_field(hold, "updated_at")),
        )
        .children(interactive.then(|| source_run_button(hold)).flatten())
}

fn follow_ups_card(
    value: &Value,
    connection: Option<Connection<'_>>,
    now: DateTime<Utc>,
) -> ui::Card<()> {
    let interactive = connection.is_some();
    let card = detail_card("Pending follow-ups", Icon::Repeat, interactive).key("follow-ups");
    if let Some(error) = state_error(value, "follow_ups_error") {
        return card.child(ui::text(format!("Follow-ups unavailable: {error}")).tone(Tone::Error));
    }
    let pending = items(&value["follow_ups"]);
    if pending.is_empty() {
        return empty_state(
            card,
            "No pending follow-ups",
            Icon::Repeat,
            "Follow-ups appear here when a run requests another check.",
            interactive,
        );
    }
    card.meta(pending.len().to_string())
        .children(pending.iter().map(|item| {
            let reservation = item["reservation"].as_str();
            let check = ui::col();
            let check = match reservation {
                Some(id) => check.key(format!("follow-up-{id}")),
                None => check,
            };
            let info = ui::kv()
                .item("Key", field(item, "key"))
                .item("Due", super::run_field(item, "due_at"))
                .item("Expires", super::run_field(item, "expires_at"))
                .item("Source run", field(item, "source_run"))
                .item("Attempt", field(item, "attempt"))
                .item(
                    if interactive {
                        checks::REQUESTED_BECAUSE
                    } else {
                        "Reason"
                    },
                    field(item, "reason"),
                )
                .item("Ref", reference(item["ref"].as_str().unwrap_or(EMPTY)));
            let Some(connection) = connection else {
                return check.child(info);
            };
            let (wait, unavailable) = match connection {
                Connection::Offline => (&Value::Null, "Unavailable while offline"),
                Connection::Online(None) => (&Value::Null, "No fresh daemon status"),
                Connection::Online(Some(status)) => (
                    checks::live_wait(status, reservation),
                    "Unavailable for this reservation",
                ),
            };
            let mut info = checks::wait_details(info, wait, true);
            if !wait["reason"].is_string() {
                info = info.item("Wait status", unavailable);
            }
            if let Some(expires) = timestamp(&item["expires_at"]) {
                info = info.item("Time to expiry", checks::remaining(expires, now));
            }
            let button = ui::button("Cancel follow-up")
                .icon(Icon::X)
                .variant("danger");
            let button = match (connection.online(), reservation) {
                (true, Some(id)) => button.key(format!("{CANCEL_FOLLOW_UP}{id}")).on_click(()),
                (true, None) => {
                    button.disabled("Restart the daemon to enable guarded cancellation.")
                }
                (false, _) => button.disabled("Start the daemon to cancel follow-ups."),
            };
            let links = item["source_run"]
                .as_str()
                .map_or_else(layout::toolbar, |source| checks::jump_links(source, wait));
            check.child(info).child(links.child(button))
        }))
}

fn sourced_value(text: String, source: Option<&str>) -> Text {
    match source {
        Some(source) => [
            Span::new(text),
            Span::new(format!(" · {source}")).style(ui::Token::Muted),
        ]
        .into(),
        None => text.into(),
    }
}

pub(super) const ADVISOR_OPTIONS: [(&str, &str); 4] = [
    ("advisor_enabled", "Advisor enabled"),
    ("advisor_review_mode", "Advisor review mode"),
    ("advisor_review_interval", "Advisor review interval"),
    ("advisor_sync_backlog", "Advisor sync backlog"),
];

fn settings(value: &Value) -> ui::Kv<()> {
    let task = &value["task"];
    let sources = &value["configuration_sources"];
    let mut settings = ui::kv();
    let sourced = |key: &str, text: String| sourced_value(text, sources[key].as_str());
    for (key, label) in [
        ("repo", "Repo"),
        ("base_remote", "Base remote"),
        ("base_branch", "Base branch"),
        ("rrule", "Recurrence"),
        ("dtstart", "Start"),
        ("timezone", "Timezone"),
    ] {
        if matches!(key, "rrule" | "dtstart") && Mode::of(task) == Mode::Polling {
            continue;
        }
        settings = settings.item(label, sourced(key, field(task, key)));
    }
    if let Some(interval) = task["poll_interval_secs"].as_u64() {
        settings = settings.item(
            "Poll interval",
            sourced(
                "poll_interval",
                humantime::format_duration(std::time::Duration::from_secs(interval)).to_string(),
            ),
        );
        if let Some(text) = windows_text(task, "poll_windows") {
            settings = settings.item("Poll windows", sourced("poll_windows", text));
        }
        if let Some(limit) = task["max_poll_failures"].as_u64() {
            settings = settings.item(
                "Max poll failures",
                sourced("max_poll_failures", limit.to_string()),
            );
        }
        if let Some(secs) = task["max_poll_unchecked_secs"].as_u64() {
            settings = settings.item(
                "Max poll unchecked",
                sourced("max_poll_unchecked", duration(secs)),
            );
        }
    }
    if let Some(workers) = task["workers"].as_array().filter(|list| !list.is_empty()) {
        let names: Vec<_> = workers.iter().filter_map(Value::as_str).collect();
        settings = settings.item("Preferred machines", sourced("workers", names.join(", ")));
        for check in items(&task["reclaim_checks"])
            .iter()
            .filter_map(Value::as_str)
        {
            settings = settings.item(
                "Before starting over",
                sourced("reclaim_checks", check.into()),
            );
        }
    }
    for (key, label) in [
        ("enabled", "Schedule enabled"),
        ("usage_defer", "Usage defer"),
        ("pull", "Pull forward"),
        ("follow_up", "Agent follow-ups"),
        ("auto_clear_merged_pr", "Auto-clear merged PR"),
    ] {
        let text = match task[key].as_bool() {
            Some(true) => "On",
            Some(false) => "Off",
            None => EMPTY,
        };
        settings = settings.item(label, sourced(key, text.into()));
    }
    let model = model_name(task["model"].as_str());
    let advisor = model_name(task["advisor_model"].as_str());
    let thinking = task["thinking"].as_str();
    let effort = effort_label(model, thinking);
    let effort_key = if thinking.is_none() && effort != OMP_DEFAULT {
        "model"
    } else {
        "thinking"
    };
    let advisor_effort = effort_label(advisor, None);
    let advisor_effort_source = if advisor_effort == OMP_DEFAULT {
        sources.is_object().then_some("omp settings")
    } else {
        sources["advisor_model"].as_str()
    };
    for (key, origin, label) in [
        ("timeout_secs", "timeout", "Timeout"),
        ("max_start_delay_secs", "max_start_delay", "Max start delay"),
        ("max_unchecked_secs", "max_unchecked", "Max unchecked"),
    ] {
        let text = task[key]
            .as_u64()
            .map_or_else(|| EMPTY.to_owned(), duration);
        settings = settings.item(label, sourced(origin, text));
    }
    settings = settings
        .item("Model", sourced("model", model.to_owned()))
        .item("Effort", sourced(effort_key, effort))
        .item(
            "Advisor model",
            sourced("advisor_model", advisor.to_owned()),
        )
        .item(
            "Advisor effort",
            sourced_value(advisor_effort, advisor_effort_source),
        );
    for (key, label) in ADVISOR_OPTIONS {
        let text = match &task[key] {
            Value::Null => OMP_DEFAULT.to_owned(),
            Value::Bool(true) => "On".into(),
            Value::Bool(false) => "Off".into(),
            _ => field(task, key),
        };
        settings = settings.item(label, sourced(key, text));
    }

    let reschedule = &task["reschedule"];
    let label = if reschedule.is_object() { "On" } else { "Off" };
    settings = settings.item("Agent reschedule", sourced("reschedule", label.into()));
    settings = settings.item(
        "Loop limit",
        sourced("loop_limit", field(task, "loop_limit")),
    );
    if let Some(secs) = task["loop_interval_secs"].as_u64().filter(|&secs| secs > 0) {
        settings = settings.item("Loop interval", sourced("loop_interval", duration(secs)));
    }
    if let Some(text) = windows_text(task, "loop_windows") {
        settings = settings.item("Loop windows", sourced("loop_windows", text));
    }
    for (key, origin, label) in [
        ("min_secs", "reschedule_min", "Reschedule minimum"),
        ("max_secs", "reschedule_max", "Reschedule maximum"),
    ] {
        if let Some(seconds) = reschedule[key].as_u64() {
            settings = settings.item(label, sourced(origin, duration(seconds)));
        }
    }
    let budget = &task["budget"];
    if budget.is_null() {
        settings = settings.item("Budget", sourced("budget", "Off".into()));
    }
    for (key, label) in [
        ("daily_usd", "Daily budget"),
        ("weekly_usd", "Weekly budget"),
    ] {
        if let Some(limit) = budget[key].as_f64() {
            settings = settings.item(label, sourced("budget", format!("${limit}")));
        }
    }
    for (key, label) in [
        ("probe", "Before resources"),
        ("preflight", "Preflight"),
        ("sources", "Sources"),
        ("inputs", "Inputs"),
        ("worktree_preflight", "Worktree preflight"),
        ("resources", "Resources"),
    ] {
        let mut entries = items(&task[key])
            .iter()
            .filter_map(Value::as_str)
            .peekable();
        if entries.peek().is_none() {
            settings = settings.item(label, sourced(key, "None".into()));
        }
        for entry in entries {
            settings = settings.item(label, sourced(key, entry.to_owned()));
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
    let card = detail_card("Recent runs", Icon::History, interactive);
    let card = if interactive {
        card.key("recent-runs").end(
            layout::card_link("View full history", "task-history")
                .title("View all recorded runs for this task"),
        )
    } else {
        card
    };
    if let Some(error) = error {
        return card.child(ui::text(format!("Recent runs unavailable: {error}")).tone(Tone::Error));
    }
    let empty = "No runs recorded for this task";
    if interactive && runs.is_empty() {
        return card.child(layout::empty(
            empty,
            Icon::History,
            "Check back after this task runs.",
        ));
    }
    let mut table = run_table(runs, empty);
    if interactive {
        table = table.key("runs").selectable(true);
    }
    if let Some(id) = selected.filter(|id| !id.is_empty()) {
        table = table.selected(id);
    }
    let scope = if interactive {
        format!("Showing {} most recent", runs.len())
    } else {
        format!("Latest {HISTORY_LIMIT}")
    };
    card.meta(scope).inset(true).child(table)
}

pub(crate) fn view(value: &Value, selected: Option<&str>) -> View {
    View::new().main(render(ui::col(), value, selected, None, None, None))
}

#[derive(Clone, Copy)]
pub(super) enum Connection<'a> {
    Offline,
    /// The status snapshot is absent if it is stale or unavailable.
    Online(Option<&'a Value>),
}

impl Connection<'_> {
    fn online(self) -> bool {
        matches!(self, Self::Online(_))
    }
}

pub(super) fn page(
    page: ui::Col<()>,
    value: &Value,
    selected: Option<&str>,
    occurrence: Option<DateTime<Utc>>,
    next_run: &NextRun,
    connection: Connection<'_>,
    state: Option<Node<()>>,
) -> View {
    let body = render(
        ui::col().gap("md"),
        value,
        selected,
        occurrence,
        Some((next_run, connection)),
        state,
    );
    layout::screen(page, body)
}

/// Without controls, print all sections without input or collapsible cards.
fn render(
    mut page: ui::Col<()>,
    value: &Value,
    selected: Option<&str>,
    occurrence: Option<DateTime<Utc>>,
    controls: Option<(&NextRun, Connection<'_>)>,
    state: Option<Node<()>>,
) -> ui::Col<()> {
    let shown = |section| controls.is_none_or(|(form, _)| form.section == section);
    let connection = controls.map(|(_, connection)| connection);
    let interactive = connection.is_some();
    let online = connection.map(Connection::online);
    let task = &value["task"];
    let next = &value["next_run"];
    let runs = items(&value["history"]);
    let history_error = value["history_error"].as_str();
    let now = Utc::now();

    if let Some((form, _)) = controls {
        let follow_ups = items(&value["follow_ups"]).len();
        let ctx_count =
            usize::from(!value["memory"].is_null()) + usize::from(!value["hold"].is_null());
        let labels = Section::ALL.map(|section| {
            let (id, label) = section.tab();
            let label: Text = match section {
                Section::Runs if !runs.is_empty() => format!("{label} ({})", runs.len()).into(),
                Section::Schedule if follow_ups > 0 => format!("{label} ({follow_ups})").into(),
                Section::Schedule
                    if next["rescheduled"] == true && Mode::of(task) != Mode::Polling =>
                {
                    "Schedule · Rescheduled".into()
                }
                Section::Context if ctx_count > 0 => format!("{label} ({ctx_count})").into(),
                _ => label.into(),
            };
            (id, label)
        });
        page =
            page.child(identity(task, true))
                .child(layout::toolbar().key("views").child(
                    layout::segments(SECTION, form.section.tab().0, labels).aria("Task sections"),
                ));
    }
    if shown(Section::Overview) {
        page = page
            .child(overview(
                value,
                last_stat(runs, history_error.is_some(), now),
                occurrence,
                now,
                interactive,
            ))
            .children(state);
    }
    if shown(Section::Overview) || shown(Section::Runs) {
        page = page.child(recent_runs(runs, history_error, selected, interactive));
    }
    if shown(Section::Schedule) {
        let mut card = detail_card("Schedule", Icon::Clock, interactive)
            .key("schedule")
            .child(schedule(task, next))
            .children(
                task["poll_interval_secs"]
                    .as_u64()
                    .map(|interval| polling(value, connection, interval, now)),
            )
            .children(online.map(|online| timing_controls(task, online)));
        if let Some((form, connection)) = controls
            && Mode::of(task) != Mode::Polling
        {
            card = card
                .children(source_run_button(&next["override"]))
                .child(schedule_presets(task, next, connection.online()))
                .child(form.form(task, next, connection.online(), now));
        }
        page = page
            .child(card)
            .child(follow_ups_card(value, connection, now));
    }
    if shown(Section::Overview) || shown(Section::Context) {
        page = page.child(memory_card(value, online));
    }
    if shown(Section::Context) {
        page = page.child(hold_card(value, interactive));
    }
    if shown(Section::Configuration) {
        let prompt = task["prompt"].as_str().unwrap_or_default();
        let lines = prompt.lines().count();
        let count = format!("{lines} line{}", plural(lines));
        let meta = match value["configuration_sources"]["prompt"].as_str() {
            Some(source) => format!("{count} · {source}"),
            None => count,
        };
        let prompt_card = detail_card("Prompt", Icon::ListChecks, interactive)
            .meta(meta)
            .collapsible(interactive)
            .collapsed(interactive);
        let prompt_card = if prompt.is_empty() {
            prompt_card.child(ui::text(EMPTY).tone(Tone::Muted))
        } else {
            prompt_card.child(ui::code(prompt).lang("markdown").wrap(true))
        };
        page = page
            .child(
                detail_card("Effective configuration", Icon::Gear, interactive)
                    .child(settings(value)),
            )
            .child(prompt_card);
    }
    page
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeDelta;
    use chrono_tz::{America::New_York, Asia::Tokyo};
    use tern_sdk::wire::{Change, Select};

    const ONLINE: Connection<'static> = Connection::Online(None);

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

    fn click(id: impl Into<String>) -> Event {
        Event::Action(tern_sdk::wire::Action {
            id: id.into(),
            act: "click".to_owned(),
            ..Default::default()
        })
    }

    fn submit() -> Event {
        click("main.schedule.next-run.0.Set-next-run")
    }

    fn pick_section(section: Section) -> Event {
        Event::Select(Select {
            id: "main.detail-section".into(),
            item: section.tab().0.into(),
            ..Default::default()
        })
    }

    #[test]
    fn task_section_tabs_show_counts_and_schedule_status_when_present() {
        let form = NextRun::default();
        let tabs = |value: &Value, expected: &str| {
            let text = page(ui::col(), value, None, None, &form, ONLINE, None).plain(240);
            assert!(text.lines().any(|line| line.trim() == expected), "{text}");
        };
        let mut value = json!({"task": {"id": "report"}, "history": [], "follow_ups": []});
        tabs(&value, "[Overview]  Runs  Schedule  Context  Configuration");

        value["next_run"] = json!({"rescheduled": true});
        value["hold"] = json!({"reason": "Waiting for merge"});
        tabs(
            &value,
            "[Overview]  Runs  Schedule · Rescheduled  Context (1)  Configuration",
        );

        value["history"] = json!([{"id": "r1"}, {"id": "r2"}]);
        value["follow_ups"] = json!([{"key": "ci"}, {"key": "merge"}, {"key": "deploy"}]);
        value["memory"] = json!({"summary": "Pending follow-ups"});
        tabs(
            &value,
            "[Overview]  Runs (2)  Schedule (3)  Context (2)  Configuration",
        );
    }

    #[test]
    fn model_tags_are_not_effort_and_missing_overrides_inherit_omp_settings() {
        let task = json!({
            "task": {
                "id": "report",
                "model": "local/llama:8b",
                "thinking": "off",
                "loop_limit": "unlimited",
                "advisor_model": "nanogpt/coding-router:max"
            }
        });
        let text = view(&task, None).plain(120);
        let field = |label: &str, value: &str| {
            text.lines()
                .any(|line| line.contains(label) && line.ends_with(value))
        };
        assert!(field("Loop limit", "unlimited"));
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
            "task": {"id": "report", "enabled": true, "source": "tasks/reports.toml"},
            "next_run": {
                "at": next,
                "rescheduled": true,
                "override": {"source_run": null, "reason": null},
            },
        });
        let mut form = NextRun::default();
        let text = page(ui::col(), &value, None, Some(selected), &form, ONLINE, None).plain(240);

        assert!(text.contains("[Enabled]"));
        assert!(!text.contains("[Rescheduled]"));
        assert!(text.contains(&format!("Selected occurrence: {}", local_time(selected))));
        let next_stat = text.split_once("Next run: ").unwrap().1;
        assert!(next_stat.starts_with(&local_time(next)));
        assert!(next_stat.contains(" · Manual change)"));
        assert!(text.contains("Recent runs"));
        assert!(!text.contains("Agent reschedule"));

        form.switch(false);
        let runs = page(ui::col(), &value, None, Some(selected), &form, ONLINE, None).plain(240);
        assert!(runs.contains("[Runs]"));
        assert!(runs.contains("[Enabled]"));
        assert!(runs.contains("tasks/reports.toml"));
        assert!(runs.contains("Recent runs"));
        assert!(!runs.contains("Selected occurrence:"));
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
            ..NextRun::default()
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
        assert!(matches!(
            form.event(&submit(), &value, true, now),
            Step::Ignored
        ));
        assert!(matches!(
            form.event(&pick_section(Section::Schedule), &value, true, now),
            Step::Edited
        ));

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
        assert_eq!(
            action.prompt(None),
            "Set the next run for report to the selected time?"
        );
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
        let text = page(ui::col(), &value, None, None, &form, ONLINE, None).plain(240);
        assert!(text.contains("Pick a time in the future."));
        assert!(text.contains("2001-06-15"));
        assert!(matches!(
            form.event(&change("next-hour", json!("07")), &value, true, now),
            Step::Edited
        ));
        assert_eq!(form.hour, Some(7));
        let text = page(ui::col(), &value, None, None, &form, ONLINE, None).plain(240);
        assert!(!text.contains("Pick a time in the future."));

        form.reset_form();
        let text = page(ui::col(), &value, None, None, &form, ONLINE, None).plain(240);
        assert!(text.contains("Next run at"));
        assert!(!text.contains("2001-06-15"));
    }

    #[test]
    fn polling_health_thresholds_and_windows_appear_only_when_configured_or_reported() {
        let mut value = json!({
            "task": {"id":"queue", "enabled":true, "timezone":"UTC", "poll_interval_secs":90,
                "probe":["check"], "loop_limit":3, "loop_interval_secs":600,
                "max_poll_failures":5, "max_poll_unchecked_secs":7200,
                "poll_windows":[{"days":["MO"], "start":"09:00", "end":"18:00"}],
                "loop_windows":[{"days":["TU"], "start":"10:00", "end":"12:00"}]},
        });
        let status = json!({"polling":{"queue":{
            "interval_secs":90, "last_result":"error", "consecutive_errors":3,
            "consecutive_failures":3, "unchecked_secs":3600, "health":"failing",
            "last_conclusive_at":"2030-04-06T07:00:00Z",
            "next_check_at":"2030-04-08T09:00:00Z",
        }}});
        let form = NextRun {
            section: Section::Schedule,
            ..Default::default()
        };
        let show = |value: &Value, status: &Value| {
            page(
                ui::col(),
                value,
                None,
                None,
                &form,
                Connection::Online(Some(status)),
                None,
            )
            .plain(240)
        };
        let text = show(&value, &status);
        let field = |label: &str, expected: &str| {
            text.lines()
                .any(|line| line.contains(label) && line.contains(expected))
        };
        for (label, expected) in [
            ("Poll windows", "UTC"),
            ("Loop windows (runs 2+)", "UTC"),
            ("Loop interval", "10m after a successful run"),
            ("Poll health", "Failing"),
            ("Consecutive failures", "3 / 5"),
            ("Without a conclusive poll", "1h / 2h"),
            (
                "Notify after",
                "5 consecutive failures · 2h without a conclusive poll",
            ),
            (
                "Last conclusive poll (local)",
                &local_time(at("2030-04-06T07:00:00Z")),
            ),
        ] {
            assert!(field(label, expected), "{label}: {text}");
        }
        assert!(!text.contains("Alert:"), "{text}");

        for key in [
            "loop_interval_secs",
            "max_poll_failures",
            "max_poll_unchecked_secs",
            "poll_windows",
            "loop_windows",
        ] {
            value["task"][key] = Value::Null;
        }
        let plain = show(
            &value,
            &json!({"polling":{"queue":{"interval_secs":90, "last_result":"empty"}}}),
        );
        for hidden in [
            "windows",
            "Loop interval",
            "Poll health",
            "Consecutive failures",
            "conclusive",
            "Notify after",
        ] {
            assert!(!plain.contains(hidden), "{hidden}: {plain}");
        }
    }

    #[test]
    fn polling_shows_live_status_without_exposing_a_stale_override_or_reschedule_form() {
        let value = json!({
            "task": {"id":"queue", "enabled":true, "poll_interval_secs":90, "probe":["check"]},
            "next_run": {"rescheduled":true, "override":{"source_run":"old-run"}},
            "polling": {"last_result":"empty", "consecutive_errors":0},
        });
        let status = json!({"polling":{"queue":{
            "interval_secs":90, "last_result":"error", "last_error":"network unavailable",
            "consecutive_errors":2, "last_checked_at":"2030-04-06T08:00:00Z",
            "next_check_at":"2030-04-06T08:06:00Z", "waiting":"Error backoff",
        }}});
        let mut form = NextRun {
            section: Section::Schedule,
            ..Default::default()
        };
        let text = page(
            ui::col(),
            &value,
            None,
            None,
            &form,
            Connection::Online(Some(&status)),
            None,
        )
        .plain(240);
        for expected in [
            "Polling",
            "1m 30s",
            "probe",
            "Check now",
            "Change mode",
            "Edit interval",
            "network unavailable",
            "Error backoff",
            &local_time(at("2030-04-06T08:00:00Z")),
            &local_time(at("2030-04-06T08:06:00Z")),
        ] {
            assert!(text.contains(expected), "{expected}: {text}");
        }
        for hidden in [
            "Edit schedule",
            "In 30m",
            "Restore schedule",
            "Rescheduled",
            "Set next run",
            "Next run at",
            "old-run",
        ] {
            assert!(!text.contains(hidden), "{hidden}: {text}");
        }
        for event in [
            submit(),
            change("next-hour", json!("12")),
            click("main.schedule.Preset-delay-30"),
            click("main.schedule.Preset-restore"),
        ] {
            assert!(matches!(
                form.event(&event, &value, true, Utc::now()),
                Step::Ignored
            ));
        }
        let offline = page(
            ui::col(),
            &value,
            None,
            None,
            &form,
            Connection::Offline,
            None,
        )
        .plain(240);
        assert!(offline.contains("Daemon offline") && offline.contains("empty"));
        assert!(!offline.contains("Error backoff"));
    }

    #[test]
    fn schedule_presets_are_visible_above_the_picker_and_ask_for_confirmation() {
        let now = at("2030-04-06T00:00:00Z");
        let mut value = json!({
            "task": {"id": "report", "enabled": true},
            "next_run": {"at": "2030-04-07T09:03:12Z", "rescheduled": true}
        });
        let mut form = NextRun::default();
        let preset_click = |key: &str| click(format!("main.schedule.schedule-presets.{key}"));

        assert!(matches!(
            form.event(&preset_click("Preset-delay-30"), &value, true, now),
            Step::Ignored
        ));
        assert!(matches!(
            form.event(&pick_section(Section::Schedule), &value, true, now),
            Step::Edited
        ));
        let text = page(ui::col(), &value, None, None, &form, ONLINE, None).plain(240);
        let picker = text.find("Next run at").unwrap();
        for label in ["From now:", "In 30m", "In 1h", "In 1d", "Restore schedule"] {
            assert!(text.find(label).is_some_and(|position| position < picker));
        }
        for (key, label, prompt) in [
            ("Preset-delay-30", "Set next run", "to 30m from now"),
            ("Preset-delay-60", "Set next run", "to 1h from now"),
            ("Preset-delay-1440", "Set next run", "to 1d from now"),
            (
                "Preset-restore",
                "Restore schedule",
                "Remove the next-run override",
            ),
        ] {
            let event = preset_click(key);
            let Step::Confirm(action) = form.event(&event, &value, true, now) else {
                panic!("{key} must ask for confirmation");
            };
            assert_eq!(action.label(), label);
            assert!(action.prompt(None).contains(prompt));
        }

        for (enabled, online, reason) in [
            (true, false, OFFLINE),
            (false, true, "Enable the task to reschedule it."),
        ] {
            value["task"]["enabled"] = json!(enabled);
            let row: Node<()> = schedule_presets(&value["task"], &value["next_run"], online).into();
            let keys: Vec<_> = row
                .child_nodes()
                .iter()
                .filter(|node| node.kind() == "button")
                .map(|button| {
                    assert_eq!(button.props()["disabled"], reason);
                    button.props()["key"].as_str().unwrap().to_owned()
                })
                .collect();
            for key in keys {
                let event = preset_click(key.as_str());
                assert!(matches!(
                    form.event(&event, &value, online, now),
                    Step::Ignored
                ));
            }
        }
        value["task"]["enabled"] = json!(true);
        value["next_run"]["rescheduled"] = json!(false);
        let text = page(ui::col(), &value, None, None, &form, ONLINE, None).plain(240);
        assert!(!text.contains("Restore schedule"));
        assert!(matches!(
            form.event(&preset_click("Preset-restore"), &value, true, now),
            Step::Ignored
        ));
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

        let mut form = NextRun::default();
        assert!(matches!(
            form.event(&pick_section(Section::Context), &value, false, Utc::now()),
            Step::Edited
        ));
        let context = page(
            ui::col(),
            &value,
            None,
            None,
            &form,
            Connection::Offline,
            None,
        )
        .plain(240);
        assert!(context.contains("Waiting for release"));
        assert!(context.contains("Open source run"));
        assert!(!context.contains("/opt/check"));
    }

    #[test]
    fn the_form_belongs_to_the_interactive_page_and_starts_at_the_next_run() {
        let next = at("2030-04-07T09:03:12Z");
        let value = json!({
            "task": {"id": "report", "enabled": true, "timezone": "Asia/Tokyo"},
            "next_run": {"at": next},
        });
        let shown = next.with_timezone(&Local);
        let fields = format!(
            "{} {} : {} [Set next run]",
            shown.format("%Y-%m-%d"),
            shown.format("%H"),
            shown.format("%M")
        );
        let form = NextRun {
            section: Section::Schedule,
            ..NextRun::default()
        };
        let text = page(ui::col(), &value, None, None, &form, ONLINE, None).plain(240);
        assert!(text.contains("Next run at"));
        assert!(text.lines().any(|line| line.trim() == fields));
        assert!(text.contains("2030-04-07 18:03:12 +09:00 (Asia/Tokyo)"));

        // A printed task takes no input.
        let printed = view(&value, None).plain(240);
        assert!(!printed.contains("Set next run"));

        // Without a next run the fields wait to be picked.
        let never = json!({
            "task": {"id": "report", "enabled": true},
            "next_run": {"at": null, "label": "never"},
        });
        let text = page(ui::col(), &never, None, None, &form, ONLINE, None).plain(240);
        assert!(
            text.lines()
                .any(|line| line.trim() == "Date Hour : Minute [Set next run]")
        );
    }

    #[test]
    fn follow_up_controls_do_not_retarget_a_replacement_before_confirmation() {
        let value = json!({
            "task": {"id": "report", "enabled": true},
            "follow_ups": [{
                "task_id": "report",
                "key": "ci:build.v2",
                "reason": "Check the replacement build",
                "attempt": 1,
                "reservation": "replacement",
                "source_run": "2026-12-13T09:05:43.123Z.report",
                "due_at": "2030-04-07T09:03:12Z",
                "expires_at": "2030-04-08T09:03:12Z"
            }]
        });
        let now = at("2030-04-06T00:00:00Z");
        let mut form = NextRun::default();
        assert!(form.shows_runs());
        assert!(matches!(
            form.event(&pick_section(Section::Schedule), &value, true, now),
            Step::Edited
        ));
        assert!(!form.shows_runs());

        let old = click("main.follow-ups.follow-up-original.1.cancel-follow-up-original");
        let current = click("main.follow-ups.follow-up-replacement.1.cancel-follow-up-replacement");
        assert!(matches!(form.event(&old, &value, true, now), Step::Ignored));
        assert!(matches!(
            form.event(&current, &value, false, now),
            Step::Ignored
        ));
        let Step::Confirm(action) = form.event(&current, &value, true, now) else {
            panic!("the current reservation should prompt for its cancellation");
        };
        assert_eq!(action.label(), "Cancel follow-up");
        assert!(
            action
                .prompt(None)
                .starts_with("Cancel follow-up ci:build.v2 for report")
        );
        let text = page(ui::col(), &value, None, None, &form, ONLINE, None).plain(240);
        assert!(text.contains("2026-12-13T09:05:43.123Z.report"));
        assert!(text.contains("Expires"));

        assert!(matches!(
            form.event(&pick_section(Section::Runs), &value, true, now),
            Step::Edited
        ));
        assert!(form.shows_runs());
        assert!(matches!(
            form.event(&current, &value, true, now),
            Step::Ignored
        ));
    }

    #[test]
    fn schedule_matches_wait_by_exact_reservation_and_keeps_saved_details_without_it() {
        let now = at("2026-12-13T12:00:00Z");
        let until = now + TimeDelta::minutes(30);
        let old = json!({"follow_ups": [{
            "task_id": "report",
            "key": "ci:build.v2",
            "source_run": "request.run",
            "reservation": "old-reservation",
            "wait": {"reason": "The old wait", "blockers": ["obsolete.run"]}
        }]});
        let status = json!({"follow_ups": [{
            "task_id": "report",
            "key": "ci:build.v2",
            "source_run": "request.run",
            "reservation": "saved-reservation",
            "wait": {
                "reason": "Waiting for a resource",
                "until": until,
                "blockers": ["blocking.run"],
                "ahead_source": "earlier.check"
            }
        }]});
        let value = json!({
            "task": {"id": "report"},
            "follow_ups": [{
                "key": "ci:build.v2",
                "source_run": "request.run",
                "reservation": "saved-reservation",
                "reason": "Confirm the deployment",
                "expires_at": now + TimeDelta::hours(2)
            }]
        });
        let show = |connection: Connection<'_>| {
            View::new().main(follow_ups_card(&value, Some(connection), now))
        };
        let current = show(Connection::Online(Some(&status)));
        let text = current.plain(240);
        for expected in [
            checks::REQUESTED_BECAUSE,
            "Confirm the deployment",
            "Current wait",
            "Waiting for a resource",
            "Waiting until",
            &super::super::local_time_tz(until),
            "2h left",
        ] {
            assert!(text.contains(expected), "{expected}: {text}");
        }
        let node = current.regions()[0].unwrap().to_json().to_string();
        for id in ["request.run", "blocking.run", "earlier.check"] {
            assert!(node.contains(&format!("jump-run-{id}")), "{node}");
        }

        for (connection, unavailable) in [
            (
                Connection::Online(Some(&old)),
                "Unavailable for this reservation",
            ),
            (Connection::Online(None), "No fresh daemon status"),
            (Connection::Offline, "Unavailable while offline"),
        ] {
            let text = show(connection).plain(240);
            assert!(text.contains(unavailable) && text.contains("Confirm the deployment"));
            assert!(text.contains("2h left") && text.contains("Open source run"));
            assert!(!text.contains("Current wait") && !text.contains("Open blocking run"));
            assert!(!text.contains("The old wait"));
        }

        let cli = view(&value, None).plain(240);
        assert!(
            cli.lines()
                .any(|line| line.trim_start().starts_with("Reason"))
        );
        assert!(cli.contains("Confirm the deployment") && cli.contains("request.run"));
        assert!(!cli.contains("Time to expiry") && !cli.contains("Wait status"));
    }

    #[tokio::test]
    async fn configuration_names_the_origin_of_inherited_and_overridden_values() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        std::fs::write(
            &config,
            "[defaults]\nrepo = '/tmp'\nbase_branch = 'main'\ntimeout = '2h'\nmax_unchecked = '2d'\nadvisor_review_interval = 5\n",
        )
        .unwrap();
        std::fs::create_dir(dir.path().join("tasks")).unwrap();
        std::fs::write(
            dir.path().join("tasks/reviews.toml"),
            "[defaults]\ntimeout = '30m'\n[tasks.review]\nbase_branch = 'stable'\nprompt = 'Check reports'\nrrule = 'FREQ=DAILY'\ndtstart = '2030-04-07T09:00:00'\nmax_start_delay = '90s'\nadvisor_enabled = false\n",
        ).unwrap();
        let paths = Paths::new(Some(config), Some(dir.path().to_owned())).unwrap();
        let value = load_dashboard(&paths, "review", false, None).await.unwrap();
        let form = NextRun {
            section: Section::Configuration,
            ..NextRun::default()
        };
        let text = page(
            ui::col(),
            &value,
            None,
            None,
            &form,
            Connection::Offline,
            None,
        )
        .plain(240);
        for (label, value, origin) in [
            ("Repo", "/tmp", "config.toml:2 (main defaults)"),
            (
                "Timeout",
                "30m",
                "tasks/reviews.toml:2 (task-file defaults)",
            ),
            ("Base branch", "stable", "tasks/reviews.toml:4 (task)"),
            ("Max start delay", "1m 30s", "tasks/reviews.toml:8 (task)"),
            ("Max unchecked", "2d", "config.toml:5 (main defaults)"),
            ("Timezone", "Asia/Tokyo", "reveil built-in"),
            ("Model", "omp default", "omp settings"),
            ("Advisor enabled", "Off", "tasks/reviews.toml:9 (task)"),
            (
                "Advisor review interval",
                "5",
                "config.toml:6 (main defaults)",
            ),
            ("Advisor review mode", "omp default", "omp settings"),
        ] {
            assert!(
                text.lines().any(|line| line.contains(label)
                    && line.contains(value)
                    && line.contains(origin)),
                "{text}"
            );
        }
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
