mod comparison;
mod periodic;

use std::{
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
};

use serde_json::Value;
use tern_sdk::{
    Event, Input, View,
    ui::{self, Icon, Tone},
};
use tokio::runtime::Handle;

use self::{comparison::Compare, periodic::Period};
use super::super::{format_duration, format_usd, layout, local_time_tz, timestamp};
use crate::paths::Paths;

type Outcome<T> = Result<T, String>;

trait Request: Send + 'static {
    type Snapshot: Send + 'static;

    fn load(self, paths: &Paths, runtime: &Handle) -> Outcome<Self::Snapshot>;
}

struct Work<T> {
    response: Receiver<Outcome<T>>,
    superseded: bool,
}

/// One job per view, with at most the latest submission queued behind an obsolete job.
struct Cache<R: Request> {
    ready: Option<Outcome<R::Snapshot>>,
    running: Option<Work<R::Snapshot>>,
    queued: Option<(Paths, R)>,
}

impl<R: Request> Default for Cache<R> {
    fn default() -> Self {
        Self {
            ready: None,
            running: None,
            queued: None,
        }
    }
}

impl<R: Request> Cache<R> {
    fn loading(&self) -> bool {
        self.queued.is_some() || self.running.as_ref().is_some_and(|work| !work.superseded)
    }

    fn invalidate(&mut self) {
        self.ready = None;
        self.queued = None;
        if let Some(work) = &mut self.running {
            work.superseded = true;
        }
    }

    fn request(&mut self, paths: &Paths, request: R) {
        if self.loading() {
            return;
        }
        self.ready = None;
        let job = (paths.clone(), request);
        if self.running.is_some() {
            self.queued = Some(job);
        } else {
            self.start(job);
        }
    }

    fn start(&mut self, (paths, request): (Paths, R)) {
        let (send, response) = mpsc::channel();
        let runtime = Handle::current();
        // Report calculation includes synchronous store and transcript reads. A detached
        // worker also lets the dashboard quit without waiting for a slow report or RPC.
        match thread::Builder::new()
            .name("reveil-insights".into())
            .spawn(move || {
                let _ = send.send(request.load(&paths, &runtime));
            }) {
            Ok(_) => {
                self.running = Some(Work {
                    response,
                    superseded: false,
                });
            }
            Err(error) => {
                self.ready = Some(Err(format!("Could not start background job: {error}")))
            }
        }
    }

    fn poll(&mut self) -> bool {
        let Some(work) = &self.running else {
            return false;
        };
        let result = match work.response.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => Err("Background job ended unexpectedly.".into()),
        };
        if !work.superseded {
            self.ready = Some(result);
        }
        self.running = None;
        if let Some(job) = self.queued.take() {
            self.start(job);
        }
        true
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Pane {
    #[default]
    Analytics,
    Daily,
    Weekly,
    Compare,
}

const PANES: [(Pane, &str, &str, &str); 4] = [
    (Pane::Analytics, "analytics", "Analytics", "1"),
    (Pane::Daily, "daily", "Daily", "2"),
    (Pane::Weekly, "weekly", "Weekly", "3"),
    (Pane::Compare, "compare", "Compare", "4"),
];

const REPORT_VIEWS: &str = "report-views";
const MARKDOWN: &str = "main.body.report-summary.report-markdown";

#[derive(Default)]
pub(super) struct Reports {
    pane: Pane,
    daily: Cache<Period>,
    weekly: Cache<Period>,
    compare: Compare,
    markdown: bool,
    pending_copy: Option<String>,
}

impl Reports {
    pub(super) fn take_clipboard(&mut self) -> Option<String> {
        self.pending_copy.take()
    }

    pub(super) fn analytics(&self) -> bool {
        self.pane == Pane::Analytics
    }

    pub(super) fn show_analytics(&mut self, paths: &Paths) {
        self.select(Pane::Analytics, paths);
    }

    pub(super) fn toolbar(&self) -> ui::Row<()> {
        layout::modes(
            REPORT_VIEWS,
            "Report views",
            PANES[self.pane as usize].1,
            PANES.map(|(_, id, label, _)| (id, label)),
        )
    }

    pub(super) fn view(&self, header: ui::Col<()>) -> View {
        let page = ui::col().gap("md");
        let page = match self.pane {
            Pane::Analytics => page,
            Pane::Daily => Period::Daily.view(page, &self.daily, self.markdown),
            Pane::Weekly => Period::Weekly.view(page, &self.weekly, self.markdown),
            Pane::Compare => self.compare.view(page),
        };
        layout::screen(header, page)
    }

    fn select(&mut self, pane: Pane, paths: &Paths) {
        if pane == self.pane {
            return;
        }
        self.pane = pane;
        self.markdown = false;
        self.compare
            .focus_path(pane == Pane::Compare && self.compare.path_empty());
        match pane {
            Pane::Daily if self.daily.ready.is_none() => self.daily.request(paths, Period::Daily),
            Pane::Weekly if self.weekly.ready.is_none() => {
                self.weekly.request(paths, Period::Weekly)
            }
            _ => (),
        }
    }

