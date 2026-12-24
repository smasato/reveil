use super::{Entry, Filters, Kind, NO_WORKER, Source};
use crate::cli::tern::{
    facets::{Repositories, Status, StatusCounts, StatusFilter, StatusScope},
    layout,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};
use tern_sdk::{
    Event,
    ui::{self, SelectOption},
};

const REPO: &str = "cal-repo";
const REPO_CHIP: &str = "cal-chip-repo";
const WORKER: &str = "cal-worker";
const WORKER_CHIP: &str = "cal-chip-worker";
/// Picks the runs without a recorded machine. Not a valid `worker_id`.
const UNRECORDED: &str = "-";

fn worker_name(pick: &str) -> &str {
    if pick == UNRECORDED { NO_WORKER } else { pick }
}

fn status(kind: &Kind) -> Status {
    match *kind {
        Kind::Plan { .. } => Status::Scheduled,
        Kind::Run { status, .. } => Status::Run(status),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Facets {
    status: StatusFilter,
    repo: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    worker: Option<String>,
}

impl Facets {
    fn matches_repo(&self, path: &Path) -> bool {
        self.repo.as_deref().is_none_or(|repo| repo == path)
    }

    fn matches_worker(&self, worker: Option<&str>) -> bool {
        self.worker
            .as_deref()
            .is_none_or(|pick| pick == worker.unwrap_or(UNRECORDED))
    }

    pub(super) fn matches(&self, source: &Source) -> bool {
        self.matches_repo(&source.repo)
            && self.matches_worker(source.worker.as_deref())
            && self.status.matches(
                status(&source.kind),
                matches!(source.kind, Kind::Run { running: true, .. }),
            )
    }

    pub(super) fn active(&self) -> bool {
        self.repo.is_some() || self.worker.is_some() || self.status.is_active()
    }

    pub(super) fn event(&mut self, event: &Event) -> bool {
        if self.status.event(StatusScope::Calendar, event) {
            return true;
        }
        match event {
            Event::Action(action)
                if action.act == "click" && action.id.rsplit('.').next() == Some(REPO_CHIP) =>
            {
                self.repo = None;
                true
            }
            Event::Action(action)
                if action.act == "click" && action.id.rsplit('.').next() == Some(WORKER_CHIP) =>
            {
                self.worker = None;
                true
            }
            Event::Change(change) if change.id.rsplit('.').next() == Some(WORKER) => {
                let Some(value) = change.value.as_str() else {
                    return false;
                };
                self.worker = (!value.is_empty()).then(|| value.to_owned());
                true
            }
            Event::Change(change) if change.id.rsplit('.').next() == Some(REPO) => {
                let Some(value) = change.value.as_str() else {
                    return false;
                };
                let repo = (!value.is_empty()).then(|| Path::new(value));
                if self.repo.as_deref() != repo {
                    self.repo = repo.map(Path::to_owned);
                }
                true
            }
            _ => false,
        }
    }

    pub(super) fn chips(&self, repos: &Repositories<'_>) -> Vec<ui::Button<()>> {
        let mut chips = self.status.chips(StatusScope::Calendar);
        if let Some(repo) = self.repo.as_deref().and_then(Path::to_str) {
            chips.push(repos.chip(REPO_CHIP, repo));
        }
        if let Some(worker) = &self.worker {
            chips.push(
                layout::chip(WORKER_CHIP, &format!("Worker: {}", worker_name(worker)))
                    .title("Remove worker filter"),
            );
        }
        chips
    }

    pub(super) fn controls<'a>(
        &'a self,
        row: ui::Row<()>,
        entries: impl Iterator<Item = &'a Entry>,
        search: &Filters,
        multi: bool,
    ) -> (ui::Row<()>, Repositories<'a>) {
        let mut counts = StatusCounts::default();
        let mut workers: BTreeSet<&str> = self.worker.as_deref().into_iter().collect();
        let selected = self
            .repo
            .as_deref()
            .and_then(Path::to_str)
            .unwrap_or_default();
        let repos = Repositories::new(
            entries.filter_map(|entry| {
                let source = &entry.source;
                if !source.matches(search) {
                    return None;
                }
                let worker = source.worker.as_deref();
                if self.matches_repo(&source.repo) {
                    workers.insert(worker.unwrap_or(UNRECORDED));
                    if self.matches_worker(worker) {
                        counts[status(&source.kind).index()] += 1;
                    }
                }
                self.matches_worker(worker)
                    .then(|| source.repo.to_str())
                    .flatten()
            }),
            selected,
        );
        let mut row = row
            .child(self.status.selector(StatusScope::Calendar, &counts))
            .child(repos.selector(REPO, selected).aria("Calendar repository"));
        if multi || self.worker.is_some() {
            let mut options = vec![SelectOption::new("", "All")];
            options.extend(
                workers
                    .into_iter()
                    .map(|worker| SelectOption::new(worker, worker_name(worker))),
            );
            row = row.child(
                ui::select()
                    .key(WORKER)
                    .label("Worker")
                    .aria("Calendar worker")
                    .size(ui::Size::Sm)
                    .value(self.worker.as_deref().unwrap_or_default())
                    .options(options),
            );
        }
        (row, repos)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Origin, RunStatus, clock::Slice, status_label};
    use super::*;
    use chrono::{DateTime, Utc};
    use serde_json::{Value, json};
    use std::rc::Rc;
    use tern_sdk::{
        Key,
        wire::{Action, Change},
    };

    const STATUS: &str = "cal-status";

    fn pick(facets: &mut Facets, key: &str, value: &str) {
        assert!(facets.event(&Event::Change(Change {
            id: format!("main.filters.{key}"),
            value: json!(value),
            ..Change::default()
        })));
    }

    fn run(task: &str, repo: &str, status: RunStatus, running: bool) -> Source {
        Source {
            task: task.into(),
            repo: repo.into(),
            worker: None,
            kind: Kind::Run {
                id: task.into(),
                segment: 0,
                label: status_label(json!(status).as_str().unwrap()),
                status,
                running,
            },
        }
    }

    #[test]
    fn stored_calendar_picks_keep_their_wire_format() {
        let prefs = json!({
            "status": {"manual": ["scheduled", {"run": "timed_out"}]},
            "repo": "/work/repo"
        });
        let facets: Facets = serde_json::from_value(prefs.clone()).unwrap();
        assert!(facets.matches(&run("check", "/work/repo", RunStatus::TimedOut, false)));
        assert!(!facets.matches(&run("check", "/work/repo", RunStatus::Failed, false)));
        assert_eq!(serde_json::to_value(facets).unwrap(), prefs);
    }

    #[test]
    fn scheduled_covers_regular_and_override_plans() {
        let mut facets = Facets::default();
        let plans = [
            Origin::Regular,
            Origin::Manual,
            Origin::Usage,
            Origin::Agent,
        ]
        .map(|origin| Source {
            task: "check".into(),
            repo: "/work/repo".into(),
            worker: None,
            kind: Kind::Plan {
                origin,
                reason: None,
                estimate: None,
                prefers: false,
            },
        });
        pick(&mut facets, STATUS, "scheduled");
        assert!(plans.iter().all(|plan| facets.matches(plan)));
        assert!(!facets.matches(&run("check", "/work/repo", RunStatus::Success, false)));
        pick(&mut facets, STATUS, "executed");
        assert!(plans.iter().all(|plan| !facets.matches(plan)));
        pick(&mut facets, STATUS, "toggle:scheduled");
        pick(&mut facets, STATUS, "toggle:failed");
        assert!(plans.iter().all(|plan| facets.matches(plan)));
        assert!(facets.matches(&run("check", "/work/repo", RunStatus::Failed, false)));
    }

    #[test]
    fn presets_distinguish_status_slot_and_launch() {
        use RunStatus::*;
        let mut facets = Facets::default();
        let cases = [
            (Failed, true),
            (TimedOut, false),
            (Working, true),
            (Interrupted, false),
            (NoChanges, false),
            (Skipped, false),
            (Missed, false),
            (Queued, false),
            (Cancelled, false),
        ];
        let sources = cases.map(|(status, running)| run("check", "/work/repo", status, running));
        for (key, wanted) in [
            ("failures", &[Failed, TimedOut][..]),
            ("active", &[Failed, Working][..]),
            (
                "hide-routine",
                &[
                    Failed,
                    TimedOut,
                    Working,
                    Interrupted,
                    Missed,
                    Queued,
                    Cancelled,
                ][..],
            ),
            (
                "executed",
                &[Failed, TimedOut, Working, Interrupted, NoChanges, Cancelled][..],
            ),
        ] {
            pick(&mut facets, STATUS, key);
            for ((status, _), source) in cases.iter().zip(&sources) {
                assert_eq!(
                    facets.matches(source),
                    wanted.contains(status),
                    "{key}: {status:?}"
                );
            }
        }
    }

    #[test]
    fn manual_statuses_combine_with_an_exact_repo_and_can_be_cleared_separately() {
        let mut facets = Facets::default();
        let failed = run("check", "/work/repo", RunStatus::Failed, false);
        let skipped = run("check", "/work/repo", RunStatus::Skipped, false);
        let other = run("check", "/elsewhere/repo", RunStatus::Failed, false);
        let similar = run("check", "/work/repo-other", RunStatus::Failed, false);
        pick(&mut facets, REPO, "/work/repo");
        pick(&mut facets, STATUS, "failures");
        assert!(facets.matches(&failed));
        pick(&mut facets, STATUS, "toggle:skipped");
        assert!(facets.matches(&skipped));
        assert!(!facets.matches(&failed));
        pick(&mut facets, STATUS, "toggle:failed");
        assert!(facets.matches(&skipped) && facets.matches(&failed));
        assert!(!facets.matches(&other) && !facets.matches(&similar));
        pick(&mut facets, STATUS, "toggle:skipped");
        assert!(!facets.matches(&skipped));
        pick(&mut facets, STATUS, "toggle:failed");
        assert!(facets.active() && facets.matches(&skipped) && !facets.matches(&other));

        assert!(facets.event(&Event::Action(Action {
            id: format!("main.filters.{REPO_CHIP}"),
            act: "click".into(),
            ..Action::default()
        })));
        assert!(!facets.active() && facets.matches(&other));
    }

    fn entry(source: Source) -> Entry {
        let at = DateTime::<Utc>::UNIX_EPOCH;
        Entry {
            id: source.task.clone(),
            source: Rc::new(source),
            at,
            slice: Slice {
                date: at.date_naive(),
                start: at,
                end: at,
                top: 0.,
                bottom: 0.,
            },
        }
    }

    fn search(text: &str) -> Filters {
        let mut search = Filters::default();
        search.key(&Key {
            text: Some(text.into()),
            ..Key::named("paste")
        });
        search
    }

    fn option<'a>(select: &'a ui::Node<()>, key: &str) -> &'a Value {
        select.props()["options"]
            .as_array()
            .unwrap()
            .iter()
            .find(|option| option["value"] == key)
            .unwrap()
    }

    #[test]
    fn status_counts_follow_search_and_repo_but_not_selected_statuses() {
        let entries = [
            run("build", "/left/repo", RunStatus::Failed, true),
            run("build", "/left/repo", RunStatus::Success, false),
            run("test", "/left/repo", RunStatus::Success, false),
            run("remote build", "/right/repo", RunStatus::Success, false),
        ]
        .map(entry);
        let mut facets = Facets::default();
        pick(&mut facets, REPO, "/left/repo");
        pick(&mut facets, STATUS, "toggle:failed");
        let row: ui::Node<()> = facets
            .controls(ui::row(), entries.iter(), &search("build"), false)
            .0
            .into();
        let [status, repo] = row.child_nodes() else {
            panic!("expected status and repo selectors")
        };
        assert_eq!(option(status, "toggle:failed")["detail"], "1");
        assert_eq!(option(status, "toggle:success")["detail"], "1");
        assert_ne!(
            option(repo, "/left/repo")["label"],
            option(repo, "/right/repo")["label"]
        );

        let row: ui::Node<()> = facets
            .controls(ui::row(), entries.iter(), &search("remote"), false)
            .0
            .into();
        let [status, repo] = row.child_nodes() else {
            panic!("expected status and repo selectors")
        };
        assert_eq!(option(status, "toggle:success")["detail"], "0");
        assert_eq!(repo.props()["value"], "/left/repo");
        assert_eq!(option(repo, "/left/repo")["label"], "/left/repo");
    }
}
