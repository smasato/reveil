use std::collections::BTreeMap;

use serde_json::Value;
use tern_sdk::ui::{self, Column, Icon, TableRow, TextAlign, Tone};

use super::{
    super::{
        UNKNOWN, count, dollars, duration, error, labeled_ids, link, muted, section, task_button,
        time, warning, window,
    },
    Snapshot,
};
use crate::cli::{
    scalar_text,
    tern::{items, status_label},
};

pub(super) fn comparison(mut page: ui::Col<()>, snapshot: &Snapshot) -> ui::Col<()> {
    if let (Err(simulation), Err(diff)) = (&snapshot.simulation, &snapshot.diff)
        && simulation == diff
    {
        return page.child(error(format!("Comparison unavailable: {simulation}")));
    }
    let simulation = snapshot.simulation.as_ref().ok();
    let diff = snapshot.diff.as_ref().ok();
    if let Some(source) = simulation.or(diff) {
        for (key, label) in [("before", "Current config"), ("after", "Candidate config")] {
            if let Some(path) = source[key].as_str() {
                page = page.child(muted(format!("{label}: {path}")));
            }
        }
    }
    page = match &snapshot.simulation {
        Ok(value) => page.child(impact(value)).child(uncertainty(value)),
        Err(message) => page.child(error(format!("Schedule simulation unavailable: {message}"))),
    };
    page = match &snapshot.diff {
        Ok(value) => page
            .child(losses(value))
            .child(next_runs(value))
            .child(settings(value)),
        Err(message) => page.child(error(format!("Config diff unavailable: {message}"))),
    };
    if simulation.is_some() || diff.is_some() {
        page = page.child(tasks(simulation, diff));
    }
    page
}

#[derive(Clone, Copy)]
enum Unit {
    Count,
    ExpectedCount,
    Duration,
    Money,
}

#[derive(Clone, Copy)]
enum Basis {
    Schedule,
    Load,
    Price,
    Capacity,
}

struct Metric {
    label: &'static str,
    id: &'static str,
    pointer: &'static str,
    unit: Unit,
    basis: Basis,
}

const WORK: [Metric; 5] = [
    Metric {
        label: "Scheduled occurrences",
        id: "occurrences",
        pointer: "/occurrences",
        unit: Unit::Count,
        basis: Basis::Schedule,
    },
    Metric {
        label: "Pending follow-ups",
        id: "follow_ups",
        pointer: "/follow_ups",
        unit: Unit::Count,
        basis: Basis::Schedule,
    },
    Metric {
        label: "Expected agent starts",
        id: "expected_launches",
        pointer: "/expected_launches",
        unit: Unit::ExpectedCount,
        basis: Basis::Load,
    },
    Metric {
        label: "Expected agent time",
        id: "expected_secs",
        pointer: "/expected_secs",
        unit: Unit::Duration,
        basis: Basis::Load,
    },
    Metric {
        label: "Estimated spend (USD)",
        id: "expected_usd",
        pointer: "/expected_usd",
        unit: Unit::Money,
        basis: Basis::Price,
    },
];

const CAPACITY: [Metric; 5] = [
    Metric {
        label: "Peak slots",
        id: "slot_peak",
        pointer: "/forecast/slots/peak",
        unit: Unit::Count,
        basis: Basis::Capacity,
    },
    Metric {
        label: "Slot time used",
        id: "slot_busy_secs",
        pointer: "/forecast/slots/busy_secs",
        unit: Unit::Duration,
        basis: Basis::Capacity,
    },
    Metric {
        label: "Projected delayed runs",
        id: "delayed_runs",
        pointer: "/forecast/waits/expected_runs",
        unit: Unit::Count,
        basis: Basis::Capacity,
    },
    Metric {
        label: "Projected wait time",
        id: "waiting_secs",
        pointer: "/forecast/waits/expected_secs",
        unit: Unit::Duration,
        basis: Basis::Capacity,
    },
    Metric {
        label: "Projected skips",
        id: "skipped",
        pointer: "/forecast/skipped",
        unit: Unit::Count,
        basis: Basis::Capacity,
    },
];

