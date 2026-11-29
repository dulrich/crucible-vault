//! [`IntakeRead`] (plan `intake-stage-jobs` WP-2): the read-only lookups the intake stage facts
//! need, over the daemon's [`StateDb`] and the daemon-free [`StateReader`] alike, so one facts
//! builder serves the `cv intake pending` report and the runner's stage guard. Nothing here
//! writes.
//!
//! A handle supplies only its connection; each lookup is a default method over the one free
//! function that owns its condition, so `StateDb` and `StateReader` cannot drift. The tables a
//! pre-upgrade `state.db` lacks (stage outcomes, learned hosts, note ids) read as empty inside
//! those functions (D39).

use crate::error::Result;
use crate::image_descriptions::{ImageDescription, descriptions_for};
use crate::learned_hosts::{LearnedHost, learned};
use crate::note_ids::note_id_at;
use crate::stage_outcomes::{StageOutcomeRow, outcomes_for};
use crate::store::{StateDb, StateReader};
use crate::tracker::{
    TrackerItem, items_for_item, items_for_note, items_for_url, items_url_containing, status_of,
};
use cv_protocol::NoteId;
use rusqlite::Connection;

/// Read-only intake lookups (see each method's [`StateDb`] namesake).
pub trait IntakeRead {
    /// The handle's connection (what every lookup reads through).
    fn intake_conn(&self) -> &Connection;

    /// Rows whose `note_path` is `path`, oldest first.
    fn tracker_items_for_note(&self, path: &str) -> Result<Vec<TrackerItem>> {
        items_for_note(self.intake_conn(), path)
    }
    /// Rows whose `url` is exactly `url`, oldest first.
    fn tracker_items_for_url(&self, url: &str) -> Result<Vec<TrackerItem>> {
        items_for_url(self.intake_conn(), url)
    }
    /// Rows whose `url` contains `needle` (empty needle: none), oldest first.
    fn tracker_items_url_containing(&self, needle: &str) -> Result<Vec<TrackerItem>> {
        items_url_containing(self.intake_conn(), needle)
    }
    /// Rows of `source_kind` whose `item_id` is `item_id`, oldest first.
    fn tracker_items_for_item(&self, source_kind: &str, item_id: &str) -> Result<Vec<TrackerItem>> {
        items_for_item(self.intake_conn(), source_kind, item_id)
    }
    /// One item's status (`Ok(None)`: no such row; `Some(None)`: open).
    fn tracker_item_status(
        &self,
        source_kind: &str,
        source_key: &str,
        item_id: &str,
    ) -> Result<Option<Option<char>>> {
        status_of(self.intake_conn(), source_kind, source_key, item_id)
    }
    /// Every learned publication host.
    fn learned_hosts(&self) -> Result<Vec<LearnedHost>> {
        learned(self.intake_conn())
    }
    /// Stored image descriptions among `md5s`.
    fn image_descriptions_for(&self, md5s: &[String]) -> Result<Vec<ImageDescription>> {
        descriptions_for(self.intake_conn(), md5s)
    }
    /// The stage outcome rows of `ids`.
    fn stage_outcomes_for(&self, ids: &[NoteId]) -> Result<Vec<StageOutcomeRow>> {
        outcomes_for(self.intake_conn(), ids)
    }
    /// The live note id at `path`.
    fn live_note_id(&self, path: &str) -> Result<Option<NoteId>> {
        note_id_at(self.intake_conn(), path)
    }
}

impl IntakeRead for StateDb {
    fn intake_conn(&self) -> &Connection {
        self.conn()
    }
}

impl IntakeRead for StateReader {
    fn intake_conn(&self) -> &Connection {
        &self.conn
    }
}
