use chrono::{DateTime, Utc};
use eyre::{Result, eyre};
use serde_json::Value;
use std::sync::{Arc, Mutex};
use tern_sdk::ui::{self, Icon, Tone};

use super::{artifact_text, jump_run, layout, local_time_tz};
use crate::cli::tern::{checks, format_duration, format_usd, status_tone};
use crate::model::RunStatus;
use crate::paths::Paths;
use crate::store::{
    Store,
    follow_timeline::{Case, Check, CheckEnd, CheckState, Cost, CostCache, End, Member},
};

#[derive(Default)]
pub(super) struct Panel {
    case: Option<(Case, Cost)>,
    cache: Arc<Mutex<CostCache>>,
}

impl Panel {
    pub(super) fn reader(&self) -> Self {
        Self {
            case: None,
            cache: Arc::clone(&self.cache),
        }
    }

    pub(super) async fn refresh(&mut self, paths: &Paths, id: &str) -> Result<()> {
        let database = paths.database.clone();
        let id = id.to_owned();
        let cache = Arc::clone(&self.cache);
        let result = tokio::task::spawn_blocking(move || {
            let case = Store::open_readonly(&database)?.follow_timeline(&id, Utc::now())?;
            let mut cache = cache
                .lock()
                .map_err(|_| eyre!("follow-up cost cache unavailable"))?;
            let cost = case.cost(&mut cache);
            Ok::<_, eyre::Report>((case, cost))
        })
        .await??;
        self.case = Some(result);
        Ok(())
    }

    pub(super) fn view(&self, selected: &str, status: &Value) -> ui::Col<()> {
        let (case, cost) = self
            .case
            .as_ref()
            .expect("selecting Timeline loads its case");
        enum Entry<'a> {
            Run(&'a Member),
            Check(usize, &'a Check),
        }
        let mut entries = Vec::new();
        for member in &case.members {
            entries.push(Entry::Run(member));
            entries.extend(
                member
                    .checks
                    .iter()
                    .enumerate()
                    .map(|(index, check)| Entry::Check(index, check)),
            );
        }
        entries.sort_by_key(|entry| match entry {
            Entry::Check(_, check) if check.state == CheckState::Pending => {
                (false, Some(check.request.expires_at), check.order)
            }
            Entry::Check(_, check) => (true, None, check.order),
            Entry::Run(member) => (true, None, member.order),
        });
        let now = Utc::now();
        ui::col()
            .gap("md")
            .child(totals(case, cost, status, now))
            .children(entries.into_iter().map(|entry| match entry {
                Entry::Run(member) => run_card(member, selected),
                Entry::Check(index, check) => check_card(check, index, status, selected, now),
            }))
    }
}

fn run_status(status: RunStatus) -> &'static str {
    match status {
        RunStatus::Queued => "Queued",
        RunStatus::Starting => "Starting",
        RunStatus::Working => "Working",
        RunStatus::Attention => "Attention",
        RunStatus::Success => "Success",
        RunStatus::NoChanges => "No changes",
        RunStatus::Failed => "Failed",
        RunStatus::TimedOut => "Timed out",
        RunStatus::Interrupted => "Interrupted",
        RunStatus::Unknown => "Unknown",
        RunStatus::Missed => "Missed",
        RunStatus::Skipped => "Skipped",
        RunStatus::Cancelled => "Cancelled",
    }
}

fn run_state(member: &Member) -> (&'static str, Tone) {
    match member.end {
        Some(End::Resolved) => ("Resolved", Tone::Success),
        Some(End::Expired) => ("Expired", Tone::Warning),
        Some(End::AttemptLimit) => ("Max attempts reached", Tone::Warning),
        Some(End::NotScheduled) => ("Not scheduled", Tone::Warning),
        None => (run_status(member.status), status_tone(member.status)),
    }
}

fn live_wait<'a>(check: &Check, status: &'a Value) -> &'a Value {
    if check.state == CheckState::Pending {
        checks::live_wait(status, check.reservation.as_deref())
    } else {
        &Value::Null
    }
}

