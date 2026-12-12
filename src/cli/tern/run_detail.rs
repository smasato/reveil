//! A run's outcome, recovery context and audit history.

use super::{
    EMPTY, field, items, local_time, needs_action, run_field, run_tone, status_label, timestamp,
};
use serde_json::Value;
use std::borrow::Cow;
use std::time::Duration;
use tern_sdk::View;
use tern_sdk::ui::{self, Span, Text, Tone, TreeItem};

const RUN_DETAILS: &[(&str, &str)] = &[
    ("scheduled_at", "Scheduled"),
    ("started_at", "Started"),
    ("finished_at", "Finished"),
    ("deadline", "Deadline"),
    ("repo", "Repository"),
    ("branch", "Branch"),
    ("worktree", "Worktree"),
];
const EXECUTION_DETAILS: &[(&str, &str)] = &[
    ("created_at", "Created"),
    ("first_started_at", "First started"),
    ("updated_at", "Last updated"),
    ("segment", "Execution segment"),
    ("timeout_secs", "Timeout"),
    ("cleanup", "Worktree cleanup"),
    ("awaiting_stop", "Waiting for agent to stop"),
    ("interrupt_sent", "Interrupt sent"),
    ("prompt_submitted", "Prompt submitted"),
    ("saw_activity", "Agent activity observed"),
    ("tab_closed", "Tern tab closed"),
    ("result_path", "Result file"),
];
const TARGET_DETAILS: &[(&str, &str)] = &[
    ("window", "Tern window"),
    ("session", "Tern session"),
    ("launch_id", "Launch ID"),
    ("launch_dir", "Launch directory"),
];
const SESSION_DETAILS: &[(&str, &str)] = &[
    ("source", "Agent session source"),
    ("agent", "Agent"),
    ("kind", "Agent session reference type"),
    ("value", "Agent session reference"),
];
const EVENT_DETAILS: &[(&str, &str)] = &[
    ("summary", "Summary"),
    ("id", "Run ID"),
    ("task_id", "Task"),
    ("manual", "Manual run"),
    ("rescheduled", "Rescheduled"),
    ("report_stamp", "Report fingerprint"),
    ("preflight_key", "Preflight key"),
];
const OVERRIDE_DETAILS: &[(&str, &str)] = &[
    ("due_at", "Rescheduled for"),
    ("source_run", "Requested by run"),
    ("reason", "Reason"),
    ("created_at", "Requested at"),
];

fn nonblank(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.trim().is_empty())
}

fn artifacts(run: &Value) -> impl Iterator<Item = &str> {
    items(&run["artifacts"]).iter().filter_map(nonblank)
}

fn artifact_text(artifact: &str) -> Text {
    if artifact.split_once("://").is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
    }) {
        Span::new(artifact).href(artifact).into()
    } else {
        artifact.into()
    }
}

fn facts<'a>(
    record: &'a Value,
    labels: &'static [(&'static str, &'static str)],
) -> impl Iterator<Item = (&'static str, Cow<'a, str>)> {
    labels.iter().filter_map(move |&(key, label)| {
        let value = &record[key];
        let display = match value {
            Value::String(text) if !text.trim().is_empty() => {
                if key.ends_with("_at") || key == "deadline" {
                    Cow::Owned(run_field(record, key))
                } else if key == "cleanup" && text == "pending" {
                    Cow::Borrowed("Pending")
                } else {
                    Cow::Borrowed(text.as_str())
                }
            }
            Value::Bool(value) => Cow::Borrowed(if *value { "Yes" } else { "No" }),
            Value::Number(value) if key == "timeout_secs" => Cow::Owned(
                humantime::format_duration(Duration::from_secs(value.as_u64()?)).to_string(),
            ),
            Value::Number(value) => Cow::Owned(value.to_string()),
            _ => return None,
        };
        Some((label, display))
    })
}

fn execution_details(run: &Value) -> ui::Kv<()> {
    let trigger = if run["manual"] == true {
        "Manual"
    } else if run["rescheduled"] == true {
        "Rescheduled"
    } else {
        "Regular schedule"
    };
    facts(run, EXECUTION_DETAILS)
        .chain(facts(&run["target"], TARGET_DETAILS))
        .chain(facts(&run["native_session"], SESSION_DETAILS))
        .fold(ui::kv().item("Trigger", trigger), |kv, (label, value)| {
            kv.item(label, value.into_owned())
        })
}

fn event_item(index: usize, event: &Value) -> TreeItem {
    let time = timestamp(&event["at"])
        .map(local_time)
        .unwrap_or_else(|| field(event, "at"));
    let reason = nonblank(&event["reason"]).unwrap_or("Run event");
    let reason = reason.strip_prefix("next_run ignored: ").map_or_else(
        || Cow::Borrowed(reason),
        |why| Cow::Owned(format!("Next run request ignored: {why}")),
    );
    let mut label = format!("{time} · {reason}");
    if let Some(status) = nonblank(&event["status"]) {
        label.push_str(" · ");
        label.push_str(&status_label(status));
    }
    let snapshot = &event["run"];
    facts(snapshot, EVENT_DETAILS)
        .chain(facts(snapshot, RUN_DETAILS))
        .chain(facts(snapshot, EXECUTION_DETAILS))
        .chain(facts(&snapshot["target"], TARGET_DETAILS))
        .chain(facts(&snapshot["native_session"], SESSION_DETAILS))
        .chain((snapshot["released"] == true).then_some(("Task lock", Cow::Borrowed("Released"))))
        .chain(facts(&event["data"]["override"], OVERRIDE_DETAILS))
        .chain(artifacts(snapshot).map(|url| ("Artifact", Cow::Borrowed(url))))
        .enumerate()
        .fold(
            TreeItem::new(index.to_string(), label),
            |node, (i, (label, value))| {
                node.child(TreeItem::new(
                    format!("{index}.{i}"),
                    format!("{label}: {value}"),
                ))
            },
        )
}

