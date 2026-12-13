use super::{Entry, Filters, Kind, RunStatus, Source};
use crate::cli::tern::{lists::STATUSES, status_label};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    ffi::OsStr,
    path::{Path, PathBuf},
};
use tern_sdk::{
    Event,
    ui::{self, Icon, SelectOption},
};

const STATUS: &str = "cal-status";
const REPO: &str = "cal-repo";
const TOGGLE: &str = "toggle:";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Scheduled,
    Run(RunStatus),
}

impl Status {
    fn of(kind: &Kind) -> Self {
        match *kind {
            Kind::Plan { .. } => Self::Scheduled,
            Kind::Run { status, .. } => Self::Run(status),
        }
    }

    fn choices() -> impl Iterator<Item = (&'static str, Self)> {
        std::iter::once(("scheduled", Self::Scheduled)).chain(
            STATUSES
                .into_iter()
                .map(|(key, status)| (key, Self::Run(status))),
        )
    }

    fn index(self) -> usize {
        match self {
            Self::Scheduled => 0,
            Self::Run(status) => 1 + status as usize,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum StatusFilter {
    #[default]
    All,
    HideRoutine,
    Failures,
    Active,
    Scheduled,
    Executed,
    Manual(Vec<Status>),
    Exclude(RunStatus),
}

impl StatusFilter {
    const PRESETS: [(Self, &str, &str); 6] = [
        (Self::All, "", "All"),
        (Self::HideRoutine, "hide-routine", "Hide routine"),
        (Self::Failures, "failures", "Failures"),
        (Self::Active, "active", "Active"),
        (Self::Scheduled, "scheduled", "Scheduled"),
        (Self::Executed, "executed", "Executed"),
    ];

    fn matches(&self, kind: &Kind) -> bool {
        use RunStatus::{Failed, Missed, NoChanges, Queued, Skipped, TimedOut};
        match self {
            Self::All => true,
            Self::Active => matches!(kind, Kind::Run { running: true, .. }),
            Self::HideRoutine => !matches!(Status::of(kind), Status::Run(NoChanges | Skipped)),
            Self::Failures => matches!(Status::of(kind), Status::Run(Failed | TimedOut)),
            Self::Scheduled => matches!(kind, Kind::Plan { .. }),
            Self::Executed => !matches!(
                Status::of(kind),
                Status::Scheduled | Status::Run(Queued | Skipped | Missed)
            ),
            Self::Manual(statuses) => statuses.contains(&Status::of(kind)),
            Self::Exclude(status) => Status::of(kind) != Status::Run(*status),
        }
    }

    fn choose(&mut self, value: &str) -> bool {
        if let Some((preset, ..)) = Self::PRESETS.into_iter().find(|(_, key, _)| *key == value) {
            *self = preset;
        } else if let Some(key) = value.strip_prefix(TOGGLE)
            && let Some((_, status)) = Status::choices().find(|(value, _)| *value == key)
        {
            if let Self::Manual(statuses) = self {
                if let Some(i) = statuses.iter().position(|s| *s == status) {
                    statuses.remove(i);
                    if statuses.is_empty() {
                        *self = Self::All;
                    }
                } else {
                    statuses.push(status);
                }
            } else {
                *self = Self::Manual(vec![status]);
            }
        } else {
            return false;
        }
        true
    }

    fn selector(&self, counts: &[usize; STATUSES.len() + 1]) -> ui::Select<()> {
        let manual = match self {
            Self::Manual(statuses) => Some(statuses),
            _ => None,
        };
        let mut selected = "";
        let presets = Self::PRESETS.into_iter().map(|(preset, key, label)| {
            if self == &preset {
                selected = key;
            }
            SelectOption::new(key, label).group("Presets")
        });
        let statuses = [true, false]
            .into_iter()
            .flat_map(|present| {
                Status::choices().filter(move |(_, status)| (counts[status.index()] > 0) == present)
            })
            .map(|(key, status)| {
                let option = SelectOption::new(format!("{TOGGLE}{key}"), status_label(key))
                    .group("Individual statuses")
                    .detail(counts[status.index()].to_string());
                if manual.is_some_and(|statuses| statuses.contains(&status)) {
                    option.icon(Icon::Check)
                } else {
                    option
                }
            });
        let selector = ui::select()
            .key(STATUS)
            .label("Status")
            .aria("Calendar status")
            .size(ui::Size::Sm)
            .options(presets.chain(statuses).collect::<Vec<_>>());
        // Tern retains the last pointer pick until `value` changes. A
        // placeholder alone would show only the last of several selections.
        match self {
            Self::Manual(statuses) => selector.value(format!("{} selected", statuses.len())),
            Self::Exclude(_) => selector.value("Custom"),
            _ => selector.value(selected),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Facets {
    status: StatusFilter,
    repo: Option<PathBuf>,
}

impl Facets {
    fn matches_repo(&self, path: &Path) -> bool {
        self.repo.as_deref().is_none_or(|repo| repo == path)
    }

    pub(super) fn matches(&self, source: &Source) -> bool {
        self.matches_repo(&source.repo) && self.status.matches(&source.kind)
    }

    pub(super) fn active(&self) -> bool {
        self.repo.is_some() || self.status != StatusFilter::All
    }

    pub(super) fn event(&mut self, event: &Event) -> bool {
        if let Event::Action(a) = event
            && a.act == "click"
            && let Some(key) =
                a.id.rsplit('.')
                    .next()
                    .and_then(|key| key.strip_prefix("cal-chip-"))
            && let Some((_, status)) = Status::choices().find(|(name, _)| *name == key)
        {
            match (&self.status, status) {
                (StatusFilter::HideRoutine, Status::Run(RunStatus::Skipped)) => {
                    self.status = StatusFilter::Exclude(RunStatus::NoChanges)
                }
                (StatusFilter::HideRoutine, Status::Run(RunStatus::NoChanges)) => {
                    self.status = StatusFilter::Exclude(RunStatus::Skipped)
                }
                (StatusFilter::Exclude(s), Status::Run(picked)) if *s == picked => {
                    self.status = StatusFilter::All
                }
                (StatusFilter::Manual(statuses), _) if statuses.contains(&status) => {
                    return self.status.choose(&format!("{TOGGLE}{key}"));
                }
                _ => return false,
            }
            return true;
        }
        let Event::Change(change) = event else {
            return false;
        };
        match (change.id.rsplit('.').next(), change.value.as_str()) {
            (Some(STATUS), Some(value)) => self.status.choose(value),
            (Some(REPO), Some(value)) => {
                let repo = (!value.is_empty()).then(|| Path::new(value));
                if self.repo.as_deref() != repo {
                    self.repo = repo.map(Path::to_owned);
                }
                true
            }
            _ => false,
        }
    }

    pub(super) fn chips(&self, page: ui::Col<()>) -> ui::Col<()> {
        let excluded = match self.status {
            StatusFilter::HideRoutine | StatusFilter::Exclude(_) => true,
            StatusFilter::Manual(_) => false,
            _ => return page,
        };
        let mut row = crate::cli::tern::layout::toolbar().key("cal-chips");
        for (key, status) in Status::choices() {
            let show = match &self.status {
                StatusFilter::Manual(statuses) => statuses.contains(&status),
                StatusFilter::HideRoutine => matches!(
                    status,
                    Status::Run(RunStatus::NoChanges | RunStatus::Skipped)
                ),
                StatusFilter::Exclude(s) => status == Status::Run(*s),
                _ => false,
            };
            if show {
                let label = status_label(key);
                let prefix = if excluded { "− " } else { "" };
                row = row.child(
                    ui::button(format!("{prefix}{label}  ×"))
                        .key(format!("cal-chip-{key}"))
                        .title(format!("Remove {label} filter"))
                        .on_click(()),
                );
            }
        }
        page.child(row)
    }

    pub(super) fn controls<'a>(
        &self,
        row: ui::Row<()>,
        entries: impl Iterator<Item = &'a Entry>,
        search: &Filters,
    ) -> ui::Row<()> {
        let mut counts = [0; STATUSES.len() + 1];
        let mut repos = BTreeSet::new();
        // Keep the selected repo even when the search or time window hides it.
        repos.extend(self.repo.as_deref().map(named_repo));
        for entry in entries {
            let source = &entry.source;
            if source.matches(search) {
                repos.insert(named_repo(&source.repo));
                if self.matches_repo(&source.repo) {
                    counts[Status::of(&source.kind).index()] += 1;
                }
            }
        }
        row.child(self.status.selector(&counts)).child(
            ui::select()
                .key(REPO)
                .label("Repo")
                .aria("Calendar repository")
                .size(ui::Size::Sm)
                .max(ui::Bound::w(ui::Extent::Ch(28.)))
                .value(
                    self.repo
                        .as_deref()
                        .and_then(Path::to_str)
                        .unwrap_or_default(),
                )
                .options(repo_options(repos)),
        )
    }
}

fn named_repo(path: &Path) -> (&OsStr, &Path) {
    (path.file_name().unwrap_or(path.as_os_str()), path)
}

fn repo_options(repos: BTreeSet<(&OsStr, &Path)>) -> Vec<SelectOption> {
    let mut options = Vec::with_capacity(repos.len() + 1);
    options.push(SelectOption::new("", "All"));
    let mut previous = None;
    let mut repos = repos.into_iter().peekable();
    while let Some((name, path)) = repos.next() {
        let duplicate =
            previous == Some(name) || repos.peek().is_some_and(|(next, _)| *next == name);
        previous = Some(name);
        if let Some(value) = path.to_str() {
            let label = name.to_str().unwrap_or(value);
            options.push(if duplicate || label == value {
                SelectOption::new(value, value)
            } else {
                SelectOption::new(value, label).detail(value)
            });
        }
    }
    options
}

#[cfg(test)]
mod tests {
    use super::super::{Origin, clock::Slice, status_label};
    use super::*;
    use chrono::{DateTime, Utc};
    use serde_json::{Value, json};
    use std::rc::Rc;
    use tern_sdk::{Key, wire::Change};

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
            kind: Kind::Plan {
                origin,
                reason: None,
                estimate: None,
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
        pick(&mut facets, REPO, "");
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
            .controls(ui::row(), entries.iter(), &search("build"))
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
            .controls(ui::row(), entries.iter(), &search("remote"))
            .into();
        let [status, repo] = row.child_nodes() else {
            panic!("expected status and repo selectors")
        };
        assert_eq!(option(status, "toggle:success")["detail"], "0");
        assert_eq!(repo.props()["value"], "/left/repo");
        assert_eq!(option(repo, "/left/repo")["label"], "/left/repo");
    }
}
