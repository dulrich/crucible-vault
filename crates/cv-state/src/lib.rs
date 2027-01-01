//! `state.db`: versioned migrations, the durable job queue and the service-health breaker
//! (plan `v0-core-daemon` WP-2).
//!
//! Pure and synchronous: no async runtime. Every time-dependent API takes `now_ms`.

mod claim;
mod dup_labels;
mod error;
pub mod health;
mod id;
mod image_descriptions;
mod intake_read;
mod job;
mod learned_hosts;
pub mod link_records;
mod mail_boilerplate;
pub mod migrate;
mod note_ids;
mod query;
mod removal_labels;
mod runner_state;
mod stage_outcomes;
mod store;
mod telemetry;
mod tracker;
mod trash;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_store;

pub use claim::{Activity, JobActivity};
pub use dup_labels::DupLabel;
pub use error::{Result, StateError};
pub use health::{ServiceFailureKind, ServiceHealth};
pub use id::new_job_id;
pub use image_descriptions::ImageDescription;
pub use intake_read::IntakeRead;
pub use job::{EnqueueOutcome, FailureReason, Job, JobResult, JobStatus, NewJob, namespaced_key};
pub use learned_hosts::LearnedHost;
pub use link_records::{LinkRecord, LinkRecordInput, MergeFlags, UpsertOutcome};
pub use note_ids::NOTE_ID_RETENTION_MS;
pub use query::{ListQuery, StatusCount};
pub use removal_labels::{DeliveredLabel, PublicationLabels, RemovalLabel, WaitingLabel};
pub use runner_state::StepCheckpoint;
pub use stage_outcomes::StageOutcomeRow;
pub use store::{
    BreakerFailure, ChangeHook, DEFAULT_RETENTION_MS, DEFAULT_STALE_LEASE_MS, DoneCredit,
    QueueConfig, RequeueBreakdown, RetryOutcome, StateDb, StateReader,
};
pub use telemetry::{
    AttemptTime, BucketSplit, JobTelemetry, Pcts, PoolView, StepTime, TypeStats, WaitCause,
    WaitEvent, job_stats, nearest_rank, split_buckets, wait_durations,
};
pub use tracker::{
    BACKFILL_MARK, IntakeQuery, Rekey, TrackerEvidence, TrackerItem, TrackerPromotion,
};
pub use trash::{NewTrashEntry, TrashEntry};
