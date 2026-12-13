use super::{
    Action, Dashboard, EMPTY, TABS, Tab, actions, button, detail, feedback, field, items, lists,
    needs_action, resources, run_detail,
};
use crate::cli::tern::{layout, model_name};
use chrono::Utc;
use serde_json::Value;
use tern_sdk::{
    View,
    ui::{self, Crumb, Icon, Tone},
};

impl Tab {
    fn icon(self) -> Icon {
        match self {
            Self::Overview => Icon::Gauge,
            Self::Tasks => Icon::ListChecks,
            Self::Schedule => Icon::Clock,
            Self::Runs => Icon::Activity,
            Self::History => Icon::History,
            Self::Locks => Icon::Lock,
            Self::Insights => Icon::Chart,
        }
    }
}

impl Dashboard {
    fn status_bar(&self) -> ui::StatusBar<()> {
        let status = &self.status;
        let mut bar = ui::status().key("health");
        if status.is_null() {
            let state = if self.status_error.is_some() {
                "Daemon unavailable"
            } else {
                "Daemon offline"
            };
            bar = bar.child(
                ui::seg(state)
                    .icon(Icon::Server)
                    .tone(Tone::Warning)
                    .priority(10.),
            );
        } else {
            let (mut working, mut queued, mut action) = (0, 0, 0);
            for run in items(&status["runs"]) {
                working += usize::from(run["status"] == "working");
                queued += usize::from(run["status"] == "queued");
                action += usize::from(needs_action(run));
            }
            bar = bar
                .child(
                    ui::seg("Daemon online")
                        .icon(Icon::Server)
                        .tone(Tone::Success)
                        .priority(8.),
                )
                .child(
                    ui::seg(format!(
                        "Slots {} / {}",
                        field(status, "occupied_slots"),
                        field(status, "max_concurrent")
                    ))
                    .icon(Icon::Gauge)
                    .priority(5.),
                )
                .child(
                    ui::seg(format!("Working {working}"))
                        .icon(Icon::Activity)
                        .priority(3.),
                )
                .child(
                    ui::seg(format!("Queued {queued}"))
                        .icon(Icon::Clock)
                        .priority(4.),
                )
                .child(
                    ui::seg(format!("Needs action {action}"))
                        .icon(Icon::Bell)
                        .priority(9.)
                        .tone(if action > 0 {
                            Tone::Warning
                        } else {
                            Tone::Neutral
                        }),
                );
        }
        let at = self
            .updated
            .map_or_else(|| EMPTY.to_owned(), |t| t.format("%H:%M:%S").to_string());
        bar.child(
            ui::seg(format!("Updated {at}"))
                .side("right")
                .priority(2.)
                .tone(Tone::Muted),
        )
    }

    fn header(&self, cols: u32) -> ui::Col<()> {
        let label = TABS[self.tab as usize].1;
        let mut nav = layout::toolbar().key("nav");
        if self.browsing() && self.insight_task.is_none() {
            if cols < 92 {
                nav = nav.child(ui::icon(self.tab.icon()).aria(label)).child(
                    ui::select()
                        .key("switch-tab")
                        .aria("Dashboard tab")
                        .value(label)
                        .options(TABS.map(|(_, s)| ui::SelectOption::new(s, s)).to_vec()),
                );
            } else {
                let mut tabs = ui::tabs().key("tabs").active(label);
                for (_, name) in TABS {
                    tabs = tabs.tab(name, name);
                }
                nav = nav.child(tabs);
            }
        } else {
            nav = nav.child(button("Back", "back").icon(Icon::Back).keys(["esc"]));
            let mut trail = ui::breadcrumb()
                .key("trail")
                .crumb(Crumb::new("root", label).icon(self.tab.icon()));
            if self.insight_task.is_some() {
                trail = trail.crumb(Crumb::new("drill", "History").icon(Icon::History));
            }
            if let Some(task) = &self.task {
                trail = trail.crumb(
                    Crumb::new("task", field(&task.value["task"], "id")).icon(Icon::ListChecks),
                );
            }
            if let Some(run) = &self.run {
                trail =
                    trail.crumb(Crumb::new("run", field(&run["run"], "id")).icon(Icon::Activity));
            }
            nav = nav.child(trail);
        }
        nav = nav.child(ui::spacer().grow(1.));
        for (label, key, icon) in [
            ("Quick open", "jump", Icon::Search),
            ("Refresh", "refresh", Icon::Repeat),
            ("Quit", "quit", Icon::LogOut),
        ] {
            let mut control = button(if cols >= 124 { label } else { "" }, key)
                .aria(label)
                .icon(icon)
                .title(label);
            if key == "jump" {
                control = control.title("Quick open (Ctrl+K)");
                if cols >= 148 {
                    control = control.keys(["ctrl+k"]);
                }
            }
            nav = nav.child(control);
        }
        let mut page = ui::col().gap("md").child(nav);
        let status = &self.status;
        if let Some(message) = &self.status_error {
            page = page.child(ui::text(message).tone(Tone::Error));
        } else if (!self.browsing() || self.tab != Tab::Runs)
            && (!status["dispatch_suspended"].is_null()
                || !status["config_error"].is_null()
                || status["backend_uncertain"] == true
                || !status["usage"]["error"].is_null())
        {
            page = page.child(
                button("Check scheduler health in Runs", "scheduler-health")
                    .icon(Icon::Warn)
                    .tone(Tone::Warning),
            );
        }
        page
    }

