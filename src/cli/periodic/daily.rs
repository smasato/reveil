//! The daily report: what the runs reported since the last look.
//!
//! A run is counted once, in the period of its first result. A run that
//! reported before the period and, after a resume, ended in it is listed as
//! an update of that earlier result. Requests are priced by when they were
//! made, so a resumed run adds only what it spent in the period, and two
//! periods side by side never price a request twice.

use std::collections::BTreeMap;

use eyre::Result;
use serde_json::{Map, Value, json};

use super::{
    ByStatus, Cost, Reader, Reasons, Sessions, Source, Window, active, blocks, object, quiet,
    reason, skipped,
};
use crate::store::periodic::{PeriodRun, Scope};

/// The runs of a period, or those of one task in it.
#[derive(Default)]
struct Tally {
    runs: u32,
    agent_started: u32,
    by_status: ByStatus,
}

impl Tally {
    fn add(&mut self, run: &PeriodRun) {
        self.runs += 1;
        self.agent_started += u32::from(run.agent_started);
        self.by_status.add(run.run.status);
    }

    fn json(&self) -> Value {
        object([
            ("runs", self.runs.into()),
            ("agent_started", self.agent_started.into()),
            ("by_status", self.by_status.json()),
        ])
    }
}

/// A run as the report lists it.
fn row(run: &PeriodRun) -> Value {
    json!({
        "run_id": run.run.id,
        "task_id": run.run.task_id,
        "status": run.run.status,
        "agent_started": run.agent_started,
        "reason": reason(run),
        "first_result_at": run.trail.first_result_at,
        "finished_at": run.run.finished_at,
        "blocks_task": blocks(&run.run),
        "summary": run.run.summary,
        "artifacts": run.run.artifacts,
    })
}

/// The daily report over `window`. `attention` is the list of
/// `reveil attention --all`, and `read` prices the requests a session made
/// in the window.
pub(super) fn report(
    source: &Source<'_>,
    window: Window,
    attention: Value,
    read: Reader<'_>,
) -> Result<Value> {
    let runs = source.runs(Scope::Touched, window.since, window.until)?;
    let tracked = source.tracked()?;

    let mut overall = Tally::default();
    let mut tasks = BTreeMap::<&str, Tally>::new();
    let mut reasons = Reasons::default();
    let mut reported: Vec<&PeriodRun> = Vec::new();
    let mut results = Vec::new();
    let mut resumed = Vec::new();
    let mut artifacts = Vec::new();
    for run in &runs {
        let Some(first) = run.trail.first_result_at else {
            continue;
        };
        let update = if window.contains(first) {
            false
        } else if first < window.since && run.run.finished_at.is_some_and(|at| window.contains(at))
        {
            // Reported before the period, resumed, and ended in it.
            true
        } else {
            continue;
        };
        for url in &run.run.artifacts {
            artifacts.push(json!({
                "url": url,
                "run_id": run.run.id,
                "task_id": run.run.task_id,
                "status": run.run.status,
                "resumed": update,
            }));
        }
        if update {
            let mut entry = row(run);
            entry["previous_status"] = json!(run.trail.status_before);
            resumed.push(entry);
            continue;
        }
        overall.add(run);
        tasks.entry(run.run.task_id.as_str()).or_default().add(run);
        reasons.add(run);
        reported.push(run);
        if !quiet(run) {
            results.push(row(run));
        }
    }

    // Every run that could have made a request in the period, whether or
    // not it reported in it.
    let mut sessions = Sessions::new(read);
    let mut cost = Cost::default();
    let mut spenders = BTreeMap::<&str, Cost>::new();
    for run in &runs {
        let Some(reading) = sessions.reading(&run.run) else {
            continue;
        };
        let one = Cost::session(&reading);
        cost.add(&one);
        spenders
            .entry(run.run.task_id.as_str())
            .or_default()
            .add(&one);
    }
    let mut cost_json = cost.json();
    cost_json["tasks"] = spenders
        .iter()
        .filter(|(_, cost)| cost.spend.requests > 0 || cost.partial())
        .map(|(task, cost)| {
            let paid = json!({
                "cost_usd": cost.usd(),
                "partial": cost.partial(),
                "requests": cost.spend.requests,
            });
            ((*task).to_owned(), paid)
        })
        .collect::<Map<String, Value>>()
        .into();

    let tasks: Map<String, Value> = tasks
        .iter()
        .map(|(task, tally)| ((*task).to_owned(), tally.json()))
        .collect();
    Ok(object([
        ("period", "daily".into()),
        ("basis", "first_result_at".into()),
        ("generated_at", json!(source.now)),
        ("since", json!(window.since)),
        ("until", json!(window.until)),
        ("statuses", overall.by_status.names()),
        ("overall", overall.json()),
        ("tasks", tasks.into()),
        ("reasons", reasons.json()),
        ("results", Value::Array(results)),
        ("skipped", skipped(reported.iter().copied())),
        ("resumed", Value::Array(resumed)),
        ("artifacts", Value::Array(artifacts)),
        ("attention", source.attention(&tracked, attention)?),
        ("active", active(&tracked)),
        ("cost", cost_json),
    ]))
}
