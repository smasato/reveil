use super::{CommandError, ErrorCode, Settings, Task, digest};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Both fields describe a single layer. An absent value inherits from the next
/// layer: task defaults for a saved edit, omp itself for a one-run selection.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelSettings {
    pub model: Option<String>,
    pub thinking: Option<String>,
}

impl ModelSettings {
    /// Both values for a one-off run of a task that has these. An omitted
    /// choice keeps the task's value; an empty one leaves it to omp.
    pub(crate) fn for_one_run(&self, model: Option<String>, thinking: Option<String>) -> Self {
        let pick = |choice: Option<String>, saved: &Option<String>| match choice {
            Some(value) => (!value.is_empty()).then_some(value),
            None => saved.clone(),
        };
        Self {
            model: pick(model, &self.model),
            thinking: pick(thinking, &self.thinking),
        }
    }

    pub(crate) fn model_error(model: &str) -> Option<&'static str> {
        (model.is_empty()
            || model.starts_with('-')
            || model.chars().any(|c| c.is_whitespace() || c.is_control()))
        .then_some("Use a model ID without spaces or a leading dash, or clear the field.")
    }

    /// Changing just the effort must also work with legacy model spellings.
    pub(crate) fn validate(&self, previous_model: Option<&str>) -> Result<(), CommandError> {
        if self.model.as_deref() != previous_model
            && let Some(error) = self.model.as_deref().and_then(Self::model_error)
        {
            return Err(CommandError::new(ErrorCode::InvalidArguments, error));
        }
        if let Some(thinking) = &self.thinking
            && !crate::config::THINKING_VALUES.contains(&thinking.as_str())
        {
            return Err(CommandError::new(
                ErrorCode::InvalidArguments,
                format!(
                    "Unknown effort. Choose one of: {}.",
                    crate::config::THINKING_VALUES.join(", ")
                ),
            ));
        }
        Ok(())
    }
}

/// Compare resolved settings by field without recording prompts or commands in history.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ManualGuard(BTreeMap<String, String>);

impl Task {
    pub(crate) fn has_detector(&self) -> bool {
        !self.probe.is_empty() || (self.resources.is_empty() && !self.preflight.is_empty())
    }

    /// Unlike saved task memory, a pending poll also depends on its timing,
    /// eligibility, resource requirements and destination.
    pub(crate) fn poll_fingerprint(&self) -> String {
        // Alert thresholds do not change what the detector checked.
        if self.max_poll_failures.is_none() && self.max_poll_unchecked_secs.is_none() {
            return digest(self, b"poll-v1");
        }
        let mut detector = self.clone();
        detector.max_poll_failures = None;
        detector.max_poll_unchecked_secs = None;
        digest(&detector, b"poll-v1")
    }

    /// This tuple and suffix are the v1 continuity key. Capacity and schedule
    /// changes must not invalidate saved memory or pending follow-ups.
    pub(crate) fn execution_fingerprint(&self) -> String {
        let existing = digest(
            &(
                "reveil-task-v1",
                &self.prompt,
                self.repo.as_os_str().as_encoded_bytes(),
                &self.base_remote,
                &self.base_branch,
                &self.model,
                &self.thinking,
                &self.advisor_model,
                &self.preflight,
                &self.worktree_preflight,
                &self.sources,
                self.timeout_secs,
                self.reschedule,
            ),
            if self.follow_up { b"follow_up" } else { b"" },
        );
        // Keep saved checks and follow-ups comparable for tasks inheriting omp settings.
        let existing = if self.has_advisor_overrides() {
            digest(
                &(
                    "advisor",
                    existing,
                    self.advisor_enabled,
                    self.advisor_review_mode,
                    self.advisor_review_interval,
                    self.advisor_sync_backlog,
                ),
                &[],
            )
        } else {
            existing
        };
        let existing = match &self.fallback_chains {
            Some(chains) => digest(&("fallback_chains", existing, chains), &[]),
            None => existing,
        };
        if self.probe.is_empty() {
            existing
        } else {
            digest(&("probe", existing, &self.probe), &[])
        }
    }

