//! The stage model's guard (plan `intake-stage-jobs` WP-2): the production [`StageGuard`]. A
//! fresh seam job runs only when its stage is admissible for its note now
//! ([`cv_ingest::stage::admissible`] over [`crate::note_facts`]); a done, skipped, exhausted or
//! stuck stage, a stage whose hard prerequisites are not settled, an Index that other progressing
//! stages still precede, or a note that is gone or no longer an intake note settles the job
//! without running. The guard fails open: when the facts cannot be read, the job runs (its steps
//! judge the note themselves).
//!
//! Index's "can make progress now" fact: a stage whose stage action resolves to a breaker key
//! whose breaker is not closed is held; the other stages progress when the model admits them
//! (per-note serialization means no other seam job of the note runs while this one is claimed).

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use cv_actions::ConfigSet;
use cv_ingest::stage::Stage;
use cv_protocol::ActionContext;
use cv_search::IndexedHashes;
use cv_state::StateDb;

use super::StageGuard;
use crate::note_facts::{
    FactSource, JobNote, active_path_note, admissible_now, locate_job_note, note_view,
};
use crate::sync::lock;

/// The stage model's guard over the daemon's `StateDb`, vault, index and search database.
pub struct ModelGuard {
    state: Arc<Mutex<StateDb>>,
    vault: PathBuf,
    index_db: PathBuf,
    search_db: PathBuf,
}

impl ModelGuard {
    /// A guard reading `state`, the vault at `vault`, the index at `index_db` and the search
    /// database at `search_db`.
    #[must_use]
    pub fn new(
        state: Arc<Mutex<StateDb>>,
        vault: PathBuf,
        index_db: PathBuf,
        search_db: PathBuf,
    ) -> Self {
        Self {
            state,
            vault,
            index_db,
            search_db,
        }
    }

    fn judge(&self, stage: Stage, path: &str, config: &ConfigSet) -> anyhow::Result<bool> {
        let reader = cv_index::Reader::open_current(&self.index_db)?;
        let indexed = if stage == Stage::Index {
            Some(IndexedHashes::open_read_only(&self.search_db)?)
        } else {
            None
        };
        let source = FactSource::new(reader, indexed);
        let db = lock(&self.state);
        let Some(view) = note_view(&source.env(&self.vault, config, Some(&*db)), path)? else {
            return Ok(false);
        };
        let states = view.states(crate::note_facts::attempt_cap(config));
        Ok(admissible_now(&states, config, &db, &[])?.contains(&stage))
    }
}

impl StageGuard for ModelGuard {
    fn runnable(&self, stage: Stage, context: &ActionContext, config: &ConfigSet) -> bool {
        // The note's current path; a failed id lookup falls back to the path at enqueue.
        let located = locate_job_note(&lock(&self.state), context).unwrap_or_else(|e| {
            tracing::warn!(error = %e, "stage guard: locating the note failed");
            active_path_note(context)
        });
        let path = match located {
            JobNote::At(p) => p,
            JobNote::Gone => return false,
            JobNote::Unnamed => return true,
        };
        match self.judge(stage, &path, config) {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(error = %e, stage = stage.as_str(), "stage guard: facts unreadable; the job runs");
                true
            }
        }
    }
}
