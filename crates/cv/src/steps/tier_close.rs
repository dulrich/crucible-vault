//! Publication-tier closure (plan `intake-stage-jobs` WP-6): an item whose known access is above
//! the tier its publication's record holds (`tier`, default `free`) is closed as not purchased.
//! The rule is [`cv_ingest::access::above_tier`]; this module is the one place that applies it,
//! for the trackers at capture ([`close_or_admit`]) and the reconcile's close phase
//! ([`close_phase`]). Nothing here fetches.
//!
//! **A note closes** only when every tracker row pointing at it that has a known access (`free`,
//! `paid`, `founding`) is above its publication's tier; one in-tier row keeps it open, and a note
//! with no known access is never closed. A row's publication is its source's record (a blog row's
//! feed, a mail row's record name); a row of no known record never counts as above. A mail item
//! records the access of the blog row it matched through the publication-scoped match keys
//! (`supersede::resolve`), and shares that row's note, so it closes with it; an unmatched mail of
//! the same publication has no access and stays open.
//!
//! **A closure** ticks every open row of the note and records, for every stage, a `skipped`
//! outcome with the reason [`NOT_PURCHASED`]. The stage model honours that row whatever its
//! fingerprint, so a later content change never reopens the note; nothing unticks a row or clears
//! the outcome except an explicit `cv intake retry`. A plain tick (by the user or by completeness)
//! writes no such outcome, so the two never read alike. A tier raised later changes only the
//! decisions taken afterwards: nothing here reopens a row. A `line` row (no note) above the tier
//! is ticked alone.

use cv_actions::SourcesConfig;
use cv_actions::sources::Tier;
use cv_ingest::access::{Access, stored_above_tier};
use cv_ingest::stage::{NOT_PURCHASED, OutcomeKind, Stage};
use cv_protocol::TrackerOutcome;
use cv_state::{IntakeRead, StageOutcomeRow, StateDb, TrackerItem};
use serde::Serialize;

use super::{StepCtx, StepError};

/// The entitlement a tier holds, as the access it covers.
fn held(t: Tier) -> Access {
    match t {
        Tier::Free => Access::Free,
        Tier::Paid => Access::Paid,
        Tier::Founding => Access::Founding,
    }
}

/// The tier of `row`'s publication record (`None`: no known record).
fn row_tier(sources: &SourcesConfig, row: &TrackerItem) -> Option<Access> {
    let p = match row.source_kind.as_str() {
        "blog" => sources.by_feed(&row.source_key),
        "mail" => sources
            .publications()
            .iter()
            .find(|p| p.name == row.source_key),
        _ => None,
    }?;
    Some(held(p.tier()))
}

/// Whether `row`'s access is known (`free`, `paid` or `founding`).
fn known(row: &TrackerItem) -> bool {
    row.access
        .as_deref()
        .and_then(Access::parse)
        .is_some_and(|a| a != Access::Unknown)
}

/// Whether `row` is above its publication's tier.
fn above(sources: &SourcesConfig, row: &TrackerItem) -> bool {
    row_tier(sources, row).is_some_and(|h| stored_above_tier(row.access.as_deref(), h))
}

/// Whether a note whose rows are `rows` closes: at least one row has a known access and every
/// such row is above its tier.
fn note_closes(sources: &SourcesConfig, rows: &[TrackerItem]) -> bool {
    let mut any = false;
    for r in rows.iter().filter(|r| known(r)) {
        if !above(sources, r) {
            return false;
        }
        any = true;
    }
    any
}

fn is_open(db: &StateDb, r: &TrackerItem) -> Result<bool, StepError> {
    Ok(matches!(
        db.tracker_item_status(&r.source_kind, &r.source_key, &r.item_id)?,
        Some(None)
    ))
}

/// What one closure did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Closed {
    /// Open rows ticked (or, dry, that would be).
    pub(crate) rows: u32,
    /// Notes closed (their stages recorded skipped, not purchased).
    pub(crate) notes: u32,
}

/// Records the not-purchased skip of every stage for note `note_id`.
fn record_skips(db: &mut StateDb, note_id: i64) -> Result<(), StepError> {
    let now = crate::now_ms();
    for stage in Stage::ALL {
        db.upsert_stage_outcome(&StageOutcomeRow {
            note_id,
            stage: stage.as_str().to_owned(),
            outcome: OutcomeKind::Skipped.as_str().to_owned(),
            reason: NOT_PURCHASED.to_owned(),
            attempts: 0,
            fingerprint: String::new(),
            first_ms: now,
            updated_ms: now,
        })?;
    }
    Ok(())
}

