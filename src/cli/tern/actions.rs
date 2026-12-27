//! The same list drives buttons, keyboard shortcuts and eligibility checks.
mod models;
mod review;
pub(super) mod timing;

use super::operations::{self, Recovery};
use crate::{
    cli, ipc,
    model::{
        Command, CommandError, ErrorCode, FollowUp, Memory, MemoryGuard, RunAction, RunControls,
        RunGuard, RunStatus,
    },
    paths::Paths,
};
use chrono::{DateTime, Utc};
use eyre::Result;
pub(super) use models::EDIT_MODELS;
#[cfg(test)]
pub(super) use models::MODEL_INPUT;
use review::Review;
pub(super) use review::{Change, Conflict, Outcome};
use serde::Deserialize;
use serde_json::Value;
use tern_sdk::{Node, ui};

pub(super) const OFFLINE: &str = "Start the daemon to use this action.";

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Run,
    Enable,
    Disable,
    Delay(i64),
    /// A next run at an instant picked in the task's details.
    At(DateTime<Utc>),
    Restore,
    Resume,
    Cancel,
    Interrupt,
    Unblock,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Self::Run => "Run now",
            Self::Enable => "Enable",
            Self::Disable => "Disable",
            Self::Delay(30) => "In 30m",
            Self::Delay(60) => "In 1h",
            Self::Delay(_) => "In 1d",
            Self::At(_) => "Set next run",
            Self::Restore => "Restore schedule",
            Self::Resume => "Resume",
            Self::Cancel => "Cancel run",
            Self::Interrupt => "Interrupt",
            Self::Unblock => "Unblock task",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::Run => "Run-now",
            Self::Delay(30) => "Delay-30m",
            Self::Delay(60) => "Delay-1h",
            Self::Delay(_) => "Delay-1d",
            Self::At(_) => "Set-next-run",
            Self::Restore => "Restore-schedule",
            Self::Cancel => "Cancel-run",
            Self::Unblock => "Unblock-task",
            _ => self.label(),
        }
    }

    fn shortcut(self) -> Option<&'static str> {
        match self {
            Self::Run | Self::Resume => Some("r"),
            Self::Enable | Self::Disable => Some("e"),
            Self::Cancel | Self::Interrupt => Some("x"),
            Self::Unblock => Some("u"),
            _ => None,
        }
    }

    fn icon(self) -> ui::Icon {
        use ui::Icon;
        match self {
            Self::Run | Self::Resume => Icon::Play,
            Self::Enable => Icon::Check,
            Self::Disable | Self::Interrupt => Icon::Stop,
            Self::Delay(_) | Self::At(_) => Icon::Clock,
            Self::Restore => Icon::History,
            Self::Cancel => Icon::X,
            Self::Unblock => Icon::Lock,
        }
    }

    fn dangerous(self) -> bool {
        matches!(self, Self::Disable | Self::Cancel | Self::Interrupt)
    }

    fn available(self, online: bool) -> bool {
        online || matches!(self, Self::Enable | Self::Disable)
    }
}

#[derive(PartialEq)]
pub(super) struct Action(Operation);

#[derive(PartialEq)]
enum Operation {
    Control {
        kind: Kind,
        id: String,
        expected: Option<RunGuard>,
        review: Option<Box<Review>>,
    },
    SaveModels {
        task_id: String,
        edit: Box<models::TaskEdit>,
    },
    SaveTiming {
        edit: std::sync::Arc<timing::Edit>,
        reviewed: Option<std::sync::Arc<crate::config::TaskEditTarget>>,
    },
    ClearMemory {
        task_id: String,
        expected: MemoryGuard,
        memory: Box<Memory>,
    },
    CancelFollowUp {
        check: Box<FollowUp>,
        reservation: String,
    },
    ResumeDispatch(Recovery),
    TestNotification,
    RetryCleanup {
        run_id: String,
        worktree: String,
    },
}

fn task_kinds(task: &Value, rescheduled: bool) -> &'static [Kind] {
    use Kind::*;
    if task["enabled"] != true {
        &[Enable, Run]
    } else if timing::Mode::of(task) == timing::Mode::Polling {
        &[Run, Disable]
    } else if rescheduled {
        &[Run, Delay(30), Delay(60), Delay(1440), Restore, Disable]
    } else {
        &[Run, Delay(30), Delay(60), Delay(1440), Disable]
    }
}

fn run_kinds(run: &Value) -> &'static [Kind] {
    let Ok(status) = RunStatus::deserialize(&run["status"]) else {
        return &[];
    };
    let controls = RunControls {
        status,
        finished: !run["finished_at"].is_null(),
        awaiting_stop: run["awaiting_stop"] == true,
        tab_closed: run["tab_closed"] == true,
        released: run["released"] == true,
        has_conversation_and_worktree: !run["native_session"].is_null()
            && !run["worktree"].is_null(),
    };
    if controls.allows(RunAction::Interrupt) {
        return if status == RunStatus::Queued {
            &[Kind::Cancel]
        } else {
            &[Kind::Interrupt]
        };
    }
    match (
        controls.allows(RunAction::Resume) && run["resume_blocked"] != true,
        controls.allows(RunAction::Clear),
    ) {
        (true, true) => &[Kind::Resume, Kind::Unblock],
        (true, false) => &[Kind::Resume],
        (false, true) => &[Kind::Unblock],
        (false, false) => &[],
    }
}

