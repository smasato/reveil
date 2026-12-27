//! Keep drafts on the reviewed action, never on the task or the dashboard.
mod choices;
mod impact;

use self::{choices::Choices, impact::Impact};
use super::{Action, Change, Operation, Paths, Review};
use crate::{
    cli::{
        self,
        tern::{OMP_DEFAULT, detail::effort_label, filters::LineInput, layout, model_name},
        worker::{Availability, availability},
    },
    config::{self, THINKING_VALUES, TaskModelSettings},
    model::ModelSettings,
};
use chrono::Utc;
use eyre::Result;
use serde_json::Value;
use std::sync::Arc;
use tern_sdk::{
    Event, Input,
    ui::{self, Icon, Tone},
};

pub(in crate::cli::tern) const EDIT_MODELS: &str = "Edit-models";
pub(in crate::cli::tern) const MODEL_INPUT: &str = "layer.confirm-sheet.model";
const EFFORT_PREFIX: &str = "layer.confirm-sheet.effort.";
const CUSTOMIZE: &str = "layer.confirm-sheet.customize";
const DEFAULT: &str = "default";
const WORKER_PREFIX: &str = "layer.confirm-sheet.workers.";
/// Not a valid worker_id, so it cannot hide one.
const ANY_WORKER: &str = "_any";

/// The machines the daemon offers for a manual run, when there is a choice.
fn workers(preview: &Value) -> &[Value] {
    preview["workers"]
        .as_array()
        .map(Vec::as_slice)
        .filter(|workers| workers.len() > 1)
        .unwrap_or_default()
}

pub(super) fn offers_worker(preview: &Value, id: &str) -> bool {
    workers(preview).iter().any(|worker| worker["id"] == id)
}

fn worker_controls(
    sheet: ui::Overlay<()>,
    preview: &Value,
    chosen: Option<&str>,
) -> ui::Overlay<()> {
    let choices = workers(preview);
    if choices.is_empty() {
        return sheet;
    }
    let option = |key: &str, label: String| {
        ui::button(label)
            .key(key)
            .size("sm")
            .on(key == chosen.unwrap_or(ANY_WORKER))
            .on_click(())
    };
    let bar = layout::toolbar()
        .key("workers")
        .gap("xs")
        .aria("Machine")
        .child(ui::text("Run on"))
        .child(option(ANY_WORKER, "Automatic".into()))
        .children(choices.iter().filter_map(|worker| {
            let id = worker["id"].as_str()?;
            let label = match (worker["local"] == true, availability(worker)) {
                (true, _) => format!("{id} (this machine)"),
                (_, Availability::Available) => id.to_owned(),
                (_, Availability::NotReported) => format!("{id} (not reported)"),
                (_, Availability::Offline) => format!("{id} (offline)"),
                (_, Availability::Unavailable(_)) => format!("{id} (unavailable)"),
                (_, Availability::AtCapacity) => format!("{id} (at capacity)"),
            };
            Some(option(id, label))
        }));
    let waits = choices.iter().find(|worker| {
        chosen.is_some_and(|id| worker["id"] == id)
            && worker["local"] != true
            && availability(worker) != Availability::Available
    });
    let sheet = sheet.child(bar);
    match waits {
        Some(worker) => sheet.child(
            ui::text(format!(
                "{} cannot accept runs now. The run waits for it and starts nowhere else.",
                worker["id"].as_str().unwrap_or_default()
            ))
            .tone(Tone::Warning),
        ),
        None => sheet,
    }
}

pub(super) struct TaskEdit {
    pub source: String,
    expected: Arc<TaskModelSettings>,
    editor: Editor,
    impact: Impact,
}

impl PartialEq for TaskEdit {
    fn eq(&self, other: &Self) -> bool {
        // Impact is a read-only assessment, not part of the proposed edit.
        self.source == other.source
            && self.expected == other.expected
            && self.editor == other.editor
    }
}

#[derive(PartialEq)]
pub(super) struct Editor {
    model: LineInput,
    thinking: Option<String>,
    model_edited: bool,
    effort_edited: bool,
    choices: Choices,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Values<'a> {
    model: Option<&'a str>,
    thinking: Option<&'a str>,
}

impl<'a> From<&'a ModelSettings> for Values<'a> {
    fn from(values: &'a ModelSettings) -> Self {
        Self {
            model: values.model.as_deref(),
            thinking: values.thinking.as_deref(),
        }
    }
}

