mod view;

use std::path::PathBuf;

use serde_json::Value;
use tern_sdk::{
    Event, Input,
    ui::{self, Icon, SelectOption},
};
use tokio::runtime::Handle;

use super::{Cache, Outcome, Request, loading, muted, summary, unavailable};
use crate::{
    cli::{
        preview,
        tern::{filters::LineInput, layout, upcoming},
    },
    paths::Paths,
};

const PATH: &str = "main.body.report-compare.candidate.path";
const HORIZON: &str = "main.body.report-compare.comparison-controls.horizon";
const SUBMIT: &str = "main.body.report-compare.comparison-controls.compare-submit";

const HORIZONS: [(&str, &str); 4] = [
    ("24h", "Next 24 hours"),
    ("3d", "Next 3 days"),
    ("7d", "Next 7 days"),
    ("30d", "Next 30 days"),
];

struct Comparison {
    candidate: PathBuf,
    horizon: &'static str,
}

struct Snapshot {
    simulation: Outcome<Value>,
    diff: Outcome<Value>,
}

impl Request for Comparison {
    type Snapshot = Snapshot;

    fn load(self, paths: &Paths, _: &Handle) -> Outcome<Snapshot> {
        let simulation = upcoming::simulate(paths, &self.candidate, self.horizon)
            .map_err(|error| format!("{error:#}"));
        let diff = preview::diff(paths, &self.candidate).map_err(|error| format!("{error:#}"));
        // Keep whichever analysis succeeded; the config diff can remain useful
        // even when the store or simulation cannot provide a forecast.
        Ok(Snapshot { simulation, diff })
    }
}

pub(super) struct Compare {
    path: LineInput,
    focused: bool,
    horizon: &'static str,
    cache: Cache<Comparison>,
}

impl Default for Compare {
    fn default() -> Self {
        Self {
            path: LineInput::default(),
            focused: false,
            horizon: "7d",
            cache: Cache::default(),
        }
    }
}

impl Compare {
    fn path_empty(&self) -> bool {
        self.path.text().is_empty()
    }

    pub(super) fn focus_path(&mut self, focused: bool) {
        self.focused = focused;
    }

