//! The step side of the stage seam (plan intake-stage-jobs WP-1; moved out of `steps/mod.rs` by
//! plan tn-review-2026-11-28-remediation WP-R6, A5): the admission result, the runner's admission
//! trait, and the one breaker key of a stage action. Each step's own key is its module's
//! [`super::StepModule::service_key`] (A6), collected by [`super::service_key`].

use std::sync::Mutex;

use cv_actions::{Action, ConfigSet};
use serde_json::{Map, Value};

/// Result of a stage admission ([`StageAdmitter::admit_stage`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Admission {
    /// A new stage job was queued (its id).
    Inserted(String),
    /// A queued or running job of that action already holds the note (its id).
    Duplicate(String),
}

/// The runner's one enqueue origin for stage actions (plan intake-stage-jobs WP-1), beside
/// [`super::ChildSpawner`]: a chain-free background job of a `stage`-marked action on one note,
/// deduped on `{action}::{note id}`, tagged at enqueue with its breaker key and keyed by the note
/// id. Refuses an action without a stage marker and a note with no bound id (the caller retries
/// after binding).
pub trait StageAdmitter {
    /// Admits `action_id` for the note at `note_path`.
    /// `params` are the run params (defaults applied, required ones checked, as a child run's);
    /// they never enter the dedupe key, so a second admission with other params is a duplicate.
    fn admit_stage(
        &self,
        action_id: &str,
        note_path: &str,
        params: Map<String, Value>,
    ) -> Result<Admission, String>;

    /// The runner's convergence-sweep budget (plan intake-stage-jobs WP-5); `None` outside a
    /// runner (no budget: every admission is unbudgeted).
    fn budget(&self) -> Option<&Mutex<super::intake_converge::SweepBudget>> {
        None
    }

    /// Whether the runner is a replica's: no stage is admitted, and none is asked for.
    fn replica(&self) -> bool {
        false
    }
}

/// Outside a runner: no admission.
#[cfg(test)]
pub(crate) struct NoAdmitter;

#[cfg(test)]
impl StageAdmitter for NoAdmitter {
    fn admit_stage(&self, _: &str, _: &str, _: Map<String, Value>) -> Result<Admission, String> {
        Err("stage admission is not available here".into())
    }
}

/// A step's breaker key ([`super::StepModule::service_key`]): `Ok(None)` calls no breaker-gated
/// service; `Err` calls one whose key is not static under one config snapshot.
pub(crate) type ServiceKey = Result<Option<String>, String>;

/// The declaration of a step module that calls no breaker-gated service.
pub(crate) fn no_service() -> ServiceKey {
    Ok(None)
}

/// The declaration of a step module whose service key is not static (such a step cannot be a
/// stage body).
pub(crate) fn no_static_service(kind: cv_actions::StepKind) -> ServiceKey {
    Err(format!("{} has no static breaker key", kind.as_str()))
}

/// The one breaker key of a stage action: every step's [`super::service_key`] (`None` =
/// untagged). More than one distinct key is a config error (the action is disarmed with this
/// message).
pub fn action_service_key(action: &Action, config: &ConfigSet) -> Result<Option<String>, String> {
    let mut keys = std::collections::BTreeSet::new();
    for (n, step) in action.steps.iter().enumerate() {
        if let Some(k) = super::service_key(step, config).map_err(|e| {
            format!(
                "stage action step {} ({}): {e}",
                n + 1,
                step.kind().as_str()
            )
        })? {
            keys.insert(k);
        }
    }
    if keys.len() > 1 {
        let list: Vec<&str> = keys.iter().map(String::as_str).collect();
        return Err(format!(
            "stage action resolves to more than one service key ({}); a stage job holds one service",
            list.join(", ")
        ));
    }
    Ok(keys.pop_first())
}
