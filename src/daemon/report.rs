use crate::model::{FOLLOW_UP_LIFETIME, Memory, NextRun, Outcome, RunResult, RunStatus};
use chrono::TimeDelta;
use eyre::{Result, bail};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use std::fs::File;
use std::io::{self, Read, Write};
use std::net::Ipv6Addr;
use std::path::Path;

pub(super) const MAX_REPORT_BYTES: u64 = 1024 * 1024;
const MAX_MEMORY_BYTES: usize = 4096;
pub(super) const MAX_KEY_BYTES: usize = 128;
const MAX_REASON_CHARS: usize = 240;
const MAX_REF_BYTES: usize = 2048;
const MIN_DELAY: TimeDelta = TimeDelta::minutes(15);

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FollowUpRequest {
    #[serde(deserialize_with = "check_delay")]
    pub(super) after: TimeDelta,
    pub(super) key: String,
    pub(super) reason: String,
    #[serde(rename = "ref")]
    pub(super) reference: Option<String>,
}

fn check_delay<'de, D: Deserializer<'de>>(deserializer: D) -> Result<TimeDelta, D::Error> {
    use serde::de::Error;
    let text = String::deserialize(deserializer)?;
    if text.chars().any(unsafe_text_char) {
        return Err(D::Error::custom(
            "follow_up.after must not contain control characters",
        ));
    }
    let duration = humantime::parse_duration(&text).map_err(D::Error::custom)?;
    let delay = TimeDelta::from_std(duration).map_err(D::Error::custom)?;
    if !(MIN_DELAY..FOLLOW_UP_LIFETIME).contains(&delay) {
        return Err(D::Error::custom(
            "follow_up.after must be at least 15m and less than 7d",
        ));
    }
    Ok(delay)
}

/// What a report says about the pull request its task holds for later runs.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum HoldRequest {
    /// Leave this pull request, at this head, to a later run.
    Hold {
        pr: String,
        head: String,
        reason: String,
    },
    /// The pull request with this URL is no longer held.
    Resolve(String),
}

/// The keys of both forms of `hold`. Which form a report uses shows only
/// once every key is known to be allowed.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HoldField {
    pr: Option<String>,
    head: Option<String>,
    reason: Option<String>,
    resolved: Option<String>,
}

pub(super) struct Report {
    /// The bytes that passed validation, not a later read of result.json.
    pub(super) content: String,
    pub(super) result: RunResult,
    pub(super) next_run: Option<Result<NextRun, String>>,
    pub(super) memory: Option<Result<Memory, String>>,
    pub(super) follow_up: Option<Result<FollowUpRequest, String>>,
    pub(super) hold: Option<Result<HoldRequest, String>>,
    pub(super) candidates: Option<Result<Vec<crate::preflight::candidates::Decision>, String>>,
    /// Whether the agent lets its loop go on: `Ok(true)` also when omitted.
    /// An `Err` stops the loop like `Ok(false)` and says why the value is invalid.
    pub(super) continue_loop: Result<bool, &'static str>,
}

impl Report {
    pub(super) fn status(&self) -> RunStatus {
        match self.result.outcome {
            Outcome::Success => RunStatus::Success,
            Outcome::NoChanges => RunStatus::NoChanges,
            Outcome::NeedsAttention => RunStatus::Attention,
            Outcome::Failed => RunStatus::Failed,
        }
    }
}

pub(super) fn read_result(path: &Path) -> Result<Report> {
    let file = File::open(path)?;
    if file.metadata()?.len() > MAX_REPORT_BYTES {
        bail!("result.json exceeds 1 MiB");
    }
    let mut content = String::new();
    file.take(MAX_REPORT_BYTES + 1)
        .read_to_string(&mut content)?;
    parse_result(content)
}

