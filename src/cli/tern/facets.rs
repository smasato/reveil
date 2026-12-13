use super::{layout, overview, status_label};
use crate::model::RunStatus;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeSet, HashMap},
    path::Path,
};
use tern_sdk::{
    Event,
    ui::{self, Icon, SelectOption},
};

const TOGGLE: &str = "toggle:";
const RUN_STATUSES: [(&str, RunStatus); 13] = [
    ("queued", RunStatus::Queued),
    ("starting", RunStatus::Starting),
    ("working", RunStatus::Working),
    ("attention", RunStatus::Attention),
    ("success", RunStatus::Success),
    ("no_changes", RunStatus::NoChanges),
    ("failed", RunStatus::Failed),
    ("timed_out", RunStatus::TimedOut),
    ("interrupted", RunStatus::Interrupted),
    ("unknown", RunStatus::Unknown),
    ("missed", RunStatus::Missed),
    ("skipped", RunStatus::Skipped),
    ("cancelled", RunStatus::Cancelled),
];

pub(super) fn run_status(key: &str) -> Option<RunStatus> {
    RUN_STATUSES
        .into_iter()
        .find_map(|(name, status)| (name == key).then_some(status))
}

// These variants and those of StatusFilter are also Calendar's preferences wire format.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Status {
    Scheduled,
    Run(RunStatus),
}

impl Status {
    fn choices(scope: StatusScope) -> impl Iterator<Item = (&'static str, Self)> {
        matches!(scope, StatusScope::Calendar)
            .then_some(("scheduled", Self::Scheduled))
            .into_iter()
            .chain(
                RUN_STATUSES
                    .into_iter()
                    .map(|(key, status)| (key, Self::Run(status))),
            )
    }

    pub(super) fn index(self) -> usize {
        match self {
            Self::Scheduled => 0,
            Self::Run(status) => 1 + status as usize,
        }
    }
}

pub(super) type StatusCounts = [usize; RUN_STATUSES.len() + 1];

#[derive(Clone, Copy)]
pub(super) enum StatusScope {
    Calendar,
    Runs,
    History,
}

