use super::{ModelSettings, Paths, Values};
use crate::cli::tern::{detail::effort_label, filters::LineInput, layout, model_name, save_state};
use eyre::{Result, WrapErr};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::ErrorKind,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
};
use tern_sdk::{
    Event, Input,
    ui::{self, Icon, Tone},
};

const FILE: &str = "model-choices.json";
const RECENT_LIMIT: usize = 8;
const NAME: &str = "layer.confirm-sheet.preset-name";
const BACK: &str = "choices-back";
const NAME_HINT: &str = "Use a single line of 1–80 characters.";

#[derive(Default, PartialEq, Deserialize, Serialize)]
#[serde(default)]
struct Library {
    presets: BTreeMap<String, ModelSettings>,
    recent: Vec<ModelSettings>,
}

impl Library {
    fn load(paths: &Paths) -> Result<Self> {
        match fs::read(paths.state_dir.join(FILE)) {
            Ok(bytes) => serde_json::from_slice(&bytes).wrap_err("Cannot read model choices"),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error).wrap_err("Cannot read model choices"),
        }
    }

    fn update(paths: &Paths, change: impl FnOnce(&mut Self) -> Result<()>) -> Result<Self> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&paths.state_dir)?;
        // Serialize the read and replacement across dashboards and the run worker.
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(paths.state_dir.join("model-choices.lock"))?;
        lock.lock_exclusive()
            .wrap_err("Cannot lock model choices")?;
        let mut next = Self::load(paths)?;
        change(&mut next)?;
        save_state(&paths.state_dir.join(FILE), &serde_json::to_vec(&next)?)
            .wrap_err("Cannot save model choices")?;
        Ok(next)
    }
}

pub(super) fn remember(paths: &Paths, values: ModelSettings) -> Result<()> {
    Library::update(paths, |library| {
        library.recent.retain(|item| item != &values);
        library.recent.insert(0, values);
        library.recent.truncate(RECENT_LIMIT);
        Ok(())
    })?;
    Ok(())
}

#[derive(Default, PartialEq)]
enum Page {
    #[default]
    Closed,
    Choices,
    Name(LineInput),
    Delete(String),
}

#[derive(PartialEq)]
pub(super) struct Choices {
    library: Result<Library, String>,
    page: Page,
    selected: usize,
    error: Option<String>,
}

impl Choices {
    pub(super) fn load(paths: &Paths) -> Self {
        Self {
            library: Library::load(paths).map_err(|error| format!("{error:#}")),
            page: Page::Closed,
            selected: 0,
            error: None,
        }
    }

    pub(super) fn open(&self) -> bool {
        self.page != Page::Closed
    }