/// An invalid optional field cannot discard the business result or another field.
pub(super) fn parse_result(content: String) -> Result<Report> {
    if content.len() as u64 > MAX_REPORT_BYTES {
        bail!("result.json exceeds 1 MiB");
    }
    let mut value: Value = serde_json::from_str(&content)?;
    let fields = value
        .as_object_mut()
        .ok_or_else(|| eyre::eyre!("result.json must contain a JSON object"))?;
    let next_run = fields.remove("next_run");
    let memory = fields.remove("memory");
    let follow_up = fields.remove("follow_up");
    let hold = fields.remove("hold");
    let candidates = fields.remove("candidates");
    // Unlike the requests above, null is not an omission here: only a
    // report that is clear about it may start another run.
    let continue_loop = match fields.remove("continue_loop") {
        None => Ok(true),
        Some(Value::Bool(allowed)) => Ok(allowed),
        Some(_) => Err("continue_loop must be true or false"),
    };

    let result: RunResult = serde_json::from_value(value)?;
    if result.summary.trim().is_empty() {
        bail!("summary must not be empty");
    }
    for artifact in &result.artifacts {
        let Some((scheme, remainder)) = artifact.split_once(':') else {
            bail!("artifact must be an absolute URL: {artifact}");
        };
        if !scheme.starts_with(|character: char| character.is_ascii_alphabetic())
            || !scheme.chars().all(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '+' | '-' | '.')
            })
            || remainder.is_empty()
            || artifact.chars().any(char::is_whitespace)
        {
            bail!("invalid artifact URL: {artifact}");
        }
    }
    Ok(Report {
        content,
        result,
        next_run: optional(next_run),
        memory: optional(memory).map(|field| field.and_then(validate_memory)),
        follow_up: optional(follow_up).map(|field| field.and_then(validate_follow_up)),
        hold: optional(hold).map(|field| field.and_then(validate_hold)),
        candidates: optional(candidates),
        continue_loop,
    })
}

fn optional<T: DeserializeOwned>(value: Option<Value>) -> Option<Result<T, String>> {
    value
        .filter(|value| !value.is_null())
        .map(|value| serde_json::from_value(value).map_err(|error| error.to_string()))
}

/// Count the canonical JSON bytes without allocating a second encoded copy.
struct MemoryBudget(usize);

impl Write for MemoryBudget {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self.0.checked_sub(bytes.len()).ok_or_else(|| {
            io::Error::other(format!("memory exceeds {MAX_MEMORY_BYTES} bytes of JSON"))
        })?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn validate_memory(memory: Memory) -> Result<Memory, String> {
    serde_json::to_writer(MemoryBudget(MAX_MEMORY_BYTES), &memory)
        .map_err(|error| error.to_string())?;
    if memory.decision.trim().is_empty()
        && memory.watch.is_empty()
        && memory.next_check.trim().is_empty()
    {
        return Err("memory must contain a decision, a watch URL or a next check".into());
    }
    if [&memory.decision, &memory.next_check]
        .into_iter()
        .any(|text| {
            text.chars()
                .any(|ch| !matches!(ch, '\n' | '\t') && unsafe_text_char(ch))
        })
    {
        return Err(
            "memory text must not contain control characters other than tabs and newlines".into(),
        );
    }
    if memory.watch.iter().any(|url| !absolute_http_url(url)) {
        return Err("memory.watch entries must be absolute HTTP(S) URLs".into());
    }
    Ok(memory)
}

pub(super) fn simple_id(key: &str) -> bool {
    key.len() <= MAX_KEY_BYTES
        && key
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b':'))
}

fn validate_follow_up(request: FollowUpRequest) -> Result<FollowUpRequest, String> {
    if !simple_id(&request.key) {
        return Err(format!(
            "follow_up.key must be a simple ID of 1–{MAX_KEY_BYTES} ASCII bytes"
        ));
    }
    if !one_line(&request.reason) {
        return Err(format!(
            "follow_up.reason must be one nonblank line of at most {MAX_REASON_CHARS} characters"
        ));
    }
    if request
        .reference
        .as_deref()
        .is_some_and(|url| url.len() > MAX_REF_BYTES || !absolute_http_url(url))
    {
        return Err(format!(
            "follow_up.ref must be an absolute HTTP(S) URL of at most {MAX_REF_BYTES} bytes"
        ));
    }
    Ok(request)
}