fn check_state(check: &Check, wait: &Value, now: DateTime<Utc>) -> (&'static str, Tone) {
    match check.state {
        CheckState::Pending => (
            "Follow-up pending",
            if check.request.expires_at - now <= chrono::TimeDelta::hours(24)
                && !matches!(
                    wait["kind"].as_str(),
                    Some("scheduled" | "ready" | "observing") | None
                )
            {
                Tone::Warning
            } else {
                Tone::Pending
            },
        ),
        CheckState::Expired => ("Follow-up expired", Tone::Warning),
        CheckState::Cancelled if check.ended.is_some() => ("Follow-up cancelled", Tone::Neutral),
        CheckState::Cancelled => ("Follow-up ended", Tone::Neutral),
    }
}

fn check_reason<'a>(check: &Check, wait: &'a Value, now: DateTime<Utc>) -> &'a str {
    match check.state {
        CheckState::Pending => wait["reason"].as_str().unwrap_or_else(|| {
            if check.request.due_at > now {
                "Not due yet"
            } else {
                "Current wait unavailable"
            }
        }),
        CheckState::Expired => "The check reached its expiry before starting.",
        CheckState::Cancelled => match check.ended.map(|(end, _)| end) {
            Some(CheckEnd::ManualCancel) => "Cancelled manually.",
            Some(CheckEnd::TaskChanged) => "The task definition changed.",
            Some(CheckEnd::TaskDisabled) => "The task was disabled.",
            Some(CheckEnd::FollowUpsDisabled) => "Follow-ups were disabled for the task.",
            Some(CheckEnd::TaskRemoved) => "The task was removed from the configuration.",
            Some(CheckEnd::SourceWithdrawn) => "The source run's outcome was withdrawn.",
            Some(CheckEnd::Expired) | None => {
                "No cancellation reason is available in this history."
            }
        },
    }
}

fn totals(case: &Case, cost: &Cost, status: &Value, now: DateTime<Utc>) -> ui::Card<()> {
    let price = match cost.known_usd {
        Some(amount) if cost.partial => format!("At least {} (partial)", format_usd(amount)),
        Some(amount) => format_usd(amount),
        None if cost.unavailable => "Unknown".into(),
        None => "Unpriced".into(),
    };
    let mut info = ui::kv()
        .item("Cost", price)
        .item(
            "Active execution",
            format_duration(case.active.num_seconds() as u64),
        )
        .item(
            "Human wait",
            format_duration(case.human_wait.num_seconds() as u64),
        )
        .item("Runs", case.members.len().to_string());
    if case.unclassified_wait > chrono::TimeDelta::zero() {
        info = info.item(
            "Unclassified wait",
            format_duration(case.unclassified_wait.num_seconds() as u64),
        );
    }
    if cost.unpriced_requests > 0 {
        info = info.item("Unpriced requests", cost.unpriced_requests.to_string());
    }
    if cost.unavailable {
        info = info.item("Cost coverage", "Some usage is unavailable");
    }

    let newest = case
        .members
        .last()
        .expect("a case includes the selected run");
    let executing = case
        .members
        .iter()
        .rev()
        .find(|member| member.status.holds_slot() || member.status == RunStatus::Queued);
    let pending = case
        .members
        .iter()
        .rev()
        .flat_map(|member| member.checks.iter().rev())
        .filter(|check| check.state == CheckState::Pending)
        .min_by_key(|check| check.request.expires_at);
    let (label, tone, reason) = if let Some(member) = executing {
        let (label, tone) = run_state(member);
        (label, tone, member.reason.as_deref())
    } else if let Some(check) = pending.or_else(|| newest.checks.last()) {
        let wait = live_wait(check, status);
        let (label, tone) = check_state(check, wait, now);
        (label, tone, Some(check_reason(check, wait, now)))
    } else {
        let (label, tone) = run_state(newest);
        (label, tone, newest.reason.as_deref())
    };
    let title = if case.members.len() == 1
        && newest.origin.is_none()
        && newest.checks.is_empty()
        && newest.end.is_none()
    {
        "Run timeline"
    } else {
        "Follow-up case"
    };
    layout::card(title, Icon::History)
        .key("timeline-totals")
        .end(ui::badge(label).tone(tone))
        .child(info)
        .children(reason.map(|reason| ui::text(reason).tone(Tone::Muted)))
}

