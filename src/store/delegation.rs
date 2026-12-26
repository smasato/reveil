//! Runs lent to a worker, and runs taken from an origin.
use super::*;
use crate::model::delegation::Assignment;

/// The origin's record of a run it lent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Loan {
    pub worker: String,
    /// The grace offered to this worker, including on redelivery.
    pub grace_secs: u64,
    /// The worker reported the run at least once.
    pub accepted: bool,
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
    /// The origin settled the run; only the upload is left.
    pub settled: bool,
}

pub(super) fn initialize(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS loans (
            run_id TEXT PRIMARY KEY REFERENCES runs (id),
            worker TEXT NOT NULL,
            grace_secs INTEGER NOT NULL,
            accepted INTEGER NOT NULL,
            stop INTEGER NOT NULL,
            revoked INTEGER NOT NULL,
            published INTEGER NOT NULL,
            contact INTEGER NOT NULL
        );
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
            settled INTEGER NOT NULL
        );",
    )
    .wrap_err("initialize delegation")?;
    if !conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('leases') WHERE name='reported')",
        [],
        |row| row.get::<_, bool>(0),
    )? {
        conn.execute_batch("ALTER TABLE leases ADD COLUMN reported INTEGER")?;
    }
    // Older origins did not store the agreed grace. Allow the longest valid
    // interval (seven days) rather than risk repeating a live run.
    if !conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('loans') WHERE name='grace_secs')",
        [],
        |row| row.get::<_, bool>(0),
    )? {
        conn.execute_batch(
            "ALTER TABLE loans ADD COLUMN grace_secs INTEGER NOT NULL DEFAULT 604800",
        )?;
    }
    Ok(())
}

impl Store {
    pub(crate) fn loans(&self) -> Result<HashMap<String, Loan>> {
        self.conn
            .prepare(
                "SELECT run_id, worker, accepted, stop, revoked, published, contact, grace_secs FROM loans",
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
                ))
            })?
            .map(|row| {
                let (id, worker, accepted, stop, revoked, published, contact, grace_secs) = row?;
                Ok((
                    id,
                    Loan {
                        worker,
                        grace_secs: u64::try_from(grace_secs)?,
                        accepted,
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
                "INSERT OR REPLACE INTO loans \
                 (run_id, worker, accepted, stop, revoked, published, contact, grace_secs) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?
            .execute(params![
                run_id,
                loan.worker,
                loan.accepted,
                loan.stop,
                loan.revoked,
                loan.published,
                encode_time(loan.contact),
                i64::try_from(loan.grace_secs)?
            ])
            .wrap_err("save loan")?;
        Ok(())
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

    pub(crate) fn leases(&self) -> Result<HashMap<String, Lease>> {
        self.conn
            .prepare(
                "SELECT run_id, assignment, grace_secs, contact, paused, uploaded, settled, reported \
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
                ))
            })?
            .map(|row| {
                let (id, assignment, grace, contact, paused, uploaded, settled, reported) = row?;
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
                    },
                ))
            })
            .collect()
    }

    pub(crate) fn put_lease(&self, run_id: &str, lease: &Lease) -> Result<()> {
        self.conn
            .prepare_cached(
                "INSERT OR REPLACE INTO leases \
                 (run_id, assignment, grace_secs, contact, paused, uploaded, settled, reported) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?
            .execute(params![
                run_id,
                json_string(&lease.assignment, "lease assignment")?,
                i64::try_from(lease.grace_secs)?,
                encode_time(lease.contact),
                lease.paused,
                lease.uploaded.map(i64::from),
                lease.settled,
                lease.reported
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
