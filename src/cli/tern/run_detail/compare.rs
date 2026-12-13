use std::sync::{Arc, Mutex};

use chrono::Utc;
use eyre::Result;
use tern_sdk::{
    Event,
    ui::{self, Icon, SelectOption, Tone},
};

use super::{artifact_text, button, layout, local_time, run_status, trigger_name};
use crate::cli::tern::{
    OMP_DEFAULT, format_duration, insights::cost_text, model_name, status_tone,
};
use crate::costs::{CostCache, Spend};
use crate::model::ModelSettings;
use crate::paths::Paths;
use crate::store::{
    Store,
    compare::{Choice, Comparison, Member},
};

const PICK: &str = "compare-with";
const NEWER: &str = "compare-newer";
const OLDER: &str = "compare-older";
const REFRESH: &str = "compare-refresh";
const REUSE_CURRENT: &str = "compare-reuse-current-";
const REUSE_OTHER: &str = "compare-reuse-other-";

pub(super) enum Input {
    Read(Read),
    Reuse(ModelSettings),
}

pub(super) struct Read {
    generation: u64,
    selection: Option<Choice>,
    usage: Arc<Mutex<CostCache>>,
}

pub(super) struct Loaded {
    generation: u64,
    result: Result<Option<Data>, String>,
}

struct Data {
    comparison: Comparison,
    cost: [Option<Spend>; 2],
}

impl Loaded {
    pub(super) fn has_current(&self) -> bool {
        matches!(self.result, Ok(Some(_)))
    }
}

impl Read {
    pub(super) async fn load(self, paths: &Paths, id: &str) -> Loaded {
        let database = paths.database.clone();
        let id = id.to_owned();
        let Self {
            generation,
            selection,
            usage,
        } = self;
        let result = tokio::task::spawn_blocking(move || -> Result<Option<Data>> {
            if !database.try_exists()? {
                return Ok(None);
            }
            let Some(comparison) =
                Store::open_readonly(&database)?.run_comparison(&id, selection, Utc::now())?
            else {
                return Ok(None);
            };
            let transcripts = [
                comparison.current.transcript(),
                comparison.other.as_ref().and_then(Member::transcript),
            ];
            let mut usage = usage
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            usage.retain(|path| transcripts.iter().flatten().any(|wanted| *wanted == path));
            let cost = transcripts.map(|path| usage.read(path?));
            Ok(Some(Data { comparison, cost }))
        })
        .await
        .map_err(eyre::Report::from)
        .and_then(|result| result)
        .map_err(|error| format!("{error:#}"));
        Loaded { result, generation }
    }
}

#[derive(Default)]
pub(super) struct Panel {
    generation: u64,
    // Leave the timeline's usual open/refresh path free of comparison I/O.
    usage: Option<Arc<Mutex<CostCache>>>,
    selection: Option<Choice>,
    loaded: Option<Loaded>,
}

impl Panel {
    fn request(&mut self, selection: Option<Choice>) -> Read {
        self.invalidate();
        self.selection = selection;
        let usage = self.usage.get_or_insert_with(Arc::default);
        Read {
            generation: self.generation,
            selection: self.selection.clone(),
            usage: Arc::clone(usage),
        }
    }

    pub(super) fn open(&mut self) -> Read {
        self.request(self.selection.clone())
    }

    pub(super) fn invalidate(&mut self) {
        self.generation += 1;
    }

    pub(super) fn refresh(&self) -> Read {
        Read {
            generation: self.generation,
            selection: self.selection.clone(),
            usage: Arc::clone(self.usage.as_ref().expect("comparison has been opened")),
        }
    }

    pub(super) fn apply(&mut self, loaded: Loaded) -> bool {
        if loaded.generation != self.generation {
            return false;
        }
        if let Ok(Some(data)) = &loaded.result {
            self.selection.clone_from(&data.comparison.selection);
        }
        self.loaded = Some(loaded);
        true
    }