fn outcome(run: &Value) -> ui::Card<()> {
    let status = nonblank(&run["status"]).unwrap_or(EMPTY);
    let card = ui::card().head(field(run, "task_id"));
    let status_badge = ui::badge(status_label(status)).tone(run_tone(status));
    let mut card = if run["released"] == true {
        card.end(
            ui::row()
                .gap("sm")
                .wrap(true)
                .child(status_badge)
                .child(ui::badge("Released").tone(Tone::Neutral)),
        )
    } else {
        card.end(status_badge)
    };
    if let Some(summary) = nonblank(&run["summary"]) {
        card = card.child(ui::text(summary));
    }
    let notice = if run["awaiting_stop"] == true {
        Some("Waiting for the agent to stop. The task cannot run again until it stops.")
    } else if !needs_action(run) {
        None
    } else if status == "attention" && run["finished_at"].is_null() && run["tab_closed"] != true {
        Some("Needs action: Respond in the run's Tern tab to continue.")
    } else {
        Some("Needs action: This run blocks the task. Review the run before unblocking it.")
    };
    if let Some(notice) = notice {
        card = card.child(ui::text(notice).tone(Tone::Warning));
    }
    card
}

pub(super) fn page(page: ui::Col<()>, value: &Value) -> View {
    let run = &value["run"];
    let mut page = page.child(outcome(run));
    let mut artifacts = artifacts(run).peekable();
    if artifacts.peek().is_some() {
        let card = artifacts.fold(ui::card().head("Artifacts"), |card, artifact| {
            card.child(ui::text(artifact_text(artifact)))
        });
        page = page.child(card);
    }

    let mut info = ui::kv().item("Run ID", field(run, "id"));
    for &(key, label) in RUN_DETAILS {
        info = info.item(label, run_field(run, key));
    }
    page = page.child(ui::card().head("Run details").child(info));
    let events = items(&value["events"]);
    if !events.is_empty() {
        let tree = ui::tree().nodes(
            events
                .iter()
                .enumerate()
                .map(|(index, event)| event_item(index, event))
                .collect::<Vec<_>>(),
        );
        page = page.child(
            ui::card()
                .head("Events")
                .meta(events.len().to_string())
                .collapsible(true)
                .child(tree),
        );
    }
    View::new().main(
        page.child(
            ui::card()
                .head("Execution details")
                .collapsible(true)
                .collapsed(true)
                .child(execution_details(run)),
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn render(run: Value) -> String {
        page(ui::col(), &json!({"run": run})).plain(180)
    }

    #[test]
    fn only_a_true_release_flag_marks_a_run_released() {
        let id = "report-20300407T090312Z-77381a8cd65e4c63bb0a87463483caef";
        let mut value = json!({"run": {"id": id, "task_id": "report", "status": "timed_out"}});
        let text = page(ui::col(), &value).plain(180);
        assert!(text.contains("[Timed out]"));
        assert!(text.contains(id));
        assert!(!text.contains("[Released]"));
        assert!(text.contains("Needs action: This run blocks the task"));

        for unreleased in [json!(false), json!("true")] {
            value["run"]["released"] = unreleased;
            assert!(!page(ui::col(), &value).plain(180).contains("[Released]"));
        }
        value["run"]["released"] = json!(true);
        let text = page(ui::col(), &value).plain(180);
        assert!(text.contains("[Released]"));
        assert!(!text.contains("Needs action:"));
    }

    #[test]
    fn live_attention_and_a_pending_stop_explain_different_next_steps() {
        let waiting_for_input = render(json!({"status": "attention", "finished_at": null}));
        assert!(waiting_for_input.contains("Respond in the run's Tern tab"));

        let stopping = render(json!({"status": "interrupted", "awaiting_stop": true}));
        assert!(stopping.contains("Waiting for the agent to stop"));
        assert!(!stopping.contains("Needs action:"));
    }

    #[test]
    fn result_and_artifacts_precede_diagnostics_and_audit_dates_use_detail_precision() {
        let at = timestamp(&json!("2030-04-07T09:03:12Z")).unwrap();
        let due = timestamp(&json!("2030-04-07T12:37:25Z")).unwrap();
        let value = json!({
            "run": {
                "task_id": "report",
                "status": "no_changes",
                "summary": "CI is still running",
                "artifacts": ["https://example.test/actions/1"],
            },
            "events": [
                {"at": at, "reason": "result saved", "status": "no_changes"},
                {"at": at, "reason": "next run rescheduled", "data": {"override": {"due_at": due}}},
                {"at": at, "reason": "next_run ignored: disabled"},
            ],
        });
        let text = page(ui::col(), &value).plain(180);

        let summary = text.find("CI is still running").unwrap();
        let artifact = text.find("https://example.test/actions/1").unwrap();
        let diagnostics = text.find("Run details").unwrap();
        assert!(summary < artifact && artifact < diagnostics);
        assert!(text.contains(&format!("{} · result saved · No changes", local_time(at))));
        assert!(text.contains(&format!("Rescheduled for: {}", local_time(due))));
        assert!(text.contains("Next run request ignored: disabled"));
    }
}