    fn hints(&self, cols: u32) -> ui::Row<()> {
        let mut row = layout::toolbar();
        let hint = |key: &str, label: &str| {
            ui::row()
                .align("center")
                .gap("sm")
                .child(ui::kbd([key]))
                .child(ui::text(label).tone(Tone::Muted))
        };
        if self.pending.is_some() {
            return row
                .child(hint("ctrl+enter", "Confirm"))
                .child(hint("esc", "Cancel"));
        }
        if self.picker.is_some() {
            return row
                .child(hint("↑↓", "Select"))
                .child(hint("enter", "Open"))
                .child(hint("esc", "Close"));
        }
        let can_clear_filters =
            self.browsing() && self.insight_task.is_none() && self.has_active_filters();
        if self.searching {
            return row
                .child(hint("enter", "Finish search"))
                .child(hint("ctrl+u", "Clear"))
                .child(hint(
                    "esc",
                    if can_clear_filters {
                        "Clear filters"
                    } else {
                        "Back"
                    },
                ));
        } else if let Some(run) = &self.run {
            row = row.child(hint("tab", "Section"));
            if run_detail::has_tab(&run["run"]) {
                row = row.child(hint("o", "Open tab"));
            }
            for (key, label) in actions::run_shortcut_hints(&run["run"], !self.status.is_null()) {
                row = row.child(hint(key, label));
            }
            row = row.child(hint("esc", "Back"));
        } else if let Some(task) = &self.task {
            row = row.child(hint("tab", "Section"));
            if task.next_run.shows_runs() && !task.selected.is_empty() {
                row = row.child(hint("enter", "Open run"));
            }
            if !self.status.is_null() {
                row = row.child(hint("r", "Run now"));
            }
            row = row
                .child(hint(
                    "e",
                    if task.value["task"]["enabled"] == true {
                        "Disable"
                    } else {
                        "Enable"
                    },
                ))
                .child(hint("esc", "Back"));
        } else if self.reports_open() && self.reports.focus().is_some() {
            return row
                .child(hint("enter", "Compare"))
                .child(hint("esc", "Finish editing"));
        } else {
            if self.reports_open() {
                row = row.child(hint("1–4", "View"));
            }
            if self.tab == Tab::Schedule {
                row = row.child(hint("v", "View"));
                if let Some(calendar) = self.upcoming.calendar() {
                    row = row
                        .child(hint("←→", "Day"))
                        .child(hint("[ ]", "Week"))
                        .child(hint("g", "Today"));
                    if calendar.in_agenda() {
                        row = row.child(hint("esc", "Grid"));
                    } else {
                        if calendar.can_switch_period(cols) {
                            row = row.child(hint("t", "Range"));
                        }
                        row = row.child(hint("+ -", "Zoom")).child(hint("0", "100%"));
                    }
                } else {
                    row = row.child(hint("t", "Range"));
                    if self.upcoming.bucketed() {
                        row = row.child(hint("←→", "Time bucket"));
                        if self.upcoming.searchable() {
                            row = row.child(hint("m", "Count / Load"));
                        }
                    }
                }
            }
            if self.searchable() {
                row = row.child(hint("/", "Search"));
                if !self.selected().is_empty() {
                    if cols >= 92 {
                        row = row.child(hint("↑↓", "Select"));
                    }
                    row = row.child(hint(
                        "enter",
                        if self.reports_open() {
                            "View history"
                        } else {
                            "Open details"
                        },
                    ));
                }
            }
            row = row.child(if self.insight_task.is_some() {
                hint("esc", "Insights")
            } else {
                hint("tab", "Switch")
            });
            if can_clear_filters
                && !(self.tab == Tab::Schedule
                    && self.upcoming.calendar().is_some_and(|c| c.in_agenda()))
            {
                row = row.child(hint("esc", "Clear filters"));
            }
        }
        if cols >= 105 {
            row = row.child(hint("q", "Quit"));
        }
        row
    }

