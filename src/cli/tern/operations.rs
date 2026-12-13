use super::{calendar_time, format_duration, items, layout, local_time_tz, relative, timestamp};
use crate::model::Command;
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::Value;
use std::collections::BTreeSet;
use tern_sdk::ui::{self, Icon, Tone};

const OBSERVATION_GRACE: TimeDelta = TimeDelta::seconds(5);
pub(super) const OBSERVATION_HINT: &str =
    "Scheduled occurrences still queue. Queued runs cannot start until Tern observation finishes.";
pub(super) const TEST_NOTIFICATION: &str = "test-notification";
pub(super) const RESUME_PREFIX: &str = "resume-dispatch-";

pub(super) fn observing_since(status: &Value, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    timestamp(&status["observing_since"]).filter(|at| now - *at >= OBSERVATION_GRACE)
}

/// Decide at sampling time, so a redraw cannot promote a completed brief check.
pub(super) fn hide_brief_observation(status: &mut Value, now: DateTime<Utc>) {
    if status["observing_since"].is_null() || observing_since(status, now).is_some() {
        return;
    }
    status["observing_since"] = Value::Null;
    if let Some(runs) = status.get_mut("runs").and_then(Value::as_array_mut) {
        for run in runs {
            if let Some(waits) = run.get_mut("waiting").and_then(Value::as_array_mut) {
                waits.retain(|wait| wait["kind"] != "observing");
            }
        }
    }
}

pub(super) fn when(label: &str, at: DateTime<Utc>, now: DateTime<Utc>) -> ui::TextNode<()> {
    ui::text(format!(
        "{label}: {} · {}",
        calendar_time(at, now),
        relative(at, now)
    ))
    .title(local_time_tz(at))
}

pub(super) fn observation(status: &Value, now: DateTime<Utc>) -> Option<ui::Card<()>> {
    let since = observing_since(status, now)?;
    Some(
        layout::card("Tern observation pending", Icon::Clock)
            .key("observation-pending")
            .meta(format!(
                "Waiting {}",
                format_duration((now - since).num_seconds() as u64)
            ))
            .child(ui::text(OBSERVATION_HINT).tone(Tone::Warning))
            .child(when("Observation started", since, now))
            .children(
                timestamp(&status["last_observed_at"]).map(|at| when("Last observation", at, now)),
            ),
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    Global,
    Task,
    Repo,
}

impl Scope {
    fn key(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Task => "task",
            Self::Repo => "repo",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Global => "Global",
            Self::Task => "Task",
            Self::Repo => "Repository",
        }
    }

    fn resume_label(self) -> &'static str {
        match self {
            Self::Global => "Resume dispatch",
            Self::Task => "Resume task dispatch",
            Self::Repo => "Resume repository dispatch",
        }
    }

    fn target(self, key: &str) -> String {
        match self {
            Self::Global => "the global queue".into(),
            Self::Task => format!("task {key}"),
            Self::Repo => format!("repository {key}"),
        }
    }
}

/// A raw key may contain dots, slashes or spaces; keep it in one Tern ID segment.
pub(super) fn action_key(prefix: &str, target: &str) -> String {
    let mut key = String::with_capacity(prefix.len() + target.len());
    key.push_str(prefix);
    append_target(&mut key, target);
    key
}

fn append_target(key: &mut String, target: &str) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in target.bytes() {
        if byte.is_ascii_alphanumeric() || byte == b'-' {
            key.push(char::from(byte));
        } else {
            key.push('_');
            key.push(char::from(HEX[usize::from(byte >> 4)]));
            key.push(char::from(HEX[usize::from(byte & 15)]));
        }
    }
}

struct Suspension<'a> {
    scope: Scope,
    key: &'a str,
    reason: Option<&'a str>,
    since: Option<DateTime<Utc>>,
    failures: Option<u64>,
    tasks: Option<&'a [Value]>,
}

impl<'a> Suspension<'a> {
    fn from_row(row: &'a Value) -> Option<Self> {
        let (scope, key) = match row["scope"].as_str()? {
            "global" => (Scope::Global, ""),
            "task" => (Scope::Task, text(&row["key"])?),
            "repo" => (Scope::Repo, text(&row["key"])?),
            _ => return None,
        };
        Some(Self {
            scope,
            key,
            reason: text(&row["reason"]),
            since: timestamp(&row["since"]),
            failures: row["failures"].as_u64(),
            tasks: row["tasks"].as_array().map(Vec::as_slice),
        })
    }