pub(super) fn commands(run: &Value, online: bool) -> Vec<&'static str> {
    run_kinds(run)
        .iter()
        .filter(|kind| kind.available(online))
        .map(|kind| match kind {
            Kind::Resume => "resume",
            Kind::Cancel | Kind::Interrupt => "interrupt",
            Kind::Unblock => "clear",
            _ => unreachable!("not a run action"),
        })
        .collect()
}

pub(super) fn run_commands(run: &Value) -> impl Iterator<Item = (&'static str, &'static str)> {
    run_kinds(run).iter().map(|kind| (kind.key(), kind.label()))
}

pub(super) fn schedule_commands(
    task: &Value,
    rescheduled: bool,
) -> impl Iterator<Item = (&'static str, &'static str)> {
    task_kinds(task, rescheduled)
        .iter()
        .filter(|kind| matches!(kind, Kind::Delay(_) | Kind::Restore))
        .map(|kind| (kind.key(), kind.label()))
}

pub(super) fn run_shortcut_hints(run: &Value, online: bool) -> Vec<(&'static str, &'static str)> {
    run_kinds(run)
        .iter()
        .filter(|kind| kind.available(online))
        .filter_map(|kind| Some((kind.shortcut()?, kind.label())))
        .collect()
}

pub(super) fn run_shortcut_key(run: &Value, key: &str, online: bool) -> Option<&'static str> {
    run_kinds(run)
        .iter()
        .find(|kind| kind.available(online) && kind.shortcut() == Some(key))
        .map(|kind| kind.key())
}

fn button(kind: Kind, variant: ui::ButtonVariant, online: bool) -> ui::Button<()> {
    let button = ui::button(kind.label())
        .key(kind.key())
        .icon(kind.icon())
        .variant(variant);
    let button = match kind.shortcut() {
        Some(key) => button.keys([key]),
        None => button,
    };
    if kind.available(online) {
        button.on_click(())
    } else {
        button.disabled(OFFLINE)
    }
}

pub(super) fn task_buttons(
    task: &Value,
    rescheduled: bool,
    online: bool,
    menu_open: bool,
) -> Node<()> {
    use ui::ButtonVariant::{Default, Primary};

    let kinds = task_kinds(task, rescheduled);
    let (&primary, others) = kinds
        .split_first()
        .expect("every task has a primary action");
    let row = ui::row()
        .gap("sm")
        .wrap(true)
        .child(button(primary, Primary, online));
    let settings = ui::button("Model & effort")
        .key(EDIT_MODELS)
        .keys(["m"])
        .icon(ui::Icon::Sliders)
        .title("Edit the settings for future runs of this task")
        .on_click(());
    if primary == Kind::Enable {
        return row
            .child(button(Kind::Run, Default, online))
            .child(settings)
            .into();
    }

    if others == [Kind::Disable] {
        return row
            .child(settings)
            .child(button(Kind::Disable, ui::ButtonVariant::Danger, online))
            .into();
    }

    let mut items = Vec::with_capacity(others.len() + 2);
    items.push(ui::MenuEntry::header("Next run from now"));
    for &kind in others {
        let mut item = ui::MenuItem::new(kind.key(), kind.label()).icon(kind.icon());
        if kind.dangerous() {
            items.push(ui::MenuEntry::Separator);
            item = item.danger(true);
        }
        if let Some(key) = kind.shortcut() {
            item = item.keys([key]);
        }
        if !kind.available(online) {
            item = item.disabled(OFFLINE);
        }
        items.push(item.into());
    }
    row.child(settings)
        .child(
            ui::menu()
                .key("more-actions")
                .text("More actions")
                .icon(ui::Icon::More)
                .open(menu_open)
                .items(items),
        )
        .into()
}

pub(super) fn run_buttons(run: &Value, online: bool, _menu_open: bool) -> Node<()> {
    use ui::ButtonVariant::{Danger, Default, Primary};

    let mut row = ui::row().gap("sm").wrap(true);
    for (index, &kind) in run_kinds(run).iter().enumerate() {
        let variant = if kind.dangerous() {
            Danger
        } else if index == 0 {
            Primary
        } else {
            Default
        };
        row = row.child(button(kind, variant, online));
    }
    row.into()
}

impl Action {
    /// Replacing `task`'s next run by one at `at`, allowed wherever a fixed
    /// delay is. The instant comes from a form, so no list can hold it.
    pub(super) fn at(task: &Value, at: DateTime<Utc>, online: bool) -> Option<Self> {
        if !online || task["enabled"] != true || timing::Mode::of(task) == timing::Mode::Polling {
            return None;
        }
        Self::task_control(task, Kind::At(at))
    }

    pub(super) fn delay(task: &Value, minutes: i64, online: bool) -> Option<Self> {
        let kind = Kind::Delay(minutes);
        if !online || !task_kinds(task, false).contains(&kind) {
            return None;
        }
        Self::task_control(task, kind)
    }

    pub(super) fn restore(task: &Value, rescheduled: bool, online: bool) -> Option<Self> {
        if !online || !task_kinds(task, rescheduled).contains(&Kind::Restore) {
            return None;
        }
        Self::task_control(task, Kind::Restore)
    }

