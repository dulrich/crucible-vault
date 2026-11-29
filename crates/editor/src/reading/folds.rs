//! The Reading fold state: the note's removed-content fold groups and the callout flip set — the
//! fold walk and the fold toggle (split out of `mod.rs`, plan tn-review-2026-11-28-remediation
//! WP-R11). Moved as is; the behaviour is the one WP-R10 left.

use std::collections::HashSet;

use editor_model::render::RenderModel;
use editor_model::visible::VisRun;

use super::ReadingStore;
use crate::app::OpenDoc;

/// The fold groups of the note `text` (frontmatter removed first, as the daemon does). A note
/// without the fold marker skips the parse.
pub(super) fn fold_groups_of(text: &str) -> Vec<cv_ingest::enrich::FoldGroup> {
    if !text.contains(cv_ingest::enrich::FOLD_MARKER) {
        return Vec::new();
    }
    cv_ingest::enrich::fold_groups(editor_model::body::of(text))
}

/// WP-5: prunes `flipped` to the foldable callouts of `model`, then walks the visible runs under
/// it; returns the surviving flip set (the Doc's copy) and the runs.
pub(super) fn walk_folds(
    model: &RenderModel,
    flipped: &mut std::collections::BTreeSet<usize>,
) -> (std::collections::BTreeSet<usize>, Vec<VisRun>) {
    let foldable: HashSet<usize> = editor_model::visible::callout_folds(model)
        .into_iter()
        .filter_map(|(id, f)| f.map(|_| id))
        .collect();
    flipped.retain(|id| foldable.contains(id));
    let runs = editor_model::visible::visible_runs_with(model, flipped);
    (flipped.clone(), runs)
}

impl ReadingStore {
    /// Plan abstract-removal-confidence-deletion WP-5: flips the fold state of callout `id` of
    /// `od`'s current Doc and re-walks the runs. An id that is not a foldable callout of the
    /// shown Doc (out of range, plain, no Doc) is ignored — no state change.
    pub fn toggle_fold(&mut self, od: &mut OpenDoc, id: usize) {
        let Some(doc) = od.reading.doc.as_ref() else {
            return;
        };
        let foldable = editor_model::visible::callout_folds(&doc.model)
            .iter()
            .any(|&(i, f)| i == id && f.is_some());
        if !foldable {
            return;
        }
        if !od.reading.flipped.remove(&id) {
            od.reading.flipped.insert(id);
        }
        Self::rewalk(od);
    }

    /// WP-R10 (review D3): re-walks the shown Doc's runs under the current flip set — no file
    /// I/O, no re-lowering — and clears the selections only if the runs differ.
    fn rewalk(od: &mut OpenDoc) {
        let entry = &mut od.reading;
        let Some(doc) = entry.doc.as_mut() else {
            return;
        };
        let (flipped, runs) = walk_folds(&doc.model, &mut entry.flipped);
        let changed = doc.runs != runs;
        doc.flipped = flipped;
        doc.runs = runs;
        if changed {
            entry.clear_selections();
        }
    }
}
