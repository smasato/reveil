//! Which machine a run belongs to, and how the machines are doing.
use super::{EMPTY, items, layout, operations, time_cell, timestamp};
use crate::cli::worker::{Availability, RunMachine, availability, load_text, run_machine};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::collections::BTreeSet;
use tern_sdk::ui::{self, Column, Icon, SelectOption, TableRow, TextCell, Tone};

/// Picks the runs without a machine. Not a valid `worker_id`.
pub(super) const UNRECORDED: &str = "-";

fn name<'a>(run: &'a Value, key: &str) -> Option<&'a str> {
    run[key].as_str().filter(|name| !name.is_empty())
}

/// The machine that has the run and the one it was requested on. They differ
/// only while another machine checks whether there is work to do.
pub(super) fn names(run: &Value) -> impl Iterator<Item = &str> {
    ["worker_id", "requested_worker"]
        .into_iter()
        .filter_map(|key| name(run, key))
}

pub(super) fn matches(run: &Value, pick: &str) -> bool {
    match pick {
        "" => true,
        UNRECORDED => names(run).next().is_none(),
        _ => names(run).any(|name| name == pick),
    }
}

pub(super) fn cell(run: &Value) -> Option<TextCell> {
    let machine = run_machine(run)?;
    let cell = TextCell::new(machine.text());
    Some(match machine {
        RunMachine::Checking { checker, requested } => cell.title(format!(
            "{checker} runs the preflight checks. Only {requested} may execute the run."
        )),
        RunMachine::Requested(_) => {
            cell.title("Not started. Only this machine may execute the run.")
        }
        RunMachine::Assigned(_) => cell,
    })
}

/// The machines the daemon knows, whether or not a loaded run names them.
pub(super) fn known(status: &Value) -> impl Iterator<Item = &str> {
    name(status, "worker_id").into_iter().chain(
        items(&status["workers"])
            .iter()
            .filter_map(|worker| name(worker, "id")),
    )
}

/// The choices of a run list's worker filter.
pub(super) struct Workers<'a>(BTreeSet<&'a str>);

impl<'a> Workers<'a> {
    pub(super) fn new(names: impl IntoIterator<Item = &'a str>, selected: &'a str) -> Self {
        Self(
            names
                .into_iter()
                .chain([selected])
                .filter(|name| !name.is_empty() && *name != UNRECORDED)
                .collect(),
        )
    }

    /// With a single machine there is nothing to choose between.
    pub(super) fn selector(&self, selected: &str, unrecorded: &str) -> Option<ui::Select<()>> {
        if self.0.len() < 2 && selected.is_empty() {
            return None;
        }
        let mut options = vec![SelectOption::new("", "All")];
        options.extend(self.0.iter().map(|name| SelectOption::new(*name, *name)));
        options.push(SelectOption::new(UNRECORDED, unrecorded));
        Some(
            ui::select()
                .key("worker")
                .label("Machine")
                .size(ui::Size::Sm)
                .value(selected)
                .options(options),
        )
    }
}

pub(super) fn chip(selected: &str, unrecorded: &str) -> Option<ui::Button<()>> {
    let label = match selected {
        "" => return None,
        UNRECORDED => unrecorded,
        name => name,
    };
    Some(layout::chip("clear-worker", &format!("Machine: {label}")))
}

fn state(availability: Availability<'_>) -> TextCell {
    match availability {
        Availability::NotReported => TextCell::new("Not reported")
            .dot(Tone::Warning)
            .title("No contact since the daemon started."),
        Availability::Offline => TextCell::new("Offline")
            .dot(Tone::Warning)
            .title("New runs start elsewhere. Runs requested on this machine wait for it."),
        Availability::Unavailable(why) => {
            TextCell::new(format!("Unavailable · {why}")).dot(Tone::Warning)
        }
        Availability::AtCapacity => TextCell::new("At capacity").dot(Tone::Neutral),
        Availability::Available => TextCell::new("Available").dot(Tone::Success),
    }
}

