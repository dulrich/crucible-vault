//! The runner side of the stage seam (plan intake-stage-jobs WP-1..5; moved out of
//! `runner/mod.rs` and `runner/claim.rs` by plan tn-review-2026-11-28-remediation WP-R6, A4/A5):
//! the guard contract, admission, the reload re-tag, the start-up legacy retirement (kept, that
//! plan's Decision 5), and [`SeamJob`], the one value a claimed seam job resolves to, which owns
//! the stale re-tag, the service policy, the breaker credit and the settle-site outcome record.

use super::*;

/// Whether a stage is still runnable for a note, asked on a seam job's first claim (no
/// checkpoint yet). The daemon installs the stage model's [`ModelGuard`] through
/// [`Runner::set_stage_guard`]; a bare runner (tests) keeps [`AlwaysRun`].
pub trait StageGuard: Send + Sync {
    /// `stage` for the job's note; `false` settles the
    /// job Done with no attempt.
    fn runnable(
        &self,
        stage: cv_protocol::Stage,
        context: &ActionContext,
        config: &ConfigSet,
    ) -> bool;
}

/// The stub guard: every stage is runnable.
#[derive(Debug, Default, Clone, Copy)]
pub struct AlwaysRun;

impl StageGuard for AlwaysRun {
    fn runnable(&self, _: cv_protocol::Stage, _: &ActionContext, _: &ConfigSet) -> bool {
        true
    }
}

/// The legacy enrich actions whose automatic jobs are retired at start (plan intake-stage-jobs
/// WP-4); their definitions stay for the manual backfill.
pub(crate) const RETIRED_ACTIONS: [&str; 2] = ["clip-enrich", "intake-enrich"];

/// The convergence sweep's action (plan intake-stage-jobs WP-5).
pub(crate) const CONVERGE_ACTION: &str = "intake-converge";

/// The manual backfill whose children are kept by the retirement.
pub(crate) const BACKFILL_ACTION: &str = "intake-enrich-backfill";

/// The `note-id::` prefix of [`note_resource_key`].
const NOTE_KEY_PREFIX: &str = "note-id::";

/// The resource key every seam job of one note carries (follows the note across a rename,
/// unlike a path key).
#[must_use]
pub fn note_resource_key(id: cv_protocol::NoteId) -> String {
    format!("{NOTE_KEY_PREFIX}{}", id.0)
}

/// The note id a [`note_resource_key`] names; `None` for any other key.
#[must_use]
pub fn note_of_resource_key(key: &str) -> Option<cv_protocol::NoteId> {
    key.strip_prefix(NOTE_KEY_PREFIX)?
        .parse()
        .ok()
        .map(cv_protocol::NoteId)
}

/// How a run left its step loop, as the seam reads it (A4): set by the executor where the fact is
/// known. `attempted` is whether a step run **in this claim** reported a real provider attempt
/// (replayed checkpoints never count; plan intake-stage-jobs WP-1); it is carried only by the
/// exits that settle `Done`, the only result the breaker credits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum StageExit {
    /// The run stopped before its end with nothing for the seam: a guard settle, a deferral, a
    /// cancel, a failure outside a stage body, or no step ran.
    #[default]
    Stopped,
    /// The step loop ran to its end (a `stop` included).
    Completed {
        /// A step run in this claim made a real attempt.
        attempted: bool,
    },
    /// A retried job whose note was deleted since its first attempt settled `Done` early.
    NoteGone {
        /// A step run in this claim made a real attempt.
        attempted: bool,
    },
    /// The failing step is a stage body of the action's stage, so it recorded the failure itself
    /// (plan intake-stage-jobs WP-3; the settle site does not record it again).
    BodyFailed,
}

impl StageExit {
    /// Whether a step run in this claim made a real attempt.
    fn attempted(self) -> bool {
        matches!(
            self,
            StageExit::Completed { attempted: true } | StageExit::NoteGone { attempted: true }
        )
    }
}

/// One claimed seam job (`Trigger::Stage`): its action, its note's context and the stage the
/// current config marks that action with (`None`: the action is gone or unmarked now; nothing is
/// recorded for it). Resolved once in `run_job`; an ordinary job has none.
#[derive(Debug, Clone)]
pub(crate) struct SeamJob {
    pub(crate) action_id: String,
    pub(crate) context: ActionContext,
    pub(crate) stage: Option<cv_protocol::Stage>,
}

