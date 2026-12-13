use super::{
    ANALYSIS_REFRESH, Action, Dashboard, Dialog, EMPTY, REFRESH, TABS, Tab, actions, button,
    detail, feedback, field, items, lists, needs_action, operations, resources, run_detail,
};
use crate::cli::tern::{layout, local_time_tz, model_name, timestamp};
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
            Self::Cleanup => Icon::Trash,
            Self::Locks => Icon::Lock,
            Self::Insights => Icon::Chart,
        }
    }
}

impl Dashboard {
    pub(super) fn update_label(&self) -> (String, Tone) {
        let refreshing = self.reads.label().or_else(|| {
            (self.reports_open() && self.reports.busy() && !self.reports.analytics())
                .then_some("Refreshing…")
        });
        let time = self
            .updated
            .map_or_else(|| EMPTY.to_owned(), |at| at.format("%H:%M:%S").to_string());
        let snapshot = self.reading_older() || (self.reports_open() && !self.reports.analytics());
        let interval =
            if self.reports_open() || (self.tab == Tab::Schedule && !self.upcoming.searchable()) {
                ANALYSIS_REFRESH
            } else {
                REFRESH
            };
        let stale = self.refresh_error.is_some()
            || self.status_error.is_some()
            || (self.offline && !self.status.is_null())
            || (!snapshot
                && self.paused_at.is_none()
                && self.updated.is_some_and(|at| {
                    (Utc::now() - at.to_utc()).num_seconds() > 2 * interval.as_secs() as i64
                }));
        let (label, tone) = match (self.paused_at.is_some(), stale, snapshot) {
            (true, true, _) => (format!("Paused · Stale · {time}"), Tone::Warning),
            (true, _, _) => (format!("Paused · {time}"), Tone::Warning),
            (_, true, _) => (format!("Stale · {time}"), Tone::Warning),
            (_, _, true) => (format!("Snapshot · {time}"), Tone::Muted),
            _ if self.updated.is_none() => ("No snapshot yet".into(), Tone::Muted),
            _ => (format!("Updated {time}"), Tone::Muted),
        };
        if let Some(refreshing) = refreshing {
            (
                format!("{refreshing} · {label}"),
                if tone == Tone::Warning {
                    tone
                } else {
                    Tone::Info
                },
            )
        } else {
            (label, tone)
        }
    }