    pub(super) fn view(&self, cols: u32) -> View {
        let mut dock = ui::col().gap("sm");
        let online = !self.status.is_null();
        let page = self.header(cols);
        let f = self.filter();
        let now = Utc::now();
        let view = if let Some(value) = &self.run {
            dock = dock.child(actions::run_buttons(
                &value["run"],
                online,
                self.more_menu_open,
            ));
            self.timeline.page(page, value)
        } else if let Some(task) = &self.task {
            let config = &task.value["task"];
            dock = dock.child(actions::task_buttons(
                config,
                self.rescheduled(),
                online,
                self.more_menu_open,
            ));
            detail::page(
                page,
                &task.value,
                Some(&task.selected),
                task.occurrence,
                &task.next_run,
                online,
                config["id"]
                    .as_str()
                    .and_then(|id| resources::task_state(&self.status, id)),
            )
        } else if self.reports_open() {
            let page = page.child(self.reports.toolbar());
            if self.reports.analytics() {
                self.insights.view(page, f, now)
            } else {
                self.reports.view(page)
            }
        } else {
            let list = ui::col().gap("md");
            let list = match self.tab {
                Tab::Overview => self.overview.view(list, &self.status, f, now),
                Tab::Tasks => self.tasks.view(list, f, now, self.list_cols(cols)),
                Tab::Schedule => self.upcoming.view(list, f, now, cols),
                Tab::Runs if online => lists::runs(list, &self.status, Some(f), now),
                Tab::History | Tab::Insights => self.history_view(list, now),
                Tab::Locks if !self.locks.is_null() => {
                    lists::locks(list, self.locks(), items(&self.status["runs"]), f, now)
                }
                _ => list.child(
                    layout::empty(
                        "Live data unavailable",
                        Icon::Server,
                        "Start the daemon, then refresh to load live data.",
                    )
                    .frame(true),
                ),
            };
            self.list_view(page, list, cols, now)
        };
        if !online && !self.browsing() && self.notice.is_none() {
            dock = dock.child(ui::text("Run controls require the daemon.").tone(Tone::Muted));
        }
        if let Some((tone, message)) = &self.notice
            && *tone != Tone::Success
        {
            let mut row = feedback(tone, message);
            if let Some(id) = &self.blocker {
                row = row.child(
                    ui::button("View blocking run")
                        .icon(Icon::Lock)
                        .key(format!("jump-run-{id}"))
                        .on_click(()),
                );
            }
            dock = dock.child(row);
        }
        if let Some(error) = &self.error {
            dock = dock.child(feedback(&Tone::Error, error));
        }
        let view = view.dock(dock.child(self.hints(cols)).child(self.status_bar()));
        if let Some(action) = &self.pending {
            view.layer([self.confirmation(action)])
        } else if let Some(picker) = &self.picker {
            view.layer([picker.view()])
        } else if let Some((Tone::Success, message)) = &self.notice {
            view.layer([ui::toast(message)
                .key("success")
                .tone(Tone::Success)
                .ttl(3200u64)])
        } else {
            view
        }
    }

    fn confirmation(&self, action: &Action) -> ui::Overlay<()> {
        let danger = action.dangerous();
        let mut sheet = ui::overlay()
            .key("confirm-sheet")
            .modal(true)
            .size("md")
            .head(action.label())
            .icon(if danger { Icon::Warn } else { Icon::Info })
            .tone(if danger { Tone::Warning } else { Tone::Neutral })
            .child(ui::text(
                action.prompt(self.task.as_ref().map(|task| &task.value)),
            ));
        if let Some(preview) = &self.preview {
            sheet = sheet.child(preview_details(preview));
        }
        sheet.foot(
            layout::toolbar()
                .child(button("Cancel", "cancel").keys(["esc"]))
                .child(
                    button(action.label(), "confirm")
                        .icon(if danger { Icon::Warn } else { Icon::Check })
                        .variant(if danger { "danger" } else { "primary" })
                        .keys(["ctrl+enter"]),
                ),
        )
    }
}

fn preview_details(preview: &Value) -> ui::Col<()> {
    let mut info = ui::kv()
        .item("Repository", field(preview, "repo"))
        .item("Branch", field(preview, "base_branch"))
        .item("Model", model_name(preview["model"].as_str()))
        .item(
            "Timeout",
            preview["timeout_secs"].as_u64().map_or_else(
                || field(preview, "timeout_secs"),
                crate::cli::tern::format_duration,
            ),
        )
        .item(
            "Checks",
            format!(
                "{} preflight · {} worktree",
                field(preview, "preflight_checks"),
                field(preview, "worktree_preflight_checks")
            ),
        )
        .item(
            "Slots in use",
            format!(
                "{} / {}",
                field(preview, "occupied_slots"),
                field(preview, "max_concurrent")
            ),
        );
    if let Some(resources) = preview["resources"]
        .as_array()
        .filter(|list| !list.is_empty())
    {
        info = info.item(
            "Resources",
            resources
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", "),
        );
    }
    let mut body = ui::col().child(info).child(ui::text("Can queue now. Capacity and preflight checks can still delay or prevent startup. Manual runs bypass the schedule budget."));
    if preview["backend_uncertain"] == true {
        body = body.child(ui::text("The backend state is uncertain.").tone(Tone::Warning));
    }
    body
}