impl SeamJob {
    /// The seam job `jp` is under `config`; `None` for a job not enqueued through the seam.
    pub(crate) fn of(jp: &JobParams, config: &ConfigSet) -> Option<Self> {
        jp.is_stage().then(|| Self {
            action_id: jp.action_id.clone(),
            context: jp.context.clone(),
            stage: config.action(&jp.action_id).and_then(|a| a.stage),
        })
    }

    /// The stale re-tag (plan intake-stage-jobs WP-1): a claimed seam job whose tag differs from
    /// the current resolution is re-tagged and requeued without running (its old half-open probe
    /// retired), so claim, execution and breaker settlement use one key. `true`: requeued (the
    /// caller stops; the job's running entry is removed here).
    pub(crate) fn requeue_if_retagged(
        &self,
        inner: &Inner,
        job: &cv_state::Job,
        config: &ConfigSet,
    ) -> bool {
        let Ok(tag) = Inner::stage_tag(config, &self.action_id) else {
            return false;
        };
        if tag == job.service {
            return false;
        }
        let now = inner.clock.now_ms();
        if let Err(e) = lock(&inner.state).requeue_retagged(&job.id, tag.as_deref(), now) {
            tracing::error!(job_id = %job.id, error = %e, "re-tag requeue failed");
        }
        lock(&inner.running).remove(&job.id);
        inner.publish(&job.id, JobState::Pending, None, Vec::new(), None, None);
        true
    }

    /// The breaker credit of this job's `Done`: only a real attempt in this claim counts.
    pub(crate) fn credit(&self, exit: StageExit) -> cv_state::DoneCredit {
        if exit.attempted() {
            cv_state::DoneCredit::Success
        } else {
            cv_state::DoneCredit::Withheld
        }
    }

    /// The single settle-site outcome record (plan intake-stage-jobs WP-3/WP-4):
    ///
    /// - a terminal failure outside its steps' own recording (bad params, a disarmed action, a
    ///   panic, a failing step that is not a body of the stage) records `failed` against the
    ///   stage; never for a deferral, a cancel, a service outage, or a failure its stage body
    ///   already recorded ([`StageExit::BodyFailed`]);
    /// - a stage action that holds no body step of its own stage (`file-as-kind`, stage
    ///   `auto_file`) and ran to its end ([`StageExit::Completed`]) records an Ok, so a filing
    ///   retried after a recorded failure clears that row once the note reads filed.
    pub(crate) fn record(
        &self,
        inner: &Inner,
        config: &ConfigSet,
        result: &JobResult,
        exit: StageExit,
    ) {
        // A stage's admission target always carries its own marker (checked at config load).
        let Some(stage) = self.stage else {
            return;
        };
        let what = match result {
            JobResult::Failed { error, reason } => {
                if exit == StageExit::BodyFailed
                    || matches!(reason, Some(cv_state::FailureReason::ServiceOutage))
                {
                    return;
                }
                crate::steps::stage_record::Happened::Failed(error.clone())
            }
            JobResult::Done if matches!(exit, StageExit::Completed { .. }) => {
                let bodied = config.action(&self.action_id).is_some_and(|a| {
                    a.steps
                        .iter()
                        .any(|s| crate::steps::stage_record::body_stage(a, s).is_some())
                });
                if bodied {
                    return;
                }
                crate::steps::stage_record::Happened::Ok { skip: None }
            }
            _ => return,
        };
        let env = crate::steps::stage_record::Env {
            state: &inner.state,
            vault: &inner.vault_root,
            index_db: &inner.index_db,
            search_db: Some(inner.search.path()),
            config,
        };
        if let Err(e) = crate::steps::stage_record::record(&env, &self.context, stage, &what) {
            tracing::warn!(error = %e, stage = stage.as_str(), "stage outcome not recorded at settle");
        }
    }
}

