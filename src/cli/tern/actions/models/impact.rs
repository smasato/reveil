use super::{Paths, Values};
use crate::{
    cli::{self, tern::dashboard_config},
    model::{ManualGuard, Settings, Task},
    store::Store,
};
use chrono::{DateTime, Utc};
use eyre::Result;
use tern_sdk::ui::{self, Tone};

#[derive(Default)]
pub(super) struct Impact {
    continuity: Option<Continuity>,
    queue: Option<Queue>,
}

#[derive(Default)]
struct Continuity {
    memory: Option<String>,
    follow_up_keys: String,
}

#[derive(Default)]
struct Queue {
    definition: Option<(Task, Settings)>,
    runs: Vec<(String, Option<ManualGuard>)>,
    cancelled: String,
    unreadable: String,
}

impl Impact {
    pub(super) fn load(paths: &Paths, id: &str, current: Values<'_>, now: DateTime<Utc>) -> Self {
        let store = match cli::task_store(paths) {
            Ok(Some(store)) => store,
            Ok(None) => {
                return Self {
                    continuity: Some(Continuity::default()),
                    queue: Some(Queue::default()),
                };
            }
            Err(_) => return Self::default(),
        };
        let Ok((mut config, _)) = dashboard_config(paths) else {
            return Self::default();
        };
        let Some(task) = config.tasks.remove(id) else {
            return Self::default();
        };
        if task.model.as_deref() != current.model || task.thinking.as_deref() != current.thinking {
            // The configuration changed between loading the two snapshots.
            return Self::default();
        }
        Self {
            continuity: Continuity::load(&store, &task, now).ok(),
            queue: Queue::load(&store, task, config.settings).ok(),
        }
    }

    pub(super) fn update(&mut self, candidate: Values<'_>) {
        if let Some(queue) = &mut self.queue {
            queue.update(candidate);
        }
    }

    pub(super) fn controls(&self, sheet: ui::Overlay<()>) -> ui::Overlay<()> {
        let mut info = ui::kv().key("model-impact");
        let mut any = false;
        if let Some(continuity) = &self.continuity {
            if let Some(memory) = &continuity.memory {
                info = info.item("Task memory cleared", memory);
                any = true;
            }
            if !continuity.follow_up_keys.is_empty() {
                info = info.item("Follow-ups cancelled", &continuity.follow_up_keys);
                any = true;
            }
        } else {
            info = info.item("Saved context impact", "Unknown");
            any = true;
        }
        if let Some(queue) = &self.queue {
            if !queue.cancelled.is_empty() {
                info = info.item("Queued manual runs cancelled", &queue.cancelled);
                any = true;
            }
            if !queue.unreadable.is_empty() {
                info = info.item("Queued manual run impact unknown", &queue.unreadable);
                any = true;
            }
        } else {
            info = info.item("Queued manual run impact", "Unknown");
            any = true;
        }
        if any {
            sheet
                .child(ui::text("Impact on reload").tone(Tone::Warning))
                .child(info)
        } else {
            sheet.child(
                ui::text("No saved context or queued manual runs affected.").tone(Tone::Muted),
            )
        }
    }
}

impl Continuity {
    fn load(store: &Store, task: &Task, now: DateTime<Utc>) -> Result<Self> {
        let loss = store.execution_change_loss(task, now)?;
        let memory = loss.memory.map(|saved| match saved.revision {
            Some(revision) => format!("Revision {revision} from run {}", saved.source_run),
            None => format!("From run {}", saved.source_run),
        });
        Ok(Self {
            memory,
            follow_up_keys: loss.follow_up_keys.join(", "),
        })
    }
}

impl Queue {
    fn load(store: &Store, task: Task, settings: Settings) -> Result<Self> {
        let mut result = Self::default();
        let mut guarded = false;
        for run in store
            .queued(true)?
            .into_iter()
            .filter(|run| run.task_id == task.id)
        {
            match store.manual_guard(&run.id) {
                Ok(guard) => {
                    guarded |= guard.is_some();
                    result.runs.push((run.id, guard));
                }
                Err(_) => append(&mut result.unreadable, &run.id),
            }
        }
        result.definition = guarded.then_some((task, settings));
        Ok(result)
    }

    fn update(&mut self, candidate: Values<'_>) {
        let guard = self.definition.as_mut().map(|(task, settings)| {
            replace(&mut task.model, candidate.model);
            replace(&mut task.thinking, candidate.thinking);
            task.manual_guard(settings)
        });
        self.cancelled.clear();
        for (id, saved) in &self.runs {
            // The daemon retires missing guards as well as stale ones. Query
            // failures were kept separate and must not turn into cancellations.
            if saved.is_none() || saved.as_ref() != guard.as_ref() {
                append(&mut self.cancelled, id);
            }
        }
    }
}

