//! The same list drives buttons, keyboard shortcuts and eligibility checks.
use crate::{
    cli, ipc,
    model::{Command, RunStatus},
    paths::Paths,
};
use chrono::{TimeDelta, Utc};
use eyre::{Result, bail};
use serde::Deserialize;
use serde_json::Value;
use tern_sdk::{Node, ui};

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Run,
    Enable,
    Disable,
    Delay(i64),
    Restore,
    Resume,
    Cancel,
    Interrupt,
    Clear,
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
            Self::Restore => "Regular schedule",
            Self::Resume => "Resume",
            Self::Cancel => "Cancel run",
            Self::Interrupt => "Interrupt",
            Self::Clear => "Clear",
        }
    }
}

#[derive(PartialEq)]
pub(super) struct Action {
    kind: Kind,
    id: String,
    segment: Option<u64>,
}

fn task_kinds(task: &Value) -> &'static [Kind] {
    use Kind::*;
    if task["enabled"] == true {
        &[Run, Disable, Delay(30), Delay(60), Delay(1440), Restore]
    } else {
        &[Run, Enable]
    }
}

fn run_kinds(run: &Value) -> Vec<Kind> {
    use RunStatus::*;
    let mut actions = Vec::new();
    if run["awaiting_stop"] == true {
        return actions;
    }
    let Ok(status) = RunStatus::deserialize(&run["status"]) else {
        return actions;
    };
    match status {
        Queued => actions.push(Kind::Cancel),
        Starting | Working | Attention if run["finished_at"].is_null() => {
            if run["tab_closed"] != true {
                actions.push(Kind::Interrupt);
            }
        }
        Failed | Interrupted | TimedOut | Unknown | Attention => {
            if !run["native_session"].is_null() && !run["worktree"].is_null() {
                actions.push(Kind::Resume);
            }
            if run["released"] != true {
                actions.push(Kind::Clear);
            }
        }
        _ => (),
    }
    actions
}

fn buttons(kinds: &[Kind]) -> Node<()> {
    let mut row = ui::row().gap("sm").wrap(true);
    for kind in kinds {
        let label = kind.label();
        let button = ui::button(label).key(label.replace(' ', "-")).on_click(());
        row = row.child(match kind {
            Kind::Run | Kind::Resume => button.variant("primary"),
            Kind::Cancel | Kind::Interrupt => button.variant("danger"),
            _ => button,
        });
    }
    row.into()
}

pub(super) fn task_buttons(task: &Value) -> Node<()> {
    buttons(task_kinds(task))
}
pub(super) fn run_buttons(run: &Value) -> Node<()> {
    buttons(&run_kinds(run))
}

impl Action {
    pub(super) fn from_event(key: &str, task: Option<&Value>, run: Option<&Value>) -> Option<Self> {
        let label = key.replace('-', " ");
        let (target, kind) = if let Some(run) = run {
            (
                run,
                run_kinds(run).into_iter().find(|k| k.label() == label)?,
            )
        } else {
            let task = task?;
            (task, *task_kinds(task).iter().find(|k| k.label() == label)?)
        };
        Some(Self {
            kind,
            id: target["id"].as_str()?.into(),
            segment: target["segment"].as_u64(),
        })
    }

    pub(super) fn prompt(&self) -> String {
        let id = &self.id;
        match self.kind {
            Kind::Run => format!("Queue a manual run of {id} now?"),
            Kind::Enable => format!("Enable the schedule for {id}?"),
            Kind::Disable => format!(
                "Disable {id}? Queued scheduled runs and the next-run override will be cancelled."
            ),
            Kind::Delay(minutes) => format!(
                "Run {id} in {}? Earlier scheduled occurrences will be skipped.",
                humantime::format_duration(std::time::Duration::from_secs(minutes as u64 * 60))
            ),
            Kind::Restore => format!("Remove the next-run override for {id}?"),
            Kind::Resume => format!("Resume {id} with a new time budget?"),
            Kind::Cancel => format!("Cancel queued run {id}?"),
            Kind::Interrupt => format!("Interrupt {id}? Its conversation and work will be kept."),
            Kind::Clear => format!("Release the task blocked by {id} so it can run again?"),
        }
    }

    pub(super) async fn execute(self, paths: &Paths) -> Result<String> {
        let id = self.id;
        let command = match self.kind {
            Kind::Enable | Kind::Disable => {
                cli::write_enabled(&id, self.kind == Kind::Enable, paths)?;
                return Ok(match ipc::call_opt(paths, Command::Reload).await {
                    Ok(Some(_)) => format!("Saved {id} and reloaded daemon"),
                    Ok(None) => format!("Saved {id}; applies at next daemon start"),
                    Err(e) => format!("Saved {id}, but daemon reload failed: {e:#}"),
                });
            }
            Kind::Run => Command::Run { task_id: id },
            Kind::Delay(_) | Kind::Restore => Command::Reschedule {
                task_id: id,
                reason: None,
                due_at: match self.kind {
                    Kind::Delay(minutes) => Some(Utc::now() + TimeDelta::minutes(minutes)),
                    _ => None,
                },
            },
            kind => {
                // A queued cancellation must not become an interrupt if the run started while confirming.
                let shown = ipc::call(paths, Command::Show { run_id: id.clone() }).await?;
                let run = &shown["run"];
                if run["segment"].as_u64() != self.segment || !run_kinds(run).contains(&kind) {
                    bail!("Run {id} changed; action cancelled");
                }
                match kind {
                    Kind::Resume => Command::Resume { run_id: id },
                    Kind::Clear => Command::Clear { run_id: id },
                    _ => Command::Interrupt {
                        run_id: id,
                        expected: Some((
                            RunStatus::deserialize(&run["status"])?,
                            u32::deserialize(&run["segment"])?,
                        )),
                    },
                }
            }
        };
        let result = ipc::call(paths, command).await?;
        Ok(match self.kind {
            Kind::Interrupt if result["interrupt_sent"] != true && !result["target"].is_null() => {
                "Interrupt delivery uncertain; check the Tern tab".into()
            }
            Kind::Run => format!("Queued run {}", super::field(&result, "id")),
            _ => format!("{} · request accepted", self.kind.label()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn live_attention_is_not_a_stopped_run() {
        let mut run = json!({"status":"attention", "worktree":"/tmp/run", "native_session": {"value":"session"}});
        assert!(run_kinds(&run) == [Kind::Interrupt]);
        run["finished_at"] = json!("2026-01-01T00:00:00Z");
        assert!(run_kinds(&run) == [Kind::Resume, Kind::Clear]);
        run["released"] = json!(true);
        assert!(run_kinds(&run) == [Kind::Resume]);
        run["awaiting_stop"] = json!(true);
        assert!(run_kinds(&run).is_empty());
    }

    #[test]
    fn cancellation_and_interruption_are_distinct() {
        assert!(run_kinds(&json!({"status":"queued"})) == [Kind::Cancel]);
        assert!(run_kinds(&json!({"status":"working"})) == [Kind::Interrupt]);
        assert!(run_kinds(&json!({"status":"success"})).is_empty());
    }
}
