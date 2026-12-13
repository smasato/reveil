//! A follow-up case is connected by run IDs, never by a reusable check key.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use chrono::{DateTime, TimeDelta, Utc};
use eyre::{Context, Result};
use rusqlite::{Connection, Statement, params};

pub(crate) use super::continuity::CheckEnd;
use super::continuity::{EXPIRED, FollowUpReservation, SCHEDULED, read_reservation};
use super::events::KIND;
use super::periodic::WaitKind;
use super::{Store, decode_json, decode_status, decode_time, encode_time};
use crate::costs::{self, Spend, Stamp};
use crate::model::{CommandError, FollowUp, NativeSession, RunRecord, RunStatus};

const SOURCE: &str = "json_extract(data, '$.follow_up.source_run')";
const IS_ORIGIN: &str =
    "json_extract(data, '$.version') = 1 AND json_extract(data, '$.kind') = 'follow_up_queued'";
const INDEX: &str = "idx_events_follow_up_source";

pub(super) fn initialize(conn: &Connection) -> Result<()> {
    conn.execute_batch(&format!(
        "CREATE INDEX IF NOT EXISTS {INDEX} ON events ({SOURCE}) WHERE {IS_ORIGIN}"
    ))
    .wrap_err("index follow-up origins")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CheckState {
    Pending,
    Expired,
    Cancelled,
}

pub(crate) struct Check {
    pub request: FollowUp,
    pub requested_at: Option<DateTime<Utc>>,
    pub state: CheckState,
    pub ended: Option<(CheckEnd, DateTime<Utc>)>,
    pub reservation: Option<String>,
    pub order: i64,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum End {
    Resolved,
    Expired,
    AttemptLimit,
    NotScheduled,
}

pub(crate) struct Member {
    pub id: String,
    pub created_at: DateTime<Utc>,
    pub origin: Option<FollowUp>,
    pub status: RunStatus,
    pub end: Option<End>,
    pub reason: Option<String>,
    pub artifacts: BTreeSet<String>,
    pub order: i64,
    /// Requests that did not launch. A launched request is represented by its run.
    pub checks: Vec<Check>,
}

#[derive(Default)]
pub(crate) struct Case {
    /// Original first, then follow-ups in the order their links were committed.
    pub members: Vec<Member>,
    pub active: TimeDelta,
    pub human_wait: TimeDelta,
    pub unclassified_wait: TimeDelta,
    usage: Usage,
}

#[derive(Default)]
struct Usage {
    transcripts: BTreeSet<PathBuf>,
    unavailable: bool,
}

impl Usage {
    fn observe(&mut self, session: Option<&NativeSession>) {
        match session {
            Some(session)
                if session.agent == "omp"
                    && session.kind == "path"
                    && !session.value.is_empty() =>
            {
                if !self.transcripts.contains(Path::new(&session.value)) {
                    self.transcripts.insert(PathBuf::from(&session.value));
                }
            }
            Some(_) => self.unavailable = true,
            None => (),
        }
    }
}

#[derive(Debug, PartialEq)]
pub(crate) struct Cost {
    pub known_usd: Option<f64>,
    pub partial: bool,
    pub unpriced_requests: u64,
    pub unavailable: bool,
}

/// Only the open case needs these transcripts. Keep their sums, not the parsed requests.
#[derive(Default)]
pub(crate) struct CostCache(HashMap<PathBuf, (Vec<Stamp>, Spend)>);

impl CostCache {
    fn read(&mut self, path: &Path) -> Option<Spend> {
        let files = costs::files(path).ok().flatten()?;
        if let Some((old, spent)) = self.0.get(path)
            && *old == files
        {
            return Some(*spent);
        }
        let mut spent = Spend::default();
        costs::visit(path, &files, |_, _, _, _, usage| spent += usage).ok()?;
        self.0.insert(path.to_owned(), (files, spent));
        Some(spent)
    }
}

impl Case {
    pub(crate) fn cost(&self, cache: &mut CostCache) -> Cost {
        let mut unavailable = self.usage.unavailable;
        let mut spent = Spend::default();
        for path in &self.usage.transcripts {
            if let Some(usage) = cache.read(path) {
                spent += usage;
            } else {
                unavailable = true;
            }
        }
        let partial = unavailable || spent.unpriced != 0;
        Cost {
            known_usd: (!partial || spent.cost > 0.0).then_some(spent.cost),
            partial,
            unpriced_requests: spent.unpriced,
            unavailable,
        }
    }
}

struct Link {
    member: String,
    event: i64,
    origin: FollowUp,
}

fn links(conn: &Connection, root: &RunRecord) -> Result<Vec<Link>> {
    let indexed: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'index' AND name = ?1)",
        [INDEX],
        |row| row.get(0),
    )?;
    let (edges, children) = if indexed {
        (
            String::new(),
            format!(
                "SELECT run_id, events.id FROM tree JOIN events INDEXED BY {INDEX} ON {SOURCE} = member
                 JOIN runs ON runs.id = run_id AND runs.task_id = ?2 WHERE {IS_ORIGIN}"
            ),
        )
    } else {
        // Before the first writable v8 open, probe only this task's first
        // event per run. Never scan all snapshots to discover its links.
        (
            format!(
                "edges AS MATERIALIZED (
                    SELECT run_id, events.id, {SOURCE} AS source FROM runs
                    JOIN events ON events.id = (SELECT id FROM events
                        WHERE run_id = runs.id ORDER BY id LIMIT 1)
                    WHERE runs.task_id = ?2 AND {IS_ORIGIN}
                      AND events.id > (SELECT id FROM events WHERE run_id = ?1 ORDER BY id LIMIT 1)
                 ),"
            ),
            "SELECT run_id, id FROM tree JOIN edges ON source = member".into(),
        )
    };
    let mut stmt = conn.prepare_cached(&format!(
        "WITH RECURSIVE {edges} tree(member, queued_event) AS (
            VALUES (?1, NULL) UNION {children}
         )
         SELECT member, events.id, json_extract(data, '$.follow_up')
         FROM tree JOIN events ON events.id = queued_event ORDER BY events.id"
    ))?;
    let mut rows = stmt.query(params![root.id, root.task_id])?;
    let mut links = Vec::new();
    while let Some(row) = rows.next()? {
        links.push(Link {
            member: row.get(0)?,
            event: row.get(1)?,
            origin: decode_json(row.get_ref(2)?.as_str()?, "follow-up origin")?,
        });
    }
    Ok(links)
}