impl<'a> Values<'a> {
    fn preview(review: &'a Value) -> Self {
        Self {
            model: review["model"].as_str(),
            thinking: review["thinking"].as_str(),
        }
    }

    fn inherit(self, defaults: Self) -> Self {
        Self {
            model: self.model.or(defaults.model),
            thinking: self.thinking.or(defaults.thinking),
        }
    }

    fn owned(self) -> ModelSettings {
        ModelSettings {
            model: self.model.map(str::to_owned),
            thinking: self.thinking.map(str::to_owned),
        }
    }

    fn label(self) -> String {
        let model = model_name(self.model);
        format!("{model} · {}", effort_label(model, self.thinking))
    }

    fn issue(self, previous_model: Option<&str>) -> Option<&'static str> {
        if self.model != previous_model
            && let Some(error) = self.model.and_then(ModelSettings::model_error)
        {
            return Some(error);
        }
        self.thinking
            .filter(|level| !THINKING_VALUES.contains(level))
            .map(|_| "Unknown effort. Choose one of the available levels.")
    }
}

impl TaskEdit {
    fn load(paths: &Paths, id: &str) -> Result<Self> {
        let expected = config::task_model_settings(&paths.config, id)?;
        let local = Values::from(&expected.local);
        let impact = Impact::load(
            paths,
            id,
            local.inherit(Values::from(&expected.defaults)),
            Utc::now(),
        );
        Ok(Self {
            source: cli::source_label(paths, &expected.target.file),
            editor: Editor::new(paths, local),
            expected: Arc::new(expected),
            impact,
        })
    }

    fn current(&self) -> Values<'_> {
        Values::from(&self.expected.local).inherit(Values::from(&self.expected.defaults))
    }

    fn proposed(&self) -> Values<'_> {
        self.editor
            .values()
            .inherit(Values::from(&self.expected.defaults))
    }

    fn draft_issue(&self) -> Option<&'static str> {
        self.editor
            .values()
            .issue(self.expected.local.model.as_deref())
    }

    pub(super) fn changes_execution(&self) -> bool {
        self.draft_issue().is_none() && self.proposed() != self.current()
    }

    fn once_values(&self) -> Option<Values<'_>> {
        let proposed = self.proposed();
        (self.changes_execution() && proposed.issue(self.current().model).is_none())
            .then_some(proposed)
    }

    fn update_impact(&mut self) {
        if self.changes_execution() {
            let candidate = self
                .editor
                .values()
                .inherit(Values::from(&self.expected.defaults));
            self.impact.update(candidate);
        }
    }

    pub(super) async fn save(&self, paths: &Paths, id: &str) -> Result<()> {
        let path = paths.config.clone();
        let id = id.to_owned();
        let expected = Arc::clone(&self.expected);
        let values = self.editor.values().owned();
        tokio::task::spawn_blocking(move || {
            config::save_task_model_settings(&path, &id, &expected, &values)
        })
        .await?
    }

    pub(super) fn rebase(
        mut self: Box<Self>,
        paths: &Paths,
        id: &str,
        changes: &mut Vec<Change>,
    ) -> Result<Box<Self>> {
        let latest = config::task_model_settings(&paths.config, id)?;
        if latest.target.file != self.expected.target.file {
            let source = cli::source_label(paths, &latest.target.file);
            changes.push(Change::new("File", self.source, &source));
            self.source = source;
        } else if latest.target.resolved != self.expected.target.resolved {
            changes.push(Change::new(
                "Link target",
                cli::source_label(paths, &self.expected.target.resolved),
                cli::source_label(paths, &latest.target.resolved),
            ));
        }
        let old = &self.expected.local;
        let new = &latest.local;
        let inherited = &self.expected.defaults;
        for (key, before, after, fallback) in [
            ("Model", &old.model, &new.model, "Inherit"),
            ("Effort", &old.thinking, &new.thinking, "Inherit"),
            (
                "Default model",
                &inherited.model,
                &latest.defaults.model,
                OMP_DEFAULT,
            ),
            (
                "Default effort",
                &inherited.thinking,
                &latest.defaults.thinking,
                OMP_DEFAULT,
            ),
        ] {
            if before != after {
                changes.push(Change::new(
                    key,
                    before.as_deref().unwrap_or(fallback),
                    after.as_deref().unwrap_or(fallback),
                ));
            }
        }
        self.editor.rebase(Values::from(new));
        self.expected = Arc::new(latest);
        self.impact = Impact::load(paths, id, self.current(), Utc::now());
        self.update_impact();
        Ok(self)
    }
}

