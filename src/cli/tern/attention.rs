//! Which runs wait on a human, and for what.
//!
//! A run that stopped short of a clean finish blocks its task until someone
//! acts. The category names that next step. A run that cannot be told apart
//! stays unclassified; it is never guessed into a category.

use super::items;
use serde_json::Value;
use tern_sdk::ui::{Span, Tone};

pub(super) fn approval(run: &Value) -> Option<&Value> {
    run.get("approval").filter(|value| {
        value.is_object() && run["status"] == "attention" && run["finished_at"].is_null()
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Category {
    /// A live permission request, distinct from a report asking for review.
    NeedsApproval,
    /// The agent waits for an answer or a decision.
    NeedsReply,
    /// The daemon watches this PR for a qualifying merge.
    WaitingForMerge,
    /// The monitor has failed to verify the PR for several checks.
    CheckUnavailable,
    /// The PR does not qualify for an automatic release.
    ManualReview,
    /// The watched PR was closed without merging. The task is still locked.
    PrClosed,
    /// The run stopped without a result to act on.
    NeedsRecovery,
    /// Waits for a reply or for a merge; only the daemon can tell which.
    Unclassified,
    /// No longer blocks its task; history only.
    Released,
}

impl Category {
    /// In the order filters list them. Counts are indexed by discriminant,
    /// so this is the declaration order too.
    pub(super) const ALL: [Self; 9] = [
        Self::NeedsApproval,
        Self::NeedsReply,
        Self::WaitingForMerge,
        Self::CheckUnavailable,
        Self::ManualReview,
        Self::PrClosed,
        Self::NeedsRecovery,
        Self::Unclassified,
        Self::Released,
    ];

    pub(super) fn of(run: &Value) -> Option<Self> {
        let status = run["status"].as_str()?;
        // An interruption still settling holds the task even after a release,
        // and what it needs next is not known until the agent stops.
        if run["awaiting_stop"] == true
            || !matches!(
                status,
                "attention" | "failed" | "timed_out" | "interrupted" | "unknown"
            )
        {
            return None;
        }
        if run["released"] == true {
            return Some(Self::Released);
        }
        if status != "attention" {
            return Some(Self::NeedsRecovery);
        }
        match run["pr_check"]["state"].as_str() {
            Some("unavailable") => return Some(Self::CheckUnavailable),
            Some("manual") => return Some(Self::ManualReview),
            _ => {}
        }
        Some(match run["auto_clear_candidate"].as_bool() {
            Some(true) => Self::WaitingForMerge,
            Some(false) if run["pr_closed_unmerged"] == true => Self::PrClosed,
            // Only a report carries the pull request a merge could resolve, and
            // whether the task releases on that merge is the daemon's to say.
            None if !run["finished_at"].is_null() && pull_requests(run).next().is_some() => {
                Self::Unclassified
            }
            _ if approval(run).is_some() => Self::NeedsApproval,
            _ => Self::NeedsReply,
        })
    }

    pub(super) fn needs_action(self) -> bool {
        matches!(
            self,
            Self::NeedsApproval
                | Self::NeedsReply
                | Self::CheckUnavailable
                | Self::ManualReview
                | Self::PrClosed
                | Self::NeedsRecovery
                | Self::Unclassified
        )
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::NeedsApproval => "Needs approval",
            Self::NeedsReply => "Needs reply",
            Self::WaitingForMerge => "Waiting for merge",
            Self::CheckUnavailable => "Check unavailable",
            Self::ManualReview => "Manual review required",
            Self::PrClosed => "PR closed",
            Self::NeedsRecovery => "Needs recovery",
            Self::Unclassified => "Unclassified",
            Self::Released => "Released",
        }
    }

    /// The CLI and existing saved reply filters include permission requests.
    pub(super) fn reply_group(self) -> Self {
        match self {
            Self::NeedsApproval => Self::NeedsReply,
            other => other,
        }
    }

    /// The action filter value selecting this category; never a run status.
    pub(super) fn filter(self) -> &'static str {
        match self {
            Self::NeedsApproval => "needs_approval",
            Self::NeedsReply => "needs_reply",
            Self::WaitingForMerge => "waiting_for_merge",
            Self::CheckUnavailable => "check_unavailable",
            Self::ManualReview => "manual_review",
            Self::PrClosed => "pr_closed",
            Self::NeedsRecovery => "needs_recovery",
            Self::Unclassified => "unclassified",
            Self::Released => "released",
        }
    }

    pub(super) fn from_filter(filter: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|category| category.filter() == filter)
    }

    pub(super) fn tone(self) -> Tone {
        match self {
            Self::NeedsApproval
            | Self::NeedsReply
            | Self::CheckUnavailable
            | Self::ManualReview
            | Self::PrClosed => Tone::Warning,
            Self::WaitingForMerge => Tone::Pending,
            Self::NeedsRecovery => Tone::Error,
            Self::Unclassified | Self::Released => Tone::Neutral,
        }
    }

    /// What a run of this category waits for.
    pub(super) fn hint(self) -> &'static str {
        match self {
            Self::NeedsApproval => "The agent is waiting for permission to use a tool.",
            Self::NeedsReply => "The agent waits for an answer or a decision.",
            Self::WaitingForMerge => {
                "PR state unverified here. The daemon releases the task only after verifying a qualifying merge and an unchanged, idle session."
            }
            Self::CheckUnavailable => {
                "The daemon could not verify the pull request or its run session. The task remains locked."
            }
            Self::ManualReview => {
                "The pull request does not qualify for automatic release. Review it before unblocking the task."
            }
            Self::PrClosed => {
                "The pull request was closed without merging. The task remains locked."
            }
            Self::NeedsRecovery => "The run did not finish cleanly and blocks the task.",
            Self::Unclassified => {
                "The run waits for a reply or for its pull request to merge; only a running daemon can tell which."
            }
            Self::Released => "The run no longer blocks the task.",
        }
    }
}

