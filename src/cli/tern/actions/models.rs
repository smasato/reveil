//! Keep drafts on the reviewed action, never on the task or the dashboard.
use super::{Action, Change, Operation, Paths, Review};
use crate::{
    cli::{
        self,
        tern::{OMP_DEFAULT, detail::effort_label, filters::LineInput, layout, model_name},
    },
    config::{self, THINKING_VALUES, TaskModelSettings},
    model::ModelSettings,
};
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

#[derive(PartialEq)]
pub(super) struct TaskEdit {
    pub source: String,
    expected: Arc<TaskModelSettings>,
    editor: Editor,
}

#[derive(PartialEq)]
pub(super) struct Editor {
    model: LineInput,
    thinking: Option<String>,
}

impl TaskEdit {
    fn load(paths: &Paths, id: &str) -> Result<Self> {
        let expected = config::task_model_settings(&paths.config, id)?;
        Ok(Self {
            source: cli::source_label(paths, &expected.file),
            editor: Editor::new(
                expected.local.model.as_deref(),
                expected.local.thinking.as_deref(),
            ),
            expected: Arc::new(expected),
        })
    }

    pub(super) fn changes_execution(&self) -> bool {
        let TaskModelSettings {
            local, defaults, ..
        } = self.expected.as_ref();
        self.editor.model().or(defaults.model.as_deref())
            != local.model.as_deref().or(defaults.model.as_deref())
            || self.editor.thinking.as_ref().or(defaults.thinking.as_ref())
                != local.thinking.as_ref().or(defaults.thinking.as_ref())
    }

    pub(super) async fn save(&self, paths: &Paths, id: &str) -> Result<()> {
        let path = paths.config.clone();
        let id = id.to_owned();
        let expected = Arc::clone(&self.expected);
        let values = self.editor.values();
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
        if latest.file != self.expected.file {
            let source = cli::source_label(paths, &latest.file);
            changes.push(Change::new("File", self.source, &source));
            self.source = source;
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
        self.editor.rebase(
            old.model.as_deref(),
            old.thinking.as_deref(),
            new.model.as_deref(),
            new.thinking.as_deref(),
        );
        self.expected = Arc::new(latest);
        Ok(self)
    }
}

impl Editor {
    fn new(model: Option<&str>, thinking: Option<&str>) -> Self {
        Self {
            model: model.unwrap_or_default().into(),
            thinking: thinking.map(str::to_owned),
        }
    }

    fn model(&self) -> Option<&str> {
        let text = self.model.text();
        (!text.is_empty()).then_some(text)
    }

    fn values(&self) -> ModelSettings {
        ModelSettings {
            model: self.model().map(str::to_owned),
            thinking: self.thinking.clone(),
        }
    }

    fn changed(&self, preview: &Value) -> bool {
        self.model() != preview["model"].as_str()
            || self.thinking.as_deref() != preview["thinking"].as_str()
    }

    pub(super) fn for_run(&self, preview: &Value) -> Option<ModelSettings> {
        self.changed(preview).then(|| self.values())
    }

    // Only copy untouched fields from the latest review. A cleared field is an edit too.
    fn rebase(
        &mut self,
        old_model: Option<&str>,
        old_effort: Option<&str>,
        new_model: Option<&str>,
        new_effort: Option<&str>,
    ) {
        if self.model() == old_model && old_model != new_model {
            self.model = new_model.unwrap_or_default().into();
        }
        if self.thinking.as_deref() == old_effort && old_effort != new_effort {
            self.thinking = new_effort.map(str::to_owned);
        }
    }

    pub(super) fn rebase_run(mut self, before: &Value, after: &Value) -> Self {
        self.rebase(
            before["model"].as_str(),
            before["thinking"].as_str(),
            after["model"].as_str(),
            after["thinking"].as_str(),
        );
        self
    }

