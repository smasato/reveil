//! Runs lent to a worker, and runs taken from an origin.
use super::*;
use crate::model::delegation::{Assignment, ReportSegment, SharedFile};

/// The origin's record of a run it lent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Loan {
    pub worker: String,
    /// The grace offered to this worker, including on redelivery.
    pub grace_secs: u64,
    /// The worker reported the run at least once.
    pub accepted: bool,
    /// After accepting the run the worker omitted it from a full exchange.
    pub lost: bool,
    /// A result was announced but has not been committed. Never reclaim it.
    pub report_pending: bool,
    /// Last result committed here. The worker sends them in segment order.
    pub reported: Option<u32>,
    /// Interrupt the agent at the next exchange.
    pub stop: bool,
    /// The work went to another run; the worker must stop.
    pub revoked: bool,
    /// The run's branch was seen on the remote. Never withdrawn: a merge can
    /// delete the branch, and the work must still not be repeated.
    pub published: bool,
    /// Last exchange that covered this run.
    pub contact: DateTime<Utc>,
}

/// The worker's record of a run it took.
#[derive(Clone, Debug)]
pub(crate) struct Lease {
    pub assignment: Assignment,
    pub grace_secs: u64,
    /// When the last exchange the origin answered was sent.
    pub contact: DateTime<Utc>,
    /// Stopped for lack of contact; resume once the origin confirms the run.
    pub paused: bool,
    /// The segment whose result the origin has committed.
    pub reported: Option<u32>,
    /// The segment whose conversation files the origin has.
    pub uploaded: Option<u32>,
    /// The origin ended the assignment, even if the agent is still stopping.
    pub settled: bool,
    /// A withdrawn assignment must not upload a conversation to the origin.
    pub revoked: bool,
}

pub(crate) struct PendingReport {
    pub header: ReportSegment,
    pub available: bool,
    pub more: bool,
}

pub(super) fn initialize(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS loans (
            run_id TEXT PRIMARY KEY REFERENCES runs (id),
            worker TEXT NOT NULL,
            grace_secs INTEGER NOT NULL,
            accepted INTEGER NOT NULL,
            lost INTEGER NOT NULL DEFAULT 0,
            report_pending INTEGER NOT NULL DEFAULT 0,
            reported INTEGER,
            stop INTEGER NOT NULL,
            revoked INTEGER NOT NULL,
            published INTEGER NOT NULL,
            contact INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS loan_offers (
            run_id TEXT PRIMARY KEY REFERENCES loans (run_id) ON DELETE CASCADE,
            assignment TEXT NOT NULL,
            files TEXT NOT NULL
        );
        CREATE TRIGGER IF NOT EXISTS forget_accepted_offer
        AFTER UPDATE OF accepted, revoked ON loans
        WHEN OLD.accepted = 0 AND OLD.revoked = 0 AND (NEW.accepted OR NEW.revoked)
        BEGIN
            DELETE FROM loan_offers WHERE run_id = NEW.run_id;
        END;
        CREATE TABLE IF NOT EXISTS delegation_cooldowns (
            task_id TEXT PRIMARY KEY,
            until INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS leases (
            run_id TEXT PRIMARY KEY REFERENCES runs (id),
            assignment TEXT NOT NULL,
            grace_secs INTEGER NOT NULL,
            contact INTEGER NOT NULL,
            paused INTEGER NOT NULL,
            reported INTEGER,
            uploaded INTEGER,
            settled INTEGER NOT NULL,
            revoked INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS worker_reports (
            run_id TEXT NOT NULL REFERENCES leases (run_id) ON DELETE CASCADE,
            segment INTEGER NOT NULL,
            header TEXT NOT NULL,
            body TEXT,
            PRIMARY KEY (run_id, segment)
        );",
    )
    .wrap_err("initialize delegation")?;
    // Without a recorded grace, allow the longest valid interval (seven days)
    // rather than risk repeating a live run.
    for (table, column, kind) in [
        ("leases", "reported", "INTEGER"),
        ("leases", "revoked", "INTEGER NOT NULL DEFAULT 0"),
        ("loans", "grace_secs", "INTEGER NOT NULL DEFAULT 604800"),
        ("loans", "lost", "INTEGER NOT NULL DEFAULT 0"),
        ("loans", "report_pending", "INTEGER NOT NULL DEFAULT 0"),
        ("loans", "reported", "INTEGER"),
    ] {
        if !conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_info(?1) WHERE name=?2)",
            [table, column],
            |row| row.get::<_, bool>(0),
        )? {
            conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {kind}"))?;
        }
    }
    Ok(())
}