#[derive(Clone, Copy)]
struct Coverage {
    schedule: bool,
    load: bool,
    price: bool,
    capacity: bool,
}

impl Coverage {
    fn totals(side: &Value, unknown: &Value) -> Self {
        Self {
            schedule: items(&side["errors"]).is_empty(),
            load: count(&side["unestimated"]) == 0,
            price: side["unpriced_launches"].as_f64().unwrap_or_default() == 0.0
                && (side["expected_launches"].as_f64() == Some(0.0)
                    || count(&unknown["unpriced_requests"]) == 0),
            capacity: ["occurrences", "follow_ups", "running", "queued"]
                .iter()
                .all(|name| count(&side["forecast"]["unknown"][*name]) == 0),
        }
    }

    fn task(side: &Value, task: &Value, schedule: bool) -> Self {
        let occurrence = count(&side["occurrences"]) > 0;
        let checks = count(&side["follow_ups"]) > 0;
        Self {
            schedule,
            load: !(occurrence && task["missing"].is_string()
                || checks && task["follow_ups"]["missing"].is_string()),
            price: !occurrence || count(&task["unpriced_requests"]) == 0,
            capacity: true,
        }
    }

    fn covers(self, basis: Basis) -> bool {
        self.schedule
            && match basis {
                Basis::Schedule => true,
                Basis::Load => self.load,
                Basis::Price => self.load && self.price,
                Basis::Capacity => self.capacity,
            }
    }
}

impl Metric {
    fn format(&self, value: f64) -> String {
        match self.unit {
            Unit::Count => format!("{value:.0}"),
            Unit::ExpectedCount => format!("{value:.1}"),
            Unit::Duration => duration(value),
            Unit::Money => dollars(value),
        }
    }

    fn row(
        &self,
        values: [Option<f64>; 2],
        coverage: [Coverage; 2],
        delta: Option<f64>,
    ) -> TableRow {
        let complete = coverage.map(|side| side.covers(self.basis));
        let show = |value: Option<f64>, complete| match value {
            Some(value) if complete => self.format(value),
            Some(value) => format!("{} (partial)", self.format(value)),
            None => UNKNOWN.to_owned(),
        };
        let delta = match (complete, delta, values) {
            ([true, true], Some(delta), [Some(_), Some(_)]) => {
                let sign = if delta > 0.0 {
                    "+"
                } else if delta < 0.0 {
                    "-"
                } else {
                    ""
                };
                format!("{sign}{}", self.format(delta.abs()))
            }
            _ => UNKNOWN.to_owned(),
        };
        TableRow::new(self.id)
            .cell("metric", self.label)
            .cell("current", show(values[0], complete[0]))
            .cell("candidate", show(values[1], complete[1]))
            .cell("delta", delta)
    }
}

fn comparison_table(rows: Vec<TableRow>) -> ui::Table<()> {
    ui::table()
        .col(Column::new("metric", "Metric").grow(1.))
        .col(Column::new("current", "Current").align(TextAlign::End))
        .col(Column::new("candidate", "Candidate").align(TextAlign::End))
        .col(Column::new("delta", "Difference").align(TextAlign::End))
        .rows(rows)
}

fn impact(value: &Value) -> ui::Section<()> {
    let sides = [&value["current"], &value["candidate"]];
    let coverage = sides.map(|side| Coverage::totals(side, &value["unknown"]));
    let rows = WORK
        .iter()
        .chain(&CAPACITY)
        .map(|metric| {
            let values = sides.map(|side| side.pointer(metric.pointer).and_then(Value::as_f64));
            metric.row(values, coverage, value["delta"][metric.id].as_f64())
        })
        .collect();
    section("simulation", Icon::Gauge, "Schedule and cost impact")
        .child(muted(window(value, "now", "until")))
        .child(muted("Difference is candidate minus current. Both use the same run history; partial values compare only known work and have no reliable difference."))
        .child(comparison_table(rows))
}

