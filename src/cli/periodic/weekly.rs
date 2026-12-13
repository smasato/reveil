//! The weekly report: what the runs due in a week amounted to and cost.
//!
//! A run belongs to the week it was due in and is priced whole, whenever it
//! spent. A transcript is read once, for the first run that names it. The
//! week before is summed the same way, so that the two can be compared.

use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, Utc};
use eyre::Result;
use serde_json::{Map, Value, json};

use super::{
    ByStatus, Cost, Reader, Reading, Reasons, Sessions, Source, Window, active, blocks, object,
    reason, seconds, skipped,
};
use crate::costs::{Role, Spend};
use crate::model::RunStatus;
use crate::store::periodic::{PeriodRun, Scope, WaitKind};

/// The most runs the report names as the costliest.
const TOP_RUNS: usize = 5;

/// The most hours of the forecast the report names as the busiest.
const BUSIEST: usize = 5;

/// The least rise in dollars that makes a task cost more than before.
const CENT: f64 = 0.01;

const ROLES: usize = Role::ALL.len();

/// Whether `run` started omp only to report that nothing changed: what a
/// pre-run check could have spared.
fn wasted(run: &PeriodRun) -> bool {
    run.agent_started && run.run.status == RunStatus::NoChanges
}

/// `part` of `whole`, when there is a whole.
fn share(part: f64, whole: f64) -> Option<f64> {
    (whole > 0.0).then(|| part / whole)
}

/// Dollars a read session cost on average.
fn per_session(cost: &Cost) -> Option<f64> {
    (cost.read > 0).then(|| cost.spend.cost / f64::from(cost.read))
}

/// Sums over the runs of a week, or over those of one task in it.
#[derive(Default)]
struct Tally {
    runs: u32,
    agent_started: u32,
    by_status: ByStatus,
    cost: Cost,
    /// Runs that started omp and ended without changes, and what they cost.
    no_change_runs: u32,
    no_change_cost: Cost,
    /// Runs that kept their task waiting in `attention`, and for how long.
    asked: u32,
    wait_secs: f64,
}

impl Tally {
    fn add(&mut self, run: &PeriodRun, cost: &Cost, wait_secs: f64) {
        self.runs += 1;
        self.agent_started += u32::from(run.agent_started);
        self.by_status.add(run.run.status);
        self.cost.add(cost);
        if wasted(run) {
            self.no_change_runs += 1;
            self.no_change_cost.add(cost);
        }
        self.asked += u32::from(!run.trail.waits.is_empty());
        self.wait_secs += wait_secs;
    }

    fn json(&self) -> Value {
        object([
            ("runs", self.runs.into()),
            ("agent_started", self.agent_started.into()),
            ("by_status", self.by_status.json()),
            ("cost_usd", json!(self.cost.usd())),
            ("cost_partial", self.cost.partial().into()),
            ("no_change_runs", self.no_change_runs.into()),
            ("no_change_cost_usd", json!(self.no_change_cost.usd())),
            (
                "no_change_cost_partial",
                self.no_change_cost.partial().into(),
            ),
            ("attention", self.asked.into()),
            ("wait_secs", self.wait_secs.into()),
        ])
    }
}

/// One week of runs in figures.
#[derive(Default)]
struct Week<'a> {
    runs: Vec<&'a PeriodRun>,
    overall: Tally,
    tasks: BTreeMap<&'a str, Tally>,
    reasons: Reasons<'a>,
    /// What each model was paid, by [`Role`].
    paid: BTreeMap<String, [Spend; ROLES]>,
    /// The runs that spent something, with their dollars.
    spenders: Vec<(f64, &'a PeriodRun)>,
    /// Seconds waited for a human, for a merge, and for what no event says.
    waits: [f64; 3],
    /// Runs whose wait is not over.
    open_waits: u32,
}