impl StatusScope {
    fn select_key(self) -> &'static str {
        match self {
            Self::Calendar => "cal-status",
            Self::Runs | Self::History => "status",
        }
    }

    fn chip_key(self) -> &'static str {
        match self {
            Self::Calendar => "cal-chip",
            Self::Runs | Self::History => "clear-run-status",
        }
    }

    fn chip_status(self, key: &str) -> Option<&str> {
        key.strip_prefix(self.chip_key())?.strip_prefix('-')
    }

    pub(super) fn handles(self, key: &str) -> bool {
        key == self.select_key() || key == self.chip_key() || self.chip_status(key).is_some()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum StatusFilter {
    #[default]
    All,
    HideRoutine,
    Failures,
    Active,
    Scheduled,
    Executed,
    Manual(Vec<Status>),
    Exclude(RunStatus),
    ActiveQueued,
}

impl StatusFilter {
    const PRESETS: [(Self, &str, &str); 7] = [
        (Self::All, "", "All"),
        (Self::HideRoutine, "hide-routine", "Hide routine"),
        (Self::Failures, "failures", "Failures"),
        (Self::Active, "active", "Active"),
        (Self::Scheduled, "scheduled", "Scheduled"),
        (Self::Executed, "executed", "Executed"),
        (Self::ActiveQueued, "active-queued", "Running & queued"),
    ];

    fn available(&self, scope: StatusScope) -> bool {
        match self {
            Self::Scheduled => matches!(scope, StatusScope::Calendar),
            Self::ActiveQueued => matches!(scope, StatusScope::Runs),
            _ => true,
        }
    }

    pub(super) fn from_key(key: &str) -> Option<Self> {
        Self::PRESETS
            .into_iter()
            .find_map(|(preset, value, _)| (key == value).then_some(preset))
            .or_else(|| run_status(key).map(|status| Self::Manual(vec![Status::Run(status)])))
    }

    pub(super) fn is_active(&self) -> bool {
        !matches!(self, Self::All)
    }

    pub(super) fn matches(&self, status: Status, running: bool) -> bool {
        use RunStatus::{Failed, Missed, NoChanges, Queued, Skipped, TimedOut};
        match self {
            Self::All => true,
            Self::Active => running,
            Self::HideRoutine => !matches!(status, Status::Run(NoChanges | Skipped)),
            Self::Failures => matches!(status, Status::Run(Failed | TimedOut)),
            Self::Scheduled => status == Status::Scheduled,
            Self::Executed => !matches!(
                status,
                Status::Scheduled | Status::Run(Queued | Skipped | Missed)
            ),
            Self::Manual(statuses) => statuses.contains(&status),
            Self::Exclude(excluded) => status != Status::Run(*excluded),
            Self::ActiveQueued => false,
        }
    }

    pub(super) fn matches_run(&self, run: &Value, status: Option<RunStatus>) -> bool {
        match self {
            Self::All => true,
            Self::ActiveQueued => overview::live(run),
            Self::Active => {
                run["awaiting_stop"] == true || status.is_some_and(RunStatus::holds_slot)
            }
            _ => status.is_some_and(|status| self.matches(Status::Run(status), false)),
        }
    }

    /// SQL can filter by status, but activity also depends on the run's fields.
    /// `Some(empty)` leaves SQL unrestricted; `None` cannot match any run.
    pub(super) fn query_statuses(&self) -> Option<Vec<RunStatus>> {
        if !self.is_active() || self.needs_run_data() {
            return Some(Vec::new());
        }
        let statuses: Vec<_> = RUN_STATUSES
            .into_iter()
            .map(|(_, status)| status)
            .filter(|&status| self.matches(Status::Run(status), false))
            .collect();
        (!statuses.is_empty()).then_some(statuses)
    }

    pub(super) fn needs_run_data(&self) -> bool {
        matches!(self, Self::Active | Self::ActiveQueued)
    }

    fn remove(&mut self, status: Status) -> bool {
        use RunStatus::{NoChanges, Skipped};
        match (&mut *self, status) {
            (Self::HideRoutine, Status::Run(Skipped)) => *self = Self::Exclude(NoChanges),
            (Self::HideRoutine, Status::Run(NoChanges)) => *self = Self::Exclude(Skipped),
            (Self::Exclude(excluded), Status::Run(status)) if *excluded == status => {
                *self = Self::All
            }
            (Self::Manual(statuses), _) => {
                let Some(index) = statuses.iter().position(|&picked| picked == status) else {
                    return false;
                };
                statuses.remove(index);
                if statuses.is_empty() {
                    *self = Self::All;
                }
            }
            _ => return false,
        }
        true
    }

    fn choose(&mut self, scope: StatusScope, value: &str) -> bool {
        if let Some(key) = value.strip_prefix(TOGGLE) {
            let Some((_, status)) = Status::choices(scope).find(|(name, _)| *name == key) else {
                return false;
            };
            if matches!(self, Self::Manual(_)) && self.remove(status) {
                return true;
            }
            if let Self::Manual(statuses) = self {
                statuses.push(status);
            } else {
                *self = Self::Manual(vec![status]);
            }
        } else {
            let Some(filter) = Self::from_key(value).filter(|filter| filter.available(scope))
            else {
                return false;
            };
            *self = filter;
        }
        true
    }

    pub(super) fn event(&mut self, scope: StatusScope, event: &Event) -> bool {
        match event {
            Event::Change(change) if change.id.rsplit('.').next() == Some(scope.select_key()) => {
                change
                    .value
                    .as_str()
                    .is_some_and(|value| self.choose(scope, value))
            }
            Event::Action(action) if action.act == "click" => {
                let key = action.id.rsplit('.').next().unwrap_or_default();
                if key == scope.chip_key() && self.is_active() {
                    *self = Self::All;
                    return true;
                }
                let Some(name) = scope.chip_status(key) else {
                    return false;
                };
                Status::choices(scope)
                    .find(|(key, _)| *key == name)
                    .is_some_and(|(_, status)| self.remove(status))
            }
            _ => false,
        }
    }

    pub(super) fn selector(&self, scope: StatusScope, counts: &StatusCounts) -> ui::Select<()> {
        let mut selected = "";
        let presets = Self::PRESETS
            .into_iter()
            .filter(|(preset, _, _)| preset.available(scope))
            .map(|(preset, key, label)| {
                if self == &preset {
                    selected = key;
                }
                SelectOption::new(key, label).group("Presets")
            });
        let group = match scope {
            StatusScope::History => "Individual statuses · loaded counts",
            _ => "Individual statuses",
        };
        let options = [true, false]
            .into_iter()
            .flat_map(|present| {
                Status::choices(scope)
                    .filter(move |(_, status)| (counts[status.index()] > 0) == present)
            })
            .map(|(key, status)| {
                let option = SelectOption::new(format!("{TOGGLE}{key}"), status_label(key))
                    .group(group)
                    .detail(counts[status.index()].to_string());
                if matches!(self, Self::Manual(statuses) if statuses.contains(&status)) {
                    option.icon(Icon::Check)
                } else {
                    option
                }
            });
        let selector = ui::select()
            .key(scope.select_key())
            .label("Status")
            .aria(match scope {
                StatusScope::Calendar => "Calendar status",
                StatusScope::Runs => "Run status",
                StatusScope::History => "History status",
            })
            .size(ui::Size::Sm)
            .options(presets.chain(options).collect::<Vec<_>>());
        // Tern retains the last pointer pick until `value` changes. A
        // placeholder alone would show only the last of several selections.
        match self {
            Self::Manual(statuses) => selector.value(format!("{} selected", statuses.len())),
            Self::Exclude(_) => selector.value("Custom"),
            _ => selector.value(selected),
        }
    }

    pub(super) fn chips(&self, scope: StatusScope) -> Vec<ui::Button<()>> {
        let prefix = match self {
            Self::HideRoutine | Self::Exclude(_) => "− ",
            Self::Manual(_) => "",
            Self::All => return Vec::new(),
            preset => {
                return Self::PRESETS
                    .into_iter()
                    .find(|(filter, ..)| preset == filter)
                    .map(|(_, _, label)| vec![layout::chip(scope.chip_key(), label)])
                    .unwrap_or_default();
            }
        };
        Status::choices(scope)
            .filter(|(_, status)| match self {
                Self::Manual(statuses) => statuses.contains(status),
                Self::HideRoutine => matches!(
                    status,
                    Status::Run(RunStatus::NoChanges | RunStatus::Skipped)
                ),
                Self::Exclude(excluded) => *status == Status::Run(*excluded),
                _ => false,
            })
            .map(|(key, _)| {
                let label = status_label(key);
                let key = format!("{}-{key}", scope.chip_key());
                let chip = if matches!(self, Self::Manual(_)) {
                    layout::chip(&key, &label)
                } else {
                    layout::chip(&key, &format!("{prefix}{label}"))
                };
                chip.title(format!("Remove {label} filter"))
            })
            .collect()
    }
}

/// Keep full paths as identities, but only show the differing suffix for namesakes.
pub(super) struct Repositories<'a> {
    paths: BTreeSet<(&'a str, &'a str)>,
    shared_roots: HashMap<&'a str, &'a Path>,
}

