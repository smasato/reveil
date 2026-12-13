use super::{Dashboard, EMPTY, Event, Input, Paths, cli, field, items, selection};
use crate::{
    cli::tern::{
        dashboard_config, filters::LineInput, relative, run_tone, status_label, timestamp,
    },
    store::history::HistoryQuery,
};
use chrono::{DateTime, Utc};
use eyre::Result;
use serde_json::Value;
use std::{borrow::Cow, collections::HashSet};
use tern_sdk::ui::{self, Icon, PickerItem, Tone};
use ulid::Ulid;

const RECENT: usize = 100;
const ID: &str = "layer.jump";

struct Entry {
    key: String,
    label: Cow<'static, str>,
    detail: Option<Cow<'static, str>>,
    icon: Icon,
    dot: Option<Tone>,
}

impl Entry {
    fn run(
        id: &str,
        task: String,
        status: &str,
        at: Option<DateTime<Utc>>,
        summary: Option<&str>,
        now: DateTime<Utc>,
    ) -> Self {
        Self {
            key: format!("run:{id}"),
            label: task.into(),
            detail: Some(run_detail(status, id, at, summary, now).into()),
            icon: Icon::Activity,
            dot: Some(run_tone(status)),
        }
    }

    fn from_run(run: &Value, id: &str, now: DateTime<Utc>) -> Self {
        Self::run(
            id,
            field(run, "task_id"),
            run["status"]
                .as_str()
                .filter(|status| !status.is_empty())
                .unwrap_or(EMPTY),
            timestamp(&run["started_at"]).or_else(|| timestamp(&run["created_at"])),
            run["summary"].as_str(),
            now,
        )
    }

