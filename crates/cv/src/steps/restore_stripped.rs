//! `cv intake restore-stripped` (plan `mail-strip-double-count` WP-2): the `only =
//! "restore-stripped"` run of `intake_reconcile`. It puts back the lines the old mail strip rule
//! took from the start and the end of mail notes. Started by hand on the hub; it writes notes only.
//!
//! - **Notes.** Every `via: email` note a `mail` row of a known sender links, once. The saved
//!   message is the one the note's `message-id` names, which must be the id of one of those rows;
//!   a note without the key uses the row only when exactly one mail row links it.
//! - **Lines.** The message is rendered as capture does it ([`raw_markdown`], then `clean_body`).
//!   A line is a candidate when the old rule strips it and today's does not
//!   ([`boilerplate::lost_to_old_mail_rule`]), decided with the learned set the next full
//!   reconcile will use: seeded in memory ([`bp::seed`]), never persisted. The pure half
//!   ([`cv_ingest::restore`]) lines the note up with the rendering and splices.
//! - **Deletes.** A line with a Delete label on the note, or in its publication, stays out, a
//!   Keep label or not. The publication is the note's `publication` and also the one its record
//!   has now: a note with a stale or missing value gets the record's at the next reconcile, and
//!   with it those labels.
//! - **Check.** Before the write the new text goes through the re-clean and the tiers of the next
//!   full reconcile, in memory. If one restored line would not survive, the note is skipped.
//! - **Stages.** The write reopens none that runs a model. No image comes back, so the localize
//!   and image stages see the same refs; the enrich stamp stays. The search index sees a changed
//!   note and indexes it, as after any edit.
//!
//! Vars, the same in a dry run: `rs_notes_restored`, `rs_lines_restored`, `rs_lines_deleted`,
//! `rs_lines_folded`, `rs_lines_no_text`, and the notes skipped: `rs_skip_no_message`,
//! `rs_skip_ambiguous`, `rs_skip_misaligned`, `rs_skip_strips_again`, `rs_skip_conflict`. A note
//! with nothing to restore is none of these. Errors and logs carry no path.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;

use cv_ingest::boilerplate::{self, LineSet, Recur};
use cv_ingest::mail;
use cv_ingest::restore::{LeftOut, Restored, compare_key, restore};
use cv_note::{FrontmatterDoc, JsValue};
use cv_protocol::RemovalVerdict;
use cv_state::TrackerItem;
use serde::Serialize;

use super::intake_enrich::{reattach, redescribe_mail};
use super::mail::{KIND, UNKNOWN, raw_markdown};
use super::reconcile_backfill::{image_dims, recleaned};
use super::reconcile_boilerplate::{self as bp, Sets, Source, Target};
use super::{StepCtx, StepError};

/// The outcome vars (module doc).
#[derive(Debug, Default, Serialize)]
pub(super) struct Counts {
    rs_notes_restored: usize,
    rs_lines_restored: usize,
    rs_lines_deleted: usize,
    rs_lines_folded: usize,
    rs_lines_no_text: usize,
    rs_skip_no_message: usize,
    rs_skip_ambiguous: usize,
    rs_skip_misaligned: usize,
    rs_skip_strips_again: usize,
    rs_skip_conflict: usize,
}

impl Counts {
    fn left(&mut self, l: LeftOut) {
        self.rs_lines_deleted += l.deleted;
        self.rs_lines_folded += l.folded;
        self.rs_lines_no_text += l.no_text;
    }
}

/// The [`compare_key`]s of every Delete label, by publication and by note.
#[derive(Default)]
struct Deletes {
    publication: HashMap<String, HashSet<String>>,
    note: HashMap<i64, HashSet<String>>,
}

impl Deletes {
    fn load(ctx: &StepCtx<'_>) -> Result<Self, StepError> {
        let mut out = Self::default();
        for l in ctx.state().removal_labels()? {
            if l.verdict != RemovalVerdict::Delete {
                continue;
            }
            let Some(key) = compare_key(&l.line) else {
                continue;
            };
            if let Some(id) = l.note_id {
                out.note.entry(id).or_default().insert(key.clone());
            }
            if !l.publication.trim().is_empty() {
                out.publication
                    .entry(l.publication)
                    .or_default()
                    .insert(key);
            }
        }
        Ok(out)
    }

