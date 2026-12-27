//! A timing change replaces all three task-local fields in one guarded write.
use super::{Action, Operation, Paths};
use crate::{
    cli::tern::{filters::LineInput, layout},
    config,
    model::Task,
};
use eyre::{Result, ensure};
use serde::Deserialize;
use serde_json::Value;
use std::sync::Arc;
use tern_sdk::{
    Event, Input,
    ui::{self, Tone},
};

pub(in crate::cli::tern) const CHANGE_MODE: &str = "Change-mode";
pub(in crate::cli::tern) const EDIT_SCHEDULE: &str = "Edit-schedule";
pub(in crate::cli::tern) const EDIT_INTERVAL: &str = "Edit-interval";

#[derive(Clone, Copy, PartialEq)]
pub(in crate::cli::tern) enum Mode {
    Scheduled,
    Polling,
    Both,
}

impl Mode {
    const ALL: [Self; 3] = [Self::Scheduled, Self::Polling, Self::Both];

    pub(in crate::cli::tern) fn of(task: &Value) -> Self {
        if !task["poll_interval_secs"].is_number() {
            Self::Scheduled
        } else if task["rrule"].as_str().is_some_and(|s| !s.is_empty()) {
            Self::Both
        } else {
            Self::Polling
        }
    }

    pub(in crate::cli::tern) fn label(self) -> &'static str {
        match self {
            Self::Scheduled => "Scheduled",
            Self::Polling => "Polling",
            Self::Both => "Both",
        }
    }

    pub(in crate::cli::tern) fn commands(
        self,
    ) -> impl Iterator<Item = (&'static str, &'static str)> {
        [
            Some((CHANGE_MODE, "Change mode")),
            (self != Self::Polling).then_some((EDIT_SCHEDULE, "Edit schedule")),
            (self != Self::Scheduled).then_some((EDIT_INTERVAL, "Edit interval")),
        ]
        .into_iter()
        .flatten()
    }

    fn fields(self) -> &'static [Field] {
        use Field::*;
        match self {
            Self::Scheduled => &[Rule, Start],
            Self::Polling => &[Interval],
            Self::Both => &[Rule, Start, Interval],
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Field {
    Rule,
    Start,
    Interval,
}

impl Field {
    fn id(self) -> &'static str {
        match self {
            Self::Rule => "layer.confirm-sheet.rrule",
            Self::Start => "layer.confirm-sheet.dtstart",
            Self::Interval => "layer.confirm-sheet.poll-interval",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Rule => "RRULE",
            Self::Start => "dtstart",
            Self::Interval => "Poll interval",
        }
    }

    fn placeholder(self) -> &'static str {
        match self {
            Self::Rule => "FREQ=DAILY",
            Self::Start => "YYYY-MM-DDTHH:MM:SS",
            Self::Interval => "5m (minimum 60s)",
        }
    }
}

fn interval_text(secs: u64) -> String {
    humantime::format_duration(std::time::Duration::from_secs(secs)).to_string()
}

#[derive(Clone)]
pub(in crate::cli::tern) struct Edit {
    expected: Task,
    source: String,
    mode: Mode,
    inputs: [LineInput; 3],
    focused: Field,
}

impl PartialEq for Edit {
    fn eq(&self, other: &Self) -> bool {
        self.expected.id == other.expected.id
            && self.expected.enabled == other.expected.enabled
            && self.expected.timezone == other.expected.timezone
            && self.expected.rrule == other.expected.rrule
            && self.expected.dtstart == other.expected.dtstart
            && self.expected.poll_interval_secs == other.expected.poll_interval_secs
            && self.expected.poll_windows == other.expected.poll_windows
            && self.expected.max_poll_failures == other.expected.max_poll_failures
            && self.expected.max_poll_unchecked_secs == other.expected.max_poll_unchecked_secs
            && self.source == other.source
            && self.mode == other.mode
            && self.inputs == other.inputs
    }
}

impl Edit {
    pub(super) fn id(&self) -> &str {
        &self.expected.id
    }

    fn value(&self, field: Field) -> Option<&str> {
        self.mode
            .fields()
            .contains(&field)
            .then(|| self.inputs[field as usize].text().trim())
    }

