//! What an omp session spent, read from the transcripts omp saves.
//!
//! A transcript is JSON Lines. Two kinds of entry record a model request:
//! `message` entries whose `message.role` is `assistant`, and `model_usage`
//! entries for requests omp makes on its own, such as titles, captions and
//! compaction. Both carry `provider`, `model` and `usage`, where
//! `usage.cost.total` is the request's price in US dollars. omp prices a
//! model it knows no rates for at zero, so a request that used tokens at no
//! cost is unpriced, not free.
//!
//! The directory named like a transcript without its `.jsonl` holds the
//! transcripts of the session's advisors (`__advisor.jsonl` and
//! `__advisor.<slug>.jsonl`, including under subagent directories) and of its
//! subagents, in the same format.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// The default advisor's transcript among those beside a session's own.
const ADVISOR: &str = "__advisor.jsonl";

/// Whether `name` is an omp advisor transcript (`__advisor.jsonl` or
/// `__advisor.<slug>.jsonl`), matching omp's own stats parser.
fn is_advisor_transcript(name: &OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    name == ADVISOR
        || name
            .strip_prefix("__advisor.")
            .and_then(|rest| rest.strip_suffix(".jsonl"))
            .is_some_and(|slug| !slug.is_empty())
}

/// The key of every entry that records a request.
const USAGE: &[u8] = br#""usage""#;

/// Who made a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Role {
    /// The run's own conversation.
    Main,
    Advisor,
    Subagent,
    /// omp itself, on behalf of the run's conversation.
    Utility,
}

impl Role {
    pub const ALL: [Self; 4] = [Self::Main, Self::Advisor, Self::Subagent, Self::Utility];

    /// The role's place in [`Role::ALL`].
    pub fn index(self) -> usize {
        self as usize
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::Advisor => "advisor",
            Self::Subagent => "subagent",
            Self::Utility => "utility",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Main => "Main",
            Self::Advisor => "Advisor",
            Self::Subagent => "Subagents",
            Self::Utility => "Utility",
        }
    }

    pub fn about(self) -> &'static str {
        match self {
            Self::Main => "The run's own conversation",
            Self::Advisor => "The advisor omp consults during the run",
            Self::Subagent => "Agents the run handed work to",
            Self::Utility => {
                "Requests omp makes on its own for the run, such as titles, captions and compaction"
            }
        }
    }
}

/// Requests to one model.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct Spend {
    /// US dollars, of the requests omp priced.
    pub cost: f64,
    pub requests: u64,
    /// Requests that used tokens and have no price.
    pub unpriced: u64,
}

impl std::ops::AddAssign for Spend {
    fn add_assign(&mut self, other: Self) {
        self.cost += other.cost;
        self.requests += other.requests;
        self.unpriced += other.unpriced;
    }
}

impl std::iter::Sum for Spend {
    fn sum<I: Iterator<Item = Self>>(spends: I) -> Self {
        spends.fold(Self::default(), |mut total, spend| {
            total += spend;
            total
        })
    }
}

/// Cache whole-conversation costs without holding the request breakdown.
#[derive(Default)]
pub(crate) struct CostCache(HashMap<PathBuf, (Vec<Stamp>, Spend)>);

impl CostCache {
    pub(crate) fn read(&mut self, path: &Path) -> Option<Spend> {
        let files = files(path).ok().flatten()?;
        if let Some((old, spent)) = self.0.get(path)
            && *old == files
        {
            return Some(*spent);
        }
        let mut spent = Spend::default();
        visit(path, &files, |_, _, _, _, usage| spent += usage).ok()?;
        self.0.insert(path.to_owned(), (files, spent));
        Some(spent)
    }

    pub(crate) fn retain(&mut self, mut wanted: impl FnMut(&Path) -> bool) {
        self.0.retain(|path, _| wanted(path));
    }
}

/// What one role of a session spent on one model.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct Line {
    pub role: Role,
    /// `provider/model`, the way reveil's own settings name a model.
    pub model: String,
    pub spend: Spend,
}

/// A transcript file as it was when read. One that differs is read again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Stamp {
    name: String,
    len: u64,
    /// Nanoseconds since the Unix epoch.
    pub(super) modified: u64,
}

#[derive(Deserialize)]
struct Kind<'a> {
    #[serde(rename = "type")]
    kind: Option<&'a str>,
    timestamp: Option<serde_json::Value>,
}

fn timestamp(time: &serde_json::Value) -> Option<DateTime<Utc>> {
    if let Some(milliseconds) = time.as_i64() {
        DateTime::from_timestamp_millis(milliseconds)
    } else {
        time.as_str()?.parse().ok()
    }
}