impl<'a> Week<'a> {
    fn add(&mut self, run: &'a PeriodRun, reading: Option<Reading>, now: DateTime<Utc>) {
        let cost = reading.as_ref().map(Cost::session).unwrap_or_default();
        let mut wait_secs = 0.0;
        for wait in &run.trail.waits {
            let secs = seconds(wait.since, wait.until.unwrap_or(now));
            let kind = match wait.kind {
                Some(WaitKind::Human) => 0,
                Some(WaitKind::Merge) => 1,
                None => 2,
            };
            self.waits[kind] += secs;
            wait_secs += secs;
        }
        let open = run
            .trail
            .waits
            .last()
            .is_some_and(|wait| wait.until.is_none());
        self.open_waits += u32::from(open);
        self.overall.add(run, &cost, wait_secs);
        self.tasks
            .entry(run.run.task_id.as_str())
            .or_default()
            .add(run, &cost, wait_secs);
        self.reasons.add(run);
        if cost.spend.cost > 0.0 {
            self.spenders.push((cost.spend.cost, run));
        }
        if let Some(Reading::Known(lines)) = reading {
            for line in lines {
                let (role, spend) = (line.role.index(), line.spend);
                self.paid.entry(line.model).or_default()[role] += spend;
            }
        }
        self.runs.push(run);
    }

    fn tasks_json(&self) -> Value {
        self.tasks
            .iter()
            .map(|(task, tally)| ((*task).to_owned(), tally.json()))
            .collect::<Map<String, Value>>()
            .into()
    }

    /// What the week cost: in all, by role, by model and by task, and the
    /// runs that cost the most.
    fn cost_json(&mut self) -> Value {
        let total = self.overall.cost;
        let known = total.spend.cost;
        let mut roles = Map::new();
        let mut models: Vec<(&str, Role, Spend)> = Vec::new();
        for role in Role::ALL {
            let mut spend = Spend::default();
            for (model, by_role) in &self.paid {
                let paid = by_role[role.index()];
                if paid.requests > 0 {
                    spend += paid;
                    models.push((model.as_str(), role, paid));
                }
            }
            roles.insert(
                role.key().to_owned(),
                json!({
                    "cost_usd": spend.cost,
                    "share": share(spend.cost, known),
                    "requests": spend.requests,
                    "unpriced_requests": spend.unpriced,
                }),
            );
        }
        // Stable: equal amounts stay in the order of the roles.
        models.sort_by(|a, b| b.2.cost.total_cmp(&a.2.cost));
        let models: Vec<Value> = models
            .into_iter()
            .map(|(model, role, spend)| {
                json!({
                    "role": role.key(),
                    "model": model,
                    "cost_usd": spend.cost,
                    "share": share(spend.cost, known),
                    "requests": spend.requests,
                    "unpriced_requests": spend.unpriced,
                })
            })
            .collect();

        let mut tasks: Vec<(&str, &Tally)> = self
            .tasks
            .iter()
            .filter(|(_, tally)| tally.cost.sessions > 0)
            .map(|(task, tally)| (*task, tally))
            .collect();
        tasks.sort_by(|a, b| b.1.cost.spend.cost.total_cmp(&a.1.cost.spend.cost));
        let tasks: Vec<Value> = tasks
            .into_iter()
            .map(|(task, tally)| {
                json!({
                    "task_id": task,
                    "cost_usd": tally.cost.usd(),
                    "partial": tally.cost.partial(),
                    "share": share(tally.cost.spend.cost, known),
                    "sessions": tally.cost.sessions,
                    "sessions_read": tally.cost.read,
                    "per_session_usd": per_session(&tally.cost),
                })
            })
            .collect();

        self.spenders.sort_by(|a, b| b.0.total_cmp(&a.0));
        let top_runs: Vec<Value> = self
            .spenders
            .iter()
            .take(TOP_RUNS)
            .map(|(dollars, run)| {
                json!({
                    "run_id": run.run.id,
                    "task_id": run.run.task_id,
                    "status": run.run.status,
                    "cost_usd": dollars,
                    "summary": run.run.summary,
                })
            })
            .collect();

        let mut cost = total.json();
        cost["per_session_usd"] = json!(per_session(&total));
        cost["roles"] = roles.into();
        cost["models"] = Value::Array(models);
        cost["tasks"] = Value::Array(tasks);
        cost["top_runs"] = Value::Array(top_runs);
        cost
    }