    pub(super) fn focus(&self) -> Option<&'static str> {
        matches!(self.page, Page::Name(_)).then_some(NAME)
    }

    pub(super) fn opening(input: &Input<()>) -> bool {
        clicked(input) == Some("choices") || matches!(input, Input::Key(key) if key.is("ctrl+p"))
    }

    pub(super) fn button() -> ui::Button<()> {
        ui::button("Presets & recents")
            .key("choices")
            .size("sm")
            .icon(Icon::History)
            .keys(["ctrl+p"])
            .on_click(())
    }

    pub(super) fn input(
        &mut self,
        paths: &Paths,
        input: &Input<()>,
        draft: Values<'_>,
        issue: Option<&str>,
    ) -> Result<Option<ModelSettings>> {
        if matches!(input, Input::Key(key) if key.is("escape")) || clicked(input) == Some(BACK) {
            self.error = None;
            self.page = match self.page {
                Page::Name(_) | Page::Delete(_) => Page::Choices,
                _ => Page::Closed,
            };
            return Ok(None);
        }
        let key = clicked(input).unwrap_or_default();
        let pressed = |chord| matches!(input, Input::Key(k) if k.is(chord));
        match &mut self.page {
            Page::Closed if Self::opening(input) => self.page = Page::Choices,
            Page::Choices => {
                let Ok(library) = &self.library else {
                    return Ok(None);
                };
                let count = library.presets.len() + library.recent.len();
                if pressed("up") {
                    self.selected = self.selected.saturating_sub(1);
                } else if pressed("down") {
                    self.selected = (self.selected + 1).min(count.saturating_sub(1));
                } else if (key == "preset-name-open" || pressed("s")) && issue.is_none() {
                    self.page = Page::Name(LineInput::default());
                } else if let Some(i) = index(key, "preset-remove-")
                    .or_else(|| pressed("delete").then_some(self.selected))
                {
                    if let Some(name) = library.presets.keys().nth(i) {
                        self.page = Page::Delete(name.clone());
                    }
                } else {
                    let selected = if pressed("enter") {
                        library
                            .presets
                            .values()
                            .chain(&library.recent)
                            .nth(self.selected)
                    } else {
                        index(key, "preset-apply-")
                            .and_then(|i| library.presets.values().nth(i))
                            .or_else(|| {
                                index(key, "recent-apply-").and_then(|i| library.recent.get(i))
                            })
                    };
                    if let Some(values) = selected {
                        self.page = Page::Closed;
                        return Ok(Some(values.clone()));
                    }
                }
            }
            Page::Name(name) => match input {
                _ if key == "preset-save" || matches!(input, Input::Key(k) if k.is("enter")) => {
                    let name = name.text().trim();
                    if valid_name(name) && issue.is_none() {
                        let name = name.to_owned();
                        let updated = Library::update(paths, |library| {
                            library.presets.insert(name, draft.owned());
                            Ok(())
                        });
                        self.complete_update(updated)?;
                    } else {
                        self.error = Some(issue.unwrap_or(NAME_HINT).into());
                    }
                }
                Input::Event(Event::Edit(edit)) if edit.id == NAME => {
                    if name.edit(edit) {
                        self.error = None;
                    }
                }
                Input::Event(Event::Action(a)) if a.id == NAME && a.act == "clear" => {
                    name.clear();
                    self.error = None;
                }
                Input::Key(k) if name.key(k) => {
                    self.error = None;
                }
                _ => (),
            },
            Page::Delete(name) if key == "preset-delete" || pressed("enter") => {
                let updated = Library::update(paths, |library| {
                    library.presets.remove(name.as_str());
                    Ok(())
                });
                self.complete_update(updated)?;
            }
            _ => (),
        }
        Ok(None)
    }

    fn complete_update(&mut self, updated: Result<Library>) -> Result<()> {
        match updated {
            Ok(library) => {
                self.selected = 0;
                self.library = Ok(library);
                self.page = Page::Choices;
                self.error = None;
                Ok(())
            }
            Err(error) => {
                self.error = Some(format!("{error:#}"));
                Err(error)
            }
        }
    }

    pub(super) fn view(
        &self,
        draft: Values<'_>,
        defaults: Option<Values<'_>>,
        issue: Option<&str>,
    ) -> ui::Overlay<()> {
        let sheet = ui::overlay().key("confirm-sheet").modal(true).size("md");
        let back = ui::button("Back").key(BACK).keys(["esc"]).on_click(());
        let sheet = match &self.page {
            Page::Choices => self.list(sheet, back, defaults, issue),
            Page::Name(name) => {
                let exists = self
                    .library
                    .as_ref()
                    .is_ok_and(|library| library.presets.contains_key(name.text().trim()));
                let mut save = ui::button(if exists {
                    "Update preset"
                } else {
                    "Save preset"
                })
                .key("preset-save")
                .variant("primary")
                .keys(["enter"])
                .on_click(());
                let validation =
                    issue.or_else(|| (!valid_name(name.text().trim())).then_some(NAME_HINT));
                if let Some(reason) = validation {
                    save = save.disabled(reason);
                }
                let mut naming = sheet
                    .head("Name model preset")
                    .icon(Icon::Save)
                    .child(ui::text(draft.label()).tone(Tone::Muted))
                    .child(
                        ui::input()
                            .key("preset-name")
                            .aria("Preset name")
                            .placeholder("Preset name")
                            .text(name.text())
                            .cursor(name.caret())
                            .clear(true)
                            .on_focus(()),
                    );
                if let Some(reason) = validation
                    && !name.text().is_empty()
                    && self.error.is_none()
                {
                    naming = naming.child(ui::text(reason).tone(Tone::Error));
                }
                naming.foot(layout::toolbar().child(back).child(save))
            }
            Page::Delete(name) => sheet
                .head("Delete model preset")
                .icon(Icon::Warn)
                .tone(Tone::Warning)
                .child(ui::text(format!(
                    "Delete preset {name}? Task settings and recent choices are kept."
                )))
                .foot(
                    layout::toolbar().child(back).child(
                        ui::button("Delete preset")
                            .key("preset-delete")
                            .keys(["enter"])
                            .variant("danger")
                            .on_click(()),
                    ),
                ),
            Page::Closed => unreachable!("choice subview is closed"),
        };
        if let Some(error) = &self.error {
            sheet.child(ui::text(error).tone(Tone::Error))
        } else {
            sheet
        }
    }

    fn list(
        &self,
        mut sheet: ui::Overlay<()>,
        back: ui::Button<()>,
        defaults: Option<Values<'_>>,
        issue: Option<&str>,
    ) -> ui::Overlay<()> {
        sheet = sheet.head("Presets & recents").icon(Icon::History);
        let library = match &self.library {
            Ok(library) => library,
            Err(error) => {
                return sheet
                    .child(ui::text(error).tone(Tone::Warning))
                    .foot(layout::toolbar().child(back));
            }
        };
        if !library.presets.is_empty() || !library.recent.is_empty() {
            sheet = sheet.child(
                ui::text("↑↓ Select · Enter Apply · Delete Remove preset").tone(Tone::Muted),
            );
        }
        let choice = |i, label: String| {
            let button = ui::button(label).on_click(());
            if i == self.selected {
                button.variant("primary")
            } else {
                button
            }
        };
        sheet = sheet.child(ui::text("Presets"));
        if library.presets.is_empty() {
            sheet = sheet.child(ui::text("No saved presets.").tone(Tone::Muted));
        }
        for (i, (name, values)) in library.presets.iter().enumerate() {
            sheet = sheet.child(
                layout::toolbar()
                    .key(format!("preset-{i}"))
                    .child(
                        choice(i, format!("{name} · {}", label(values, defaults)))
                            .key(format!("preset-apply-{i}"))
                            .grow(1.),
                    )
                    .child(
                        ui::button("")
                            .key(format!("preset-remove-{i}"))
                            .aria(format!("Delete preset {name}"))
                            .title("Delete preset")
                            .icon(Icon::Trash)
                            .on_click(()),
                    ),
            );
        }
        sheet = sheet.child(ui::text("Recent choices"));
        if library.recent.is_empty() {
            sheet = sheet.child(ui::text("No recent choices.").tone(Tone::Muted));
        }
        for (i, values) in library.recent.iter().enumerate() {
            sheet = sheet.child(
                choice(library.presets.len() + i, label(values, defaults))
                    .key(format!("recent-apply-{i}")),
            );
        }
        let mut save = ui::button("Save preset")
            .key("preset-name-open")
            .keys(["s"])
            .icon(Icon::Save)
            .on_click(());
        if let Some(issue) = issue {
            save = save.disabled(issue);
        }
        sheet.foot(layout::toolbar().child(back).child(save))
    }
}

