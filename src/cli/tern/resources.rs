//! Who holds the execution slots and the limited resources, and what keeps
//! each queued run from starting, as the daemon's `status` reports them.

use super::{EMPTY, items, status_label};
use serde_json::Value;
use std::collections::HashMap;
use tern_sdk::ui::{self, Column, MeterCell, TableRow, TextCell, Tone};

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}

fn short_id(id: &str) -> TextCell {
    let cut = id.len().saturating_sub(8);
    match id.get(cut..) {
        Some(suffix) if cut > 0 => TextCell::new(format!("…{suffix}")).title(id),
        _ => TextCell::new(id),
    }
}

/// The tasks of `runs`, given as (run ID, task), with the run IDs as the
/// tooltip. A task with several runs is named once.
fn tasks_cell<'a>(runs: impl Iterator<Item = (&'a str, &'a str)>) -> TextCell {
    let mut tasks: Vec<&str> = Vec::new();
    let mut ids: Vec<&str> = Vec::new();
    for (id, task) in runs {
        if !tasks.contains(&task) {
            tasks.push(task);
        }
        ids.push(id);
    }
    if ids.is_empty() {
        TextCell::new(EMPTY)
    } else {
        TextCell::new(tasks.join(", ")).title(ids.join(", "))
    }
}

/// The run and task of each entry of a resource's `holders` or `waiting`.
fn refs(list: &Value) -> impl Iterator<Item = (&str, &str)> {
    items(list)
        .iter()
        .map(|entry| (text(entry, "run"), text(entry, "task")))
}

fn capacity_row(
    id: &str,
    name: &str,
    held: u64,
    limit: u64,
    holders: TextCell,
    waiting: TextCell,
) -> TableRow {
    // Work a human resumed in its tab can exceed a limit.
    let tone = match held.cmp(&limit) {
        std::cmp::Ordering::Less => Tone::Success,
        std::cmp::Ordering::Equal => Tone::Warning,
        std::cmp::Ordering::Greater => Tone::Error,
    };
    let fill = if held >= limit {
        1.
    } else {
        held as f64 / limit as f64
    };
    TableRow::new(id)
        .cell("name", name)
        .cell(
            "held",
            TextCell::new(format!("{held} / {limit}")).dot(tone.clone()),
        )
        .cell(
            "use",
            MeterCell {
                value: Some(fill),
                tone: Some(tone),
                title: Some(format!("{held} of {limit} in use")),
                ..MeterCell::default()
            },
        )
        .cell("holders", holders)
        .cell("waiting", waiting)
}

/// The ID and task of a run of `status`.
fn run_ref(run: &Value) -> (&str, &str) {
    (text(run, "id"), text(run, "task_id"))
}

fn capacity(status: &Value, resources: &[Value], runs: &[Value], queue: &[&Value]) -> ui::Card<()> {
    let slots = capacity_row(
        "",
        "Execution slots",
        status["occupied_slots"].as_u64().unwrap_or(0),
        status["max_concurrent"].as_u64().unwrap_or(0),
        tasks_cell(
            runs.iter()
                .filter(|run| run["holds_slot"] == true)
                .map(run_ref),
        ),
        tasks_cell(
            queue
                .iter()
                .copied()
                .filter(|run| {
                    items(&run["waiting"])
                        .iter()
                        .any(|wait| wait["kind"] == "global")
                })
                .map(run_ref),
        ),
    );
    let rows = std::iter::once(slots)
        .chain(resources.iter().map(|resource| {
            let name = text(resource, "name");
            capacity_row(
                // No resource has an empty name, which is the slots' row.
                name,
                name,
                resource["held"].as_u64().unwrap_or(0),
                resource["limit"].as_u64().unwrap_or(0),
                tasks_cell(refs(&resource["holders"])),
                tasks_cell(refs(&resource["waiting"])),
            )
        }))
        .collect::<Vec<_>>();
    ui::card()
        .key("resource-capacity")
        .head("Resources")
        .collapsible(true)
        .child(
            ui::table()
                .col(Column::new("name", "Resource").priority(6.).grow(1.))
                .col(Column::new("held", "In use").priority(5.))
                .col(Column::new("use", "Use").priority(1.))
                .col(Column::new("holders", "Held by").priority(4.).grow(1.))
                .col(Column::new("waiting", "Waiting").priority(3.).grow(1.))
                .rows(rows),
        )
}

