//! Opening a count borrows a list. Tab navigation, by contrast, goes to
//! the user's own last view of a tab, never a borrowed set of filters.
use super::{
    ActionFilter, Dashboard, Filters, Paths, Tab, TaskDetail, Upcoming, field, history::HistoryUi,
};
use crate::cli::tern::{attention::Category, facets::StatusFilter};
use chrono::{DateTime, Local};
use serde_json::Value;
use std::mem;

struct HistoryState {
    rows: Value,
    page: HistoryUi,
    scope: Option<(Option<String>, usize)>,
    task: Option<String>,
    insight: Option<String>,
    loaded: Option<Filters>,
}

enum Previous {
    List,
    Tasks {
        constraint: String,
        column: String,
        descending: bool,
    },
    Schedule(Box<Upcoming>),
    ScheduleList(Value),
    History(Box<HistoryState>),
}

pub(super) struct Link {
    from: Tab,
    task: Option<Box<TaskDetail>>,
    updated: Option<DateTime<Local>>,
    filter: Filters,
    previous: Previous,
}

impl Dashboard {
    pub(super) fn exit_loaded(&mut self) -> bool {
        let Some(mut saved) = self.loaded_filter.take() else {
            return false;
        };
        saved.screen = "";
        *self.filter_mut() = saved;
        true
    }

    // History summaries describe exactly the loaded rows. Querying for
    // another page of matching statuses would change the underlying count.
    fn select_loaded(&mut self, status: &str) {
        let mut matching = Filters::default();
        matching.statuses = StatusFilter::from_key(status).unwrap_or_default();
        let old = mem::replace(self.filter_mut(), matching);
        if self.loaded_filter.is_none() {
            self.loaded_filter = Some(old);
        }
        self.clear_feedback();
        self.move_by(0);
    }

    pub(super) fn restore_link(&mut self) -> bool {
        let Some(link) = self.links.pop() else {
            return false;
        };
        let mut filter = link.filter;
        filter.screen = "";
        self.filters[self.tab as usize] = filter;
        match link.previous {
            Previous::List => (),
            Previous::Tasks {
                constraint,
                column,
                descending,
            } => {
                self.tasks.set_constraint_filter(&constraint);
                self.tasks.column = column;
                self.tasks.descending = descending;
            }
            Previous::Schedule(old) => self.upcoming = *old,
            Previous::ScheduleList(settings) => {
                // Captured by this same instance, before clearing the bucket.
                self.upcoming
                    .apply_view_settings(&settings)
                    .expect("current Schedule view");
            }
            Previous::History(old) => {
                self.history = old.rows;
                self.history_ui = old.page;
                self.history_filter = old.scope;
                self.history_task = old.task;
                self.insight_task = old.insight;
                self.loaded_filter = old.loaded;
            }
        }
        self.tab = link.from;
        self.updated = link.updated;
        self.task = link.task.map(|task| *task);
        self.inspector.invalidate();
        true
    }

    pub(super) fn follow_link(&mut self, paths: &Paths, key: &str) -> bool {
        let target = match key {
            "task-history" if self.task.is_some() && self.run.is_none() => Tab::History,
            _ if !self.browsing() => return false,
            "all-attention"
            | "summary-overview-attention"
            | "summary-overview-merging"
            | "summary-overview-active"
            | "summary-run-needs"
            | "summary-run-all"
            | "summary-run-working"
            | "summary-run-queued" => Tab::Runs,
            "summary-overview-enabled"
            | "summary-tasks-all"
            | "summary-tasks-enabled"
            | "summary-tasks-disabled"
            | "summary-tasks-rescheduled"
            | "summary-tasks-constrained" => Tab::Tasks,
            "all-schedule" | "summary-schedule-all" | "summary-schedule-rescheduled" => {
                Tab::Schedule
            }
            "summary-locks-all" => Tab::Locks,
            "summary-overview-success"
            | "summary-overview-no-changes"
            | "summary-overview-failed"
            | "summary-overview-skipped"
            | "summary-overview-missed" => Tab::History,
            _ => {
                if let Some(status) = key.strip_prefix("summary-history-") {
                    self.select_loaded(status);
                    return true;
                }
                return false;
            }
        };
        let previous = match target {
            Tab::Tasks => {
                let previous = Previous::Tasks {
                    constraint: self.tasks.constraint_filter().to_owned(),
                    column: self.tasks.column.clone(),
                    descending: self.tasks.descending,
                };
                self.tasks.set_constraint_filter("");
                previous
            }
            Tab::Schedule if key == "all-schedule" => {
                let old = Box::new(mem::take(&mut self.upcoming));
                if old.calendar_available() {
                    self.upcoming.enable_calendar();
                }
                self.upcoming.open_next();
                Previous::Schedule(old)
            }
            Tab::Schedule => {
                let previous = Previous::ScheduleList(self.upcoming.view_settings());
                self.upcoming.clear_bucket();
                previous
            }
            Tab::History => {
                let previous = Previous::History(Box::new(HistoryState {
                    rows: mem::take(&mut self.history),
                    page: mem::take(&mut self.history_ui),
                    scope: self.history_filter.take(),
                    task: self.history_task.take(),
                    insight: self.insight_task.take(),
                    loaded: self.loaded_filter.take(),
                }));
                if let Some(task) = &self.task {
                    self.history_task = Some(field(&task.value["task"], "id"));
                } else if let Some((since, until)) = self.overview.outcome_window() {
                    self.set_history_window(since, until);
                }
                previous
            }
            _ => Previous::List,
        };
        let mut filters = Filters::default();
        match key {
            "all-attention" | "summary-overview-attention" | "summary-run-needs" => {
                filters.action = ActionFilter::NeedsAction
            }
            "summary-overview-merging" => {
                filters.action = ActionFilter::Category(Category::WaitingForMerge)
            }
            "summary-overview-enabled" | "summary-tasks-enabled" => {
                filters.status = "Enabled".into()
            }
            "summary-tasks-disabled" => filters.status = "Disabled".into(),
            "summary-tasks-rescheduled" | "summary-schedule-rescheduled" => {
                filters.status = "Rescheduled".into()
            }
            "summary-tasks-constrained" => self.tasks.set_constraint_filter("constrained"),
            "summary-run-working" | "summary-run-queued" => {
                filters.statuses =
                    StatusFilter::from_key(&key["summary-run-".len()..]).expect("known run status");
            }
            _ if key.starts_with("summary-overview-") => {
                let status = match &key["summary-overview-".len()..] {
                    "active" => "active-queued",
                    "failed" => "failures",
                    "no-changes" => "no_changes",
                    metric => metric,
                };
                filters.statuses = StatusFilter::from_key(status).expect("known Overview status");
            }
            _ => (),
        }
        let from = self.tab;
        self.links.push(Link {
            from,
            task: self.task.take().map(Box::new),
            filter: mem::replace(&mut self.filters[target as usize], filters),
            updated: self.updated,
            previous,
        });
        self.tab = target;
        self.clear_feedback();
        self.refresh_error = None;
        self.updated = if target == Tab::History {
            None
        } else {
            self.tab_updates[target as usize]
        };
        self.move_by(0);
        if target != Tab::Runs && (target != from || target == Tab::History) {
            self.reload(paths);
        }
        true
    }
}
