use serde_json::Value;
use tern_sdk::ui::{self, Icon, StatItem, Tone};
use tokio::runtime::Handle;

use super::{
    Cache, Outcome, Request, cost, count, dollars, duration_value, heading, link, loading, muted,
    run_button, summary, task_button, time, unavailable, warning, window,
};
use crate::{
    cli::{
        periodic,
        tern::{items, layout, run_tone, status_label},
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

impl Snapshot {
    pub(super) fn markdown(&self) -> &str {
        &self.markdown
    }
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
        let (period, basis, runs, cost_basis) = match self {
            Self::Daily => (
                "Last 24 hours",
                "Runs counted at their first result",
                "First results",
                "Requests made in this window",
            ),
            Self::Weekly => (
                "Last 7 days",
                "Runs counted by scheduled due time",
                "Runs due",
                "Full cost of runs due in this window",
            ),
        };
        let scope = layout::toolbar()
            .key("report-summary")
            .child(ui::badge(period));
        let summary = summary().meta(basis);
        let snapshot = match &cache.ready {
            None => {
                return page
                    .child(scope)
                    .child(summary.child(loading("Building report…")));
            }
            Some(Err(message)) => {
                return page.child(scope).child(summary.child(unavailable(
                    "Report unavailable",
                    message,
                    "Use Refresh to try again.",
                )));
            }
            Some(Ok(snapshot)) => snapshot,
        };
        let (label, icon) = if markdown {
            ("Back to report", Icon::X)
        } else {
            ("Markdown (JA)", Icon::ListChecks)
        };
        let report = &snapshot.value;
        let page = page.child(
            scope
                .child(
                    ui::button(label)
                        .key("report-markdown")
                        .icon(icon)
                        .on_click(()),
                )
                .children(markdown.then(|| {
                    ui::button("Copy Markdown")
                        .key("report-copy-markdown")
                        .icon(Icon::Clipboard)
                        .on_click(())
                }))
                .child(
                    muted(format!(
                        "Window: {} (end excluded)",
                        window(report, "since", "until")
                    ))
                    .title(format!("Generated: {}", time(&report["generated_at"]))),
                ),
        );
        if markdown {
            return page.child(
                layout::card("Markdown (JA)", Icon::ListChecks)
                    .key("markdown")
                    .meta(basis)
                    .child(ui::code(snapshot.markdown()).lang("markdown").wrap(true)),
            );
        }
        let overall = &report["overall"];
        let spend = &report["cost"];
        let current = if self == Self::Weekly {
            &report["attention"]["current"]
        } else {
            &report["attention"]
        };
        let attention_runs = items(&current["runs"]);
        let (needs_action, non_action) = attention_breakdown(current, attention_runs);
        let tone = if needs_action > 0 {
            Tone::Warning
        } else {
            Tone::Neutral
        };
        let action = StatItem::new("Needs action now", needs_action.to_string()).tone(tone);
        let action = match &non_action {
            Some(note) => action.sub(format!("+{note}")),
            None => action,
        };
        let partial = spend["partial"] == true;
        let mut summary = summary.child(ui::stats([
            StatItem::new(runs, count(&overall["runs"]).to_string()),
            StatItem::new("Agent starts", count(&overall["agent_started"]).to_string()),
            StatItem::new("Spend (USD)", cost(&spend["cost_usd"], partial)).sub(cost_basis),
            action,
            StatItem::new(
                "Active or queued now",
                count(&report["active"]["count"]).to_string(),
            ),
        ]));
        if count(&overall["runs"]) > 0 {
            let statuses = items(&report["statuses"]).iter().filter_map(Value::as_str);
            summary = summary.child(layout::toolbar().children(statuses.map(|status| {
                ui::badge(format!(
                    "{} {}",
                    status_label(status),
                    count(&overall["by_status"][status])
                ))
                .tone(run_tone(status))
            })));
        }
        if partial {
            summary = summary.child(warning(format!(
                "Spend is incomplete: {}/{} transcripts read; {} unpriced requests.",
                count(&spend["sessions_read"]),
                count(&spend["sessions"]),
                count(&spend["unpriced_requests"]),
            )));
        }
        let page = page.child(summary).child(current_attention(
            attention_runs,
            needs_action,
            non_action.as_deref(),
        ));
        match self {
            Self::Daily => page
                .child(result_rows(
                    "results",
                    "First results",
                    Icon::Check,
                    items(&report["results"]),
                    (
                        "No first results to review",
                        "See Summary for all counted results.",
                    ),
                    |run| format!("First result: {}", time(&run["first_result_at"])),
                ))
                .child(result_rows(
                    "resumed",
                    "Results after resume",
                    Icon::History,
                    items(&report["resumed"]),
                    (
                        "No resumed results",
                        "Runs that finish after resuming appear here.",
                    ),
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
                    (
                        "No failed or unresolved runs in this window",
                        "Use Daily to review recently reported results.",
                    ),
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
    empty: (&str, &str),
    row: impl FnMut(&Value) -> ui::Col<()>,
) -> ui::Card<()> {
    let card = layout::card(title, icon)
        .key(key)
        .meta(format!("{} listed", data.len()));
    row_items(card, data, empty, row)
}

fn row_items(
    card: ui::Card<()>,
    data: &[Value],
    (empty, hint): (&str, &str),
    row: impl FnMut(&Value) -> ui::Col<()>,
) -> ui::Card<()> {
    if data.is_empty() {
        card.child(layout::empty(empty, Icon::Info, hint))
    } else {
        card.collapsible(true).children(data.iter().map(row))
    }
}

fn run_row(run: &Value, detail: &str) -> ui::Col<()> {
    let status = run["status"].as_str().unwrap_or("unknown");
    let id = run["run_id"].as_str().unwrap_or_default();
    let mut head = layout::toolbar()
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
    empty: (&str, &str),
    detail: impl Fn(&Value) -> String,
) -> ui::Card<()> {
    rows(key, icon, label, data, empty, |run| {
        run_row(run, &detail(run))
    })
}

fn attention_breakdown(attention: &Value, runs: &[Value]) -> (u64, Option<String>) {
    let needs_action = attention["needs_action"].as_u64().unwrap_or_else(|| {
        runs.iter()
            .filter(|run| {
                !matches!(
                    run["category"].as_str(),
                    Some("waiting_for_merge" | "released")
                )
            })
            .count() as u64
    });
    let counts = &attention["counts"];
    let category_count = |category: &str| {
        if counts.is_object() {
            count(&counts[category])
        } else {
            runs.iter()
                .filter(|run| run["category"].as_str() == Some(category))
                .count() as u64
        }
    };
    let waiting_for_merge = category_count("waiting_for_merge");
    let released = category_count("released");
    let non_action = match (waiting_for_merge, released) {
        (0, 0) => None,
        (waiting, 0) => Some(format!("{waiting} waiting for merge")),
        (0, released) => Some(format!("{released} released")),
        (waiting, released) => Some(format!("{waiting} waiting for merge · {released} released")),
    };
    (needs_action, non_action)
}

fn current_attention(runs: &[Value], needs_action: u64, non_action: Option<&str>) -> ui::Card<()> {
    let total = runs.len();
    let verb = if needs_action == 1 { "needs" } else { "need" };
    let meta = match non_action {
        _ if total == 0 => "0 listed".into(),
        Some(note) => format!("{total} listed ({needs_action} {verb} action · {note})"),
        None if total as u64 != needs_action => {
            format!("{total} listed ({needs_action} {verb} action)")
        }
        None => format!("{total} listed"),
    };
    let card = layout::card("Current attention", Icon::Bell)
        .key("current-attention")
        .meta(meta);
    row_items(
        card,
        runs,
        (
            "No runs awaiting review or merge",
            "Open Runs to see active or queued work.",
        ),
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

fn artifacts(data: &[Value]) -> ui::Card<()> {
    rows(
        "artifacts",
        Icon::Branch,
        "Artifacts",
        data,
        (
            "No artifacts reported",
            "Links appear here when runs report artifacts.",
        ),
        |artifact| {
            let mut row =
                layout::toolbar().child(ui::text(artifact["task_id"].as_str().unwrap_or_default()));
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

fn skipped(data: &[Value]) -> ui::Card<()> {
    rows(
        "skipped",
        Icon::Info,
        "Skipped, missed or cancelled runs",
        data,
        ("None in this window", "See Summary for other outcomes."),
        |entry| {
            let task = entry["task_id"].as_str().unwrap_or_default();
            let status = entry["status"].as_str().unwrap_or("unknown");
            ui::col().child(
                layout::toolbar()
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

fn tasks(report: &Value, period: Period) -> ui::Card<()> {
    let tallies = &report["tasks"];
    let daily_cost = (period == Period::Daily)
        .then(|| report["cost"]["tasks"].as_object())
        .flatten();
    let mut ids = tallies
        .as_object()
        .into_iter()
        .flat_map(|value| value.keys())
        .chain(
            daily_cost
                .into_iter()
                .flat_map(|value| value.keys())
                .filter(|id| tallies.get(*id).is_none()),
        )
        .peekable();
    let panel = layout::card("By task", Icon::ListChecks).key("task-summary");
    if ids.peek().is_none() {
        return panel.child(layout::empty(
            "No task activity in this window",
            Icon::ListChecks,
            "Use Analytics to look at a longer period.",
        ));
    }
    panel
        .collapsible(true)
        .collapsed(true)
        .children(ids.map(|id| {
            let tally = &tallies[id];
            let mut facts = layout::toolbar()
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
            facts
        }))
}

fn week_waits(attention: &Value) -> ui::Card<()> {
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
        (
            "No recorded waits",
            "See Current attention for runs waiting now.",
        ),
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

fn week_costs(report: &Value) -> ui::Card<()> {
    let previous = &report["previous"];
    let total = &previous["overall"];
    let mut panel = layout::card("Cost increases and no-change runs", Icon::Chart)
        .key("week-costs")
        .collapsible(true);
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
        panel = panel.child(layout::empty(
            "No recorded cost increase or rise in no-change launches",
            Icon::Check,
            "Use Analytics to inspect the spend by task or model.",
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
            layout::toolbar()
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

fn forecast(value: &Value) -> ui::Card<()> {
    let mut panel = layout::card("Congestion forecast", Icon::Gauge)
        .key("forecast")
        .meta("Next 7 days");
    if let Some(message) = value["error"].as_str() {
        return panel.child(unavailable(
            "Forecast unavailable",
            message,
            "Check the schedule configuration, then use Refresh.",
        ));
    }
    panel = panel.collapsible(true);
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
        panel = panel.child(if partial {
            layout::empty(
                "No busiest hours can be identified from the known load",
                Icon::Info,
                "Review the incomplete estimates above.",
            )
        } else {
            layout::empty(
                "No projected slot use",
                Icon::Gauge,
                "Open Schedule to see upcoming work.",
            )
        });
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
    use super::super::{MARKDOWN, Pane, Reports};
    use super::*;
    use serde_json::json;
    use tern_sdk::{Event, Input, View, wire::Action};

    #[test]
    fn copy_markdown_queues_the_active_reports_unmodified_markdown_once() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(
            Some(dir.path().join("config.toml")),
            Some(dir.path().into()),
        )
        .unwrap();
        let report = |markdown: &str| Cache {
            ready: Some(Ok(Snapshot {
                value: Value::Null,
                markdown: markdown.into(),
            })),
            ..Cache::default()
        };
        let daily = "# 日次レポート\n\n- 結果";
        let weekly = "# 週次レポート\n\n- 結果";
        let mut reports = Reports {
            daily: report(daily),
            weekly: report(weekly),
            ..Reports::default()
        };
        let click = |id: &str| {
            Input::Event(Event::Action(Action {
                id: id.into(),
                act: "click".into(),
                ..Action::default()
            }))
        };

        for (pane, markdown) in [(Pane::Daily, daily), (Pane::Weekly, weekly)] {
            reports.select(pane, &paths);
            let text = reports.view(ui::col()).plain(200);
            assert!(text.contains("Markdown (JA)"));
            assert!(!text.contains("Copy Markdown"));

            assert!(reports.handle(&paths, &click(MARKDOWN)));
            let text = reports.view(ui::col()).plain(200);
            assert!(text.contains("Back to report"));
            assert!(text.contains("Copy Markdown"));

            let copy = click("main.body.report-summary.report-copy-markdown");
            assert!(reports.handle(&paths, &copy));
            assert_eq!(reports.take_clipboard().as_deref(), Some(markdown));
            assert_eq!(reports.take_clipboard(), None);
        }
    }

    fn report_text(period: Period, value: Value) -> String {
        let cache = Cache {
            ready: Some(Ok(Snapshot {
                value,
                markdown: String::new(),
            })),
            ..Cache::default()
        };
        View::new()
            .main(period.view(ui::col(), &cache, false))
            .plain(200)
    }

    #[test]
    fn periodic_reports_explain_why_waiting_to_merge_does_not_need_action() {
        let attention = json!({
            "needs_action": 2,
            "counts": {"needs_reply": 1, "failed": 1, "waiting_for_merge": 1},
            "runs": [
                {"category": "needs_reply"},
                {"category": "failed"},
                {"category": "waiting_for_merge"},
            ],
        });
        for (period, value) in [
            (Period::Daily, json!({"attention": &attention})),
            (Period::Weekly, json!({"attention": {"current": attention}})),
        ] {
            let text = report_text(period, value);
            assert!(text.contains("Needs action now: 2 (+1 waiting for merge)"));
            assert!(
                text.contains("Current attention  3 listed (2 need action · 1 waiting for merge)")
            );
        }
    }

    #[test]
    fn current_attention_can_explain_released_runs_without_summary_counts() {
        let text = report_text(
            Period::Daily,
            json!({
                "attention": {
                    "runs": [
                        {"category": "needs_reply"},
                        {"category": "waiting_for_merge"},
                        {"category": "released"},
                    ],
                },
            }),
        );
        assert!(text.contains("Needs action now: 1 (+1 waiting for merge · 1 released)"));
        assert!(text.contains(
            "Current attention  3 listed (1 needs action · 1 waiting for merge · 1 released)"
        ));
    }

    #[test]
    fn resumed_results_and_artifacts_are_visible_without_counting_another_first_result() {
        let text = report_text(
            Period::Daily,
            json!({
                "overall": {"runs": 0},
                "resumed": [{"run_id": "nightly-1", "task_id": "nightly", "status": "success", "previous_status": "attention"}],
                "artifacts": [{"run_id": "nightly-1", "task_id": "nightly", "url": "https://example.test/pull/1", "resumed": true}],
            }),
        );
        assert!(text.contains("First results: 0"));
        assert!(text.contains("Previous result: Attention"));
        assert!(text.contains("https://example.test/pull/1"));
    }

    #[test]
    fn an_unavailable_forecast_is_not_presented_as_empty_capacity() {
        let text = View::new()
            .main(forecast(&json!({"error": "no config"})))
            .plain(160);
        assert!(text.contains("Forecast unavailable"));
        assert!(text.contains("no config"));
        assert!(text.contains("use Refresh"));
        assert!(!text.contains("No projected slot use"));
    }
}
