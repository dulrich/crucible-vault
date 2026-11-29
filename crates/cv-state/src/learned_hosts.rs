//! `learned_hosts`: a publication host proved by a tracker observation, owned by the first
//! publication that proved it (the host is the key). Minimal accessors; plan `intake-foundations`
//! WP-3 extends them.
//!
//! The read-only [`crate::StateReader`] treats a database without the table (one not yet
//! migrated to v22) as holding no rows.

use crate::error::Result;
use crate::migrate::has_table;
use crate::store::{StateDb, StateReader};
use rusqlite::{Connection, params};
use serde::Serialize;

/// One `learned_hosts` row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LearnedHost {
    /// The host, in canonical form (the caller canonicalizes).
    pub host: String,
    /// The publication that first proved it.
    pub publication: String,
    /// When it was first proved.
    pub first_ms: i64,
    /// The kind of evidence (e.g. `rss-link`, `mail-url`).
    pub evidence: String,
}

/// Every learned host, by host; none when the database predates v22 (the shared lookup of
/// [`StateDb::learned_hosts`] and [`crate::IntakeRead::learned_hosts`]).
pub(crate) fn learned(conn: &Connection) -> Result<Vec<LearnedHost>> {
    if !has_table(conn, "learned_hosts")? {
        return Ok(Vec::new());
    }
    let mut stmt = conn
        .prepare("SELECT host, publication, first_ms, evidence FROM learned_hosts ORDER BY host")?;
    let rows = stmt.query_map([], |r| {
        Ok(LearnedHost {
            host: r.get(0)?,
            publication: r.get(1)?,
            first_ms: r.get(2)?,
            evidence: r.get(3)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

impl StateDb {
    /// Every learned host, by host.
    pub fn learned_hosts(&self) -> Result<Vec<LearnedHost>> {
        learned(self.conn())
    }

    /// Records `h` unless its host is already learned (first proof wins); returns whether it was
    /// inserted.
    pub fn insert_learned_host(&mut self, h: &LearnedHost) -> Result<bool> {
        Ok(self.conn().execute(
            "INSERT INTO learned_hosts (host, publication, first_ms, evidence)
             VALUES (?1, ?2, ?3, ?4) ON CONFLICT (host) DO NOTHING",
            params![h.host, h.publication, h.first_ms, h.evidence],
        )? == 1)
    }

    /// Deletes the learned `host`; returns whether it existed.
    pub fn delete_learned_host(&mut self, host: &str) -> Result<bool> {
        Ok(self
            .conn()
            .execute("DELETE FROM learned_hosts WHERE host = ?1", [host])?
            == 1)
    }
}

impl StateReader {
    /// Every learned host, by host; none when the database predates v22 (the editor's handle on
    /// the same lookup [`crate::IntakeRead::learned_hosts`] serves).
    pub fn learned_hosts(&self) -> Result<Vec<LearnedHost>> {
        learned(&self.conn)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::QueueConfig;

    #[test]
    fn learned_hosts_first_proof_wins() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = StateDb::open(&dir.path().join("state.db"), 1, QueueConfig::default()).unwrap();
        let h = |p: &str| LearnedHost {
            host: "example.org".into(),
            publication: p.into(),
            first_ms: 1,
            evidence: "rss-link".into(),
        };
        assert!(s.insert_learned_host(&h("A")).unwrap());
        assert!(!s.insert_learned_host(&h("B")).unwrap());
        assert_eq!(s.learned_hosts().unwrap(), vec![h("A")]);
        assert!(s.delete_learned_host("example.org").unwrap());
        assert!(!s.delete_learned_host("example.org").unwrap());
    }
}