fn validate_hold(field: HoldField) -> Result<HoldRequest, String> {
    let request = match field {
        HoldField {
            pr: Some(pr),
            head: Some(mut head),
            reason: Some(reason),
            resolved: None,
        } => {
            // An abbreviated ID can come to name another commit later.
            if !matches!(head.len(), 40 | 64) || !head.bytes().all(|byte| byte.is_ascii_hexdigit())
            {
                return Err(
                    "hold.head must be a full commit ID of 40 or 64 hexadecimal digits".into(),
                );
            }
            // Git prints IDs in lowercase; keep the one spelling to compare with.
            head.make_ascii_lowercase();
            if !one_line(&reason) {
                return Err(format!(
                    "hold.reason must be one nonblank line of at most {MAX_REASON_CHARS} characters"
                ));
            }
            HoldRequest::Hold { pr, head, reason }
        }
        HoldField {
            pr: None,
            head: None,
            reason: None,
            resolved: Some(pr),
        } => HoldRequest::Resolve(pr),
        _ => return Err("hold must contain either pr, head and reason, or only resolved".into()),
    };
    let (HoldRequest::Hold { pr, .. } | HoldRequest::Resolve(pr)) = &request;
    if !pull_request_url(pr) {
        return Err(format!(
            "hold must name the pull request by its absolute HTTP(S) URL of at most \
             {MAX_REF_BYTES} bytes, without query or fragment and ending in its number"
        ));
    }
    Ok(request)
}

/// A reason is shown on one line, also to the next run.
fn one_line(text: &str) -> bool {
    !text.trim().is_empty()
        && text.chars().count() <= MAX_REASON_CHARS
        && !text.chars().any(unsafe_text_char)
}

fn unsafe_text_char(ch: char) -> bool {
    ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}')
}

/// One spelling per pull request, so that a later report can name the same
/// one: no query or fragment, and its number last.
fn pull_request_url(url: &str) -> bool {
    let Some((_, rest)) = url.split_once("://") else {
        return false;
    };
    let Some((_, path)) = rest.split_once('/') else {
        return false;
    };
    let number = path.rsplit_once('/').map_or(path, |(_, last)| last);
    url.len() <= MAX_REF_BYTES
        && absolute_http_url(url)
        && !rest.contains(['?', '#'])
        && !number.is_empty()
        && number.bytes().all(|byte| byte.is_ascii_digit())
}

