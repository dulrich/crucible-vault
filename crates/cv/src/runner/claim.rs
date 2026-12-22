//! The permit and scheduling layer (moved from `runner/mod.rs`, plan tn-review-2026-11-04-remediation WP-R4, finding P3): the two permit pools, the claim loop, and one job's run and settle.

use super::*;

impl Inner {
    /// Settles `job` with `result` and its breaker update in one state.db transaction. A `Done`
    /// counts as a breaker success under `credit` (always for an ordinary job; for a seam job
    /// [`SeamJob::credit`]).
    fn settle(
        &self,
        job: &cv_state::Job,
        result: &JobResult,
        failure: Option<&BreakerFailure>,
        credit: cv_state::DoneCredit,
    ) {
        let now = self.clock.now_ms();
        let settled = lock(&self.state).settle_with_breaker(&job.id, result, failure, credit, now);
        match settled {
            Ok(Some(requeued)) => tracing::info!(
                service = job.service.as_deref().unwrap_or_default(),
                requeued,
                "breaker closed; requeued service failures"
            ),
            Ok(None) => {}
            Err(e) => tracing::error!(job_id = %job.id, error = %e, "settle failed"),
        }
    }
}

/// A runner permit pool (plan job-slots-fast-lane WP-2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pool {
    /// Claims any job (`RunnerDeps::concurrency` permits).
    General,
    /// Claims only jobs of armed `fast` actions (`RunnerDeps::fast_slots` permits).
    Fast,
}

impl Inner {
    fn config_snapshot(&self) -> Arc<ConfigSet> {
        Arc::clone(&read(&self.config))
    }

    /// The permit-wait view: `fast_types` from this pass's snapshot, each pool's free state and
    /// its holders from the claim-time record (sorted by the store).
    fn pool_view(
        &self,
        fast_types: HashSet<String>,
        general_free: bool,
        fast_free: bool,
    ) -> cv_state::PoolView {
        let mut view = cv_state::PoolView {
            fast_types,
            general_free,
            fast_free,
            ..cv_state::PoolView::default()
        };
        for j in lock(&self.running).values() {
            match j.pool {
                Pool::General => view.general_holders.push(j.job_type.clone()),
                Pool::Fast => view.fast_holders.push(j.job_type.clone()),
            }
        }
        view
    }
}

/// `action:<id>` of every armed `fast` action (plan job-slots-fast-lane WP-2).
fn fast_job_types(config: &ConfigSet) -> HashSet<String> {
    config
        .armed_actions()
        .filter(|a| a.fast)
        .map(|a| format!("action:{}", a.id))
        .collect()
}

/// Claims into `pool` while it has a free permit (plan job-slots-fast-lane WP-2), restricted to
/// `only` job types when set. Returns whether the pool ended exhausted (a permit was wanted
/// and none was free). The permit and the job's pool record travel with the job until settle.
fn claim_pool(
    inner: &Arc<Inner>,
    permits: &Arc<tokio::sync::Semaphore>,
    pool: Pool,
    only: Option<&HashSet<String>>,
) -> bool {
    loop {
        let Ok(permit) = Arc::clone(permits).try_acquire_owned() else {
            return true;
        };
        let claimed = lock(&inner.state).claim_filtered(inner.clock.now_ms(), only);
        match claimed {
            Ok(Some(job)) => {
                let entry = RunningJob {
                    pool,
                    job_type: job.job_type.clone(),
                    hold: None,
                    _permit: permit,
                };
                lock(&inner.running).insert(job.id.clone(), entry);
                let inner2 = Arc::clone(inner);
                tokio::spawn(async move {
                    run_job(Arc::clone(&inner2), job).await;
                    inner2.wake.notify_one();
                });
            }
            Ok(None) => return false,
            Err(e) => {
                tracing::error!(error = %e, "claim failed");
                return false;
            }
        }
    }
}

pub(super) async fn claim_loop(inner: Arc<Inner>, mut stop: watch::Receiver<bool>) {
    inner.recover();
    let mut maintenance = Maintenance::default();
    let general = Arc::new(tokio::sync::Semaphore::new(inner.concurrency));
    let fast = Arc::new(tokio::sync::Semaphore::new(inner.fast_slots));
    loop {
        if *stop.borrow() {
            return;
        }
        inner.maintenance_tick(&mut maintenance);
        // Plan job-slots-fast-lane WP-2 (audit E1): one config snapshot per pass; its fast set
        // drives this pass's fast claims and its permit-wait observation. A fast job takes the
        // fast slot first, keeping general slots for slow work; the general pool claims any job.
        let fast_types = fast_job_types(&inner.config_snapshot());
        // The fast pool's exhaustion alone never triggers an observation: every candidate may
        // use the general pool, so none waits on a permit while a general permit is free.
        claim_pool(&inner, &fast, Pool::Fast, Some(&fast_types));
        if claim_pool(&inner, &general, Pool::General, None) {
            // The general pool is full: queued claimable work whose every usable pool is
            // exhausted waits for a permit (plan job-telemetry Decision 3; written only on a
            // cause change).
            let view = inner.pool_view(
                fast_types,
                general.available_permits() > 0,
                fast.available_permits() > 0,
            );
            if let Err(e) = lock(&inner.state).observe_pool_wait(inner.clock.now_ms(), &view) {
                tracing::warn!(error = %e, "telemetry: permit-wait observation failed");
            }
        }
        let now = inner.clock.now_ms();
        let wake_in = lock(&inner.state)
            .next_wake(now)
            .ok()
            .flatten()
            .map(|t| Duration::from_millis(u64::try_from(t - now).unwrap_or(0)))
            .unwrap_or(IDLE_POLL)
            .min(IDLE_POLL);
        tokio::select! {
            _ = stop.changed() => return,
            () = inner.wake.notified() => {}
            () = tokio::time::sleep(wake_in) => {}
        }
    }
}

