//! The text of `cv tracker backfill` (plan tracker-backfill).

use anyhow::{Result, anyhow};
use cv_protocol::{JobState, TrackerBackfillResult};

use super::render::render_counts;
use super::wire::enum_str;

/// The counts of a completed backfill as `key=value` lines, a `failed` count above 0 included. A
/// job that did not complete is an error; one that may still complete says how to check it.
pub(super) fn render(r: TrackerBackfillResult) -> Result<String> {
    if r.status == JobState::Done {
        return Ok(render_counts(&r.counts));
    }
    let message = r.message.map(|m| format!(": {m}")).unwrap_or_default();
    let next = match r.status {
        JobState::Pending | JobState::Running | JobState::Deferred => format!(
            "; wait until `cv jobs show {}` reports it done, then do a dry run, not a second --apply",
            r.job_id
        ),
        JobState::Done | JobState::Failed | JobState::Cancelled => String::new(),
    };
    Err(anyhow!(
        "tracker backfill job {} {}{message}{next}",
        r.job_id,
        enum_str(r.status),
    ))
}