impl Inner {
    /// Breaker feeding + bounded transient retry (plan WP-2), run after the steps. Pure: returns
    /// the final result plus the service failure to report; both are committed together with the
    /// settle by [`Self::settle`] (SR10).
    ///
    /// A seam job (`seam`, plan intake-stage-jobs WP-1) is never failed at the transient-attempt
    /// limit: it stays deferred and breaker-eligible, so a half-open breaker always has a job to
    /// probe with. Ordinary jobs keep the limit (and the bulk requeue on breaker close).
    pub(crate) fn apply_service_policy(
        job: &cv_state::Job,
        seam: Option<&SeamJob>,
        result: JobResult,
        cause: Option<DeferCause>,
    ) -> (JobResult, Option<BreakerFailure>) {
        match (result, cause) {
            (
                JobResult::Deferred {
                    retry_after_ms,
                    service_unhealthy: Some(svc),
                },
                Some(DeferCause::Transient(kind)),
            ) => {
                // Transient: the breaker computes its own doubling window (no retry_after).
                let failure = BreakerFailure {
                    service: svc.clone(),
                    kind,
                    reason: format!("transient {kind:?} (attempt {})", job.attempts),
                    retry_after_ms: None,
                };
                let result = if job.attempts >= TRANSIENT_MAX_ATTEMPTS && seam.is_none() {
                    JobResult::Failed {
                        error: format!(
                            "service {svc} still failing after {} attempts",
                            job.attempts
                        ),
                        reason: Some(cv_state::FailureReason::ServiceOutage),
                    }
                } else {
                    let shift = u32::try_from((job.attempts - 1).clamp(0, 20)).unwrap_or(20);
                    let backoff = TRANSIENT_BASE_MS
                        .saturating_mul(1_i64 << shift)
                        .min(TRANSIENT_CAP_MS);
                    JobResult::Deferred {
                        retry_after_ms: retry_after_ms.max(backoff),
                        service_unhealthy: Some(svc),
                    }
                };
                (result, Some(failure))
            }
            (
                JobResult::Deferred {
                    retry_after_ms,
                    service_unhealthy: Some(svc),
                },
                Some(DeferCause::Quota),
            ) => {
                let failure = BreakerFailure {
                    service: svc.clone(),
                    kind: cv_state::ServiceFailureKind::RateLimited,
                    reason: "quota exhausted".into(),
                    retry_after_ms: Some(retry_after_ms),
                };
                (
                    JobResult::Deferred {
                        retry_after_ms,
                        service_unhealthy: Some(svc),
                    },
                    Some(failure),
                )
            }
            (r, _) => (r, None),
        }
    }

    /// The stage seam (plan intake-stage-jobs WP-1): one chain-free background job of a
    /// stage-marked `action_id` on the note at `path`, deduped on `{action}::{note id}`, its
    /// `service` set at enqueue ([`steps::action_service_key`]) and keyed by the note id.
    pub(crate) fn admit_stage(
        &self,
        config: &ConfigSet,
        action_id: &str,
        path: &str,
        params: Map<String, Value>,
    ) -> Result<Admission, EnqueueError> {
        if self.role == Role::Replica {
            return Err(EnqueueError::HubOnly(steps::hub_only_reason(&format!(
                "action {action_id:?}"
            ))));
        }
        let refuse = |m: String| Err(EnqueueError::Admission(m));
        let Some(action) = config.armed(action_id) else {
            return refuse(format!(
                "action {action_id:?} is not armed: {}",
                config.disarm_reason(action_id).unwrap_or("unknown action")
            ));
        };
        if action.stage.is_none() {
            return refuse(format!("action {action_id:?} has no stage marker"));
        }
        let id = match lock(&self.state).note_id_at(path) {
            Ok(Some(id)) => id,
            Ok(None) => return refuse("the note has no bound id; bind it and retry".into()),
            Err(e) => return Err(EnqueueError::State(e.to_string())),
        };
        let service = steps::action_service_key(action, config).map_err(EnqueueError::Admission)?;
        let context = ActionContext {
            active_path: Some(path.to_owned()),
            active_id: Some(id),
            ..ActionContext::default()
        };
        let mut req = RunRequest::background(
            action,
            Trigger::Stage { note: id },
            context,
            &id.0.to_string(),
        );
        // The run params: the caller's over the defaults (as a child run's), required ones present.
        req.params.extend(params);
        for spec in &action.params {
            let missing = match req.params.get(&spec.name) {
                None | Some(Value::Null) => true,
                Some(Value::String(s)) => s.is_empty(),
                Some(_) => false,
            };
            if spec.required && missing {
                return refuse(format!("action {action_id:?} needs param {:?}", spec.name));
            }
        }
        let mut job = self.new_job(action, req)?;
        job.resource_keys.push(note_resource_key(id));
        job.resource_keys.sort();
        job.resource_keys.dedup();
        job.service = service;
        let out = lock(&self.state)
            .enqueue(job, self.clock.now_ms())
            .map_err(|e| EnqueueError::State(e.to_string()))?;
        let admission = match &out {
            EnqueueOutcome::Enqueued(id) => Admission::Inserted(id.clone()),
            EnqueueOutcome::Duplicate(id) => Admission::Duplicate(id.clone()),
        };
        self.enqueued(out)?;
        Ok(admission)
    }