fn uncertainty(value: &Value) -> ui::Section<()> {
    let mut panel = section("estimate-coverage", Icon::Info, "Estimate coverage");
    let basis = &value["basis"];
    if let (Some(days), Some(sample), Some(prices)) = (
        basis["history_days"].as_u64(),
        basis["sample_limit"].as_u64(),
        basis["priced_runs_limit"].as_u64(),
    ) {
        panel = panel.child(muted(format!("History: last {days} days · Up to {sample} samples and {prices} pricing transcripts per task and run type.")));
    }
    let mut incomplete = false;
    if let Some(message) = basis["error"].as_str() {
        incomplete = true;
        panel = panel.child(warning(format!("Run history unavailable: {message}")));
    }
    for (key, title) in [
        ("no_estimate", "No launch or duration estimate"),
        ("no_price", "No price estimate"),
        (
            "changed_definition",
            "Old estimates used for changed definitions",
        ),
        (
            "changed_schedule",
            "Old estimates used for changed schedules",
        ),
    ] {
        if let Some(line) = labeled_ids(title, &value["unknown"][key]) {
            incomplete = true;
            panel = panel.child(warning(line));
        }
    }
    let unpriced = count(&value["unknown"]["unpriced_requests"]);
    if unpriced > 0 {
        incomplete = true;
        panel = panel.child(warning(format!(
            "{unpriced} historical requests have no recorded price."
        )));
    }
    for (key, label) in [("current", "Current"), ("candidate", "Candidate")] {
        let side = &value[key];
        for row in items(&side["errors"]) {
            incomplete = true;
            panel = panel.child(warning(format!(
                "{label} schedule: {} — {}",
                row["task"].as_str().unwrap_or(UNKNOWN),
                row["error"].as_str().unwrap_or(UNKNOWN),
            )));
        }
        let unknown = &side["forecast"]["unknown"];
        let [runs, checks, running, queued] =
            ["occurrences", "follow_ups", "running", "queued"].map(|id| count(&unknown[id]));
        if runs + checks + running + queued > 0 {
            incomplete = true;
            panel = panel.child(warning(format!("{label} forecast omits unestimated work: {runs} occurrences, {checks} checks, {running} running and {queued} queued.")));
        }
        if let Some(line) = labeled_ids(
            &format!("{label} forecast does not model"),
            &side["forecast"]["not_projected"],
        ) {
            incomplete = true;
            panel = panel.child(muted(line.replace('_', " ")));
        }
    }
    if !incomplete {
        panel = panel.child(muted(
            "No missing estimates or unsupported forecast factors reported.",
        ));
    }
    panel
}

fn value_text(value: &Value) -> String {
    match value {
        Value::Null => "Not set".into(),
        Value::String(value) if value.is_empty() => "Empty string".into(),
        _ => scalar_text(value),
    }
}

fn field_change(field: &Value) -> ui::Col<()> {
    let name = field["field"].as_str().unwrap_or(UNKNOWN);
    ui::col()
        .child(ui::text(name))
        .child(muted(format!("Current: {}", value_text(&field["before"]))))
        .child(ui::text(format!(
            "Candidate: {}",
            value_text(&field["after"])
        )))
}

fn settings(value: &Value) -> ui::Section<()> {
    let changes = items(&value["settings"]);
    let panel = section(
        "config-settings",
        Icon::Gear,
        format!("Global setting changes · {}", changes.len()),
    )
    .collapsible(true);
    if changes.is_empty() {
        panel.child(muted("No effective global setting changes."))
    } else {
        panel.children(changes.iter().map(field_change))
    }
}