#[derive(Deserialize)]
struct Envelope {
    message: Option<Call>,
}

/// A request, as a `message` entry holds it in `message` and a
/// `model_usage` entry holds it itself.
#[derive(Deserialize)]
struct Call {
    role: Option<String>,
    timestamp: Option<serde_json::Value>,
    provider: Option<String>,
    model: Option<String>,
    usage: Option<Tokens>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Tokens {
    input: Option<f64>,
    output: Option<f64>,
    cache_read: Option<f64>,
    cache_write: Option<f64>,
    cost: Option<Cost>,
}

impl Tokens {
    fn used(&self) -> bool {
        [self.input, self.output, self.cache_read, self.cache_write]
            .into_iter()
            .flatten()
            .any(|tokens| tokens > 0.0)
    }
}

#[derive(Deserialize)]
struct Cost {
    total: Option<f64>,
}

/// `path` as it is now, or `None` when no file is there.
fn stamp(path: &Path) -> io::Result<Option<Stamp>> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => metadata,
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let modified = metadata
        .modified()?
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos() as u64);
    Ok(Some(Stamp {
        name: path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        len: metadata.len(),
        modified,
    }))
}

/// The transcripts of the session saved at `transcript`, its own first, or
/// `None` when that one is gone.
pub(super) fn files(transcript: &Path) -> io::Result<Option<Vec<Stamp>>> {
    let Some(own) = stamp(transcript)? else {
        return Ok(None);
    };
    let mut files = vec![own];
    let root = transcript.with_extension("");
    let mut dirs = vec![root.clone()];
    while let Some(dir) = dirs.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            let kind = entry.file_type()?;
            if kind.is_dir() {
                dirs.push(path);
            } else if kind.is_file()
                && path.extension().is_some_and(|s| s == "jsonl")
                && let Some(mut file) = stamp(&path)?
            {
                file.name = path
                    .strip_prefix(&root)
                    .expect("entry under root")
                    .to_string_lossy()
                    .into_owned();
                files.push(file);
            }
        }
    }
    files[1..].sort_unstable_by(|a, b| a.name.as_str().cmp(b.name.as_str()));
    Ok(Some(files))
}

/// What the session saved at `transcript` spent, read from the `files` that
/// [`files`] found for it.
pub(super) fn read(transcript: &Path, files: &[Stamp]) -> io::Result<Vec<Line>> {
    aggregate(transcript, files, None)
}

pub(crate) fn total_spend(transcript: &Path) -> io::Result<Option<Vec<Line>>> {
    files(transcript)?
        .map(|files| read(transcript, &files))
        .transpose()
}

/// Only count requests made inside the window, even if the run was resumed.
/// A request without a usable time cannot be attributed to a particular period.
pub(crate) fn session_spend(
    transcript: &Path,
    since: DateTime<Utc>,
    until: DateTime<Utc>,
) -> io::Result<Option<Vec<Line>>> {
    files(transcript)?
        .map(|files| aggregate(transcript, &files, Some(since..until)))
        .transpose()
}

fn aggregate(
    transcript: &Path,
    files: &[Stamp],
    window: Option<std::ops::Range<DateTime<Utc>>>,
) -> io::Result<Vec<Line>> {
    let mut spent = BTreeMap::<(Role, String), Spend>::new();
    visit(transcript, files, |at, role, provider, model, mut spend| {
        if let Some(window) = &window {
            match at {
                Some(at) if !window.contains(&at) => return,
                None if spend.cost > 0.0 => {
                    spend.cost = 0.0;
                    spend.unpriced = 1;
                }
                _ => {}
            }
        }
        let model = match (provider, model) {
            (Some(provider), Some(model)) => format!("{provider}/{model}"),
            (provider, model) => provider.or(model).unwrap_or_else(|| "unknown".into()),
        };
        *spent.entry((role, model)).or_default() += spend;
    })?;
    Ok(spent
        .into_iter()
        .map(|((role, model), spend)| Line { role, model, spend })
        .collect())
}