/// Shared by the live list and the history query, independently of run status.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum ActionFilter {
    #[default]
    All,
    NeedsAction,
    Category(Category),
}

impl ActionFilter {
    pub(super) fn from_key(key: &str) -> Option<Self> {
        match key {
            "" => Some(Self::All),
            "needs_action" => Some(Self::NeedsAction),
            key => Category::from_filter(key).map(Self::Category),
        }
    }

    pub(super) fn key(self) -> &'static str {
        match self {
            Self::All => "",
            Self::NeedsAction => "needs_action",
            Self::Category(category) => category.filter(),
        }
    }

    pub(super) fn matches(self, run: &Value) -> bool {
        match self {
            Self::All => true,
            Self::NeedsAction => needs_action(run),
            Self::Category(wanted) => Category::of(run)
                .is_some_and(|category| category == wanted || category.reply_group() == wanted),
        }
    }
}

/// Whether a human has to act in reveil or in the run's tab. A run that only
/// waits for its pull request to merge is not one of these.
pub(in crate::cli) fn needs_action(run: &Value) -> bool {
    Category::of(run).is_some_and(Category::needs_action)
}

/// What the run waits for, or `""` for a run nobody has to look at: active,
/// queued, cleanly finished or still stopping.
pub(super) fn label(run: &Value) -> &'static str {
    Category::of(run).map_or("", Category::label)
}

/// A pull request among a run's artifacts.
pub(super) struct PullRequest<'a> {
    pub url: &'a str,
    pub number: &'a str,
}

impl PullRequest<'_> {
    pub(super) fn label(&self) -> String {
        format!("#{}", self.number)
    }

    pub(super) fn link(&self) -> Span {
        Span::new(self.label()).href(self.url)
    }
}

/// `https://HOST/OWNER/REPO/pull/NUMBER`, with or without a page of the pull
/// request after the number.
fn pull_number(url: &str) -> Option<&str> {
    let (scheme, rest) = url.split_once("://")?;
    if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")) {
        return None;
    }
    let mut parts = rest.splitn(5, '/');
    // Host, owner and repository.
    for _ in 0..3 {
        parts.next().filter(|part| !part.is_empty())?;
    }
    if parts.next() != Some("pull") {
        return None;
    }
    let tail = parts.next()?;
    let end = tail
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(tail.len());
    let (number, page) = tail.split_at(end);
    (!number.is_empty() && (page.is_empty() || page.starts_with(['/', '?', '#']))).then_some(number)
}

