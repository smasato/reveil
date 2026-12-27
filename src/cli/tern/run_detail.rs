//! A run's outcome, recovery context and audit history.

mod compare;
mod follow;

use super::{
    EMPTY,
    attention::{self, Category},
    field, format_duration, items, layout, local_time, local_time_tz, resources, run_field,
    run_tone, status_label, timestamp,
};
use crate::{
    cli::{history::show, plural},
    model::{ModelSettings, NativeSession, RunStatus, RunTrigger, TernTarget},
    paths::Paths,
    store::RunEvent,
    tern::Tern,
};
use chrono::{DateTime, Utc};
use eyre::{Result, bail};
use serde::Deserialize;
use serde_json::Value;
use std::{
    borrow::Cow,
    fs,
    io::{Read, Seek, SeekFrom},
    path::PathBuf,
};
use tern_sdk::ui::{self, Icon, Span, Text, Tone, TreeItem};
use tern_sdk::{Event, View};

/// Key of the button that shows the run's Tern tab; the dashboard answers
/// its click, and the `o` key, with [`open_tab`].
const OPEN_TAB: &str = "open-tab";

const SECTION: &str = "run-section";
const OLDER_EVENTS: &str = "run-history-older";
const LATEST_EVENTS: &str = "run-history-latest";
const LOG_SELECT: &str = "run-log-select";
const HISTORY_PAGE: usize = 8;
const LOG_PREVIEW_BYTES: u64 = 32 * 1024;
const LOG_PREVIEW_LINES: usize = 200;

const RUN_DETAILS: &[(&str, &str)] = &[
    ("worker_id", "Machine"),
    ("requested_worker", "Requested machine"),
    ("scheduled_at", "Scheduled"),
    ("started_at", "Started"),
    ("finished_at", "Finished"),
    ("deadline", "Execution deadline"),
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
    ("polled", "Polling"),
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
            Value::Number(value) if key == "timeout_secs" => {
                Cow::Owned(format_duration(value.as_u64()?))
            }
            Value::Number(value) => Cow::Owned(value.to_string()),
            _ => return None,
        };
        Some((label, display))
    })
}

fn trigger_label(run: &Value, trigger: Option<RunTrigger>) -> &'static str {
    trigger_name(trigger.unwrap_or_else(|| {
        RunTrigger::from_run_flags(
            run["manual"] == true,
            run["rescheduled"] == true,
            run["polled"] == true,
        )
    }))
}

fn trigger_name(trigger: RunTrigger) -> &'static str {
    match trigger {
        RunTrigger::Regular => "Regular schedule",
        RunTrigger::Manual => "Manual",
        RunTrigger::Poll => "Polling",
        RunTrigger::Rescheduled => "Rescheduled",
        RunTrigger::PulledForward => "Pulled forward",
        RunTrigger::FollowUp => "Follow-up check",
        RunTrigger::Loop => "Loop",
    }
}

fn run_settings(origin: Option<&Value>, info: ui::Kv<()>) -> ui::Kv<()> {
    let Some(settings) = origin
        .map(|event| &event["settings"])
        .filter(|s| s.is_object())
    else {
        return info;
    };
    let model = super::model_name(settings["model"].as_str());
    let effort = super::detail::effort_label(model, settings["thinking"].as_str());
    info.item("Model (this run)", model)
        .item("Effort (this run)", effort)
}

fn execution_details(run: &Value, info: ui::Kv<()>) -> ui::Kv<()> {
    facts(run, EXECUTION_DETAILS)
        .chain(facts(&run["target"], TARGET_DETAILS))
        .chain(facts(&run["native_session"], SESSION_DETAILS))
        .fold(info, |kv, (label, value)| {
            kv.item(label, value.into_owned())
        })
}

fn stale_memory_note(event: &Value) -> bool {
    event["kind"] == "note" && event["data"]["memory_ignored"] == "stale"
}

/// Why the chain ended at this run. Most of the daemon's reasons already name
/// the loop; a rejected result only says what was wrong with it.
fn loop_stop(event: &Value) -> Option<Cow<'_, str>> {
    let code = event["data"]["loop_stop"].as_str()?;
    Some(match nonblank(&event["reason"]) {
        Some(reason) if code != "invalid_result" && reason.starts_with("Loop ") => {
            Cow::Borrowed(reason)
        }
        Some(reason) => Cow::Owned(format!("Loop stopped: {reason}")),
        None => Cow::Owned(format!("Loop stopped: {}", code.replace('_', " "))),
    })
}

/// A chain of one run has no loop to describe.
fn loop_details(run: &Value, mut info: ui::Kv<()>) -> ui::Kv<()> {
    let state = &run["loop_state"];
    let Some(iteration) = state["iteration"].as_u64() else {
        return info;
    };
    if iteration > 1 || state["limit"] != 1 {
        info = info.item(
            "Loop run",
            format!("{iteration} / {}", field(state, "limit")),
        );
    }
    if let Some(parent) = state["parent_run"].as_str() {
        info = info.item("Previous run", parent.to_owned());
    }
    if let Some(at) = timestamp(&state["not_before"]) {
        info = info.item("Earliest start", local_time(at));
    }
    if let Some(at) = timestamp(&state["window_end"]) {
        info = info.item("Loop window closes", local_time(at));
    }
    info
}

fn event_label(event: &Value) -> String {
    let time = timestamp(&event["at"])
        .map(local_time)
        .unwrap_or_else(|| field(event, "at"));
    let reason = nonblank(&event["reason"]).unwrap_or("Run event");
    let reason = if stale_memory_note(event) {
        let why = reason.strip_prefix("memory ignored: ").unwrap_or(reason);
        Cow::Owned(format!("Task memory protected: {why}"))
    } else if let Some(stop) = loop_stop(event) {
        stop
    } else {
        reason.strip_prefix("next_run ignored: ").map_or_else(
            || Cow::Borrowed(reason),
            |why| Cow::Owned(format!("Next run request ignored: {why}")),
        )
    };
    let mut label = format!("{time} · {reason}");
    if let Some(status) = nonblank(&event["status"]) {
        label.push_str(" · ");
        label.push_str(&status_label(status));
    }
    label
}