    /// The runs that started omp only to report no changes, by task, the
    /// costliest task first.
    fn waste_json(&self) -> Value {
        let mut tasks: Vec<(&str, &Tally)> = self
            .tasks
            .iter()
            .filter(|(_, tally)| tally.no_change_runs > 0)
            .map(|(task, tally)| (*task, tally))
            .collect();
        tasks.sort_by(|a, b| {
            let (a, b) = (&a.1, &b.1);
            b.no_change_cost
                .spend
                .cost
                .total_cmp(&a.no_change_cost.spend.cost)
                .then(b.no_change_runs.cmp(&a.no_change_runs))
        });
        let tasks: Vec<Value> = tasks
            .into_iter()
            .map(|(task, tally)| {
                json!({
                    "task_id": task,
                    "runs": tally.no_change_runs,
                    "agent_started": tally.agent_started,
                    "cost_usd": tally.no_change_cost.usd(),
                    "partial": tally.no_change_cost.partial(),
                })
            })
            .collect();
        object([
            ("runs", self.overall.no_change_runs.into()),
            ("cost_usd", json!(self.overall.no_change_cost.usd())),
            ("partial", self.overall.no_change_cost.partial().into()),
            ("tasks", Value::Array(tasks)),
        ])
    }

    /// The runs that kept their task waiting in `attention`, with each
    /// wait. A wait that is not over lasts until `now`. `current` is what
    /// holds a task now, and says what the runs still tracked wait for.
    fn attention_json(&self, current: Value, now: DateTime<Utc>) -> Value {
        let mut categories = HashMap::<&str, &str>::new();
        for row in current["runs"].as_array().into_iter().flatten() {
            if let (Some(id), Some(category)) = (row["run_id"].as_str(), row["category"].as_str()) {
                categories.insert(id, category);
            }
        }
        let mut runs = Vec::new();
        for run in &self.runs {
            let Some(last) = run.trail.waits.last() else {
                continue;
            };
            let mut wait_secs = 0.0;
            let mut waits = Vec::new();
            for wait in &run.trail.waits {
                let secs = seconds(wait.since, wait.until.unwrap_or(now));
                let kind = wait.kind.map(|kind| match kind {
                    WaitKind::Human => "human",
                    WaitKind::Merge => "merge",
                });
                wait_secs += secs;
                waits.push(json!({
                    "kind": kind,
                    "since": wait.since,
                    "until": wait.until,
                    "secs": secs,
                }));
            }
            let mut entry = json!({
                "run_id": run.run.id,
                "task_id": run.run.task_id,
                "status": run.run.status,
                "scheduled_at": run.run.scheduled_at,
                "category": categories.get(run.run.id.as_str()),
                "released": run.run.released,
                "open": last.until.is_none(),
                "wait_secs": wait_secs,
                "summary": run.run.summary,
            });
            entry["waits"] = Value::Array(waits);
            runs.push(entry);
        }
        drop(categories);
        object([
            ("asked", self.overall.asked.into()),
            ("open", self.open_waits.into()),
            ("wait_secs", self.overall.wait_secs.into()),
            ("human_wait_secs", self.waits[0].into()),
            ("merge_wait_secs", self.waits[1].into()),
            ("unclassified_wait_secs", self.waits[2].into()),
            ("runs", Value::Array(runs)),
            ("current", current),
        ])
    }

    /// The runs that did not end well, each with why, and the occurrences
    /// that never ran, counted by task and reason.
    fn failures_json(&self) -> Value {
        let mut by_status = ByStatus::default();
        let mut runs = Vec::new();
        for run in &self.runs {
            let status = run.run.status;
            if matches!(
                status,
                RunStatus::Failed
                    | RunStatus::TimedOut
                    | RunStatus::Interrupted
                    | RunStatus::Unknown
            ) {
                runs.push(json!({
                    "run_id": run.run.id,
                    "task_id": run.run.task_id,
                    "status": status,
                    "scheduled_at": run.run.scheduled_at,
                    "agent_started": run.agent_started,
                    "reason": reason(run),
                    "blocks_task": blocks(&run.run),
                    "summary": run.run.summary,
                }));
            } else if !matches!(
                status,
                RunStatus::Skipped | RunStatus::Missed | RunStatus::Cancelled
            ) {
                continue;
            }
            by_status.add(status);
        }
        object([
            ("by_status", by_status.json()),
            ("runs", Value::Array(runs)),
            ("skipped", skipped(self.runs.iter().copied())),
        ])
    }
}

