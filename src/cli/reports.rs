use super::{ListCmd, WaitCmd, offline_store, report, task_data, task_json, task_next, tern};
use crate::{
    ipc,
    model::{Command, CommandError, ErrorCode, RunStatus},
    paths::Paths,
};
use chrono::Utc;
use eyre::{Result, eyre};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;

pub(super) async fn attention(paths: &Paths, all: bool) -> Result<Value> {
    if let Some(status) = ipc::call_opt(paths, Command::Status).await? {
        let runs = status["runs"]
            .as_array()
            .ok_or_else(|| eyre!("missing runs in daemon status"))?;
        return Ok(tern::attention_rows(runs, true, all));
    }
    if !paths.database.try_exists()? {
        return Ok(json!([]));
    }
    let runs = offline_store(paths)?
        .tracked()?
        .into_iter()
        .map(serde_json::to_value)
        .collect::<serde_json::Result<Vec<_>>>()?;
    Ok(tern::attention_rows(&runs, false, all))
}

pub(super) fn select_fields(value: &mut Value, fields: &str) -> Result<()> {
    let map = value
        .as_object_mut()
        .ok_or_else(|| eyre!("fields require an object"))?;
    let mut keep = serde_json::Map::new();
    for name in fields.split(',').map(str::trim) {
        if keep.contains_key(name) {
            continue;
        }
        let field = map.remove(name).ok_or_else(|| {
            CommandError::new(
                ErrorCode::InvalidArguments,
                format!("unknown field '{name}'"),
            )
        })?;
        keep.insert(name.into(), field);
    }
    *map = keep;
    Ok(())
}

pub(super) fn tasks(paths: &Paths, cmd: ListCmd) -> Result<Value> {
    let (config, overrides) = task_data(paths)?;
    let fields = cmd.fields.as_deref().unwrap_or_else(|| {
        if config
            .tasks
            .values()
            .any(|task| task.poll_interval_secs.is_some())
        {
            "id,enabled,model,next_run,has_schedule,poll_interval_secs,last_status,source"
        } else {
            "id,enabled,model,next_run,last_status,source"
        }
    });
    let wants = |field| fields.split(',').any(|name| name.trim() == field);
    let last = wants("last_status");
    let freshness = wants("freshness");
    let store = if last || freshness {
        super::task_store(paths)?
    } else {
        None
    };
    let latest = match &store {
        Some(store) if last => store.latest_runs(config.tasks.keys().map(String::as_str))?,
        _ => Default::default(),
    };
    let now = Utc::now();
    let mut tasks = serde_json::Map::new();
    let next = wants("next_run");
    let has_schedule = wants("has_schedule");
    let poll_interval = wants("poll_interval_secs");
    let rrule = wants("rrule");
    let dtstart = wants("dtstart");
    let include_override = wants("next_run_override");
    let summary_only = fields.split(',').map(str::trim).all(|key| {
        matches!(
            key,
            "id" | "enabled"
                | "model"
                | "next_run"
                | "has_schedule"
                | "poll_interval_secs"
                | "rrule"
                | "dtstart"
                | "last_status"
                | "freshness"
                | "source"
                | "next_run_override"
        )
    });
    for (id, task) in &config.tasks {
        let mut value = if summary_only {
            json!({
                "id": id, "enabled": task.enabled, "model": task.model,
                "source": config.sources.get(id).map(|p| super::source_label(paths, p)),
            })
        } else {
            task_json(task, &config, paths)
        };
        if has_schedule {
            value["has_schedule"] = task.has_schedule().into();
        }
        if poll_interval {
            value["poll_interval_secs"] = json!(task.poll_interval_secs);
        }
        if !summary_only {
            // Sparse task serialization must not make a requested column
            // unknown just because this particular task uses the default.
            value["loop_interval_secs"] = json!(task.loop_interval_secs);
            for key in [
                "max_poll_unchecked_secs",
                "max_poll_failures",
                "poll_windows",
                "loop_windows",
            ] {
                if value.get(key).is_none() {
                    value[key] = Value::Null;
                }
            }
        }
        if rrule {
            value["rrule"] = json!(task.has_schedule().then_some(&task.rrule));
        }
        if dtstart {
            value["dtstart"] = json!(task.has_schedule().then_some(&task.dtstart));
        }
        let scheduled = overrides.get(id).filter(|value| value.is_future_at(now));
        if next || freshness {
            let due = task_next(task, scheduled, now).0;
            if next {
                value["next_run"] = json!(due);
            }
            if freshness {
                value["freshness"] = serde_json::to_value(crate::store::freshness::snapshot(
                    store.as_ref(),
                    id,
                    task.enabled,
                    task.max_unchecked_secs,
                    due,
                    now,
                )?)?;
            }
        }
        if include_override {
            value["next_run_override"] = json!(scheduled);
        }
        if last {
            value["last_status"] = json!(latest.get(id).map(|run| &run.status));
        }
        select_fields(&mut value, fields)?;
        tasks.insert(id.clone(), value);
    }
    Ok(Value::Object(tasks))
}

/// Poll only the current record, never the accumulating snapshot log. A stop
/// is not settled while the daemon is still waiting for its acknowledgement.
async fn settled(paths: &Paths, id: &str) -> Result<(Value, RunStatus)> {
    loop {
        let request = Command::RunState {
            run_id: id.to_owned(),
        };
        let value = match ipc::call_opt(paths, request).await? {
            Some(run) => run,
            None => serde_json::to_value(
                offline_store(paths)?
                    .get(id)?
                    .ok_or_else(|| CommandError::run_not_found(id))?,
            )?,
        };
        let status = RunStatus::deserialize(&value["status"])?;
        if !status.holds_slot() && status != RunStatus::Queued && value["awaiting_stop"] != true {
            return Ok((value, status));
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

pub(super) async fn wait(paths: &Paths, command: WaitCmd, json: bool) -> Result<()> {
    let timeout = humantime::parse_duration(&command.timeout).map_err(|e| {
        CommandError::new(
            ErrorCode::InvalidArguments,
            format!("invalid --timeout: {e}"),
        )
    })?;
    let (run, status) = tokio::time::timeout(timeout, settled(paths, &command.run))
        .await
        .map_err(|_| {
            CommandError::new(
                ErrorCode::WaitTimeout,
                format!("wait for run {} exceeded {}", command.run, command.timeout),
            )
        })??;
    report(json, run)?;
    if status.is_success() {
        Ok(())
    } else if status == RunStatus::Attention {
        std::process::exit(4);
    } else {
        std::process::exit(1);
    }
}