    pub(super) fn handle(&mut self, paths: &Paths, input: &Input<()>) -> bool {
        let event = match input {
            Input::Event(event) | Input::Msg(_, event) => Some(event),
            _ => None,
        };
        let pane = match (input, event) {
            (Input::Key(key), _) if self.focus().is_none() => {
                PANES.iter().find(|(_, _, _, chord)| key.is(chord))
            }
            (_, Some(Event::Select(select)))
                if select.id.rsplit('.').next() == Some(REPORT_VIEWS) =>
            {
                PANES.iter().find(|(_, id, _, _)| select.item == *id)
            }
            _ => None,
        };
        if let Some((pane, ..)) = pane {
            self.select(*pane, paths);
            return true;
        }
        let cache = match self.pane {
            Pane::Daily => &self.daily,
            Pane::Weekly => &self.weekly,
            Pane::Compare => return self.compare.handle(paths, input, event),
            Pane::Analytics => return false,
        };
        let Some(Event::Action(action)) = event else {
            return false;
        };
        if action.act != "click" {
            return false;
        }
        match action.id.as_str() {
            MARKDOWN => self.markdown = !self.markdown,
            id if id.ends_with(".report-copy-markdown") => {
                if let Some(Ok(snapshot)) = &cache.ready {
                    self.pending_copy = Some(snapshot.markdown().to_owned());
                }
            }
            _ => return false,
        }
        true
    }

    pub(super) fn refresh(&mut self, paths: &Paths) {
        match self.pane {
            Pane::Daily => self.daily.request(paths, Period::Daily),
            Pane::Weekly => self.weekly.request(paths, Period::Weekly),
            Pane::Compare => self.compare.refresh(paths),
            Pane::Analytics => (),
        }
    }

    pub(super) fn poll(&mut self) -> bool {
        // Always drain all three jobs, even when a different view is showing.
        self.daily.poll() | self.weekly.poll() | self.compare.poll()
    }

    pub(super) fn busy(&self) -> bool {
        self.daily.running.is_some() || self.weekly.running.is_some() || self.compare.busy()
    }

    pub(super) fn focus(&self) -> Option<&'static str> {
        if self.pane == Pane::Compare {
            self.compare.focus()
        } else {
            None
        }
    }
}

fn summary() -> ui::Card<()> {
    layout::card("Summary", Icon::Chart).key("summary")
}

fn heading(icon: Icon, text: impl Into<ui::Text>) -> ui::Row<()> {
    layout::toolbar()
        .child(ui::icon(icon))
        .child(ui::text(text))
}

fn section(key: &str, icon: Icon, label: impl Into<ui::Text>) -> ui::Section<()> {
    ui::section().key(key).head(heading(icon, label))
}

fn muted(text: impl Into<ui::Text>) -> ui::TextNode<()> {
    ui::text(text).tone(Tone::Muted)
}

fn warning(text: impl Into<ui::Text>) -> ui::Row<()> {
    heading(Icon::Warn, text).tone(Tone::Warning)
}

fn unavailable(title: &str, message: &str, hint: &str) -> ui::Empty<()> {
    layout::empty(title, Icon::Warn, &format!("{message} · {hint}")).tone(Tone::Error)
}

fn loading(label: &str) -> ui::Spinner<()> {
    ui::spinner().label(label)
}

fn task_button(id: &str) -> ui::Button<()> {
    ui::button(id)
        .key(format!("jump-task-{id}"))
        .icon(Icon::ListChecks)
        .on_click(())
}

fn run_button(id: &str) -> ui::Button<()> {
    ui::button(id)
        .key(format!("jump-run-{id}"))
        .icon(Icon::Activity)
        .on_click(())
}

fn link(text: &str) -> ui::TextNode<()> {
    let span = ui::span(text);
    let span = if text.split_once("://").is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
    }) {
        span.href(text)
    } else {
        span
    };
    ui::text(span)
}

const UNKNOWN: &str = "Unknown";

fn time(value: &Value) -> String {
    timestamp(value).map_or_else(|| UNKNOWN.into(), local_time_tz)
}

fn window(value: &Value, since: &str, until: &str) -> String {
    format!("{} → {}", time(&value[since]), time(&value[until]))
}

fn count(value: &Value) -> u64 {
    value.as_u64().unwrap_or_default()
}

fn dollars(value: f64) -> String {
    format_usd(value)
}

fn duration(secs: f64) -> String {
    format_duration(secs.round() as u64)
}

fn duration_value(value: &Value) -> String {
    value.as_f64().map_or_else(|| UNKNOWN.into(), duration)
}

fn cost(value: &Value, partial: bool) -> String {
    value.as_f64().map_or_else(
        || UNKNOWN.into(),
        |value| {
            let amount = dollars(value);
            if partial {
                format!("≥ {amount}")
            } else {
                amount
            }
        },
    )
}

fn strings(value: &Value) -> impl Iterator<Item = &str> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

fn labeled_ids(label: &str, ids: &Value) -> Option<String> {
    let mut ids = strings(ids);
    let first = ids.next()?;
    let mut line = format!("{label}: {first}");
    for id in ids {
        line.push_str(", ");
        line.push_str(id);
    }
    Some(line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tern_sdk::{Key, wire::Select};

    #[test]
    fn report_run_links_do_not_use_the_start_action_icon() {
        let button: tern_sdk::Node<()> = run_button("build-1").into();
        assert_eq!(button.props()["icon"], "activity");
    }

    #[test]
    fn a_report_shortcut_does_not_interrupt_candidate_path_editing() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(
            Some(dir.path().join("config.toml")),
            Some(dir.path().into()),
        )
        .unwrap();
        let mut reports = Reports::default();
        let compare = Input::Event(Event::Select(Select {
            id: "main.views.report-views".into(),
            item: "compare".into(),
            ..Select::default()
        }));
        let analytics = || {
            Input::Key(Key {
                text: Some("1".into()),
                ..Key::named("1")
            })
        };

        assert!(reports.handle(&paths, &compare));
        assert!(reports.handle(&paths, &analytics()));
        assert!(reports.focus().is_some());
        assert!(!reports.analytics());

        assert!(reports.handle(&paths, &Input::Key(Key::named("escape"))));
        assert!(reports.handle(&paths, &analytics()));
        assert!(reports.analytics());
    }
}