/// Read one JSONL record at a time; tool results can dwarf the actual usage.
pub(crate) fn visit(
    transcript: &Path,
    files: &[Stamp],
    mut record: impl FnMut(Option<DateTime<Utc>>, Role, Option<String>, Option<String>, Spend),
) -> io::Result<()> {
    let beside = transcript.with_extension("");
    let mut line = Vec::new();
    for (index, file) in files.iter().enumerate() {
        let (path, role) = match index {
            0 => (transcript.to_path_buf(), Role::Main),
            _ if Path::new(&file.name)
                .file_name()
                .is_some_and(is_advisor_transcript) =>
            {
                (beside.join(&file.name), Role::Advisor)
            }
            _ => (beside.join(&file.name), Role::Subagent),
        };
        let mut reader = BufReader::new(std::fs::File::open(path)?);
        loop {
            line.clear();
            if reader.read_until(b'\n', &mut line)? == 0 {
                break;
            }
            if !line.windows(USAGE.len()).any(|window| window == USAGE) {
                continue;
            }
            let (at, role, call) = match request(&line, role) {
                Ok(Some(request)) => request,
                Ok(None) => continue,
                Err(_) if !line.ends_with(b"\n") => break,
                Err(error) => return Err(error.into()),
            };
            let Some(usage) = call.usage else { continue };
            let cost = usage
                .cost
                .as_ref()
                .and_then(|cost| cost.total)
                .unwrap_or_default()
                .max(0.0);
            record(
                at,
                role,
                call.provider,
                call.model,
                Spend {
                    requests: 1,
                    cost,
                    unpriced: u64::from(cost == 0.0 && usage.used()),
                },
            );
        }
    }
    Ok(())
}

type TimedCall = (Option<DateTime<Utc>>, Role, Call);

fn request(line: &[u8], role: Role) -> serde_json::Result<Option<TimedCall>> {
    let kind: Kind<'_> = serde_json::from_slice(line)?;
    let at = kind.timestamp.as_ref().and_then(timestamp);
    Ok(match kind.kind {
        Some("message") => serde_json::from_slice::<Envelope>(line)?
            .message
            .filter(|message| message.role.as_deref() == Some("assistant"))
            .map(|message| {
                let at = at.or_else(|| message.timestamp.as_ref().and_then(timestamp));
                (at, role, message)
            }),
        Some("model_usage") => {
            let role = if role == Role::Main {
                Role::Utility
            } else {
                role
            };
            Some((at, role, serde_json::from_slice(line)?))
        }
        _ => None,
    })
}

#[cfg(test)]
pub(super) mod fixtures {
    use serde_json::json;

    /// The transcript line of an assistant reply by `model`, a
    /// `provider/model`, that used `tokens` and cost `dollars`.
    pub fn reply(model: &str, tokens: u64, dollars: f64) -> String {
        let (provider, model) = model.split_once('/').unwrap();
        let entry = json!({
            "type": "message",
            "id": "1",
            "parentId": null,
            "message": {
                "role": "assistant",
                "content": [{"type": "text", "text": "done"}],
                "provider": provider,
                "model": model,
                "usage": {
                    "input": tokens,
                    "output": 0,
                    "cacheRead": 0,
                    "cacheWrite": 0,
                    "totalTokens": tokens,
                    "cost": {"input": dollars, "total": dollars},
                },
                "stopReason": "stop",
            },
        });
        format!("{entry}\n")
    }