impl Editor {
    fn new(paths: &Paths, values: Values<'_>) -> Self {
        Self {
            model: values.model.unwrap_or_default().into(),
            thinking: values.thinking.map(str::to_owned),
            model_edited: false,
            effort_edited: false,
            choices: Choices::load(paths),
        }
    }

    fn model(&self) -> Option<&str> {
        nonempty(&self.model)
    }

    fn values(&self) -> Values<'_> {
        Values {
            model: self.model(),
            thinking: self.thinking.as_deref(),
        }
    }

    pub(super) fn for_run(&self, preview: &Value) -> Option<ModelSettings> {
        let values = self.values();
        (values != Values::preview(preview)).then(|| values.owned())
    }

    // Only copy untouched fields from the latest review. A clear or applying a
    // choice is intentional even if a value happens to match the old review.
    fn rebase(&mut self, latest: Values<'_>) {
        if !self.model_edited && self.model() != latest.model {
            self.model = latest.model.unwrap_or_default().into();
        }
        if !self.effort_edited && self.thinking.as_deref() != latest.thinking {
            self.thinking = latest.thinking.map(str::to_owned);
        }
    }

    pub(super) fn rebase_run(mut self, _before: &Value, after: &Value) -> Self {
        self.rebase(Values::preview(after));
        self
    }

    fn set_effort(&mut self, level: Option<&str>) -> bool {
        self.effort_edited = true;
        if self.thinking.as_deref() == level {
            return false;
        }
        self.thinking = level.map(str::to_owned);
        true
    }

    fn input(
        &mut self,
        paths: &Paths,
        input: &Input<()>,
        defaults: Option<Values<'_>>,
    ) -> Result<bool> {
        if self.choices.open() || Choices::opening(input) {
            let values = Values {
                model: nonempty(&self.model),
                thinking: self.thinking.as_deref(),
            };
            let draft = values.inherit(defaults.unwrap_or_default());
            let Some(choice) = self.choices.input(paths, input, draft, draft.issue(None))? else {
                return Ok(false);
            };
            let changed = Values::from(&choice) != values;
            if self.model() != choice.model.as_deref() {
                self.model = choice.model.as_deref().unwrap_or_default().into();
            }
            self.thinking = choice.thinking;
            self.model_edited = true;
            self.effort_edited = true;
            return Ok(changed);
        }
        let changed = match input {
            Input::Event(Event::Edit(edit)) if edit.id == MODEL_INPUT => self.model.edit(edit),
            Input::Event(Event::Action(a)) if a.id == MODEL_INPUT && a.act == "clear" => {
                self.model_edited = true;
                self.model.clear()
            }
            Input::Event(Event::Action(a)) if a.act == "click" => {
                return Ok(match a.id.strip_prefix(EFFORT_PREFIX) {
                    Some(DEFAULT) => self.set_effort(None),
                    Some(level) if THINKING_VALUES.contains(&level) => self.set_effort(Some(level)),
                    _ => false,
                });
            }
            Input::Key(key) if key.is("up") || key.is("down") => {
                let count = THINKING_VALUES.len() + 1;
                let index = THINKING_VALUES
                    .iter()
                    .position(|&item| Some(item) == self.thinking.as_deref())
                    .map_or(0, |i| i + 1);
                let next = (index + if key.is("up") { count - 1 } else { 1 }) % count;
                return Ok(self.set_effort((next != 0).then(|| THINKING_VALUES[next - 1])));
            }
            Input::Key(key) if key.is("ctrl+u") => {
                self.model_edited = true;
                self.model.clear()
            }
            Input::Key(key) => self.model.key(key),
            _ => false,
        };
        self.model_edited |= changed;
        Ok(changed)
    }

    fn fields(&self, sheet: ui::Overlay<()>, defaults: Option<&ModelSettings>) -> ui::Overlay<()> {
        let fallback = defaults.and_then(|values| values.model.as_deref());
        let hint = match defaults {
            Some(_) => format!("Inherit: {}", model_name(fallback)),
            None => OMP_DEFAULT.to_owned(),
        };
        let level = effort_label(
            model_name(self.model().or(fallback)),
            defaults.and_then(|values| values.thinking.as_deref()),
        );
        let label = if defaults.is_some() {
            format!("Inherit: {level}")
        } else {
            level
        };
        // A dropdown inside a Tern overlay can open behind its fixed footer.
        let option = |key: &str, label: &str| {
            ui::button(label)
                .key(key)
                .size("sm")
                .on(key == self.thinking.as_deref().unwrap_or(DEFAULT))
                .on_click(())
        };
        let effort = layout::toolbar()
            .key("effort")
            .gap("xs")
            .aria("Effort")
            .child(ui::text("Effort"))
            .child(option(DEFAULT, &label))
            .children(THINKING_VALUES.iter().map(|level| option(level, level)));
        sheet
            .child(
                ui::input()
                    .key("model")
                    .aria("Model ID")
                    .prefix("Model")
                    .placeholder(hint)
                    .text(self.model.text())
                    .cursor(self.model.caret())
                    .clear(true)
                    .mono(true)
                    .on_focus(()),
            )
            .child(effort)
    }

    fn choices_view(&self, defaults: Option<Values<'_>>) -> ui::Overlay<()> {
        let draft = self.values().inherit(defaults.unwrap_or_default());
        self.choices.view(draft, defaults, draft.issue(None))
    }
}