    pub(super) fn focus(&self) -> Option<&'static str> {
        self.focused.then_some(PATH)
    }

    pub(super) fn poll(&mut self) -> bool {
        self.cache.poll()
    }

    pub(super) fn busy(&self) -> bool {
        self.cache.running.is_some()
    }

    pub(super) fn refresh(&mut self, paths: &Paths) {
        if !self.path_empty() && !self.cache.loading() {
            self.focused = false;
            self.cache.request(
                paths,
                Comparison {
                    candidate: PathBuf::from(self.path.text()),
                    horizon: self.horizon,
                },
            );
        }
    }

    pub(super) fn handle(
        &mut self,
        paths: &Paths,
        input: &Input<()>,
        event: Option<&Event>,
    ) -> bool {
        let changed = match (input, event) {
            (_, Some(Event::Focus(focus))) if focus.id == PATH => {
                self.focused = true;
                return true;
            }
            (_, Some(Event::Edit(edit))) if edit.id == PATH => self.path.edit(edit),
            (_, Some(Event::Action(action))) if action.id == PATH && action.act == "clear" => {
                self.focused = true;
                self.path.clear()
            }
            (_, Some(Event::Action(action))) if action.id == SUBMIT && action.act == "click" => {
                self.refresh(paths);
                return true;
            }
            (_, Some(Event::Change(change))) if change.id == HORIZON => {
                let Some(&(horizon, _)) = HORIZONS
                    .iter()
                    .find(|(horizon, _)| change.value.as_str() == Some(*horizon))
                else {
                    return true;
                };
                self.focused = false;
                if self.horizon != horizon {
                    self.horizon = horizon;
                    self.cache.invalidate();
                    self.refresh(paths);
                }
                return true;
            }
            (Input::Key(key), _) if !self.focused && key.is("/") => {
                self.focused = true;
                return true;
            }
            (Input::Key(key), _) if key.is("enter") => {
                if self.path_empty() {
                    self.focused = true;
                } else {
                    self.refresh(paths);
                }
                return true;
            }
            (Input::Key(key), _) if self.focused => {
                if key.is("escape") {
                    self.focused = false;
                    return true;
                }
                if key.is("tab") || key.is("shift+tab") {
                    self.focused = false;
                    return false;
                }
                if key.is("ctrl+c") {
                    return false;
                }
                self.path.key(key)
            }
            _ => return false,
        };
        if changed {
            self.cache.invalidate();
        }
        true
    }

    pub(super) fn view(&self, page: ui::Col<()>) -> ui::Col<()> {
        let busy = self.cache.loading();
        let path_empty = self.path_empty();
        let compare = ui::button("Run comparison")
            .key("compare-submit")
            .icon(Icon::Diff)
            .variant("primary")
            .keys(["enter"])
            .busy(busy)
            .on_click(());
        let compare = if path_empty {
            compare.disabled("Enter a candidate config path first.")
        } else {
            compare
        };
        let input = ui::input()
            .key("path")
            .aria("Candidate config path")
            .icon(Icon::Gear)
            .placeholder("/path/to/config.toml")
            .keys(["/"])
            .title("Absolute, ~/…, or relative to the working directory.")
            .text(self.path.text())
            .cursor(self.path.caret())
            .clear(true)
            .mono(true)
            .on_focus(());
        let page = page
            .child(
                layout::toolbar()
                    .key("report-compare")
                    .align("end")
                    .child(
                        ui::field("Candidate config path")
                            .key("candidate")
                            .grow(1.)
                            .min(ui::Bound::w(ui::Extent::Ch(28.)))
                            .child(input),
                    )
                    .child(
                        layout::toolbar()
                            .key("comparison-controls")
                            .child(
                                ui::select()
                                    .key("horizon")
                                    .label("Horizon")
                                    .value(self.horizon)
                                    .options(
                                        HORIZONS
                                            .map(|(value, label)| SelectOption::new(value, label)),
                                    ),
                            )
                            .child(compare),
                    ),
            )
            .child(muted(match (self.focused, path_empty) {
                (true, true) => "Read-only preview · Esc to stop editing",
                (true, false) => "Read-only preview · Enter to compare · Esc to stop editing",
                (false, true) => "Read-only preview",
                (false, false) => {
                    "Read-only preview · / to edit the candidate path · Enter to compare"
                }
            }));
        match &self.cache.ready {
            Some(Ok(snapshot)) => view::comparison(page, snapshot),
            Some(Err(message)) => page.child(summary().child(unavailable(
                "Comparison unavailable",
                message,
                "Select Run comparison to try again.",
            ))),
            None if busy => page.child(summary().child(loading("Comparing configurations…"))),
            None => {
                let (title, hint) = if path_empty {
                    (
                        "No candidate selected",
                        "Press / or Enter to enter a TOML path (absolute, ~/..., or relative to the working directory).",
                    )
                } else {
                    (
                        "Ready to compare",
                        "Select Run comparison, or change the horizon to start.",
                    )
                };
                page.child(summary().child(layout::empty(title, Icon::Diff, hint)))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::tern::{
        dashboard::reports::{Pane, Reports, Work},
        timestamp,
    };
    use serde_json::json;
    use std::{sync::mpsc, time::Duration};
    use tern_sdk::{
        Key, View,
        reconcile::Doc,
        wire::{Change, Edit, Focus},
    };

    fn paths(dir: &std::path::Path) -> Paths {
        Paths::new(Some(dir.join("config.toml")), Some(dir.into())).unwrap()
    }

    #[test]
    fn compare_only_captures_report_shortcuts_when_editing_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let compare = Input::Key(Key::named("4"));
        let analytics = Input::Key(Key {
            text: Some("1".into()),
            ..Key::named("1")
        });
        let escape = Input::Key(Key::named("escape"));
        let focus_events = [
            Input::Key(Key::named("/")),
            Input::Key(Key::named("enter")),
            Input::Event(Event::Focus(Focus {
                id: PATH.into(),
                ..Focus::default()
            })),
        ];

        for focus in focus_events {
            let mut reports = Reports::default();

            assert!(reports.handle(&paths, &compare));
            assert!(reports.pane == Pane::Compare);
            assert_eq!(reports.focus(), None);
            assert!(reports.handle(&paths, &analytics));
            assert!(reports.analytics());
            assert!(reports.compare.path_empty());

            assert!(reports.handle(&paths, &compare));
            assert!(reports.handle(&paths, &focus));
            assert_eq!(reports.focus(), Some(PATH));
            assert!(reports.handle(&paths, &analytics));
            assert!(reports.pane == Pane::Compare);
            assert_eq!(reports.compare.path.text(), "1");

            assert!(reports.handle(&paths, &escape));
            assert_eq!(reports.focus(), None);
            assert!(reports.handle(&paths, &analytics));
            assert!(reports.analytics());
        }
    }

    fn config(enabled: bool) -> String {
        format!(
            r#"
[tasks."batch.daily"]
repo = "/tmp"
base_branch = "main"
timezone = "UTC"
enabled = {enabled}
prompt = "Check"
dtstart = "2026-01-01T09:00:00"
rrule = "FREQ=DAILY"
"#
        )
    }

    #[tokio::test]
    async fn disabling_a_dotted_task_shows_both_its_schedule_and_effective_change() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let candidate = dir.path().join("candidate config.toml");
        std::fs::write(&paths.config, config(true)).unwrap();
        std::fs::write(&candidate, config(false)).unwrap();
        let snapshot = Comparison {
            candidate,
            horizon: "7d",
        }
        .load(&paths, &Handle::current())
        .unwrap();
        assert_eq!(
            snapshot.simulation.as_ref().unwrap()["delta"]["occurrences"],
            -7
        );
        let text = View::new()
            .main(view::comparison(ui::col(), &snapshot))
            .plain(200);
        assert!(text.contains("Candidate: Disabled"));
        assert!(text.contains("batch.daily"));
        assert!(text.contains("No launch or duration estimate: batch.daily"));
    }

    #[test]
    fn a_native_path_edit_retires_the_inflight_comparison() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let mut compare = Compare::default();
        compare.path.edit(&Edit {
            text: "𠮷/old.toml".into(),
            cursor: 11,
            ..Edit::default()
        });
        let (send, response) = mpsc::channel();
        compare.cache.running = Some(Work {
            response,
            superseded: false,
        });
        let event = Event::Edit(Edit {
            id: PATH.into(),
            len: 11,
            from: 3,
            to: 6,
            cursor: 6,
            text: "new".into(),
            ..Edit::default()
        });
        let input = Input::Event(event.clone());
        assert!(compare.handle(&paths, &input, Some(&event)));
        send.send(Ok(Snapshot {
            simulation: Err("stale simulation".into()),
            diff: Ok(json!({"after": "stale candidate"})),
        }))
        .ok()
        .unwrap();
        assert!(compare.poll());
        let text = View::new().main(compare.view(ui::col())).plain(160);
        assert!(text.contains("𠮷/new.toml"));
        assert!(!text.contains("stale"));
    }

    #[tokio::test]
    async fn a_horizon_change_automatically_replaces_the_previous_window() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let candidate = dir.path().join("candidate.toml");
        std::fs::write(&paths.config, config(true)).unwrap();
        std::fs::write(&candidate, config(false)).unwrap();
        let candidate = candidate.into_os_string().into_string().unwrap();
        let mut compare = Compare::default();
        compare.path.edit(&Edit {
            cursor: candidate.encode_utf16().count(),
            text: candidate,
            ..Edit::default()
        });
        compare.cache.ready = Some(Ok(Snapshot {
            simulation: Err("old window".into()),
            diff: Err("old window".into()),
        }));
        let event = Event::Change(Change {
            id: HORIZON.into(),
            value: json!("24h"),
            ..Change::default()
        });
        assert!(compare.handle(&paths, &Input::Event(event.clone()), Some(&event)));
        let doc = Doc::from_view(layout::screen(ui::col(), compare.view(ui::col()))).unwrap();
        let form = doc.regions()[0]
            .as_ref()
            .unwrap()
            .children()
            .iter()
            .find(|child| child.id() == "main.body")
            .unwrap()
            .children()
            .iter()
            .find(|child| child.id() == "main.body.report-compare")
            .unwrap();
        assert!(form.children().iter().any(|child| {
            child
                .children()
                .iter()
                .any(|field| field.id() == HORIZON && field.props()["value"] == "24h")
        }));
        let text = View::new().main(compare.view(ui::col())).plain(160);
        assert!(text.contains("Comparing configurations…"));
        assert!(!text.contains("old window"));

        let job = compare.cache.running.unwrap();
        let snapshot = job
            .response
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        let simulation = snapshot.simulation.unwrap();
        let now = timestamp(&simulation["now"]).unwrap();
        let until = timestamp(&simulation["until"]).unwrap();
        assert_eq!((until - now).num_hours(), 24);
    }
}