    fn task_control(task: &Value, kind: Kind) -> Option<Self> {
        Some(Self::for_task(task["id"].as_str()?.into(), kind))
    }

    pub(super) fn manual_run(id: String) -> Self {
        Self::for_task(id, Kind::Run)
    }

    fn for_task(id: String, kind: Kind) -> Self {
        Self(Operation::Control {
            kind,
            id,
            expected: None,
            review: None,
        })
    }

    pub(super) fn clear_memory(value: &Value, online: bool) -> Option<Self> {
        if !online {
            return None;
        }
        let saved = &value["memory"];
        Some(Self(Operation::ClearMemory {
            task_id: value["task"]["id"].as_str()?.into(),
            expected: MemoryGuard::deserialize(saved).ok()?,
            memory: Box::new(Memory {
                decision: saved["decision"].as_str().unwrap_or_default().into(),
                next_check: saved["next_check"].as_str().unwrap_or_default().into(),
                watch: super::items(&saved["watch"])
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect(),
            }),
        }))
    }

    pub(super) fn cancel_follow_up(task: &Value, check: &Value) -> Option<Self> {
        let reservation = check["reservation"].as_str()?;
        let check = FollowUp::deserialize(check).ok()?;
        if check.task_id != task["id"].as_str()? {
            return None;
        }
        Some(Self(Operation::CancelFollowUp {
            check: Box::new(check),
            reservation: reservation.into(),
        }))
    }

    pub(super) fn resume_dispatch(recovery: Recovery) -> Self {
        Self(Operation::ResumeDispatch(recovery))
    }

    pub(super) fn test_notification() -> Self {
        Self(Operation::TestNotification)
    }

    pub(super) fn retry_cleanup(row: &Value) -> Option<Self> {
        Some(Self(Operation::RetryCleanup {
            run_id: operations::text(&row["id"])?.into(),
            worktree: operations::text(&row["worktree"])?.into(),
        }))
    }

    pub(super) fn from_event(
        key: &str,
        task: Option<&Value>,
        run: Option<&Value>,
        rescheduled: bool,
        online: bool,
    ) -> Option<Self> {
        let available = |kind: &Kind| kind.available(online) && kind.key() == key;
        if let Some(run) = run {
            let kind = run_kinds(run).iter().copied().find(available)?;
            Some(Self(Operation::Control {
                kind,
                id: run["id"].as_str()?.into(),
                review: None,
                expected: Some(RunGuard(
                    Some(RunStatus::deserialize(&run["status"]).ok()?),
                    Some(u32::deserialize(&run["segment"]).ok()?),
                )),
            }))
        } else {
            let task = task?;
            let kind = task_kinds(task, rescheduled)
                .iter()
                .copied()
                .find(available)?;
            Self::task_control(task, kind)
        }
    }

