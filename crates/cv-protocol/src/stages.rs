//! The intake stage vocabulary (plan `tn-review-2026-11-28-remediation` WP-R1, B1/B7): the stage,
//! intake kind, outcome kind, stage state and publication tier types, owned here because every
//! consumer (`cv-ingest`, `cv-actions`, `cv-state`, `cv`, the editor) already depends on this
//! leaf. `cv_ingest::stage` re-exports them and keeps the model's logic (evidence, precedence,
//! admission). Every name serialises as the stored string (`as_str`), so `actions.toml`,
//! `sources.toml` and `state.db` rows read unchanged. Also the `note_stages`, `intake_retry`
//! and `intake_list` wire types.

use serde::{Deserialize, Serialize};

use crate::{JobState, NoteId, TrackerOutcome};

/// An intake note's type (the `cv` binary's `intake_kind` classifier: `post-id` → blog,
/// `message-id` → mail, a YouTube `source` → youtube, anything else → clip).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IntakeKind {
    Blog,
    Mail,
    Youtube,
    Clip,
}

impl IntakeKind {
    /// Every kind, in report order.
    pub const ALL: [IntakeKind; 4] = [Self::Blog, Self::Mail, Self::Youtube, Self::Clip];

    /// The kind's name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Blog => "blog",
            Self::Mail => "mail",
            Self::Youtube => "youtube",
            Self::Clip => "clip",
        }
    }

    /// The stages this kind requires, in [`Stage::ALL`] order.
    #[must_use]
    pub fn required(self) -> &'static [Stage] {
        use Stage::{
            AutoFile, Enrich, Finalize, ImageDescribe, Index, Localize, TranscriptRefine,
            YtClipTidy, YtMetadata,
        };
        match self {
            Self::Blog | Self::Mail => &[Localize, ImageDescribe, Enrich, Finalize, Index],
            Self::Youtube => &[
                AutoFile,
                Localize,
                ImageDescribe,
                YtMetadata,
                YtClipTidy,
                TranscriptRefine,
                Enrich,
                Finalize,
                Index,
            ],
            // A plain web clip is not an enrich candidate; a link-only transcript clip
            // (`transcript-of`) is refined like a video, otherwise refine reads skipped.
            Self::Clip => &[
                AutoFile,
                Localize,
                ImageDescribe,
                TranscriptRefine,
                Finalize,
                Index,
            ],
        }
    }
}

/// One intake stage (the existing intake steps), in evaluation order: every prerequisite comes
/// before the stages that need it. Serialised as [`Stage::as_str`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    /// `auto_file`: dedup and file a fresh clip by kind.
    AutoFile,
    /// `localize`: download remote attachments to `_MD5` files.
    Localize,
    /// `image_describe`: describe localized images.
    ImageDescribe,
    /// `yt_metadata`: the linked `_yt_metadata` note (and the channel step).
    YtMetadata,
    /// `yt_clip_tidy`: strip the clipped thumbnail and description.
    YtClipTidy,
    /// `transcript_refine`: refine the `## Transcript` section.
    TranscriptRefine,
    /// `intake_enrich`: the structure + cleanup pass.
    Enrich,
    /// `intake_finalize`: link and tick the tracker rows.
    Finalize,
    /// `search_upsert`: the note's search source is current.
    Index,
}

impl Stage {
    /// Every stage, in evaluation (and report) order.
    pub const ALL: [Stage; 9] = [
        Self::AutoFile,
        Self::Localize,
        Self::ImageDescribe,
        Self::YtMetadata,
        Self::YtClipTidy,
        Self::TranscriptRefine,
        Self::Enrich,
        Self::Finalize,
        Self::Index,
    ];