fn run_card(member: &Member, selected: &str) -> ui::Card<()> {
    let (title, action) = if member.origin.is_some() {
        ("Follow-up run", "Open follow-up run")
    } else {
        ("Original run", "Open original run")
    };
    let (state, tone) = run_state(member);
    let mut info = ui::kv().item("Run ID", &member.id);
    if member.end.is_some() {
        info = info.item("Run outcome", run_status(member.status));
    }
    if let Some(origin) = &member.origin {
        info = info
            .item(
                "Check",
                format!("{} · attempt {}", origin.key, origin.attempt),
            )
            .item("Requested because", &origin.reason);
    }
    if let Some(reason) = &member.reason {
        info = info.item("Reason", reason);
    }
    let card = layout::card(title, Icon::Activity)
        .key(format!("timeline-run-{}", member.id))
        .meta(local_time_tz(member.created_at))
        .end(ui::badge(state).tone(tone))
        .child(info)
        .children(
            member
                .origin
                .as_ref()
                .and_then(|origin| origin.reference.as_deref())
                .filter(|reference| !member.artifacts.contains(*reference))
                .map(|reference| ui::text(artifact_text(reference))),
        )
        .children(
            member
                .artifacts
                .iter()
                .map(|url| ui::text(artifact_text(url))),
        );
    if member.id == selected {
        card
    } else {
        card.child(jump_run(action, &member.id))
    }
}

fn check_card(
    check: &Check,
    index: usize,
    status: &Value,
    selected: &str,
    now: DateTime<Utc>,
) -> ui::Card<()> {
    let wait = live_wait(check, status);
    let (state, tone) = check_state(check, wait, now);
    let request = &check.request;
    let pending = check.state == CheckState::Pending;
    let mut info = ui::kv()
        .item(
            "Check",
            format!("{} · attempt {}", request.key, request.attempt),
        )
        .item("Requested by run", &request.source_run)
        .item("Requested because", &request.reason)
        .item(
            if pending { "Current wait" } else { "Outcome" },
            check_reason(check, wait, now),
        )
        .item("Due", local_time_tz(request.due_at))
        .item("Expires", local_time_tz(request.expires_at));
    if let Some(requested_at) = check.requested_at {
        info = info.item("Requested", local_time_tz(requested_at));
    }
    if pending {
        info = info.item("Time to expiry", checks::remaining(request.expires_at, now));
        if let Some(until) = checks::wait_until(wait).filter(|_| wait["kind"] != "scheduled") {
            info = info.item("Waiting until", until);
        }
    }
    if let Some((_, ended_at)) = check.ended {
        info = info.item("Ended", local_time_tz(ended_at));
    }
    layout::card("Follow-up check", Icon::Clock)
        .key(format!("timeline-check-{}-{index}", request.source_run))
        .end(ui::badge(state).tone(tone))
        .child(info)
        .children((pending || request.source_run != selected).then(|| {
            checks::links(
                pending.then_some(request.task_id.as_str()),
                &request.source_run,
                wait,
                Some(selected),
            )
        }))
        .children(
            request
                .reference
                .as_deref()
                .map(|reference| ui::text(artifact_text(reference))),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::FollowUp;
    use chrono::TimeDelta;
    use serde_json::json;
    use tern_sdk::View;

    #[test]
    fn timeline_does_not_attach_an_old_wait_to_a_replacement_with_the_same_key() {
        let now = DateTime::UNIX_EPOCH;
        let check = Check {
            request: FollowUp {
                task_id: "job".into(),
                key: "ci".into(),
                source_run: "source".into(),
                reason: "Verify CI".into(),
                reference: None,
                due_at: now,
                expires_at: now + TimeDelta::hours(2),
                attempt: 1,
            },
            requested_at: Some(now),
            state: CheckState::Pending,
            ended: None,
            order: 1,
            reservation: Some("current".into()),
        };
        let status = json!({"follow_ups": [{
            "task_id":"job", "key":"ci", "source_run":"source", "reservation":"old",
            "wait":{"kind":"task_lock", "reason":"Old blocker", "blockers":["stale"]}
        }]});
        let view = View::new().main(check_card(&check, 0, &status, "source", now));
        let plain = view.plain(120);
        assert!(
            plain.contains("Verify CI") && plain.contains("Current wait unavailable"),
            "{plain}"
        );
        assert!(!plain.contains("Old blocker"), "{plain}");
        assert!(
            !view.regions()[0]
                .unwrap()
                .to_json()
                .to_string()
                .contains("jump-run-stale")
        );
    }
}