    pub(super) fn changes_schedule(&self) -> bool {
        self.value(Field::Rule).unwrap_or_default() != self.expected.rrule
            || self.value(Field::Start).unwrap_or_default() != self.expected.dtstart
    }

    pub(super) fn prompt(&self, reviewed: bool) -> String {
        let verb = if reviewed { "Save" } else { "Review" };
        format!(
            "{verb} timing for {} in {}. The task stays {}.",
            self.id(),
            self.source,
            if self.expected.enabled {
                "enabled"
            } else {
                "disabled"
            }
        )
    }

    pub(super) async fn save(
        self: &Arc<Self>,
        paths: &Paths,
        target: &Arc<config::TaskEditTarget>,
    ) -> Result<()> {
        let edit = Arc::clone(self);
        let target = Arc::clone(target);
        let path = paths.config.clone();
        tokio::task::spawn_blocking(move || {
            config::set_task_timing(
                &path,
                &target,
                &edit.expected,
                edit.value(Field::Rule),
                edit.value(Field::Start),
                edit.value(Field::Interval),
            )
        })
        .await?
    }

    pub(in crate::cli::tern) fn focus(&self) -> &'static str {
        self.focused.id()
    }

    fn select(&mut self, mode: Mode) {
        self.mode = mode;
        self.focused = match mode {
            Mode::Both if self.expected.poll_interval_secs.is_none() => Field::Interval,
            _ => mode.fields()[0],
        };
    }

    fn input(&mut self, input: &Input<()>) {
        let fields = self.mode.fields();
        let find = |id: &str| fields.iter().copied().find(|field| field.id() == id);
        match input {
            Input::Event(Event::Select(select)) if select.id == "layer.confirm-sheet.mode" => {
                if let Some(mode) = Mode::ALL
                    .into_iter()
                    .find(|mode| mode.label() == select.item)
                {
                    self.select(mode);
                }
            }
            Input::Event(Event::Focus(focus)) => {
                if let Some(field) = find(&focus.id) {
                    self.focused = field;
                }
            }
            Input::Event(Event::Edit(edit)) => {
                if let Some(field) = find(&edit.id) {
                    self.focused = field;
                    self.inputs[field as usize].edit(edit);
                }
            }
            Input::Event(Event::Action(action)) if action.act == "clear" => {
                if let Some(field) = find(&action.id) {
                    self.focused = field;
                    self.inputs[field as usize].clear();
                }
            }
            Input::Key(key) if key.is("up") || key.is("down") => {
                let count = Mode::ALL.len();
                let step = if key.is("up") { count - 1 } else { 1 };
                self.select(Mode::ALL[(self.mode as usize + step) % count]);
            }
            Input::Key(key) if key.is("tab") || key.is("shift+tab") => {
                let index = fields
                    .iter()
                    .position(|field| *field == self.focused)
                    .unwrap();
                let step = if key.is("shift+tab") {
                    fields.len() - 1
                } else {
                    1
                };
                self.focused = fields[(index + step) % fields.len()];
            }
            Input::Key(key) => {
                self.inputs[self.focused as usize].key(key);
            }
            _ => (),
        }
    }

    pub(in crate::cli::tern) fn controls(
        &self,
        mut sheet: ui::Overlay<()>,
        reviewed: bool,
    ) -> ui::Overlay<()> {
        let before = |v: &str| {
            if v.is_empty() {
                "Off".to_owned()
            } else {
                v.to_owned()
            }
        };
        let mut summary = ui::kv()
            .item("Timezone", &self.expected.timezone)
            .item("Current RRULE", before(&self.expected.rrule))
            .item("Current start", before(&self.expected.dtstart))
            .item(
                "Current interval",
                self.expected
                    .poll_interval_secs
                    .map_or_else(|| "Off".into(), interval_text),
            );
        if reviewed {
            summary = summary.item("New mode", self.mode.label());
            for &field in self.mode.fields() {
                summary = summary.item(field.label(), self.value(field).unwrap());
            }
            sheet = sheet
                .child(summary)
                .child(ui::button("Back to edit").key("edit-timing").on_click(()));
        } else {
            sheet = sheet.child(summary).child(
                layout::segments(
                    "mode",
                    self.mode.label(),
                    Mode::ALL.map(|mode| (mode.label(), mode.label())),
                )
                .aria("Timing mode"),
            );
            for &field in self.mode.fields() {
                let value = &self.inputs[field as usize];
                sheet = sheet.child(
                    ui::input()
                        .key(field.id().rsplit('.').next().unwrap())
                        .prefix(field.label())
                        .aria(field.label())
                        .placeholder(field.placeholder())
                        .text(value.text())
                        .cursor(value.caret())
                        .clear(true)
                        .mono(true)
                        .on_focus(()),
                );
            }
        }
        if self.mode == Mode::Polling && self.expected.has_schedule() {
            sheet = sheet.child(ui::text("Polling removes RRULE and dtstart. Any next-run override becomes invalid and will be discarded on daemon reload or startup.").tone(Tone::Warning));
        } else if self.changes_schedule() && self.expected.has_schedule() {
            sheet = sheet.child(
                ui::text("Changing the schedule invalidates any next-run override.")
                    .tone(Tone::Warning),
            );
        }
        if self.mode == Mode::Scheduled && self.expected.poll_interval_secs.is_some() {
            let task = &self.expected;
            let dependent = task.poll_windows.is_some()
                || task.max_poll_failures.is_some()
                || task.max_poll_unchecked_secs.is_some();
            sheet = sheet.child(
                ui::text(if dependent {
                    "Scheduled mode removes the polling interval, with any poll windows and poll alert thresholds."
                } else {
                    "Scheduled mode removes the polling interval."
                })
                .tone(Tone::Warning),
            );
        } else if self.mode == Mode::Both {
            sheet = sheet.child(ui::text("Polling and scheduled runs are independent. Moving the next run does not move a check."));
        }
        sheet
    }
}

