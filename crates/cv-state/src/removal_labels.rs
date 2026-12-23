//! Removal labels (plan `intake-removals-sources-rescan` WP-4, migration v20): one row per
//! non-blank line the user labelled while resolving a `[!removed]` fold group (origin `fold`)
//! or trimming a selection (origin `selection`). Training data for the per-publication
//! recurring-line learning (WP-5) and `cv removals export`. The normalized line and its key are
//! computed by the caller (`cv_ingest::boilerplate`); this crate does not depend on `cv-ingest`.

use crate::error::Result;
use crate::mail_boilerplate::{from_db, to_db};
use crate::note_ids::live_at;
use crate::store::{StateDb, StateReader};
use cv_protocol::{RemovalOrigin, RemovalVerdict};
use rusqlite::types::{FromSqlError, ValueRef};
use rusqlite::{Connection, params};
use serde::Serialize;

/// One publication's labelled lines, by verdict (plan `abstract-removal-confidence-deletion`
/// WP-4 label contract): the stored `line` text, which the caller keys with
/// `cv_ingest::boilerplate::Labels::from_lines` (the masked tier key). The stored exact
/// `line_key` column is not used for lookup.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PublicationLabels {
    /// Distinct lines labelled `keep`, sorted.
    pub keep: Vec<String>,
    /// Distinct lines labelled `delete`, sorted.
    pub delete: Vec<String>,
}

/// One `removal_labels` row (without its id). Field names match the columns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RemovalLabel {
    /// Durable note id (`note_ids.id`); `None` for a delivered verdict on a note this host does not
    /// have.
    pub note_id: Option<i64>,
    /// The note's `publication` frontmatter value; blank when none.
    pub publication: String,
    /// Span kind: `cv_ingest::enrich::SpanKind`'s serialised form, blank for none. Open-ended
    /// (stored and exported kinds include ones the enrich model does not emit, e.g. `banner`).
    pub kind: String,
    /// Stored and exported as `delete` | `keep`.
    pub verdict: RemovalVerdict,
    /// Stored and exported as `fold` | `selection`.
    pub origin: RemovalOrigin,
    /// The normalized line.
    pub line: String,
    /// `cv_ingest::boilerplate::line_key` of `line` (stored bit-cast to INTEGER, as
    /// `mail_boilerplate.line_key`).
    pub line_key: u64,
    /// When the label was recorded.
    pub at_ms: i64,
}

/// An undelivered `removal_labels` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitingLabel {
    /// The row's id.
    pub id: i64,
    /// Its delivery key.
    pub key: String,
    pub label: RemovalLabel,
}

/// A verdict delivered by another host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveredLabel {
    /// Its delivery key.
    pub key: String,
    /// The note's vault-relative path, when it has one.
    pub path: Option<String>,
    /// The row; its `note_id` is ignored (it would be the other host's).
    pub label: RemovalLabel,
}

/// Inserts `l` for `note_id`, or nothing when `key` is stored already; returns the rows written.
fn insert(
    conn: &Connection,
    l: &RemovalLabel,
    note_id: Option<i64>,
    key: Option<&str>,
    delivered_ms: Option<i64>,
) -> Result<u64> {
    let n = conn
        .prepare_cached(
            "INSERT INTO removal_labels (note_id, publication, kind, verdict, origin, line,
                 line_key, at_ms, delivery_key, delivered_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT (delivery_key) DO NOTHING",
        )?
        .execute(params![
            note_id,
            l.publication,
            l.kind,
            l.verdict.as_str(),
            l.origin.as_str(),
            l.line,
            to_db(l.line_key),
            l.at_ms,
            key,
            delivered_ms
        ])?;
    Ok(n as u64)
}

impl StateDb {
    /// Inserts every row in one transaction; returns how many were written.
    pub fn insert_removal_labels(&mut self, rows: &[RemovalLabel]) -> Result<usize> {
        let tx = self.conn().unchecked_transaction()?;
        for l in rows {
            insert(&tx, l, l.note_id, None, None)?;
        }
        tx.commit()?;
        Ok(rows.len())
    }

    /// Inserts every row with its delivery key, to be delivered to the hub, in one transaction.
    pub fn insert_waiting_removal_labels(&mut self, rows: &[(RemovalLabel, String)]) -> Result<()> {
        let tx = self.conn().unchecked_transaction()?;
        for (l, key) in rows {
            insert(&tx, l, l.note_id, Some(key), None)?;
        }
        Ok(tx.commit()?)
    }

