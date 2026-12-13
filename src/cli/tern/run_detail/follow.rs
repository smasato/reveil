use chrono::Utc;
use eyre::Result;
use tern_sdk::ui::{self, Icon, Tone};

use super::{artifact_text, jump_run, layout, local_time_tz};
use crate::cli::tern::{format_duration, format_usd, status_tone};
use crate::model::RunStatus;
use crate::paths::Paths;
use crate::store::{
    Store,
    follow_timeline::{Case, Check, CheckState, Cost, CostCache, End, Member},
};

#[derive(Default)]
pub(super) struct Panel {
    case: Option<(Case, Cost)>,
    cache: CostCache,
}

impl Panel {
    pub(super) async fn refresh(&mut self, paths: &Paths, id: &str) -> Result<()> {
        let database = paths.database.clone();
        let id = id.to_owned();
        let mut cache = std::mem::take(&mut self.cache);
        let (result, cache) = tokio::task::spawn_blocking(move || {
            let result = Store::open_readonly(&database)
                .and_then(|store| store.follow_timeline(&id, Utc::now()))
                .map(|case| {
                    let cost = case.cost(&mut cache);
                    (case, cost)
                });
            (result, cache)
        })
        .await?;
        self.cache = cache;
        self.case = Some(result?);
        Ok(())
    }

    pub(super) fn view(&self, selected: &str) -> ui::Col<()> {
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
            Entry::Run(member) => member.order,
            Entry::Check(_, check) => check.order,
        });
        ui::col()
            .gap("md")
            .child(totals(case, cost))
            .children(entries.into_iter().map(|entry| match entry {
                Entry::Run(member) => run_card(member, selected),
                Entry::Check(index, check) => check_card(check, index),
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

fn check_state(check: &Check) -> (&'static str, Tone, &str) {
    match check.state {
        CheckState::Pending => ("Follow-up pending", Tone::Pending, &check.request.reason),
        CheckState::Expired => (
            "Follow-up expired",
            Tone::Warning,
            "The check reached its expiry before starting.",
        ),
        CheckState::Cancelled => (
            "Follow-up cancelled",
            Tone::Neutral,
            "The reservation was removed; the reason was not recorded.",
        ),
    }
}

fn totals(case: &Case, cost: &Cost) -> ui::Card<()> {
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
        .find(|check| check.state == CheckState::Pending);
    let (label, tone, reason) = if let Some(member) = executing {
        let (label, tone) = run_state(member);
        (label, tone, member.reason.as_deref())
    } else if let Some(check) = pending.or_else(|| newest.checks.last()) {
        let (label, tone, reason) = check_state(check);
        (label, tone, Some(reason))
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

fn check_card(check: &Check, index: usize) -> ui::Card<()> {
    let (state, tone, reason) = check_state(check);
    let request = &check.request;
    let mut info = ui::kv()
        .item(
            "Check",
            format!("{} · attempt {}", request.key, request.attempt),
        )
        .item("Requested by run", &request.source_run)
        .item("Reason", reason)
        .item("Due", local_time_tz(request.due_at))
        .item("Expires", local_time_tz(request.expires_at));
    if let Some(requested_at) = check.requested_at {
        info = info.item("Requested", local_time_tz(requested_at));
    }
    if check.state != CheckState::Pending {
        info = info.item("Requested because", &request.reason);
    }
    layout::card("Follow-up check", Icon::Clock)
        .key(format!("timeline-check-{}-{index}", request.source_run))
        .end(ui::badge(state).tone(tone))
        .child(info)
        .children(
            request
                .reference
                .as_deref()
                .map(|reference| ui::text(artifact_text(reference))),
        )
}