    /// The keys that cover the note at `path`, whose record is `record` (module doc).
    fn covering(
        &self,
        ctx: &StepCtx<'_>,
        path: &str,
        publication: &str,
        record: &str,
    ) -> Result<HashSet<String>, StepError> {
        let current = ctx.config.sources().publications().iter();
        let current = current
            .filter(|p| p.name == record)
            .map(|p| p.publication());
        let mut out: HashSet<String> = [publication]
            .into_iter()
            .chain(current)
            .filter_map(|p| self.publication.get(p))
            .flatten()
            .cloned()
            .collect();
        if let Some(id) = ctx.state().note_id_at(path)?
            && let Ok(id) = i64::try_from(id.0)
        {
            out.extend(self.note.get(&id).into_iter().flatten().cloned());
        }
        Ok(out)
    }
}

/// What one run shares between its notes.
struct Pass {
    dry: bool,
    messages: HashMap<String, PathBuf>,
    sets: Sets,
    /// The notes the next full reconcile applies its tiers to.
    targets: Vec<Target>,
    deletes: Deletes,
}

/// Runs the restore; `dry` counts and writes nothing.
pub(super) fn run(ctx: &mut StepCtx<'_>, dry: bool) -> Result<Counts, StepError> {
    let mut c = Counts::default();
    match run_notes(ctx, dry, &mut c) {
        Ok(()) => Ok(c),
        // A vault error names the note's path, which must not reach the output.
        Err(StepError::Failed { reason, .. }) => Err(StepError::Failed {
            message: format!(
                "restore-stripped: a note or state.db could not be read or written; {} notes restored before it",
                if dry { 0 } else { c.rs_notes_restored }
            ),
            reason,
        }),
        Err(e) => Err(e),
    }
}

fn run_notes(ctx: &mut StepCtx<'_>, dry: bool, c: &mut Counts) -> Result<(), StepError> {
    let messages = bp::saved_messages(ctx);
    let mut sets = Sets::new(true);
    let targets = bp::seed(ctx, &mut sets, &messages, &mut bp::Counts::default())?;
    let deletes = Deletes::load(ctx)?;
    let mut p = Pass {
        dry,
        messages,
        sets,
        targets,
        deletes,
    };
    let mut notes: BTreeMap<String, Vec<TrackerItem>> = BTreeMap::new();
    for r in ctx.state().tracker_items_with_note()? {
        if r.source_kind == KIND
            && let Some(path) = r.note_path.clone()
        {
            notes.entry(path).or_default().push(r);
        }
    }
    for (path, rows) in notes {
        if rows.iter().any(|r| r.source_key != UNKNOWN) {
            note(ctx, &mut p, &path, &rows, c)?;
        }
    }
    Ok(())
}

/// The one row whose message the note holds; `None` when that is not clear.
fn row_of<'a>(rows: &'a [TrackerItem], message_id: Option<&str>) -> Option<&'a TrackerItem> {
    let mut named = rows
        .iter()
        .filter(|r| message_id.is_none_or(|id| r.item_id == id));
    match (named.next(), named.next()) {
        (Some(r), None) if r.source_key != UNKNOWN => Some(r),
        _ => None,
    }
}