/// Closes the note at `path` when its rows close it (module doc); `dry` writes nothing.
pub(crate) fn close_note(ctx: &StepCtx<'_>, path: &str, dry: bool) -> Result<Closed, StepError> {
    let rows = ctx.state().tracker_items_for_note(path)?;
    if !note_closes(ctx.config.sources(), &rows) {
        return Ok(Closed::default());
    }
    if !dry
        && let Some(w) = &ctx.writer
        && let Err(e) = w.bind_note(path)
    {
        tracing::info!(path, error = %e, "tier close: note not bound");
    }
    let mut db = ctx.state();
    let mut out = Closed { rows: 0, notes: 1 };
    for r in &rows {
        if is_open(&db, r)? {
            out.rows += 1;
            if !dry {
                db.set_tracker_item_status(&r.source_kind, &r.source_key, &r.item_id, Some('x'))?;
            }
        }
    }
    if !dry {
        match IntakeRead::live_note_id(&*db, path)? {
            Some(id) => record_skips(&mut db, id)?,
            None => tracing::info!(path, "tier close: note has no id; stages not recorded"),
        }
    }
    Ok(out)
}

/// Closes the row `(kind, key, item)` (and its note, [`close_note`]) when it is above its tier.
/// A row with no note is ticked alone.
pub(crate) fn close_row(
    ctx: &StepCtx<'_>,
    kind: &str,
    key: &str,
    item: &str,
    dry: bool,
) -> Result<Closed, StepError> {
    let Some(row) = ctx.state().tracker_item(kind, key, item)? else {
        return Ok(Closed::default());
    };
    if !above(ctx.config.sources(), &row) {
        return Ok(Closed::default());
    }
    match row.note_path.as_deref().filter(|p| !p.trim().is_empty()) {
        Some(p) => close_note(ctx, p, dry),
        None => {
            let mut db = ctx.state();
            if row.outcome != TrackerOutcome::Line || !is_open(&db, &row)? {
                return Ok(Closed::default());
            }
            if !dry {
                db.set_tracker_item_status(kind, key, item, Some('x'))?;
            }
            Ok(Closed { rows: 1, notes: 0 })
        }
    }
}

/// The trackers' capture hook, called after the row is recorded: closes the row when it is above
/// its tier; otherwise, when `admit` names the note, admits its stages
/// ([`super::intake_admit::admit_or_log`]). A closed note is never admitted. Never fatal.
pub(crate) fn close_or_admit(
    ctx: &StepCtx<'_>,
    kind: &str,
    key: &str,
    item: &str,
    admit: Option<&str>,
) {
    let closed = match close_row(ctx, kind, key, item, false) {
        Ok(c) => c.notes > 0,
        Err(e) => {
            tracing::warn!(kind, key, item, error = %e, "tier close failed");
            false
        }
    };
    if !closed && let Some(p) = admit {
        super::intake_admit::admit_or_log(ctx, p);
    }
}

/// The close phase's aggregate vars.
#[derive(Debug, Default, Clone, Copy, Serialize)]
pub(crate) struct Counts {
    /// Open rows closed as not purchased (dry: that would be).
    pub(crate) tier_closed_rows: u32,
    /// Notes closed as not purchased (dry: that would be).
    pub(crate) tier_closed_notes: u32,
    /// Open rows above their tier kept open by an in-tier row of the same note.
    pub(crate) tier_kept_open: u32,
}

/// The reconcile's close phase: every already-known **open** blog or mail row above its
/// publication's tier is closed by [`close_row`]; `dry` counts and writes nothing. Fetches
/// nothing.
pub(crate) fn close_phase(ctx: &StepCtx<'_>, dry: bool, v: &mut Counts) -> Result<(), StepError> {
    let mut rows = ctx.state().tracker_open_rows("blog")?;
    rows.extend(ctx.state().tracker_open_rows("mail")?);
    let mut notes_seen = std::collections::BTreeSet::new();
    for row in rows {
        if !above(ctx.config.sources(), &row) {
            continue;
        }
        if let Some(p) = row.note_path.as_deref()
            && !notes_seen.insert(p.to_owned())
        {
            continue;
        }
        let c = close_row(ctx, &row.source_kind, &row.source_key, &row.item_id, dry)?;
        if c == Closed::default() {
            v.tier_kept_open += 1;
        }
        v.tier_closed_rows += c.rows;
        v.tier_closed_notes += c.notes;
    }
    Ok(())
}
