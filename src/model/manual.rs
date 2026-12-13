use super::{CommandError, ErrorCode, Settings, Task};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fmt::Write};

/// Compare resolved settings by field without recording prompts or commands in history.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ManualGuard(BTreeMap<String, String>);

struct HashWriter(Sha256);

impl std::io::Write for HashWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn digest(value: &(impl Serialize + ?Sized), suffix: &[u8]) -> String {
    let mut hash = HashWriter(Sha256::new());
    serde_json::to_writer(&mut hash, value).expect("writing task inputs into a digest cannot fail");
    hash.0.update(suffix);
    let mut hex = String::with_capacity(64);
    for byte in hash.0.finalize() {
        write!(hex, "{byte:02x}").unwrap();
    }
    hex
}

impl Task {
    /// This tuple and suffix are the v1 continuity key. Capacity and schedule
    /// changes must not invalidate saved memory or pending follow-ups.
    pub(crate) fn execution_fingerprint(&self) -> String {
        digest(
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
        )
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
        field!("preflight", &self.preflight);
        field!("worktree_preflight", &self.worktree_preflight);
        field!("sources", &self.sources);
        field!("timeout", &self.timeout_secs);
        field!("reschedule", &self.reschedule);
        field!("follow_up", &self.follow_up);
        field!("inputs", &self.inputs);
        field!("resources", &self.resources);
        field!("auto_clear_merged_pr", &self.auto_clear_merged_pr);
        field!("tern_session", &settings.tern_session);
        ManualGuard(fields)
    }
}

impl ManualGuard {
    pub(crate) fn check(&self, current: &Self) -> Result<(), CommandError> {
        if self == current {
            return Ok(());
        }
        // Only name keys known by this daemon, not arbitrary client input.
        let mut changed = current
            .0
            .iter()
            .filter_map(|(name, digest)| {
                (self.0.get(name) != Some(digest)).then_some(name.as_str())
            })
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