pub(super) fn pull_requests(run: &Value) -> impl Iterator<Item = PullRequest<'_>> {
    items(&run["artifacts"]).iter().filter_map(|artifact| {
        let url = artifact.as_str()?;
        Some(PullRequest {
            url,
            number: pull_number(url)?,
        })
    })
}

/// The run's pull requests as links, `#12 #15`.
pub(super) fn pull_request_links(run: &Value) -> Vec<Span> {
    let mut links = Vec::new();
    for pull_request in pull_requests(run) {
        if !links.is_empty() {
            links.push(Span::new(" "));
        }
        links.push(pull_request.link());
    }
    links
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const PR: &str = "https://github.com/acme/app/pull/12";

    fn waiting_for_merge(run: &Value) -> bool {
        Category::of(run) == Some(Category::WaitingForMerge)
    }

    fn reported(candidate: Value, artifacts: Value) -> Value {
        let mut run = json!({
            "status": "attention",
            "finished_at": "2030-04-07T09:03:12Z",
            "artifacts": artifacts,
        });
        if !candidate.is_null() {
            run["auto_clear_candidate"] = candidate;
        }
        run
    }

    #[test]
    fn a_merge_wait_is_only_what_the_daemon_confirms() {
        let waiting = reported(json!(true), json!([PR]));
        assert_eq!(Category::of(&waiting), Some(Category::WaitingForMerge));
        assert!(waiting_for_merge(&waiting));
        assert!(!needs_action(&waiting));

        // The task does not release on a merge: a human has to decide.
        let declined = reported(json!(false), json!([PR]));
        assert_eq!(Category::of(&declined), Some(Category::NeedsReply));
        assert!(needs_action(&declined) && !waiting_for_merge(&declined));

        // A store read or an older daemon says nothing either way.
        let unknown = reported(Value::Null, json!([PR]));
        assert_eq!(Category::of(&unknown), Some(Category::Unclassified));
        assert!(needs_action(&unknown) && !waiting_for_merge(&unknown));
        assert_eq!(label(&unknown), "Unclassified");

        // Anything but `true` is not a confirmation.
        for claim in [json!("true"), json!(1)] {
            assert!(!waiting_for_merge(&reported(claim, json!([PR]))));
        }
    }

    #[test]
    fn pr_check_health_overrides_the_passive_wait_in_action_filters() {
        let mut run = reported(json!(true), json!([PR]));
        run["pr_check"] = json!({"state": "waiting", "failures": 2});
        assert!(waiting_for_merge(&run));
        assert!(!needs_action(&run));

        for (state, key, text) in [
            ("unavailable", "check_unavailable", "Check unavailable"),
            ("manual", "manual_review", "Manual review required"),
        ] {
            run["pr_check"]["state"] = json!(state);
            assert_eq!(label(&run), text);
            assert!(ActionFilter::NeedsAction.matches(&run));
            assert!(ActionFilter::from_key(key).unwrap().matches(&run));
            assert!(!ActionFilter::Category(Category::WaitingForMerge).matches(&run));
        }
        run["released"] = json!(true);
        assert!(!needs_action(&run));
    }

    #[test]
    fn without_a_pull_request_or_a_report_there_is_nothing_to_merge() {
        for artifacts in [json!([]), Value::Null, json!(["https://ci.example/runs/7"])] {
            let run = reported(Value::Null, artifacts);
            assert_eq!(Category::of(&run), Some(Category::NeedsReply));
        }
        // An approval pending in the tab; the link is left from an earlier report.
        let live = json!({"status": "attention", "finished_at": null, "artifacts": [PR]});
        assert_eq!(Category::of(&live), Some(Category::NeedsReply));
    }

    #[test]
    fn release_and_a_pending_stop_come_before_the_status() {
        for status in ["attention", "failed", "timed_out", "interrupted", "unknown"] {
            let mut run = json!({"status": status});
            let open = Category::of(&run);
            assert_eq!(
                open,
                Some(if status == "attention" {
                    Category::NeedsReply
                } else {
                    Category::NeedsRecovery
                })
            );
            assert!(needs_action(&run));

            run["released"] = json!(true);
            assert_eq!(Category::of(&run), Some(Category::Released));
            assert!(!needs_action(&run));

            // A released run that is still stopping holds the task after all.
            run["awaiting_stop"] = json!(true);
            assert_eq!(Category::of(&run), None);
            assert_eq!(label(&run), "");
        }
        // The daemon's flag cannot outlive the release it led to.
        let mut merged = reported(json!(true), json!([PR]));
        merged["released"] = json!(true);
        assert_eq!(Category::of(&merged), Some(Category::Released));
        assert!(!waiting_for_merge(&merged));
    }

    #[test]
    fn runs_nobody_has_to_look_at_have_no_category() {
        for status in [
            "queued",
            "starting",
            "working",
            "success",
            "no_changes",
            "missed",
            "skipped",
            "cancelled",
        ] {
            // Finished runs are stored released; that is not a cleared block.
            let run = json!({"status": status, "released": true, "auto_clear_candidate": true});
            assert_eq!(Category::of(&run), None, "{status}");
            assert!(!needs_action(&run) && !waiting_for_merge(&run));
        }
        assert_eq!(Category::of(&json!({})), None);
        assert_eq!(Category::of(&json!({"status": 3})), None);
    }

    #[test]
    fn categories_keep_their_order_and_never_shadow_a_run_status() {
        use crate::model::RunStatus;
        use serde::Deserialize;

        for (position, category) in Category::ALL.into_iter().enumerate() {
            // Counts are kept by discriminant and labeled by position.
            assert_eq!(category as usize, position);
            assert_eq!(Category::from_filter(category.filter()), Some(category));
            assert!(RunStatus::deserialize(&json!(category.filter())).is_err());
            assert_ne!(category.filter(), "needs_action");
        }
        assert_eq!(Category::from_filter("failed"), None);
        assert_eq!(Category::from_filter(""), None);
    }

    #[test]
    fn only_pull_request_urls_become_links() {
        let run = json!({"artifacts": [
            PR,
            "https://github.example.com/acme/app/pull/7/files",
            "HTTPS://github.com/acme/app/pull/8#issuecomment-1",
            "https://github.com/acme/app/pull/9?diff=split",
            "https://github.com/acme/app/issues/3",
            "https://github.com/acme/app/pull/",
            "https://github.com/acme/app/pull/1x",
            "https://github.com/acme/pull/4",
            "https://github.com/acme/app/tree/pull/5",
            "https://github.com//app/pull/6",
            "https://github.com/acme/app//pull/14",
            "github.com/acme/app/pull/10",
            "ftp://github.com/acme/app/pull/11",
            "/tmp/acme/app/pull/13",
            42,
            null,
        ]});
        let found = pull_requests(&run)
            .map(|pull_request| (pull_request.number, pull_request.url))
            .collect::<Vec<_>>();
        assert_eq!(
            found,
            [
                ("12", PR),
                ("7", "https://github.example.com/acme/app/pull/7/files"),
                ("8", "HTTPS://github.com/acme/app/pull/8#issuecomment-1"),
                ("9", "https://github.com/acme/app/pull/9?diff=split"),
            ]
        );

        let links =
            pull_request_links(&json!({"artifacts": [PR, "https://github.com/acme/app/pull/15"]}));
        let shown = links.iter().map(|span| span.t.as_str()).collect::<String>();
        assert_eq!(shown, "#12 #15");
        assert_eq!(links[0].href.as_deref(), Some(PR));
        assert_eq!(links[1].href, None);
        assert!(pull_request_links(&json!({"artifacts": "not a list"})).is_empty());
    }
}