    fn input(&mut self, input: &Input<()>) {
        match input {
            Input::Event(Event::Edit(edit)) if edit.id == MODEL_INPUT => {
                self.model.edit(edit);
            }
            Input::Event(Event::Action(a)) if a.id == MODEL_INPUT && a.act == "clear" => {
                self.model.clear();
            }
            Input::Event(Event::Action(a)) if a.act == "click" => {
                match a.id.strip_prefix(EFFORT_PREFIX) {
                    Some(DEFAULT) => self.thinking = None,
                    Some(level) if THINKING_VALUES.contains(&level) => {
                        self.thinking = Some(level.into())
                    }
                    _ => (),
                }
            }
            Input::Key(key) if key.is("up") || key.is("down") => {
                let count = THINKING_VALUES.len() + 1;
                let index = THINKING_VALUES
                    .iter()
                    .position(|&item| Some(item) == self.thinking.as_deref())
                    .map_or(0, |i| i + 1);
                let next = (index + if key.is("up") { count - 1 } else { 1 }) % count;
                self.thinking = (next != 0).then(|| THINKING_VALUES[next - 1].to_owned());
            }
            Input::Key(key) => {
                self.model.key(key);
            }
            _ => (),
        }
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
}

impl Action {
    pub(in crate::cli::tern) fn edit_models(paths: &Paths, task_id: String) -> Result<Self> {
        let edit = Box::new(TaskEdit::load(paths, &task_id)?);
        Ok(Self(Operation::SaveModels { task_id, edit }))
    }

    pub(in crate::cli::tern) fn editing_model(&self) -> bool {
        matches!(self.0, Operation::SaveModels { .. })
            || matches!(
                self.review(),
                Some(Review::Run {
                    editor: Some(_),
                    ..
                })
            )
    }

    pub(in crate::cli::tern) fn model_input(&mut self, input: &Input<()>) {
        if let Operation::SaveModels { edit, .. } = &mut self.0 {
            edit.editor.input(input);
        } else if let Some(Review::Run {
            details, editor, ..
        }) = self.review_mut()
        {
            let toggle = matches!(input, Input::Event(Event::Action(a)) if a.act == "click" && a.id == CUSTOMIZE);
            if editor.is_none() && (toggle || matches!(input, Input::Key(key) if key.is("m"))) {
                *editor = Some(Editor::new(
                    details["model"].as_str(),
                    details["thinking"].as_str(),
                ));
            } else if toggle {
                *editor = None;
            } else if let Some(editor) = editor {
                editor.input(input);
            }
        }
    }

    pub(in crate::cli::tern) fn model_issue(&self) -> Option<&'static str> {
        if let Operation::SaveModels { edit, .. } = &self.0 {
            let saved = &edit.expected.local;
            if edit.editor.model() == saved.model.as_deref() {
                return (edit.editor.thinking == saved.thinking).then_some("No changes to save");
            }
            return edit.editor.model().and_then(ModelSettings::model_error);
        }
        match self.review()? {
            Review::Run {
                editor: Some(editor),
                details,
                ..
            } if editor.model() != details["model"].as_str() => {
                editor.model().and_then(ModelSettings::model_error)
            }
            _ => None,
        }
    }

    pub(in crate::cli::tern) fn model_controls(
        &self,
        mut sheet: ui::Overlay<()>,
    ) -> ui::Overlay<()> {
        if let Operation::SaveModels { edit, .. } = &self.0 {
            sheet = edit
                .editor
                .fields(sheet, Some(&edit.expected.defaults))
                .child(
                    ui::text("Clear the model or select Inherit to use task defaults.")
                        .tone(Tone::Muted),
                );
            if edit.changes_execution() {
                sheet = sheet.child(ui::text("On reload, changing these settings clears task memory and cancels pending follow-ups and queued manual runs.").tone(Tone::Warning));
            }
        } else if let Some(Review::Run { editor, .. }) = self.review() {
            let button = ui::button(if editor.is_some() {
                "Use task settings"
            } else {
                "Change for this run"
            })
            .key("customize")
            .icon(Icon::Sliders)
            .on_click(());
            if let Some(editor) = editor {
                sheet = sheet.child(ui::text(
                    "This run only. Saved task settings stay unchanged.",
                ));
                sheet = editor.fields(sheet, None).child(button);
            } else {
                sheet = sheet.child(button.keys(["m"]));
            }
        }
        sheet
    }
}