fn event_item(index: usize, event: &Value) -> TreeItem {
    let snapshot = &event["run"];
    facts(snapshot, EVENT_DETAILS)
        .chain(facts(snapshot, RUN_DETAILS))
        .chain(facts(snapshot, EXECUTION_DETAILS))
        .chain(facts(&snapshot["target"], TARGET_DETAILS))
        .chain(facts(&snapshot["native_session"], SESSION_DETAILS))
        .chain((snapshot["released"] == true).then_some(("Task lock", Cow::Borrowed("Released"))))
        .chain(facts(&event["data"]["override"], OVERRIDE_DETAILS))
        .chain(
            event["data"]["loop_stop"]
                .as_str()
                .map(|code| ("Loop stop", Cow::Borrowed(code))),
        )
        .chain(artifacts(snapshot).map(|url| ("Artifact", Cow::Borrowed(url))))
        .enumerate()
        .fold(
            TreeItem::new(index.to_string(), event_label(event)),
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
fn notice(run: &Value, interactive: bool) -> Option<ui::TextNode<()>> {
    if run["awaiting_stop"] == true {
        return Some(
            ui::text("Waiting for the agent to stop. The task cannot run again until it stops.")
                .tone(Tone::Warning),
        );
    }
    let category = Category::of(run)?;
    // Only a run on another machine waits for a reply without a tab here.
    let elsewhere = nonblank(&run["worker_id"]).filter(|_| run["target"].is_null());
    if let (Category::NeedsReply, Some(worker)) = (category, elsewhere) {
        return Some(
            ui::text(format!(
                "{}: {} Respond in the run's Tern tab on {worker}.",
                category.label(),
                category.hint()
            ))
            .tone(category.tone()),
        );
    }
    let next = match category {
        // The badge already says it.
        Category::Released => return None,
        Category::WaitingForMerge | Category::ManualReview => "",
        Category::NeedsReply if run["tab_closed"] != true && (!interactive || has_tab(run)) => {
            " Respond in the run's Tern tab to continue."
        }
        _ => " Review the run before unblocking it.",
    };
    Some(ui::text(format!("{}: {}{next}", category.label(), category.hint())).tone(category.tone()))
}

fn live_preflight<'a>(run: &'a Value, status: &'a Value) -> Option<&'a str> {
    nonblank(&run["preflight"]).or_else(|| {
        let id = nonblank(&run["id"])?;
        items(&status["runs"])
            .iter()
            .find(|queued| queued["id"] == id && queued["status"] == "queued")
            .and_then(|queued| nonblank(&queued["preflight"]))
    })
}

fn identity(run: &Value, interactive: bool) -> ui::Card<()> {
    identity_with_status(run, &Value::Null, interactive)
}

fn identity_with_status(run: &Value, daemon_status: &Value, interactive: bool) -> ui::Card<()> {
    let status = nonblank(&run["status"]).unwrap_or(EMPTY);
    let task = field(run, "task_id");
    let card = if interactive {
        let card = layout::card(&task, Icon::Activity).key("run-identity");
        match nonblank(&run["id"]) {
            Some(id) => card.meta(id),
            None => card,
        }
    } else {
        ui::card().head(task)
    };
    let status_badge = ui::badge(status_label(status)).tone(run_tone(status));
    let preflight = resources::preflight_badge(live_preflight(run, daemon_status));
    let released = (run["released"] == true).then(|| ui::badge("Released").tone(Tone::Neutral));
    let open_tab = (interactive && has_tab(run))
        .then(|| button("Open Tern tab", OPEN_TAB, Icon::Tern).keys(["o"]));
    let open_task = nonblank(&run["task_id"])
        .filter(|_| interactive)
        .map(|task| {
            ui::button("Open task")
                .key(format!("jump-task-{task}"))
                .icon(Icon::ListChecks)
                .on_click(())
        });
    if preflight.is_none() && released.is_none() && open_tab.is_none() && open_task.is_none() {
        return card.end(status_badge);
    }
    let controls = if interactive {
        layout::toolbar()
    } else {
        ui::row().gap("sm").wrap(true)
    };
    card.end(
        controls
            .child(status_badge)
            .children(preflight)
            .children(released)
            .children(open_tab)
            .children(open_task),
    )
}

fn approval_card(run: &Value, interactive: bool) -> Option<ui::Card<()>> {
    let approval = attention::approval(run)?;
    let mut card = if interactive {
        layout::card("Tool approval pending", Icon::Lock).key("run-approval")
    } else {
        ui::card().head("Tool approval pending")
    };
    let mut info = ui::kv()
        .item(
            "Tool",
            nonblank(&approval["tool"]).unwrap_or("Not reported"),
        )
        .item(
            "Target",
            nonblank(&approval["target"]).unwrap_or("Not reported"),
        );
    if let Some(at) = timestamp(&approval["requested_at"]) {
        let waiting = (chrono::Utc::now() - at).to_std().unwrap_or_default();
        info = info
            .item("Requested at", local_time_tz(at))
            .item("Waiting for", format_duration(waiting.as_secs()));
    }
    if let Some(count) = approval["pending"].as_u64().filter(|count| *count > 1) {
        card = card.meta("Oldest request shown");
        info = info.item("Pending requests", count.to_string());
    }
    let hint = match (has_tab(run), interactive) {
        (true, true) => "Use Open Tern tab to review the request.",
        (true, false) => "Review the request in the run's Tern tab.",
        (false, _) => "This run has no open Tern tab.",
    };
    Some(card.child(info).child(ui::text(hint).tone(Tone::Muted)))
}

fn outcome(run: &Value, interactive: bool) -> Option<ui::Card<()>> {
    if attention::approval(run).is_some() {
        // The approval card already contains the facts in the short summary.
        return (!interactive).then(|| identity(run, false));
    }
    let summary = nonblank(&run["summary"]);
    let notice = notice(run, interactive);
    let card = if interactive {
        if summary.is_none() && notice.is_none() {
            return None;
        }
        layout::card("Outcome", Icon::Message).key("run-outcome")
    } else {
        identity(run, false)
    };
    Some(card.children(summary.map(ui::text::<()>)).children(notice))
}

fn queue_card(
    run: &Value,
    status: &Value,
    now: DateTime<Utc>,
    interactive: bool,
) -> Option<ui::Card<()>> {
    if run["status"] != "queued" {
        return None;
    }

    let mut card = if interactive {
        layout::card("Waiting to start", Icon::Clock).key("run-queue")
    } else {
        ui::card().head("Waiting to start")
    };
    if let Some(state) = live_preflight(run, status) {
        let label = match state {
            "running" => "Running in preflight slot",
            "passed" => "Preflight passed",
            other => other,
        };
        card = card.child(ui::kv().item("Preflight screening", label));
    }
    let deadline = resources::start_deadline(run);
    if let Some(at) = deadline {
        let reached = now >= at;
        card = card
            .child(
                ui::kv()
                    .item("Start deadline", local_time_tz(at))
                    .item("Time to start", resources::countdown(at, now)),
            )
            .child(
                ui::text(if reached {
                    "If still queued, this run will be skipped before starting the agent."
                } else {
                    "If this run does not start by its start deadline, it is skipped without starting the agent."
                })
                .tone(if reached { Tone::Warning } else { Tone::Muted }),
            );
    }

    let waits = run["waiting"].as_array().or_else(|| {
        let id = nonblank(&run["id"])?;
        items(&status["runs"])
            .iter()
            .find(|queued| queued["id"] == id && queued["status"] == "queued")?["waiting"]
            .as_array()
    });
    if let Some(waits) = waits {
        if waits.is_empty() && deadline.is_none_or(|at| now < at) {
            card = card.child(ui::text("No blocker reported at this refresh.").tone(Tone::Muted));
        } else {
            card = card.children(waits.iter().filter_map(|wait| {
                nonblank(&wait["reason"]).map(|reason| ui::text(reason).tone(Tone::Muted))
            }));
        }
    } else if deadline.is_none() {
        card = card
            .child(ui::text("Waiting for the scheduler to dispatch this run.").tone(Tone::Muted));
    }
    Some(card)
}

fn deadline_countdown(run: &Value, now: DateTime<Utc>) -> Option<String> {
    if !matches!(run["status"].as_str(), Some("starting" | "working")) {
        return None;
    }
    Some(resources::countdown(timestamp(&run["deadline"])?, now))
}

fn pr_check_card(run: &Value) -> Option<ui::Card<()>> {
    let check = &run["pr_check"];
    if !check.is_object() {
        return None;
    }
    let category = Category::of(run)?;
    let mut info = ui::kv()
        .item(
            "Last checked",
            timestamp(&check["checked_at"]).map_or_else(|| "Not recorded".into(), local_time_tz),
        )
        .item(
            "Last successful check",
            timestamp(&check["last_success_at"])
                .map_or_else(|| "Not recorded".into(), local_time_tz),
        );
    if let Some(failures) = check["failures"].as_u64() {
        info = info.item("Consecutive failures", failures.to_string());
    }
    if let Some(reason) = nonblank(&check["reason"]) {
        info = info.item("Reason", reason);
    }
    Some(
        layout::card("PR check health", Icon::Link)
            .key("run-pr-health")
            .end(ui::badge(category.label()).tone(category.tone()))
            .child(info),
    )
}

fn run_status(status: RunStatus) -> &'static str {
    match status {
        RunStatus::Queued => "Queued",
        RunStatus::Starting => "Starting",
        RunStatus::Working => "Working",
        RunStatus::Attention => "Attention",
        RunStatus::Success => "Success",
        RunStatus::NoChanges => "No changes",
        RunStatus::Failed => "Failed",
        RunStatus::TimedOut => "Timed out",
        RunStatus::Interrupted => "Interrupted",
        RunStatus::Unknown => "Unknown",
        RunStatus::Missed => "Missed",
        RunStatus::Skipped => "Skipped",
        RunStatus::Cancelled => "Cancelled",
    }
}

fn status_icon(status: &str) -> Icon {
    match status {
        "starting" | "working" => Icon::Activity,
        "queued" => Icon::Clock,
        "success" | "no_changes" => Icon::Check,
        "timed_out" | "failed" | "interrupted" => Icon::X,
        "attention" | "missed" | "unknown" => Icon::Warn,
        _ => Icon::Info,
    }
}

fn artifact_card(run: &Value, interactive: bool) -> Option<ui::Card<()>> {
    let mut artifacts = artifacts(run).peekable();
    artifacts.peek()?;
    let card = if interactive {
        layout::card("Artifacts", Icon::Link).key("run-artifacts")
    } else {
        ui::card().head("Artifacts")
    };
    Some(artifacts.fold(card, |card, artifact| {
        card.child(ui::text(artifact_text(artifact)))
    }))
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

async fn focus_tab(paths: &Paths, run_id: &str) -> Result<String> {
    // The page may be older than a resume that moved the run to a new tab.
    let shown = show::state(paths, run_id).await?;
    let (target, session) = tab(&shown)?;
    Tern::new(&target.session, &paths.runs_dir)?
        .focus(&target, session.as_ref())
        .await?;
    Ok(field(&shown, "task_id"))
}

/// Show the run's Tern tab in its window, and say how that went.
pub(super) async fn open_tab(paths: &Paths, run_id: &str) -> (Tone, String) {
    match focus_tab(paths, run_id).await {
        Ok(task) => (Tone::Success, format!("Opened the Tern tab of {task}")),
        Err(error) => (Tone::Error, format!("Cannot open the Tern tab: {error:#}")),
    }
}

/// The run as `reveil show` prints it: nothing in it answers a click.
pub(super) fn view(value: &Value) -> View {
    let run = &value["run"];
    let mut page = ui::col()
        .children(outcome(run, false))
        .children(queue_card(run, &Value::Null, Utc::now(), false))
        .children(approval_card(run, false))
        .children(artifact_card(run, false));

    let mut info = ui::kv().item("Run ID", field(run, "id"));
    for &(key, label) in RUN_DETAILS {
        if key != "deadline" || run["status"] != "queued" {
            info = info.item(label, run_field(run, key));
        }
    }
    let events = items(&value["events"]);
    info = loop_details(run, info);
    if let Some(stop) = events.iter().rev().find_map(loop_stop) {
        info = info.item("Loop outcome", stop.into_owned());
    }
    page = page.child(
        ui::card()
            .head("Run details")
            .child(run_settings(events.first(), info)),
    );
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
                .child(execution_details(
                    run,
                    ui::kv().item(
                        "Trigger",
                        trigger_label(run, events.iter().find_map(RunEvent::trigger_from_snapshot)),
                    ),
                )),
        ),
    )
}

