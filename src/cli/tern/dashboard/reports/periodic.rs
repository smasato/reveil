use serde_json::Value;
use tern_sdk::ui::{self, Icon, StatItem, Tone};
use tokio::runtime::Handle;

use super::{
    Cache, Outcome, Request, cost, count, dollars, duration_value, error, heading, link, loading,
    muted, run_button, section, task_button, time, warning, window,
};
use crate::{
    cli::{
        periodic,
        tern::{items, run_tone, status_label},
    },
    paths::Paths,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Period {
    Daily,
    Weekly,
}

pub(super) struct Snapshot {
    value: Value,
    markdown: String,
}

impl Request for Period {
    type Snapshot = Snapshot;

    fn load(self, paths: &Paths, runtime: &Handle) -> Outcome<Snapshot> {
        let period = match self {
            Self::Daily => "daily",
            Self::Weekly => "weekly",
        };
        let value = runtime
            .block_on(periodic::build(paths, period, None, None))
            .map_err(|error| format!("{error:#}"))?;
        let markdown = periodic::markdown(&value);
        Ok(Snapshot { value, markdown })
    }
}

impl Period {
    pub(super) fn view(
        self,
        page: ui::Col<()>,
        cache: &Cache<Self>,
        markdown: bool,
    ) -> ui::Col<()> {
        let (title, icon, basis, runs, cost_basis) = match self {
            Self::Daily => (
                "Daily report",
                Icon::Clock,
                "Last 24 hours · A run is counted when it first reports a result.",
                "First results",
                "Requests made in this window",
            ),
            Self::Weekly => (
                "Weekly report",
                Icon::History,
                "Last 7 days · Runs are counted by their scheduled due time.",
                "Runs due",
                "Full cost of runs due in this window",
            ),
        };
        let head = heading(icon, title).key("report-summary").wrap(true);
        let snapshot = match &cache.ready {
            None => return page.child(head).child(loading("Building report…")),
            Some(Err(message)) => {
                return page
                    .child(head)
                    .child(error(format!("Report unavailable: {message}")))
                    .child(muted("Use Refresh to try again."));
            }
            Some(Ok(snapshot)) => snapshot,
        };
        let (label, icon) = if markdown {
            ("Back to report", Icon::X)
        } else {
            ("Japanese Markdown", Icon::ListChecks)
        };
        let report = &snapshot.value;
        let page = page
            .child(
                head.child(
                    ui::button(label)
                        .key("report-markdown")
                        .icon(icon)
                        .on_click(()),
                ),
            )
            .child(muted(basis))
            .child(ui::text(format!(
                "Window: {} (end excluded)",
                window(report, "since", "until")
            )))
            .child(muted(format!(
                "Generated: {}",
                time(&report["generated_at"])
            )));
        if markdown {
            return page.child(
                ui::code(snapshot.markdown.as_str())
                    .lang("markdown")
                    .wrap(true),
            );
        }
        let overall = &report["overall"];
        let spend = &report["cost"];
        let current = if self == Self::Weekly {
            &report["attention"]["current"]
        } else {
            &report["attention"]
        };
        let needs_action = count(&current["needs_action"]);
        let partial = spend["partial"] == true;
        let mut page = page.child(ui::stats([
            StatItem::new(runs, count(&overall["runs"]).to_string()),
            StatItem::new("Agent starts", count(&overall["agent_started"]).to_string()),
            StatItem::new("Spend (USD)", cost(&spend["cost_usd"], partial)).sub(cost_basis),
            StatItem::new("Needs action now", needs_action.to_string()).tone(if needs_action > 0 {
                Tone::Warning
            } else {
                Tone::Neutral
            }),
            StatItem::new(
                "Active or queued now",
                count(&report["active"]["count"]).to_string(),
            ),
        ]));
        if partial {
            page = page.child(warning(format!(
                "Spend is incomplete: {}/{} transcripts read; {} unpriced requests.",
                count(&spend["sessions_read"]),
                count(&spend["sessions"]),
                count(&spend["unpriced_requests"]),
            )));
        }
        let mut outcomes = ui::row().gap("sm").wrap(true);
        for status in items(&report["statuses"]).iter().filter_map(Value::as_str) {
            outcomes = outcomes.child(
                ui::badge(format!(
                    "{} {}",
                    status_label(status),
                    count(&overall["by_status"][status])
                ))
                .tone(run_tone(status)),
            );
        }
        if count(&overall["runs"]) > 0 {
            page = page.child(outcomes);
        }
        page = page.child(current_attention(current));
        match self {
            Self::Daily => page
                .child(result_rows(
                    "results",
                    "First results",
                    Icon::Check,
                    items(&report["results"]),
                    |run| format!("First result: {}", time(&run["first_result_at"])),
                ))
                .child(result_rows(
                    "resumed",
                    "Results after resume",
                    Icon::History,
                    items(&report["resumed"]),
                    |run| {
                        let before = run["previous_status"].as_str().map(status_label);
                        let finished = time(&run["finished_at"]);
                        match before {
                            Some(before) => {
                                format!("Previous result: {before} · Finished: {finished}")
                            }
                            None => format!("Previous result unknown · Finished: {finished}"),
                        }
                    },
                ))
                .child(artifacts(items(&report["artifacts"])))
                .child(skipped(items(&report["skipped"])))
                .child(tasks(report, self)),
            Self::Weekly => page
                .child(result_rows(
                    "failures",
                    "Failed or unresolved runs",
                    Icon::Warn,
                    items(&report["failures"]["runs"]),
                    |run| format!("Due: {}", time(&run["scheduled_at"])),
                ))
                .child(week_waits(&report["attention"]))
                .child(week_costs(report))
                .child(forecast(&report["forecast"]))
                .child(skipped(items(&report["failures"]["skipped"])))
                .child(tasks(report, self)),
        }
    }
}

fn rows(
    key: &str,
    icon: Icon,
    title: &str,
    data: &[Value],
    empty: &str,
    row: impl FnMut(&Value) -> ui::Col<()>,
) -> ui::Section<()> {
    let section = section(key, icon, format!("{title} · {}", data.len())).collapsible(true);
    if data.is_empty() {
        section.child(muted(empty))
    } else {
        section.children(data.iter().map(row))
    }
}

fn run_row(run: &Value, detail: &str) -> ui::Col<()> {
    let status = run["status"].as_str().unwrap_or("unknown");
    let id = run["run_id"].as_str().unwrap_or_default();
    let mut head = ui::row()
        .gap("sm")
        .wrap(true)
        .child(ui::text(run["task_id"].as_str().unwrap_or_default()))
        .child(ui::badge(status_label(status)).tone(run_tone(status)));
    if !id.is_empty() {
        head = head.child(run_button(id));
    }
    if run["blocks_task"] == true {
        head = head.child(ui::badge("Blocks task").tone(Tone::Warning));
    }
    let mut row = ui::col().child(head).child(muted(detail));
    if let Some(reason) = run["reason"].as_str() {
        row = row.child(muted(format!("Reason: {}", status_label(reason))));
    }
    if let Some(summary) = run["summary"]
        .as_str()
        .and_then(|text| text.lines().map(str::trim).find(|line| !line.is_empty()))
    {
        row = row.child(ui::text(crate::cli::truncate(summary, 160)));
    }
    row
}

fn result_rows(
    key: &str,
    label: &str,
    icon: Icon,
    data: &[Value],
    detail: impl Fn(&Value) -> String,
) -> ui::Section<()> {
    rows(key, icon, label, data, "None in this window.", |run| {
        run_row(run, &detail(run))
    })
}

fn current_attention(attention: &Value) -> ui::Section<()> {
    rows(
        "current-attention",
        Icon::Bell,
        "Current attention",
        items(&attention["runs"]),
        "No runs require review or are waiting for merge.",
        |run| {
            let category = run["category"].as_str().unwrap_or("unclassified");
            let label = match category {
                "pr_closed" => "PR closed without merge".into(),
                "unclassified" => "State unclassified".into(),
                _ => status_label(category),
            };
            let detail = if run["waiting_secs"].is_null() {
                label
            } else {
                format!("{label} · Waiting {}", duration_value(&run["waiting_secs"]))
            };
            run_row(run, &detail)
        },
    )
}

fn artifacts(data: &[Value]) -> ui::Section<()> {
    rows(
        "artifacts",
        Icon::Branch,
        "Artifacts",
        data,
        "No artifacts reported.",
        |artifact| {
            let mut row = ui::row()
                .gap("sm")
                .wrap(true)
                .child(ui::text(artifact["task_id"].as_str().unwrap_or_default()));
            if artifact["resumed"] == true {
                row = row.child(ui::badge("After resume"));
            }
            if let Some(id) = artifact["run_id"].as_str() {
                row = row.child(run_button(id));
            }
            ui::col()
                .child(row)
                .child(link(artifact["url"].as_str().unwrap_or_default()))
        },
    )
}

fn skipped(data: &[Value]) -> ui::Section<()> {
    rows(
        "skipped",
        Icon::Info,
        "Skipped, missed or cancelled",
        data,
        "None in this window.",
        |entry| {
            let task = entry["task_id"].as_str().unwrap_or_default();
            let status = entry["status"].as_str().unwrap_or("unknown");
            ui::col().child(
                ui::row()
                    .gap("sm")
                    .wrap(true)
                    .child(task_button(task))
                    .child(ui::text(format!(
                        "{} {} · {}",
                        count(&entry["count"]),
                        status_label(status),
                        status_label(entry["reason"].as_str().unwrap_or("unrecorded")),
                    ))),
            )
        },
    )
}

fn tasks(report: &Value, period: Period) -> ui::Section<()> {
    let tallies = &report["tasks"];
    let daily_cost = (period == Period::Daily)
        .then(|| report["cost"]["tasks"].as_object())
        .flatten();
    let ids = tallies
        .as_object()
        .into_iter()
        .flat_map(|value| value.keys())
        .chain(
            daily_cost
                .into_iter()
                .flat_map(|value| value.keys())
                .filter(|id| tallies.get(*id).is_none()),
        );
    let mut panel = section("task-summary", Icon::ListChecks, "By task")
        .collapsible(true)
        .collapsed(true);
    let mut any = false;
    for id in ids {
        any = true;
        let tally = &tallies[id];
        let mut facts = ui::row()
            .gap("sm")
            .wrap(true)
            .child(task_button(id))
            .child(ui::text(format!(
                "Runs {} · Agent starts {}",
                count(&tally["runs"]),
                count(&tally["agent_started"]),
            )));
        let spent = match period {
            Period::Daily => daily_cost
                .and_then(|value| value.get(id))
                .map(|v| (&v["cost_usd"], v["partial"] == true)),
            Period::Weekly => Some((&tally["cost_usd"], tally["cost_partial"] == true)),
        };
        if let Some((usd, partial)) = spent {
            facts = facts.child(muted(format!("Spend {}", cost(usd, partial))));
        }
        panel = panel.child(facts);
    }
    if any {
        panel
    } else {
        panel.child(muted("No task activity in this window."))
    }
}

fn week_waits(attention: &Value) -> ui::Section<()> {
    let data = items(&attention["runs"]);
    let state = |run: &Value| {
        if run["open"] == true {
            "Still waiting"
        } else {
            "Wait ended"
        }
    };
    rows(
        "week-waits",
        Icon::Bell,
        "Waits for runs due in this window",
        data,
        "No recorded waits.",
        |run| {
            run_row(
                run,
                &format!(
                    "{} · {} total",
                    state(run),
                    duration_value(&run["wait_secs"])
                ),
            )
        },
    )
    .child(muted(format!(
        "Human {} · Merge {} · Unclassified {}",
        duration_value(&attention["human_wait_secs"]),
        duration_value(&attention["merge_wait_secs"]),
        duration_value(&attention["unclassified_wait_secs"]),
    )))
}

fn week_costs(report: &Value) -> ui::Section<()> {
    let previous = &report["previous"];
    let total = &previous["overall"];
    let mut panel = section(
        "week-costs",
        Icon::Chart,
        "Cost increases and no-change runs",
    );
    if !previous.is_null() {
        panel = panel.child(muted(format!(
            "Previous window: {} · {} runs · {}",
            window(previous, "since", "until"),
            count(&total["runs"]),
            cost(&total["cost_usd"], total["cost_partial"] == true),
        )));
    }
    let waste = &report["no_change_waste"];
    panel = panel.child(ui::text(format!(
        "No changes after agent launch: {} runs · {}",
        count(&waste["runs"]),
        cost(&waste["cost_usd"], waste["partial"] == true),
    )));
    let increases = items(&report["increased"]);
    if increases.is_empty() {
        panel = panel.child(muted(
            "No recorded cost increase or rise in no-change launches.",
        ));
    }
    for task in increases {
        let id = task["task_id"].as_str().unwrap_or_default();
        let before = &task["previous_cost_usd"];
        let after = &task["cost_usd"];
        let change = if task["cost_partial"] == true {
            None
        } else {
            before
                .as_f64()
                .zip(after.as_f64())
                .map(|(before, after)| after - before)
        };
        let change = match change {
            Some(change) if change > 0.0 => format!("+{}", dollars(change)),
            Some(change) => dollars(change),
            None => "change unknown".into(),
        };
        panel = panel.child(
            ui::row()
                .gap("sm")
                .wrap(true)
                .child(task_button(id))
                .child(ui::text(format!(
                    "{} → {} ({change})",
                    cost(before, previous["tasks"][id]["cost_partial"] == true),
                    cost(after, report["tasks"][id]["cost_partial"] == true),
                )))
                .child(muted(format!(
                    "Runs {} → {} · No-change launches {} → {}",
                    count(&task["previous_runs"]),
                    count(&task["runs"]),
                    count(&task["previous_no_change_runs"]),
                    count(&task["no_change_runs"])
                ))),
        );
    }
    panel
}

fn forecast(value: &Value) -> ui::Section<()> {
    let mut panel = section("forecast", Icon::Gauge, "Congestion forecast · next 7 days");
    if let Some(message) = value["error"].as_str() {
        return panel.child(error(format!("Forecast unavailable: {message}")));
    }
    let capacity = &value["capacity"];
    let slots = &capacity["slots"];
    let unknown = ["occurrences", "follow_ups", "running", "queued"]
        .map(|key| count(&capacity["unknown"][key]));
    let errors = items(&value["errors"]);
    let partial = unknown.iter().any(|&count| count > 0) || !errors.is_empty();
    let partial_label = if partial { " (partial)" } else { "" };
    panel = panel
        .child(muted(window(value, "from", "until")))
        .child(ui::stats([
            StatItem::new("Occurrences", count(&value["total"]["count"]).to_string()),
            StatItem::new(
                "Pending follow-ups",
                count(&value["follow_ups"]["count"]).to_string(),
            ),
            StatItem::new(
                "Peak slots",
                format!(
                    "{} / {}{partial_label}",
                    count(&slots["peak"]),
                    count(&slots["limit"])
                ),
            ),
            StatItem::new(
                "Projected wait",
                format!(
                    "{}{partial_label}",
                    duration_value(&capacity["waits"]["expected_secs"])
                ),
            )
            .sub(format!(
                "{} delayed runs{partial_label}",
                count(&capacity["waits"]["expected_runs"])
            )),
        ]));
    if partial {
        panel = panel.child(warning(format!(
            "Partial forecast: {} occurrences, {} checks, {} running and {} queued have no estimate; {} task schedules could not be read.",
            unknown[0], unknown[1], unknown[2], unknown[3], errors.len(),
        )));
    }
    if let Some(message) = value["load_error"].as_str() {
        panel = panel.child(warning(format!("Run history unavailable: {message}")));
    }
    for failure in errors {
        panel = panel.child(warning(format!(
            "{}: {}",
            failure["task"].as_str().unwrap_or_default(),
            failure["error"].as_str().unwrap_or_default()
        )));
    }
    if let Some(note) = super::labeled_ids("Not modeled", &capacity["not_projected"]) {
        panel = panel.child(muted(note.replace('_', " ")));
    }
    let busy = items(&value["busiest"]);
    if busy.is_empty() {
        panel = panel.child(muted(if partial {
            "No busiest hours can be identified from the known load."
        } else {
            "No projected slot use."
        }));
    } else {
        panel = panel.child(heading(Icon::Activity, "Busiest hours with estimates"));
    }
    for hour in busy {
        let share = hour["forecast"]["slots"]["use"]
            .as_f64()
            .unwrap_or_default();
        panel = panel.child(ui::text(format!(
            "{} · {:.0}% slot use · {} waiting",
            time(&hour["start"]),
            share * 100.0,
            duration_value(&hour["forecast"]["waiting_secs"]),
        )));
    }
    if let Some(resources) = capacity["resources"].as_object() {
        for (name, resource) in resources {
            panel = panel.child(muted(format!(
                "{name} · Peak {} / {} · {} waiting{partial_label}",
                count(&resource["peak"]),
                count(&resource["limit"]),
                duration_value(&resource["waiting_secs"]),
            )));
        }
    }
    for task in items(&value["unestimated_tasks"]) {
        panel = panel.child(muted(format!(
            "{} · {} occurrences unestimated ({})",
            task["task_id"].as_str().unwrap_or_default(),
            count(&task["count"]),
            status_label(task["missing"].as_str().unwrap_or("unknown")),
        )));
    }
    panel
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tern_sdk::View;

    #[test]
    fn resumed_results_and_artifacts_are_visible_without_counting_another_first_result() {
        let value = json!({
            "overall": {"runs": 0},
            "resumed": [{"run_id": "nightly-1", "task_id": "nightly", "status": "success", "previous_status": "attention"}],
            "artifacts": [{"run_id": "nightly-1", "task_id": "nightly", "url": "https://example.test/pull/1", "resumed": true}],
        });
        let cache = Cache {
            ready: Some(Ok(Snapshot {
                value,
                markdown: String::new(),
            })),
            ..Cache::default()
        };
        let text = View::new()
            .main(Period::Daily.view(ui::col(), &cache, false))
            .plain(200);
        assert!(text.contains("First results · 0"));
        assert!(text.contains("Previous result: Attention"));
        assert!(text.contains("https://example.test/pull/1"));
    }

    #[test]
    fn an_unavailable_forecast_is_not_presented_as_empty_capacity() {
        let text = View::new()
            .main(forecast(&json!({"error": "no config"})))
            .plain(160);
        assert!(text.contains("Forecast unavailable: no config"));
        assert!(!text.contains("No projected slot use"));
    }
}
