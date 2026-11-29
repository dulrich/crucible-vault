//! Stage outcomes (plan `intake-foundations` WP-1, schema v22).
//!
//! `stage_outcomes`: one row per (note id, stage) for what the note itself does not show — a
//! skip (with the fingerprint of the facts it was judged on), a failure (with its attempt count),
//! or an unfinished run (an Ok that left work, with its attempt count; plan `intake-stage-jobs`
//! WP-2, D40). The stage and outcome are the `cv-protocol` enums, stored as their
//! `as_str` names; a row whose stored name this build does not know (written by a newer one) is
//! skipped on read. Rows go when the note id is retired
//! (`note_ids::retire_row`, same transaction); a reset is [`StateDb::clear_stage_outcomes`]. The
//! `outcome` column is text, so `unfinished` needed no schema change. The stage steps write them
//! (the `cv` binary's `steps::stage_record`, plan `intake-stage-jobs` WP-3).
//!
//! The read-only [`crate::StateReader`] treats a database without this table (one not yet
//! migrated to v22) as holding no rows. Learned hosts live in `learned_hosts.rs`.

use crate::error::Result;
use crate::migrate::has_table;
use crate::note_ids::{to_i64, to_id};
use crate::store::StateDb;
use cv_protocol::{NoteId, OutcomeKind, Stage};
use rusqlite::{Connection, params};
use serde::Serialize;

/// One `stage_outcomes` row. Field names match the columns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StageOutcomeRow {
    /// Durable note id (`note_ids.id`).
    pub note_id: NoteId,
    /// The stage (stored as [`Stage::as_str`]).
    pub stage: Stage,
    /// Skipped, failed or unfinished (stored as [`OutcomeKind::as_str`]).
    pub outcome: OutcomeKind,
    /// Why (blank when none).
    pub reason: String,
    /// Attempts so far.
    pub attempts: u32,
    /// `cv_ingest::stage::fingerprint` of the facts judged on.
    pub fingerprint: String,
    /// When the row was first written.
    pub first_ms: i64,
    /// When it was last written.
    pub updated_ms: i64,
}

const COLS: &str = "note_id, stage, outcome, reason, attempts, fingerprint, first_ms, updated_ms";

/// A stored row; `None` when its stage or outcome name is unknown to this build.
fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Option<StageOutcomeRow>> {
    let (Some(stage), Some(outcome)) = (
        Stage::parse(&r.get::<_, String>(1)?),
        OutcomeKind::parse(&r.get::<_, String>(2)?),
    ) else {
        return Ok(None);
    };
    Ok(Some(StageOutcomeRow {
        note_id: to_id(r.get(0)?),
        stage,
        outcome,
        reason: r.get(3)?,
        attempts: u32::try_from(r.get::<_, i64>(4)?).unwrap_or(0),
        fingerprint: r.get(5)?,
        first_ms: r.get(6)?,
        updated_ms: r.get(7)?,
    }))
}

/// The outcome rows of every id in `ids`; none when the database predates v22 (the shared lookup
/// of [`StateDb::stage_outcomes_for`] and [`crate::IntakeRead::stage_outcomes_for`]).
pub(crate) fn outcomes_for(conn: &Connection, ids: &[NoteId]) -> Result<Vec<StageOutcomeRow>> {
    if !has_table(conn, "stage_outcomes")? {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLS} FROM stage_outcomes WHERE note_id = ?1 ORDER BY stage"
    ))?;
    let mut out = Vec::new();
    for id in ids {
        for r in stmt.query_map([to_i64(*id)], row)? {
            out.extend(r?);
        }
    }
    Ok(out)
}