    /// The ids of the rows without a delivery key, oldest first.
    pub fn unkeyed_removal_labels(&self) -> Result<Vec<i64>> {
        let mut stmt = self
            .conn()
            .prepare("SELECT id FROM removal_labels WHERE delivery_key IS NULL ORDER BY id")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Gives each row `id` its delivery key, in one transaction; a row that has one keeps it.
    pub fn key_removal_labels(&mut self, keys: &[(i64, String)]) -> Result<()> {
        let tx = self.conn().unchecked_transaction()?;
        for (id, key) in keys {
            tx.execute(
                "UPDATE removal_labels SET delivery_key = ?2 WHERE id = ?1 AND delivery_key IS NULL",
                params![id, key],
            )?;
        }
        Ok(tx.commit()?)
    }

    /// At most `limit` undelivered rows (a key and no `delivered_ms`) with an id above `after`,
    /// oldest first.
    pub fn waiting_removal_labels(&self, after: i64, limit: usize) -> Result<Vec<WaitingLabel>> {
        let mut stmt = self.conn().prepare_cached(
            "SELECT note_id, publication, kind, verdict, origin, line, line_key, at_ms, id,
                 delivery_key
             FROM removal_labels
             WHERE id > ?1 AND delivery_key IS NOT NULL AND delivered_ms IS NULL
             ORDER BY id LIMIT ?2",
        )?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows = stmt.query_map(params![after, limit], |r| {
            Ok(WaitingLabel {
                label: label_at(r)?,
                id: r.get(8)?,
                key: r.get(9)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// How many rows are undelivered.
    pub fn waiting_removal_label_count(&self) -> Result<u64> {
        let n: i64 = self.conn().query_row(
            "SELECT COUNT(*) FROM removal_labels
             WHERE delivery_key IS NOT NULL AND delivered_ms IS NULL",
            [],
            |r| r.get(0),
        )?;
        Ok(u64::try_from(n).unwrap_or(0))
    }

    /// Marks the rows `ids` as delivered at `now`, in one transaction.
    pub fn mark_removal_labels_delivered(&mut self, ids: &[i64], now: i64) -> Result<()> {
        let tx = self.conn().unchecked_transaction()?;
        for id in ids {
            tx.execute(
                "UPDATE removal_labels SET delivered_ms = ?2 WHERE id = ?1 AND delivered_ms IS NULL",
                params![id, now],
            )?;
        }
        Ok(tx.commit()?)
    }

    /// Stores the verdicts another host delivered, in one transaction; returns how many were new.
    /// A row whose key is stored already is left as it is. The note id is this host's live id at
    /// the row's path, or none; none is minted. `delivered_ms` is set, so this host never takes
    /// such a row for one of its own to deliver.
    pub fn accept_removal_labels(&mut self, rows: &[DeliveredLabel], now: i64) -> Result<u64> {
        let tx = self.conn().unchecked_transaction()?;
        let mut stored = 0;
        for d in rows {
            let note_id = match &d.path {
                Some(p) => live_at(&tx, p)?,
                None => None,
            };
            stored += insert(&tx, &d.label, note_id, Some(&d.key), Some(now))?;
        }
        tx.commit()?;
        Ok(stored)
    }

    /// One publication's labelled lines (the tiers' labels): the distinct stored lines labelled
    /// `keep` and those labelled `delete`. A blank `publication` has no labels.
    pub fn publication_labels(&self, publication: &str) -> Result<PublicationLabels> {
        let mut out = PublicationLabels::default();
        if publication.trim().is_empty() {
            return Ok(out);
        }
        let mut stmt = self.conn().prepare_cached(
            "SELECT DISTINCT line, verdict FROM removal_labels WHERE publication = ?1
             ORDER BY line, verdict",
        )?;
        let rows = stmt.query_map(params![publication], |r| {
            Ok((r.get::<_, String>(0)?, verdict_at(r, 1)?))
        })?;
        for row in rows {
            let (k, v) = row?;
            match v {
                RemovalVerdict::Keep => out.keep.push(k),
                RemovalVerdict::Delete => out.delete.push(k),
            }
        }
        Ok(out)
    }

    /// Every removal label, oldest first.
    pub fn removal_labels(&self) -> Result<Vec<RemovalLabel>> {
        read_all(self.conn())
    }
}

impl StateReader {
    /// Every removal label, oldest first (read-only; `cv removals export`).
    pub fn removal_labels(&self) -> Result<Vec<RemovalLabel>> {
        read_all(&self.conn)
    }
}

fn read_all(conn: &Connection) -> Result<Vec<RemovalLabel>> {
    let mut stmt = conn.prepare(
        "SELECT note_id, publication, kind, verdict, origin, line, line_key, at_ms
         FROM removal_labels ORDER BY id",
    )?;
    let rows = stmt.query_map([], label_at)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Columns 0 to 7 (`note_id` to `at_ms`) as a label.
fn label_at(r: &rusqlite::Row<'_>) -> rusqlite::Result<RemovalLabel> {
    Ok(RemovalLabel {
        note_id: r.get(0)?,
        publication: r.get(1)?,
        kind: r.get(2)?,
        verdict: verdict_at(r, 3)?,
        origin: origin_at(r, 4)?,
        line: r.get(5)?,
        line_key: from_db(r.get(6)?),
        at_ms: r.get(7)?,
    })
}

/// Column `i` as a verdict (the schema's CHECK admits only the two strings).
fn verdict_at(r: &rusqlite::Row<'_>, i: usize) -> rusqlite::Result<RemovalVerdict> {
    match r.get_ref(i)? {
        ValueRef::Text(b"delete") => Ok(RemovalVerdict::Delete),
        ValueRef::Text(b"keep") => Ok(RemovalVerdict::Keep),
        v => Err(invalid(i, v)),
    }
}

/// Column `i` as an origin (the schema's CHECK admits only the two strings).
fn origin_at(r: &rusqlite::Row<'_>, i: usize) -> rusqlite::Result<RemovalOrigin> {
    match r.get_ref(i)? {
        ValueRef::Text(b"fold") => Ok(RemovalOrigin::Fold),
        ValueRef::Text(b"selection") => Ok(RemovalOrigin::Selection),
        v => Err(invalid(i, v)),
    }
}

fn invalid(i: usize, v: ValueRef<'_>) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(i, v.data_type(), Box::new(FromSqlError::InvalidType))
}