    pub(super) fn event(&mut self, event: &Event) -> Option<Input> {
        let loaded = self.loaded.as_ref()?;
        let clicked = match event {
            Event::Action(action) if action.act == "click" => action.id.rsplit('.').next(),
            _ => None,
        };
        if clicked == Some(REFRESH) {
            return Some(Input::Read(self.open()));
        }
        let page = &loaded.result.as_ref().ok()?.as_ref()?.comparison;
        let selected = match clicked {
            Some(NEWER) => page.newer.as_ref(),
            Some(OLDER) => page.older.as_ref(),
            Some(key) => {
                let (generation, member) = if let Some(version) = key.strip_prefix(REUSE_CURRENT) {
                    (version, &page.current)
                } else {
                    (key.strip_prefix(REUSE_OTHER)?, page.other.as_ref()?)
                };
                if generation.parse::<u64>().ok()? != loaded.generation {
                    return None;
                }
                return Some(Input::Reuse(member.settings.as_ref()?.values.clone()));
            }
            None => match event {
                Event::Change(change) if change.id.rsplit('.').next() == Some(PICK) => {
                    let id = change.value.as_str()?;
                    page.choices.iter().find(|choice| choice.id == id)
                }
                _ => return None,
            },
        }?;
        let selection = selected.clone();
        Some(Input::Read(self.request(Some(selection))))
    }

    pub(super) fn view(&self, online: bool) -> ui::Col<()> {
        let loaded = self
            .loaded
            .as_ref()
            .expect("selecting Compare loads its comparison");
        let page = ui::col().key("run-compare").gap("md");
        let card = layout::card("Compare runs", Icon::Diff).key("compare-runs");
        let mut controls = layout::toolbar();
        let refresh = button("Refresh comparison", REFRESH, Icon::Repeat);
        let data = match &loaded.result {
            Ok(Some(data)) => data,
            Ok(None) => {
                return page.child(
                    card.child(layout::empty(
                        "This run is no longer available",
                        Icon::History,
                        "The run is missing from local history.",
                    ))
                    .child(refresh),
                );
            }
            Err(message) => {
                return page.child(
                    card.child(layout::empty(
                        "Comparison unavailable",
                        Icon::History,
                        message,
                    ))
                    .child(refresh),
                );
            }
        };
        let pair = &data.comparison;
        if !pair.choices.is_empty() {
            let mut picker = ui::select()
                .key(PICK)
                .label("Compare with")
                .aria("Compare with another run")
                .placeholder("Choose a run")
                .options(
                    pair.choices
                        .iter()
                        .map(|choice| {
                            SelectOption::new(
                                &choice.id,
                                format!(
                                    "{} · {}",
                                    local_time(choice.created_at),
                                    run_status(choice.status)
                                ),
                            )
                            .detail(&choice.id)
                        })
                        .collect::<Vec<_>>(),
                );
            if let Some(member) = &pair.other {
                picker = picker.value(&member.run.id);
            }
            controls = controls.child(picker);
        }
        if pair.newer.is_some() {
            controls = controls.child(button("Newer runs", NEWER, Icon::ArrowUp));
        }
        if pair.older.is_some() {
            controls = controls.child(button("Older runs", OLDER, Icon::ArrowDown));
        }
        let mut card = card.child(controls.child(refresh));
        if pair.other.is_none() {
            card = card.child(if pair.selection.is_some() {
                let hint = if pair.choices.is_empty() {
                    "No other run is available for this task."
                } else {
                    "Choose another run to compare."
                };
                layout::empty("Selected run is no longer available", Icon::History, hint)
            } else {
                layout::empty(
                    "No other runs for this task",
                    Icon::History,
                    "Other runs appear here once recorded.",
                )
            });
        }
        let mut members = ui::row()
            .gap("md")
            .align("start")
            .wrap(true)
            .child(member_card(
                &pair.current,
                true,
                data.cost[0],
                loaded.generation,
                online,
            ));
        if let Some(other) = &pair.other {
            members = members.child(member_card(
                other,
                false,
                data.cost[1],
                loaded.generation,
                online,
            ));
        }
        page.child(card).child(members)
    }
}