/// The tasks that cost more than in the week `before`, or more often
/// started omp for nothing, the largest rise in cost first.
fn increased(week: &Week<'_>, before: &Week<'_>) -> Value {
    let none = Tally::default();
    let mut rows: Vec<(f64, Value)> = Vec::new();
    for (task, now) in &week.tasks {
        let then = before.tasks.get(*task).unwrap_or(&none);
        let rise = now.cost.spend.cost - then.cost.spend.cost;
        if rise < CENT && now.no_change_runs <= then.no_change_runs {
            continue;
        }
        let row = json!({
            "task_id": task,
            "runs": now.runs,
            "previous_runs": then.runs,
            "cost_usd": now.cost.usd(),
            "previous_cost_usd": then.cost.usd(),
            "cost_partial": now.cost.partial() || then.cost.partial(),
            "no_change_runs": now.no_change_runs,
            "previous_no_change_runs": then.no_change_runs,
        });
        rows.push((rise, row));
    }
    rows.sort_by(|a, b| b.0.total_cmp(&a.0));
    rows.into_iter().map(|(_, row)| row).collect()
}

/// The weekly report over `window`. `attention` is the list of
/// `reveil attention --all`, `forecast` what [`forecast`] made of the
/// schedule, and `read` prices a whole session.
pub(super) fn report(
    source: &Source<'_>,
    window: Window,
    attention: Value,
    forecast: Value,
    read: Reader<'_>,
) -> Result<Value> {
    let previous = window.previous();
    let first = previous.map_or(window.since, |previous| previous.since);
    let runs = source.runs(Scope::Scheduled, first, window.until)?;
    let tracked = source.tracked()?;

    let mut sessions = Sessions::new(read);
    let mut week = Week::default();
    let mut before = Week::default();
    for run in &runs {
        let reading = sessions.reading(&run.run);
        let target = if run.run.scheduled_at >= window.since {
            &mut week
        } else {
            &mut before
        };
        target.add(run, reading, source.now);
    }

    let current = source.attention(&tracked, attention)?;
    let previous = match previous {
        Some(previous) => object([
            ("since", json!(previous.since)),
            ("until", json!(previous.until)),
            ("overall", before.overall.json()),
            ("tasks", before.tasks_json()),
            ("reasons", before.reasons.json()),
        ]),
        None => Value::Null,
    };
    Ok(object([
        ("period", "weekly".into()),
        ("basis", "scheduled_at".into()),
        ("generated_at", json!(source.now)),
        ("since", json!(window.since)),
        ("until", json!(window.until)),
        ("statuses", week.overall.by_status.names()),
        ("overall", week.overall.json()),
        ("tasks", week.tasks_json()),
        ("reasons", week.reasons.json()),
        ("cost", week.cost_json()),
        ("no_change_waste", week.waste_json()),
        ("attention", week.attention_json(current, source.now)),
        ("failures", week.failures_json()),
        ("active", active(&tracked)),
        ("previous", previous),
        ("increased", increased(&week, &before)),
        ("forecast", forecast),
    ]))
}