/// Inserts or replaces the row for `(r.note_id, r.stage)` on `conn` (the handle's connection or
/// an open transaction); an existing row keeps its `first_ms`.
fn upsert(conn: &Connection, r: &StageOutcomeRow) -> Result<()> {
    conn.execute(
        &format!(
            "INSERT INTO stage_outcomes ({COLS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT (note_id, stage) DO UPDATE SET outcome = excluded.outcome,
                 reason = excluded.reason, attempts = excluded.attempts,
                 fingerprint = excluded.fingerprint, updated_ms = excluded.updated_ms"
        ),
        params![
            to_i64(r.note_id),
            r.stage.as_str(),
            r.outcome.as_str(),
            r.reason,
            i64::from(r.attempts),
            r.fingerprint,
            r.first_ms,
            r.updated_ms
        ],
    )?;
    Ok(())
}

impl StateDb {
    /// The outcome rows of `note_id`, by stage.
    pub fn stage_outcomes(&self, note_id: NoteId) -> Result<Vec<StageOutcomeRow>> {
        outcomes_for(self.conn(), &[note_id])
    }

    /// The outcome rows of every id in `ids` (in `ids` order, then by stage).
    pub fn stage_outcomes_for(&self, ids: &[NoteId]) -> Result<Vec<StageOutcomeRow>> {
        outcomes_for(self.conn(), ids)
    }

    /// Inserts or replaces the row for `(r.note_id, r.stage)`; an existing row keeps its
    /// `first_ms`.
    pub fn upsert_stage_outcome(&mut self, r: &StageOutcomeRow) -> Result<()> {
        upsert(self.conn(), r)
    }

    /// Closes a note as one fact, in one transaction (plan tn-review-2026-11-28-remediation
    /// WP-R7, A7): ticks (`x`) every row of `rows` that is still open and, when `skip` names the
    /// note's id, records a `skipped` outcome with `reason` and an empty fingerprint for every
    /// stage ([`Stage::ALL`]). A failure part-way writes nothing. Returns how many rows were
    /// ticked; raises the `tracker_items` change signal when any was.
    pub fn close_tracker_note(
        &mut self,
        rows: &[crate::TrackerItem],
        skip: Option<NoteId>,
        reason: &str,
        now_ms: i64,
    ) -> Result<u32> {
        let tx = self.conn().unchecked_transaction()?;
        let mut ticked = 0u32;
        for r in rows {
            let n = tx.execute(
                "UPDATE tracker_items SET status = 'x'
                 WHERE source_kind = ?1 AND source_key = ?2 AND item_id = ?3 AND status IS NULL",
                params![r.source_kind, r.source_key, r.item_id],
            )?;
            ticked += u32::from(n > 0);
        }
        if let Some(note_id) = skip {
            for stage in Stage::ALL {
                upsert(
                    &tx,
                    &StageOutcomeRow {
                        note_id,
                        stage,
                        outcome: OutcomeKind::Skipped,
                        reason: reason.to_owned(),
                        attempts: 0,
                        fingerprint: String::new(),
                        first_ms: now_ms,
                        updated_ms: now_ms,
                    },
                )?;
            }
        }
        tx.commit()?;
        if ticked > 0 {
            self.changed("tracker_items");
        }
        Ok(ticked)
    }