    pub(super) fn label(&self) -> &'static str {
        match &self.0 {
            Operation::Control {
                kind: Kind::Delay(_),
                ..
            } => "Set next run",
            Operation::Control { kind, .. } => kind.label(),
            Operation::SaveModels { .. } => "Save model & effort",
            Operation::SaveTiming { reviewed: None, .. } => "Review timing",
            Operation::SaveTiming {
                reviewed: Some(_), ..
            } => "Save timing",
            Operation::ClearMemory { .. } => "Clear memory",
            Operation::CancelFollowUp { .. } => "Cancel follow-up",
            Operation::ResumeDispatch(recovery) => recovery.label(),
            Operation::TestNotification => "Send test notification",
            Operation::RetryCleanup { .. } => "Retry cleanup",
        }
    }

    pub(super) fn dismiss_label(&self) -> &'static str {
        match &self.0 {
            Operation::Control { kind, .. } => match kind {
                Kind::Run => "Don't run",
                Kind::Enable => "Keep disabled",
                Kind::Disable => "Keep enabled",
                Kind::Delay(_) | Kind::At(_) | Kind::Restore => "Keep schedule",
                Kind::Resume => "Keep stopped",
                Kind::Cancel => "Keep queued",
                Kind::Interrupt => "Keep running",
                Kind::Unblock => "Keep blocked",
            },
            Operation::SaveModels { .. } | Operation::SaveTiming { .. } => "Discard changes",
            Operation::ClearMemory { .. } => "Keep memory",
            Operation::CancelFollowUp { .. } => "Keep follow-up",
            Operation::ResumeDispatch(_) => "Keep suspended",
            Operation::TestNotification => "Don't send",
            Operation::RetryCleanup { .. } => "Keep worktree",
        }
    }

    pub(super) fn target(&self) -> Option<&str> {
        match &self.0 {
            Operation::Control { id, .. } | Operation::RetryCleanup { run_id: id, .. } => Some(id),
            Operation::ClearMemory { task_id, .. } | Operation::SaveModels { task_id, .. } => {
                Some(task_id)
            }
            Operation::SaveTiming { edit, .. } => Some(edit.id()),
            Operation::CancelFollowUp { check, .. } => Some(&check.task_id),
            Operation::TestNotification | Operation::ResumeDispatch(_) => None,
        }
    }

    pub(super) fn dangerous(&self) -> bool {
        match self.0 {
            Operation::Control { kind, .. } => kind.dangerous(),
            Operation::ClearMemory { .. }
            | Operation::CancelFollowUp { .. }
            | Operation::RetryCleanup { .. } => true,
            Operation::SaveModels { ref edit, .. } => edit.changes_execution(),
            Operation::SaveTiming {
                ref edit,
                ref reviewed,
            } => reviewed.is_some() && edit.changes_schedule(),
            Operation::ResumeDispatch(_) | Operation::TestNotification => false,
        }
    }

    pub(super) fn context_details(&self) -> Option<ui::Col<()>> {
        let mut info = ui::kv();
        match &self.0 {
            Operation::ClearMemory { memory, .. } => {
                if !memory.decision.is_empty() {
                    info = info.item("Decision", &memory.decision);
                }
                if !memory.next_check.is_empty() {
                    info = info.item("Next check", &memory.next_check);
                }
                for watch in &memory.watch {
                    info = info.item("Watch", watch);
                }
            }
            Operation::CancelFollowUp { check, .. } => {
                info = info
                    .item(super::checks::REQUESTED_BECAUSE, &check.reason)
                    .item("Source run", &check.source_run);
                if let Some(reference) = &check.reference {
                    info = info.item("Ref", reference);
                }
            }
            _ => return None,
        }
        Some(ui::col().child(info))
    }

    pub(super) fn prompt(&self, task_detail: Option<&Value>) -> String {
        let (kind, id) = match &self.0 {
            Operation::Control { kind, id, .. } => (*kind, id),
            Operation::SaveTiming { edit, reviewed } => return edit.prompt(reviewed.is_some()),
            Operation::SaveModels { task_id, edit } => {
                return format!(
                    "Save settings for future runs of {task_id} in {}. The regular schedule stays unchanged. This does not start a run.",
                    edit.source,
                );
            }
            Operation::ClearMemory {
                task_id, expected, ..
            } => {
                return format!(
                    "Clear task memory for {task_id} (revision {} from run {})? Future runs won't receive this saved context. Run history is kept.",
                    expected.revision, expected.source_run
                );
            }
            Operation::CancelFollowUp { check, .. } => {
                return format!(
                    "Cancel follow-up {} for {}, due {}? The regular schedule and other follow-ups are kept.",
                    check.key,
                    check.task_id,
                    super::local_time_tz(check.due_at),
                );
            }
            Operation::ResumeDispatch(recovery) => {
                return format!(
                    "Clear the dispatch suspension for {}? Queued runs may start. Other suspensions stay in place.",
                    recovery.target()
                );
            }
            Operation::TestNotification => {
                return "Send one sample notification from this daemon? This checks delivery to the notification backend, not whether you saw it.".into();
            }
            Operation::RetryCleanup { run_id, worktree } => {
                return format!(
                    "Retry cleanup of {worktree} for {run_id}? The daemon will only remove the worktree if its safety checks pass."
                );
            }
        };
        match kind {
            Kind::Run => format!("Queue a manual run of {id} now?"),
            Kind::Enable => match task_detail.map(|detail| timing::Mode::of(&detail["task"])) {
                Some(timing::Mode::Polling) => format!("Enable polling for {id}?"),
                Some(timing::Mode::Both) => format!("Enable the schedule and polling for {id}?"),
                _ => format!("Enable the schedule for {id}?"),
            },
            Kind::Disable => {
                let mut text = match task_detail.map(|detail| timing::Mode::of(&detail["task"])) {
                    Some(timing::Mode::Polling) => format!(
                        "Disable {id}? Polling will stop. Queued automatic runs and pending follow-ups will be cancelled. Task memory is kept."
                    ),
                    Some(timing::Mode::Both) => format!(
                        "Disable {id}? Polling will stop. Queued automatic runs, the next-run override and pending follow-ups will be cancelled. Task memory is kept."
                    ),
                    _ => format!(
                        "Disable {id}? Queued scheduled runs, the next-run override and pending follow-ups will be cancelled. Task memory is kept."
                    ),
                };
                if let Some(detail) = task_detail {
                    if !detail["task_state_error"].is_null()
                        || !detail["follow_ups_error"].is_null()
                    {
                        text.push_str(" Pending follow-ups could not be read.");
                    } else {
                        for (i, check) in super::items(&detail["follow_ups"]).iter().enumerate() {
                            text.push_str(if i == 0 { " Follow-ups: " } else { ", " });
                            text.push_str(check["key"].as_str().unwrap_or_default());
                        }
                    }
                }
                text
            }
            Kind::Delay(minutes) => format!(
                "Set the next run for {id} to {} from now? The time is fixed when this review opens.",
                super::format_duration(minutes as u64 * 60)
            ),
            Kind::At(_) => format!("Set the next run for {id} to the selected time?"),
            Kind::Restore => format!("Remove the next-run override for {id}?"),
            Kind::Resume => format!("Resume {id} with a new time budget?"),
            Kind::Cancel => format!("Cancel queued run {id}?"),
            Kind::Interrupt => format!("Interrupt {id}? Its conversation and work will be kept."),
            Kind::Unblock => format!("Release the task blocked by {id} so it can run again?"),
        }
    }

    async fn apply(&self, paths: &Paths, reason: Option<String>) -> Result<Outcome> {
        use Outcome::Done;
        use ui::Tone::{Success, Warning};

        let (kind, id, expected, review) = match &self.0 {
            Operation::Control {
                kind,
                id,
                expected,
                review,
            } => (*kind, id, *expected, review.as_deref()),
            Operation::SaveTiming { edit, reviewed } => {
                let target = reviewed
                    .as_ref()
                    .ok_or_else(|| eyre::eyre!("Review the new timing before saving."))?;
                edit.save(paths, target).await?;
                let (tone, message) =
                    after_save(paths, format!("Saved timing for {}", edit.id())).await;
                return Ok(Done(tone, message));
            }
            Operation::SaveModels { task_id, edit } => {
                edit.save(paths, task_id).await?;
                let (tone, message) =
                    after_save(paths, format!("Saved model & effort for {task_id}")).await;
                return Ok(match self.remember_models(paths) {
                    Ok(()) => Done(tone, message),
                    Err(error) => Done(
                        Warning,
                        format!("{message}; could not save recent settings: {error:#}"),
                    ),
                });
            }
            Operation::ClearMemory {
                task_id, expected, ..
            } => {
                let result = ipc::call(
                    paths,
                    Command::ClearMemory {
                        task_id: task_id.clone(),
                        expected: Some(expected.clone()),
                    },
                )
                .await?;
                let task = super::field(&result, "task_id");
                return Ok(Done(Success, format!("Cleared task memory for {task}")));
            }
            Operation::CancelFollowUp { check, reservation } => {
                let result = ipc::call(
                    paths,
                    Command::CancelFollowUpIfCurrent {
                        task_id: check.task_id.clone(),
                        key: check.key.clone(),
                        reservation: reservation.clone(),
                    },
                )
                .await?;
                return Ok(Done(
                    Success,
                    format!(
                        "Cancelled follow-up {} for {}",
                        super::field(&result, "key"),
                        super::field(&result, "task_id")
                    ),
                ));
            }
            Operation::ResumeDispatch(recovery) => {
                let target = recovery.target();
                let status = ipc::call(paths, Command::Status).await?;
                if !recovery.is_current(&status) {
                    return Err(CommandError::new(
                        ErrorCode::StateChanged,
                        format!("The suspension for {target} changed."),
                    )
                    .into());
                }
                let result = ipc::call(paths, recovery.command()).await?;
                return Ok(if result["resumed"] == true {
                    Done(Success, format!("Cleared dispatch suspension for {target}"))
                } else {
                    Done(Warning, format!("No suspension remained for {target}"))
                });
            }
            Operation::TestNotification => {
                let result = ipc::call(paths, Command::TestNotification).await?;
                return match result["ok"].as_bool() {
                    Some(true) => Ok(Done(
                        Success,
                        "Test accepted by the notification backend (not a display receipt)".into(),
                    )),
                    Some(false) => Ok(Done(
                        ui::Tone::Error,
                        format!(
                            "Test notification failed: {}",
                            operations::failure_label(&result["kind"])
                                .unwrap_or("Unclassified delivery error")
                        ),
                    )),
                    None => Err(eyre::eyre!(
                        "Daemon did not report a test notification result"
                    )),
                };
            }
            Operation::RetryCleanup { run_id, worktree } => {
                let current = ipc::call(
                    paths,
                    Command::CleanupInspect {
                        run_id: run_id.clone(),
                    },
                )
                .await?;
                if current["id"] != run_id.as_str()
                    || current["retryable"] != true
                    || current["worktree"] != worktree.as_str()
                {
                    return Err(CommandError::new(
                        ErrorCode::StateChanged,
                        format!("The cleanup record for {run_id} changed."),
                    )
                    .into());
                }
                let result = ipc::call(
                    paths,
                    Command::CleanupRetry {
                        run_id: run_id.clone(),
                    },
                )
                .await?;
                if result["cleanup"] != "pending" {
                    return Err(eyre::eyre!(
                        "Daemon did not confirm that cleanup was queued"
                    ));
                }
                return Ok(Done(
                    Success,
                    format!("Cleanup queued for {}", super::field(&result, "id")),
                ));
            }
        };
        let command = match kind {
            Kind::Enable | Kind::Disable => {
                let enabled = kind == Kind::Enable;
                cli::write_enabled(id, enabled, paths)?;
                let state = if enabled { "enabled" } else { "disabled" };
                let (tone, message) = after_save(paths, format!("Schedule for {id} {state}")).await;
                return Ok(Done(tone, message));
            }
            Kind::Run => {
                let Some(Review::Run {
                    guard,
                    details,
                    editor,
                    worker,
                }) = review
                else {
                    eyre::bail!("Review the task before running it.");
                };
                let settings = editor.as_ref().and_then(|form| form.for_run(details));
                match (worker, settings) {
                    (Some(worker), settings) => Command::RunOn {
                        worker: worker.clone(),
                        task_id: id.clone(),
                        // Here an empty value leaves the choice to omp.
                        choice: settings
                            .map(|settings| crate::model::ModelSettings {
                                model: Some(settings.model.unwrap_or_default()),
                                thinking: Some(settings.thinking.unwrap_or_default()),
                            })
                            .unwrap_or_default(),
                        guard: Some(guard.clone()),
                        key: None,
                    },
                    (None, Some(settings)) => Command::RunWithSettings {
                        task_id: id.clone(),
                        guard: guard.clone(),
                        settings,
                    },
                    (None, None) => Command::RunIfCurrent {
                        task_id: id.clone(),
                        guard: guard.clone(),
                    },
                }
            }
            Kind::Delay(_) | Kind::At(_) | Kind::Restore => {
                let Some(Review::Schedule(schedule)) = review else {
                    eyre::bail!("Review the schedule before changing it.");
                };
                Command::RescheduleIfCurrent {
                    task_id: id.clone(),
                    due_at: if kind == Kind::Restore {
                        None
                    } else {
                        schedule.proposed_at
                    },
                    reason,
                    expected: schedule.guard.clone(),
                }
            }
            Kind::Resume => Command::Resume {
                run_id: id.clone(),
                expected,
            },
            Kind::Unblock => Command::Clear {
                run_id: id.clone(),
                expected,
            },
            Kind::Cancel | Kind::Interrupt => Command::Interrupt {
                run_id: id.clone(),
                expected,
            },
        };
        let result = ipc::call(paths, command).await?;
        let message = match kind {
            Kind::Run => {
                let Some(id) = result["id"].as_str().filter(|id| !id.is_empty()) else {
                    return Ok(Done(
                        Warning,
                        "No run ID returned. Check Runs before retrying.".into(),
                    ));
                };
                return Ok(Outcome::Queued {
                    id: id.to_owned(),
                    warning: self
                        .remember_models(paths)
                        .err()
                        .map(|error| format!("Could not save recent settings: {error:#}")),
                });
            }
            Kind::Delay(_) | Kind::At(_) => format!(
                "Next run for {id} set to {}",
                super::local_time_tz(
                    self.schedule()
                        .and_then(|p| p.proposed_at)
                        .expect("a reviewed replacement has a due time")
                )
            ),
            Kind::Restore if result["cleared"] != true => {
                return Ok(Done(
                    Warning,
                    format!(
                        "No next-run override remained for {}",
                        super::field(&result, "task")
                    ),
                ));
            }
            Kind::Restore => format!(
                "Restored regular schedule for {}",
                super::field(&result, "task")
            ),
            Kind::Resume => format!("Started resume for run {}", super::field(&result, "id")),
            Kind::Cancel => format!("Cancelled queued run {}", super::field(&result, "id")),
            Kind::Interrupt => return Ok(interrupt_result(&result)),
            Kind::Unblock => format!("Unblocked task {}", super::field(&result, "task_id")),
            Kind::Enable | Kind::Disable => unreachable!("schedule changes return after reload"),
        };
        Ok(Done(Success, message))
    }
}