/// A failure with no typed reason (classified `job`, never a service outage).
pub(super) fn failed(error: String) -> JobResult {
    JobResult::Failed {
        error,
        reason: None,
    }
}

/// Executes one claimed job end to end and settles it.
/// The job's `running` entry (pool record, note hold and permit) is removed right after the
/// settle, the one removal site, so all three clear together.
pub(super) async fn run_job(inner: Arc<Inner>, job: cv_state::Job) {
    let id = job.id.clone();
    let config = Arc::clone(&read(&inner.config));
    let parsed: Result<JobParams, _> = serde_json::from_value(job.params.clone());
    // A replica fails a queued hub-only job before its first step; with no seam value it records
    // no stage outcome and re-tags nothing.
    let refused = parsed
        .as_ref()
        .ok()
        .and_then(|jp| config.armed(&jp.action_id))
        .and_then(|a| inner.replica_refusal(a, &config));
    // Plan intake-stage-jobs WP-1/WP-3: the one seam value of this job (`None`: ordinary).
    let seam = parsed
        .as_ref()
        .ok()
        .filter(|_| refused.is_none())
        .and_then(|jp| SeamJob::of(jp, &config));
    if seam
        .as_ref()
        .is_some_and(|s| s.requeue_if_retagged(&inner, &job, &config))
    {
        return;
    }
    let seam_config = Arc::clone(&config);
    let (result, summary) = match parsed {
        Err(e) => (
            failed(format!("bad job params: {e}")),
            RunSummary::default(),
        ),
        Ok(jp) => match config.armed(&jp.action_id).cloned() {
            None => (
                failed(format!(
                    "action {:?} is not armed: {}",
                    jp.action_id,
                    config
                        .disarm_reason(&jp.action_id)
                        .unwrap_or("unknown action")
                )),
                RunSummary::default(),
            ),
            Some(_) if refused.is_some() => {
                (failed(refused.unwrap_or_default()), RunSummary::default())
            }
            Some(action) => {
                inner.start_running(&id, &action, &jp.context, config.action_holds_note(&action));
                let inner2 = Arc::clone(&inner);
                let job_id = id.clone();
                let lane = job.lane;
                let attempts = job.attempts;
                match tokio::task::spawn_blocking(move || {
                    // Dropped last, also on a step panic (caught below as a failed job).
                    let _running = crate::daemon::running_job();
                    let r = execute_steps(&inner2, &job_id, lane, attempts, &action, &jp, &config);
                    crate::daemon::release_after_burst(crate::daemon::ReleaseReason::Job);
                    r
                })
                .await
                {
                    Ok(r) => r,
                    Err(e) => (failed(format!("step panicked: {e}")), RunSummary::default()),
                }
            }
        },
    };
    let (result, failure) =
        Inner::apply_service_policy(&job, seam.as_ref(), result, summary.defer_cause);
    let credit = match &seam {
        Some(s) => {
            s.record(&inner, &seam_config, &result, summary.exit);
            s.credit(summary.exit)
        }
        None => cv_state::DoneCredit::Success,
    };
    inner.settle(&job, &result, failure.as_ref(), credit);
    // Dropping the entry releases its permit.
    let hold = lock(&inner.running).remove(&id).and_then(|j| j.hold);
    let (state, message) = match &result {
        JobResult::Done => (JobState::Done, None),
        JobResult::Failed { error, .. } => (JobState::Failed, Some(error.clone())),
        JobResult::Deferred { .. } => (JobState::Deferred, None),
        JobResult::Cancelled => (JobState::Cancelled, None),
    };
    {
        let mut f = lock(&inner.finished);
        f.insert(id.clone(), summary.clone());
        while f.len() > FINISHED_CAP {
            let Some(k) = f.keys().next().cloned() else {
                break;
            };
            f.remove(&k);
        }
    }
    inner.publish(
        &id,
        state,
        message,
        summary.output_paths,
        summary.open_path,
        hold.as_ref(),
    );
}