    fn button_key(&self) -> String {
        let mut key = format!("{RESUME_PREFIX}{}-", self.scope.key());
        append_target(&mut key, self.key);
        if let Some(since) = self.since {
            use std::fmt::Write as _;
            let _ = write!(
                key,
                "_{}-{}",
                since.timestamp(),
                since.timestamp_subsec_nanos()
            );
        }
        key
    }

    fn task_names(&self, status: &Value) -> String {
        match self.scope {
            Scope::Global => "All tasks".into(),
            Scope::Task => self.key.to_owned(),
            Scope::Repo => match self.tasks {
                Some(tasks) => join_tasks(tasks.iter().filter_map(text)),
                None => join_tasks(
                    items(&status["runs"])
                        .iter()
                        .filter(|run| run["repo"] == self.key && run["released"] != true)
                        .filter_map(|run| text(&run["task_id"]))
                        .collect::<BTreeSet<_>>(),
                ),
            },
        }
    }
}

fn join_tasks<'a>(tasks: impl IntoIterator<Item = &'a str>) -> String {
    let mut names = String::new();
    for task in tasks {
        if !names.is_empty() {
            names.push_str(", ");
        }
        names.push_str(task);
    }
    names
}

pub(super) fn text(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| !s.is_empty())
}

fn suspensions(status: &Value) -> impl Iterator<Item = Suspension<'_>> {
    let rows = items(&status["dispatch_suspensions"]);
    let legacy = text(&status["dispatch_suspended"])
        .filter(|_| !rows.iter().any(|row| row["scope"] == "global"))
        .map(|reason| Suspension {
            scope: Scope::Global,
            key: "",
            reason: Some(reason),
            since: None,
            failures: None,
            tasks: None,
        });
    legacy
        .into_iter()
        .chain(rows.iter().filter_map(Suspension::from_row))
}

#[derive(PartialEq)]
pub(super) struct Recovery {
    scope: Scope,
    key: String,
    since: Option<DateTime<Utc>>,
    reason: Option<String>,
}

impl Recovery {
    pub(super) fn from_click(status: &Value, control: &str) -> Option<Self> {
        let row = suspensions(status).find(|row| row.button_key() == control)?;
        Some(Self {
            scope: row.scope,
            key: row.key.to_owned(),
            since: row.since,
            reason: row.reason.map(str::to_owned),
        })
    }

    /// A confirmation may have been open while the original pause was cleared.
    pub(super) fn is_current(&self, status: &Value) -> bool {
        suspensions(status).any(|row| {
            row.scope == self.scope
                && row.key == self.key
                && row.since == self.since
                && row.reason == self.reason.as_deref()
        })
    }

    pub(super) fn label(&self) -> &'static str {
        self.scope.resume_label()
    }

    pub(super) fn target(&self) -> String {
        self.scope.target(&self.key)
    }

    pub(super) fn latest(&self, status: &Value) -> Option<Self> {
        let row = suspensions(status).find(|row| row.scope == self.scope && row.key == self.key)?;
        Some(Self {
            scope: self.scope,
            key: self.key.clone(),
            since: row.since,
            reason: row.reason.map(str::to_owned),
        })
    }

    pub(super) fn description(&self) -> String {
        let reason = self.reason.as_deref().unwrap_or("Suspended");
        match self.since {
            Some(at) => format!("{reason} · {}", local_time_tz(at)),
            None => reason.to_owned(),
        }
    }

    pub(super) fn command(&self) -> Command {
        match self.scope {
            Scope::Global => Command::ResumeDispatch,
            scope => Command::ResumeScope {
                scope: scope.key().into(),
                key: self.key.clone(),
            },
        }
    }
}

pub(super) fn has_suspensions(status: &Value) -> bool {
    suspensions(status).next().is_some()
}

