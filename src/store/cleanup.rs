use super::{Store, run_from_row};
use crate::{
    model::{CommandError, RunAction, RunRecord, RunStatus},
    worktree::{CheckoutIdentity, CleanupOwner},
};
use chrono::{DateTime, Utc};
use eyre::{Context, Result};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use std::{
    ffi::OsStr,
    fs, io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
};

pub(crate) const PENDING: &str = "pending";
pub(crate) const INTERRUPTED: &str = "interrupted: daemon stopped before confirming cleanup";
pub(crate) const TAB_CLOSED: &str = "only the owned successful run tab was closed";
pub(crate) const UNSTARTED_CLOSED: &str = "prompt never reached omp; run closed without work";
const WORKTREE_CREATED: &str = "run worktree created";
const WORKTREE_IDENTITY: &str = "run worktree ownership recorded";

pub(crate) enum CleanupGate {
    Ready,
    CloseTab,
    Blocked(&'static str),
}

fn completed(run: &RunRecord) -> bool {
    run.cleanup
        .as_deref()
        .is_some_and(|state| state.starts_with("worktree removed;"))
}

#[derive(Clone, Copy)]
enum WorktreePath {
    Present,
    Missing,
    Unusable(&'static str),
}

impl WorktreePath {
    fn of(run: &RunRecord) -> Self {
        let Some(path) = &run.worktree else {
            return Self::Unusable("No worktree was recorded for this run");
        };
        match fs::symlink_metadata(path) {
            Ok(meta) if meta.is_dir() => Self::Present,
            Ok(_) => {
                Self::Unusable("The recorded worktree path is not a directory or is a symlink")
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Self::Missing,
            Err(_) => Self::Unusable(
                "The worktree path cannot be read; check directory access before retrying",
            ),
        }
    }

    fn problem(self) -> Option<&'static str> {
        match self {
            Self::Present => None,
            Self::Missing => {
                Some("The worktree path no longer exists; no branch-only retry is allowed")
            }
            Self::Unusable(reason) => Some(reason),
        }
    }
}

impl Store {
    /// Terminal or retained worktrees and any cleanup whose outcome is still uncertain.
    pub fn cleanup_list(&self) -> Result<Value> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {} FROM runs WHERE worktree IS NOT NULL AND
             (cleanup = ?1 OR cleanup LIKE 'interrupted:%' OR
              ((cleanup IS NULL OR cleanup NOT LIKE 'worktree removed;%')
               AND status NOT IN ('queued', 'starting', 'working')
               AND (status != 'attention' OR finished_at IS NOT NULL)))
             ORDER BY coalesce(finished_at, created_at) ASC, rowid ASC",
            self.run_projection(),
        ))?;
        let now = Utc::now();
        let mut rows = Vec::new();
        for run in stmt.query_map([PENDING], run_from_row)? {
            let run = run?;
            let interrupted = run
                .cleanup
                .as_deref()
                .is_some_and(|state| state == PENDING || state.starts_with("interrupted:"));
            let path = WorktreePath::of(&run);
            if !interrupted && matches!(path, WorktreePath::Missing) {
                continue;
            }
            rows.push(self.cleanup_row(&run, now, path.problem())?);
        }
        Ok(Value::Array(rows))
    }

    /// Inspect a run even if its path is absent or cleanup has completed.
    pub fn cleanup_inspect(&self, id: &str) -> Result<Value> {
        let run = self
            .get(id)?
            .ok_or_else(|| CommandError::run_not_found(id))?;
        self.cleanup_row(&run, Utc::now(), WorktreePath::of(&run).problem())
    }

    fn cleanup_row(
        &self,
        run: &RunRecord,
        now: DateTime<Utc>,
        problem: Option<&'static str>,
    ) -> Result<Value> {
        let (retryable, reason) = match (self.cleanup_gate(run)?, problem) {
            (CleanupGate::Blocked(reason), _) | (_, Some(reason)) => (false, reason),
            (_, None) if self.cleanup_owner(run)?.is_none() => (
                false,
                "Worktree ownership was not recorded; inspect it manually",
            ),
            (CleanupGate::CloseTab, None) => (
                true,
                "Tern tab retained; only an idle owned tab without other panes can be closed for cleanup",
            ),
            (CleanupGate::Ready, None) => (
                true,
                run.cleanup
                    .as_deref()
                    .unwrap_or("The run ended but its worktree was retained"),
            ),
        };
        let pull_requests: Vec<_> = run
            .artifacts
            .iter()
            .filter(|url| {
                let rest = url
                    .strip_prefix("https://")
                    .or_else(|| url.strip_prefix("http://"));
                rest.and_then(|rest| rest.split_once('/'))
                    .is_some_and(|(host, path)| {
                        !host.is_empty()
                            && path
                                .rsplit_once("/pull/")
                                .is_some_and(|(_, number)| number.parse::<u64>().is_ok())
                    })
            })
            .collect();
        Ok(json!({
            "id": run.id,
            "task_id": run.task_id,
            "branch": run.branch,
            "repo": run.repo,
            "worktree": run.worktree,
            "cleanup": run.cleanup,
            "finished_at": run.finished_at,
            "created_at": run.created_at,
            "age_seconds": (now - run.finished_at.unwrap_or(run.created_at)).num_seconds().max(0),
            "artifacts": run.artifacts,
            "pull_requests": pull_requests,
            "status": run.status,
            "retryable": retryable,
            "reason": reason,
        }))
    }

    /// Business outcome and Tern identity are independent of the path's current state.
    pub(crate) fn cleanup_gate(&self, run: &RunRecord) -> Result<CleanupGate> {
        let closed = || self.cleanup_tab_confirmed(run);
        Ok(if run.cleanup.as_deref() == Some(PENDING) {
            CleanupGate::Blocked("Worktree cleanup is already pending")
        } else if completed(run) {
            CleanupGate::Blocked("Worktree cleanup already completed")
        } else if run.worktree.is_none() || run.branch.is_empty() {
            CleanupGate::Blocked("No owned worktree and branch were recorded for this run")
        } else if run.awaiting_stop || run.status.holds_slot() || run.status == RunStatus::Queued {
            CleanupGate::Blocked("The run is still active or awaiting stop")
        } else if run.controls().allows(RunAction::Resume) {
            CleanupGate::Blocked("The run is resumable; its worktree is retained")
        } else if run.finished_at.is_none() {
            CleanupGate::Blocked("The run's outcome is not confirmed; its worktree is retained")
        } else if matches!(run.status, RunStatus::Failed | RunStatus::Cancelled)
            && run.released
            && run.target.is_some()
            && closed()?
        {
            // The startup failure path closed a session proven not to have received work.
            CleanupGate::Ready
        } else if !run.status.is_success()
            && !matches!(run.status, RunStatus::Skipped | RunStatus::Cancelled)
        {
            CleanupGate::Blocked(
                "The run's outcome requires manual recovery; its worktree is retained",
            )
        } else if run.target.is_none() {
            if run.prompt_submitted || run.saw_activity || run.native_session.is_some() {
                CleanupGate::Blocked(
                    "The run's tab identity is missing; nothing can be safely removed",
                )
            } else {
                CleanupGate::Ready
            }
        } else if closed()? {
            CleanupGate::Ready
        } else if run.tab_closed || run.native_session.is_none() || !run.status.is_success() {
            CleanupGate::Blocked(
                "The run's tab could not be verified as safely closed; inspect the Tern tab and worktree manually",
            )
        } else {
            CleanupGate::CloseTab
        })
    }

    fn cleanup_tab_confirmed(&self, run: &RunRecord) -> Result<bool> {
        let Some(target) = &run.target else {
            return Ok(false);
        };
        if !run.tab_closed {
            return Ok(false);
        }
        let reason = if matches!(run.status, RunStatus::Failed | RunStatus::Cancelled) {
            UNSTARTED_CLOSED
        } else {
            TAB_CLOSED
        };
        // Generic observation also sets `tab_closed` when a pane disappears
        // or changes identity, neither of which proves the rest of its tab is unused.
        self.conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM events WHERE run_id = ?1 AND reason = ?2
             AND json_extract(data, '$.run.segment') = ?3
             AND json_extract(data, '$.run.target.launch_id') = ?4
             AND json_extract(data, '$.run.tab_closed') = 1)",
                params![run.id, reason, run.segment, target.launch_id],
                |row| row.get(0),
            )
            .wrap_err("read safe run tab close")
    }

    pub(crate) fn remember_cleanup_worktree(&mut self, run: &RunRecord) -> Result<()> {
        let identity = run.worktree.as_deref().and_then(|path| match CheckoutIdentity::read(&run.repo, path) {
            Ok(identity) => Some(identity),
            Err(error) => {
                tracing::warn!(run = %run.id, %error, "worktree ownership not confirmed for cleanup");
                None
            }
        });
        self.note(
            &run.id,
            run.updated_at,
            WORKTREE_IDENTITY,
            json!({
                "worktree": run.worktree, "branch": run.branch, "identity": identity,
            }),
        )
    }

    pub(crate) fn cleanup_owner(&self, run: &RunRecord) -> Result<Option<CleanupOwner>> {
        let Some(path) = &run.worktree else {
            return Ok(None);
        };
        let claim: Option<String> = self.conn.query_row(
            "SELECT data FROM events WHERE run_id = ?1 AND reason = ?2 ORDER BY id DESC LIMIT 1",
            params![run.id, WORKTREE_IDENTITY],
            |row| row.get(0),
        ).optional()?;
        if let Some(claim) = claim {
            #[derive(serde::Deserialize)]
            struct Claim {
                worktree: Option<PathBuf>,
                branch: String,
                identity: Option<CheckoutIdentity>,
            }
            #[derive(serde::Deserialize)]
            struct Note {
                data: Claim,
            }
            let Note { data: claim } =
                serde_json::from_str(&claim).wrap_err("decode worktree ownership")?;
            return Ok(
                if claim.worktree.as_deref() == Some(path.as_path()) && claim.branch == run.branch {
                    claim.identity.map(CleanupOwner::Recorded)
                } else {
                    None
                },
            );
        }
        let at: Option<i64> = self
            .conn
            .query_row(
                "SELECT at FROM events WHERE run_id = ?1 AND reason = ?2
             AND json_extract(data, '$.run.worktree') = ?3
             AND json_extract(data, '$.run.branch') = ?4 ORDER BY id DESC LIMIT 1",
                params![run.id, WORKTREE_CREATED, path.to_string_lossy(), run.branch],
                |row| row.get(0),
            )
            .optional()?;
        Ok(at.map(|recorded_at| CleanupOwner::Legacy { recorded_at }))
    }

    /// Compare file IDs as well as names: a second run can have an aliased path.
    pub(crate) fn cleanup_conflict(&self, run: &RunRecord) -> Result<Option<String>> {
        let Some(path) = &run.worktree else {
            return Ok(None);
        };
        let mut stmt = self.conn.prepare(
            "WITH owners AS (
               SELECT id, worktree, repo,
                 (cleanup IS NULL OR cleanup NOT LIKE 'worktree removed;%') AS retained,
                 (status IN ('queued', 'starting', 'working') OR awaiting_stop = 1
                  OR (blocked = 1 AND released = 0) OR (target IS NOT NULL AND tab_closed = 0)) AS active
               FROM runs WHERE id != ?1
             )
             SELECT id, CASE WHEN retained OR active THEN worktree END,
                        CASE WHEN active THEN repo END
             FROM owners WHERE active OR (retained AND worktree IS NOT NULL)",
        )?;
        let mut rows = stmt.query([&run.id])?;
        let target_id = file_id(path);
        while let Some(row) = rows.next()? {
            for index in 1..=2 {
                if let rusqlite::types::ValueRef::Text(raw) = row.get_ref(index)? {
                    let other = Path::new(OsStr::from_bytes(raw));
                    if path == other || target_id.is_some_and(|id| file_id(other) == Some(id)) {
                        return Ok(Some(row.get(0)?));
                    }
                }
            }
        }
        Ok(None)
    }

    pub(crate) fn pending_cleanups(&self) -> Result<Vec<RunRecord>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {} FROM runs WHERE cleanup = ?1",
            self.run_projection(),
        ))?;
        Ok(stmt
            .query_map([PENDING], run_from_row)?
            .collect::<rusqlite::Result<_>>()?)
    }
}

pub(crate) fn file_id(path: &Path) -> Option<(u64, u64)> {
    let meta = fs::metadata(path).ok()?;
    Some((meta.dev(), meta.ino()))
}
