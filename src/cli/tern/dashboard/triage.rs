//! A review pass follows the visible rows in their original order. New arrivals
//! wait for the next pass. A resolved row stays open until the user moves on.
use super::{Dashboard, Filters, Paths, Tab, items, lists, needs_action, overview, refresh};
use crate::cli::tern::layout;
use serde_json::Value;
use std::collections::HashSet;
use tern_sdk::ui::{self, Icon, Tone};

struct Item {
    id: String,
    pending: bool,
}

pub(super) struct Triage {
    rows: Vec<Item>,
    current: usize,
}

fn matching<'a>(
    tab: Tab,
    status: &'a Value,
    rows: &'a [Value],
    filters: &'a Filters,
) -> impl Iterator<Item = &'a str> {
    let (overview, table) = if tab == Tab::Overview {
        (rows, &[][..])
    } else {
        (&[][..], rows)
    };
    overview
        .iter()
        .filter(|r| overview::run_matches(status, r, filters))
        .chain(lists::visible_runs(table, filters))
        .filter(|r| needs_action(r))
        .filter_map(|r| r["id"].as_str())
}

impl Triage {
    pub(super) fn opened(&mut self, run: &Value) {
        self.current = self
            .rows
            .iter()
            .position(|row| run["id"] == row.id)
            .expect("stepping within this review");
        self.rows[self.current].pending = needs_action(run);
    }

    fn adjacent(&self, backwards: bool) -> Option<&str> {
        let (left, right) = self.rows.split_at(self.current);
        let mut others = right[1..].iter().chain(left).filter(|row| row.pending);
        let row = if backwards {
            others.next_back()
        } else {
            others.next()
        };
        row.map(|row| row.id.as_str())
    }

    pub(super) fn controls(&self) -> ui::Row<()> {
        let count = self.rows.iter().filter(|row| row.pending).count();
        let pending = self.rows[self.current].pending;
        let text = if pending {
            let position = self.rows[..self.current]
                .iter()
                .filter(|row| row.pending)
                .count()
                + 1;
            format!("Needs action · {position} / {count}")
        } else if count == 0 {
            "No remaining runs in this review".into()
        } else {
            format!("No longer pending · {count} remaining")
        };
        let mut row = layout::toolbar().key("triage").child(
            ui::badge(text)
                .tone(if pending {
                    Tone::Warning
                } else {
                    Tone::Neutral
                })
                .title("Runs needing action in the filtered rows loaded when this review began"),
        );
        if count > usize::from(pending) {
            row = row
                .child(
                    ui::button("Previous")
                        .key("previous-action")
                        .icon(Icon::Back)
                        .keys(["shift+n"])
                        .on_click(()),
                )
                .child(
                    ui::button("Next")
                        .key("next-action")
                        .keys(["n"])
                        .on_click(()),
                );
        }
        row
    }
}

impl Dashboard {
    fn review_ids(&self) -> impl Iterator<Item = &str> {
        let rows = if self.browsing()
            && !self.reports_open()
            && matches!(
                self.tab,
                Tab::Runs | Tab::Overview | Tab::History | Tab::Insights
            ) {
            self.runs()
        } else {
            &[]
        };
        matching(self.tab, &self.status, rows, self.filter())
    }

    pub(super) fn start_triage(&self, run: &Value) -> Option<Triage> {
        if !needs_action(run) {
            return None;
        }
        let rows: Vec<_> = self
            .review_ids()
            .map(|id| Item {
                id: id.to_owned(),
                pending: true,
            })
            .collect();
        let current = rows.iter().position(|row| row.id == run["id"])?;
        Some(Triage { rows, current })
    }

    pub(super) fn refresh_triage(&mut self) {
        let Some(mut triage) = self.triage.take() else {
            return;
        };
        if self.online() {
            let live: HashSet<_> = matching(
                self.tab,
                &self.status,
                items(&self.status["runs"]),
                self.filter(),
            )
            .collect();
            for row in &mut triage.rows {
                row.pending &= live.contains(row.id.as_str());
            }
        }
        if let Some(shown) = &self.run {
            triage.rows[triage.current].pending &= needs_action(&shown["run"]);
        }
        self.triage = Some(triage);
    }

    pub(super) fn can_step_action(&self) -> bool {
        if let Some(triage) = &self.triage {
            triage.adjacent(false).is_some()
        } else {
            self.review_ids().next().is_some()
        }
    }

    pub(super) fn step_action(&mut self, paths: &Paths, backwards: bool) {
        let request = if let Some(triage) = &self.triage {
            triage
                .adjacent(backwards)
                .map(|id| refresh::Open::Adjacent(id.to_owned()))
        } else {
            let mut ids = self.review_ids();
            let target = if backwards {
                ids.last()
            } else {
                ids.find(|id| *id == self.selected())
                    .or_else(|| self.review_ids().next())
            };
            target.map(|id| refresh::Open::Run(id.to_owned()))
        };
        if let Some(request) = request {
            let selected = match &request {
                refresh::Open::Run(id) if id != self.selected() => Some(id.clone()),
                _ => None,
            };
            self.request_open(paths, request, selected);
        }
    }
}