fn losses(value: &Value) -> ui::Section<()> {
    let context = &value["lost_context"];
    let overrides = items(&value["lost_overrides"]);
    let mut panel = section(
        "state-loss",
        Icon::Warn,
        "Context and schedules that would be lost",
    );
    if context.is_null() {
        panel = panel.child(warning(
            "Context loss unknown: current task state could not be read.",
        ));
    } else if items(context).is_empty() {
        panel = panel.child(muted(
            "No memory, pending follow-ups or held PRs would be discarded.",
        ));
    } else {
        let mut contexts = ui::col().key("lost-context");
        for row in items(context) {
            let id = row["task"].as_str().unwrap_or(UNKNOWN);
            let mut info = ui::col().child(task_button(id));
            if row["memory"] == true {
                info = info.child(warning("Saved task memory would be cleared."));
            }
            if let Some(line) = labeled_ids("Pending follow-ups dropped", &row["follow_up_keys"]) {
                info = info.child(warning(line));
            }
            if let Some(pr) = row["held_pr"].as_str() {
                info = info
                    .child(warning("Held pull request released:"))
                    .child(link(pr));
            }
            contexts = contexts.child(info);
        }
        panel = panel.child(contexts);
    }
    if overrides.is_empty() {
        panel = if context.is_null() {
            panel.child(warning("No discarded overrides could be verified."))
        } else {
            panel.child(muted("No discarded next-run overrides reported."))
        };
    } else {
        let mut schedules = ui::col().key("lost-overrides");
        for row in overrides {
            let id = row["task"].as_str().unwrap_or(UNKNOWN);
            let mut entry = ui::col().child(
                ui::row()
                    .gap("sm")
                    .wrap(true)
                    .child(task_button(id))
                    .child(ui::badge("Next-run override discarded").tone(Tone::Warning))
                    .child(ui::text(format!(
                        "{} · {}",
                        time(&row["due_at"]),
                        row["because"].as_str().unwrap_or(UNKNOWN)
                    ))),
            );
            if let Some(reason) = row["reason"].as_str() {
                entry = entry.child(muted(format!("Saved reason: {reason}")));
            }
            schedules = schedules.child(entry);
        }
        panel = panel.child(schedules);
    }
    panel
}

fn next_runs(value: &Value) -> ui::Section<()> {
    let changes = items(&value["next_runs"]);
    let panel = section(
        "next-runs",
        Icon::Clock,
        format!("Next-run changes · {}", changes.len()),
    )
    .collapsible(true);
    if changes.is_empty() {
        return panel.child(muted("No changed next runs reported."));
    }
    let describe = |state: &Value| -> String {
        match state["label"].as_str() {
            Some("disabled") => "Disabled".into(),
            Some("never") => "No scheduled run".into(),
            Some("invalid schedule") => "Invalid schedule".into(),
            Some(text) => text.into(),
            None if state.is_null() => "Not in config".into(),
            None => UNKNOWN.into(),
        }
    };
    panel.children(changes.iter().map(|row| {
        let id = row["task"].as_str().unwrap_or(UNKNOWN);
        let before = &row["before"];
        ui::col()
            .child(task_title(id, !before.is_null()))
            .child(muted(format!("Current: {}", describe(before))))
            .child(ui::text(format!("Candidate: {}", describe(&row["after"]))))
    }))
}

fn task_title(id: &str, has_current: bool) -> ui::Row<()> {
    let row = ui::row().gap("sm").wrap(true).align("center");
    if has_current {
        row.child(task_button(id))
    } else {
        row.child(ui::text(id))
    }
}

fn scheduled(side: &Value, task: &str) -> bool {
    !items(&side["errors"])
        .iter()
        .any(|error| error["task"].as_str() == Some(task))
}