fn clicked(input: &Input<()>) -> Option<&str> {
    if let Input::Event(Event::Action(action)) = input
        && action.act == "click"
    {
        return action
            .id
            .strip_prefix("layer.confirm-sheet.")?
            .rsplit('.')
            .next();
    }
    None
}

fn index(key: &str, prefix: &str) -> Option<usize> {
    key.strip_prefix(prefix)?.parse().ok()
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.chars().count() <= 80 && !name.chars().any(char::is_control)
}

fn label(values: &ModelSettings, defaults: Option<Values<'_>>) -> String {
    let values = Values::from(values);
    let Some(defaults) = defaults else {
        return values.label();
    };
    let effective = values.inherit(defaults);
    let model = model_name(effective.model);
    let effort = effort_label(model, effective.thinking);
    let inherit = |value: Option<&str>| if value.is_none() { "Inherit: " } else { "" };
    format!(
        "{}{model} · {}{effort}",
        inherit(values.model),
        inherit(values.thinking)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tern_sdk::{Key, wire};

    fn values(model: &str, effort: Option<&str>) -> ModelSettings {
        ModelSettings {
            model: Some(model.into()),
            thinking: effort.map(str::to_owned),
        }
    }

    #[test]
    fn preset_naming_ignores_ctrl_enter_and_deletion_needs_confirmation() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(
            Some(dir.path().join("config.toml")),
            Some(dir.path().into()),
        )
        .unwrap();
        let draft = values("provider/custom", Some("high"));
        let click = |key| {
            Input::Event(Event::Action(wire::Action {
                id: format!("layer.confirm-sheet.{key}"),
                act: "click".into(),
                ..Default::default()
            }))
        };
        let recent = values("provider/other", Some("medium"));
        remember(&paths, recent.clone()).unwrap();
        let mut choices = Choices::load(&paths);
        let mut input = |event| {
            choices
                .input(&paths, &event, Values::from(&draft), None)
                .unwrap()
        };
        input(Input::Key(Key {
            ctrl: true,
            ..Key::named("p")
        }));
        input(Input::Key(Key::named("s")));
        input(Input::Key(Key {
            text: Some("Deep review".into()),
            ..Key::named("paste")
        }));
        input(Input::Key(Key {
            ctrl: true,
            ..Key::named("enter")
        }));
        assert!(Library::load(&paths).unwrap().presets.is_empty());
        input(Input::Key(Key::named("enter")));
        assert_eq!(input(click("preset-0.preset-apply-0")), Some(draft.clone()));
        input(click("choices"));
        input(click("preset-0.preset-remove-0"));
        input(Input::Key(Key::named("escape")));
        assert_eq!(Library::load(&paths).unwrap().presets["Deep review"], draft);
        input(Input::Key(Key::named("down")));
        input(Input::Key(Key::named("delete")));
        assert_eq!(input(Input::Key(Key::named("enter"))), Some(recent));
        input(click("choices"));
        input(Input::Key(Key::named("up")));
        input(Input::Key(Key::named("delete")));
        input(Input::Key(Key::named("enter")));
        assert!(Library::load(&paths).unwrap().presets.is_empty());
    }

    #[test]
    fn recording_recents_keeps_presets_and_moves_only_the_exact_pair() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(
            Some(dir.path().join("config.toml")),
            Some(dir.path().into()),
        )
        .unwrap();
        let preset = values("provider/preset", None);
        Library::update(&paths, |library| {
            library.presets.insert("Draft".into(), preset.clone());
            Ok(())
        })
        .unwrap();
        let low = values("provider/same", Some("low"));
        let high = values("provider/same", Some("high"));
        for i in 0..RECENT_LIMIT {
            remember(&paths, values(&format!("provider/model-{i}"), None)).unwrap();
        }
        for choice in [&low, &high, &low] {
            remember(&paths, choice.clone()).unwrap();
        }
        let recent = Library::load(&paths).unwrap();
        assert_eq!(recent.presets["Draft"], preset);
        assert_eq!(recent.recent.len(), RECENT_LIMIT);
        assert_eq!(&recent.recent[..2], &[low, high]);
        assert_eq!(
            recent.recent.last().unwrap(),
            &values("provider/model-2", None)
        );
    }
}