    /// The tag a seam job of `action_id` should carry under `config` (`Err`: the action is gone,
    /// unmarked or unresolvable; the job is left as it is and fails at claim as today).
    pub(crate) fn stage_tag(config: &ConfigSet, action_id: &str) -> Result<Option<String>, String> {
        let action = config
            .armed(action_id)
            .ok_or_else(|| format!("action {action_id:?} is not armed"))?;
        steps::action_service_key(action, config)
    }

    /// Reload re-tag: every queued seam job's `service` is re-resolved under the current config.
    pub(super) fn retag_queued_stage_jobs(&self) {
        let config = Arc::clone(&read(&self.config));
        let mut db = lock(&self.state);
        let queued = match db.queued_jobs() {
            Ok(q) => q,
            Err(e) => {
                tracing::warn!(error = %e, "re-tag: listing queued jobs failed");
                return;
            }
        };
        for job in queued {
            let Ok(jp) = serde_json::from_value::<JobParams>(job.params.clone()) else {
                continue;
            };
            if !jp.is_stage() {
                continue;
            }
            let Ok(tag) = Self::stage_tag(&config, &jp.action_id) else {
                continue;
            };
            if tag != job.service
                && let Err(e) = db.retag_queued(&job.id, tag.as_deref())
            {
                tracing::warn!(job_id = %job.id, error = %e, "re-tag failed");
            }
        }
    }

    /// The queued or interrupted (left `running` by the previous process) jobs of
    /// [`RETIRED_ACTIONS`] whose provenance is automatic. Manual, and kept: a direct command, or
    /// a chain through [`BACKFILL_ACTION`] (the backfill starts its notes as children).
    pub(crate) fn legacy_automatic_jobs(&self) -> Vec<String> {
        let db = lock(&self.state);
        let mut ids = Vec::new();
        for action in RETIRED_ACTIONS {
            for status in [cv_state::JobStatus::Queued, cv_state::JobStatus::Running] {
                let jobs = match db.list(&cv_state::ListQuery {
                    status: Some(status),
                    job_type: Some(action_job_type(action)),
                    ..cv_state::ListQuery::default()
                }) {
                    Ok(j) => j,
                    Err(e) => {
                        tracing::warn!(error = %e, "legacy job retirement: list failed");
                        continue;
                    }
                };
                for job in jobs {
                    let Ok(jp) = serde_json::from_value::<JobParams>(job.params.clone()) else {
                        continue;
                    };
                    let manual = jp.trigger == Trigger::Command
                        || jp.chain.iter().any(|a| a == BACKFILL_ACTION);
                    if !manual {
                        ids.push(job.id);
                    }
                }
            }
        }
        ids
    }

    /// Cancels `ids` (queued by now: called after the requeue and before the first claim);
    /// idempotent, a job no longer queued or running is skipped. Logs the count only.
    pub(crate) fn retire_legacy(&self, ids: &[String]) {
        let now = self.clock.now_ms();
        let mut db = lock(&self.state);
        let cancelled = ids.iter().filter(|id| db.cancel(id, now).is_ok()).count();
        if cancelled > 0 {
            tracing::info!(cancelled, "retired automatic legacy enrich jobs");
        }
    }
}