struct Request {
    event: i64,
    at: DateTime<Utc>,
    check: FollowUp,
    reservation: Option<String>,
    ended: Option<(CheckEnd, DateTime<Utc>)>,
    launched: bool,
}

const IGNORED: &str = "follow_up ignored: ";

// Reservations and queued origins round-trip through SQLite microseconds;
// scheduling notes retain the report's original nanoseconds.
fn same_check(left: &FollowUp, right: &FollowUp) -> bool {
    left.task_id == right.task_id
        && left.source_run == right.source_run
        && left.key == right.key
        && left.attempt == right.attempt
        && encode_time(left.due_at) == encode_time(right.due_at)
        && encode_time(left.expires_at) == encode_time(right.expires_at)
        && left.reason == right.reason
        && left.reference == right.reference
}

type Pending = BTreeMap<String, FollowUpReservation>;

fn mark_launched(requests: &mut [Request], child: &Link) {
    if let Some(request) = requests.iter_mut().rev().find(|request| {
        request.event < child.event
            && !request.launched
            && request.ended.is_none()
            && same_check(&request.check, &child.origin)
    }) {
        request.launched = true;
    }
}

fn mark_ended(
    requests: &mut [Request],
    key: &str,
    reservation: Option<&str>,
    end: CheckEnd,
    at: DateTime<Utc>,
) {
    let active = |request: &Request| {
        !request.launched && request.ended.is_none() && request.check.key == key
    };
    let exact = reservation.and_then(|id| {
        requests
            .iter()
            .rposition(|request| active(request) && request.reservation.as_deref() == Some(id))
    });
    let legacy = || {
        requests.iter().rposition(|request| {
            active(request) && (reservation.is_none() || request.reservation.is_none())
        })
    };
    if let Some(index) = exact.or_else(legacy) {
        requests[index].ended = Some((end, at));
    }
}

fn audit_query() -> String {
    format!(
        "SELECT id, at, reason, {KIND}, json_extract(data, '$.status'),
          json_extract(data, '$.run.segment'),
          json_extract(data, '$.run.prompt_submitted') IS TRUE,
          json_extract(data, '$.run.native_session'), json_extract(data, '$.run.artifacts'),
          json_extract(data, '$.data.follow_up'), json_extract(data, '$.data.key'),
          json_type(data, '$.data.follow_up_resolved') IS 'true',
          json_extract(data, '$.data.reservation'),
          json_quote(json_extract(data, '$.data.follow_up_end'))
         FROM events WHERE run_id = ?1 AND (
            json_type(data, '$.status') = 'text' OR
            json_type(data, '$.data.follow_up_end') = 'text' OR
            reason IN ('{SCHEDULED}', '{EXPIRED}', 'follow-up resolved') OR reason GLOB '{IGNORED}*'
         ) ORDER BY id"
    )
}

#[derive(Default)]
struct AgentEvidence {
    started: bool,
    has_session: bool,
}

impl AgentEvidence {
    fn settle(&self, usage: &mut Usage) {
        usage.unavailable |= self.started && !self.has_session;
    }

