//! Build confirmations from guarded reads. A rejected write can only produce a new review.
use super::{
    Action, Command, CommandError, ErrorCode, Kind, MemoryGuard, Operation, Paths, cli, ipc, models,
};
use crate::{
    cli::tern::{
        checks, dashboard_config, detail, field, format_duration, local_time_tz, timestamp,
    },
    model::{ManualGuard, ReschedulePreview, RunGuard},
};
use chrono::{DateTime, TimeDelta, Utc};
use eyre::{Result, bail, ensure, eyre};
use serde_json::Value;
use tern_sdk::ui::Tone;

#[derive(PartialEq)]
pub(super) enum Review {
    Run {
        guard: ManualGuard,
        details: Value,
        editor: Option<models::Editor>,
        /// The only worker that may execute the run; `None` follows the task.
        worker: Option<String>,
    },
    Schedule(ReschedulePreview),
}

pub(in crate::cli::tern) enum Outcome {
    Done(Tone, String),
    Queued { id: String, warning: Option<String> },
    Changed(Box<Conflict>),
}

pub(in crate::cli::tern) struct Conflict {
    pub title: String,
    pub changes: Vec<Change>,
    pub message: String,
    pub latest: Option<Action>,
}

pub(in crate::cli::tern) struct Change {
    pub label: String,
    pub before: String,
    pub after: String,
}

impl Change {
    pub(super) fn new(
        label: impl Into<String>,
        before: impl Into<String>,
        after: impl Into<String>,
    ) -> Self {
        Self {
            label: label.into(),
            before: before.into(),
            after: after.into(),
        }
    }
}

impl Action {
    pub(in crate::cli::tern) fn preview_request(&self) -> Option<Command> {
        let Operation::Control { kind, id, .. } = &self.0 else {
            return None;
        };
        let due_at = match kind {
            Kind::Run => {
                return Some(Command::RunPreview {
                    task_id: id.clone(),
                });
            }
            Kind::Delay(minutes) => Some(Utc::now() + TimeDelta::minutes(*minutes)),
            Kind::At(at) => Some(*at),
            Kind::Restore => None,
            _ => return None,
        };
        Some(Command::PreviewReschedule {
            task_id: id.clone(),
            due_at,
        })
    }

    pub(in crate::cli::tern) fn reviewed(mut self, mut value: Value) -> Result<Self> {
        let Operation::Control { kind, review, .. } = &mut self.0 else {
            bail!("This action does not support preview.");
        };
        *review = Some(Box::new(match kind {
            Kind::Run => {
                ensure!(
                    value["would_enqueue"] == true,
                    "The daemon did not confirm this run can queue."
                );
                let guard = serde_json::from_value(value["guard"].take()).map_err(|_| {
                    eyre!("The daemon did not return a run guard. Restart it and review the task again.")
                })?;
                Review::Run {
                    guard,
                    details: value,
                    editor: None,
                    worker: None,
                }
            }
            Kind::Delay(_) | Kind::At(_) | Kind::Restore => {
                let plan: ReschedulePreview = serde_json::from_value(value)?;
                match kind {
                    Kind::Restore => ensure!(
                        plan.current_override.is_some(),
                        "No schedule override to restore."
                    ),
                    Kind::At(at) => ensure!(
                        plan.proposed_at == Some(*at),
                        "The proposed time differs from the selected time."
                    ),
                    _ => ensure!(
                        plan.proposed_at.is_some(),
                        "The daemon did not return a new run time."
                    ),
                }
                Review::Schedule(plan)
            }
            _ => bail!("This action does not support preview."),
        }));
        Ok(self)
    }

    pub(super) fn review(&self) -> Option<&Review> {
        match &self.0 {
            Operation::Control { review, .. } => review.as_deref(),
            _ => None,
        }
    }

    pub(super) fn review_mut(&mut self) -> Option<&mut Review> {
        match &mut self.0 {
            Operation::Control { review, .. } => review.as_deref_mut(),
            _ => None,
        }
    }

