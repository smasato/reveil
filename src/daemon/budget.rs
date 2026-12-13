//! Automatic launches use the most recent completed scan. Reading omp
//! transcripts never holds up the scheduler. A completed run invalidates its
//! own task immediately, so the next launch cannot race the final charges.

use super::*;
use crate::costs;
use chrono::{Datelike, NaiveDate, TimeZone};
use chrono_tz::Tz;
use serde::Serialize;

#[derive(Default)]
pub(super) struct Tracker(BTreeMap<String, Account>);

struct Account {
    timezone: Tz,
    limits: Budget,
    current: Option<Totals>,
    cache: Cache,
    pending: Option<JoinHandle<(Cache, Totals)>>,
}

type Cache = HashMap<PathBuf, (Vec<costs::Stamp>, Session)>;

// Round each priced request once, then add integers even across sessions.
// Convert back to USD only for the final comparison and status response.
const NANOS_PER_USD: f64 = 1_000_000_000.0;

#[derive(Default)]
struct Session {
    nanos_by_date: BTreeMap<NaiveDate, u128>,
    incomplete: bool,
}

#[derive(Serialize)]
struct Totals {
    checked_at: DateTime<Utc>,
    day: NaiveDate,
    week: NaiveDate,
    daily_usd: f64,
    weekly_usd: f64,
    incomplete: bool,
}

impl Totals {
    fn new(now: DateTime<Utc>, timezone: Tz) -> Self {
        let day = now.with_timezone(&timezone).date_naive();
        let week = day - TimeDelta::days(day.weekday().num_days_from_monday().into());
        Self {
            checked_at: now,
            day,
            week,
            daily_usd: 0.0,
            weekly_usd: 0.0,
            incomplete: false,
        }
    }

    fn exceeded(
        &self,
        limits: Budget,
    ) -> impl Iterator<Item = (&'static str, NaiveDate, f64, f64)> {
        [
            ("daily", self.day, self.daily_usd, limits.daily_usd),
            ("weekly", self.week, self.weekly_usd, limits.weekly_usd),
        ]
        .into_iter()
        .filter_map(|(period, start, cost, limit)| {
            let limit = limit?;
            (cost >= limit).then_some((period, start, cost, limit))
        })
    }
}

fn read_session(path: &Path, files: &[costs::Stamp], timezone: Tz) -> std::io::Result<Session> {
    let mut session = Session::default();
    costs::visit(path, files, |at, _, _, _, spend| {
        if let Some(at) = at {
            let date = at.with_timezone(&timezone).date_naive();
            let nanos = (spend.cost * NANOS_PER_USD).round() as u128;
            let total = session.nanos_by_date.entry(date).or_default();
            *total = total.saturating_add(nanos);
        }
        session.incomplete |= spend.unpriced != 0 || (at.is_none() && spend.cost > 0.0);
    })?;
    Ok(session)
}

fn scan(
    timezone: Tz,
    mut totals: Totals,
    sessions: Vec<Option<PathBuf>>,
    mut cache: Cache,
) -> (Cache, Totals) {
    let mut next = Cache::with_capacity(sessions.len());
    let mut daily = 0_u128;
    let mut weekly = 0_u128;
    for session in sessions {
        let Some(path) = session else {
            totals.incomplete = true;
            continue;
        };
        if next.contains_key(&path) {
            continue;
        }
        let Ok(Some(files)) = costs::files(&path) else {
            totals.incomplete = true;
            continue;
        };
        let session = match cache.remove(&path) {
            Some((old, session)) if old == files => session,
            _ => match read_session(&path, &files, timezone) {
                Ok(session) => session,
                Err(error) => {
                    tracing::warn!(%error, path = %path.display(), "cannot read budget charges");
                    totals.incomplete = true;
                    continue;
                }
            },
        };
        totals.incomplete |= session.incomplete;
        for (&date, &nanos) in session.nanos_by_date.range(totals.week..=totals.day) {
            weekly = weekly.saturating_add(nanos);
            if date == totals.day {
                daily = daily.saturating_add(nanos);
            }
        }
        next.insert(path, (files, session));
    }
    totals.daily_usd = daily as f64 / NANOS_PER_USD;
    totals.weekly_usd = weekly as f64 / NANOS_PER_USD;
    (next, totals)
}