/// The tasks of `ids`, or the ID of a run this machine no longer tracks.
fn tasks(status: &Value, ids: &Value) -> String {
    let runs = items(&status["runs"]);
    items(ids)
        .iter()
        .filter_map(Value::as_str)
        .map(|id| {
            runs.iter()
                .find(|run| run["id"] == id)
                .and_then(|run| name(run, "task_id"))
                .unwrap_or(id)
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// The workers this machine delegates to and the origin it executes runs for.
/// `configured` holds the workers that tasks name; one that never reported is
/// missing from `status`.
pub(super) fn card(
    status: &Value,
    configured: &BTreeSet<String>,
    now: DateTime<Utc>,
) -> Option<ui::Card<()>> {
    let workers = items(&status["workers"]);
    let origin = &status["origin"];
    let or_empty = |text: String| if text.is_empty() { EMPTY.into() } else { text };
    let (mut low_quota, mut loads) = (false, false);
    let mut rows: Vec<_> = workers
        .iter()
        .map(|worker| {
            let id = name(worker, "id").unwrap_or(EMPTY);
            let availability = availability(worker);
            let capacity = match availability {
                Availability::Available | Availability::AtCapacity => worker["capacity"].as_u64(),
                _ => None,
            };
            let (low, load) = if !availability.online() {
                (String::new(), None)
            } else {
                let low = items(&worker["low_providers"])
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ");
                (low, load_text(&worker["load"]))
            };
            low_quota |= !low.is_empty();
            loads |= load.is_some();
            TableRow::new(id)
                .cell("worker", id)
                .cell("state", state(availability))
                .cell(
                    "free",
                    capacity.map_or_else(|| EMPTY.into(), |n| n.to_string()),
                )
                .cell("load", load.unwrap_or_else(|| EMPTY.into()))
                .cell("runs", or_empty(tasks(status, &worker["runs"])))
                .cell("low", or_empty(low))
                .cell(
                    "seen",
                    timestamp(&worker["last_seen_at"])
                        .map_or_else(|| TextCell::new(EMPTY), |at| time_cell(at, now)),
                )
        })
        .collect();
    rows.extend(
        configured
            .iter()
            .filter(|id| !workers.iter().any(|worker| worker["id"] == id.as_str()))
            .map(|id| {
                TableRow::new(id)
                    .cell("worker", id.as_str())
                    .cell("state", state(Availability::NotReported))
                    .cell("free", EMPTY)
                    .cell("load", EMPTY)
                    .cell("runs", EMPTY)
                    .cell("low", EMPTY)
                    .cell("seen", EMPTY)
            }),
    );
    if rows.is_empty() && !origin.is_object() {
        return None;
    }
    let mut card = layout::card("Machines", Icon::Server)
        .key("overview-workers")
        .children(load_text(&status["load"]).map(|load| {
            ui::text(format!("CPU / memory of this machine: {load}")).tone(Tone::Muted)
        }));
    if let Some(from) = name(origin, "origin") {
        let delegated = tasks(status, &origin["runs"]);
        card = card
            .child(ui::text(format!("Origin: {from}")))
            .child(match timestamp(&origin["last_contact_at"]) {
                Some(at) => operations::when("Last contact", at, now).tone(Tone::Muted),
                None => ui::text("No contact since the daemon started").tone(Tone::Warning),
            })
            .children(
                name(origin, "error").map(|error| ui::text(error.to_owned()).tone(Tone::Error)),
            )
            .children(
                (!delegated.is_empty()).then(|| ui::text(format!("Delegated runs: {delegated}"))),
            );
    }
    if !rows.is_empty() {
        let mut table = ui::table()
            .key("workers")
            .col(Column::new("worker", "Machine").priority(6.))
            .col(Column::new("state", "Status").priority(5.))
            .col(Column::new("free", "Can accept").priority(4.))
            .col(
                Column::new("runs", "Delegated runs")
                    .grow(1.)
                    .priority(3.)
                    .truncate(ui::Truncate::End),
            );
        if loads {
            table = table.col(Column::new("load", "CPU / memory").priority(3.7));
        }
        if low_quota {
            table = table.col(Column::new("low", "Low remaining quota").priority(3.5));
        }
        card = card.child(
            table
                .col(Column::new("seen", "Last report").priority(2.))
                .rows(rows),
        );
    }
    Some(card)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tern_sdk::View;

    fn render(status: &Value, configured: &[&str]) -> Option<String> {
        let now = "2026-12-13T12:00:00Z".parse().unwrap();
        let configured = configured.iter().map(|id| (*id).to_owned()).collect();
        card(status, &configured, now).map(|card| View::new().main(card).plain(200))
    }

    #[test]
    fn the_card_tells_why_each_worker_cannot_accept_runs() {
        let status = json!({
            "runs": [{"id": "run-1", "task_id": "nightly"}],
            "workers": [
                {"id": "busy", "online": true, "capacity": 0, "unavailable": null,
                    "low_providers": [], "runs": ["run-1", "gone"],
                    "last_seen_at": "2026-12-13T11:59:55Z"},
                {"id": "laptop", "online": true, "capacity": 7, "unavailable": "not on AC power",
                    "low_providers": [], "runs": []},
                {"id": "open", "online": true, "capacity": 3, "unavailable": null,
                    "load": {"cpu": 12.4, "memory": 55.5},
                    "low_providers": ["anthropic"], "runs": []},
                {"id": "remote", "online": false, "capacity": 8, "unavailable": null,
                    "load": {"cpu": 67, "memory": 44},
                    "low_providers": ["stale"], "runs": []},
            ]
        });
        let text = render(&status, &["open", "unseen"]).unwrap();
        let row = |id: &str| text.lines().find(|line| line.contains(id)).unwrap();
        assert!(
            text.contains("Can accept") && text.contains("Low remaining quota"),
            "{text}"
        );
        assert!(row("busy").contains("At capacity") && row("busy").contains("nightly, gone"));
        assert!(
            row("busy").split_whitespace().any(|word| word == "0"),
            "{text}"
        );
        assert!(row("laptop").contains("not on AC power") && !row("laptop").contains('7'));
        assert!(row("open").contains("Available") && row("open").contains("anthropic"));
        assert!(row("open").contains('3'), "{text}");
        assert!(row("open").contains("12% / 56%"), "{text}");
        assert!(row("remote").contains("Offline") && !row("remote").contains('8'));
        assert!(
            !row("remote").contains('%') && !text.contains("stale"),
            "{text}"
        );
        assert!(row("unseen").contains("Not reported"));
        assert_eq!(text.matches("open").count(), 1, "{text}");
    }

    #[test]
    fn the_card_shows_the_origin_and_stays_away_without_delegation() {
        assert!(
            render(
                &json!({"worker_id": "mini", "workers": [], "origin": null}),
                &[]
            )
            .is_none()
        );
        assert!(render(&Value::Null, &[]).is_none());
        let mut status = json!({
            "runs": [{"id": "run-1", "task_id": "nightly"}], "workers": [],
            "origin": {"origin": "mini", "last_contact_at": "2026-12-13T11:58:00Z",
                "error": "Connection refused", "runs": ["run-1"]}
        });
        let text = render(&status, &[]).unwrap();
        for expected in [
            "Machines",
            "Origin: mini",
            "2m ago",
            "Connection refused",
            "Delegated runs: nightly",
        ] {
            assert!(text.contains(expected), "{expected}: {text}");
        }
        assert!(!text.contains("Can accept"), "{text}");
        status["origin"]["last_contact_at"] = Value::Null;
        assert!(render(&status, &[]).unwrap().contains("No contact"));
    }

    #[test]
    fn a_run_under_checks_belongs_to_both_machines() {
        let mut run =
            json!({"status": "queued", "worker_id": "mini", "requested_worker": "studio"});
        assert!(matches(&run, "mini") && matches(&run, "studio") && matches(&run, ""));
        assert!(!matches(&run, "other") && !matches(&run, UNRECORDED));
        assert!(matches(&json!({"worker_id": null}), UNRECORDED));
        let show = |run: &Value| {
            let table: ui::Table<()> =
                ui::table().col(Column::new("worker", "Machine")).rows(vec![
                    TableRow::new("run").cell("worker", cell(run).unwrap()),
                ]);
            let view = View::new().main(table);
            (
                view.plain(120),
                view.regions()[0].unwrap().to_json().to_string(),
            )
        };
        let (text, wire) = show(&run);
        assert!(
            text.contains("mini (checks) · studio (requested)"),
            "{text}"
        );
        assert!(
            wire.contains("mini runs the preflight checks. Only studio"),
            "{wire}"
        );

        run["requested_worker"] = json!("mini");
        let (text, wire) = show(&run);
        assert!(
            text.contains("mini (requested)") && !text.contains("(checks)"),
            "{text}"
        );
        assert!(
            wire.contains("Only this machine may execute the run."),
            "{wire}"
        );

        run["status"] = json!("working");
        let (text, wire) = show(&run);
        assert!(
            text.contains("mini") && !text.contains("(requested)"),
            "{text}"
        );
        assert!(!wire.contains("may execute the run."), "{wire}");
    }
}