    pub(in crate::cli::tern) fn manual_preview(&self) -> Option<&Value> {
        match self.review()? {
            Review::Run { details, .. } => Some(details),
            _ => None,
        }
    }

    pub(in crate::cli::tern) fn schedule(&self) -> Option<&ReschedulePreview> {
        match self.review()? {
            Review::Schedule(plan) => Some(plan),
            _ => None,
        }
    }

    pub(in crate::cli::tern) fn accepts_reason(&self) -> bool {
        matches!(
            self.0,
            Operation::Control {
                kind: Kind::Delay(_) | Kind::At(_),
                ..
            }
        )
    }

    pub(in crate::cli::tern) async fn execute(
        self,
        paths: &Paths,
        reason: Option<String>,
    ) -> Result<Outcome> {
        let error = match self.apply(paths, reason).await {
            Ok(result) => return Ok(result),
            Err(error) => error,
        };
        if !matches!(
            error.downcast_ref::<CommandError>().map(|e| e.code),
            Some(ErrorCode::StateChanged)
        ) {
            return Err(error);
        }
        let title = match self.target() {
            Some(id) => format!("{} · {id}", self.label()),
            None => self.label().to_owned(),
        };
        let mut changes = Vec::new();
        let (latest, message) = match self.compare(paths, &mut changes).await {
            Ok(Some(action)) => (Some(action), "Nothing was submitted again. Review the latest values before confirming.".into()),
            Ok(None) => (None, "This action is no longer available. Review the current state before choosing another action.".into()),
            Err(read) => (None, format!("{error:#} Cannot prepare a new confirmation: {read:#}")),
        };
        Ok(Outcome::Changed(Box::new(Conflict {
            title,
            changes,
            message,
            latest,
        })))
    }