pub(super) enum Block {
    Checking,
    Exceeded(String),
}

impl Tracker {
    pub(super) fn new(config: &Config) -> Self {
        Self(
            config
                .tasks
                .iter()
                .filter_map(|(id, task)| {
                    let limits = task.budget?;
                    Some((
                        id.clone(),
                        Account {
                            limits,
                            timezone: task.timezone.parse().expect("validated timezone"),
                            current: None,
                            cache: Cache::new(),
                            pending: None,
                        },
                    ))
                })
                .collect(),
        )
    }

    pub(super) fn invalidate(&mut self, task: &str) {
        if let Some(account) = self.0.get_mut(task) {
            account.current = None;
            if let Some(worker) = account.pending.take() {
                worker.abort();
            }
        }
    }

    pub(super) fn block(&self, task: &Task, now: DateTime<Utc>) -> Option<Block> {
        self.check(&task.id, now, None)
    }

    /// Admission considers either limit. A retry must still exceed the same
    /// limit for the same local day or week that raised the original alert.
    pub(super) fn check(
        &self,
        task: &str,
        now: DateTime<Utc>,
        only: Option<(&str, NaiveDate)>,
    ) -> Option<Block> {
        let account = self.0.get(task)?;
        match &account.current {
            Some(totals) if totals.day == now.with_timezone(&account.timezone).date_naive() => {
                totals.exceeded(account.limits)
                    .find(|(period, start, ..)| only.is_none_or(|key| key == (*period, *start)))
                    .map(|(period, _, cost, limit)| Block::Exceeded(format!(
                        "{period} budget reached (${cost:.4} of ${limit:.4}); automatic launches paused"
                    )))
            }
            _ => Some(Block::Checking),
        }
    }

    pub(super) fn status(&self, config: &Config, now: DateTime<Utc>) -> Value {
        self.0
            .iter()
            .map(|(id, account)| {
                let state = match self.block(&config.tasks[id], now) {
                    None => "available",
                    Some(Block::Checking) => "checking",
                    Some(Block::Exceeded(_)) => "exceeded",
                };
                (
                    id.clone(),
                    json!({"limits": account.limits, "spent": account.current,
                                "timezone": account.timezone.name(), "state": state}),
                )
            })
            .collect()
    }
}

impl Engine {
    pub(super) async fn refresh_budgets(&mut self, now: DateTime<Utc>) -> Result<()> {
        for (id, account) in &mut self.budgets.0 {
            if let Some(worker) = &account.pending {
                if !worker.is_finished() {
                    continue;
                }
                let (cache, totals) = account.pending.take().unwrap().await?;
                account.cache = cache;
                if totals.day == now.with_timezone(&account.timezone).date_naive() {
                    for (period, start, ..) in totals.exceeded(account.limits) {
                        self.store.mark_budget_alert(id, period, start)?;
                    }
                    account.current = Some(totals);
                }
            }
            let timezone = account.timezone;
            if account.current.as_ref().is_some_and(|current| {
                current.day == now.with_timezone(&timezone).date_naive()
                    && now - current.checked_at < TimeDelta::minutes(1)
            }) {
                continue;
            }
            let totals = Totals::new(now, timezone);
            // Midnight can be skipped by a timezone transition. Include the
            // preceding day in that case; charges are grouped by local date.
            let monday = totals.week.and_hms_opt(0, 0, 0).unwrap();
            let since = timezone
                .from_local_datetime(&monday)
                .earliest()
                .map_or_else(|| monday.and_utc() - TimeDelta::days(1), |at| at.to_utc());
            let sessions = self.store.budget_sessions(id, since)?;
            let cache = std::mem::take(&mut account.cache);
            account.pending = Some(tokio::task::spawn_blocking(move || {
                scan(timezone, totals, sessions, cache)
            }));
        }
        Ok(())
    }
}