    /// The stage's stored / wire name (its serde name).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AutoFile => "auto_file",
            Self::Localize => "localize",
            Self::ImageDescribe => "image_describe",
            Self::YtMetadata => "yt_metadata",
            Self::YtClipTidy => "yt_clip_tidy",
            Self::TranscriptRefine => "transcript_refine",
            Self::Enrich => "enrich",
            Self::Finalize => "finalize",
            Self::Index => "index",
        }
    }

    /// The stage named `s` ([`Self::as_str`]).
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|st| st.as_str() == s)
    }

    /// The id of the action that runs this stage as one job (plan `intake-stage-jobs`, the
    /// stage-to-job table): the stage's canonical admission target. Its action must carry this
    /// stage's marker (checked at config load); other actions may carry the marker too.
    #[must_use]
    pub fn action_id(self) -> &'static str {
        match self {
            Self::AutoFile => "stage-file",
            Self::Localize => "stage-localize",
            Self::ImageDescribe => "stage-describe",
            Self::YtMetadata => "stage-yt-metadata",
            Self::YtClipTidy => "stage-yt-tidy",
            Self::TranscriptRefine => "stage-refine",
            Self::Enrich => "stage-enrich",
            Self::Finalize => "stage-finalize",
            Self::Index => "stage-index",
        }
    }

    /// The **hard** prerequisites: stages that must be done or skipped before this one runs, and
    /// whose failure or exhaustion makes this one stuck (only those in the note kind's required
    /// set apply).
    #[must_use]
    pub fn prerequisites(self) -> &'static [Stage] {
        match self {
            Self::AutoFile | Self::YtMetadata | Self::Finalize | Self::Index => &[],
            // Enrichment of a clip runs on its final path (auto_file module doc, step 3).
            Self::Localize | Self::YtClipTidy => &[Self::AutoFile],
            Self::ImageDescribe => &[Self::Localize],
            Self::TranscriptRefine => &[Self::YtClipTidy],
            Self::Enrich => &[Self::TranscriptRefine],
        }
    }

    /// The **soft** prerequisites: they only order (see `cv_ingest::stage::admissible`); a
    /// failed one never makes this stage stuck. The search hash folds image descriptions and the
    /// enriched body.
    #[must_use]
    pub fn soft_prerequisites(self) -> &'static [Stage] {
        match self {
            Self::Index => &[Self::ImageDescribe, Self::Enrich],
            _ => &[],
        }
    }
}

impl std::fmt::Display for Stage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What a stage outcome row records (serialised as [`OutcomeKind::as_str`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutcomeKind {
    /// The stage judged itself not applicable to the facts fingerprinted with it.
    Skipped,
    /// The stage failed (`attempts` times).
    Failed,
    /// A run returned Ok but left work behind (`attempts` such runs).
    Unfinished,
}

impl OutcomeKind {
    /// The stored name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Skipped => "skipped",
            Self::Failed => "failed",
            Self::Unfinished => "unfinished",
        }
    }

    /// The kind named `s`; an unknown stored kind is `None` (ignored by the model).
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "skipped" => Some(Self::Skipped),
            "failed" => Some(Self::Failed),
            "unfinished" => Some(Self::Unfinished),
            _ => None,
        }
    }
}

/// One stage's state (`{"state": "done" | "pending" | "skipped" | "unfinished" | "failed" |
/// "exhausted" | "stuck", …}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum State {
    /// Stage-specific evidence says done.
    Done,
    /// Should run; nothing explains why it has not.
    Pending,
    /// Not applicable to the current facts.
    Skipped { reason: String },
    /// A run left work behind (below the attempt cap).
    Unfinished,
    /// Recorded failures (below the attempt cap).
    Failed { attempts: u32 },
    /// A failed or unfinished stage whose attempts reached the cap: only a reset (`cv intake
    /// retry`) retries it.
    Exhausted { attempts: u32 },
    /// Blocked behind a failed, exhausted or stuck hard prerequisite.
    Stuck,
}

impl State {
    /// Every state's name, in the order summaries list them.
    pub const NAMES: [&'static str; 7] = [
        "done",
        "pending",
        "skipped",
        "unfinished",
        "failed",
        "exhausted",
        "stuck",
    ];

    /// The state's name (`done` | `pending` | `skipped` | `unfinished` | `failed` | `exhausted`
    /// | `stuck`).
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Pending => "pending",
            Self::Skipped { .. } => "skipped",
            Self::Unfinished => "unfinished",
            Self::Failed { .. } => "failed",
            Self::Exhausted { .. } => "exhausted",
            Self::Stuck => "stuck",
        }
    }

    /// Done or skipped: nothing left to do.
    #[must_use]
    pub fn is_settled(&self) -> bool {
        matches!(self, Self::Done | Self::Skipped { .. })
    }

    /// Work a stage job may still do (pending, unfinished or failed below the cap).
    #[must_use]
    pub fn is_open(&self) -> bool {
        matches!(self, Self::Pending | Self::Unfinished | Self::Failed { .. })
    }
}