    /// Deletes `note_id`'s row for `stage`, or every row of the note when `stage` is `None`;
    /// returns how many went.
    pub fn clear_stage_outcomes(&mut self, note_id: NoteId, stage: Option<Stage>) -> Result<usize> {
        Ok(self.conn().execute(
            "DELETE FROM stage_outcomes WHERE note_id = ?1 AND (?2 IS NULL OR stage = ?2)",
            params![to_i64(note_id), stage.map(Stage::as_str)],
        )?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{IntakeRead, QueueConfig, StateReader};

    fn row(note_id: NoteId, stage: &str, outcome: &str, at: i64) -> StageOutcomeRow {
        StageOutcomeRow {
            note_id,
            stage: Stage::parse(stage).unwrap(),
            outcome: OutcomeKind::parse(outcome).unwrap(),
            reason: "r".into(),
            attempts: 1,
            fingerprint: "v1:0".into(),
            first_ms: at,
            updated_ms: at,
        }
    }

    #[test]
    fn upsert_read_clear_and_retirement_drops_rows() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = StateDb::open(&dir.path().join("state.db"), 1, QueueConfig::default()).unwrap();
        let a = s.note_id_bind("a.md").unwrap();
        let b = s.note_id_bind("b.md").unwrap();
        s.upsert_stage_outcome(&row(a, "enrich", "skipped", 5))
            .unwrap();
        let mut again = row(a, "enrich", "failed", 9);
        again.attempts = 2;
        s.upsert_stage_outcome(&again).unwrap();
        s.upsert_stage_outcome(&row(a, "localize", "failed", 6))
            .unwrap();
        s.upsert_stage_outcome(&row(b, "index", "failed", 7))
            .unwrap();
        let got = s.stage_outcomes(a).unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(
            (
                got[0].outcome.as_str(),
                got[0].attempts,
                got[0].first_ms,
                got[0].updated_ms
            ),
            ("failed", 2, 5, 9),
            "first_ms survives an upsert"
        );
        assert_eq!(s.stage_outcomes_for(&[b, a]).unwrap().len(), 3);
        assert_eq!(s.clear_stage_outcomes(a, Some(Stage::Localize)).unwrap(), 1);
        assert_eq!(s.stage_outcomes(a).unwrap().len(), 1);
        // Retirement (delete, and replace) drops the note's rows in the same transaction.
        s.note_id_retire("a.md", None, 10).unwrap();
        assert!(s.stage_outcomes(a).unwrap().is_empty());
        s.note_id_retire("b.md", None, 11).unwrap();
        assert!(s.stage_outcomes(b).unwrap().is_empty());
        // A stale binding retired by a move loses its rows too.
        let c = s.note_id_bind("c.md").unwrap();
        s.upsert_stage_outcome(&row(c, "enrich", "failed", 12))
            .unwrap();
        s.note_id_bind("d.md").unwrap();
        s.note_id_move("d.md", "c.md", 13).unwrap();
        assert!(s.stage_outcomes(c).unwrap().is_empty());
    }

    /// `unfinished` (plan intake-stage-jobs WP-2) is stored and read back as written, with its
    /// attempts, through both the daemon handle and the read-only reader; a reset clears it.
    #[test]
    fn unfinished_rows_carry_attempts_and_reset_clears_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let mut s = StateDb::open(&path, 1, QueueConfig::default()).unwrap();
        let a = s.note_id_bind("a.md").unwrap();
        let mut r = row(a, "enrich", "unfinished", 5);
        r.attempts = 2;
        s.upsert_stage_outcome(&r).unwrap();
        s.upsert_stage_outcome(&row(a, "localize", "failed", 6))
            .unwrap();
        let got = StateReader::open(&path)
            .unwrap()
            .stage_outcomes_for(&[a])
            .unwrap();
        let un = got.iter().find(|g| g.stage == Stage::Enrich).unwrap();
        assert_eq!((un.outcome.as_str(), un.attempts), ("unfinished", 2));
        assert_eq!(s.clear_stage_outcomes(a, None).unwrap(), 2);
        assert!(s.stage_outcomes(a).unwrap().is_empty());
    }

    fn tracker_row(id: &str) -> crate::TrackerItem {
        crate::TrackerItem {
            source_kind: "blog".into(),
            source_key: "feed".into(),
            item_id: id.into(),
            title: "T".into(),
            url: format!("https://x.example/{id}"),
            first_seen_ms: 1,
            day: "2026-11-28".into(),
            outcome: cv_protocol::TrackerOutcome::Note,
            score: None,
            full_body: None,
            note_path: Some("a.md".into()),
            source_name: None,
            duration_s: None,
            word_count: None,
            access: Some("paid".into()),
            complete: None,
            full_word_count: None,
        }
    }