struct History {
    page: show::EventPage,
    /// The head when the user opened or refreshed history, not the head of
    /// the older page they may be reading right now.
    head: Option<String>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Section {
    #[default]
    Overview,
    Events,
    Timeline,
    Execution,
    Compare,
}

impl Section {
    const ALL: [Self; 5] = [
        Self::Overview,
        Self::Events,
        Self::Timeline,
        Self::Execution,
        Self::Compare,
    ];

    fn tab(self) -> (&'static str, &'static str) {
        match self {
            Self::Overview => ("overview", "Overview"),
            Self::Events => ("events", "Events"),
            Self::Timeline => ("timeline", "Timeline"),
            Self::Execution => ("execution", "Execution"),
            Self::Compare => ("compare", "Compare"),
        }
    }
}

struct RunLog {
    name: String,
    path: PathBuf,
    bytes: u64,
    preview: String,
    truncated: bool,
}

impl RunLog {
    async fn load(paths: &Paths, id: &str) -> Result<Vec<Self>> {
        let directory = paths.run_dir(id);
        Ok(tokio::task::spawn_blocking(move || {
            let mut logs = fs::read_dir(directory)
                .into_iter()
                .flatten()
                .filter_map(|entry| entry.ok().and_then(Self::read))
                .collect::<Vec<_>>();
            logs.sort_unstable_by(|a, b| a.name.cmp(&b.name));
            logs
        })
        .await?)
    }

    fn read(entry: fs::DirEntry) -> Option<Self> {
        let name = entry.file_name().into_string().ok()?;
        if !name.ends_with(".log") || !entry.file_type().ok()?.is_file() {
            return None;
        }
        let path = entry.path();
        let mut file = fs::File::open(&path).ok()?;
        let bytes = file.metadata().ok()?.len();
        let offset = bytes.saturating_sub(LOG_PREVIEW_BYTES);
        if offset > 0 {
            file.seek(SeekFrom::Start(offset)).ok()?;
        }
        let limit = bytes - offset;
        let mut tail = Vec::with_capacity(limit as usize);
        file.take(limit).read_to_end(&mut tail).ok()?;

        // A final newline terminates the last line; it doesn't add an empty one.
        let start = tail
            .strip_suffix(b"\n")
            .unwrap_or(&tail)
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, byte)| **byte == b'\n')
            .nth(LOG_PREVIEW_LINES - 1)
            .map_or(0, |(index, _)| index + 1);
        Some(Self {
            name,
            path,
            bytes,
            preview: String::from_utf8_lossy(&tail[start..]).into_owned(),
            truncated: offset > 0 || start > 0,
        })
    }
}

pub(super) enum TimelineInput {
    Ignored,
    Changed,
    Read(TimelineRead),
    Reuse(ModelSettings),
}

/// One read against the open run, independent of the live controls.
pub(super) struct TimelineRead {
    id: String,
    cursor: Option<String>,
    kind: ReadKind,
}

enum ReadKind {
    Refresh(Option<Box<follow::Panel>>),
    LatestEvents,
    OlderEvents(String),
    Timeline(Box<follow::Panel>),
    Logs,
    Compare {
        request: Box<compare::Read>,
        refresh_run: bool,
    },
}

pub(super) struct TimelineUpdate {
    id: String,
    after: Option<String>,
    change: Change,
}

struct Snapshot {
    run: show::RunSnapshot,
    logs: Vec<RunLog>,
}

enum Change {
    Refresh(Snapshot, Option<Box<follow::Panel>>),
    LatestEvents(show::EventPage, Option<Snapshot>),
    OlderEvents(show::EventPage),
    Timeline(Box<follow::Panel>),
    Logs(Vec<RunLog>),
    Compare(Box<compare::Loaded>, Option<Snapshot>),
}

impl Snapshot {
    async fn load(paths: &Paths, id: &str, cursor: Option<&str>) -> Result<Self> {
        let run = show::snapshot(paths, id, cursor).await?;
        let logs = RunLog::load(paths, id).await?;
        Ok(Self { run, logs })
    }
}

impl TimelineRead {
    pub(super) async fn load(self, paths: &Paths) -> Result<TimelineUpdate> {
        let Self { id, cursor, kind } = self;
        let change = match kind {
            ReadKind::Refresh(mut follow) => {
                let snapshot = Snapshot::load(paths, &id, cursor.as_deref()).await?;
                if let Some(follow) = &mut follow {
                    follow.refresh(paths, &id).await?;
                }
                Change::Refresh(snapshot, follow)
            }
            ReadKind::LatestEvents => {
                let page = show::event_page(paths, &id, None, HISTORY_PAGE).await?;
                let snapshot = if page.first_cursor != cursor {
                    Some(Snapshot::load(paths, &id, cursor.as_deref()).await?)
                } else {
                    None
                };
                Change::LatestEvents(page, snapshot)
            }
            ReadKind::OlderEvents(before) => Change::OlderEvents(
                show::event_page(paths, &id, Some(&before), HISTORY_PAGE).await?,
            ),
            ReadKind::Timeline(mut follow) => {
                follow.refresh(paths, &id).await?;
                Change::Timeline(follow)
            }
            ReadKind::Logs => Change::Logs(RunLog::load(paths, &id).await?),
            ReadKind::Compare {
                request,
                refresh_run,
            } => {
                let comparison = request.load(paths, &id).await;
                let snapshot = if refresh_run && comparison.has_current() {
                    Some(Snapshot::load(paths, &id, cursor.as_deref()).await?)
                } else {
                    None
                };
                Change::Compare(Box::new(comparison), snapshot)
            }
        };
        Ok(TimelineUpdate {
            id,
            after: cursor,
            change,
        })
    }
}

/// An open run's latest state and an independent, explicitly paged audit view.
#[derive(Default)]
pub(super) struct Timeline {
    section: Section,
    cursor: Option<String>,
    origin: Option<Value>,
    update: Option<Value>,
    history: Option<History>,
    follow: follow::Panel,
    logs: Vec<RunLog>,
    selected_log: Option<String>,
    comparison: compare::Panel,
}

impl Timeline {
    pub(super) fn switch(&mut self, shown: &Value, backwards: bool) -> Result<TimelineInput> {
        let count = Section::ALL.len();
        let step = if backwards { count - 1 } else { 1 };
        let section = Section::ALL[(self.section as usize + step) % count];
        self.select(shown, section)
    }

    fn select(&mut self, shown: &Value, section: Section) -> Result<TimelineInput> {
        if section != Section::Compare {
            self.comparison.invalidate();
        }
        if self.section == section {
            return Ok(TimelineInput::Changed);
        }
        let read = match section {
            Section::Events if self.history.is_none() => ReadKind::LatestEvents,
            Section::Timeline => ReadKind::Timeline(Box::new(self.follow.reader())),
            Section::Execution => ReadKind::Logs,
            Section::Compare => ReadKind::Compare {
                request: Box::new(self.comparison.open()),
                refresh_run: false,
            },
            _ => {
                self.section = section;
                return Ok(TimelineInput::Changed);
            }
        };
        Ok(TimelineInput::Read(self.read(shown, read)?))
    }

    pub(super) async fn open(&mut self, paths: &Paths, id: &str) -> Result<Value> {
        let Snapshot {
            run:
                show::RunSnapshot {
                    run,
                    origin,
                    update,
                    cursor,
                },
            logs,
        } = Snapshot::load(paths, id, None).await?;
        self.adopt_open(Self {
            cursor,
            origin,
            update,
            logs,
            ..Self::default()
        });
        Ok(Value::from_iter([("run", run)]))
    }

    pub(super) fn adopt_open(&mut self, mut loaded: Self) {
        loaded.selected_log = self.selected_log.take();
        loaded.reconcile_log_selection();
        *self = loaded;
    }

    fn read(&self, shown: &Value, kind: ReadKind) -> Result<TimelineRead> {
        Ok(TimelineRead {
            id: run_id(shown)?.to_owned(),
            cursor: self.cursor.clone(),
            kind,
        })
    }

    pub(super) fn refresh_request(&self, shown: &Value) -> Result<TimelineRead> {
        if self.section == Section::Compare {
            return self.read(
                shown,
                ReadKind::Compare {
                    request: Box::new(self.comparison.refresh()),
                    refresh_run: true,
                },
            );
        }
        let follow = (self.section == Section::Timeline).then(|| Box::new(self.follow.reader()));
        self.read(shown, ReadKind::Refresh(follow))
    }