impl<'a> Repositories<'a> {
    pub(super) fn new(paths: impl IntoIterator<Item = &'a str>, selected: &'a str) -> Self {
        let paths: BTreeSet<_> = paths
            .into_iter()
            .chain([selected])
            .filter(|path| !path.is_empty())
            .map(|path| (layout::repo_label(path), path))
            .collect();
        let mut shared_roots = HashMap::new();
        for (&(prev, left), &(name, right)) in paths.iter().zip(paths.iter().skip(1)) {
            if prev == name {
                let root = shared_roots
                    .entry(name)
                    .or_insert_with(|| Path::new(left).parent().unwrap_or(Path::new("")));
                *root = root
                    .ancestors()
                    .find(|dir| Path::new(right).starts_with(dir))
                    .unwrap_or(Path::new(""));
            }
        }
        Self {
            paths,
            shared_roots,
        }
    }

    pub(super) fn label<'p>(&self, path: &'p str) -> &'p str {
        let name = layout::repo_label(path);
        let Some(root) = self.shared_roots.get(name) else {
            return name;
        };
        if root.parent().is_none() {
            return path;
        }
        Path::new(path)
            .strip_prefix(root)
            .ok()
            .and_then(Path::to_str)
            .unwrap_or(path)
    }

    pub(super) fn chip(&self, key: &str, path: &str) -> ui::Button<()> {
        layout::chip(key, &format!("Repo: {}", self.label(path)))
            .title(format!("Remove repository filter: {path}"))
    }

    pub(super) fn selector(&self, key: &str, selected: &str) -> ui::Select<()> {
        let mut options = Vec::with_capacity(self.paths.len() + 1);
        options.push(SelectOption::new("", "All"));
        for &(_, path) in &self.paths {
            let label = self.label(path);
            let mut option = SelectOption::new(path, label);
            if path != label {
                option = option.detail(path);
            }
            options.push(option);
        }
        ui::select()
            .key(key)
            .label("Repo")
            .aria("Repository")
            .size(ui::Size::Sm)
            .max(ui::Bound::w(ui::Extent::Ch(28.)))
            .value(selected)
            .options(options)
    }
}

#[cfg(test)]
mod tests {
    use super::Repositories;

    #[test]
    fn identical_repository_tails_stay_distinct_after_shortening() {
        let a = "/dev/one/org/check";
        let b = "/dev/two/org/check";
        let c = "/dev/org/check";
        let unique = "/dev/one/org/deploy";
        let repos = Repositories::new([a, b, a, unique, unique], c);
        assert_eq!(repos.label(a), "one/org/check");
        assert_eq!(repos.label(b), "two/org/check");
        assert_eq!(repos.label(c), "org/check");
        assert_eq!(repos.label(unique), "deploy");
    }
}
