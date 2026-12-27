//! Named views store criteria, not the rows or the date on which a relative
//! period was saved. Column layouts are independent of named views.
use super::{Dashboard, Paths, TABS, Tab, button};
use crate::cli::tern::{
    attention::ActionFilter,
    display::{Display, Editor},
    facets::StatusFilter,
    filters::LineInput,
    layout,
    resources::Constraint,
    save_state,
};
use eyre::{Result, WrapErr, eyre};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, fs, io::ErrorKind, os::unix::fs::DirBuilderExt};
use tern_sdk::{
    Event, Input,
    ui::{self, Icon, Tone},
};

const FILE: &str = "dashboard.json";
const NAME: &str = "layer.saved.name";

fn tab_key(tab: Tab) -> &'static str {
    match tab {
        Tab::Overview => "overview",
        Tab::Tasks => "tasks",
        Tab::Schedule => "schedule",
        Tab::Runs => "runs",
        Tab::History => "history",
        Tab::Cleanup => "cleanup",
        Tab::Locks => "locks",
        Tab::Insights => "insights",
    }
}

fn saved_screen(key: &str) -> Option<(Tab, &'static str)> {
    match key {
        "schedule" => Some((Tab::Schedule, "Schedule · List")),
        "polls" => Some((Tab::Schedule, "Schedule · Polls")),
        "calendar" => Some((Tab::Schedule, "Schedule · Calendar")),
        "capacity" => Some((Tab::Schedule, "Schedule · Capacity")),
        "waits" => Some((Tab::Schedule, "Schedule · Waits")),
        "insights" => Some((Tab::Insights, "Insights · Analytics")),
        _ => TABS.into_iter().find(|(tab, _)| tab_key(*tab) == key),
    }
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
struct SavedView {
    search: String,
    status: String,
    mode: String,
    polling: String,
    trigger: String,
    statuses: StatusFilter,
    repo: String,
    worker: String,
    task: Option<String>,
    action: String,
    constraint: String,
    column: String,
    descending: bool,
    scope: Value,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct Screen {
    display: Display,
    views: BTreeMap<String, SavedView>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(transparent)]
pub(super) struct Settings(BTreeMap<String, Screen>);

impl Settings {
    fn load(paths: &Paths) -> Result<Self> {
        match fs::read(paths.state_dir.join(FILE)) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error.into()),
        }
    }

    fn update(
        &mut self,
        paths: &Paths,
        screen: &str,
        change: impl FnOnce(&mut Screen),
    ) -> Result<()> {
        // Keep unrelated screens saved by another open dashboard.
        let mut next = Self::load(paths)?;
        change(next.0.entry(screen.to_owned()).or_default());
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&paths.state_dir)?;
        save_state(&paths.state_dir.join(FILE), &serde_json::to_vec(&next)?)
            .wrap_err("Cannot save dashboard settings")?;
        *self = next;
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct ViewDialog {
    name: LineInput,
    pub(super) deleting: Option<usize>,
}

pub(super) enum Dialog {
    Views(ViewDialog),
    Display(Editor),
    Help,
}

impl Dialog {
    pub(super) fn focus(&self) -> Option<&'static str> {
        matches!(self, Self::Views(v) if v.deleting.is_none()).then_some(NAME)
    }
}

impl Dashboard {
    pub(super) fn load_settings(&mut self, paths: &Paths) {
        match Settings::load(paths) {
            Ok(settings) => self.settings = settings,
            Err(error) => {
                self.notice = Some((Tone::Warning, format!("Cannot load {FILE}: {error:#}")))
            }
        }
    }