    /// Plan tn-review-2026-11-28-remediation WP-R7 (A7): a tier closure ticks the open rows and
    /// records every stage skipped in one transaction; a failure part-way (here the eighth stage
    /// row is refused) writes nothing, neither a tick nor a stage row.
    #[test]
    fn tier_closure_is_all_or_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = StateDb::open(&dir.path().join("state.db"), 1, QueueConfig::default()).unwrap();
        let a = s.note_id_bind("a.md").unwrap();
        let rows = [tracker_row("p1"), tracker_row("p2")];
        for r in &rows {
            s.insert_tracker_item(r).unwrap();
        }
        s.set_tracker_item_status("blog", "feed", "p2", Some('x'))
            .unwrap();
        let refused = Stage::ALL[7].as_str();
        s.conn()
            .execute_batch(&format!(
                "CREATE TRIGGER refuse BEFORE INSERT ON stage_outcomes WHEN NEW.stage = '{refused}'
                 BEGIN SELECT RAISE(ABORT, 'refused'); END;"
            ))
            .unwrap();
        assert!(
            s.close_tracker_note(&rows, Some(a), "not purchased", 5)
                .is_err()
        );
        assert!(s.stage_outcomes(a).unwrap().is_empty(), "no stage row");
        assert_eq!(
            s.tracker_item_status("blog", "feed", "p1").unwrap(),
            Some(None),
            "no tick"
        );
        s.conn().execute_batch("DROP TRIGGER refuse;").unwrap();
        assert_eq!(
            s.close_tracker_note(&rows, Some(a), "not purchased", 6)
                .unwrap(),
            1,
            "only the open row is ticked"
        );
        let got = s.stage_outcomes(a).unwrap();
        assert_eq!(got.len(), Stage::ALL.len());
        assert!(got.iter().all(|r| r.outcome == OutcomeKind::Skipped
            && r.reason == "not purchased"
            && r.fingerprint.is_empty()));
    }

    /// Plan tn-review-2026-11-28-remediation WP-R7 (A13): a retry whose enqueue fails (here the
    /// job insert is refused) leaves the note's outcome rows in place; one that succeeds clears
    /// them with the enqueue.
    #[test]
    fn a_retry_whose_enqueue_fails_keeps_the_outcome_rows() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = StateDb::open(&dir.path().join("state.db"), 1, QueueConfig::default()).unwrap();
        let a = s.note_id_bind("a.md").unwrap();
        s.upsert_stage_outcome(&row(a, "enrich", "failed", 5))
            .unwrap();
        s.upsert_stage_outcome(&row(a, "localize", "skipped", 5))
            .unwrap();
        let job = || crate::NewJob {
            job_type: "clip-auto-file".into(),
            lane: cv_protocol::Lane::User,
            dedupe_key: None,
            params: serde_json::json!({}),
            resource_keys: vec![],
            service: None,
        };
        s.conn()
            .execute_batch(
                "CREATE TRIGGER refuse BEFORE INSERT ON jobs
                 BEGIN SELECT RAISE(ABORT, 'refused'); END;",
            )
            .unwrap();
        assert!(s.enqueue_clearing_outcomes(job(), Some(a), 6).is_err());
        assert_eq!(s.stage_outcomes(a).unwrap().len(), 2, "rows in place");
        s.conn().execute_batch("DROP TRIGGER refuse;").unwrap();
        let (out, cleared) = s.enqueue_clearing_outcomes(job(), Some(a), 7).unwrap();
        assert!(matches!(out, crate::EnqueueOutcome::Enqueued(_)));
        assert_eq!(cleared, 2);
        assert!(s.stage_outcomes(a).unwrap().is_empty());
    }

    #[test]
    fn reader_on_a_v21_database_sees_no_rows() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("state.db");
        {
            let c = Connection::open(&p).unwrap();
            c.execute_batch(crate::migrate::BASELINE).unwrap();
            for m in &crate::migrate::MIGRATIONS[..4] {
                c.execute_batch(m).unwrap();
            }
            c.pragma_update(None, "user_version", 21).unwrap();
        }
        let r = StateReader::open(&p).unwrap();
        assert!(r.stage_outcomes_for(&[NoteId(1)]).unwrap().is_empty());
        assert!(r.learned_hosts().unwrap().is_empty());
        assert!(r.live_note_id("a.md").unwrap().is_none());
    }
}