pub(super) fn dispatch_state(status: &Value, now: DateTime<Utc>) -> (&'static str, Tone) {
    if !status["config_error"].is_null() {
        return ("Paused", Tone::Warning);
    }
    let mut scoped = false;
    for row in suspensions(status) {
        if row.scope == Scope::Global {
            return ("Paused", Tone::Warning);
        }
        scoped = true;
    }
    if observing_since(status, now).is_some() || status["backend_uncertain"] == true {
        ("Waiting for Tern", Tone::Warning)
    } else if scoped {
        ("Partially paused", Tone::Warning)
    } else {
        ("Enabled", Tone::Success)
    }
}

pub(super) fn dispatch_suspensions(
    status: &Value,
    now: DateTime<Utc>,
    interactive: bool,
) -> Option<ui::Card<()>> {
    let mut rows = suspensions(status).peekable();
    rows.peek()?;
    let mut card = layout::card("Dispatch suspensions", Icon::Warn)
        .key("dispatch-suspensions")
        .child(
            ui::text("Resolve the underlying issue before resuming dispatch.").tone(Tone::Muted),
        );
    for row in rows {
        let mut details = ui::kv()
            .item("Scope", row.scope.label())
            .item("Reason", row.reason.unwrap_or(super::EMPTY));
        if row.scope != Scope::Global {
            details = details.item("Key", row.key);
        }
        let tasks = row.task_names(status);
        if !tasks.is_empty() {
            details = details.item("Paused tasks", tasks);
        }
        if let Some(failures) = row.failures {
            details = details.item("Failures", failures.to_string());
        }
        let key = row.button_key();
        card = card.child(
            ui::col()
                .key(format!("suspension-{key}"))
                .gap("sm")
                .child(details)
                .children(row.since.map(|at| when("Suspended since", at, now)))
                .children(interactive.then(|| {
                    layout::toolbar().child(
                        ui::button(row.scope.resume_label())
                            .key(key)
                            .icon(Icon::Play)
                            .on_click(()),
                    )
                })),
        );
    }
    Some(card)
}

pub(super) fn task_config_errors(status: &Value) -> Option<ui::Card<()>> {
    task_config_error_card(
        status["task_config_errors"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(task, error)| Some((task.as_str(), text(error)?))),
    )
}

pub(super) fn task_config_error_card<'a>(
    errors: impl Iterator<Item = (&'a str, &'a str)>,
) -> Option<ui::Card<()>> {
    let mut errors = errors.peekable();
    errors.peek()?;
    let mut details = ui::kv();
    for (task, error) in errors {
        details = details.item(task, error);
    }
    Some(
        layout::card("Tasks excluded by configuration errors", Icon::Warn)
            .key("task-config-errors")
            .child(details),
    )
}

pub(super) fn task_dispatch_notice(status: &Value, task: &str, repo: &str) -> Option<ui::Col<()>> {
    let mut rows = suspensions(status)
        .filter(|row| match row.scope {
            Scope::Global => true,
            Scope::Task => row.key == task,
            Scope::Repo => row.key == repo,
        })
        .peekable();
    rows.peek()?;
    Some(ui::col().gap("sm").children(rows.map(|row| {
        ui::text(format!(
            "Dispatch paused · {}: {}",
            row.scope.target(row.key),
            row.reason.unwrap_or(super::EMPTY),
        ))
        .tone(Tone::Warning)
    })))
}

pub(super) fn failure_label(kind: &Value) -> Option<&'static str> {
    Some(match kind.as_str()? {
        "environment_unavailable" => "Notification environment unavailable",
        "missing_executable" => "Notification command not found",
        "permission_denied" => "Permission denied",
        "spawn_failed" => "Could not start notification command",
        "timeout" => "Notification command timed out",
        "nonzero_exit" => "Notification command failed",
        _ => "Unclassified delivery error",
    })
}