impl Store {
    pub(crate) fn loans(&self) -> Result<HashMap<String, Loan>> {
        self.conn
            .prepare(
                "SELECT run_id, worker, accepted, stop, revoked, published, contact, grace_secs, lost, \
                 report_pending, reported FROM loans",
            )?
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, i64>(7)?,
                    row.get(8)?,
                    row.get(9)?,
                    row.get(10)?,
                ))
            })?
            .map(|row| {
                let (id, worker, accepted, stop, revoked, published, contact, grace_secs, lost, report_pending, reported) = row?;
                Ok((
                    id,
                    Loan {
                        worker,
                        grace_secs: u64::try_from(grace_secs)?,
                        accepted,
                        lost,
                        report_pending,
                        reported,
                        stop,
                        revoked,
                        published,
                        contact: decode_time(contact)?,
                    },
                ))
            })
            .collect()
    }

    pub(crate) fn put_loan(&self, run_id: &str, loan: &Loan) -> Result<()> {
        self.conn
            .prepare_cached(
                "INSERT INTO loans \
                 (run_id, worker, accepted, stop, revoked, published, contact, grace_secs, lost, report_pending, reported) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11) \
                 ON CONFLICT(run_id) DO UPDATE SET accepted=excluded.accepted, stop=excluded.stop, \
                 revoked=excluded.revoked, published=excluded.published, contact=excluded.contact, lost=excluded.lost, \
                 report_pending=excluded.report_pending, reported=excluded.reported",
            )?
            .execute(params![
                run_id,
                loan.worker,
                loan.accepted,
                loan.stop,
                loan.revoked,
                loan.published,
                encode_time(loan.contact),
                i64::try_from(loan.grace_secs)?,
                loan.lost,
                loan.report_pending,
                loan.reported
            ])
            .wrap_err("save loan")?;
        Ok(())
    }

    /// Keep large payloads off the heartbeat path. The CLI reads the files
    /// separately because they can exceed the daemon's reply limit.
    pub(crate) fn save_offer(
        &self,
        assignment: &Assignment,
        files: Result<Vec<SharedFile>, String>,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO loan_offers (run_id, assignment, files) VALUES (?1, ?2, ?3)",
            params![
                assignment.run.id,
                json_string(assignment, "offered assignment")?,
                json_string(&files, "offered files")?,
            ],
        )?;
        Ok(())
    }

    pub(crate) fn offered_assignment(&self, id: &str) -> Result<Option<Assignment>> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT assignment FROM loan_offers WHERE run_id = ?1",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        raw.map(|text| decode_json(&text, "offered assignment"))
            .transpose()
    }

    pub(crate) fn offered_files(&self, id: &str) -> Result<Vec<SharedFile>> {
        let raw: String = self.conn.query_row(
            "SELECT files FROM loan_offers WHERE run_id = ?1",
            [id],
            |row| row.get(0),
        )?;
        decode_json::<Result<Vec<SharedFile>, String>>(&raw, "offered files")?
            .map_err(|message| eyre!(message))
    }

    pub(crate) fn delete_loan(&self, run_id: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM loans WHERE run_id = ?1", [run_id])
            .wrap_err("delete loan")?;
        Ok(())
    }

    pub(crate) fn keep_local_until(&self, task: &str, until: DateTime<Utc>) -> Result<()> {
        self.conn.execute(
            "INSERT INTO delegation_cooldowns (task_id, until) VALUES (?1, ?2)
             ON CONFLICT(task_id) DO UPDATE SET until=excluded.until",
            params![task, encode_time(until)],
        )?;
        Ok(())
    }

    pub(crate) fn delegation_cooldowns(
        &self,
        now: DateTime<Utc>,
    ) -> Result<HashMap<String, DateTime<Utc>>> {
        self.conn.execute(
            "DELETE FROM delegation_cooldowns WHERE until <= ?1",
            [encode_time(now)],
        )?;
        self.conn
            .prepare("SELECT task_id, until FROM delegation_cooldowns")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .map(|row| {
                let (task, until) = row?;
                Ok((task, decode_time(until)?))
            })
            .collect()
    }

    /// Only a worker that forgot a pending stop needs manual confirmation.
    /// Older origins dropped the loan when the worker forgot it.
    pub(crate) fn lost_stop(&self, run: &RunRecord, here: Option<&str>) -> Result<bool> {
        if !run.awaiting_stop
            || run.released
            || run.target.is_some()
            || !matches!(run.status, RunStatus::Interrupted | RunStatus::TimedOut)
            || run.worker_id.is_none()
            || run.worker_id.as_deref() == here
        {
            return Ok(false);
        }
        Ok(self.conn.query_row(
            "SELECT NOT EXISTS (SELECT 1 FROM loans WHERE run_id = ?1 AND lost = 0)",
            [&run.id],
            |row| row.get(0),
        )?)
    }

    /// The origin marker outlives a withdrawn lease. Completion has no daemon
    /// to ask, so read the same pause and settlement flags from disk.
    pub(crate) fn lease_confirmed(&self, id: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM leases WHERE run_id = ?1 AND paused = 0 AND settled = 0)",
            [id],
            |row| row.get(0),
        )?)
    }

    pub(crate) fn leases(&self) -> Result<HashMap<String, Lease>> {
        self.conn
            .prepare(
                "SELECT run_id, assignment, grace_secs, contact, paused, uploaded, settled, reported, revoked \
                 FROM leases",
            )?
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get(4)?,
                    row.get::<_, Option<i64>>(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                ))
            })?
            .map(|row| {
                let (id, assignment, grace, contact, paused, uploaded, settled, reported, revoked) = row?;
                Ok((
                    id,
                    Lease {
                        assignment: decode_json(&assignment, "lease assignment")?,
                        grace_secs: grace as u64,
                        contact: decode_time(contact)?,
                        paused,
                        reported,
                        uploaded: uploaded.map(|segment| segment as u32),
                        settled,
                        revoked,
                    },
                ))
            })
            .collect()
    }

    /// Save the exact validated result with the local outcome. A missing
    /// pre-upgrade file still needs a pending record, never a status-only ACK.
    pub(crate) fn queue_report(&self, run: &RunRecord, body: Option<&str>) -> Result<()> {
        let header = ReportSegment {
            segment: run.segment,
            status: run.status,
            started_at: run.started_at,
            finished_at: run
                .finished_at
                .expect("a committed result has a finish time"),
            prompt_submitted: run.prompt_submitted,
            saw_activity: run.saw_activity,
        };
        self.conn.execute(
            "INSERT INTO worker_reports (run_id, segment, header, body) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(run_id, segment) DO UPDATE SET body=excluded.body WHERE worker_reports.body IS NULL",
            params![run.id, run.segment, json_string(&header, "report segment")?, body],
        )?;
        Ok(())
    }

    /// Read just the head of the queue, not every 1 MiB body on every tick.
    pub(crate) fn pending_report(&self, id: &str) -> Result<Option<PendingReport>> {
        let row = self.conn.prepare_cached(
            "SELECT header, body IS NOT NULL, EXISTS (
                SELECT 1 FROM worker_reports next WHERE next.run_id = r.run_id AND next.segment > r.segment
             ) FROM worker_reports r WHERE run_id = ?1 ORDER BY segment LIMIT 1"
        )?.query_row([id], |row| Ok((row.get::<_, String>(0)?, row.get(1)?, row.get(2)?))).optional()?;
        row.map(|(header, available, more)| {
            Ok(PendingReport {
                header: decode_json(&header, "report segment")?,
                available,
                more,
            })
        })
        .transpose()
    }

    pub(crate) fn report_body(&self, id: &str, segment: u32) -> Result<String> {
        Ok(self
            .conn
            .prepare_cached("SELECT body FROM worker_reports WHERE run_id = ?1 AND segment = ?2")?
            .query_row(params![id, segment], |row| row.get(0))?)
    }

    pub(crate) fn acknowledge_report(&mut self, id: &str, segment: u32) -> Result<()> {
        let tx = self.conn.savepoint()?;
        tx.execute(
            "DELETE FROM worker_reports WHERE run_id = ?1 AND segment = ?2",
            params![id, segment],
        )?;
        tx.execute(
            "UPDATE leases SET reported = ?2 WHERE run_id = ?1",
            params![id, segment],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn archive_report(&self, run: &RunRecord, event: RunEvent<'_>) -> Result<()> {
        events::append_snapshot(
            &self.conn,
            run,
            run.updated_at,
            "worker result received after the next segment started",
            event,
        )
    }

    pub(crate) fn put_lease(&self, run_id: &str, lease: &Lease) -> Result<()> {
        self.conn
            .prepare_cached(
                "INSERT INTO leases \
                 (run_id, assignment, grace_secs, contact, paused, uploaded, settled, reported, revoked) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) \
                 ON CONFLICT(run_id) DO UPDATE SET contact=excluded.contact, paused=excluded.paused, \
                 uploaded=excluded.uploaded, settled=excluded.settled, reported=excluded.reported, revoked=excluded.revoked",
            )?
            .execute(params![
                run_id,
                json_string(&lease.assignment, "lease assignment")?,
                i64::try_from(lease.grace_secs)?,
                encode_time(lease.contact),
                lease.paused,
                lease.uploaded.map(i64::from),
                lease.settled,
                lease.reported,
                lease.revoked
            ])
            .wrap_err("save lease")?;
        Ok(())
    }

    /// Record an answered exchange without rewriting the assignments.
    pub(crate) fn touch_leases(&self, contact: DateTime<Utc>) -> Result<()> {
        self.conn
            .prepare_cached("UPDATE leases SET contact = ?1")?
            .execute([encode_time(contact)])
            .wrap_err("renew leases")?;
        Ok(())
    }

    pub(crate) fn delete_lease(&self, run_id: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM leases WHERE run_id = ?1", [run_id])
            .wrap_err("delete lease")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_old_lease_has_no_confirmed_report() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE leases (run_id TEXT PRIMARY KEY, uploaded INTEGER);
             INSERT INTO leases VALUES ('old', 2);",
        )
        .unwrap();
        initialize(&conn).unwrap();
        initialize(&conn).unwrap();
        let receipt: (u32, Option<u32>) = conn
            .query_row(
                "SELECT uploaded, reported FROM leases WHERE run_id = 'old'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(receipt, (2, None));
    }

    #[test]
    fn an_old_loan_allows_the_longest_grace_before_reclaim() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE loans (run_id TEXT PRIMARY KEY);
             INSERT INTO loans VALUES ('old');",
        )
        .unwrap();
        initialize(&conn).unwrap();
        initialize(&conn).unwrap();
        let grace: i64 = conn
            .query_row(
                "SELECT grace_secs FROM loans WHERE run_id='old'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(grace, 7 * 24 * 60 * 60);
    }
}