    pub(super) fn apply_read(&mut self, shown: &mut Value, update: TimelineUpdate) {
        // A newer audit read or an open to a different run can win the race.
        if shown["run"]["id"] != update.id.as_str() || self.cursor != update.after {
            return;
        }
        match update.change {
            Change::Refresh(snapshot, follow) => {
                self.apply_snapshot(shown, snapshot);
                if let Some(follow) = follow {
                    self.follow = *follow;
                }
            }
            Change::LatestEvents(page, snapshot) => {
                if let Some(snapshot) = snapshot {
                    self.apply_snapshot(shown, snapshot);
                }
                self.history = Some(History {
                    head: page.first_cursor.clone(),
                    page,
                });
                self.section = Section::Events;
            }
            Change::OlderEvents(page) => {
                self.history
                    .as_mut()
                    .expect("paging previously loaded events")
                    .page = page;
            }
            Change::Timeline(follow) => {
                self.follow = *follow;
                self.section = Section::Timeline;
            }
            Change::Logs(logs) => {
                self.logs = logs;
                self.reconcile_log_selection();
                self.section = Section::Execution;
            }
            Change::Compare(comparison, snapshot) => {
                if self.comparison.apply(*comparison) {
                    if let Some(snapshot) = snapshot {
                        self.apply_snapshot(shown, snapshot);
                    }
                    self.section = Section::Compare;
                }
            }
        }
    }

    fn apply_snapshot(&mut self, shown: &mut Value, snapshot: Snapshot) {
        self.logs = snapshot.logs;
        self.reconcile_log_selection();
        let run = snapshot.run;
        if run.cursor.is_some() {
            self.cursor = run.cursor;
        }
        if run.origin.is_some() {
            self.origin = run.origin;
        }
        if run.update.is_some() {
            self.update = run.update;
        }
        shown["run"] = run.run;
    }

    fn reconcile_log_selection(&mut self) {
        if !self
            .logs
            .iter()
            .any(|log| self.selected_log.as_deref() == Some(log.name.as_str()))
        {
            self.selected_log = self.logs.first().map(|log| log.name.clone());
        }
    }

    pub(super) fn event(&mut self, shown: &Value, event: &Event) -> Result<TimelineInput> {
        if let Event::Select(tab) = event {
            let key = tab.id.rsplit('.').next();
            if self.section == Section::Execution && key == Some(LOG_SELECT) {
                self.selected_log
                    .get_or_insert_with(String::new)
                    .clone_from(&tab.item);
                return Ok(TimelineInput::Changed);
            }
            if key == Some(SECTION)
                && let Some(section) = Section::ALL.into_iter().find(|s| s.tab().0 == tab.item)
            {
                return self.select(shown, section);
            }
        }

        if self.section == Section::Compare {
            return Ok(match self.comparison.event(event) {
                Some(compare::Input::Read(read)) => TimelineInput::Read(self.read(
                    shown,
                    ReadKind::Compare {
                        request: Box::new(read),
                        refresh_run: false,
                    },
                )?),
                Some(compare::Input::Reuse(settings)) => TimelineInput::Reuse(settings),
                None => TimelineInput::Ignored,
            });
        }

        let Event::Action(action) = event else {
            return Ok(TimelineInput::Ignored);
        };
        if self.section != Section::Events || action.act != "click" {
            return Ok(TimelineInput::Ignored);
        }
        let kind = match action.id.rsplit('.').next().unwrap_or_default() {
            LATEST_EVENTS => ReadKind::LatestEvents,
            OLDER_EVENTS => {
                let Some(before) = self
                    .history
                    .as_ref()
                    .and_then(|history| history.page.next_cursor.clone())
                else {
                    return Ok(TimelineInput::Ignored);
                };
                ReadKind::OlderEvents(before)
            }
            _ => return Ok(TimelineInput::Ignored),
        };
        Ok(TimelineInput::Read(self.read(shown, kind)?))
    }

    pub(super) fn page(&self, header: ui::Col<()>, shown: &Value, status: &Value) -> View {
        let run = &shown["run"];
        let now = Utc::now();
        let page = ui::col()
            .gap("md")
            .child(identity_with_status(run, status, true))
            .child(layout::modes(
                SECTION,
                "Run sections",
                self.section.tab().0,
                Section::ALL.map(Section::tab),
            ));
        let page = match self.section {
            Section::Overview => page
                .children(queue_card(run, status, now, true))
                .children(approval_card(run, true))
                .children(outcome(run, true))
                .children(pr_check_card(run))
                .children(artifact_card(run, true))
                .child(self.details(run, now)),
            Section::Events => page.child(self.activity()),
            Section::Timeline => page.child(
                self.follow
                    .view(run["id"].as_str().unwrap_or_default(), status),
            ),
            Section::Execution => page
                .child(
                    layout::card("Execution details", Icon::Gear)
                        .key("run-execution")
                        .meta("Local time")
                        .child(execution_details(run, ui::kv())),
                )
                .child(self.log_card()),
            Section::Compare => page.child(self.comparison.view(!status.is_null())),
        };
        layout::screen(header, page)
    }

    fn log_card(&self) -> ui::Card<()> {
        let card = layout::card("Run logs", Icon::Terminal).key("run-logs");
        let Some(log) = self
            .logs
            .iter()
            .find(|log| self.selected_log.as_deref() == Some(log.name.as_str()))
            .or_else(|| self.logs.first())
        else {
            return card.child(layout::empty(
                "No log files for this run",
                Icon::Terminal,
                "Setup, preflight, and cleanup logs appear here when present.",
            ));
        };

        let count = self.logs.len();
        let choices = self
            .logs
            .iter()
            .map(|log| (log.name.as_str(), format!("{} ({} B)", log.name, log.bytes)));
        let suffix = if log.truncated { " (showing tail)" } else { "" };
        let card = card
            .meta(format!("{count} file{}", plural(count)))
            .child(layout::segments(LOG_SELECT, &log.name, choices).aria("Run log files"))
            .child(ui::text(format!("{}{suffix}", log.path.display())).tone(Tone::Muted));
        if log.bytes == 0 {
            card.child(ui::text("This log is empty.").tone(Tone::Muted))
        } else {
            card.child(ui::code(&log.preview).wrap(true))
        }
    }

    fn details(&self, run: &Value, now: DateTime<Utc>) -> ui::Card<()> {
        let trigger = self
            .origin
            .as_ref()
            .and_then(RunEvent::trigger_from_snapshot);
        let mut info = run_settings(
            self.origin.as_ref(),
            ui::kv().item("Trigger", trigger_label(run, trigger)),
        );
        info = loop_details(run, info);
        if let Some(reason) = nonblank(&run["loop_outcome"]) {
            info = info.item("Loop outcome", reason);
        }
        if let Some(reason) = self
            .origin
            .as_ref()
            .and_then(|event| nonblank(&event["reason"]))
        {
            info = info.item("Trigger reason", reason);
        }
        for (label, value) in facts(run, RUN_DETAILS) {
            info = info.item(label, value.into_owned());
        }
        if let Some(countdown) = deadline_countdown(run, now) {
            info = info.item("Execution budget", countdown);
        }
        let mut details = layout::card("Run details", Icon::Info)
            .key("run-details")
            .meta("Local time")
            .child(info);
        if let Some(update) = &self.update
            && self
                .origin
                .as_ref()
                .is_none_or(|origin| origin["reason"] != update["reason"])
        {
            details = details
                .child(ui::text("Latest state update").tone(Tone::Muted))
                .child(ui::text(event_label(update)));
        }
        if let Some(source) = self
            .origin
            .as_ref()
            .and_then(related_run)
            .or_else(|| self.update.as_ref().and_then(related_run))
        {
            let label = if trigger == Some(RunTrigger::FollowUp) {
                "Open source run"
            } else {
                "Open covering run"
            };
            details = details.child(jump_run(label, source));
        }
        details
    }

    fn activity(&self) -> ui::Card<()> {
        let card = layout::card("Event history", Icon::History).key("run-activity");
        let history = self
            .history
            .as_ref()
            .expect("selecting Events loads its first page");
        let latest = if history.page.first_cursor == history.head {
            button("Refresh events", LATEST_EVENTS, Icon::Repeat)
        } else {
            button("Latest events", LATEST_EVENTS, Icon::ArrowUp)
        };
        let mut controls = layout::toolbar().child(latest);
        if history.page.next_cursor.is_some() {
            controls = controls.child(button("Older events", OLDER_EVENTS, Icon::ArrowDown));
        }
        let mut card = card.meta("Newest first").child(controls);
        if history.head != self.cursor {
            card = card.child(ui::text("New events are available.").tone(Tone::Info));
        }
        if let Some(first) = &history.page.first_cursor {
            let nodes = history
                .page
                .events
                .iter()
                .enumerate()
                .map(|(index, event)| {
                    let mut item = event_item(index, event).open(false);
                    if stale_memory_note(event) {
                        item.icon = Some(Icon::Lock);
                    } else if let Some(status) = nonblank(&event["status"]) {
                        item.icon = Some(status_icon(status));
                    }
                    item
                })
                .collect::<Vec<_>>();
            card.child(ui::tree().key(first).nodes(nodes))
        } else {
            card.child(no_events())
        }
    }
}