fn cost_label(cost: Option<Spend>, live: bool) -> String {
    let Some(spend) = cost else {
        return "Unknown".into();
    };
    if spend.requests == 0 {
        return "No usage recorded".into();
    }
    let mut label = cost_text(&spend);
    if spend.unpriced != 0 && spend.cost > 0.0 {
        label.push_str(" (partial)");
    }
    if live && spend.cost > 0.0 {
        label.push_str(" so far");
    }
    label
}

fn member_card(
    member: &Member,
    current: bool,
    spend: Option<Spend>,
    generation: u64,
    online: bool,
) -> ui::Card<()> {
    let run = &member.run;
    let (title, key, reuse, reuse_label) = if current {
        (
            "This run",
            "compare-current",
            REUSE_CURRENT,
            "Reuse current settings",
        )
    } else {
        (
            "Comparison run",
            "compare-other",
            REUSE_OTHER,
            "Reuse comparison settings",
        )
    };
    let not_blank = |text: &&str| !text.trim().is_empty();
    let (model, effort, source) = match &member.settings {
        Some(settings) => {
            let model = model_name(settings.values.model.as_deref());
            let source = if settings.queued {
                "Queued one-off request"
            } else {
                "Launch request"
            };
            (
                model,
                settings.values.thinking.as_deref().unwrap_or(OMP_DEFAULT),
                source,
            )
        }
        None => ("Unknown", "Unknown", "Not recorded"),
    };
    let elapsed = member
        .elapsed_secs
        .map_or_else(|| "Not recorded".into(), format_duration);
    let outcome = member.outcome_reason.as_deref().filter(not_blank);
    let mut facts = ui::kv()
        .item("Recorded", local_time(run.created_at))
        .item("Requested model", model)
        .item("Requested effort", effort)
        .item("Settings source", source)
        .item("Elapsed execution", elapsed)
        .item("Cost", cost_label(spend, run.finished_at.is_none()))
        .item("Trigger", trigger_name(member.trigger))
        .item(
            "Trigger reason",
            member
                .trigger_reason
                .as_deref()
                .filter(not_blank)
                .unwrap_or("Not recorded"),
        );
    if let Some(reason) = outcome {
        facts = facts.item("Outcome reason", reason);
    }
    facts = facts
        .item(
            "Base SHA",
            member
                .base_sha
                .as_deref()
                .filter(not_blank)
                .unwrap_or("Unknown"),
        )
        .item(
            "Summary",
            run.summary
                .as_deref()
                .filter(not_blank)
                .unwrap_or("Not recorded"),
        );
    let mut card = layout::card(title, Icon::Activity)
        .key(key)
        .meta(&run.id)
        .grow(1.)
        .min(ui::Bound::w(ui::Extent::Ch(32.)))
        .end(ui::badge(run_status(run.status)).tone(status_tone(run.status)))
        .child(facts)
        .child(ui::text("Artifacts / PRs").tone(Tone::Muted));
    let mut artifacts = run
        .artifacts
        .iter()
        .map(String::as_str)
        .filter(not_blank)
        .peekable();
    if artifacts.peek().is_none() {
        card = card.child(ui::text("None recorded").tone(Tone::Muted));
    } else {
        card = card.children(artifacts.map(|artifact| ui::text(artifact_text(artifact))));
    }
    if member.settings.is_some() {
        let reuse = ui::button(reuse_label)
            .key(format!("{reuse}{generation}"))
            .icon(Icon::Play)
            .title("Prefill a one-off run with this model and effort for review; no task settings are changed.")
            .on_click(());
        card = card.child(if online {
            reuse
        } else {
            reuse.disabled("Start the daemon to reuse these settings.")
        });
    }
    card
}