pub(super) fn notifications(
    status: &Value,
    now: DateTime<Utc>,
    interactive: bool,
) -> Option<ui::Card<()>> {
    if status.is_null() {
        return None;
    }
    let outbox = &status["outbox"];
    let next = timestamp(&outbox["next_retry_at"]);
    let success = timestamp(&outbox["last_success_at"]);
    let failure = timestamp(&outbox["last_failure_at"]);
    let kind = failure_label(&outbox["last_failure_kind"]);
    let mut counts = [
        ("pending", "pending", Tone::Neutral),
        ("retrying", "retrying", Tone::Warning),
        ("failed", "failed (last 24h)", Tone::Error),
    ]
    .into_iter()
    .filter_map(|(key, label, tone)| {
        let count = outbox[key].as_u64().filter(|count| *count > 0)?;
        Some(ui::badge(format!("{count} {label}")).tone(tone))
    })
    .peekable();
    let has_counts = counts.peek().is_some();
    let has_health =
        has_counts || next.is_some() || success.is_some() || failure.is_some() || kind.is_some();
    if !interactive && !has_health {
        return None;
    }
    let mut card = layout::card("Notification delivery", Icon::Bell).key("notification-delivery");
    if !has_health {
        card = card.meta("No delivery activity recorded");
    }
    if has_counts {
        card = card.child(layout::toolbar().children(counts));
    }
    if let Some(at) = next {
        card = card.child(when("Next retry", at, now).tone(Tone::Muted));
    }
    if let Some(at) = success {
        card = card.child(when("Last success", at, now).tone(Tone::Muted));
    }
    if failure.is_some() || kind.is_some() {
        let label = kind.map_or_else(
            || "Last failure".to_owned(),
            |kind| format!("Last failure · {kind}"),
        );
        let entry = match failure {
            Some(at) => when(&label, at, now),
            None => ui::text(label),
        };
        card = card.child(entry.tone(if failure > success || success.is_none() {
            Tone::Warning
        } else {
            Tone::Muted
        }));
    }
    if interactive {
        card = card.end(
            layout::toolbar().child(
                ui::button("Test notification")
                    .key(TEST_NOTIFICATION)
                    .icon(Icon::Bell)
                    .title("Send one sample notification from the daemon")
                    .on_click(()),
            ),
        );
    }
    Some(card)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tern_sdk::View;

    #[test]
    fn observation_gate_is_quiet_for_brief_refreshes_and_preserves_last_observation() {
        let now = "2026-12-13T12:00:00Z".parse().unwrap();
        let mut value = json!({
            "observing_since":"2026-12-13T11:59:56Z",
            "last_observed_at":"2026-12-13T11:58:00Z",
            "runs":[{"waiting":[{"kind":"observing"},{"kind":"task_lock"}]}]
        });
        assert!(observation(&value, now).is_none());
        assert_eq!(dispatch_state(&value, now).0, "Enabled");
        hide_brief_observation(&mut value, now);
        assert!(observation(&value, now + TimeDelta::seconds(2)).is_none());
        assert_eq!(value["runs"][0]["waiting"], json!([{"kind":"task_lock"}]));
        value["observing_since"] = json!("2026-12-13T11:59:55Z");
        assert_eq!(dispatch_state(&value, now).0, "Waiting for Tern");
        let text = View::new()
            .main(observation(&value, now).unwrap())
            .plain(160);
        for label in [
            "Tern observation pending",
            "Scheduled occurrences still queue.",
            "Last observation:",
            "2m ago",
        ] {
            assert!(text.contains(label), "{label}: {text}");
        }
        value["observing_since"] = Value::Null;
        assert!(observation(&value, now).is_none());
    }

    #[test]
    fn repo_recovery_keeps_the_exact_key_and_rejects_a_new_suspension() {
        let key = "/work/acme.io/顧客 repo";
        let mut status = json!({"dispatch_suspensions":[{
            "scope":"repo", "key":key, "reason":"Launch handshake failed",
            "since":"2026-12-13T11:55:00Z", "failures":3, "tasks":["idle-task"]
        }]});
        let since = timestamp(&status["dispatch_suspensions"][0]["since"]).unwrap();
        let now = since + TimeDelta::minutes(5);
        let button = suspensions(&status).next().unwrap().button_key();
        let recovery = Recovery::from_click(&status, &button).unwrap();
        assert!(recovery.is_current(&status));
        let text = View::new()
            .main(dispatch_suspensions(&status, now, true).unwrap())
            .plain(160);
        assert!(text.contains(key) && text.contains("idle-task") && text.contains("5m ago"));
        assert_eq!(dispatch_state(&status, now).0, "Partially paused");
        status["dispatch_suspensions"][0]["since"] = json!("2026-12-13T11:56:00Z");
        assert!(Recovery::from_click(&status, &button).is_none());
        assert!(!recovery.is_current(&status));
        assert!(
            matches!(recovery.command(), Command::ResumeScope {scope, key: target} if scope == "repo" && target == key)
        );
    }
}