fn run_id(shown: &Value) -> Result<&str> {
    nonblank(&shown["run"]["id"]).ok_or_else(|| eyre::eyre!("no run ID to refresh"))
}

fn button(text: &str, key: &str, icon: Icon) -> ui::Button<()> {
    ui::button(text).key(key).icon(icon).on_click(())
}

fn related_run(event: &Value) -> Option<&str> {
    nonblank(&event["source_run"])
}

fn jump_run(text: &str, id: &str) -> ui::Button<()> {
    ui::button(text)
        .key(format!("jump-run-{id}"))
        .icon(Icon::Link)
        .title(id)
        .on_click(())
}

fn no_events() -> ui::Empty<()> {
    layout::empty(
        "No events recorded",
        Icon::History,
        "Refresh to check for new events.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::{FOLLOW_UP_LIFETIME, FollowUp, RunRecord, RunStatus},
        store::{Store, timeline::testing::run as recorded},
    };
    use serde_json::json;

    const BUTTON: &str = "[Open Tern tab]";

    fn page(shown: &Value) -> View {
        Timeline::default().page(ui::col(), shown, &Value::Null)
    }

    fn render(run: Value) -> String {
        page(&json!({"run": run})).plain(180)
    }

    fn paths(dir: &tempfile::TempDir) -> Paths {
        Paths {
            config: dir.path().join("config.toml"),
            state_dir: dir.path().to_path_buf(),
            socket: dir.path().join("daemon.sock"),
            database: dir.path().join("state.sqlite3"),
            runs_dir: dir.path().join("runs"),
        }
    }

    fn click(key: &str) -> Event {
        Event::Action(tern_sdk::wire::Action {
            id: format!("main.run-activity.{key}"),
            act: "click".into(),
            ..Default::default()
        })
    }

    async fn drive(
        timeline: &mut Timeline,
        paths: &Paths,
        shown: &mut Value,
        input: TimelineInput,
    ) -> bool {
        match input {
            TimelineInput::Ignored => false,
            TimelineInput::Changed | TimelineInput::Reuse(_) => true,
            TimelineInput::Read(read) => {
                timeline.apply_read(shown, read.load(paths).await.unwrap());
                true
            }
        }
    }

    async fn event(
        timeline: &mut Timeline,
        paths: &Paths,
        shown: &mut Value,
        event: &Event,
    ) -> bool {
        let input = timeline.event(shown, event).unwrap();
        drive(timeline, paths, shown, input).await
    }

    async fn switch(timeline: &mut Timeline, paths: &Paths, shown: &mut Value, backwards: bool) {
        let input = timeline.switch(shown, backwards).unwrap();
        drive(timeline, paths, shown, input).await;
    }

    async fn refresh(timeline: &mut Timeline, paths: &Paths, shown: &mut Value) {
        let read = timeline.refresh_request(shown).unwrap();
        drive(timeline, paths, shown, TimelineInput::Read(read)).await;
    }

    fn pick_section(section: Section) -> Event {
        Event::Select(tern_sdk::wire::Select {
            id: format!("main.views.{SECTION}"),
            item: section.tab().0.into(),
            ..Default::default()
        })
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
    fn only_an_interactive_run_with_a_task_offers_to_open_it() {
        let mut run = json!({"status": "working", "task_id": "report.daily", "target": target()});
        let has_open_task = |run: &Value, interactive| {
            let card: tern_sdk::Node<()> = identity(run, interactive).into();
            card.child_nodes().iter().any(|slot| {
                slot.props().get("key").and_then(Value::as_str) == Some("end")
                    && slot.child_nodes().iter().any(|node| {
                        node.kind() == "button"
                            && node.props()["key"] == "jump-task-report.daily"
                            && node.props()["text"] == "Open task"
                    })
            })
        };
        assert!(has_open_task(&run, true));
        assert!(!has_open_task(&run, false));
        run["task_id"] = json!("");
        let card: tern_sdk::Node<()> = identity(&run, true).into();
        assert!(!card.to_json().to_string().contains("jump-task-"));
    }

    #[test]
    fn details_name_the_worker_and_where_to_reply() {
        let waiting = render(json!({
            "id":"run", "task_id":"nightly", "status":"attention", "worker_id":"studio",
            "requested_worker":"studio", "target":null, "finished_at":"2026-01-01T00:00:00Z",
        }));
        assert!(waiting.contains("Machine") && waiting.contains("Requested machine"));
        assert!(waiting.contains("Tern tab on studio"), "{waiting}");
        let plain = render(json!({"id":"run", "task_id":"nightly", "status":"success"}));
        assert!(!plain.contains("Machine"));
    }

    #[test]
    fn only_a_true_release_flag_marks_a_run_released() {
        let id = "report-20300407T090312Z-77381a8cd65e4c63bb0a87463483caef";
        let mut value = json!({"run": {"id": id, "task_id": "report", "status": "timed_out"}});
        let text = page(&value).plain(180);
        assert!(text.contains("[Timed out]"));
        assert!(text.contains(id));
        assert!(!text.contains("[Released]"));
        assert!(text.contains("Needs recovery: The run did not finish cleanly"));
        assert!(text.contains("Review the run before unblocking it"));

        for unreleased in [json!(false), json!("true")] {
            value["run"]["released"] = unreleased;
            assert!(!page(&value).plain(180).contains("[Released]"));
        }
        value["run"]["released"] = json!(true);
        let text = page(&value).plain(180);
        assert!(text.contains("[Released]"));
        assert!(!text.contains("Needs recovery:"));
        assert!(!text.contains("unblocking"));
    }

    #[test]
    fn live_attention_and_a_pending_stop_explain_different_next_steps() {
        let waiting_for_input =
            render(json!({"status": "attention", "finished_at": null, "target": target()}));
        assert!(waiting_for_input.contains("Needs reply:"));
        assert!(waiting_for_input.contains("Respond in the run's Tern tab"));

        let stopping = render(json!({"status": "interrupted", "awaiting_stop": true}));
        assert!(stopping.contains("Waiting for the agent to stop"));
        assert!(!stopping.contains("Needs recovery:"));
    }

    #[test]
    fn live_approval_explains_the_wait_without_repeating_the_summary() {
        let at = "2030-04-07T09:03:12Z".parse().unwrap();
        let mut run = json!({
            "status": "attention",
            "repo": "/work/widgets",
            "target": target(),
            "approval": {"tool": "bash", "target": "git push", "requested_at": at, "pending": 3},
            "summary": "Tool approval required: bash · git push",
        });
        let text = render(run.clone());
        for expected in [
            "Tool approval pending",
            "Waiting for",
            "Oldest request shown",
            BUTTON,
        ] {
            assert!(text.contains(expected), "{expected}: {text}");
        }
        assert!(text.contains(&local_time_tz(at)));
        assert!(
            text.lines().any(|line| {
                line.contains("Pending requests") && line.trim_end().ends_with('3')
            })
        );
        assert_eq!(text.matches("git push").count(), 1, "{text}");
        assert!(!text.contains("Needs reply:"), "{text}");

        run["approval"]["pending"] = json!(1);
        run["approval"]["tool"] = Value::Null;
        run["approval"]["target"] = Value::Null;
        let text = render(run);
        assert!(
            text.lines()
                .any(|line| { line.contains("Target") && line.contains("Not reported") })
        );
        assert!(
            text.lines()
                .any(|line| { line.contains("Repository") && line.contains("/work/widgets") })
        );
        assert_eq!(text.matches("/work/widgets").count(), 1, "{text}");
        assert!(!text.contains("Pending requests"), "{text}");
    }

    #[test]
    fn a_merge_wait_asks_for_nothing_and_an_unconfirmed_one_says_so() {
        let mut run = json!({
            "status": "attention",
            "finished_at": "2030-04-07T09:03:12Z",
            "artifacts": ["https://github.com/acme/app/pull/12"],
            "auto_clear_candidate": true,
            "target": target(),
        });
        let waiting = render(run.clone());
        assert!(waiting.contains("https://github.com/acme/app/pull/12"));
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
    fn a_queued_run_shows_its_own_start_deadline_and_live_blockers() {
        let now: DateTime<Utc> = "2030-04-07T09:03:12Z".parse().unwrap();
        let mut run = json!({
            "id": "review",
            "status": "queued",
            "start_deadline": now + chrono::TimeDelta::seconds(15),
        });
        let status = json!({"runs": [
            {"id": "elsewhere", "status": "queued", "waiting": [{"reason": "Unrelated"}]},
            {"id": "review", "status": "queued", "waiting": [{"reason": "All slots are in use"}]},
        ]});
        let render = |run: &Value| {
            View::new()
                .main(queue_card(run, &status, now, true).unwrap())
                .plain(180)
        };
        let waiting = render(&run);
        assert!(waiting.contains("Start deadline") && waiting.contains("15s remaining"));
        assert!(waiting.contains("All slots are in use") && !waiting.contains("Unrelated"));
        assert!(waiting.contains("skipped without starting the agent"));
        assert!(!waiting.contains("Execution deadline"));

        run["start_deadline"] = json!(now);
        assert!(render(&run).contains("Deadline reached"));
        run["status"] = json!("working");
        assert!(queue_card(&run, &status, now, true).is_none());
    }

    #[test]
    fn execution_budget_counts_down_to_the_stored_deadline_only_while_active() {
        let deadline: DateTime<Utc> = "2030-04-07T09:03:12Z".parse().unwrap();
        let mut run = json!({"status": "starting", "deadline": deadline});
        let budget = |run: &Value, offset| {
            deadline_countdown(run, deadline + chrono::TimeDelta::milliseconds(offset))
        };
        assert_eq!(budget(&run, -10_200).as_deref(), Some("11s remaining"));
        assert_eq!(budget(&run, 0).as_deref(), Some("Deadline reached"));
        run["status"] = json!("working");
        assert_eq!(
            budget(&run, 200).as_deref(),
            Some("Overdue by less than 1s")
        );
        assert_eq!(budget(&run, 12_000).as_deref(), Some("Overdue by 12s"));
        for inactive in ["queued", "attention", "timed_out", "success"] {
            run["status"] = json!(inactive);
            assert_eq!(budget(&run, 12_000), None);
        }
        run["status"] = json!("working");
        run["deadline"] = Value::Null;
        assert_eq!(budget(&run, -10_000), None);
    }

    #[test]
    fn overview_shows_pr_observation_health_without_inventing_a_success() {
        let checked: DateTime<Utc> = "2030-04-07T09:03:12Z".parse().unwrap();
        let previous = checked - chrono::TimeDelta::minutes(3);
        let mut run = json!({
            "status": "attention",
            "pr_check": {
                "state": "unavailable",
                "checked_at": checked,
                "last_success_at": previous,
                "failures": 3,
                "reason": "Authentication failed",
            }
        });
        let text = render(run.clone());
        for expected in [
            "PR check health",
            "Check unavailable",
            "Consecutive failures",
            "Authentication failed",
            &local_time_tz(checked),
            &local_time_tz(previous),
        ] {
            assert!(text.contains(expected), "{expected}: {text}");
        }
        run["pr_check"]["last_success_at"] = Value::Null;
        let text = render(run.clone());
        assert!(text.lines().any(|line| line.contains("Last successful check") && line.contains("Not recorded")));
        run["pr_check"]["state"] = json!("waiting");
        run["pr_closed_unmerged"] = json!(true);
        run["auto_clear_candidate"] = json!(false);
        let text = render(run.clone());
        assert!(text.contains("PR closed") && !text.contains("Waiting for merge"));
        run["pr_check"] = Value::Null;
        assert!(!render(run).contains("PR check health"));
    }

    #[tokio::test]
    async fn timeline_opens_related_runs_from_either_member_and_refreshes_the_case() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);
        let at = DateTime::UNIX_EPOCH;
        let original = recorded("original", "report", at, RunStatus::NoChanges);
        let follow_up = FollowUp {
            task_id: original.task_id.clone(),
            key: "ci".into(),
            reason: "CI checks were pending".into(),
            reference: Some("https://example.test/checks/3".into()),
            due_at: at + chrono::TimeDelta::minutes(5),
            expires_at: at + FOLLOW_UP_LIFETIME,
            source_run: original.id.clone(),
            attempt: 1,
        };
        let mut child = recorded("check", "report", follow_up.due_at, RunStatus::Queued);
        let mut store = Store::open(&paths.database).unwrap();
        store.save(&original, "Waiting on CI").unwrap();
        store
            .save_event(
                &child,
                "Check queued",
                RunEvent::FollowUpQueued {
                    follow_up: &follow_up,
                },
            )
            .unwrap();

        let mut timeline = Timeline::default();
        let mut shown = timeline.open(&paths, &original.id).await.unwrap();
        let overview = timeline.page(ui::col(), &shown, &Value::Null).plain(180);
        assert!(overview.contains("[Overview]") && overview.contains("Timeline"));
        assert!(!overview.contains("Active execution"));

        let select = pick_section(Section::Timeline);
        event(&mut timeline, &paths, &mut shown, &select).await;
        let case = timeline.page(ui::col(), &shown, &Value::Null);
        let text = case.plain(180);
        assert!(text.contains("[Timeline]") && text.contains("Follow-up case"));
        assert!(text.contains("CI checks were pending"));
        assert!(text.contains("Queued"));
        let wire = case.regions()[0].unwrap().to_json().to_string();
        assert!(wire.contains("jump-run-check"));
        assert!(!wire.contains("jump-run-original"));

        child.status = RunStatus::Success;
        child.artifacts.push("https://example.test/checks/3".into());
        child.finished_at = Some(follow_up.due_at);
        store
            .save_event(&child, "CI passed", RunEvent::AgentResult)
            .unwrap();
        store
            .note(
                &child.id,
                follow_up.due_at,
                "follow-up resolved",
                json!({"follow_up_resolved": true}),
            )
            .unwrap();
        refresh(&mut timeline, &paths, &mut shown).await;
        let text = timeline.page(ui::col(), &shown, &Value::Null).plain(180);
        assert!(text.contains("Resolved"));
        assert_eq!(text.matches("https://example.test/checks/3").count(), 1);

        let mut shown = timeline.open(&paths, &child.id).await.unwrap();
        event(&mut timeline, &paths, &mut shown, &select).await;
        let case = timeline.page(ui::col(), &shown, &Value::Null);
        let wire = case.regions()[0].unwrap().to_json().to_string();
        assert!(case.plain(180).contains("CI checks were pending"));
        assert!(wire.contains("jump-run-original"));
        assert!(!wire.contains("jump-run-check"));
    }

    #[tokio::test]
    async fn the_tab_button_needs_an_open_tab_and_a_surface_that_listens() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);
        let at = timestamp(&json!("2030-04-07T09:03:12Z")).unwrap();
        let mut run = recorded("report.daily", "report", at, RunStatus::Working);
        run.target = Some(serde_json::from_value(target()).unwrap());
        run.tab_closed = false;
        Store::open(&paths.database)
            .unwrap()
            .save(&run, "Agent started")
            .unwrap();
        let mut timeline = Timeline::default();
        let mut value = timeline.open(&paths, &run.id).await.unwrap();
        assert!(has_tab(&value["run"]));
        for _ in Section::ALL {
            assert!(
                timeline
                    .page(ui::col(), &value, &Value::Null)
                    .plain(180)
                    .contains(BUTTON)
            );
            switch(&mut timeline, &paths, &mut value, false).await;
        }
        assert!(!view(&value).plain(180).contains(BUTTON));

        value["run"]["tab_closed"] = json!(true);
        assert!(!has_tab(&value["run"]));
        assert!(!page(&value).plain(180).contains(BUTTON));

        // Queued: no tab exists yet.
        let queued = json!({"run": {"status": "queued", "target": null}});
        assert!(!has_tab(&queued["run"]));
        assert!(!page(&queued).plain(180).contains(BUTTON));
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
    async fn execution_shows_sorted_log_tails_and_preserves_the_selected_file() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);
        let at = timestamp(&json!("2030-04-07T09:03:12Z")).unwrap();
        let run = recorded("report.logs", "report", at, RunStatus::Success);
        Store::open(&paths.database)
            .unwrap()
            .save(&run, "Done")
            .unwrap();
        let directory = paths.run_dir(&run.id);
        fs::create_dir_all(directory.join("archive.log")).unwrap();
        let setup = directory.join("setup.log");
        let preflight = directory.join("preflight.log");
        fs::write(
            &setup,
            format!(
                "Start setup\n{}Setup complete\n",
                "Setup in progress\n".repeat(2_000)
            ),
        )
        .unwrap();
        fs::write(&preflight, b"Preflight passed\n").unwrap();
        fs::write(directory.join("notes.txt"), b"not a log").unwrap();

        let mut timeline = Timeline::default();
        let mut shown = timeline.open(&paths, &run.id).await.unwrap();
        let execution = pick_section(Section::Execution);
        assert!(event(&mut timeline, &paths, &mut shown, &execution).await);

        let text = timeline.page(ui::col(), &shown, &Value::Null).plain(240);
        let preflight_tab = text.find("[preflight.log (17 B)]").unwrap();
        assert!(preflight_tab < text.find("setup.log (").unwrap());
        assert!(text.contains("Preflight passed"));
        assert!(!text.contains("archive.log") && !text.contains("notes.txt"));

        let pick_log = |name: &str| {
            Event::Select(tern_sdk::wire::Select {
                id: format!("main.body.run-logs.{LOG_SELECT}"),
                item: name.into(),
                ..Default::default()
            })
        };
        assert!(event(&mut timeline, &paths, &mut shown, &pick_log("setup.log")).await);
        let text = timeline.page(ui::col(), &shown, &Value::Null).plain(240);
        assert!(text.contains("Setup complete"));
        assert!(text.contains("setup.log (showing tail)"));
        assert!(!text.contains("Start setup") && !text.contains("Preflight passed"));
        assert_eq!(
            text.matches("Setup in progress").count(),
            LOG_PREVIEW_LINES - 1
        );

        fs::write(&setup, b"Setup refreshed\n").unwrap();
        refresh(&mut timeline, &paths, &mut shown).await;
        let text = timeline.page(ui::col(), &shown, &Value::Null).plain(240);
        assert!(text.contains("Setup refreshed"));
        assert!(!text.contains("showing tail"));

        assert!(
            event(
                &mut timeline,
                &paths,
                &mut shown,
                &pick_log("preflight.log")
            )
            .await
        );
        let text = timeline.page(ui::col(), &shown, &Value::Null).plain(240);
        assert!(text.contains("[preflight.log (17 B)]"));
        assert!(text.contains("Preflight passed"));
        assert!(!text.contains("Setup refreshed"));

        fs::write(&preflight, b"").unwrap();
        refresh(&mut timeline, &paths, &mut shown).await;
        let text = timeline.page(ui::col(), &shown, &Value::Null).plain(240);
        assert!(text.contains("[preflight.log (0 B)]"));
        assert!(text.contains("This log is empty."));

        fs::remove_file(preflight).unwrap();
        refresh(&mut timeline, &paths, &mut shown).await;
        assert!(
            timeline
                .page(ui::col(), &shown, &Value::Null)
                .plain(240)
                .contains("Setup refreshed")
        );

        fs::remove_file(setup).unwrap();
        refresh(&mut timeline, &paths, &mut shown).await;
        assert!(
            timeline
                .page(ui::col(), &shown, &Value::Null)
                .plain(240)
                .contains("No log files for this run")
        );
    }

    #[tokio::test]
    async fn a_page_older_than_the_tabs_close_opens_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);
        // The page still shows the tab the run had when it was loaded.
        let shown = json!({"id": "r1", "task_id": "report", "target": target()});
        assert!(has_tab(&shown));

        let (tone, message) = open_tab(&paths, shown["id"].as_str().unwrap()).await;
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

        let (tone, message) = open_tab(&paths, shown["id"].as_str().unwrap()).await;
        assert_eq!(tone, Tone::Error);
        assert!(message.contains("no open Tern tab"), "{message}");
    }

    #[test]
    fn one_off_settings_remain_visible_even_when_omp_chooses_the_effort() {
        let event =
            json!({"kind":"manual_queued", "settings":{"model":"provider/once","thinking":null}});
        let shown =
            json!({"run":{"status":"success","manual":true}, "events":[event, {"reason":"done"}]});
        let timeline = Timeline {
            origin: Some(event),
            ..Default::default()
        };
        for rendered in [view(&shown), timeline.page(ui::col(), &shown, &Value::Null)] {
            let text = rendered.plain(180);
            assert!(text.lines().any(|line| line.contains("Model (this run)") && line.contains("provider/once")), "{text}");
            assert!(
                text.lines()
                    .any(|line| line.contains("Effort (this run)") && line.contains("omp default")),
                "{text}"
            );
        }
    }

    #[test]
    fn a_polling_trigger_survives_a_missing_queue_event() {
        let text =
            view(&json!({"run": {"polled": true, "status": "working"}, "events": []})).plain(180);
        assert!(
            text.lines()
                .any(|line| line.contains("Trigger") && line.contains("Polling")),
            "{text}"
        );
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
            (
                json!({"version": 1, "kind": "loop_queued", "reason": "after success"}),
                false,
                false,
                "Loop",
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

    #[tokio::test]
    async fn live_state_updates_without_moving_the_audit_page() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);
        let mut store = Store::open(&paths.database).unwrap();
        let at = timestamp(&json!("2030-04-07T09:03:12Z")).unwrap();
        let mut run = recorded("report.follow-up", "report", at, RunStatus::Queued);
        let follow_up = FollowUp {
            task_id: run.task_id.clone(),
            key: "ci".into(),
            reason: "CI checks were pending".into(),
            reference: None,
            due_at: at,
            expires_at: at + FOLLOW_UP_LIFETIME,
            source_run: "report.daily-original".into(),
            attempt: 1,
        };
        store
            .save_event(
                &run,
                "Follow-up requested because CI checks were pending",
                RunEvent::FollowUpQueued {
                    follow_up: &follow_up,
                },
            )
            .unwrap();
        for index in 0..HISTORY_PAGE {
            store
                .note(&run.id, at, &format!("Audit entry {index}"), json!({}))
                .unwrap();
        }

        let mut timeline = Timeline::default();
        let mut shown = timeline.open(&paths, &run.id).await.unwrap();
        let snapshot = timeline.page(ui::col(), &shown, &Value::Null).plain(180);
        assert!(snapshot.contains("Follow-up check"));
        assert!(snapshot.contains("Follow-up requested because CI checks were pending"));
        assert!(snapshot.contains("Open source run"));
        assert!(!snapshot.contains("Audit entry 0"));

        assert!(
            event(
                &mut timeline,
                &paths,
                &mut shown,
                &pick_section(Section::Events)
            )
            .await
        );
        let newest = timeline.page(ui::col(), &shown, &Value::Null).plain(180);
        assert!(newest.contains("[Events]"));
        assert!(!newest.contains("Open source run"));
        assert!(newest.contains("Audit entry 0"));
        assert!(newest.contains("Older events"));
        event(&mut timeline, &paths, &mut shown, &click(OLDER_EVENTS)).await;
        assert!(
            !timeline
                .page(ui::col(), &shown, &Value::Null)
                .plain(180)
                .contains("Audit entry 0")
        );

        let stale = timeline
            .refresh_request(&shown)
            .unwrap()
            .load(&paths)
            .await
            .unwrap();
        run.status = RunStatus::Working;
        store.save(&run, "Agent started").unwrap();
        refresh(&mut timeline, &paths, &mut shown).await;
        timeline.apply_read(&mut shown, stale);
        let historical = timeline.page(ui::col(), &shown, &Value::Null).plain(180);
        assert!(historical.contains("[Working]"));
        assert!(historical.contains("[Events]"));
        assert!(historical.contains("New events are available"));
        assert!(!historical.contains("Agent started"));

        switch(&mut timeline, &paths, &mut shown, true).await;
        let overview = timeline.page(ui::col(), &shown, &Value::Null).plain(180);
        assert!(overview.contains("[Overview]"));
        assert!(overview.contains("Local time"));
        assert!(overview.contains("Agent started"));
        assert!(!overview.contains("New events are available"));

        switch(&mut timeline, &paths, &mut shown, true).await;
        let comparison = timeline.page(ui::col(), &shown, &Value::Null).plain(180);
        assert!(comparison.contains("[Compare]"));
        assert!(comparison.contains("No other runs for this task"));

        switch(&mut timeline, &paths, &mut shown, true).await;
        let execution = timeline.page(ui::col(), &shown, &Value::Null).plain(180);
        assert!(execution.contains("[Execution]"));
        assert!(execution.contains("Local time"));
        assert!(execution.contains("Execution segment"));
        assert!(!execution.contains("Run details"));

        switch(&mut timeline, &paths, &mut shown, false).await;
        switch(&mut timeline, &paths, &mut shown, false).await;
        switch(&mut timeline, &paths, &mut shown, false).await;
        assert!(timeline.open(&paths, "missing").await.is_err());
        assert!(
            timeline
                .page(ui::col(), &shown, &Value::Null)
                .plain(180)
                .contains("New events are available")
        );

        event(&mut timeline, &paths, &mut shown, &click(LATEST_EVENTS)).await;
        let refreshed = timeline.page(ui::col(), &shown, &Value::Null).plain(180);
        assert!(refreshed.contains("[Events]"));
        assert!(refreshed.contains("Agent started"));
        assert!(!refreshed.contains("New events are available"));

        let other = recorded("report.other", "report", at, RunStatus::Queued);
        store.save(&other, "Another run queued").unwrap();
        let mut shown = timeline.open(&paths, &other.id).await.unwrap();
        let overview = timeline.page(ui::col(), &shown, &Value::Null).plain(180);
        assert!(overview.contains("[Overview]"));
        assert!(overview.contains("report.other"));

        switch(&mut timeline, &paths, &mut shown, false).await;
        let events = timeline.page(ui::col(), &shown, &Value::Null).plain(180);
        assert!(events.contains("Another run queued"));
        assert!(!events.contains("Agent started"));
    }

    #[tokio::test]
    async fn compare_reads_the_selected_history_with_real_spend_and_cannot_reuse_a_stale_choice() {
        use crate::costs::fixtures::reply;
        use chrono::TimeDelta;

        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);
        let mut store = Store::open(&paths.database).unwrap();
        let at = DateTime::UNIX_EPOCH;
        let settings = ModelSettings {
            model: Some("provider/previous".into()),
            thinking: Some("high".into()),
        };
        let transcript = dir.path().join("previous.jsonl");
        fs::write(&transcript, reply("provider/previous", 100, 1.25)).unwrap();
        let side = transcript.with_extension("");
        fs::create_dir(&side).unwrap();
        fs::write(
            side.join("__advisor.jsonl"),
            reply("provider/advisor", 100, 0.0),
        )
        .unwrap();

        let legacy = recorded("report.legacy", "report", at, RunStatus::Skipped);
        store.save(&legacy, "an older skip").unwrap();
        let obsolete = recorded("report.obsolete", "report", at, RunStatus::Skipped);
        store.save(&obsolete, "a different skip").unwrap();
        let mut previous = recorded(
            "report.previous",
            "report",
            at + TimeDelta::seconds(1),
            RunStatus::Success,
        );
        previous.summary = Some("Prepared the release".into());
        previous.artifacts = vec!["https://github.com/acme/repo/pull/42".into()];
        previous.native_session = Some(NativeSession {
            source: "tern".into(),
            agent: "omp".into(),
            kind: "path".into(),
            value: transcript.to_str().unwrap().into(),
        });
        previous.started_at = Some(at);
        previous.first_started_at = Some(at);
        previous.finished_at = Some(at + TimeDelta::seconds(45));
        store
            .save_event(
                &previous,
                "used these options",
                RunEvent::AgentLaunchRequested {
                    settings: &settings,
                },
            )
            .unwrap();
        store
            .save_event(
                &previous,
                "prepared",
                RunEvent::WorktreePrepared {
                    base_sha: "deadbeef",
                },
            )
            .unwrap();
        let default_settings = ModelSettings::default();
        let guard = serde_json::from_value(json!({"repo": "digest"})).unwrap();
        let mut current = recorded(
            "report.current",
            "report",
            at + TimeDelta::seconds(2),
            RunStatus::Queued,
        );
        current.manual = true;
        store
            .save_event(
                &current,
                "queued",
                RunEvent::ManualQueued {
                    guard: &guard,
                    settings: Some(&default_settings),
                },
            )
            .unwrap();
        current.status = RunStatus::Skipped;
        store
            .save_event(&current, "preflight failed", RunEvent::PreflightFailed)
            .unwrap();

        let mut timeline = Timeline::default();
        let mut shown = timeline.open(&paths, &current.id).await.unwrap();
        refresh(&mut timeline, &paths, &mut shown).await;
        assert!(
            !timeline
                .page(ui::col(), &shown, &Value::Null)
                .plain(180)
                .contains("Prepared the release")
        );

        event(
            &mut timeline,
            &paths,
            &mut shown,
            &pick_section(Section::Compare),
        )
        .await;
        let online = json!({});
        let compared = timeline.page(ui::col(), &shown, &online);
        let text = compared.plain(180);
        assert!(
            text.contains("[Compare]") && text.contains("/pull/42"),
            "{text}"
        );

        // Tern's plain renderer omits kv rows inside a horizontal layout.
        // Check the facts on each card separately so swapped values fail too.
        fn find<'a>(
            node: &'a tern_sdk::Node<()>,
            prop: &str,
            value: &str,
        ) -> Option<&'a tern_sdk::Node<()>> {
            if node.props().get(prop).and_then(Value::as_str) == Some(value) {
                return Some(node);
            }
            node.child_nodes()
                .iter()
                .find_map(|child| find(child, prop, value))
        }
        fn facts(root: &tern_sdk::Node<()>, card: &str) -> Value {
            let card = find(root, "key", card).unwrap();
            let rows = card
                .child_nodes()
                .iter()
                .find_map(|child| child.props().get("items"))
                .unwrap();
            Value::Object(
                rows.as_array()
                    .unwrap()
                    .iter()
                    .map(|row| (row["k"].as_str().unwrap().to_owned(), row["v"].clone()))
                    .collect(),
            )
        }
        let root = compared.regions()[0].unwrap();
        let other = facts(root, "compare-other");
        assert_eq!(other["Summary"], "Prepared the release");
        assert_eq!(other["Requested model"], "provider/previous");
        assert_eq!(other["Requested effort"], "high");
        assert_eq!(other["Elapsed execution"], "45s");
        assert_eq!(other["Cost"], "≥ $1.25 (partial)");
        assert_eq!(other["Base SHA"], "deadbeef");
        let current_facts = facts(root, "compare-current");
        assert_eq!(current_facts["Outcome reason"], "preflight failed");
        assert_eq!(current_facts["Requested model"], "omp default");
        assert_eq!(current_facts["Settings source"], "Queued one-off request");
        let key = find(root, "text", "Reuse comparison settings")
            .unwrap()
            .props()["key"]
            .as_str()
            .unwrap();
        assert!(
            matches!(timeline.event(&shown, &click(key)).unwrap(), TimelineInput::Reuse(values) if values == settings)
        );
        let current_key = find(root, "text", "Reuse current settings")
            .unwrap()
            .props()["key"]
            .as_str()
            .unwrap();
        assert!(
            matches!(timeline.event(&shown, &click(current_key)).unwrap(), TimelineInput::Reuse(values) if values == default_settings)
        );
        let offline = timeline.page(ui::col(), &shown, &Value::Null);
        let wire = offline.regions()[0].unwrap().to_json().to_string();
        assert!(wire.contains("Start the daemon to reuse these settings."));

        let change = |id: &str| {
            Event::Change(tern_sdk::wire::Change {
                id: "main.body.compare-runs.compare-with".into(),
                value: json!(id),
                ..Default::default()
            })
        };
        let TimelineInput::Read(old_read) = timeline.event(&shown, &change(&obsolete.id)).unwrap()
        else {
            panic!("comparison selection was not read")
        };
        event(&mut timeline, &paths, &mut shown, &change(&legacy.id)).await;
        timeline.apply_read(&mut shown, old_read.load(&paths).await.unwrap());
        let older = timeline.page(ui::col(), &shown, &online);
        let root = older.regions()[0].unwrap();
        let other = facts(root, "compare-other");
        assert_eq!(other["Outcome reason"], "an older skip");
        assert_eq!(other["Cost"], "Unknown");
        assert_eq!(other["Requested model"], "Unknown");
        assert_ne!(other["Summary"], "Prepared the release");
        assert!(find(root, "text", "Reuse comparison settings").is_none());
        assert!(matches!(
            timeline.event(&shown, &click(key)).unwrap(),
            TimelineInput::Ignored
        ));
    }

    #[test]
    fn a_loop_run_shows_its_place_its_earliest_start_and_why_the_chain_stopped() {
        let not_before = timestamp(&json!("2030-04-07T09:30:00Z")).unwrap();
        let window_end = timestamp(&json!("2030-04-07T12:00:00Z")).unwrap();
        let value = json!({
            "run": {
                "status": "success",
                "loop_state": {"iteration": 2, "limit": 5, "parent_run": "first",
                    "not_before": not_before, "window_end": window_end},
            },
            "events": [
                {"kind": "note", "data": {"loop_stop": "invalid_result"},
                    "reason": "loop must be true or false"},
            ],
        });
        let text = view(&value).plain(180);
        let field = |label: &str, expected: &str| {
            text.lines()
                .any(|line| line.contains(label) && line.contains(expected))
        };
        assert!(field("Loop run", "2 / 5"), "{text}");
        assert!(field("Earliest start", &local_time(not_before)), "{text}");
        assert!(
            field("Loop window closes", &local_time(window_end)),
            "{text}"
        );
        assert!(
            field("Loop outcome", "Loop stopped: loop must be true or false"),
            "{text}"
        );
        assert!(text.contains("Loop stop: invalid_result"), "{text}");
        let named = json!({"kind": "note", "data": {"loop_stop": "result"},
            "reason": "Loop stopped by result"});
        assert!(event_label(&named).ends_with(" · Loop stopped by result"));
        let single = view(&json!({
            "run": {"status": "success", "loop_state": {"iteration": 1, "limit": 1}},
            "events": [],
        }))
        .plain(180);
        assert!(!single.contains("Loop"), "{single}");
    }

    #[test]
    fn stale_memory_events_explain_the_protection_without_relabeling_other_notes() {
        let value = json!({
            "run": {"status": "success"},
            "events": [
                {"kind": "note", "data": {"memory_ignored": "stale"},
                    "reason": "memory ignored: task memory was cleared after the run started"},
                {"kind": "note", "data": {},
                    "reason": "memory ignored: task definition changed"},
            ],
        });
        let text = view(&value).plain(180);
        assert!(
            text.contains("Task memory protected: task memory was cleared after the run started")
        );
        assert!(!text.contains("memory ignored: task memory was cleared"));
        assert!(text.contains("memory ignored: task definition changed"));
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
        let text = view(&value).plain(180);

        let summary = text.find("CI is still running").unwrap();
        let artifact = text.find("https://example.test/actions/1").unwrap();
        let diagnostics = text.find("Run details").unwrap();
        assert!(summary < artifact && artifact < diagnostics);
        assert!(text.contains(&format!("{} · result saved · No changes", local_time(at))));
        assert!(text.contains(&format!("Rescheduled for: {}", local_time(due))));
        assert!(text.contains("Next run request ignored: disabled"));
    }
}