    async fn compare(self, paths: &Paths, changes: &mut Vec<Change>) -> Result<Option<Self>> {
        match self.0 {
            Operation::Control {
                kind,
                id,
                review: Some(before),
                ..
            } => {
                let action = Self(Operation::Control {
                    kind,
                    id,
                    expected: None,
                    review: None,
                });
                let request = action.preview_request().expect("reviewed action");
                let result = ipc::call(paths, request).await;
                if let (Err(error), Review::Schedule(old)) = (&result, before.as_ref())
                    && error.downcast_ref::<CommandError>().is_some()
                    && let Ok(snapshot) = detail::task_snapshot(paths, action.target().unwrap())
                {
                    changes.push(Change::new(
                        "Next run",
                        time(old.current_at),
                        time(timestamp(&snapshot["next_run"]["at"])),
                    ));
                }
                let mut next = action.reviewed(result?)?;
                match (*before, next.review_mut().unwrap()) {
                    (
                        Review::Run {
                            guard: old,
                            details: a,
                            editor,
                            worker,
                        },
                        Review::Run {
                            guard: new,
                            details: b,
                            editor: updated,
                            worker: kept,
                        },
                    ) => {
                        *updated = editor.map(|form| form.rebase_run(&a, b));
                        *kept = worker.filter(|worker| models::offers_worker(b, worker));
                        for (name, first, last) in old.changes(new) {
                            let (label, key) = match name {
                                "timeout" => (name, "timeout_secs"),
                                // `workers` in the preview is a live list of candidates.
                                "workers" => ("Preferred workers", "preferred_workers"),
                                "delegation.placement" => ("Placement", "placement"),
                                _ => (name, name),
                            };
                            if a.get(key) != b.get(key) {
                                changes.push(Change::new(
                                    label,
                                    preview_value(&a, key),
                                    preview_value(b, key),
                                ));
                            } else {
                                // Prompts and shell commands never travel with a preview.
                                let version =
                                    |hash: &str| hash.chars().take(12).collect::<String>();
                                changes.push(Change::new(
                                    format!("{name} version"),
                                    first.map_or_else(|| "Unknown".into(), version),
                                    last.map_or_else(|| "Unknown".into(), version),
                                ));
                            }
                        }
                    }
                    (Review::Schedule(old), Review::Schedule(new)) => {
                        compare_schedule(&old, new, changes)
                    }
                    _ => unreachable!("the action kind selects its review"),
                }
                Ok(Some(next))
            }
            Operation::Control {
                kind,
                id,
                expected: Some(guard),
                ..
            } => {
                let run = ipc::call(paths, Command::RunState { run_id: id.clone() }).await?;
                ensure!(run["id"] == id, "The returned run does not match {id}.");
                let RunGuard(status, segment) = guard;
                changes.push(Change::new(
                    "Status",
                    serde_json::to_value(status)?.as_str().unwrap_or("Unknown"),
                    field(&run, "status"),
                ));
                changes.push(Change::new(
                    "Segment",
                    segment.map_or_else(|| "Unknown".into(), |n| n.to_string()),
                    field(&run, "segment"),
                ));
                // Never turn a rejected queue cancellation into an interrupt of a live run.
                Ok(Self::from_event(kind.key(), None, Some(&run), false, true))
            }
            Operation::ClearMemory {
                task_id,
                expected,
                memory,
            } => {
                let (config, _) = dashboard_config(paths)?;
                let task = cli::configured_task(&config, &task_id)?;
                let saved = cli::task_store(paths)?
                    .map(|store| store.memory_snapshot(task))
                    .transpose()?
                    .flatten();
                let describe = |guard: &MemoryGuard| {
                    format!("revision {} from run {}", guard.revision, guard.source_run)
                };
                let Some(saved) = saved else {
                    changes.push(Change::new(
                        "Memory",
                        describe(&expected),
                        "No saved memory",
                    ));
                    return Ok(None);
                };
                let latest = MemoryGuard {
                    source_run: saved.value.source_run,
                    revision: saved
                        .revision
                        .ok_or_else(|| eyre!("Missing memory revision"))?,
                };
                let current = saved.value.memory;
                changes.push(Change::new(
                    "Memory",
                    describe(&expected),
                    describe(&latest),
                ));
                changed_text(changes, "Decision", &memory.decision, &current.decision);
                changed_text(
                    changes,
                    "Next check",
                    &memory.next_check,
                    &current.next_check,
                );
                if memory.watch != current.watch {
                    changes.push(Change::new(
                        "Watch",
                        memory.watch.join("\n"),
                        current.watch.join("\n"),
                    ));
                }
                Ok(Some(Self(Operation::ClearMemory {
                    task_id,
                    expected: latest,
                    memory: Box::new(current),
                })))
            }
            Operation::CancelFollowUp { check, reservation } => {
                let (config, _) = dashboard_config(paths)?;
                let task = cli::configured_task(&config, &check.task_id)?;
                let latest = cli::task_store(paths)?
                    .map(|store| store.follow_up_reservations(task))
                    .transpose()?
                    .unwrap_or_default()
                    .into_iter()
                    .find(|entry| entry.check.key == check.key);
                let label = format!("Follow-up {}", check.key);
                let Some(entry) = latest else {
                    changes.push(Change::new(
                        label,
                        local_time_tz(check.due_at),
                        "No pending reservation",
                    ));
                    return Ok(None);
                };
                let current = entry
                    .reservation
                    .ok_or_else(|| eyre!("Missing reservation ID"))?;
                let next = entry.check;
                changes.push(Change::new(
                    label,
                    local_time_tz(check.due_at),
                    local_time_tz(next.due_at),
                ));
                changed_text(
                    changes,
                    checks::REQUESTED_BECAUSE,
                    &check.reason,
                    &next.reason,
                );
                changed_text(changes, "Source run", &check.source_run, &next.source_run);
                changed_text(
                    changes,
                    "Ref",
                    check.reference.as_deref().unwrap_or_default(),
                    next.reference.as_deref().unwrap_or_default(),
                );
                if check.expires_at != next.expires_at {
                    changes.push(Change::new(
                        "Expires",
                        local_time_tz(check.expires_at),
                        local_time_tz(next.expires_at),
                    ));
                }
                changes.push(Change::new("Reservation", reservation, &current));
                Ok(Some(Self(Operation::CancelFollowUp {
                    check: Box::new(next),
                    reservation: current,
                })))
            }
            Operation::SaveModels { task_id, edit } => {
                let edit = edit.rebase(paths, &task_id, changes)?;
                Ok(Some(Self(Operation::SaveModels { task_id, edit })))
            }
            Operation::ResumeDispatch(recovery) => {
                let status = ipc::call(paths, Command::Status).await?;
                let latest = recovery.latest(&status);
                changes.push(Change::new(
                    recovery.target(),
                    recovery.description(),
                    latest
                        .as_ref()
                        .map_or_else(|| "Not suspended".into(), |r| r.description()),
                ));
                Ok(latest.map(Self::resume_dispatch))
            }
            Operation::RetryCleanup { run_id, worktree } => {
                let row = ipc::call(
                    paths,
                    Command::CleanupInspect {
                        run_id: run_id.clone(),
                    },
                )
                .await?;
                ensure!(
                    row["id"] == run_id,
                    "The cleanup record does not match {run_id}."
                );
                changes.push(Change::new("Worktree", worktree, field(&row, "worktree")));
                if row["retryable"] != true {
                    changes.push(Change::new(
                        "Cleanup",
                        "Ready for retry",
                        field(&row, "reason"),
                    ));
                    return Ok(None);
                }
                Ok(Self::retry_cleanup(&row))
            }
            // The three timing fields are one proposal. Never merge a stale
            // mode switch with a different schedule or detector.
            Operation::SaveTiming { .. }
            | Operation::Control { .. }
            | Operation::TestNotification => Ok(None),
        }
    }
}

