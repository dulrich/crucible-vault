//! Intake stage states (plan `intake-foundations` WP-1): the wire form of one note's
//! `cv_ingest::stage::stage_states`. The type only — no request carries it yet (the consumer is
//! plan `intake-stage-jobs`). Stage and kind names are the stage model's `as_str` strings, so this
//! crate does not depend on `cv-ingest`.

use serde::{Deserialize, Serialize};

use crate::NoteId;

/// One stage's state (`{"state": "done" | "pending" | "skipped" | "unfinished" | "failed" |
/// "stuck", …}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum StageStateWire {
    /// Stage-specific evidence says the stage is done.
    Done,
    /// Not done and nothing explains why: the stage should run.
    Pending,
    /// The stage does not apply to the note's current facts.
    Skipped { reason: String },
    /// A run happened and left work behind (an enrich miss, images left undescribed).
    Unfinished,
    /// Recorded failures.
    Failed { attempts: u32 },
    /// A failed or unfinished stage whose attempts reached the cap: only a retry resets it
    /// (plan `intake-stage-jobs` WP-7).
    Exhausted { attempts: u32 },
    /// Blocked behind a failed or stuck prerequisite.
    Stuck,
}

/// One stage of a note.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteStage {
    /// The stage name (`cv_ingest::stage::Stage::as_str`).
    pub stage: String,
    /// Its state.
    #[serde(flatten)]
    pub state: StageStateWire,
}

/// A note's stage states, in stage order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoteStageStates {
    /// The note's durable id, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<NoteId>,
    /// Intake kind (`blog` | `mail` | `youtube` | `clip`).
    pub kind: String,
    /// Every stage the kind requires.
    pub stages: Vec<NoteStage>,
}

/// What an unsettled stage's job is doing now (`{"now": "running" | "queued" |
/// "waiting_service" | "waiting_key" | "idle", …}`; plan `intake-stage-jobs` WP-7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "now", rename_all = "snake_case")]
pub enum StageNow {
    /// Its stage job is running.
    Running,
    /// Its stage job is queued and claimable (a free half-open probe included).
    Queued,
    /// Its queued stage job waits on `service`: the breaker gates its claim, or it is
    /// service-deferred and the timer has not elapsed.
    WaitingService { service: String },
    /// Its queued stage job waits on a resource key held by a running `blocker` action.
    WaitingKey { blocker: String },
    /// No stage job is queued or running.
    Idle,
}

/// One unsettled stage's activity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageActivity {
    /// The stage name.
    pub stage: String,
    /// What it is doing.
    #[serde(flatten)]
    pub now: StageNow,
}

/// `note_stages` params.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteStagesParams {
    /// The intake note's vault path.
    pub path: String,
}

/// `note_stages` result: the note's stage states plus, per unsettled stage, its activity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteStagesResult {
    /// The model's stage states.
    pub states: NoteStageStates,
    /// One entry per unsettled stage, in stage order (empty for a finished note).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub activity: Vec<StageActivity>,
}

/// The `cv status` intake line (aggregates only): intake notes in the window, counted once per
/// condition they have.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntakeStatus {
    /// The window, in days.
    pub window_days: u32,
    /// Notes with a pending, unfinished or stuck stage that is not waiting for a service.
    #[serde(default)]
    pub pending: u64,
    /// Notes with a stage waiting for a service, by service.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub waiting: std::collections::BTreeMap<String, u64>,
    /// Notes with a failed stage (below the cap).
    #[serde(default)]
    pub failed: u64,
    /// Notes with an exhausted stage.
    #[serde(default)]
    pub exhausted: u64,
    /// How old the counts are, in seconds (they are cached briefly).
    #[serde(default)]
    pub age_secs: u64,
}