    fn matches(&self, needle: &str, mode: Mode) -> bool {
        let key = match mode {
            Mode::Open => Some(self.key.as_str()),
            Mode::Commands => self.key.strip_prefix("command:"),
            Mode::Views => None,
        };
        [Some(self.label.as_ref()), self.detail.as_deref(), key]
            .into_iter()
            .flatten()
            .any(|text| {
                if text.is_ascii() {
                    text.as_bytes()
                        .windows(needle.len())
                        .any(|part| part.eq_ignore_ascii_case(needle.as_bytes()))
                } else {
                    text.to_lowercase().contains(needle)
                }
            })
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Mode {
    #[default]
    Open,
    Commands,
    Views,
}

impl Mode {
    fn parse(text: &str) -> (Self, &str) {
        let text = text.trim();
        if let Some(query) = text.strip_prefix('>') {
            (Self::Commands, query.trim_start())
        } else if let Some(query) = text.strip_prefix('@') {
            (Self::Views, query.trim_start())
        } else {
            (Self::Open, text)
        }
    }
}

enum ExactRun {
    Listed(usize),
    Older(Entry),
    Missing,
    Unavailable(String),
}

#[derive(Default)]
pub(super) struct Picker {
    query: LineInput,
    mode: Mode,
    needle: String,
    selected: String,
    entries: Vec<Entry>,
    commands: Vec<Entry>,
    views: Vec<Entry>,
    exact: Option<ExactRun>,
    warning: Option<String>,
}

fn recent(paths: &Paths) -> Result<Value> {
    let Some(store) = cli::task_store(paths)? else {
        return Ok(Value::Null);
    };
    store.history_page(
        &HistoryQuery {
            fields: Some(
                [
                    "id",
                    "task_id",
                    "status",
                    "started_at",
                    "created_at",
                    "summary",
                ]
                .map(String::from)
                .into(),
            ),
            limit: RECENT,
            ..Default::default()
        },
        |run| Ok(serde_json::to_value(run)?),
    )
}

fn older_run(paths: &Paths, id: &str) -> Result<Option<Entry>> {
    let Some(store) = cli::task_store(paths)? else {
        return Ok(None);
    };
    let Some(run) = store.get(id)? else {
        return Ok(None);
    };
    let Value::String(status) = serde_json::to_value(run.status)? else {
        unreachable!("RunStatus serializes to a string");
    };
    Ok(Some(Entry::run(
        &run.id,
        run.task_id,
        &status,
        run.started_at.or(Some(run.created_at)),
        run.summary.as_deref(),
        Utc::now(),
    )))
}

fn run_detail(
    status: &str,
    id: &str,
    at: Option<DateTime<Utc>>,
    summary: Option<&str>,
    now: DateTime<Utc>,
) -> String {
    let mut detail = status_label(status);
    if let Some(at) = at {
        detail.push_str(" · ");
        detail.push_str(&relative(at, now));
    }
    if let Some(line) = summary.and_then(|s| s.trim().lines().next()) {
        let line = line.trim_end();
        detail.push_str(" · ");
        if let Some((end, _)) = line.char_indices().nth(44) {
            detail.push_str(&line[..end]);
            detail.push('…');
        } else {
            detail.push_str(line);
        }
    }
    detail.push_str(" · ");
    match id.char_indices().rev().nth(7) {
        Some((start, _)) if start > 0 => {
            detail.push('…');
            detail.push_str(&id[start..]);
        }
        _ => detail.push_str(id),
    }
    detail
}

impl Picker {
    fn load(paths: &Paths, status: &Value) -> Self {
        let mut picker = Self::default();
        let mut warnings = Vec::new();
        match dashboard_config(paths) {
            Ok((config, _)) => picker
                .entries
                .extend(config.tasks.into_values().map(|task| {
                    let repo = cli::repo_label(&task.repo);
                    let description = task.description.trim();
                    Entry {
                        key: format!("task:{}", task.id),
                        label: task.id.into(),
                        detail: Some(
                            if description.is_empty() {
                                repo
                            } else {
                                format!("{repo} · {description}")
                            }
                            .into(),
                        ),
                        icon: Icon::ListChecks,
                        dot: None,
                    }
                })),
            Err(error) => warnings.push(format!("Tasks unavailable: {error:#}")),
        }
        let history = recent(paths).unwrap_or_else(|error| {
            warnings.push(format!("History unavailable: {error:#}"));
            Value::Null
        });
        let mut ids = HashSet::new();
        let now = Utc::now();
        for run in items(&status["runs"]).iter().chain(items(&history["runs"])) {
            let Some(id) = run["id"].as_str() else {
                continue;
            };
            if ids.insert(id) {
                picker.entries.push(Entry::from_run(run, id, now));
            }
        }
        if !warnings.is_empty() {
            picker.warning = Some(warnings.join(" · "));
        }
        picker.move_by(0);
        picker
    }

    fn filter(&mut self, paths: &Paths) {
        let (mode, query) = Mode::parse(self.query.text());
        self.mode = mode;
        self.needle = query.to_lowercase();
        // Run IDs are generated as ULIDs. A partial ID is only a list filter;
        // a full ID can use the primary key without paging through history.
        self.exact = (mode == Mode::Open
            && matches!(query.as_bytes().first().copied(), Some(b'0'..=b'7'))
            && Ulid::from_string(query).is_ok())
        .then(|| self.lookup(paths, &self.needle));
        self.move_by(0);
    }

    fn lookup(&self, paths: &Paths, id: &str) -> ExactRun {
        if let Some(index) = self
            .entries
            .iter()
            .position(|entry| entry.key.strip_prefix("run:") == Some(id))
        {
            return ExactRun::Listed(index);
        }
        match older_run(paths, id) {
            Ok(Some(row)) => ExactRun::Older(row),
            Ok(None) => ExactRun::Missing,
            Err(error) => ExactRun::Unavailable(format!("Cannot look up run ID: {error:#}")),
        }
    }

    fn visible(&self) -> impl Iterator<Item = &Entry> {
        let entries: &[Entry] = match (self.mode, &self.exact) {
            (Mode::Commands, _) => &self.commands,
            (Mode::Views, _) => &self.views,
            (Mode::Open, Some(ExactRun::Listed(index))) => {
                std::slice::from_ref(&self.entries[*index])
            }
            (Mode::Open, Some(ExactRun::Older(row))) => std::slice::from_ref(row),
            (Mode::Open, Some(ExactRun::Unavailable(_))) => &[],
            (Mode::Open, _) => &self.entries,
        };
        entries.iter().filter(|row| match self.mode {
            Mode::Open => self.needle.is_empty() || row.matches(&self.needle, self.mode),
            Mode::Commands | Mode::Views => self
                .needle
                .split_whitespace()
                .all(|word| row.matches(word, self.mode)),
        })
    }

    fn move_by(&mut self, step: isize) {
        let id = selection(self.visible().map(|r| r.key.as_str()), &self.selected, step);
        if id != self.selected {
            self.selected = id.to_owned();
        }
    }

    pub(super) fn view(&self) -> ui::Picker<()> {
        let (title, placeholder, empty) = match self.mode {
            Mode::Open => (
                "Quick open",
                "Tasks, runs or full ID · > Commands · @ Saved views",
                if matches!(self.exact, Some(ExactRun::Missing)) {
                    "No run with that ID"
                } else if self.entries.is_empty() {
                    "No tasks or runs available"
                } else {
                    "No matching tasks or runs"
                },
            ),
            Mode::Commands => (
                "Quick open · Commands",
                "Search commands available on this screen",
                "No matching commands",
            ),
            Mode::Views => (
                "Quick open · Saved views",
                "Search saved views by name or screen",
                if self.views.is_empty() {
                    "No saved views yet"
                } else {
                    "No matching saved views"
                },
            ),
        };
        let rows = self
            .visible()
            .map(|row| PickerItem {
                icon: Some(row.icon.clone()),
                dot: row.dot.clone(),
                detail: row.detail.as_deref().map(Into::into),
                ..PickerItem::new(&row.key, row.label.as_ref())
            })
            .collect::<Vec<_>>();
        let picker = ui::picker()
            .key("jump")
            .size("md")
            .title(title)
            .icon(Icon::Search)
            .query(self.query.text())
            .cursor(self.query.caret())
            .placeholder(placeholder)
            .empty(empty)
            .items(rows)
            .selected(&self.selected);
        if let Some(ExactRun::Unavailable(message)) = &self.exact {
            picker
                .state(ui::PickerState::Error)
                .message(message.as_str())
        } else if self.mode == Mode::Open
            && let Some(warning) = &self.warning
        {
            picker.subtitle(warning.as_str())
        } else {
            picker
        }
    }
}

impl Dashboard {
    pub(super) fn quick_open(&self, paths: &Paths) -> Picker {
        let mut picker = Picker::load(paths, &self.status);
        picker.commands = self
            .palette_commands()
            .into_iter()
            .map(|(key, label)| Entry {
                key: format!("command:{key}"),
                label: label.into(),
                detail: None,
                icon: Icon::Terminal,
                dot: None,
            })
            .collect();
        picker.views = self
            .palette_views()
            .map(|(screen, name, label)| Entry {
                key: format!("view:{screen}:{name}"),
                label: name.to_owned().into(),
                detail: Some(label.into()),
                icon: Icon::Save,
                dot: None,
            })
            .collect();
        picker
    }

    pub(super) fn picker_input(&mut self, paths: &Paths, input: &Input<()>) {
        if matches!(input, Input::Key(k) if k.is("escape"))
            || matches!(input, Input::Event(Event::Action(e)) if e.id == ID && e.act == "close")
        {
            self.picker = None;
            return;
        }
        let Some(picker) = &mut self.picker else {
            return;
        };
        let clicked = match input {
            Input::Key(k) if k.is("enter") => None,
            Input::Key(k) => {
                match k.name.as_str() {
                    "down" => picker.move_by(1),
                    "up" => picker.move_by(-1),
                    _ if picker.query.key(k) => picker.filter(paths),
                    _ => (),
                }
                return;
            }
            Input::Event(Event::Select(e)) if e.id == ID => {
                if picker.visible().any(|row| row.key == e.item) {
                    picker.selected.clone_from(&e.item);
                }
                return;
            }
            Input::Event(Event::Edit(e)) if e.id == ID => {
                if picker.query.edit(e) {
                    picker.filter(paths);
                }
                return;
            }
            Input::Event(Event::Activate(e)) if e.id == ID => Some(e.item.as_str()),
            Input::Event(Event::Action(e)) if e.id == ID && e.act == "clear" => {
                if picker.query.clear() {
                    picker.filter(paths);
                }
                return;
            }
            _ => return,
        };
        let target = clicked.unwrap_or(&picker.selected);
        if !picker.visible().any(|row| row.key == target) {
            return;
        }

        let picker = self.picker.take().expect("the picker is open");
        let key = clicked.unwrap_or(&picker.selected);
        let result = if let Some(id) = key.strip_prefix("task:") {
            self.show_task(paths, id, None);
            Ok(())
        } else if let Some(id) = key.strip_prefix("run:") {
            self.show_run(paths, id);
            Ok(())
        } else if let Some(command) = key.strip_prefix("command:") {
            self.palette_action(paths, command)
        } else if let Some((screen, name)) =
            key.strip_prefix("view:").and_then(|s| s.split_once(':'))
        {
            self.open_palette_view(paths, screen, name)
        } else {
            unreachable!("only entries in the picker can be opened");
        };
        if let Err(error) = result {
            self.error = Some(format!("{error:#}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::Tab;
    use super::*;
    use crate::{
        model::RunStatus,
        store::{Store, timeline::testing::run},
    };
    use chrono::TimeDelta;
    use serde_json::json;
    use tern_sdk::{
        Key,
        wire::{Action, Edit, Select},
    };

    fn paths(dir: &tempfile::TempDir) -> Paths {
        Paths::new(
            Some(dir.path().join("config.toml")),
            Some(dir.path().into()),
        )
        .unwrap()
    }

    fn paste(text: impl Into<String>) -> Input<()> {
        Input::Key(Key {
            text: Some(text.into()),
            ..Key::named("paste")
        })
    }

    fn clear(app: &mut Dashboard, paths: &Paths) {
        app.picker_input(
            paths,
            &Input::Event(Event::Action(Action {
                id: ID.into(),
                act: "clear".into(),
                ..Default::default()
            })),
        );
    }

    fn activate(app: &mut Dashboard, paths: &Paths, item: &str) {
        app.picker_input(
            paths,
            &Input::Event(Event::Activate(Select {
                id: ID.into(),
                item: item.into(),
                ..Default::default()
            })),
        );
    }

    #[test]
    fn quick_open_labels_tasks_and_finds_saved_runs_by_their_full_id() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);
        std::fs::write(
            &paths.config,
            r#"
[tasks.build]
repo = "/tmp"
base_branch = "main"
prompt = "Check"
description = "   "
enabled = false
dtstart = "2026-01-01T09:00:00"
rrule = "FREQ=DAILY"
"#,
        )
        .unwrap();
        let id = "build-run-0123456789";
        let at = Utc::now() - TimeDelta::minutes(90);
        let mut saved = run(id, "build", at, RunStatus::Success);
        saved.summary = Some("Checked the dependencies\nSecond line is not shown".into());
        Store::open(&paths.database)
            .unwrap()
            .save(&saved, "Finished")
            .unwrap();

        let mut picker = Picker::load(&paths, &Value::Null);
        let task = picker
            .entries
            .iter()
            .find(|row| row.key == "task:build")
            .unwrap();
        assert_eq!(
            task.detail.as_deref(),
            Some(cli::repo_label(std::path::Path::new("/tmp")).as_str())
        );
        picker.query = id.into();
        picker.filter(&paths);
        let mut matching = picker.visible();
        let detail = matching.next().unwrap().detail.as_deref().unwrap();
        assert!(detail.starts_with("Success · ") && detail.contains(" ago · "));
        assert!(detail.ends_with(" · Checked the dependencies · …23456789"));
        assert!(matching.next().is_none());
    }

    #[test]
    fn run_details_prefer_start_time_and_clip_the_first_summary_line() {
        let now = "2026-01-01T09:00:00Z".parse().unwrap();
        let summary = "界".repeat(45);
        let mut run = json!({
            "status": "working",
            "created_at": "2026-01-01T08:30:00Z",
            "started_at": "2026-01-01T08:55:00Z",
            "summary": format!("{summary}\nMore"),
        });
        assert_eq!(
            Entry::from_run(&run, "test", now).detail.unwrap(),
            format!("Working · 5m ago · {}… · test", "界".repeat(44))
        );
        run["started_at"] = Value::Null;
        run["status"] = json!("queued");
        run["summary"] = json!("  ");
        assert_eq!(
            Entry::from_run(&run, "test", now).detail.unwrap(),
            "Queued · 30m ago · test"
        );
    }

    #[tokio::test]
    async fn native_picker_edit_filters_and_reselects_the_matching_run() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);
        let picker = Picker::load(
            &paths,
            &json!({"runs":[
                {"id":"first", "task_id":"build", "status":"queued"},
                {"id":"second", "task_id":"𠮷野", "status":"queued"}
            ]}),
        );
        assert_eq!(picker.selected, "run:first");
        let mut app = Dashboard {
            picker: Some(picker),
            ..Default::default()
        };
        app.handle(
            &paths,
            Input::Event(Event::Edit(Edit {
                id: ID.into(),
                text: "𠮷野".into(),
                cursor: 3,
                ..Default::default()
            })),
        )
        .await
        .unwrap();

        let picker = app.picker.unwrap();
        assert_eq!(picker.query.text(), "𠮷野");
        assert_eq!(picker.query.caret(), 3);
        assert_eq!(picker.selected, "run:second");
        assert_eq!(
            picker
                .visible()
                .map(|row| row.key.as_str())
                .collect::<Vec<_>>(),
            ["run:second"]
        );
    }

    #[tokio::test]
    async fn quick_open_looks_up_and_opens_an_exact_id_beyond_the_recent_window() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);
        let at: DateTime<Utc> = "2026-01-01T09:00:00Z".parse().unwrap();
        let id = |n| {
            Ulid::from_parts(at.timestamp_millis() as u64, n)
                .to_string()
                .to_lowercase()
        };
        let old = id(0x1234_5678_9abc_def0);
        let live = id(RECENT as u128);
        let mut store = Store::open(&paths.database).unwrap();
        store.begin_group().unwrap();
        store
            .save(&run(&old, "old check", at, RunStatus::Success), "Finished")
            .unwrap();
        for n in 1..=RECENT {
            store
                .save(
                    &run(
                        &id(n as u128),
                        "recent check",
                        at + TimeDelta::seconds(n as i64),
                        RunStatus::Success,
                    ),
                    "Finished",
                )
                .unwrap();
        }
        store.commit_group().unwrap();
        drop(store);

        let mut app = Dashboard {
            status: json!({"runs":[{"id": live, "task_id":"live check", "status":"working"}]}),
            ..Default::default()
        };
        app.picker = Some(app.quick_open(&paths));
        let picker = app.picker.as_ref().unwrap();
        assert!(
            !picker
                .visible()
                .any(|row| row.key.strip_prefix("run:") == Some(old.as_str()))
        );
        let live_rows = picker
            .visible()
            .filter(|row| row.key.strip_prefix("run:") == Some(live.as_str()))
            .map(|row| row.label.as_ref())
            .collect::<Vec<_>>();
        assert_eq!(live_rows, ["live check"]);

        app.picker_input(&paths, &paste(&old[old.len() - 10..]));
        assert!(app.picker.as_ref().unwrap().visible().next().is_none());
        clear(&mut app, &paths);
        app.picker_input(&paths, &paste(format!(" {old}\n")));
        let picker = app.picker.as_ref().unwrap();
        assert_eq!(picker.selected, format!("run:{old}"));
        assert_eq!(
            picker
                .visible()
                .map(|row| row.label.as_ref())
                .collect::<Vec<_>>(),
            ["old check"]
        );
        app.picker_input(&paths, &Input::Key(Key::named("enter")));
        assert!(app.picker.is_none());
        app.finish_read(&paths).await;
        assert_eq!(app.run.as_ref().unwrap()["run"]["id"], old);
    }