fn interrupt_result(run: &Value) -> Outcome {
    use ui::Tone::{Success, Warning};

    // The origin has no Tern tab for a delegated run, even while it is running.
    if run["target"].is_null() {
        let id = super::field(run, "id");
        let message = if run["status"] == "interrupted" && run["awaiting_stop"] != true {
            // The origin can close a run after the offline grace period
            // without hearing back from the worker. Show its explanation.
            match run["summary"].as_str() {
                Some(summary) => format!("Run {id} marked interrupted: {summary}"),
                None => format!("Run {id} marked interrupted"),
            }
        } else {
            format!("Interrupt requested for run {id}; waiting for it to stop")
        };
        Outcome::Done(Success, message)
    } else if run["interrupt_sent"] == true {
        Outcome::Done(
            Success,
            "Interrupt sent; waiting for the run to stop".into(),
        )
    } else {
        Outcome::Done(
            Warning,
            "Interrupt recorded, but delivery is uncertain; check the Tern tab".into(),
        )
    }
}

async fn after_save(paths: &Paths, message: String) -> (ui::Tone, String) {
    match ipc::call_opt(paths, Command::Reload).await {
        Ok(Some(_)) => (ui::Tone::Success, format!("{message}; daemon reloaded")),
        Ok(None) => (
            ui::Tone::Success,
            format!("{message} on disk; applies at next daemon start"),
        ),
        Err(error) => (
            ui::Tone::Warning,
            format!("{message} on disk, but daemon reload failed: {error:#}"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeDelta;
    use serde_json::json;

    #[test]
    fn confirmation_never_downgrades_to_an_unguarded_request() {
        let task = json!({"id":"review", "enabled":true});
        let run = Action::from_event("Run-now", Some(&task), None, false, true).unwrap();
        assert!(run.reviewed(json!({"would_enqueue":true})).is_err());
        let mut value = json!({"task":task,"memory":{"source_run":"r1","decision":"Keep"}});
        assert!(Action::clear_memory(&value, true).is_none());
        value["memory"]["revision"] = json!(3);
        let reviewed = Action::clear_memory(&value, true).unwrap();
        value["memory"]["revision"] = json!(4);
        assert!(reviewed != Action::clear_memory(&value, true).unwrap());
        assert!(reviewed.prompt(None).contains("revision 3 from run r1"));
    }

    #[test]
    fn live_attention_is_not_a_stopped_run() {
        let mut run = json!({"status":"attention", "worktree":"/tmp/run", "native_session": {"value":"session"}});
        assert!(run_kinds(&run) == [Kind::Interrupt]);
        run["finished_at"] = json!("2026-01-01T00:00:00Z");
        assert!(run_kinds(&run) == [Kind::Resume, Kind::Unblock]);
        run["released"] = json!(true);
        assert!(run_kinds(&run) == [Kind::Resume]);
        run["awaiting_stop"] = json!(true);
        assert!(run_kinds(&run).is_empty());
    }

    #[test]
    fn an_unconfirmed_assignment_never_offers_resume_in_the_dashboard_or_attention() {
        let mut run = json!({"status":"interrupted", "worktree":"/tmp/run",
            "native_session":{"value":"session"}, "resume_blocked":true});
        assert_eq!(commands(&run, true), ["clear"]);
        assert!(run_kinds(&run) == [Kind::Unblock]);
        run["released"] = json!(true);
        assert!(commands(&run, true).is_empty());
        assert!(run_commands(&run).next().is_none());
    }

    #[test]
    fn an_interrupt_request_is_not_confirmation_that_the_run_stopped() {
        let message = |run: &Value| match interrupt_result(run) {
            Outcome::Done(ui::Tone::Success, message) => message,
            _ => panic!("expected a successful interrupt request"),
        };
        for status in ["working", "attention"] {
            let run = json!({"id":"r1", "target":null, "worker_id":"studio", "status":status});
            assert!(message(&run).contains("Interrupt requested for run r1"));
        }
        let mut run = json!({"id":"r2", "target":null, "status":"interrupted"});
        assert_eq!(message(&run), "Run r2 marked interrupted");
        run["summary"] = json!("worker studio is offline; stop not confirmed");
        assert!(message(&run).contains("stop not confirmed"));
        run["awaiting_stop"] = json!(true);
        assert!(message(&run).contains("waiting"));
        run["target"] = json!("tab");
        assert!(matches!(
            interrupt_result(&run),
            Outcome::Done(ui::Tone::Warning, _)
        ));
        run["interrupt_sent"] = json!(true);
        assert!(message(&run).contains("Interrupt sent"));
    }

    #[test]
    fn cancellation_and_interruption_are_distinct() {
        assert!(run_kinds(&json!({"status":"queued"})) == [Kind::Cancel]);
        assert!(run_kinds(&json!({"status":"working"})) == [Kind::Interrupt]);
        assert!(run_kinds(&json!({"status":"success"})).is_empty());
    }

    #[test]
    fn a_disabled_task_offers_enable_first_and_manual_run_alongside_it() {
        let task = json!({"id": "job", "enabled": false});
        let row = task_buttons(&task, false, false, false);
        let [enable, run, ..] = row.child_nodes() else {
            panic!("both actions must be visible without opening a menu");
        };
        assert_eq!(enable.kind(), "button");
        assert_eq!(enable.props()["text"], "Enable");
        assert_eq!(enable.props()["variant"], "primary");
        assert_eq!(enable.props()["keys"], json!(["e"]));
        assert!(!enable.props().contains_key("disabled"));
        assert_eq!(run.kind(), "button");
        assert_eq!(run.props()["text"], "Run now");
        assert_eq!(run.props()["variant"], "default");
        assert_eq!(run.props()["keys"], json!(["r"]));
        assert_eq!(run.props()["disabled"], OFFLINE);
        let online = task_buttons(&task, false, true, false);
        assert!(!online.child_nodes()[1].props().contains_key("disabled"));
    }

    #[test]
    fn poll_only_rejects_even_stale_reschedule_commands_without_hiding_manual_controls() {
        let mut task = json!({"id": "queue", "enabled": true, "poll_interval_secs": 60});
        assert!(schedule_commands(&task, true).next().is_none());
        for key in ["Delay-30m", "Delay-1h", "Delay-1d", "Restore-schedule"] {
            assert!(Action::from_event(key, Some(&task), None, true, true).is_none());
        }
        assert!(Action::at(&task, Utc::now(), true).is_none());
        assert!(Action::delay(&task, 30, true).is_none());
        assert!(Action::restore(&task, true, true).is_none());
        let row = task_buttons(&task, true, true, false);
        assert!(row.child_nodes().iter().all(|node| node.kind() == "button"));
        for key in ["Run-now", "Disable"] {
            assert!(Action::from_event(key, Some(&task), None, false, true).is_some());
        }
        task["rrule"] = json!("FREQ=DAILY");
        task["dtstart"] = json!("2026-01-01T09:00:00");
        assert!(Action::delay(&task, 30, true).is_some());
        assert!(Action::restore(&task, true, true).is_some());
    }

    #[test]
    fn task_menu_separates_disable_from_rescheduling() {
        let task = json!({"id": "job", "enabled": true});
        let row = task_buttons(&task, true, true, true);
        let run = &row.child_nodes()[0];
        let menu = row
            .child_nodes()
            .iter()
            .find(|node| node.kind() == "menu")
            .unwrap();
        assert_eq!(run.props()["text"], "Run now");
        assert_eq!(run.props()["variant"], "primary");
        assert_eq!(menu.kind(), "menu");
        assert_eq!(menu.props()["text"], "More actions");
        let entries = menu.props()["items"].as_array().unwrap();
        let [
            header,
            delay_30,
            delay_60,
            delay_day,
            restore,
            separator,
            disable,
        ] = entries.as_slice()
        else {
            panic!("expected a reschedule group followed by a separated Disable item");
        };
        assert_eq!(header["header"], "Next run from now");
        assert_eq!(separator, "-");
        assert_eq!(disable["label"], "Disable");
        assert_eq!(disable["danger"], true);
        assert_eq!(disable["keys"], json!(["e"]));
        for (entry, label) in [
            (delay_30, "In 30m"),
            (delay_60, "In 1h"),
            (delay_day, "In 1d"),
            (restore, "Restore schedule"),
        ] {
            assert_eq!(entry["label"], label);
            assert!(
                Action::from_event(entry["id"].as_str().unwrap(), Some(&task), None, true, true)
                    .is_some()
            );
        }
    }

    #[test]
    fn run_shortcuts_only_target_actions_available_for_the_current_run() {
        let queued = json!({"status": "queued"});
        let working = json!({"status": "working"});
        let failed = json!({
            "status": "failed", "finished_at": "2026-01-01T00:00:00Z",
            "worktree": "/tmp/run", "native_session": {"value": "session"}
        });
        for (run, hints, keys) in [
            (
                &queued,
                vec![("x", "Cancel run")],
                [None, Some("Cancel-run"), None],
            ),
            (
                &working,
                vec![("x", "Interrupt")],
                [None, Some("Interrupt"), None],
            ),
            (
                &failed,
                vec![("r", "Resume"), ("u", "Unblock task")],
                [Some("Resume"), None, Some("Unblock-task")],
            ),
        ] {
            assert_eq!(run_shortcut_hints(run, true), hints);
            assert!(run_shortcut_hints(run, false).is_empty());
            for (key, action) in ["r", "x", "u"].into_iter().zip(keys) {
                assert_eq!(run_shortcut_key(run, key, true), action);
                assert_eq!(run_shortcut_key(run, key, false), None);
            }
            let row = run_buttons(run, true, false);
            assert_eq!(row.child_nodes().len(), hints.len());
            for (button, (key, label)) in row.child_nodes().iter().zip(hints) {
                assert_eq!(button.kind(), "button");
                assert_eq!(button.props()["text"], label);
                assert_eq!(button.props()["keys"], json!([key]));
            }
        }
    }

    #[test]
    fn offline_task_actions_only_allow_configuration_changes() {
        let enabled = json!({"id": "job", "enabled": true});
        let disabled = json!({"id": "job", "enabled": false});
        for key in [
            "Run-now",
            "Delay-30m",
            "Delay-1h",
            "Delay-1d",
            "Restore-schedule",
        ] {
            assert!(
                Action::from_event(key, Some(&enabled), None, true, true).is_some(),
                "{key}"
            );
            assert!(
                Action::from_event(key, Some(&enabled), None, true, false).is_none(),
                "{key}"
            );
        }
        assert!(Action::from_event("Run-now", Some(&disabled), None, false, false).is_none());
        assert!(
            Action::from_event("Disable", Some(&enabled), None, true, false)
                .unwrap()
                .dangerous()
        );
        assert!(
            !Action::from_event("Enable", Some(&disabled), None, false, false)
                .unwrap()
                .dangerous()
        );
        assert!(Action::from_event("Enable", Some(&enabled), None, true, false).is_none());
        assert!(Action::from_event("Disable", Some(&disabled), None, false, false).is_none());
    }

    #[test]
    fn restore_requires_both_an_enabled_task_and_an_override() {
        let enabled = json!({"id": "job", "enabled": true});
        let disabled = json!({"id": "job", "enabled": false});
        assert!(Action::from_event("Restore-schedule", Some(&enabled), None, true, true).is_some());
        assert!(
            Action::from_event("Restore-schedule", Some(&enabled), None, false, true).is_none()
        );
        assert!(
            Action::from_event("Restore-schedule", Some(&disabled), None, true, true).is_none()
        );
    }

    #[test]
    fn a_picked_time_is_allowed_where_a_delay_is_and_never_from_a_button() {
        let enabled = json!({"id": "job", "enabled": true});
        let disabled = json!({"id": "job", "enabled": false});
        let at = Utc::now() + TimeDelta::days(2);

        assert!(Action::at(&disabled, at, true).is_none());
        assert!(Action::at(&enabled, at, false).is_none());
        assert!(Action::at(&json!({"enabled": true}), at, true).is_none());
        let action = Action::at(&enabled, at, true).unwrap();
        assert!(!action.dangerous());
        assert!(matches!(
            action.preview_request(),
            Some(Command::PreviewReschedule { due_at: Some(due), .. }) if due == at
        ));
        // A different instant is a different action, even for the same task.
        assert!(action != Action::at(&enabled, at + TimeDelta::minutes(1), true).unwrap());
        // Its label is no key of the lists that buttons and shortcuts share.
        assert!(Action::from_event("Set-next-run", Some(&enabled), None, true, true).is_none());
    }

    #[test]
    fn offline_run_actions_do_not_open_confirmations() {
        let queued = json!({"id": "queued", "status": "queued", "segment": 0});
        let working = json!({"id": "working", "status": "working", "segment": 0});
        let failed = json!({
            "id": "failed", "status": "failed", "segment": 0,
            "worktree": "/tmp/run", "native_session": {"value": "session"}
        });
        for (key, run) in [
            ("Cancel-run", &queued),
            ("Interrupt", &working),
            ("Resume", &failed),
            ("Unblock-task", &failed),
        ] {
            assert!(
                Action::from_event(key, None, Some(run), false, true).is_some(),
                "{key}"
            );
            assert!(
                Action::from_event(key, None, Some(run), false, false).is_none(),
                "{key}"
            );
        }
    }
}