    /// Only a request to start a loop depends on automatic eligibility and its limit.
    pub(crate) fn request_guard(
        &self,
        settings: &Settings,
        start_loop: bool,
    ) -> Result<ManualGuard, CommandError> {
        let mut guard = self.manual_guard(settings);
        if start_loop {
            if !self.enabled || !self.loop_limit.allows_more(1) {
                return Err(CommandError::new(
                    ErrorCode::InvalidArguments,
                    "--loop requires an enabled task with loop_limit greater than 1 or \"unlimited\"",
                ));
            }
            guard
                .0
                .insert("loop_limit".into(), digest(&self.loop_limit, &[]));
            if self.loop_interval_secs != 0 {
                guard.0.insert(
                    "loop_interval".into(),
                    digest(&self.loop_interval_secs, &[]),
                );
            }
            if let Some(windows) = &self.loop_windows {
                guard.0.insert(
                    "loop_windows".into(),
                    digest(&(windows, &self.timezone), &[]),
                );
            }
        }
        Ok(guard)
    }

    /// A manual run also commits to its launch destination and resource claims.
    /// Eligibility, descriptions and current capacity are not execution inputs.
    pub(crate) fn manual_guard(&self, settings: &Settings) -> ManualGuard {
        let mut fields = BTreeMap::new();
        macro_rules! field {
            ($name:literal, $value:expr) => {
                fields.insert($name.to_owned(), digest($value, &[]));
            };
        }
        field!("task_id", &self.id);
        field!("prompt", &self.prompt);
        field!("repo", self.repo.as_os_str().as_encoded_bytes());
        field!("base_remote", &self.base_remote);
        field!("base_branch", &self.base_branch);
        field!("model", &self.model);
        field!("thinking", &self.thinking);
        field!("advisor_model", &self.advisor_model);
        if let Some(enabled) = self.advisor_enabled {
            field!("advisor_enabled", &enabled);
        }
        if let Some(mode) = self.advisor_review_mode {
            field!("advisor_review_mode", &mode);
        }
        if let Some(interval) = self.advisor_review_interval {
            field!("advisor_review_interval", &interval);
        }
        if let Some(backlog) = self.advisor_sync_backlog {
            field!("advisor_sync_backlog", &backlog);
        }
        field!("fallback_chains", &self.fallback_chains);
        field!("probe", &self.probe);
        field!("preflight", &self.preflight);
        field!("worktree_preflight", &self.worktree_preflight);
        field!("sources", &self.sources);
        field!("timeout", &self.timeout_secs);
        field!("reschedule", &self.reschedule);
        field!("follow_up", &self.follow_up);
        field!("inputs", &self.inputs);
        field!("resources", &self.resources);
        field!("workers", &self.workers);
        field!("worker_id", &settings.worker_id);
        field!("delegation.placement", &settings.delegation.placement);
        field!("auto_clear_merged_pr", &self.auto_clear_merged_pr);
        field!("tern_session", &settings.tern_session);
        ManualGuard(fields)
    }
}

impl ManualGuard {
    /// Only report names known to the daemon, not arbitrary client input.
    pub(crate) fn changes<'a>(
        &'a self,
        current: &'a Self,
    ) -> impl Iterator<Item = (&'a str, Option<&'a str>, Option<&'a str>)> {
        // Optional settings have no entry when absent, including in guards saved
        // before these settings existed. Report removals by known names only.
        let removed = [
            "advisor_enabled",
            "advisor_review_mode",
            "advisor_review_interval",
            "advisor_sync_backlog",
            "loop_limit",
            "loop_interval",
            "loop_windows",
        ]
        .into_iter()
        .filter(|name| !current.0.contains_key(*name) && self.0.contains_key(*name));
        current
            .0
            .keys()
            .map(String::as_str)
            .chain(removed)
            .filter_map(|name| {
                let before = self.0.get(name);
                let after = current.0.get(name);
                (before != after).then_some((
                    name,
                    before.map(String::as_str),
                    after.map(String::as_str),
                ))
            })
    }

    pub(crate) fn check(&self, current: &Self) -> Result<(), CommandError> {
        if self == current {
            return Ok(());
        }
        let mut changed = self
            .changes(current)
            .map(|(name, ..)| name)
            .collect::<Vec<_>>();
        if changed.is_empty() {
            changed.push("preview format");
        }
        Err(CommandError::new(
            ErrorCode::StateChanged,
            format!(
                "Manual run not started. Changed: {}. Review the task and run again.",
                changed.join(", ")
            ),
        ))
    }
}