/// What a wait is called in the queue, and how serious it is.
fn wait_label(wait: &Value) -> (String, Tone) {
    let (label, tone) = match text(wait, "kind") {
        "config" => ("Config error", Tone::Error),
        "paused" => ("Dispatch paused", Tone::Warning),
        "tern" => ("Tern unreachable", Tone::Warning),
        "global" => ("Execution slot", Tone::Pending),
        "resource" => {
            return (
                format!("Resource {}", text(wait, "resource")),
                Tone::Pending,
            );
        }
        "task_lock" => ("Task lock", Tone::Warning),
        "task" => ("Task unavailable", Tone::Error),
        "usage" => ("Usage low", Tone::Warning),
        "budget" => ("Task budget", Tone::Warning),
        // A newer daemon may know more kinds.
        other => return (status_label(other), Tone::Neutral),
    };
    (label.to_owned(), tone)
}

fn queue_row(run: &Value, tasks: &HashMap<&str, &str>) -> TableRow {
    let waits = items(&run["waiting"]);
    let mut labels = Vec::with_capacity(waits.len());
    let mut reasons = Vec::with_capacity(waits.len());
    let mut blockers: Vec<&str> = Vec::new();
    // The waits come in the order dispatch meets them.
    let mut tone = None;
    for wait in waits {
        let (label, wait_tone) = wait_label(wait);
        labels.push(label);
        tone.get_or_insert(wait_tone);
        reasons.push(text(wait, "reason"));
        for id in items(&wait["blockers"]).iter().filter_map(Value::as_str) {
            if !blockers.contains(&id) {
                blockers.push(id);
            }
        }
    }
    let (waiting, details) = if waits.is_empty() {
        (
            TextCell::new("Starts next").dot(Tone::Success),
            "The next dispatch starts it".to_owned(),
        )
    } else {
        let details = reasons.join("; ");
        (
            TextCell::new(labels.join(" · "))
                .dot(tone.unwrap_or(Tone::Neutral))
                .title(details.as_str()),
            details,
        )
    };
    let id = text(run, "id");
    TableRow::new(id)
        .cell("task", text(run, "task_id"))
        .cell("waiting", waiting)
        .cell(
            "blockers",
            tasks_cell(
                blockers
                    .into_iter()
                    .map(|id| (id, tasks.get(id).copied().unwrap_or(id))),
            ),
        )
        .cell("details", details)
        .cell("id", short_id(id))
}

fn queue(runs: &[Value], queue: &[&Value]) -> ui::Card<()> {
    let tasks: HashMap<&str, &str> = runs.iter().map(run_ref).collect();
    let rows = queue
        .iter()
        .map(|run| queue_row(run, &tasks))
        .collect::<Vec<_>>();
    ui::card()
        .key("resource-queue")
        .head(format!("Queue · {}", rows.len()))
        .collapsible(true)
        .child(
            ui::table()
                .col(Column::new("task", "Task").priority(6.).grow(1.))
                .col(Column::new("waiting", "Waiting for").priority(5.))
                .col(Column::new("blockers", "Held by").priority(3.))
                .col(Column::new("details", "Details").priority(2.).grow(2.))
                .col(Column::new("id", "Run ID").priority(1.).mono(true))
                .rows(rows),
        )
}

