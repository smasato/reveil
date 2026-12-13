//! A run's outcome, recovery context and audit history.

use super::{
    EMPTY, attention::Category, field, items, local_time, run_field, run_tone, status_label,
    timestamp,
};
use crate::{
    cli,
    model::{NativeSession, RunTrigger, TernTarget},
    paths::Paths,
    store::RunEvent,
    tern::Tern,
};
use eyre::{Result, bail};
use serde::Deserialize;
use serde_json::Value;
use std::borrow::Cow;
use std::time::Duration;
use tern_sdk::View;
use tern_sdk::ui::{self, Span, Text, Tone, TreeItem};

/// Key of the button that shows the run's Tern tab; the dashboard answers
/// its click, and the `o` key, with [`open_tab`].
const OPEN_TAB: &str = "open-tab";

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
    (
        "auto_clear_candidate",
        "Auto-release candidate after a verified merge",
    ),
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

fn execution_details(run: &Value, events: &[Value]) -> ui::Kv<()> {
    let trigger = events
        .iter()
        .find_map(RunEvent::trigger_from_snapshot)
        .unwrap_or_else(|| {
            RunTrigger::from_run_flags(run["manual"] == true, run["rescheduled"] == true)
        });
    let label = match trigger {
        RunTrigger::Regular => "Regular schedule",
        RunTrigger::Manual => "Manual",
        RunTrigger::Rescheduled => "Rescheduled",
        RunTrigger::PulledForward => "Pulled forward",
        RunTrigger::FollowUp => "Follow-up check",
    };
    facts(run, EXECUTION_DETAILS)
        .chain(facts(&run["target"], TARGET_DETAILS))
        .chain(facts(&run["native_session"], SESSION_DETAILS))
        .fold(ui::kv().item("Trigger", label), |kv, (label, value)| {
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

/// Whether the run still has a tab to show.
pub(super) fn has_tab(run: &Value) -> bool {
    run["target"].is_object() && run["tab_closed"] != true
}

/// What the run waits for, when it waits for a human or for a merge.
fn notice(run: &Value) -> Option<ui::TextNode<()>> {
    if run["awaiting_stop"] == true {
        return Some(
            ui::text("Waiting for the agent to stop. The task cannot run again until it stops.")
                .tone(Tone::Warning),
        );
    }
    let category = Category::of(run)?;
    let next = match category {
        // The badge already says it.
        Category::Released => return None,
        Category::WaitingForMerge => "",
        Category::NeedsReply if run["tab_closed"] != true => {
            " Respond in the run's Tern tab to continue."
        }
        _ => " Review the run before unblocking it.",
    };
    Some(ui::text(format!("{}: {}{next}", category.label(), category.hint())).tone(category.tone()))
}

fn outcome(run: &Value, interactive: bool) -> ui::Card<()> {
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
    if let Some(notice) = notice(run) {
        card = card.child(notice);
    }
    if interactive && has_tab(run) {
        card = card.child(
            ui::row().child(
                ui::button("Open Tern tab")
                    .key(OPEN_TAB)
                    .keys(["o"])
                    .on_click(()),
            ),
        );
    }
    card
}

/// The tab and conversation Tern has to hold before the run's tab is shown.
fn tab(run: &Value) -> Result<(TernTarget, Option<NativeSession>)> {
    if !has_tab(run) {
        bail!("the run has no open Tern tab");
    }
    Ok((
        TernTarget::deserialize(&run["target"])?,
        Option::deserialize(&run["native_session"])?,
    ))
}

async fn focus_tab(paths: &Paths, run: &Value) -> Result<()> {
    // The page may be older than a resume that moved the run to a new tab.
    let shown = cli::load_run(&field(run, "id"), paths).await?;
    let (target, session) = tab(&shown["run"])?;
    Tern::new(&target.session, &paths.runs_dir)?
        .focus(&target, session.as_ref())
        .await
}

/// Show the run's Tern tab in its window, and say how that went.
pub(super) async fn open_tab(paths: &Paths, run: &Value) -> (Tone, String) {
    match focus_tab(paths, run).await {
        Ok(()) => (
            Tone::Success,
            format!("Opened the Tern tab of {}", field(run, "task_id")),
        ),
        Err(error) => (Tone::Error, format!("Cannot open the Tern tab: {error:#}")),
    }
}

/// The run as `reveil show` prints it: nothing in it answers a click.
pub(super) fn view(value: &Value) -> View {
    render(ui::col(), value, false)
}

/// The run inside the dashboard.
pub(super) fn page(page: ui::Col<()>, value: &Value) -> View {
    render(page, value, true)
}

fn render(page: ui::Col<()>, value: &Value, interactive: bool) -> View {
    let run = &value["run"];
    let mut page = page.child(outcome(run, interactive));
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
                .child(execution_details(run, events)),
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{model::RunRecord, store::Store};
    use serde_json::json;

    const BUTTON: &str = "[Open Tern tab]";

    fn render(run: Value) -> String {
        page(ui::col(), &json!({"run": run})).plain(180)
    }

    fn target() -> Value {
        json!({
            "window": "",
            "session": "reveil",
            "launch_id": "01j",
            "launch_dir": "/runs/r1/launches/01j",
        })
    }

    #[test]
    fn only_a_true_release_flag_marks_a_run_released() {
        let id = "report-20300407T090312Z-77381a8cd65e4c63bb0a87463483caef";
        let mut value = json!({"run": {"id": id, "task_id": "report", "status": "timed_out"}});
        let text = page(ui::col(), &value).plain(180);
        assert!(text.contains("[Timed out]"));
        assert!(text.contains(id));
        assert!(!text.contains("[Released]"));
        assert!(text.contains("Needs recovery: The run did not finish cleanly"));
        assert!(text.contains("Review the run before unblocking it"));

        for unreleased in [json!(false), json!("true")] {
            value["run"]["released"] = unreleased;
            assert!(!page(ui::col(), &value).plain(180).contains("[Released]"));
        }
        value["run"]["released"] = json!(true);
        let text = page(ui::col(), &value).plain(180);
        assert!(text.contains("[Released]"));
        assert!(!text.contains("Needs recovery:"));
        assert!(!text.contains("unblocking"));
    }

    #[test]
    fn live_attention_and_a_pending_stop_explain_different_next_steps() {
        let waiting_for_input = render(json!({"status": "attention", "finished_at": null}));
        assert!(waiting_for_input.contains("Needs reply:"));
        assert!(waiting_for_input.contains("Respond in the run's Tern tab"));

        let stopping = render(json!({"status": "interrupted", "awaiting_stop": true}));
        assert!(stopping.contains("Waiting for the agent to stop"));
        assert!(!stopping.contains("Needs recovery:"));
    }

    #[test]
    fn a_merge_wait_asks_for_nothing_and_an_unconfirmed_one_says_so() {
        let mut run = json!({
            "status": "attention",
            "finished_at": "2030-04-07T09:03:12Z",
            "artifacts": ["https://github.com/acme/app/pull/12"],
            "auto_clear_candidate": true,
        });
        let waiting = render(run.clone());
        assert!(waiting.contains("Waiting for merge: PR state unverified here."));
        assert!(waiting.contains("verifying a qualifying merge"));
        assert!(!waiting.contains("Respond in the run's Tern tab"));
        assert!(!waiting.contains("unblocking"));

        run["auto_clear_candidate"] = json!(false);
        let reply = render(run.clone());
        assert!(reply.contains("Needs reply:"));
        assert!(reply.contains("Respond in the run's Tern tab"));

        // Nothing is left to answer in.
        run["tab_closed"] = json!(true);
        let closed = render(run.clone());
        assert!(closed.contains("Needs reply:"));
        assert!(closed.contains("Review the run before unblocking it"));
        assert!(!closed.contains("Respond in the run's Tern tab"));

        let run = run.as_object_mut().unwrap();
        run.remove("auto_clear_candidate");
        run.remove("tab_closed");
        let unknown = render(Value::Object(run.clone()));
        assert!(unknown.contains("Unclassified:"));
        assert!(unknown.contains("only a running daemon can tell which"));
        assert!(!unknown.contains("Respond in the run's Tern tab"));
    }

    #[test]
    fn the_tab_button_needs_an_open_tab_and_a_surface_that_listens() {
        let mut value = json!({"run": {"status": "working", "target": target()}});
        assert!(has_tab(&value["run"]));
        assert!(page(ui::col(), &value).plain(180).contains(BUTTON));
        assert!(!view(&value).plain(180).contains(BUTTON));

        value["run"]["tab_closed"] = json!(true);
        assert!(!has_tab(&value["run"]));
        assert!(!page(ui::col(), &value).plain(180).contains(BUTTON));

        // Queued: no tab exists yet.
        let queued = json!({"run": {"status": "queued", "target": null}});
        assert!(!has_tab(&queued["run"]));
        assert!(!page(ui::col(), &queued).plain(180).contains(BUTTON));
    }

    #[test]
    fn only_a_recorded_open_tab_and_a_readable_conversation_reach_tern() {
        let mut run = json!({"target": target(), "native_session": null});
        let (found, session) = tab(&run).unwrap();
        assert_eq!(found.session, "reveil");
        assert_eq!(found.launch_id, "01j");
        assert_eq!(
            found.launch_dir,
            std::path::Path::new("/runs/r1/launches/01j")
        );
        assert_eq!(session, None);

        run["native_session"] = json!({
            "source": "reveil:omp",
            "agent": "omp",
            "kind": "path",
            "value": "/runs/r1/sessions/a.jsonl",
        });
        let (_, session) = tab(&run).unwrap();
        assert_eq!(session.unwrap().value, "/runs/r1/sessions/a.jsonl");

        // An unreadable conversation must not turn into "any conversation".
        run["native_session"] = json!({"agent": "omp"});
        assert!(tab(&run).is_err());
        run["native_session"] = json!(null);

        run["tab_closed"] = json!(true);
        let closed = tab(&run).unwrap_err().to_string();
        assert!(closed.contains("no open Tern tab"), "{closed}");
        run["tab_closed"] = json!(false);
        run["target"] = json!({"session": "reveil"});
        assert!(tab(&run).is_err());
        run["target"] = json!(null);
        assert!(tab(&run).is_err());
    }

    #[tokio::test]
    async fn a_page_older_than_the_tabs_close_opens_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths {
            config: dir.path().join("config.toml"),
            state_dir: dir.path().to_path_buf(),
            socket: dir.path().join("daemon.sock"),
            database: dir.path().join("state.sqlite3"),
            runs_dir: dir.path().join("runs"),
        };
        // The page still shows the tab the run had when it was loaded.
        let shown = json!({"id": "r1", "task_id": "report", "target": target()});
        assert!(has_tab(&shown));

        let (tone, message) = open_tab(&paths, &shown).await;
        assert_eq!(tone, Tone::Error);
        assert!(
            message.starts_with("Cannot open the Tern tab: "),
            "{message}"
        );

        let closed: RunRecord = serde_json::from_value(json!({
            "id": "r1",
            "task_id": "report",
            "scheduled_at": "2030-04-07T09:00:00Z",
            "created_at": "2030-04-07T09:00:00Z",
            "updated_at": "2030-04-07T09:03:12Z",
            "status": "interrupted",
            "repo": "/repo",
            "timeout_secs": 60,
            "branch": "",
            "result_path": "/runs/r1/result.json",
            "target": target(),
            "artifacts": [],
            "released": false,
            "prompt_submitted": true,
            "saw_activity": true,
            "tab_closed": true,
            "segment": 0,
            "awaiting_stop": false,
            "interrupt_sent": false,
            "manual": false,
        }))
        .unwrap();
        Store::open(&paths.database)
            .unwrap()
            .save(&closed, "owned target no longer available")
            .unwrap();

        let (tone, message) = open_tab(&paths, &shown).await;
        assert_eq!(tone, Tone::Error);
        assert!(message.contains("no open Tern tab"), "{message}");
    }

    #[test]
    fn trigger_uses_queue_events_instead_of_the_latest_state() {
        let old_pull = "run pulled forward for usage: provider/7d has 58% left and resets at 2030-04-07 10:00:00 UTC";
        let cases = [
            (
                json!({"version": 1, "kind": "usage_pulled_forward", "reason": "surplus"}),
                false,
                false,
                "Pulled forward",
            ),
            (
                json!({"version": 1, "kind": "follow_up_queued", "reason": "CI results"}),
                false,
                false,
                "Follow-up check",
            ),
            (json!({"reason": old_pull}), false, false, "Pulled forward"),
            (
                json!({"version": 1, "kind": "state", "reason": old_pull}),
                false,
                false,
                "Regular schedule",
            ),
            (
                json!({"version": 2, "kind": "usage_pulled_forward", "reason": old_pull}),
                false,
                false,
                "Regular schedule",
            ),
            (json!({"reason": "queued"}), true, false, "Manual"),
            (json!({"reason": "queued"}), false, true, "Rescheduled"),
        ];
        for (event, manual, rescheduled, expected) in cases {
            let text = view(&json!({
                "run": {"manual": manual, "rescheduled": rescheduled, "status": "success"},
                "events": [event, {"version": 1, "kind": "state", "reason": "finished"}],
            }))
            .plain(180);
            assert!(
                text.lines()
                    .any(|line| line.contains("Trigger") && line.contains(expected)),
                "expected {expected:?} in {text}",
            );
        }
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