    fn screen_key(&self) -> &'static str {
        match self.tab {
            Tab::Schedule => self.upcoming.mode_key(),
            Tab::Insights if self.insight_task.is_some() => tab_key(Tab::History),
            tab => tab_key(tab),
        }
    }

    pub(super) fn palette_views(&self) -> impl Iterator<Item = (&str, &str, &'static str)> {
        self.settings.0.iter().flat_map(|(key, screen)| {
            saved_screen(key).into_iter().flat_map(move |(_, label)| {
                screen
                    .views
                    .keys()
                    .map(move |name| (key.as_str(), name.as_str(), label))
            })
        })
    }

    pub(super) fn open_palette_view(
        &mut self,
        paths: &Paths,
        screen: &str,
        name: &str,
    ) -> Result<()> {
        let (tab, _) =
            saved_screen(screen).ok_or_else(|| eyre!("Unknown saved view screen: {screen}"))?;
        let view = self
            .settings
            .0
            .get(screen)
            .and_then(|screen| screen.views.get(name))
            .ok_or_else(|| eyre!("Saved view not found: {name}"))?
            .clone();
        if screen == "calendar" && !self.upcoming.calendar_available() {
            return Err(eyre!("Calendar is unavailable in this Tern session"));
        }

        self.navigate_to(tab);
        if tab == Tab::Insights {
            self.reports.show_analytics(paths);
        }
        let result = self.apply_view(screen, view);
        self.move_by(0);
        self.reload(paths);
        result.wrap_err_with(|| format!("Cannot open saved view {name}"))
    }

    pub(super) fn prepare_screen(&mut self, cols: u32) {
        let key = self.screen_key();
        if self.filter().screen != key {
            let display = self
                .settings
                .0
                .get(key)
                .map(|s| s.display.clone())
                .unwrap_or_default();
            let f = self.filter_mut();
            f.screen = key;
            f.display = display;
        }
        let narrow = self.list_cols(cols) < 105;
        self.filter_mut().narrow = narrow;
    }

    pub(super) fn configurable(&self) -> bool {
        self.browsing() && (self.searchable() || self.tab == Tab::Schedule)
    }

    pub(super) fn can_save_view(&self) -> bool {
        self.configurable() && self.insight_task.is_none() && self.loaded_filter.is_none()
    }

    fn capture_view(&self) -> SavedView {
        if self.tab == Tab::Schedule && !self.upcoming.searchable() {
            return SavedView {
                scope: self.upcoming.view_settings(),
                ..Default::default()
            };
        }
        let f = self.filter();
        let mut view = SavedView {
            search: f.text().to_owned(),
            status: f.status.clone(),
            mode: f.mode.clone(),
            polling: f.polling.clone(),
            trigger: f.trigger.clone(),
            statuses: f.statuses.clone(),
            action: f.action.key().to_owned(),
            repo: f.repo.clone(),
            worker: f.worker.clone(),
            ..Default::default()
        };
        match self.tab {
            Tab::Tasks => {
                view.constraint = self.tasks.constraint_filter().to_owned();
                view.column.clone_from(&self.tasks.column);
                view.descending = self.tasks.descending;
            }
            Tab::Schedule => {
                view.scope = if let Some(calendar) = self.upcoming.calendar() {
                    calendar.view_settings()
                } else {
                    self.upcoming.view_settings()
                };
            }
            Tab::History => {
                view.scope = self.history_settings();
                view.task.clone_from(&self.history_task);
            }
            Tab::Insights => view.scope = self.insights.view_settings(),
            _ => (),
        }
        view
    }

    fn apply_view(&mut self, screen: &str, mut view: SavedView) -> Result<()> {
        // Saved constraint filters use their display label as the key.
        for filter in [&mut view.status, &mut view.constraint] {
            if filter == "Usage low" {
                Constraint::UsageLow.label().clone_into(filter);
            }
        }
        let action =
            ActionFilter::from_key(&view.action).ok_or_else(|| eyre!("Unknown action filter"))?;
        match self.tab {
            Tab::Tasks => {
                self.tasks.set_constraint_filter(&view.constraint);
                self.tasks.column = view.column;
                self.tasks.descending = view.descending;
            }
            Tab::Schedule if screen == "calendar" => {
                self.upcoming.apply_calendar_view_settings(&view.scope)?;
            }
            Tab::Schedule => {
                self.upcoming.apply_view_settings(&view.scope)?;
                if !self.upcoming.searchable() {
                    return Ok(());
                }
            }
            Tab::History => {
                self.apply_history_settings(&view.scope)?;
                self.history_task = view.task;
            }
            Tab::Insights => self.insights.apply_view_settings(&view.scope)?,
            _ => (),
        }
        let f = self.filter_mut();
        f.set_text(&view.search);
        f.status = view.status;
        f.mode = view.mode;
        f.polling = view.polling;
        f.trigger = view.trigger;
        f.statuses = view.statuses;
        f.repo = view.repo;
        f.worker = view.worker;
        f.action = action;
        f.expanded = false;
        Ok(())
    }

    pub(super) fn open_display(&mut self) {
        // Inspect native column metadata only on demand, before hidden
        // columns have been removed from the rendered table.
        let current = std::mem::take(&mut self.filter_mut().display);
        let editor = Editor::open(&self.view(self.inspector.cols), &current);
        self.filter_mut().display = current;
        self.dialog = Some(Dialog::Display(editor));
    }

    pub(super) fn saved_views(&self, form: &ViewDialog) -> ui::Overlay<()> {
        let views = self.settings.0.get(self.screen_key()).map(|s| &s.views);
        if let Some(name) = form.deleting.and_then(|i| views?.keys().nth(i)) {
            return ui::overlay()
                .key("saved")
                .modal(true)
                .size("md")
                .head("Delete view")
                .tone(Tone::Warning)
                .icon(Icon::Warn)
                .child(ui::text(format!(
                    "Delete saved view {name}? Your tasks and current filters are kept."
                )))
                .foot(
                    layout::toolbar()
                        .child(button("Keep view", "views-cancel").keys(["esc"]))
                        .child(
                            button("Delete view", "views-confirm")
                                .variant("danger")
                                .keys(["ctrl+enter"]),
                        ),
                );
        }
        let mut sheet = ui::overlay()
            .key("saved")
            .modal(true)
            .size("md")
            .head(format!("Saved views · {}", self.screen_key()))
            .icon(Icon::Save);
        let close = button("Close", "views-close").keys(["esc"]);
        let name = form.name.text().trim();
        let save = button(
            if views.is_some_and(|v| v.contains_key(name)) {
                "Update view"
            } else {
                "Save view"
            },
            "views-save",
        )
        .variant("primary")
        .keys(["enter"]);
        let save = if name.is_empty() || name.chars().count() > 80 || name.contains(['\r', '\n']) {
            save.disabled("Use a single line of 1–80 characters")
        } else {
            save
        };
        sheet = sheet
            .child(
                ui::text("Save the current search and filters for this screen.").tone(Tone::Muted),
            )
            .child(
                ui::input()
                    .key("name")
                    .aria("View name")
                    .placeholder("View name")
                    .text(form.name.text())
                    .cursor(form.name.caret())
                    .clear(true)
                    .on_focus(()),
            );
        if let Some(views) = views {
            for (i, name) in views.keys().enumerate() {
                let row = layout::toolbar()
                    .key(format!("view-{i}"))
                    .child(
                        button(name, &format!("views-open-{i}"))
                            .grow(1.)
                            .title("Apply this view"),
                    )
                    .child(
                        button("", &format!("views-remove-{i}"))
                            .icon(Icon::Trash)
                            .aria(format!("Delete {name}"))
                            .title("Delete view"),
                    );
                sheet = sheet.child(row);
            }
        }
        sheet.foot(layout::toolbar().child(close).child(save))
    }

    pub(super) fn dialog_input(&mut self, paths: &Paths, input: &Input<()>) -> Result<()> {
        let key = match input {
            Input::Event(Event::Action(a)) if a.act == "click" => {
                a.id.rsplit('.').next().unwrap_or_default()
            }
            Input::Key(k) if k.is("escape") => "escape",
            Input::Key(k) if k.is("ctrl+enter") => "confirm",
            Input::Key(k) if k.is("enter") => "views-save",
            _ => "",
        };
        let screen = self.screen_key();
        let Some(dialog) = self.dialog.take() else {
            return Ok(());
        };
        match dialog {
            Dialog::Help => {
                if !matches!(key, "escape" | "help-close")
                    && !matches!(input, Input::Key(k) if k.typed() == Some("?") || k.is("?"))
                {
                    self.dialog = Some(Dialog::Help);
                }
            }
            Dialog::Display(mut editor) => match key {
                "escape" | "display-cancel" => (),
                "display-apply" | "confirm" => {
                    let display = editor.finish();
                    self.settings
                        .update(paths, screen, |s| s.display = display)?;
                    self.filter_mut().screen = "";
                }
                _ => {
                    if let Input::Event(event) = input {
                        editor.event(event);
                    }
                    self.dialog = Some(Dialog::Display(editor));
                }
            },
            Dialog::Views(mut form) => {
                let name_at = |index: usize| {
                    self.settings
                        .0
                        .get(screen)?
                        .views
                        .keys()
                        .nth(index)
                        .cloned()
                };
                match key {
                    "escape" | "views-cancel" if form.deleting.is_some() => form.deleting = None,
                    "escape" | "views-close" => return Ok(()),
                    "views-save" => {
                        let name = form.name.text().trim();
                        if form.deleting.is_none()
                            && !name.is_empty()
                            && name.chars().count() <= 80
                            && !name.contains(['\r', '\n'])
                        {
                            let view = self.capture_view();
                            self.settings.update(paths, screen, |s| {
                                s.views.insert(name.to_owned(), view);
                            })?;
                            self.notice = Some((Tone::Success, format!("Saved {name}")));
                            return Ok(());
                        }
                    }
                    "views-confirm" | "confirm" => {
                        if let Some(name) = form.deleting.take().and_then(name_at) {
                            self.settings.update(paths, screen, |s| {
                                s.views.remove(&name);
                            })?;
                        }
                    }
                    _ => {
                        if let Some(i) =
                            key.strip_prefix("views-open-").and_then(|s| s.parse().ok())
                            && let Some(view) = self
                                .settings
                                .0
                                .get(screen)
                                .and_then(|s| s.views.values().nth(i))
                        {
                            self.apply_view(screen, view.clone())?;
                            self.move_by(0);
                            self.reload(paths);
                            return Ok(());
                        }
                        if let Some(i) = key
                            .strip_prefix("views-remove-")
                            .and_then(|s| s.parse().ok())
                            && name_at(i).is_some()
                        {
                            form.deleting = Some(i);
                        } else if form.deleting.is_none() {
                            match input {
                                Input::Key(k) => {
                                    form.name.key(k);
                                }
                                Input::Event(Event::Edit(e)) if e.id == NAME => {
                                    form.name.edit(e);
                                }
                                Input::Event(Event::Action(a))
                                    if a.id == NAME && a.act == "clear" =>
                                {
                                    form.name.clear();
                                }
                                _ => (),
                            }
                        }
                    }
                }
                self.dialog = Some(Dialog::Views(form));
            }
        }
        Ok(())
    }
}

#[test]
fn saved_low_usage_filters_still_find_quota_constraints() {
    let mut app = Dashboard {
        tab: Tab::Overview,
        ..Default::default()
    };
    let saved =
        |key: &str| serde_json::from_value(serde_json::json!({(key): "Usage low"})).unwrap();
    app.apply_view("overview", saved("status")).unwrap();
    assert_eq!(app.filter().status, "Low remaining quota");

    app.tab = Tab::Tasks;
    app.apply_view("tasks", saved("constraint")).unwrap();
    assert_eq!(app.tasks.constraint_filter(), "Low remaining quota");
}