/// A URL to revisit must provide a host, not just an HTTP(S) scheme.
fn absolute_http_url(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return false;
    }
    let mut bytes = rest.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            if !(0..2).all(|_| bytes.next().is_some_and(|b| b.is_ascii_hexdigit())) {
                return false;
            }
        } else if !byte.is_ascii_graphic() || b"\"<>\\^`{|}".contains(&byte) {
            return false;
        }
    }
    // Do not propagate embedded credentials to other sessions or the dashboard.
    let host_port = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let port = if let Some(bracketed) = host_port.strip_prefix('[') {
        let Some((ip, suffix)) = bracketed.split_once(']') else {
            return false;
        };
        if ip.parse::<Ipv6Addr>().is_err() {
            return false;
        }
        if suffix.is_empty() {
            return true;
        }
        let Some(port) = suffix.strip_prefix(':') else {
            return false;
        };
        Some(port)
    } else {
        let (host, port) = match host_port.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (host_port, None),
        };
        if !host
            .strip_suffix('.')
            .unwrap_or(host)
            .split('.')
            .all(|label| {
                !label.is_empty()
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            })
        {
            return false;
        }
        port
    };
    port.is_none_or(|port| {
        port.is_empty() || (port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u16>().is_ok())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Outcome;
    use serde_json::json;

    fn parse(value: Value) -> Result<Report> {
        let file = tempfile::NamedTempFile::new().unwrap();
        serde_json::to_writer(file.as_file(), &value).unwrap();
        read_result(file.path())
    }

    #[test]
    fn optional_errors_preserve_outcome_and_sibling_requests() {
        let report = parse(json!({
            "outcome": "no_changes",
            "summary": "The regular check completed",
            "next_run": {"after": "4h"},
            "memory": {"decision": "Up to date", "unexpected": true},
            "follow_up": {
                "after": "15m",
                "key": "github:pr:123",
                "reason": "Check for fresh results",
                "ref": "HTTPS://example.test/check?branch=release%2F1#ci"
            }
        }))
        .unwrap();
        assert!(matches!(report.result.outcome, Outcome::NoChanges));
        assert!(matches!(report.memory, Some(Err(_))));
        assert_eq!(report.next_run.unwrap().unwrap().after, "4h");
        assert_eq!(report.follow_up.unwrap().unwrap().key, "github:pr:123");

        let report = parse(json!({
            "outcome": "success",
            "summary": "The PR was opened",
            "next_run": "tomorrow",
            "memory": {"watch": ["http://[::1]:8080/check"]},
            "follow_up": {"after": "7d", "key": "pr-123-ci", "reason": "Check", "ref": "/check"}
        }))
        .unwrap();
        assert!(matches!(report.next_run, Some(Err(_))));
        assert!(matches!(report.follow_up, Some(Err(_))));
        assert_eq!(
            report.memory.unwrap().unwrap().watch,
            ["http://[::1]:8080/check"]
        );
    }

    #[test]
    fn null_optional_fields_do_not_relax_business_validation() {
        let report = parse(json!({
            "outcome": "failed", "summary": "Tool exited", "next_run": null, "memory": null,
            "follow_up": null, "hold": null
        }))
        .unwrap();
        assert!(report.next_run.is_none() && report.memory.is_none() && report.follow_up.is_none());
        assert!(report.hold.is_none());
        assert!(
            parse(json!({
                "outcome": "success", "summary": "Done", "memory": null, "unexpected": true
            }))
            .is_err()
        );
    }

    #[test]
    fn only_an_omitted_or_true_continue_loop_lets_the_loop_go_on() {
        let check = |continue_loop: Option<Value>| {
            let mut report = json!({
                "outcome": "success", "summary": "Done",
                "memory": {"decision": "One batch left"}
            });
            if let Some(value) = continue_loop {
                report["continue_loop"] = value;
            }
            let report = parse(report).unwrap();
            assert!(matches!(report.result.outcome, Outcome::Success));
            assert!(matches!(report.memory, Some(Ok(_))));
            report.continue_loop
        };
        assert_eq!(check(None), Ok(true));
        assert_eq!(check(Some(json!(true))), Ok(true));
        assert_eq!(check(Some(json!(false))), Ok(false));
        for invalid in [json!(null), json!("false"), json!(0), json!({}), json!([])] {
            assert!(check(Some(invalid.clone())).is_err(), "{invalid}");
        }
    }

    #[test]
    fn an_invalid_hold_costs_neither_the_result_nor_another_field() {
        let url = "https://github.com/OWNER/REPO/pull/123";
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let check = |hold: Value| {
            let report = parse(json!({
                "outcome": "success", "summary": "Left for the release",
                "memory": {"decision": "Wait for the release"}, "hold": hold
            }))
            .unwrap();
            assert!(matches!(report.result.outcome, Outcome::Success));
            assert!(matches!(report.memory, Some(Ok(_))));
            report.hold.unwrap()
        };
        assert_eq!(
            check(json!({"pr": url, "head": sha.to_uppercase(), "reason": "Release PR #456"})),
            Ok(HoldRequest::Hold {
                pr: url.into(),
                head: sha.into(),
                reason: "Release PR #456".into(),
            })
        );
        assert_eq!(
            check(json!({"resolved": url, "pr": null})),
            Ok(HoldRequest::Resolve(url.into()))
        );
        for hold in [
            json!({"pr": url, "head": &sha[..39], "reason": "Wait"}),
            json!({"pr": url, "head": sha.replace('0', "g"), "reason": "Wait"}),
            json!({"pr": url, "head": sha, "reason": "Wait\nthen merge"}),
            json!({"pr": url, "head": sha, "reason": "x".repeat(MAX_REASON_CHARS + 1)}),
            json!({"pr": url, "head": sha}),
            json!({"pr": url, "head": sha, "reason": "Wait", "resolved": url}),
            json!({"pr": url, "head": sha, "reason": "Wait", "approved": true}),
            json!({}),
            json!("held"),
            json!({"resolved": true}),
            json!({"resolved": format!("{url}/files")}),
            json!({"resolved": format!("{url}?diff=split")}),
            json!({"resolved": format!("{url}#discussion")}),
            json!({"resolved": "https://123"}),
            json!({"resolved": "https://example.test?next=/pull/123"}),
            json!({"resolved": "https://user@github.com/OWNER/REPO/pull/123"}),
            json!({"resolved": "github.com/OWNER/REPO/pull/123"}),
        ] {
            assert!(check(hold.clone()).is_err(), "{hold}");
        }
    }

    #[test]
    fn memory_size_is_canonical_json_bytes_including_escaping_and_defaults() {
        let empty = serde_json::to_vec(&Memory {
            decision: String::new(),
            watch: Vec::new(),
            next_check: String::new(),
        })
        .unwrap()
        .len();
        let mut decision = "é\n".repeat((MAX_MEMORY_BYTES - empty) / 4);
        decision.push_str(&"x".repeat((MAX_MEMORY_BYTES - empty) % 4));
        let check = |decision| {
            parse(
                json!({"outcome": "success", "summary": "Done", "memory": {"decision": decision}}),
            )
            .unwrap()
            .memory
            .unwrap()
        };
        assert!(check(decision.clone()).is_ok());
        decision.push('x');
        assert!(check(decision).is_err());
        assert!(check(" \t\n".into()).is_err());
    }

    #[test]
    fn memory_rejects_invalid_watch_urls_and_control_characters() {
        for memory in [
            json!({"decision": "CI check passed\u{001b}[1m"}),
            json!({"next_check": "Check again\r"}),
            json!({"decision": "CI check passed", "watch": ["https:///checks"]}),
        ] {
            let report = parse(json!({
                "outcome": "success", "summary": "Done", "memory": memory
            }))
            .unwrap();
            assert!(matches!(report.memory, Some(Err(_))));
        }
    }

    #[test]
    fn follow_up_rejects_invalid_delay_key_reason_and_url() {
        let check = |after: &str, key: &str, reason: &str, reference: Option<&str>| {
            parse(json!({
                "outcome": "success", "summary": "Done",
                "follow_up": {"after": after, "key": key, "reason": reason, "ref": reference}
            }))
            .unwrap()
            .follow_up
            .unwrap()
        };
        assert!(check("6d 23h 59m 59s", "pr-123-ci", "Check CI", None::<&str>).is_ok());
        for delay in ["14m 59s", "7d", "7d 1s", "tomorrow", "15m\t1s"] {
            assert!(check(delay, "pr-123-ci", "Check CI", None).is_err());
        }
        for key in ["", "pr/123", "pr 123", &"x".repeat(MAX_KEY_BYTES + 1)] {
            assert!(check("15m", key, "Check CI", None).is_err());
        }
        for reason in ["   ", "Check\nCI", &"x".repeat(MAX_REASON_CHARS + 1)] {
            assert!(check("15m", "pr-123-ci", reason, None).is_err());
        }
        for url in [
            "https:///check",
            "ssh://example.test/check",
            "https://example.test:99999/check",
            "https://user@example.test/check",
            "https://example.test/a b",
            "https://example.test/%xy",
            "https://[xyz]/check",
            &format!("https://example.test/{}", "a".repeat(MAX_REF_BYTES)),
        ] {
            assert!(
                check("15m", "pr-123-ci", "Check CI", Some(url)).is_err(),
                "{url}"
            );
        }
    }
}