    fn observe(&mut self, usage: &mut Usage, started: bool, session: Option<&NativeSession>) {
        self.started |= started;
        self.has_session |= session.is_some();
        usage.observe(session);
    }
}

fn member(
    events: &mut Statement<'_>,
    usage: &mut Usage,
    run: RunRecord,
    origin: Option<FollowUp>,
    children: &[&Link],
    mut pending: Pending,
    now: DateTime<Utc>,
) -> Result<Member> {
    let mut requests: Vec<Request> = Vec::new();
    let mut artifacts: BTreeSet<String> = run.artifacts.into_iter().collect();
    let mut current_status = None;
    let mut wait_reason = None;
    let mut segment = None;
    let mut evidence = AgentEvidence::default();
    let mut end = None;
    let mut reason = None;
    let mut order = None;
    let mut rows = events.query([&run.id])?;
    let mut children = children.iter().copied().peekable();
    while let Some(row) = rows.next()? {
        let event = row.get(0)?;
        while let Some(child) = children.next_if(|child| child.event < event) {
            mark_launched(&mut requests, child);
        }
        order.get_or_insert(event);
        let kind = row.get_ref(3)?.as_str_or_null()?;
        let line = row.get_ref(2)?.as_str()?;
        if let Some(status) = row.get_ref(4)?.as_str_or_null()? {
            let number: Option<u32> = row.get(5)?;
            if number >= segment {
                let status = decode_status(status)?;
                let new_segment = number != segment;
                if new_segment {
                    evidence.settle(usage);
                    evidence = AgentEvidence::default();
                    segment = number;
                }
                let session = row
                    .get_ref(7)?
                    .as_str_or_null()?
                    .map(|raw| decode_json::<NativeSession>(raw, "event native session"))
                    .transpose()?;
                evidence.observe(
                    usage,
                    status == RunStatus::Working
                        || row.get::<_, bool>(6)?
                        || number.is_some_and(|n| n > 0),
                    session.as_ref(),
                );
                let new_outcome = new_segment
                    || current_status != Some(status)
                    || matches!(kind, Some("agent_result" | "agent_no_changes"));
                if new_outcome {
                    end = None;
                    reason = Some(line.to_owned());
                    wait_reason = None;
                } else {
                    match kind {
                        Some("human_wait" | "pr_closed") => wait_reason = Some(line.to_owned()),
                        Some("merge_wait" | "pr_reopened") => wait_reason = None,
                        _ => {}
                    }
                }
                current_status = Some(status);
            }
            if let Some(data) = row.get_ref(8)?.as_str_or_null()? {
                artifacts.extend(decode_json::<Vec<String>>(data, "event artifacts")?);
            }
        } else if kind == Some("note") {
            let disposition = serde_json::from_str::<Option<CheckEnd>>(row.get_ref(13)?.as_str()?)
                .ok()
                .flatten()
                .or((line == EXPIRED).then_some(CheckEnd::Expired));
            if let Some(disposition) = disposition
                && let Some(key) = row.get_ref(10)?.as_str_or_null()?
            {
                mark_ended(
                    &mut requests,
                    key,
                    row.get_ref(12)?.as_str_or_null()?,
                    disposition,
                    decode_time(row.get(1)?)?,
                );
                continue;
            }
            match line {
                SCHEDULED => {
                    let check = decode_json(row.get_ref(9)?.as_str()?, "scheduled follow-up")?;
                    requests.push(Request {
                        event,
                        at: decode_time(row.get(1)?)?,
                        check,
                        reservation: row.get(12)?,
                        ended: None,
                        launched: false,
                    });
                    end = None;
                }
                "follow-up resolved" if row.get::<_, bool>(11)? => {
                    end = Some(End::Resolved);
                    reason = Some(line.into());
                }
                _ => {
                    if let Some(why) = line.strip_prefix(IGNORED) {
                        end = Some(match why {
                            "the limit of three consecutive checks was reached" => {
                                End::AttemptLimit
                            }
                            "the check would fall outside its seven-day lifetime" => End::Expired,
                            _ => End::NotScheduled,
                        });
                        reason = Some(why.into());
                    }
                }
            }
        }
    }
    if segment != Some(run.segment) && segment.is_some() {
        evidence.settle(usage);
        evidence = AgentEvidence::default();
    }
    evidence.observe(
        usage,
        run.status == RunStatus::Working || run.prompt_submitted || run.segment > 0,
        run.native_session.as_ref(),
    );
    evidence.settle(usage);

    for child in children {
        mark_launched(&mut requests, child);
    }
    let mut checks = Vec::new();
    // A key can have been cancelled and then scheduled again by a resumed run.
    // Only its newest matching request can own the current reservation.
    for request in requests
        .into_iter()
        .rev()
        .filter(|request| !request.launched)
    {
        let current = if request.ended.is_none()
            && pending.get(&request.check.key).is_some_and(|current| {
                same_check(&current.check, &request.check)
                    && request
                        .reservation
                        .as_ref()
                        .zip(current.reservation.as_ref())
                        .is_none_or(|(left, right)| left == right)
            }) {
            pending.remove(&request.check.key)
        } else {
            None
        };
        let state = match request.ended {
            Some((CheckEnd::Expired, _)) => CheckState::Expired,
            Some(_) => CheckState::Cancelled,
            None => current.as_ref().map_or(CheckState::Cancelled, |saved| {
                pending_state(&saved.check, now)
            }),
        };
        checks.push(Check {
            request: request.check,
            requested_at: Some(request.at),
            state,
            ended: request.ended,
            reservation: current
                .and_then(|saved| saved.reservation)
                .or(request.reservation),
            order: request.event,
        });
    }
    checks.reverse();
    checks.extend(pending.into_values().map(|saved| Check {
        state: pending_state(&saved.check, now),
        request: saved.check,
        requested_at: None,
        ended: None,
        reservation: saved.reservation,
        order: i64::MAX,
    }));
    Ok(Member {
        id: run.id,
        created_at: run.created_at,
        origin,
        status: run.status,
        reason: if end.is_some() {
            reason
        } else if run.status == RunStatus::Attention && !run.released {
            wait_reason.or(run.summary).or(reason)
        } else {
            run.summary.or(reason)
        },
        end,
        artifacts,
        checks,
        order: order.unwrap_or_default(),
    })
}

