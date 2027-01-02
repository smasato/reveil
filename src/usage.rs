//! Usage-aware scheduling.
//!
//! The daemon reads provider usage limits with a command (by default
//! `omp usage --json`) and uses them two ways:
//!
//! - Defer: when a scheduled run is about to start and every account of
//!   its model's provider has a window below `defer_below` percent, the run
//!   waits until the earliest time some account has room again.
//! - Pull forward: when a window with room left resets soon, tasks whose
//!   next run is near start one run early, so the room is not lost. An
//!   early run that starts omp takes the place of the task's next regular
//!   occurrence.
//!
//! Windows are named `<provider>/<window>`, such as `anthropic/5h`: the
//! provider of the usage report and the `scope.windowId` of the limit.
//! Model-specific, product-specific, and non-shared sub-limits, as well as
//! limits without a reset time, are ignored.

use chrono::{DateTime, TimeDelta, Utc};
use eyre::{Result, bail, eyre};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::process::Stdio;
use std::time::Duration;

use crate::model::Task;

/// Upper bound for one usage command.
pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);

/// Largest usage report read; a longer one is an error.
const MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;

/// Error output kept in the failure message.
const ERROR_TAIL_CHARS: usize = 300;

/// The `[usage]` table of the main config, validated.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UsagePolicy {
    /// Program and arguments that print the usage report as JSON.
    pub command: Vec<String>,
    /// How often the report is read again.
    pub refresh_secs: u64,
    /// Delay after a reset before a deferred run starts.
    pub defer_margin_secs: u64,
    /// How far ahead a task's next run may be to be pulled forward.
    pub pull_lookahead_secs: u64,
    /// Provider of the advisor of tasks without `advisor_model`.
    pub advisor_provider: Option<String>,
    /// Rules by window name, such as `anthropic/5h`.
    pub windows: BTreeMap<String, WindowPolicy>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WindowPolicy {
    /// Runs wait while the window has less than this percent left.
    pub defer_below: Option<f64>,
    /// When to start extra runs before the window resets.
    pub pull: Option<Pull>,
    /// Extra runs start only while the window has at least this percent
    /// left, whichever window triggered them.
    #[serde(default)]
    pub pull_floor: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pull {
    /// The window resets within this many seconds.
    pub within_secs: u64,
    /// The window has at least this percent left.
    pub min_remaining: f64,
}

/// One reading of the usage report.
#[derive(Clone, Debug, Serialize)]
pub struct Snapshot {
    pub fetched_at: DateTime<Utc>,
    /// Accounts by provider; omp switches to an account that has room.
    pub providers: BTreeMap<String, Vec<Account>>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Account {
    pub windows: Vec<Window>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Window {
    /// `<provider>/<window>`.
    pub key: String,
    /// Percent left when the report was read.
    pub remaining: f64,
    pub resets_at: DateTime<Utc>,
}

impl Window {
    /// Percent left at `now`: a window whose reset has passed is full.
    fn remaining_at(&self, now: DateTime<Utc>) -> f64 {
        if self.resets_at <= now {
            100.0
        } else {
            self.remaining
        }
    }
}

/// Why runs on a provider wait, and until when.
#[derive(Clone, Debug, PartialEq)]
pub struct Block {
    pub until: DateTime<Utc>,
    pub why: String,
}

/// A window with room left that resets soon.
#[derive(Clone, Debug, PartialEq)]
pub struct Surplus {
    pub key: String,
    pub remaining: f64,
    pub resets_at: DateTime<Utc>,
}

/// How far apart two reported resets of one window may be and still name
/// the same reset. `omp usage` reports a reset with up to a second of
/// jitter between reads, while a window's next reset is hours away.
pub const RESET_JITTER: TimeDelta = TimeDelta::minutes(5);

/// Whether `a` and `b` are the same reset of a window, read at different
/// times.
pub fn same_reset(a: DateTime<Utc>, b: DateTime<Utc>) -> bool {
    (a - b).abs() <= RESET_JITTER
}

/// The provider part of a model reference such as `anthropic/claude-x:high`.
pub fn provider_of(model: &str) -> Option<&str> {
    model
        .split_once('/')
        .map(|(provider, _)| provider)
        .filter(|provider| !provider.is_empty())
}

/// Event reason of a run pulled forward for `surplus`, such as
/// `... anthropic/7d has 58% left and resets at 2026-11-27 04:00:00 UTC`.
pub fn pull_reason(surplus: &Surplus) -> String {
    format!(
        "run pulled forward for usage: {} has {:.0}% left and resets at {}",
        surplus.key, surplus.remaining, surplus.resets_at
    )
}

/// Read a legacy event that predates structured window and reset fields.
pub(crate) fn parse_pull_reason(reason: &str) -> Option<(String, DateTime<Utc>)> {
    let rest = reason.strip_prefix("run pulled forward for usage: ")?;
    let (key, _) = rest.split_once(" has ")?;
    let (_, reset) = rest.rsplit_once(" and resets at ")?;
    let resets_at =
        chrono::NaiveDateTime::parse_from_str(reset.strip_suffix(" UTC")?, "%Y-%m-%d %H:%M:%S%.f")
            .ok()?
            .and_utc();
    Some((key.to_owned(), resets_at))
}

/// Restoring a run, unlike marking its reset as used, also needs the
/// percentage. Keep accepting old marks even when that part is unreadable.
pub(crate) fn parse_pull_surplus(reason: &str) -> Option<Surplus> {
    let (key, resets_at) = parse_pull_reason(reason)?;
    let (_, amount) = reason.split_once(" has ")?;
    let (remaining, _) = amount.split_once("% left and resets at ")?;
    Some(Surplus {
        key,
        remaining: remaining.parse().ok()?,
        resets_at,
    })
}

impl UsagePolicy {
    /// Providers of the task's model and of its advisor, when known.
    pub fn providers<'a>(&'a self, task: &'a Task) -> (Option<&'a str>, Option<&'a str>) {
        let main = task.model.as_deref().and_then(provider_of);
        if task.advisor_enabled == Some(false) {
            return (main, None);
        }
        let advisor = match task.advisor_model.as_deref() {
            Some(model) => provider_of(model),
            None => self.advisor_provider.as_deref(),
        };
        (main, advisor)
    }

    /// The windows of `account` below their `defer_below` at `now`, with
    /// the threshold each one missed.
    fn low<'a>(&self, account: &'a Account, now: DateTime<Utc>) -> Vec<(&'a Window, f64)> {
        account
            .windows
            .iter()
            .filter_map(|window| {
                let threshold = self.windows.get(&window.key)?.defer_below?;
                (window.remaining_at(now) < threshold).then_some((window, threshold))
            })
            .collect()
    }

    /// Why runs on `provider` should wait at `now`: every account has a
    /// window below its threshold. The block lasts until the earliest time
    /// some account has all its low windows reset. `None` when an account
    /// has room, or when the report says nothing about the provider.
    pub fn block(&self, snapshot: &Snapshot, provider: &str, now: DateTime<Utc>) -> Option<Block> {
        let accounts = snapshot.providers.get(provider)?;
        let mut best: Option<Block> = None;
        for account in accounts {
            let low = self.low(account, now);
            let until = low.iter().map(|(window, _)| window.resets_at).max()?;
            if best.as_ref().is_none_or(|block| until < block.until) {
                let why = low
                    .iter()
                    .map(|(window, threshold)| {
                        format!(
                            "{} {:.0}% left < {:.0}%",
                            window.key, window.remaining, threshold
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                best = Some(Block { until, why });
            }
        }
        best
    }

    /// `(window, floor)` of the `provider` windows that set `pull_floor`.
    fn floors<'a>(&'a self, provider: &'a str) -> impl Iterator<Item = (&'a str, f64)> + 'a {
        self.windows.iter().filter_map(move |(key, policy)| {
            let floor = policy.pull_floor?;
            let (owner, _) = key.split_once('/')?;
            (owner == provider).then_some((key.as_str(), floor))
        })
    }

    /// Whether `account` of `provider` may take an early run at `now`: no
    /// window is below its `defer_below`, and every window with a
    /// `pull_floor` is reported and at or above it. A missing window counts
    /// as below its floor, so a partial report cannot start early runs.
    fn pullable(&self, provider: &str, account: &Account, now: DateTime<Utc>) -> bool {
        self.low(account, now).is_empty()
            && self.floors(provider).all(|(key, floor)| {
                account
                    .windows
                    .iter()
                    .any(|window| window.key == key && window.remaining_at(now) >= floor)
            })
    }

    /// Whether a task using `provider` may get an early run at `now`: some
    /// account is [pullable](Self::pullable). A provider missing from the
    /// report passes only when none of its windows sets a `pull_floor`.
    pub fn allows_pull(&self, snapshot: &Snapshot, provider: &str, now: DateTime<Utc>) -> bool {
        match snapshot.providers.get(provider) {
            Some(accounts) => accounts
                .iter()
                .any(|account| self.pullable(provider, account, now)),
            None => self.floors(provider).next().is_none(),
        }
    }

    /// The earliest-resetting window of `provider` that resets within its
    /// `pull` time with at least its `pull` share left, on a pullable
    /// account.
    pub fn surplus(
        &self,
        snapshot: &Snapshot,
        provider: &str,
        now: DateTime<Utc>,
    ) -> Option<Surplus> {
        snapshot
            .providers
            .get(provider)?
            .iter()
            .filter(|account| self.pullable(provider, account, now))
            .flat_map(|account| &account.windows)
            .filter(|window| {
                let Some(pull) = self.windows.get(&window.key).and_then(|policy| policy.pull)
                else {
                    return false;
                };
                let within = i64::try_from(pull.within_secs)
                    .ok()
                    .and_then(TimeDelta::try_seconds)
                    .unwrap_or(TimeDelta::MAX);
                window.resets_at > now
                    && window.resets_at - now <= within
                    && window.remaining >= pull.min_remaining
            })
            .min_by_key(|window| window.resets_at)
            .map(|window| Surplus {
                key: window.key.clone(),
                remaining: window.remaining,
                resets_at: window.resets_at,
            })
    }
}

#[derive(Deserialize)]
struct RawReport {
    #[serde(default)]
    reports: Vec<RawProvider>,
}

#[derive(Deserialize)]
struct RawProvider {
    provider: String,
    #[serde(default)]
    limits: Vec<RawLimit>,
}

#[derive(Deserialize)]
struct RawLimit {
    id: String,
    scope: Option<RawScope>,
    window: Option<RawWindow>,
    amount: Option<RawAmount>,
}

#[derive(Deserialize)]
struct RawScope {
    #[serde(rename = "windowId")]
    window_id: Option<String>,
    #[serde(rename = "modelId")]
    model_id: Option<String>,
    shared: Option<bool>,
}

#[derive(Deserialize)]
struct RawWindow {
    #[serde(rename = "resetsAt")]
    resets_at: Option<i64>,
}

#[derive(Deserialize)]
struct RawAmount {
    #[serde(rename = "remainingFraction")]
    remaining_fraction: Option<f64>,
}

/// Whether `limit` represents a provider-wide window rather than a
/// model-specific, pool-specific, product-specific, or non-shared sub-limit.
fn is_provider_window(report: &RawProvider, limit: &RawLimit, window: &str) -> bool {
    let Some(scope) = limit.scope.as_ref() else {
        return false;
    };
    if scope.model_id.is_some() || scope.shared == Some(false) {
        return false;
    }
    // When the same account reports an explicitly shared limit for this window,
    // ignore unshared sibling limits for that window (e.g. tier-only buckets).
    if scope.shared != Some(true)
        && report.limits.iter().any(|other| {
            other
                .scope
                .as_ref()
                .is_some_and(|s| s.shared == Some(true) && s.window_id.as_deref() == Some(window))
        })
    {
        return false;
    }
    let mut parts = limit.id.split(':');
    let (Some(first), second, third, fourth) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    if fourth.is_some() {
        return false;
    }
    let (Some(mid), Some(tail)) = (second, third) else {
        return true;
    };
    // Accept 3-part provider-wide ids only when the third segment names the
    // window itself (e.g. `xai-oauth:credits:1w`, `zai:tokens:5h`,
    // `synthetic:usd:7d`) or for `<provider>:quota:<period>` (e.g.
    // `devin:quota:daily`). This keeps model/pool/threshold qualifiers like
    // `anthropic:7d:fable`, `cursor:usd:individual-auto`, and
    // `umans:requests:soft` out of provider-wide windows.
    (tail == window && mid != window) || (first == report.provider && mid == "quota")
}

/// Parse an `omp usage --json` report read at `fetched_at`. Each report is
/// one account of its provider.
pub fn parse(text: &str, fetched_at: DateTime<Utc>) -> Result<Snapshot> {
    let raw: RawReport =
        serde_json::from_str(text).map_err(|error| eyre!("invalid usage report: {error}"))?;
    let mut providers: BTreeMap<String, Vec<Account>> = BTreeMap::new();
    for report in raw.reports {
        let windows = report
            .limits
            .iter()
            .filter_map(|limit| {
                let window = limit.scope.as_ref()?.window_id.as_deref()?;
                if !is_provider_window(&report, limit, window) {
                    return None;
                }
                let resets_at = DateTime::from_timestamp_millis(limit.window.as_ref()?.resets_at?)?;
                let fraction = limit.amount.as_ref()?.remaining_fraction?;
                Some(Window {
                    key: format!("{}/{window}", report.provider),
                    remaining: (fraction * 100.0).clamp(0.0, 100.0),
                    resets_at,
                })
            })
            .collect();
        providers
            .entry(report.provider)
            .or_default()
            .push(Account { windows });
    }
    Ok(Snapshot {
        fetched_at,
        providers,
    })
}

/// Run `command` and parse its report.
pub async fn fetch(command: &[String]) -> Result<Snapshot> {
    let (program, args) = command
        .split_first()
        .ok_or_else(|| eyre!("usage command is empty"))?;
    let child = tokio::process::Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| eyre!("start usage command {program}: {error}"))?;
    let output = tokio::time::timeout(COMMAND_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| {
            eyre!(
                "usage command timed out after {}s",
                COMMAND_TIMEOUT.as_secs()
            )
        })??;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let tail: String = stderr
            .trim()
            .chars()
            .rev()
            .take(ERROR_TAIL_CHARS)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        bail!("usage command exited with {}: {tail}", output.status);
    }
    if output.stdout.len() > MAX_OUTPUT_BYTES {
        bail!("usage report exceeds {MAX_OUTPUT_BYTES} bytes");
    }
    let text = String::from_utf8(output.stdout).map_err(|_| eyre!("usage report is not UTF-8"))?;
    parse(&text, Utc::now())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> DateTime<Utc> {
        text.parse().unwrap()
    }

    fn millis(text: &str) -> i64 {
        at(text).timestamp_millis()
    }

    /// Two Codex accounts (one out of spend) and one Claude account with a
    /// model-specific and an unbounded limit.
    fn report() -> String {
        serde_json::json!({
            "reports": [
                {"provider": "anthropic", "limits": [
                    {"id": "anthropic:5h", "scope": {"windowId": "5h"},
                     "window": {"resetsAt": millis("2026-11-26T12:00:00Z")},
                     "amount": {"remainingFraction": 0.12}},
                    {"id": "anthropic:7d", "scope": {"windowId": "7d"},
                     "window": {"resetsAt": millis("2026-11-29T00:00:00Z")},
                     "amount": {"remainingFraction": 0.6}},
                    {"id": "anthropic:7d:fable", "scope": {"windowId": "7d"},
                     "window": {"resetsAt": millis("2026-11-29T00:00:00Z")},
                     "amount": {"remainingFraction": 0.0}},
                    {"id": "anthropic:extra", "scope": {"windowId": "extra"},
                     "window": {"resetsAt": null},
                     "amount": {"remainingFraction": 0.0}}
                ]},
                {"provider": "openai-codex", "limits": [
                    {"id": "openai-codex:primary", "scope": {"windowId": "5h"},
                     "window": {"resetsAt": millis("2026-11-26T11:00:00Z")},
                     "amount": {"remainingFraction": 0.9}},
                    {"id": "openai-codex:spend-cap", "scope": {"windowId": "spend-cap"},
                     "window": {"resetsAt": millis("2026-12-01T00:00:00Z")},
                     "amount": {"remainingFraction": 0.0}}
                ]},
                {"provider": "openai-codex", "limits": [
                    {"id": "openai-codex:primary", "scope": {"windowId": "7d"},
                     "window": {"resetsAt": millis("2026-11-30T00:00:00Z")},
                     "amount": {"remainingFraction": 0.05}}
                ]}
            ]
        })
        .to_string()
    }

    fn policy() -> UsagePolicy {
        let window = |defer_below: Option<f64>, pull: Option<(u64, f64)>| WindowPolicy {
            defer_below,
            pull: pull.map(|(within_secs, min_remaining)| Pull {
                within_secs,
                min_remaining,
            }),
            pull_floor: None,
        };
        UsagePolicy {
            command: vec!["omp".into()],
            refresh_secs: 300,
            defer_margin_secs: 300,
            pull_lookahead_secs: 5 * 3600,
            advisor_provider: Some("openai-codex".into()),
            windows: BTreeMap::from([
                (
                    "anthropic/5h".into(),
                    window(Some(15.0), Some((2 * 3600, 30.0))),
                ),
                (
                    "anthropic/7d".into(),
                    window(Some(10.0), Some((24 * 3600, 30.0))),
                ),
                (
                    "openai-codex/5h".into(),
                    window(Some(15.0), Some((2 * 3600, 30.0))),
                ),
                ("openai-codex/7d".into(), window(Some(10.0), None)),
                ("openai-codex/spend-cap".into(), window(Some(1.0), None)),
            ]),
        }
    }

    #[test]
    fn parse_skips_model_specific_and_unbounded_limits() {
        let snapshot = parse(&report(), at("2026-11-26T10:00:00Z")).unwrap();
        let claude: Vec<_> = snapshot.providers["anthropic"][0]
            .windows
            .iter()
            .map(|window| window.key.as_str())
            .collect();
        assert_eq!(claude, ["anthropic/5h", "anthropic/7d"]);
        assert_eq!(snapshot.providers["openai-codex"].len(), 2);
        assert!((snapshot.providers["anthropic"][0].windows[0].remaining - 12.0).abs() < 1e-9);
        assert!(parse("not json", Utc::now()).is_err());
    }

    #[test]
    fn parse_accepts_three_part_provider_windows_while_excluding_model_and_product_limits() {
        let reset = millis("2026-11-27T00:00:00Z");
        let payload = serde_json::json!({
            "reports": [
                {"provider": "devin", "limits": [
                    {"id": "devin:credits:prompt", "scope": {"tier": "Free", "windowId": "monthly"},
                     "window": {"resetsAt": null}, "amount": {"remainingFraction": 1.0}},
                    {"id": "devin:quota:daily", "scope": {"tier": "Free", "windowId": "1d"},
                     "window": {"resetsAt": reset}, "amount": {"remainingFraction": 0.8}},
                    {"id": "devin:quota:weekly", "scope": {"tier": "Free", "windowId": "7d"},
                     "window": {"resetsAt": reset}, "amount": {"remainingFraction": 0.5}}
                ]},
                {"provider": "xai-oauth", "limits": [
                    {"id": "xai-oauth:credits:1w", "scope": {"shared": true, "windowId": "1w"},
                     "window": {"resetsAt": reset}, "amount": {"remainingFraction": 0.7}},
                    {"id": "xai-oauth:product:grokbot:1w", "scope": {"shared": true, "windowId": "1w"},
                     "window": {"resetsAt": reset}, "amount": {"remainingFraction": 0.0}},
                    {"id": "xai-oauth:product:api:1w", "scope": {"shared": true, "windowId": "1w"},
                     "window": {"resetsAt": reset}, "amount": {"remainingFraction": 0.0}}
                ]},
                {"provider": "openai-codex", "limits": [
                    {"id": "openai-codex:primary", "scope": {"shared": true, "windowId": "5h"},
                     "window": {"resetsAt": reset}, "amount": {"remainingFraction": 0.9}},
                    {"id": "openai-codex:spark:primary", "scope": {"shared": true, "modelId": "gpt-spark", "windowId": "5h"},
                     "window": {"resetsAt": reset}, "amount": {"remainingFraction": 0.0}}
                ]},
                {"provider": "zai", "limits": [
                    {"id": "zai:tokens:5h", "scope": {"shared": true, "windowId": "5h"},
                     "window": {"resetsAt": reset}, "amount": {"remainingFraction": 0.6}},
                    {"id": "zai:features:zread:5h", "scope": {"shared": false, "tier": "zread", "windowId": "5h"},
                     "window": {"resetsAt": reset}, "amount": {"remainingFraction": 0.0}}
                ]},
                {"provider": "cursor", "limits": [
                    {"id": "cursor:usd:individual-auto", "scope": {"provider": "cursor", "windowId": "weekly"},
                     "window": {"resetsAt": reset}, "amount": {"remainingFraction": 0.0}},
                    {"id": "cursor:usd:individual-api", "scope": {"provider": "cursor", "windowId": "weekly"},
                     "window": {"resetsAt": reset}, "amount": {"remainingFraction": 0.9}},
                    {"id": "cursor:usd:individual-ondemand", "scope": {"provider": "cursor", "windowId": "monthly"},
                     "window": {"resetsAt": reset}, "amount": {"remainingFraction": 0.5}}
                ]},
                {"provider": "umans", "limits": [
                    {"id": "umans:requests", "scope": {"shared": true, "windowId": "5h"},
                     "window": {"resetsAt": reset}, "amount": {"remainingFraction": 0.8}},
                    {"id": "umans:requests:soft", "scope": {"shared": true, "windowId": "5h"},
                     "window": {"resetsAt": reset}, "amount": {"remainingFraction": 0.2}},
                    {"id": "umans:requests:hard", "scope": {"shared": true, "windowId": "5h"},
                     "window": {"resetsAt": reset}, "amount": {"remainingFraction": 0.0}}
                ]}
            ]
        })
        .to_string();
        let snapshot = parse(&payload, at("2026-11-26T10:00:00Z")).unwrap();
        let keys = |provider: &str| -> Vec<(&str, f64)> {
            snapshot.providers[provider][0]
                .windows
                .iter()
                .map(|w| (w.key.as_str(), w.remaining))
                .collect()
        };
        assert_eq!(keys("devin"), [("devin/1d", 80.0), ("devin/7d", 50.0)]);
        assert_eq!(keys("xai-oauth"), [("xai-oauth/1w", 70.0)]);
        assert_eq!(keys("openai-codex"), [("openai-codex/5h", 90.0)]);
        assert_eq!(keys("zai"), [("zai/5h", 60.0)]);
        assert_eq!(keys("cursor"), []);
        assert_eq!(keys("umans"), [("umans/5h", 80.0)]);
    }

    #[test]
    fn a_provider_blocks_until_some_account_has_room() {
        let snapshot = parse(&report(), at("2026-11-26T10:00:00Z")).unwrap();
        let policy = policy();
        let now = at("2026-11-26T10:00:00Z");
        let block = policy.block(&snapshot, "anthropic", now).unwrap();
        assert_eq!(block.until, at("2026-11-26T12:00:00Z"));
        assert_eq!(block.why, "anthropic/5h 12% left < 15%");
        // Both Codex accounts are low: the spend cap resets on 12-01, the
        // other account's 7d window on 11-30, so runs wait until 11-30.
        let block = policy.block(&snapshot, "openai-codex", now).unwrap();
        assert_eq!(block.until, at("2026-11-30T00:00:00Z"));
        assert!(
            policy.block(&snapshot, "devin", now).is_none(),
            "unknown provider fails open"
        );
        assert!(
            policy
                .block(&snapshot, "anthropic", at("2026-11-26T12:00:00Z"))
                .is_none(),
            "a window whose reset passed is full"
        );
    }

    #[test]
    fn surplus_needs_a_soon_reset_room_left_and_an_unblocked_account() {
        let snapshot = parse(&report(), at("2026-11-26T10:00:00Z")).unwrap();
        let policy = policy();
        let now = at("2026-11-26T10:00:00Z");
        assert_eq!(
            policy.surplus(&snapshot, "anthropic", now),
            None,
            "5h has 12% left and 7d resets in three days"
        );
        assert_eq!(
            policy.surplus(&snapshot, "openai-codex", now),
            None,
            "the account with a resetting 5h window is out of spend"
        );
        let near_7d = at("2026-11-28T02:00:00Z");
        assert_eq!(
            policy.surplus(&snapshot, "anthropic", near_7d),
            Some(Surplus {
                key: "anthropic/7d".into(),
                remaining: 60.0,
                resets_at: at("2026-11-29T00:00:00Z"),
            })
        );
    }

    #[test]
    fn a_pull_floor_holds_early_runs_until_its_window_has_room() {
        let now = at("2026-11-26T10:00:00Z");
        let snapshot = |five_hours: f64| Snapshot {
            fetched_at: now,
            providers: BTreeMap::from([(
                "anthropic".into(),
                vec![Account {
                    windows: vec![
                        Window {
                            key: "anthropic/5h".into(),
                            remaining: five_hours,
                            resets_at: at("2026-11-26T13:00:00Z"),
                        },
                        Window {
                            key: "anthropic/7d".into(),
                            remaining: 60.0,
                            resets_at: at("2026-11-26T20:00:00Z"),
                        },
                    ],
                }],
            )]),
        };
        let mut policy = policy();
        policy.windows.get_mut("anthropic/5h").unwrap().pull_floor = Some(50.0);
        let tight = snapshot(40.0);
        assert!(!policy.allows_pull(&tight, "anthropic", now));
        assert_eq!(
            policy.surplus(&tight, "anthropic", now),
            None,
            "7d alone is not enough"
        );
        assert!(
            policy.block(&tight, "anthropic", now).is_none(),
            "the floor never defers"
        );
        let roomy = snapshot(70.0);
        assert!(policy.allows_pull(&roomy, "anthropic", now));
        assert_eq!(
            policy
                .surplus(&roomy, "anthropic", now)
                .map(|surplus| surplus.key),
            Some("anthropic/7d".into())
        );
        assert!(
            policy.allows_pull(&tight, "openai-codex", now),
            "an unknown provider without floors passes"
        );

        // 7d has room but the report lacks the 5h window: no early run.
        let mut partial = roomy.clone();
        partial.providers.get_mut("anthropic").unwrap()[0]
            .windows
            .retain(|window| window.key != "anthropic/5h");
        assert!(!policy.allows_pull(&partial, "anthropic", now));
        assert_eq!(policy.surplus(&partial, "anthropic", now), None);
        assert!(
            policy.block(&partial, "anthropic", now).is_none(),
            "deferral is unchanged"
        );
        let mut missing = roomy;
        missing.providers.remove("anthropic");
        assert!(
            !policy.allows_pull(&missing, "anthropic", now),
            "a provider with a floor must be reported"
        );
    }

    #[test]
    fn legacy_pull_marks_preserve_whole_and_fractional_seconds() {
        assert_eq!(
            parse_pull_reason(
                "run pulled forward for usage: anthropic/7d has 58% left and resets at 2026-11-27 04:00:00.394 UTC"
            ),
            Some(("anthropic/7d".into(), at("2026-11-27T04:00:00.394Z")))
        );
        assert_eq!(
            parse_pull_reason(
                "run pulled forward for usage: anthropic/7d has 58% left and resets at 2026-11-27 04:00:00 UTC"
            ),
            Some(("anthropic/7d".into(), at("2026-11-27T04:00:00Z")))
        );
        assert_eq!(parse_pull_reason("scheduled run queued"), None);
    }

    #[test]
    fn providers_come_from_the_model_and_the_advisor() {
        let policy = policy();
        let mut task: Task = serde_json::from_value(serde_json::json!({
            "id": "t", "description": "", "enabled": true, "prompt": "p",
            "repo": "/tmp", "base_remote": "origin", "base_branch": "main",
            "timezone": "Asia/Tokyo", "timeout_secs": 60,
            "model": "anthropic/claude-opus-5-5", "thinking": null,
            "rrule": "FREQ=DAILY", "dtstart": "2026-01-01T00:00:00"
        }))
        .unwrap();
        assert_eq!(
            policy.providers(&task),
            (Some("anthropic"), Some("openai-codex"))
        );
        task.advisor_enabled = Some(false);
        assert_eq!(policy.providers(&task), (Some("anthropic"), None));
        task.advisor_model = Some("anthropic/claude-opus-5-5:high".into());
        task.model = None;
        assert_eq!(policy.providers(&task), (None, None));
        task.advisor_enabled = Some(true);
        assert_eq!(policy.providers(&task), (None, Some("anthropic")));
    }
}