    fn status_bar(&self) -> ui::StatusBar<()> {
        let status = &self.status;
        let mut bar = ui::status().key("health");
        if !self.online() {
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
            let count = |text, key: &str, title: &str| {
                let segment = ui::seg(text);
                if self.browsing() && self.insight_task.is_none() && self.loaded_filter.is_none() {
                    segment.key(key).title(title).on_click(())
                } else {
                    segment
                }
            };
            let daemon = ui::seg("Daemon online")
                .icon(Icon::Server)
                .tone(Tone::Success)
                .priority(8.);
            let daemon = if let Some(at) = timestamp(&status["last_observed_at"]) {
                daemon.title(format!("Last Tern observation: {}", local_time_tz(at)))
            } else {
                daemon
            };
            bar = bar
                .child(daemon)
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
                    count(
                        format!("Working {working}"),
                        "summary-run-working",
                        "Show working runs",
                    )
                    .icon(Icon::Activity)
                    .priority(3.),
                )
                .child(
                    count(
                        format!("Queued {queued}"),
                        "summary-run-queued",
                        "Show queued runs",
                    )
                    .icon(Icon::Clock)
                    .priority(4.),
                )
                .child(
                    count(
                        format!("Needs action {action}"),
                        "summary-run-needs",
                        "Show runs needing action",
                    )
                    .icon(Icon::Bell)
                    .priority(9.)
                    .tone(if action > 0 {
                        Tone::Warning
                    } else {
                        Tone::Neutral
                    }),
                );
            if let Some(since) =
                operations::observing_since(status, self.paused_at.unwrap_or_else(Utc::now))
            {
                bar = bar.child(
                    ui::seg("Tern observation pending")
                        .key("scheduler-health")
                        .icon(Icon::Clock)
                        .tone(Tone::Warning)
                        .priority(10.)
                        .title(format!(
                            "Since {}. {}",
                            local_time_tz(since),
                            operations::OBSERVATION_HINT
                        ))
                        .on_click(()),
                );
            }
        }
        let (text, tone) = self.update_label();
        bar.child(
            ui::seg(text)
                .key("updated")
                .side("right")
                .priority(11.)
                .tone(tone),
        )
    }

    fn header(&self, cols: u32) -> ui::Col<()> {
        let label = TABS[self.tab as usize].1;
        let mut nav = layout::toolbar().key("nav");
        if self.browsing() && self.insight_task.is_none() {
            if !self.links.is_empty() || self.loaded_filter.is_some() {
                nav = nav.child(button("Back", "back").icon(Icon::Back).keys(["esc"]));
            }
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
        let (pause, icon) = if self.paused_at.is_some() {
            ("Resume", Icon::Play)
        } else {
            ("Pause", Icon::Pause)
        };
        for (label, key, icon, chord) in [
            ("Saved views", "saved-views", Icon::Save, ""),
            ("Display", "display", Icon::Sliders, ""),
            ("Quick open", "jump", Icon::Search, "Ctrl+K"),
            ("Refresh", "refresh", Icon::Repeat, "Ctrl+R"),
            (pause, "pause", icon, "P"),
            ("Shortcuts", "help", Icon::Help, "?"),
            ("Quit", "quit", Icon::LogOut, "Q"),
        ] {
            if (key == "saved-views" && !self.can_save_view())
                || (key == "display" && !self.configurable())
            {
                continue;
            }
            let text = cols >= 170 && !matches!(key, "help" | "quit")
                || (cols >= 124 && matches!(key, "saved-views" | "display" | "refresh"));
            let mut control = button(if text { label } else { "" }, key)
                .aria(label)
                .icon(icon)
                .title(if chord.is_empty() {
                    label.to_owned()
                } else {
                    format!("{label} ({chord})")
                });
            if key == "pause" && self.paused_at.is_some() {
                control = control.tone(Tone::Warning);
            }
            nav = nav.child(control);
        }
        let mut page = ui::col().gap("md").child(nav);
        let status = &self.status;
        if let Some(message) = &self.status_error {
            page = page.child(ui::text(message).tone(Tone::Error));
        } else if self.online()
            && (!self.browsing() || self.tab != Tab::Runs)
            && (operations::has_suspensions(status)
                || status["task_config_errors"]
                    .as_object()
                    .is_some_and(|map| !map.is_empty())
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

    fn hints(&self, cols: u32, full: bool) -> ui::Row<()> {
        let mut row = layout::toolbar();
        let hint = |key: &str, label: &str| {
            let item = ui::row()
                .align("center")
                .gap("sm")
                .child(ui::kbd([key]))
                .child(ui::text(label).tone(if full { Tone::Neutral } else { Tone::Muted }));
            if full {
                item.min(ui::Bound::w(ui::Extent::Ch(25.)))
            } else {
                item
            }
        };
        if !full && let Some(dialog) = &self.dialog {
            return match dialog {
                Dialog::Help => row.child(hint("esc", "Close shortcuts")),
                Dialog::Views(_) => row
                    .child(hint("enter", "Save view"))
                    .child(hint("esc", "Cancel")),
                Dialog::Display(_) => row
                    .child(hint("ctrl+enter", "Apply"))
                    .child(hint("esc", "Cancel")),
            };
        }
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
        if self.searching {
            return row
                .child(hint("enter", "Finish search"))
                .child(hint("ctrl+u", "Clear search"))
                .child(hint("esc", "Keep search"));
        } else if let Some(run) = &self.run {
            row = row.child(hint("tab", "Section"));
            if run_detail::has_tab(&run["run"]) {
                row = row.child(hint("o", "Open tab"));
            }
            for (key, label) in actions::run_shortcut_hints(&run["run"], self.online()) {
                row = row.child(hint(key, label));
            }
            row = row.child(hint("esc", "Back"));
        } else if let Some(task) = &self.task {
            row = row.child(hint("tab", "Section"));
            if task.next_run.shows_runs() && !task.selected.is_empty() {
                row = row.child(hint("enter", "Open run"));
            }
            if self.online() {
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
                    if full {
                        row = row.child(hint("space", "Agenda / grid"));
                    }
                    if calendar.in_agenda() {
                        row = row.child(hint("esc", "Back to grid"));
                        if full {
                            row = row.child(hint("PgUp PgDn", "Previous / next page"));
                        }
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
                    if full || cols >= 92 {
                        row = row.child(hint("↑↓", "Select"));
                    }
                    row = row.child(hint(
                        "enter",
                        if self.reports_open() {
                            "View history"
                        } else if self.tab == Tab::Cleanup {
                            "Inspect cleanup"
                        } else {
                            "Open details"
                        },
                    ));
                }
            }
            if self.tab == Tab::Cleanup && self.cleanup.inspected().is_some() {
                row = row.child(hint("esc", "Back to cleanup"));
            }
            row = row.child(if self.insight_task.is_some() {
                hint("esc", "Insights")
            } else {
                hint("tab", "Switch")
            });
            if self.loaded_filter.is_some() || !self.links.is_empty() {
                row = row.child(hint("esc", "Back"));
            }
        }
        if full {
            row = row
                .child(hint("ctrl+k", "Quick open"))
                .child(hint("ctrl+r", "Refresh"))
                .child(hint(
                    "p",
                    if self.paused_at.is_some() {
                        "Resume auto-refresh"
                    } else {
                        "Pause auto-refresh"
                    },
                ))
                .child(hint("?", "Close shortcuts"));
            if self.insight_task.is_none() {
                row = row.child(hint(
                    "shift+tab",
                    if self.browsing() {
                        "Previous tab"
                    } else {
                        "Previous section"
                    },
                ));
            }
            if self.searchable() {
                row = row
                    .child(hint("ctrl+u", "Clear while searching"))
                    .child(hint("esc", "Finish search, keep filters"));
            }
        } else if cols >= 85 {
            row = row.child(hint("?", "Shortcuts"));
        }
        if full || cols >= 105 {
            row = row.child(hint("q", "Quit"));
        }
        row
    }

    fn shortcuts(&self, cols: u32) -> ui::Overlay<()> {
        let screen = if self.run.is_some() {
            "Run details"
        } else if self.task.is_some() {
            "Task details"
        } else if self.insight_task.is_some() {
            "Insights history"
        } else {
            TABS[self.tab as usize].1
        };
        ui::overlay()
            .key("shortcuts")
            .modal(true)
            .size("lg")
            .head(format!("Keyboard shortcuts · {screen}"))
            .icon(Icon::Keyboard)
            .child(self.hints(cols, true))
            .foot(layout::toolbar().child(button("Close", "help-close").keys(["esc"])))
    }

    pub(super) fn view(&self, cols: u32) -> View {
        let mut dock = ui::col().gap("sm");
        let online = self.online();
        let page = self.header(cols);
        let f = self.filter();
        let now = self.paused_at.unwrap_or_else(Utc::now);
        let view = if let Some(value) = &self.run {
            dock = dock.child(actions::run_buttons(
                &value["run"],
                online,
                self.more_menu_open,
            ));
            self.timeline.page(
                page,
                value,
                if online { &self.status } else { &Value::Null },
            )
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
                config["id"].as_str().and_then(|id| {
                    let pause = operations::task_dispatch_notice(
                        &self.status,
                        id,
                        config["repo"].as_str().unwrap_or_default(),
                    );
                    let state = resources::task_state(&self.status, id);
                    if let Some(pause) = pause {
                        Some(ui::col().gap("sm").child(pause).children(state).into())
                    } else {
                        state
                    }
                }),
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
                Tab::Overview => self.overview.view(list, &self.status, f, now, online),
                Tab::Tasks => self.tasks.view(list, f, now, self.list_cols(cols)),
                Tab::Schedule => self.upcoming.view(list, f, now, cols),
                Tab::Runs if !self.status.is_null() => {
                    lists::runs(list, &self.status, Some(f), now, online)
                }
                Tab::History | Tab::Insights => self.history_view(list, now),
                Tab::Cleanup => {
                    self.cleanup
                        .view(list, f, online, self.refresh_error.is_none(), now)
                }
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
        for error in self.error.iter().chain(&self.refresh_error) {
            dock = dock.child(feedback(&Tone::Error, error));
        }
        let view = view.dock(dock.child(self.hints(cols, false)).child(self.status_bar()));
        if let Some(dialog) = &self.dialog {
            view.layer([match dialog {
                Dialog::Help => self.shortcuts(cols),
                Dialog::Views(form) => self.saved_views(form),
                Dialog::Display(editor) => editor.view(),
            }])
        } else if let Some(action) = &self.pending {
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
    let branch = field(preview, "base_branch");
    let branch = if let Some(remote) = preview["base_remote"]
        .as_str()
        .filter(|remote| !remote.is_empty())
    {
        format!("{remote}/{branch}")
    } else {
        branch
    };
    let mut info = ui::kv()
        .item("Repository", field(preview, "repo"))
        .item("Branch", branch)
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