fn budget_row(task: &str, account: &Value) -> TableRow {
    let (state, tone) = match text(account, "state") {
        "exceeded" => ("Paused", Tone::Warning),
        "available" => ("Available", Tone::Success),
        _ => ("Checking", Tone::Pending),
    };
    let amount = |period: &str| {
        let Some(limit) = account["limits"][period].as_f64() else {
            return EMPTY.to_owned();
        };
        match account["spent"][period].as_f64() {
            Some(spent) => format!("${spent:.4} / ${limit}"),
            None => format!("{EMPTY} / ${limit}"),
        }
    };
    let partial = account["spent"]["incomplete"] == true;
    TableRow::new(task)
        .cell("task", task)
        .cell("state", TextCell::new(state).dot(tone))
        .cell("daily", amount("daily_usd"))
        .cell("weekly", amount("weekly_usd"))
        .cell("timezone", text(account, "timezone"))
        .cell("note", if partial { "Known costs only" } else { "" })
}

/// Show the configured limits even if no run is currently queued.
pub(super) fn panel(page: ui::Col<()>, status: &Value) -> ui::Col<()> {
    // A daemon started before resources were reported, or none at all.
    let Some(resources) = status["resources"].as_array() else {
        return page;
    };
    let runs = items(&status["runs"]);
    // The daemon lists the queue in dispatch order.
    let queued: Vec<&Value> = runs
        .iter()
        .filter(|run| run["waiting"].is_array())
        .collect();
    let mut page = page;
    if !resources.is_empty() {
        page = page.child(capacity(status, resources, runs, &queued));
    }
    if !queued.is_empty() {
        page = page.child(queue(runs, &queued));
    }
    if let Some(budgets) = status["budgets"].as_object().filter(|map| !map.is_empty()) {
        let rows = budgets
            .iter()
            .map(|(id, account)| budget_row(id, account))
            .collect::<Vec<_>>();
        page = page.child(
            ui::card()
                .key("task-budgets")
                .head("Task budgets")
                .collapsible(true)
                .child(
                    ui::table()
                        .col(Column::new("task", "Task").priority(6.).grow(1.))
                        .col(Column::new("state", "Automatic runs").priority(5.))
                        .col(Column::new("daily", "Daily").priority(4.))
                        .col(Column::new("weekly", "Weekly").priority(3.))
                        .col(Column::new("timezone", "Timezone").priority(1.))
                        .col(Column::new("note", "Note").priority(2.))
                        .rows(rows),
                ),
        );
    }
    page
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tern_sdk::View;

    fn plain(status: &Value) -> String {
        View::new().main(panel(ui::col(), status)).plain(200)
    }

    fn line<'a>(text: &'a str, start: &str) -> &'a str {
        text.lines()
            .find(|line| line.trim_start().starts_with(start))
            .unwrap_or_else(|| panic!("no line starts with {start:?} in:\n{text}"))
    }

    #[test]
    fn a_daemon_that_reports_no_resources_adds_nothing() {
        let empty = View::<()>::new().main(ui::col()).plain(200);
        // Offline, and a daemon from before the report existed.
        assert_eq!(plain(&Value::Null), empty);
        assert_eq!(
            plain(&json!({"runs": [{"id": "r1", "task_id": "a", "status": "queued"}]})),
            empty
        );
        // Nothing is limited and nothing waits.
        assert_eq!(
            plain(&json!({
                "resources": [], "occupied_slots": 1, "max_concurrent": 2,
                "runs": [{"id": "r1", "task_id": "a", "status": "working", "holds_slot": true}],
            })),
            empty
        );
    }

    #[test]
    fn an_idle_task_still_shows_why_automatic_runs_are_paused() {
        let text = plain(&json!({
            "resources": [], "runs": [],
            "budgets": {"report": {"state": "exceeded", "timezone": "Asia/Tokyo",
                "limits": {"daily_usd": 5.0}, "spent": {"daily_usd": 5.25, "incomplete": true}}}
        }));
        let task = line(&text, "report");
        assert!(
            task.contains("Paused") && task.contains("$5.2500 / $5"),
            "{text}"
        );
        assert!(task.contains("Known costs only"), "{text}");
    }

    #[test]
    fn use_names_the_holders_and_the_runs_each_limit_keeps_waiting() {
        let text = plain(&json!({
            "occupied_slots": 2, "max_concurrent": 2,
            "resources": [
                {"name": "browser", "limit": 1, "held": 2,
                 "holders": [{"run": "r1", "task": "first"}, {"run": "r2", "task": "second"}],
                 "waiting": [{"run": "r3", "task": "third"}]},
                {"name": "db", "limit": 3, "held": 0, "holders": [], "waiting": []},
            ],
            "runs": [
                {"id": "r1", "task_id": "first", "status": "working", "holds_slot": true},
                {"id": "r2", "task_id": "second", "status": "interrupted", "holds_slot": true},
                {"id": "r0", "task_id": "asking", "status": "attention", "holds_slot": false},
                {"id": "r3", "task_id": "third", "status": "queued", "holds_slot": false,
                 "waiting": [
                    {"kind": "global", "reason": "all 2 execution slots are in use",
                     "blockers": ["r1", "r2"]},
                    {"kind": "resource", "resource": "browser",
                     "reason": "resource 'browser' is at its limit of 1",
                     "blockers": ["r1", "r2"]},
                 ]},
            ],
        }));
        let slots = line(&text, "Execution slots");
        assert!(slots.contains("2 / 2"), "{text}");
        assert!(slots.contains("first, second"), "{text}");
        assert!(slots.contains("third"), "{text}");
        assert!(!slots.contains("asking"), "a run that asks holds no slot");
        // Over its limit: a human resumed work in a tab.
        let browser = line(&text, "browser");
        assert!(browser.contains("2 / 1"), "{text}");
        assert!(browser.contains("first, second"), "{text}");
        assert!(browser.contains("third"), "{text}");
        let db = line(&text, "db");
        assert!(db.contains("0 / 3"), "{text}");
        assert!(!db.contains("third"), "{text}");
        // Both limits stand in the way; their holders are named once.
        let queued = line(&text, "third");
        assert!(
            queued.contains("Execution slot · Resource browser"),
            "{text}"
        );
        assert_eq!(queued.matches("first, second").count(), 1, "{text}");
        assert!(
            queued.contains(
                "all 2 execution slots are in use; resource 'browser' is at its limit of 1"
            ),
            "{text}"
        );
    }

    #[test]
    fn the_queue_tells_a_gate_from_a_run_that_starts_next() {
        let text = plain(&json!({
            "occupied_slots": 0, "max_concurrent": 1, "resources": [],
            "runs": [
                {"id": "01jabcdefgh00000001", "task_id": "next", "status": "queued",
                 "waiting": []},
                {"id": "01jabcdefgh00000002", "task_id": "behind", "status": "queued",
                 "waiting": [{"kind": "global", "reason": "runs ahead take the slots",
                              "blockers": ["01jabcdefgh00000001"]}]},
                {"id": "01jabcdefgh00000003", "task_id": "paused", "status": "queued",
                 "waiting": [
                    {"kind": "paused", "reason": "dispatch suspended (3 failed starts)"},
                    {"kind": "tern", "reason": "Tern does not answer"},
                    {"kind": "quota_gate", "reason": "something newer", "blockers": ["gone"]},
                 ]},
            ],
        }));
        assert!(
            !text.contains("Execution slots"),
            "no limits to show: {text}"
        );
        assert!(text.contains("Queue · 3"), "{text}");
        let next = line(&text, "next");
        assert!(next.contains("Starts next"), "{text}");
        assert!(next.contains("…00000001"), "{text}");
        // The run ahead is named by its task.
        let behind = line(&text, "behind");
        assert!(behind.contains("Execution slot"), "{text}");
        assert!(behind.contains("next"), "{text}");
        // An unknown kind and a blocker that is no longer tracked still show.
        let paused = line(&text, "paused");
        assert!(
            paused.contains("Dispatch paused · Tern unreachable · Quota gate"),
            "{text}"
        );
        assert!(paused.contains("gone"), "{text}");
        assert!(
            text.find("next").unwrap() < text.find("behind").unwrap(),
            "dispatch order is kept: {text}"
        );
    }
}