fn tasks(simulation: Option<&Value>, diff: Option<&Value>) -> ui::Section<()> {
    let mut data = BTreeMap::<&str, [Option<&Value>; 2]>::new();
    for (id, task) in simulation
        .and_then(|value| value["tasks"].as_object())
        .into_iter()
        .flatten()
    {
        data.entry(id).or_default()[0] = Some(task);
    }
    for task in diff.into_iter().flat_map(|value| items(&value["tasks"])) {
        if let Some(id) = task["task"].as_str() {
            data.entry(id).or_default()[1] = Some(task);
        }
    }
    let mut panel = section("task-changes", Icon::ListChecks, "Per-task changes");
    let mut any = false;
    for (id, [work, changed]) in data {
        let available = ["current", "candidate"]
            .map(|key| simulation.is_none_or(|sim| scheduled(&sim[key], id)));
        if changed.is_none()
            && available == [true, true]
            && work.is_some_and(|task| {
                task["change"] == "unchanged" && task["current"] == task["candidate"]
            })
        {
            continue;
        }
        any = true;
        let has_current = changed.map_or_else(
            || work.is_some_and(|task| !task["current"].is_null()),
            |task| task["change"] != "added",
        );
        let mut row = ui::col().gap("sm");
        let mut title = task_title(id, has_current);
        if let Some(change) = changed.and_then(|task| task["change"].as_str()) {
            title = title.child(ui::badge(status_label(change)));
        }
        if let Some(work) = work {
            match work["change"].as_str() {
                Some("added") => title = title.child(ui::badge("Scheduled in candidate only")),
                Some("removed") => title = title.child(ui::badge("Scheduled in current only")),
                _ => (),
            }
        }
        row = row.child(title);
        if let Some(task) = work {
            let sides = [&task["current"], &task["candidate"]];
            let coverage = [0, 1].map(|side| Coverage::task(sides[side], task, available[side]));
            let rows = WORK
                .iter()
                .map(|metric| {
                    let values = [0, 1].map(|side| {
                        if !available[side] {
                            None
                        } else if sides[side].is_null() {
                            Some(0.0) // task is not enabled on this side
                        } else {
                            sides[side].pointer(metric.pointer).and_then(Value::as_f64)
                        }
                    });
                    let delta = values[0]
                        .zip(values[1])
                        .map(|(before, after)| after - before);
                    metric.row(values, coverage, delta)
                })
                .collect();
            row = row.child(comparison_table(rows));
            let budget = sides.map(|side| side["budget_usd"].as_f64());
            if budget != [None, None] {
                let describe = |value: Option<f64>| value.map_or_else(|| "Not set".into(), dollars);
                row = row.child(muted(format!(
                    "Budget in window: {} → {}",
                    describe(budget[0]),
                    describe(budget[1])
                )));
            }
            if task["candidate"]["over_budget"] == true {
                row = row.child(warning("Projected candidate spend exceeds its budget."));
            }
        }
        if let Some(change) = changed {
            let fields = items(&change["fields"]);
            if !fields.is_empty() {
                row = row.child(
                    section(
                        "fields",
                        Icon::Gear,
                        format!("Effective fields · {}", fields.len()),
                    )
                    .collapsible(true)
                    .collapsed(true)
                    .children(fields.iter().map(field_change)),
                );
            } else if let Some(definition) = change.get("definition") {
                row = row.child(
                    section("definition", Icon::Gear, "Effective definition")
                        .collapsible(true)
                        .collapsed(true)
                        .child(ui::json(definition.clone())),
                );
            }
        }
        panel = panel.child(row);
    }
    if !any {
        panel = panel.child(muted("No effective task or forecast changes reported."));
    }
    panel
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tern_sdk::View;

    #[test]
    fn numbers_from_an_incomplete_forecast_do_not_claim_an_exact_delta() {
        let value = json!({
            "current": {"occurrences": 1, "unestimated": 0, "expected_usd": 3.0},
            "candidate": {"occurrences": 3, "unestimated": 1, "expected_usd": 5.0},
            "delta": {"occurrences": 2, "expected_usd": 2.0},
        });
        let text = View::new().main(impact(&value)).plain(200);
        assert!(text.contains("+2"));
        assert!(text.contains("$5.00 (partial)"));
        assert!(!text.contains("+$2.00"));
    }

    #[test]
    fn unreadable_context_does_not_mean_nothing_would_be_discarded() {
        let text = View::new()
            .main(losses(&json!({"lost_context": null, "lost_overrides": []})))
            .plain(200);
        assert!(text.contains("Context loss unknown"));
        assert!(!text.contains("would be discarded"));
    }
}