fn preview_value(row: &Value, key: &str) -> String {
    match (key, &row[key]) {
        ("preferred_workers", Value::Array(names)) => names
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(", "),
        ("timeout_secs", value) => value
            .as_u64()
            .map_or_else(|| field(row, key), format_duration),
        _ => field(row, key),
    }
}

fn changed_text(changes: &mut Vec<Change>, label: &str, before: &str, after: &str) {
    if before != after {
        changes.push(Change::new(label, before, after));
    }
}

fn time(at: Option<DateTime<Utc>>) -> String {
    at.map_or_else(|| "No scheduled run".into(), local_time_tz)
}

fn compare_schedule(old: &ReschedulePreview, new: &ReschedulePreview, changes: &mut Vec<Change>) {
    changes.push(Change::new(
        "Next run",
        time(old.current_at),
        time(new.current_at),
    ));
    if old.timezone != new.timezone {
        changes.push(Change::new("Timezone", &old.timezone, &new.timezone));
    }
    if old.current_override != new.current_override {
        let describe = |plan: &ReschedulePreview| match &plan.current_override {
            Some(value) => format!(
                "{} · {}",
                value.created_at.to_rfc3339(),
                value.reason.as_deref().unwrap_or("No reason")
            ),
            None => "Regular schedule".into(),
        };
        changes.push(Change::new("Override", describe(old), describe(new)));
    }
    if old.skipped != new.skipped || old.more_skipped != new.more_skipped {
        let skipped = |plan: &ReschedulePreview| {
            let mut times = plan
                .skipped
                .iter()
                .copied()
                .map(local_time_tz)
                .collect::<Vec<_>>();
            if plan.more_skipped {
                times.push("and more".into());
            }
            if times.is_empty() {
                "None".into()
            } else {
                times.join(", ")
            }
        };
        changes.push(Change::new(
            "Skipped occurrences",
            skipped(old),
            skipped(new),
        ));
    }
}