    #[test]
    fn exact_lookup_reports_store_errors_without_querying_for_partials_or_listed_ids() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);
        let listed = "01d39zy06fgsctvn4t2v9pkhfz";
        let missing = "01d39zy06fgsctvn4t2v9pkhfy";
        let mut app = Dashboard {
            status: json!({"runs":[{"id": listed, "task_id":"build", "status":"queued"}]}),
            ..Default::default()
        };
        app.picker = Some(app.quick_open(&paths));
        app.picker_input(&paths, &paste(missing));
        assert!(app.picker.as_ref().unwrap().visible().next().is_none());
        let view: tern_sdk::Node<()> = app.picker.as_ref().unwrap().view().into();
        assert_eq!(view.props()["empty"], "No run with that ID");

        std::fs::write(&paths.database, b"not SQLite").unwrap();
        clear(&mut app, &paths);
        app.picker_input(&paths, &paste(listed));
        assert_eq!(
            app.picker.as_ref().unwrap().selected,
            format!("run:{listed}")
        );

        clear(&mut app, &paths);
        app.picker_input(&paths, &paste(missing));
        let view: tern_sdk::Node<()> = app.picker.as_ref().unwrap().view().into();
        assert_eq!(view.props()["state"], "error");
        assert!(
            view.props()["message"]
                .as_str()
                .is_some_and(|message| message.contains("cannot read store"))
        );

        app.picker_input(&paths, &Input::Key(Key::named("backspace")));
        let view: tern_sdk::Node<()> = app.picker.as_ref().unwrap().view().into();
        assert_ne!(
            view.props().get("state").and_then(Value::as_str),
            Some("error")
        );
        assert!(!view.props().contains_key("message"));
    }

    #[test]
    fn palette_prefix_edits_reselect_and_reject_rows_from_another_mode() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);
        let mut app = Dashboard {
            status: json!({"runs":[{"id":"first", "task_id":"build", "status":"queued"}]}),
            ..Default::default()
        };
        app.picker = Some(app.quick_open(&paths));
        app.picker_input(
            &paths,
            &Input::Key(Key {
                text: Some(">".into()),
                ..Key::named(">")
            }),
        );
        app.picker_input(
            &paths,
            &Input::Event(Event::Edit(Edit {
                id: ID.into(),
                len: 1,
                from: 1,
                to: 1,
                text: " ReFrEsH".into(),
                cursor: 9,
                ..Default::default()
            })),
        );
        let picker = app.picker.as_ref().unwrap();
        let selected = picker.selected.clone();
        assert!(selected.starts_with("command:"));
        app.picker_input(
            &paths,
            &Input::Event(Event::Select(Select {
                id: ID.into(),
                item: "run:first".into(),
                ..Default::default()
            })),
        );
        activate(&mut app, &paths, "run:first");
        assert_eq!(app.picker.as_ref().unwrap().selected, selected);

        clear(&mut app, &paths);
        assert_eq!(app.picker.as_ref().unwrap().selected, "run:first");
        app.picker_input(&paths, &paste("@"));
        let view: tern_sdk::Node<()> = app.picker.as_ref().unwrap().view().into();
        assert_eq!(view.props()["empty"], "No saved views yet");
        app.picker_input(&paths, &Input::Key(Key::named("escape")));
        assert!(app.picker.is_none());
        assert!(app.run.is_none());
    }

    #[tokio::test]
    async fn saved_view_matches_its_origin_and_restores_filters_across_screens() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);
        std::fs::write(
            paths.state_dir.join("dashboard.json"),
            json!({
                "tasks": {
                    "views": {
                        "Nightly: QA": {
                            "search": "build",
                            "status": "Disabled",
                            "repo": "/repo/example",
                            "column": "task",
                            "descending": true
                        }
                    }
                },
                "calendar": {
                    "views": {
                        "Nightly: QA": {
                            "search": "deploy",
                            "scope": {"period": "day", "hours": "work"}
                        }
                    }
                },
                "capacity": {
                    "views": {
                        "Forecast": {
                            "scope": {"mode": "capacity", "range": "week", "bucket": ""}
                        }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let mut app = Dashboard::default();
        app.upcoming.enable_calendar();
        app.load_settings(&paths);
        app.picker = Some(app.quick_open(&paths));
        app.picker_input(&paths, &paste("@ nightly"));
        let origins = app
            .picker
            .as_ref()
            .unwrap()
            .visible()
            .filter_map(|row| row.detail.as_deref())
            .collect::<Vec<_>>();
        assert_eq!(origins, ["Schedule · Calendar", "Tasks"]);
        activate(&mut app, &paths, "view:tasks:Nightly: QA");
        assert!(app.tab == Tab::Tasks);
        assert_eq!(app.filter().text(), "build");
        assert_eq!(app.filter().status, "Disabled");
        assert_eq!(app.filter().repo, "/repo/example");
        assert_eq!(app.tasks.column, "task");
        assert!(app.tasks.descending);

        app.picker = Some(app.quick_open(&paths));
        app.picker_input(&paths, &paste("@ nightly calendar"));
        assert_eq!(
            app.picker.as_ref().unwrap().selected,
            "view:calendar:Nightly: QA"
        );
        app.picker_input(&paths, &Input::Key(Key::named("enter")));
        assert!(app.tab == Tab::Schedule);
        assert_eq!(app.filter().text(), "deploy");
        let calendar = app.upcoming.calendar().unwrap().view_settings();
        assert_eq!(calendar["period"], "day");
        assert_eq!(calendar["hours"], "work");

        app.picker = Some(app.quick_open(&paths));
        app.picker_input(&paths, &paste("@ forecast"));
        activate(&mut app, &paths, "view:capacity:Forecast");
        assert!(app.tab == Tab::Schedule);
        assert!(app.upcoming.calendar().is_none());
        assert_eq!(app.upcoming.mode_key(), "capacity");
        assert_eq!(app.upcoming.view_settings()["range"], "week");
    }
}