fn append(list: &mut String, value: &str) {
    if !list.is_empty() {
        list.push_str(", ");
    }
    list.push_str(value);
}

fn replace(field: &mut Option<String>, value: Option<&str>) {
    if field.as_deref() != value {
        *field = value.map(str::to_owned);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::{FollowUp, Memory, RunRecord, RunStatus, TaskHold, TaskMemory},
        store::RunEvent,
    };
    use chrono::TimeDelta;
    use tern_sdk::View;

    #[test]
    fn model_impact_uses_pending_context_and_the_candidate_manual_guard() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::new(
            Some(root.path().join("config.toml")),
            Some(root.path().into()),
        )
        .unwrap();
        std::fs::write(
            &paths.config,
            r#"
[defaults]
repo = "/tmp"
base_branch = "main"
model = "provider/before"
thinking = "medium"
[tasks.job]
prompt = "Check updates"
dtstart = "2026-01-01T00:00:00"
rrule = "FREQ=DAILY"
enabled = true
follow_up = true
"#,
        )
        .unwrap();
        let config = crate::config::load(&paths.config).unwrap();
        let task = &config.tasks["job"];
        let now = DateTime::parse_from_rfc3339("2026-01-02T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let mut store = Store::open(&paths.database).unwrap();
        let mut run = queued_record(task, now);
        run.id = "source-run".into();
        run.status = RunStatus::Success;
        run.released = true;
        store.save(&run, "completed").unwrap();
        store
            .put_memory(
                task,
                &TaskMemory {
                    source_run: run.id.clone(),
                    updated_at: now,
                    memory: Memory {
                        decision: "Decision text is not exposed".into(),
                        ..Memory::default()
                    },
                },
            )
            .unwrap();
        let mut check = FollowUp {
            task_id: task.id.clone(),
            key: "pending-check".into(),
            due_at: now,
            expires_at: now + TimeDelta::hours(1),
            source_run: run.id.clone(),
            attempt: 1,
            reason: "Check progress".into(),
            reference: None,
        };
        store.put_follow_up(task, &check, now).unwrap();
        check.key = "expired-check".into();
        check.due_at = now - TimeDelta::hours(2);
        check.expires_at = now - TimeDelta::hours(1);
        store
            .put_follow_up(task, &check, now - TimeDelta::hours(3))
            .unwrap();
        store
            .put_hold(
                &task.id,
                &TaskHold {
                    pr: "https://example.test/held-pr".into(),
                    head: "reviewed-head".into(),
                    reason: "Waiting for review".into(),
                    source_run: run.id,
                    updated_at: now,
                },
            )
            .unwrap();

        let mut new_task = task.clone();
        new_task.model = Some("provider/after".into());
        for (id, definition) in [
            ("matching-candidate", &new_task),
            ("stale-guard", task),
            ("unreadable-guard", task),
        ] {
            let mut run = queued_record(task, now);
            run.id = id.into();
            store
                .save_event(
                    &run,
                    "manual queue",
                    RunEvent::ManualQueued {
                        guard: &definition.manual_guard(&config.settings),
                        settings: None,
                    },
                )
                .unwrap();
        }
        let mut run = queued_record(task, now);
        run.id = "missing-guard".into();
        store.save(&run, "old manual queue").unwrap();
        run.id = "scheduled-run".into();
        run.manual = false;
        store.save(&run, "scheduled queue").unwrap();
        drop(store);
        rusqlite::Connection::open(&paths.database).unwrap().execute(
            "UPDATE events SET data=json_set(data, '$.guard', 7) WHERE run_id='unreadable-guard'",
            [],
        ).unwrap();

        let mut impact = Impact::load(
            &paths,
            &task.id,
            Values {
                model: task.model.as_deref(),
                thinking: task.thinking.as_deref(),
            },
            now,
        );
        impact.update(Values {
            model: new_task.model.as_deref(),
            thinking: new_task.thinking.as_deref(),
        });
        let text = View::new()
            .layer([impact.controls(ui::overlay())])
            .plain(180);
        for expected in [
            "Revision",
            "source-run",
            "pending-check",
            "stale-guard",
            "missing-guard",
            "impact unknown",
            "unreadable-guard",
        ] {
            assert!(text.contains(expected), "missing {expected} in {text}");
        }
        for excluded in [
            "matching-candidate",
            "expired-check",
            "scheduled-run",
            "held-pr",
            "Decision text",
        ] {
            assert!(!text.contains(excluded), "unexpected {excluded} in {text}");
        }
    }

    fn queued_record(task: &Task, now: DateTime<Utc>) -> RunRecord {
        let mut run = crate::store::timeline::testing::run("", &task.id, now, RunStatus::Queued);
        run.manual = true;
        run.released = false;
        run
    }
}