    /// The transcript line of a request omp made on its own.
    pub fn side_request(model: &str, dollars: f64) -> String {
        let (provider, model) = model.split_once('/').unwrap();
        let entry = json!({
            "type": "model_usage",
            "purpose": "title",
            "provider": provider,
            "model": model,
            "usage": {"input": 10, "output": 5, "cost": {"total": dollars}},
            "completion": {"text": "A title"},
        });
        format!("{entry}\n")
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::{reply, side_request};
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    fn session(dir: &Path, text: &str) -> PathBuf {
        let transcript = dir.join("2026-12-01T00-00-00-000Z_session.jsonl");
        std::fs::write(&transcript, text).unwrap();
        transcript
    }

    fn spent(transcript: &Path) -> io::Result<Vec<Line>> {
        read(transcript, &files(transcript)?.unwrap())
    }

    fn line(role: Role, model: &str, cost: f64, requests: u64, unpriced: u64) -> Line {
        Line {
            role,
            model: model.into(),
            spend: Spend {
                cost,
                requests,
                unpriced,
            },
        }
    }

    #[test]
    fn requests_count_for_whoever_made_them_and_tool_output_is_never_a_request() {
        let dir = tempfile::tempdir().unwrap();
        let tool_output = json!({
            "type": "message",
            "message": {
                "role": "toolResult",
                "content": [{"type": "text", "text": "{\"usage\":{\"cost\":{\"total\":64}}}"}],
                "details": {"usage": {"cost": {"total": 64}}},
            },
        });
        let transcript = session(
            dir.path(),
            &[
                format!(
                    "{}\n",
                    json!({"type": "session", "version": 3, "cwd": "/repo"})
                ),
                reply("anthropic/main", 100, 0.5),
                format!("{tool_output}\n"),
                reply("anthropic/main", 100, 0.25),
                side_request("anthropic/small", 0.125),
            ]
            .concat(),
        );
        let beside = transcript.with_extension("");
        std::fs::create_dir(&beside).unwrap();
        std::fs::write(beside.join(ADVISOR), reply("openai/advisor", 100, 2.0)).unwrap();
        std::fs::write(
            beside.join("__advisor.architecture.jsonl"),
            reply("openai/advisor", 100, 0.5),
        )
        .unwrap();
        let sub_dir = beside.join("Worker");
        std::fs::create_dir(&sub_dir).unwrap();
        std::fs::write(
            sub_dir.join("__advisor.reviewer.jsonl"),
            reply("openai/advisor", 100, 0.25),
        )
        .unwrap();
        std::fs::write(
            beside.join("Worker.jsonl"),
            reply("anthropic/small", 100, 1.0) + &side_request("anthropic/small", 0.5),
        )
        .unwrap();
        std::fs::write(
            beside.join("__advisor..jsonl"),
            reply("anthropic/small", 100, 0.125),
        )
        .unwrap();
        // omp's record of edits is no transcript, whatever its entries hold.
        std::fs::write(
            beside.join("changes.jsonl"),
            format!("{}\n", json!({"type": "change", "usage": "none"})),
        )
        .unwrap();
        std::fs::write(beside.join("Worker.md"), "\"usage\"").unwrap();

        assert_eq!(
            spent(&transcript).unwrap(),
            [
                line(Role::Main, "anthropic/main", 0.75, 2, 0),
                line(Role::Advisor, "openai/advisor", 2.75, 3, 0),
                line(Role::Subagent, "anthropic/small", 1.625, 3, 0),
                line(Role::Utility, "anthropic/small", 0.125, 1, 0),
            ]
        );
    }

    #[test]
    fn a_request_that_used_tokens_at_no_cost_is_unpriced_and_one_that_used_none_is_free() {
        let dir = tempfile::tempdir().unwrap();
        let unrated = json!({
            "type": "message",
            "message": {
                "role": "assistant",
                "provider": "openai",
                "model": "new",
                "usage": {"input": 10, "output": 5},
            },
        });
        let unanswered =
            json!({"type": "message", "message": {"role": "assistant", "usage": null}});
        let transcript = session(
            dir.path(),
            &[
                reply("openai/new", 4000, 0.0),
                format!("{unrated}\n"),
                // Aborted before the model answered.
                reply("openai/new", 0, 0.0),
                reply("anthropic/main", 0, 0.0),
                format!("{unanswered}\n"),
            ]
            .concat(),
        );

        assert_eq!(
            spent(&transcript).unwrap(),
            [
                line(Role::Main, "anthropic/main", 0.0, 1, 0),
                line(Role::Main, "openai/new", 0.0, 3, 2),
            ]
        );
    }

    #[test]
    fn cost_window_is_half_open_including_nested_sessions_and_unknown_times() {
        let dir = tempfile::tempdir().unwrap();
        let since = "2026-12-13T00:00:00Z".parse::<DateTime<Utc>>().unwrap();
        let until = since + chrono::TimeDelta::days(1);
        let timed = |at: DateTime<Utc>, cost| {
            let mut entry: serde_json::Value =
                serde_json::from_str(&reply("a/b", 10, cost)).unwrap();
            entry["timestamp"] = json!(at);
            format!("{entry}\n")
        };
        let transcript = session(
            dir.path(),
            &(timed(since, 1.0) + &timed(until, 2.0) + &reply("a/b", 10, 1.5)),
        );
        let nested = transcript.with_extension("").join("worker");
        std::fs::create_dir_all(&nested).unwrap();
        let mut child: serde_json::Value = serde_json::from_str(&reply("a/b", 10, 3.0)).unwrap();
        child["message"]["timestamp"] = json!(since.timestamp_millis());
        std::fs::write(nested.join("child.jsonl"), format!("{child}\n")).unwrap();
        assert_eq!(
            session_spend(&transcript, since, until).unwrap().unwrap(),
            [
                line(Role::Main, "a/b", 1.0, 2, 1),
                line(Role::Subagent, "a/b", 3.0, 1, 0),
            ]
        );
        assert_eq!(
            total_spend(&transcript).unwrap().unwrap()[0].spend.cost,
            4.5
        );
    }

    #[test]
    fn a_line_omp_is_still_writing_waits_for_the_next_read_but_a_damaged_one_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let whole = reply("anthropic/main", 100, 0.5);
        let half = &whole[..whole.find("\"cost\"").unwrap()];
        let transcript = session(dir.path(), &format!("{whole}{half}"));
        assert_eq!(
            spent(&transcript).unwrap(),
            [line(Role::Main, "anthropic/main", 0.5, 1, 0)]
        );

        std::fs::write(&transcript, format!("{half}\n{whole}")).unwrap();
        assert!(spent(&transcript).is_err());
    }
}