fn pending_state(check: &FollowUp, now: DateTime<Utc>) -> CheckState {
    if now >= check.expires_at {
        CheckState::Expired
    } else {
        CheckState::Pending
    }
}

impl Store {
    /// Read only the connected runs and their events, in one WAL snapshot.
    /// Reading transcript files is separate, after releasing the snapshot.
    pub(crate) fn follow_timeline(&self, id: &str, now: DateTime<Utc>) -> Result<Case> {
        let snapshot = self
            .conn
            .unchecked_transaction()
            .wrap_err("begin follow-up snapshot")?;
        let mut root = self
            .get(id)?
            .ok_or_else(|| CommandError::run_not_found(id))?;
        let root_origin = loop {
            let origin = self.run_follow_up(&root.id)?;
            let Some(check) = origin
                .as_ref()
                .filter(|check| check.task_id == root.task_id)
            else {
                break origin;
            };
            let Some(source) = self
                .get(&check.source_run)?
                .filter(|source| source.task_id == root.task_id)
            else {
                break origin;
            };
            root = source;
        };
        let links = links(&snapshot, &root)?;
        let mut children: HashMap<&str, Vec<&Link>> = HashMap::new();
        for link in &links {
            children
                .entry(&link.origin.source_run)
                .or_default()
                .push(link);
        }
        let mut pending: HashMap<String, Pending> = HashMap::new();
        if self.has_continuity {
            let mut stmt =
                snapshot.prepare_cached("SELECT * FROM follow_ups WHERE task_id = ?1")?;
            let mut rows = stmt.query([&root.task_id])?;
            while let Some(row) = rows.next()? {
                let source = row.get_ref("source_run")?.as_str()?;
                if source == root.id || links.iter().any(|link| link.member == source) {
                    let saved = read_reservation(row)?;
                    pending
                        .entry(saved.check.source_run.clone())
                        .or_default()
                        .insert(saved.check.key.clone(), saved);
                }
            }
        }
        let mut events = snapshot.prepare_cached(&audit_query())?;
        let mut case = Case::default();
        let mut include = |run: RunRecord, origin| -> Result<()> {
            case.active += self.execution_time(&run, now)?;
            for wait in self.trail(&run)?.waits {
                let duration = wait
                    .until
                    .unwrap_or(now)
                    .signed_duration_since(wait.since)
                    .max(TimeDelta::zero());
                match wait.kind {
                    Some(WaitKind::Human) => case.human_wait += duration,
                    Some(WaitKind::Merge) => (),
                    None => case.unclassified_wait += duration,
                }
            }
            let child_links = children.get(run.id.as_str()).map_or(&[][..], Vec::as_slice);
            let pending = pending.remove(&run.id).unwrap_or_default();
            case.members.push(member(
                &mut events,
                &mut case.usage,
                run,
                origin,
                child_links,
                pending,
                now,
            )?);
            Ok(())
        };
        include(root, root_origin)?;
        for link in &links {
            let run = self
                .get(&link.member)?
                .ok_or_else(|| CommandError::run_not_found(&link.member))?;
            include(run, Some(link.origin.clone()))?;
        }
        Ok(case)
    }
}

#[cfg(test)]
mod tests;