/// The short text `cv intake pending` and `cv intake list` print: the name, with the reason or the
/// attempt count in parentheses for `skipped`, `failed` and `exhausted`.
impl std::fmt::Display for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Skipped { reason } => write!(f, "skipped({reason})"),
            Self::Failed { attempts } => write!(f, "failed({attempts})"),
            Self::Exhausted { attempts } => write!(f, "exhausted({attempts})"),
            other => f.write_str(other.as_str()),
        }
    }
}

/// A publication's tier (`free`, `paid`, `founding`; default `free`): the entitlement the user
/// holds, ordered `Free < Paid < Founding`. The "above the tier" rule is
/// `cv_ingest::access::above_tier`.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    #[default]
    Free,
    Paid,
    Founding,
}

impl Tier {
    /// Every tier, in order.
    pub const ALL: [Tier; 3] = [Self::Free, Self::Paid, Self::Founding];

    /// The stored spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Free => "free",
            Self::Paid => "paid",
            Self::Founding => "founding",
        }
    }
}

/// One stage of a note.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteStage {
    /// The stage.
    pub stage: Stage,
    /// Its state.
    #[serde(flatten)]
    pub state: State,
}

/// A note's stage states, in stage order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoteStageStates {
    /// The note's durable id, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<NoteId>,
    /// Intake kind.
    pub kind: IntakeKind,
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
    /// The stage.
    pub stage: Stage,
    /// What it is doing.
    #[serde(flatten)]
    pub now: StageNow,
}

/// `note_stages` params.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteStagesParams {
    /// The intake note's durable id (plan tn-review-2026-11-28-remediation WP-R2: id-addressed).
    pub id: NoteId,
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

/// `intake_retry` params.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntakeRetryParams {
    /// The intake note's durable id (`cv intake retry <path>` binds the path first).
    pub id: NoteId,
}

/// `intake_retry` result (aggregates only, never note text).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntakeRetryResult {
    /// How many stage outcome rows were cleared.
    pub cleared: u64,
    /// The admitting job (`clip-auto-file` on the note).
    pub job_id: String,
    /// Its terminal (or, after the bounded wait, last) state.
    pub status: JobState,
    /// The failure text of a failed job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Stage jobs the admitting job inserted (0 unless it completed).
    #[serde(default)]
    pub admitted: u64,
}

/// `intake_list` params; `day` is `YYYY-MM-DD`, `outcome` `line|note|ignored|skipped`.
/// `limit` defaults to 50 (max 500).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntakeListParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub day: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<u32>,
    /// Leave the note ids out of the rows' stages (additive, plan multi-host-replica WP-7): set by
    /// a replica, whose ids differ from the hub's.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub omit_note_ids: bool,
}

/// One `tracker_items` row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IntakeItem {
    pub source_kind: String,
    pub source_key: String,
    pub item_id: String,
    pub title: String,
    pub url: String,
    pub first_seen_ms: i64,
    pub day: String,
    pub outcome: TrackerOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_body: Option<bool>,
    /// The captured note's vault path (additive, plan intake-stage-jobs WP-7).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note_path: Option<String>,
    /// The row's task status (`x` done, `-` cancelled; absent = open; additive, WP-7).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// A linked note's stage states (additive, WP-7; typed since protocol 2). `cv intake list`
    /// renders them as a summary, e.g. `4/7 enrich=failed(2)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stages: Option<NoteStageStates>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IntakeListResult {
    pub items: Vec<IntakeItem>,
}

#[cfg(test)]
mod state_text_tests {
    use super::State;

    #[test]
    fn display_adds_the_detail_and_names_list_every_state_in_order() {
        let all = [
            State::Done,
            State::Pending,
            State::Skipped {
                reason: "n/a".into(),
            },
            State::Unfinished,
            State::Failed { attempts: 2 },
            State::Exhausted { attempts: 3 },
            State::Stuck,
        ];
        let names: Vec<&str> = all.iter().map(State::as_str).collect();
        assert_eq!(names, State::NAMES);
        let shown: Vec<String> = all.iter().map(ToString::to_string).collect();
        assert_eq!(
            shown,
            [
                "done",
                "pending",
                "skipped(n/a)",
                "unfinished",
                "failed(2)",
                "exhausted(3)",
                "stuck"
            ]
        );
    }
}