/// Restores one note.
fn note(
    ctx: &mut StepCtx<'_>,
    p: &mut Pass,
    path: &str,
    rows: &[TrackerItem],
    c: &mut Counts,
) -> Result<(), StepError> {
    let Some((bytes, hash)) = ctx.read(path)? else {
        return Ok(());
    };
    let Ok(text) = String::from_utf8(bytes) else {
        return Ok(());
    };
    let doc = FrontmatterDoc::new(text.as_str());
    if !bp::is_email(&doc) {
        return Ok(());
    }
    let Some(row) = row_of(rows, doc.get_str_trimmed("message-id").as_deref()) else {
        c.rs_skip_ambiguous += 1;
        return Ok(());
    };
    let Some(post) = p
        .messages
        .get(&row.item_id)
        .and_then(|f| bp::read_message(f))
    else {
        c.rs_skip_no_message += 1;
        return Ok(());
    };
    let rendered = mail::clean_body(&raw_markdown(&post));
    let rendered: Vec<&str> = rendered.lines().collect();
    let key = &row.source_key;
    let publication = doc.get_str_trimmed("publication").unwrap_or_default();
    let labels = p.sets.labels(ctx, &publication)?.clone();
    let feed_posts = matches!(
        p.sets.recur(ctx, key, Source::Mail)?,
        Recur::Mail { feed_posts: true }
    );
    let set = p.sets.set(ctx, key)?;
    let lost = boilerplate::lost_to_old_mail_rule(&rendered, set, &labels, feed_posts);
    let deleted = p.deletes.covering(ctx, path, &publication, key)?;
    let body = doc.body();
    let (new_body, lines, left) = match restore(body, &rendered, &lost, &deleted) {
        Restored::Nothing(left) => {
            c.left(left);
            return Ok(());
        }
        Restored::Misaligned => {
            c.rs_skip_misaligned += 1;
            return Ok(());
        }
        Restored::Body { body, lines, left } => (body, lines, left),
    };
    c.left(left);
    let mut new = reattach(&text, body, &new_body);
    redescribe_mail(&mut new, body)?;
    if matches!(new.get("word-count"), Ok(Some(JsValue::Num(_)))) {
        let words = bp::plain_body(&new_body).split_whitespace().count();
        new.set("word-count", &JsValue::Num(words as f64))?;
    }
    let new = new.into_text();
    if !survives(ctx, p, path, &new, &lines)? {
        c.rs_skip_strips_again += 1;
        return Ok(());
    }
    if !p.dry {
        match ctx.write(path, new.into_bytes(), Some(hash)) {
            Ok(_) => {}
            Err(e) if e.is_conflict() => {
                c.rs_skip_conflict += 1;
                return Ok(());
            }
            Err(e) => return Err(e),
        }
    }
    c.rs_notes_restored += 1;
    c.rs_lines_restored += lines.len();
    Ok(())
}

/// Whether every one of the restored `lines` is still in the body after the next full reconcile's
/// re-clean and tiers ran over the note `text`.
fn survives(
    ctx: &StepCtx<'_>,
    p: &mut Pass,
    path: &str,
    text: &str,
    lines: &[String],
) -> Result<bool, StepError> {
    let publication = FrontmatterDoc::new(text)
        .get_str_trimmed("publication")
        .unwrap_or_default();
    let labels = p.sets.labels(ctx, &publication)?.clone();
    let dims = |t: &str| image_dims(ctx.vault_root, t);
    let mut now = recleaned(text, &dims).unwrap_or_else(|| text.to_owned());
    for t in p.targets.iter().filter(|t| t.path == path) {
        let recur = p.sets.recur(ctx, &t.key, t.source)?;
        let set = p.sets.set(ctx, &t.key)?;
        // An item learned from this note's body will be learned with the restored lines in it.
        let relearned = t.from_note.then(|| -> LineSet {
            let mut s = set.clone();
            boilerplate::learn(&mut s, &lines.join("\n"));
            s
        });
        let (changed, _) = bp::apply(&now, relearned.as_ref().unwrap_or(set), &labels, recur);
        now = changed.unwrap_or(now);
    }
    let tally = |lines: &mut dyn Iterator<Item = &str>| {
        let mut n: HashMap<String, usize> = HashMap::new();
        for k in lines.filter_map(compare_key) {
            *n.entry(k).or_default() += 1;
        }
        n
    };
    let after = tally(&mut bp::plain_body(FrontmatterDoc::new(now.as_str()).body()).lines());
    let want = tally(&mut lines.iter().map(String::as_str));
    Ok(want
        .iter()
        .all(|(k, n)| after.get(k).is_some_and(|a| a >= n)))
}
