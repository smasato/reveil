//! A check may offer independent units of work instead of one all-or-nothing key.
use chrono::TimeDelta;
use eyre::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::io::{ErrorKind, Read};
use std::path::Path;

const MAX_BYTES: u64 = 64 * 1024;
const MAX_ITEMS: usize = 512;

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Candidate {
    pub key: String,
    pub fingerprint: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Decision {
    pub key: String,
    pub decision: String,
    pub recheck_after: String,
}

fn valid(text: &str, limit: usize) -> bool {
    !text.is_empty()
        && text.trim() == text
        && text.len() <= limit
        && !text.contains(char::is_control)
}

/// No file preserves normal key/source comparisons. An empty list explicitly
/// reports no work. Never interpret a malformed or truncated list as empty.
pub(super) fn read(path: &Path) -> Result<Option<Vec<Candidate>>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => ensure!(
            meta.is_file() && meta.len() <= MAX_BYTES,
            "expected a regular candidate file of at most 64 KiB"
        ),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_BYTES,
        "candidate file exceeds 64 KiB"
    );
    let items: Vec<Candidate> = serde_json::from_slice(&bytes)?;
    ensure!(items.len() <= MAX_ITEMS, "too many candidates");
    let mut keys = HashSet::with_capacity(items.len());
    for item in &items {
        ensure!(
            valid(&item.key, 256) && valid(&item.fingerprint, 256),
            "invalid candidate key or fingerprint"
        );
        ensure!(keys.insert(&item.key), "duplicate candidate key");
    }
    Ok(Some(items))
}

impl Decision {
    pub(crate) fn delay(&self) -> Result<TimeDelta> {
        ensure!(valid(&self.decision, 1024), "invalid candidate decision");
        let delay = TimeDelta::from_std(humantime::parse_duration(&self.recheck_after)?)?;
        ensure!(
            (TimeDelta::seconds(1)..=TimeDelta::days(30)).contains(&delay),
            "recheck_after must be between 1s and 30d"
        );
        Ok(delay)
    }
}