fn nonempty(input: &LineInput) -> Option<&str> {
    let text = input.text();
    (!text.is_empty()).then_some(text)
}

impl Action {
    pub(in crate::cli::tern) fn edit_models(paths: &Paths, task_id: String) -> Result<Self> {
        let edit = Box::new(TaskEdit::load(paths, &task_id)?);
        Ok(Self(Operation::SaveModels { task_id, edit }))
    }

    fn model_editor(&self) -> Option<&Editor> {
        match &self.0 {
            Operation::SaveModels { edit, .. } => Some(&edit.editor),
            _ => match self.review()? {
                Review::Run { editor, .. } => editor.as_ref(),
                _ => None,
            },
        }
    }

    pub(in crate::cli::tern) fn editing_model(&self) -> bool {
        self.model_editor().is_some()
    }

    pub(in crate::cli::tern) fn model_focus(&self) -> Option<&'static str> {
        let editor = self.model_editor()?;
        if editor.choices.open() {
            editor.choices.focus()
        } else {
            Some(MODEL_INPUT)
        }
    }

    pub(in crate::cli::tern) fn model_subview(&self) -> bool {
        self.model_editor()
            .is_some_and(|editor| editor.choices.open())
    }

    fn one_run_draft(&self) -> Option<Values<'_>> {
        match &self.0 {
            Operation::SaveModels { edit, .. } if !edit.editor.choices.open() => edit.once_values(),
            _ => None,
        }
    }

    pub(in crate::cli::tern) fn can_use_once(&self) -> bool {
        self.one_run_draft().is_some()
    }

    pub(in crate::cli::tern) fn once_from_edit(&self) -> Option<ModelSettings> {
        self.one_run_draft().map(Values::owned)
    }

    pub(in crate::cli::tern) fn prepare_models(
        &mut self,
        paths: &Paths,
        initial: Option<ModelSettings>,
    ) {
        if let (Some(initial), Some(Review::Run { editor, .. })) = (initial, self.review_mut()) {
            let mut form = Editor::new(paths, Values::from(&initial));
            form.model_edited = true;
            form.effort_edited = true;
            *editor = Some(form);
        }
        // A run using task settings reads the library only if it opens the editor.
    }

    pub(in crate::cli::tern) fn remember_models(&self, paths: &Paths) -> Result<()> {
        let values = match &self.0 {
            Operation::SaveModels { edit, .. } => {
                if edit.editor.values() == Values::from(&edit.expected.local) {
                    return Ok(());
                }
                edit.proposed()
            }
            _ => match self.review() {
                Some(Review::Run {
                    details, editor, ..
                }) => editor
                    .as_ref()
                    .map_or_else(|| Values::preview(details), Editor::values),
                _ => return Ok(()),
            },
        };
        choices::remember(paths, values.owned())
    }

    pub(in crate::cli::tern) fn model_input(
        &mut self,
        paths: &Paths,
        input: &Input<()>,
    ) -> Result<()> {
        if let Operation::SaveModels { edit, .. } = &mut self.0 {
            let defaults = Values::from(&edit.expected.defaults);
            if edit.editor.input(paths, input, Some(defaults))? {
                edit.update_impact();
            }
        } else if let Some(Review::Run {
            details,
            editor,
            worker,
            ..
        }) = self.review_mut()
        {
            if let Input::Event(Event::Action(a)) = input
                && a.act == "click"
                && let Some(id) = a.id.strip_prefix(WORKER_PREFIX)
            {
                if id == ANY_WORKER {
                    *worker = None;
                } else if offers_worker(details, id) {
                    *worker = Some(id.to_owned());
                }
                return Ok(());
            }
            let toggle = matches!(input, Input::Event(Event::Action(a)) if a.act == "click" && a.id == CUSTOMIZE);
            match editor {
                Some(form) if form.choices.open() => {
                    form.input(paths, input, None)?;
                }
                Some(_) if toggle => *editor = None,
                Some(form) => {
                    form.input(paths, input, None)?;
                }
                None if toggle || matches!(input, Input::Key(key) if key.is("m")) => {
                    *editor = Some(Editor::new(paths, Values::preview(details)));
                }
                None => (),
            }
        }
        Ok(())
    }

    pub(in crate::cli::tern) fn model_issue(&self) -> Option<&'static str> {
        if let Operation::SaveModels { edit, .. } = &self.0 {
            if edit.editor.values() == Values::from(&edit.expected.local) {
                return Some("No changes to save");
            }
            return edit.draft_issue();
        }
        match self.review()? {
            Review::Run {
                editor: Some(editor),
                details,
                ..
            } => editor.values().issue(details["model"].as_str()),
            _ => None,
        }
    }

    pub(in crate::cli::tern) fn model_controls(
        &self,
        mut sheet: ui::Overlay<()>,
        online: bool,
    ) -> ui::Overlay<()> {
        if let Operation::SaveModels { edit, .. } = &self.0 {
            if edit.editor.choices.open() {
                return edit
                    .editor
                    .choices_view(Some(Values::from(&edit.expected.defaults)));
            }
            sheet = edit
                .editor
                .fields(
                    sheet.child(
                        ui::kv()
                            .item("Current model & effort", edit.current().label())
                            .item("After save", edit.proposed().label()),
                    ),
                    Some(&edit.expected.defaults),
                )
                .child(Choices::button());
            if edit.changes_execution() {
                sheet = edit.impact.controls(sheet);
            }
            if online && self.can_use_once() {
                sheet = sheet.child(
                    ui::button("Use for one run")
                        .key("use-once")
                        .icon(Icon::Play)
                        .keys(["ctrl+o"])
                        .on_click(()),
                );
            }
        } else if let Some(Review::Run {
            editor,
            details,
            worker,
            ..
        }) = self.review()
        {
            if let Some(form) = editor
                && form.choices.open()
            {
                return form.choices_view(None);
            }
            sheet = worker_controls(sheet, details, worker.as_deref());
            let button = ui::button(if self.editing_model() {
                "Use task settings"
            } else {
                "Change for this run"
            })
            .key("customize")
            .icon(Icon::Sliders)
            .on_click(());
            if let Some(editor) = editor {
                sheet = editor
                    .fields(
                        sheet.child(
                            ui::text("This run only. Saved task settings stay unchanged.")
                                .tone(Tone::Muted),
                        ),
                        None,
                    )
                    .child(Choices::button())
                    .child(button);
            } else {
                sheet = sheet.child(button.keys(["m"]));
            }
        }
        sheet
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tern_sdk::{Key, View, wire};

    #[test]
    fn explicitly_cleared_one_run_model_survives_rebase_even_when_already_blank() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::new(
            Some(root.path().join("config.toml")),
            Some(root.path().into()),
        )
        .unwrap();
        let before = serde_json::json!({"model":null, "thinking":"low"});
        let after = serde_json::json!({"model":"provider/new", "thinking":"high"});
        let mut editor = Editor::new(&paths, Values::preview(&before));
        editor
            .input(
                &paths,
                &Input::Key(Key {
                    ctrl: true,
                    ..Key::named("u")
                }),
                None,
            )
            .unwrap();
        let edited = editor.rebase_run(&before, &after).for_run(&after).unwrap();
        assert_eq!(edited.model, None);
        assert_eq!(edited.thinking.as_deref(), Some("high"));
    }

    #[test]
    fn a_manual_run_can_name_one_of_the_offered_workers() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::new(
            Some(root.path().join("config.toml")),
            Some(root.path().into()),
        )
        .unwrap();
        let preview = |workers: Value| serde_json::json!({"would_enqueue":true, "guard":{}, "model":null, "workers":workers});
        let click = |id: &str| {
            Input::Event(Event::Action(wire::Action {
                id: format!("{WORKER_PREFIX}{id}"),
                act: "click".into(),
                ..Default::default()
            }))
        };
        let text = |action: &Action| {
            View::new()
                .layer([action.model_controls(ui::overlay(), true)])
                .plain(180)
        };
        let chosen = |action: &Action| match action.review() {
            Some(Review::Run { worker, .. }) => worker.clone(),
            _ => panic!("a manual run is under review"),
        };
        let mini = serde_json::json!({"id":"mini", "local":true, "online":true});
        let studio = serde_json::json!({"id":"studio", "local":false, "online":false});

        let alone = Action::manual_run("nightly".into())
            .reviewed(preview(serde_json::json!([mini])))
            .unwrap();
        assert!(!text(&alone).contains("Run on"));

        let busy = serde_json::json!({"id":"laptop", "local":false, "online":true, "capacity":0});
        let unseen =
            serde_json::json!({"id":"new", "local":false, "online":false, "reported":false});
        let mut action = Action::manual_run("nightly".into())
            .reviewed(preview(serde_json::json!([mini, studio, busy, unseen])))
            .unwrap();
        let shown = text(&action);
        assert!(shown.contains("Automatic") && shown.contains("studio (offline)"));
        assert!(shown.contains("laptop (at capacity)"), "{shown}");
        action.model_input(&paths, &click("unknown")).unwrap();
        assert_eq!(chosen(&action), None);
        assert!(shown.contains("new (not reported)"), "{shown}");
        action.model_input(&paths, &click("new")).unwrap();
        assert_eq!(chosen(&action).as_deref(), Some("new"));
        assert!(text(&action).contains("starts nowhere else"));
        action.model_input(&paths, &click("studio")).unwrap();
        assert_eq!(chosen(&action).as_deref(), Some("studio"));
        assert!(text(&action).contains("starts nowhere else"));
        action.model_input(&paths, &click("laptop")).unwrap();
        assert!(text(&action).contains("starts nowhere else"));
        action.model_input(&paths, &click(ANY_WORKER)).unwrap();
        assert_eq!(chosen(&action), None);
    }

    #[test]
    fn an_inherited_equivalent_edit_is_safe_and_use_once_requires_an_effective_change() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::new(
            Some(root.path().join("config.toml")),
            Some(root.path().into()),
        )
        .unwrap();
        std::fs::write(
            &paths.config,
            r#"[defaults]
repo = "/tmp"
base_branch = "main"
model = "provider/base"
thinking = "medium"
[tasks.job]
prompt = "Check updates"
dtstart = "2026-01-01T00:00:00"
rrule = "FREQ=DAILY"
model = "provider/base"
"#,
        )
        .unwrap();
        std::fs::write(&paths.database, "unreadable sqlite database").unwrap();
        let mut edit = Action::edit_models(&paths, "job".into()).unwrap();
        let text = |edit: &Action, online| {
            View::new()
                .layer([edit.model_controls(ui::overlay(), online)])
                .plain(180)
        };
        edit.model_input(
            &paths,
            &Input::Key(Key {
                ctrl: true,
                ..Key::named("u")
            }),
        )
        .unwrap();
        assert!(
            edit.model_issue().is_none(),
            "removing a local override is saveable"
        );
        assert!(edit.once_from_edit().is_none());
        assert!(!text(&edit, true).contains("Impact on reload"));

        edit.model_input(
            &paths,
            &Input::Event(Event::Action(wire::Action {
                id: format!("{EFFORT_PREFIX}high"),
                act: "click".into(),
                ..Default::default()
            })),
        )
        .unwrap();
        let once = edit.once_from_edit().unwrap();
        assert_eq!(once.model.as_deref(), Some("provider/base"));
        assert_eq!(once.thinking.as_deref(), Some("high"));
        let online = text(&edit, true);
        assert!(online.contains("Use for one run"));
        assert!(online.contains("Follow-up impact") && online.contains("Unknown"));
        assert!(online.contains("Queued manual run impact"));
        assert!(!text(&edit, false).contains("Use for one run"));
    }
}
