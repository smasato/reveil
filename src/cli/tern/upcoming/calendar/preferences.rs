use super::{Calendar, Effect, Paths, facets::Facets, layout::Zoom};
use crate::cli::tern::{facets::Repositories, layout, save_state};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::{fs, os::unix::fs::DirBuilderExt, path::Path};
use tern_sdk::ui::{self, SelectOption, Tone};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Period {
    #[default]
    Week,
    Three,
    Day,
}

impl Period {
    pub fn key(self) -> &'static str {
        match self {
            Self::Week => "week",
            Self::Three => "three",
            Self::Day => "day",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Hours {
    #[default]
    All,
    Work,
    Custom,
}

/// What the colour of an entry stands for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Colour {
    #[default]
    Repo,
    Status,
    Worker,
}

impl Colour {
    pub const ALL: [Self; 3] = [Self::Repo, Self::Status, Self::Worker];

    pub fn key(self) -> &'static str {
        match self {
            Self::Repo => "repo",
            Self::Status => "status",
            Self::Worker => "worker",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Repo => "Repository",
            Self::Status => "Status",
            Self::Worker => "Machine",
        }
    }
}

/// Views saved before `Worker` hold `by_status`, a boolean.
fn colour<'de, D: Deserializer<'de>>(value: D) -> Result<Colour, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Saved {
        ByStatus(bool),
        Colour(Colour),
    }
    Ok(match Saved::deserialize(value)? {
        Saved::ByStatus(true) => Colour::Status,
        Saved::ByStatus(false) => Colour::Repo,
        Saved::Colour(colour) => colour,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Window {
    pub from: u32,
    pub until: u32,
}

impl Default for Window {
    fn default() -> Self {
        Self {
            from: 9 * 60,
            until: 18 * 60,
        }
    }
}

impl Window {
    fn valid(self) -> bool {
        self.from < self.until && self.until <= 1440
    }

    pub fn minutes(self) -> u32 {
        self.until - self.from
    }

    fn edit(&mut self, key: &str, value: u32) -> bool {
        match key {
            "cal-from-hour" if value < 24 => self.from = value * 60 + self.from % 60,
            "cal-from-minute" if value < 60 => self.from = self.from / 60 * 60 + value,
            "cal-until-hour" if value <= 24 => {
                self.until = (value * 60 + self.until % 60).min(1440)
            }
            "cal-until-minute" if value < 60 && self.until < 1440 => {
                self.until = self.until / 60 * 60 + value
            }
            _ => return false,
        }
        true
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Preferences {
    pub period: Period,
    pub zooms: [Zoom; 3],
    pub facets: Facets,
    #[serde(alias = "by_status", deserialize_with = "colour")]
    pub colour: Colour,
    pub hours: Hours,
    pub custom: Window,
}

impl Preferences {
    pub fn window(&self) -> Window {
        match self.hours {
            Hours::All => Window {
                from: 0,
                until: 1440,
            },
            Hours::Work => Window::default(),
            Hours::Custom => self.custom,
        }
    }

    fn load(path: &Path) -> Self {
        fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Self>(&bytes).ok())
            .filter(|p| p.custom.valid())
            .unwrap_or_default()
    }

    fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent()
            && !dir.exists()
        {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
        }
        save_state(path, &serde_json::to_vec(self)?)
    }
}

impl Calendar {
    pub(in crate::cli::tern) fn view_settings(&self) -> Value {
        serde_json::to_value(&self.prefs).expect("calendar preferences are serializable")
    }

    pub(in crate::cli::tern) fn apply_view_settings(&mut self, value: &Value) -> eyre::Result<()> {
        eyre::ensure!(value.is_object(), "Expected calendar preferences");
        let prefs = Preferences::deserialize(value)?;
        eyre::ensure!(prefs.custom.valid(), "Invalid calendar hours");
        self.prefs = prefs;
        self.prefs_overridden = self.settings_path.is_none();
        self.save_preferences();
        self.invalid_window = None;
        self.agenda = None;
        self.three_start = None;
        self.pinned_minute = None;
        self.filters.selected.clear();
        self.days = Default::default();
        self.recenter = true;
        Ok(())
    }

    pub(super) fn load_preferences(&mut self, paths: &Paths) {
        if self.settings_path.is_none() {
            let path = paths.state_dir.join("calendar.json");
            let pending = std::mem::take(&mut self.prefs_overridden);
            if !pending {
                self.prefs = Preferences::load(&path);
            }
            self.settings_path = Some(path);
            if pending {
                self.save_preferences();
            }
        }
    }

    pub(super) fn save_preferences(&mut self) {
        if let Some(path) = &self.settings_path {
            self.save_error = self
                .prefs
                .save(path)
                .err()
                .map(|e| format!("Calendar settings not saved: {e}"));
        }
    }

    pub(super) fn change_hours(&mut self, key: &str, value: &str) -> Effect {
        if key == "cal-hours" {
            let hours = match value {
                "all" => Hours::All,
                "work" => Hours::Work,
                "custom" => Hours::Custom,
                _ => return Effect::None,
            };
            if self.prefs.hours == hours && self.invalid_window.is_none() {
                return Effect::None;
            }
            self.prefs.hours = hours;
        } else {
            if self.prefs.hours != Hours::Custom {
                return Effect::None;
            }
            let mut window = self.invalid_window.unwrap_or(self.prefs.custom);
            if !value.parse().is_ok_and(|number| window.edit(key, number)) {
                return Effect::None;
            }
            if !window.valid() {
                self.invalid_window = Some(window);
                return Effect::Redraw;
            }
            self.prefs.custom = window;
        }
        self.invalid_window = None;
        self.pinned_minute = None;
        self.reset_agenda();
        self.recenter = true;
        self.save_preferences();
        Effect::Reload
    }

    pub(super) fn chips(&self, repos: &Repositories<'_>) -> Vec<ui::Button<()>> {
        let mut chips = self.prefs.facets.chips(repos);
        if self.prefs.hours != Hours::All {
            let Window { from, until } = self.prefs.window();
            let hours = format!(
                "Hours: {:02}:{:02}–{:02}:{:02}",
                from / 60,
                from % 60,
                until / 60,
                until % 60
            );
            chips.push(layout::chip("cal-chip-hours", &hours));
        }
        chips
    }

    pub(super) fn options(&self, row: ui::Row<()>) -> ui::Row<()> {
        let hours = match self.prefs.hours {
            Hours::All => "all",
            Hours::Work => "work",
            Hours::Custom => "custom",
        };
        let mut row = row.child(
            ui::select()
                .key("cal-hours")
                .aria("Local time range")
                .size(ui::Size::Sm)
                .value(hours)
                .options(vec![
                    SelectOption::new("all", "All day"),
                    SelectOption::new("work", "Working hours · 09:00–18:00"),
                    SelectOption::new("custom", "Custom hours"),
                ]),
        );
        if self.prefs.hours == Hours::Custom {
            let window = self.invalid_window.unwrap_or(self.prefs.custom);
            row = row.child(
                layout::toolbar()
                    .gap("xs")
                    .child(layout::clock(
                        "cal-from-hour",
                        "Start hour",
                        Some(window.from / 60),
                        24,
                    ))
                    .child(ui::text(":"))
                    .child(layout::clock(
                        "cal-from-minute",
                        "Start minute",
                        Some(window.from % 60),
                        60,
                    ))
                    .child(ui::text("–"))
                    .child(layout::clock(
                        "cal-until-hour",
                        "End hour",
                        Some(window.until / 60),
                        25,
                    ))
                    .child(ui::text(":"))
                    .child(layout::clock(
                        "cal-until-minute",
                        "End minute",
                        Some(window.until % 60),
                        if window.until == 1440 { 1 } else { 60 },
                    )),
            );
            if self.invalid_window.is_some() {
                row = row.child(ui::text("End must be after start").tone(Tone::Error));
            }
        }
        if self.agenda.is_none() {
            row = row.child(
                ui::select()
                    .key("cal-colour")
                    .label("Color")
                    .size(ui::Size::Sm)
                    .value(self.prefs.colour.key())
                    .options(
                        Colour::ALL
                            .into_iter()
                            .filter(|&colour| {
                                colour != Colour::Worker
                                    || self.multi()
                                    || self.prefs.colour == colour
                            })
                            .map(|colour| SelectOption::new(colour.key(), colour.label()))
                            .collect::<Vec<_>>(),
                    ),
            );
        }
        row
    }
}