impl Action {
    pub(in crate::cli::tern) fn edit_timing(task: &Value, key: &str) -> Result<Self> {
        let expected = Task::deserialize(task)?;
        let mode = Mode::of(task);
        let interval = expected
            .poll_interval_secs
            .map(interval_text)
            .unwrap_or_default();
        let edit = Edit {
            source: task["source"]
                .as_str()
                .unwrap_or("task configuration")
                .into(),
            inputs: [
                expected.rrule.as_str().into(),
                expected.dtstart.as_str().into(),
                interval.as_str().into(),
            ],
            expected,
            mode,
            focused: if key == EDIT_INTERVAL {
                Field::Interval
            } else {
                mode.fields()[0]
            },
        };
        Ok(Self(Operation::SaveTiming {
            edit: Arc::new(edit),
            reviewed: None,
        }))
    }

    pub(in crate::cli::tern) fn timing(&self) -> Option<(&Arc<Edit>, bool)> {
        match &self.0 {
            Operation::SaveTiming { edit, reviewed } => Some((edit, reviewed.is_some())),
            _ => None,
        }
    }

    pub(in crate::cli::tern) fn timing_input(&mut self, input: &Input<()>) {
        if let Operation::SaveTiming { edit, reviewed } = &mut self.0 {
            if reviewed.is_none() {
                Arc::make_mut(edit).input(input);
            } else if matches!(input, Input::Event(Event::Action(a)) if a.act == "click" && a.id == "layer.confirm-sheet.edit-timing")
            {
                *reviewed = None;
            }
        }
    }

    pub(in crate::cli::tern) fn reviewed_timing(edit: Arc<Edit>, paths: &Paths) -> Result<Self> {
        let (proposed, target) = config::preview_task_timing(
            &paths.config,
            &edit.expected,
            edit.value(Field::Rule),
            edit.value(Field::Start),
            edit.value(Field::Interval),
        )?;
        ensure!(
            crate::cli::source_label(paths, &target.file) == edit.source,
            super::CommandError::new(
                super::ErrorCode::StateChanged,
                "Task moved. Reload the task and reopen the editor."
            )
        );
        ensure!(
            edit.changes_schedule()
                || proposed.poll_interval_secs != edit.expected.poll_interval_secs,
            "No changes to save"
        );
        Ok(Self(Operation::SaveTiming {
            edit,
            reviewed: Some(Arc::new(target)),
        }))
    }
}