/// The coming week's load from what `reveil schedule --next 7d --group-by
/// hour --estimate-load` answered: the totals, the hours expected to use
/// the most of the slots, and what has no estimate. Without a schedule,
/// why there is none.
pub(super) fn forecast(schedule: Result<Value>) -> Value {
    let mut schedule = match schedule {
        Ok(schedule) if schedule.is_object() => schedule,
        Ok(_) => return json!({"error": "the schedule is not an object"}),
        Err(error) => return json!({"error": format!("{error:#}")}),
    };
    let mut hours = match schedule["buckets"].take() {
        Value::Array(hours) => hours,
        _ => Vec::new(),
    };
    // An hour with runs and no estimate has an unknown load, not none.
    let unknown_hours = hours
        .iter()
        .filter(|hour| {
            hour["slot_use"].is_null() && hour["count"].as_u64().is_some_and(|count| count > 0)
        })
        .count();
    // A busy hour may have no new starts at all: still-running tasks and
    // queued work carry into it from previous hours.
    let used = |hour: &Value| hour["forecast"]["slots"]["use"].as_f64().unwrap_or(0.0);
    hours.retain(|hour| used(hour) > 0.0);
    // Stable: of two hours used alike, the earlier comes first.
    hours.sort_by(|a, b| used(b).total_cmp(&used(a)));
    hours.truncate(BUSIEST);
    let unestimated: Vec<Value> = match schedule["load"]["tasks"].take() {
        Value::Object(tasks) => tasks
            .into_iter()
            .filter(|(_, task)| !task["missing"].is_null())
            .map(|(id, task)| {
                json!({
                    "task_id": id,
                    "count": task["count"],
                    "missing": task["missing"],
                })
            })
            .collect(),
        _ => Vec::new(),
    };
    object([
        ("from", schedule["now"].take()),
        ("until", schedule["until"].take()),
        ("total", schedule["total"].take()),
        ("follow_ups", schedule["follow_ups"].take()),
        ("capacity", schedule["forecast"].take()),
        ("max_concurrent", schedule["load"]["max_concurrent"].take()),
        ("errors", schedule["errors"].take()),
        ("load_error", schedule["load"]["error"].take()),
        ("busiest", Value::Array(hours)),
        ("unknown_hours", unknown_hours.into()),
        ("unestimated_tasks", Value::Array(unestimated)),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use eyre::eyre;

    fn hour(start: &str, count: u64, slot_use: Value) -> Value {
        json!({"start": start, "local": start, "count": count, "slot_use": slot_use,
               "forecast": {"slots": {"use": slot_use}}})
    }

    #[test]
    fn the_forecast_names_the_busiest_hours_and_keeps_what_is_unknown_apart() {
        let schedule = json!({
            "now": "2026-12-01T00:00:00Z",
            "until": "2026-12-08T00:00:00Z",
            "total": {"count": 40, "unestimated": 3, "expected_secs": 7200.0},
            "errors": [{"task": "broken", "error": "bad rrule"}],
            "load": {
                "max_concurrent": 4,
                "tasks": {
                    "busy": {"count": 30, "expected_secs": 7200.0},
                    "fresh": {"count": 3, "expected_secs": null, "missing": "no_history"},
                },
            },
            "group_by": "hour",
            "buckets": [
                hour("01:00", 2, json!(0.25)),
                json!({"start":"02:00", "count":0, "slot_use":0.0,
                       "forecast":{"slots":{"use":0.9, "busy_secs":12960}}}),
                hour("03:00", 3, Value::Null),
                hour("04:00", 5, json!(0.75)),
                hour("05:00", 1, json!(0.25)),
                hour("06:00", 1, json!(0.1)),
                hour("07:00", 1, json!(0.2)),
                hour("08:00", 1, json!(0.3)),
                hour("09:00", 1, json!(0.05)),
            ],
        });

        let forecast = forecast(Ok(schedule));
        let busiest: Vec<&str> = forecast["busiest"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hour| hour["start"].as_str().unwrap())
            .collect();
        // The most used first, the earlier of two used alike before the
        // later, and neither the free hour nor the unknown one.
        assert_eq!(busiest, ["02:00", "04:00", "08:00", "01:00", "05:00"]);
        assert_eq!(forecast["unknown_hours"], 1);
        assert_eq!(forecast["total"]["count"], 40);
        assert_eq!(forecast["max_concurrent"], 4);
        assert_eq!(forecast["errors"][0]["task"], "broken");
        assert_eq!(forecast["load_error"], Value::Null);
        assert_eq!(
            forecast["unestimated_tasks"],
            json!([{"task_id": "fresh", "count": 3, "missing": "no_history"}])
        );
        assert_eq!(forecast.get("error"), None);
    }

    #[test]
    fn a_schedule_that_cannot_be_read_is_a_reason_not_an_empty_forecast() {
        let forecast = forecast(Err(eyre!("no such file").wrap_err("cannot load config")));
        assert_eq!(
            forecast,
            json!({"error": "cannot load config: no such file"})
        );
    }
}
