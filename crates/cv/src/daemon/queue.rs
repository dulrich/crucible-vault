//! Job, queue, intake, tracker and status RPC handlers.

use super::*;

use crate::note_facts::{FactEnv, FactSource};

pub(super) fn map_job(j: &cv_state::Job) -> JobStatus {
    JobStatus {
        job_id: j.id.clone(),
        status: crate::jobs::job_state(j, now_ms()),
        message: j.error.clone(),
        output_paths: Vec::new(),
        open_path: None,
        hold: None,
    }
}

impl Shared {
    /// The one read path of the list and status handlers: a read-only `state.db` handle, so
    /// listing never contends for the writer's lock.
    fn reader(&self) -> Result<StateReader, RpcError> {
        StateReader::open(&self.config.state_db).map_err(rpc_from_state)
    }

    pub(super) fn job(&self, id: &str) -> Result<JobStatus, RpcError> {
        let job = lock(&self.state).job(id).map_err(rpc_from_state)?;
        job.map(|j| map_job(&j))
            .ok_or_else(|| rpc_from_state(StateError::NoSuchJob(id.to_owned())))
    }

    /// `cancel`: a queued job settles now; a running (claimed) one gets the durable
    /// `cancel_requested` flag and stops before its next step (no claim→running race, SR10).
    pub(super) fn cancel(&self, id: &str) -> Result<JobStatus, RpcError> {
        // A statement of its own: `job` takes the same lock, so the guard has to be gone by then.
        lock(&self.state)
            .cancel(id, now_ms())
            .map_err(rpc_from_state)?;
        self.job(id)
    }

    pub(super) fn jobs_list(
        &self,
        p: &cv_protocol::JobsListParams,
    ) -> Result<JobsListResult, RpcError> {
        let now = now_ms();
        let q =
            crate::jobs::list_query(p, now).map_err(|m| rpc_err(error_codes::INVALID_PARAMS, m))?;
        let jobs = self.reader()?.list(&q).map_err(rpc_from_state)?;
        Ok(JobsListResult {
            jobs: jobs
                .iter()
                .map(|j| crate::jobs::job_summary(j, now))
                .collect(),
        })
    }

    /// `jobs_stats`: per-type bucket percentiles over the settled jobs, via the read-only handle.
    pub(super) fn jobs_stats(
        &self,
        p: &cv_protocol::JobsStatsParams,
    ) -> Result<cv_protocol::JobsStatsResult, RpcError> {
        let jobs = self
            .reader()?
            .telemetry_since(p.since_ms, p.job_type.as_deref())
            .map_err(rpc_from_state)?;
        Ok(crate::jobs::jobs_stats_result(&cv_state::job_stats(&jobs)))
    }

    /// `job_timeline`: one job's stored telemetry; an unknown id is `NoSuchJob` (like `job`).
    pub(super) fn job_timeline(
        &self,
        id: &str,
    ) -> Result<cv_protocol::JobTimelineResult, RpcError> {
        let t = self.reader()?.job_telemetry(id).map_err(rpc_from_state)?;
        t.map(|t| crate::jobs::job_timeline(&t))
            .ok_or_else(|| rpc_from_state(StateError::NoSuchJob(id.to_owned())))
    }

    pub(super) fn job_retry(&self, id: &str) -> Result<JobStatus, RpcError> {
        let outcome = lock(&self.state)
            .retry_job(id, now_ms())
            .map_err(rpc_from_state)?;
        match outcome {
            RetryOutcome::Retried => self.job(id),
            RetryOutcome::Duplicate(other) => Err(rpc_err(
                error_codes::CONFLICT,
                format!("job {other} with the same dedupe key is already pending"),
            )),
        }
    }

    pub(super) fn intake_list(
        &self,
        p: &cv_protocol::IntakeListParams,
    ) -> Result<IntakeListResult, RpcError> {
        let q =
            crate::jobs::intake_query(p).map_err(|m| rpc_err(error_codes::INVALID_PARAMS, m))?;
        let rows = self
            .reader()?
            .tracker_items_with_status(&q)
            .map_err(rpc_from_state)?;
        let mut items: Vec<cv_protocol::IntakeItem> = Vec::with_capacity(rows.len());
        for (t, status) in rows {
            let mut item = crate::jobs::intake_item(t);
            item.status = status.map(String::from);
            items.push(item);
        }
        // Plan intake-stage-jobs WP-7: a linked note's stage summary (no runner → none).
        if self.runner().is_some() && items.iter().any(|i| i.note_path.is_some()) {
            let summaries = self.with_fact_env(|env, _| {
                let cap = crate::note_facts::attempt_cap(env.config);
                items
                    .iter()
                    .map(|i| match &i.note_path {
                        Some(path) => Ok(crate::note_facts::note_view(env, path)?
                            .map(|v| crate::intake_status::states_wire(&v, &v.states(cap)))),
                        None => Ok(None),
                    })
                    .collect::<anyhow::Result<Vec<_>>>()
            })?;
            for (item, s) in items.iter_mut().zip(summaries) {
                item.stages = s;
            }
        }
        if p.omit_note_ids {
            for s in items.iter_mut().filter_map(|i| i.stages.as_mut()) {
                s.id = None;
            }
        }
        Ok(IntakeListResult { items })
    }

    /// `tracker_item_set_status`.
    pub(super) fn set_tracker_status(
        &self,
        source_kind: &str,
        source_key: &str,
        item_id: &str,
        status: Option<char>,
    ) -> Result<(), RpcError> {
        let matched = lock(&self.state)
            .set_tracker_item_status(source_kind, source_key, item_id, status)
            .map_err(internal)?;
        if !matched {
            return Err(rpc_err(
                error_codes::NOT_FOUND,
                format!("no tracker item {source_kind}/{source_key}/{item_id}"),
            ));
        }
        Ok(())
    }

    /// The `status` result.
    pub fn status(&self) -> Result<StatusResult, RpcError> {
        let counts = lock(&self.state).counts().map_err(internal)?;
        let mut queue: BTreeMap<String, u64> = BTreeMap::new();
        for c in counts {
            *queue.entry(c.status.as_str().to_owned()).or_default() +=
                u64::try_from(c.count).unwrap_or(0);
        }
        let reader = self.reader()?;
        let services = reader
            .service_health()
            .map_err(internal)?
            .into_iter()
            .map(crate::jobs::service_health)
            .collect();
        // A replica's stores are not the hub's: the counts are left out, not shown as zero.
        let hub = self.config.role == Role::Hub;
        let (tracker_items, link_records) = if hub {
            crate::jobs::store_counts(&reader)
        } else {
            (None, None)
        };
        Ok(StatusResult {
            generation: self.generation(),
            queue,
            config_errors: self.runner().map(Runner::config_errors).unwrap_or_default(),
            services,
            tracker_items,
            link_records,
            memory: None,
            intake: if hub { self.intake_status() } else { None },
            automation: Some(self.config.automation),
            role: Some(self.config.role),
            sync: crate::vault_sync::read(&self.config.state_dir().join(crate::vault_sync::FILE)),
            hub: None,
        })
    }
}

/// The `note_stages` answer for a live note at `path` that has no stages.
pub(super) fn not_intake(path: &str) -> RpcError {
    rpc_err(
        error_codes::NOT_FOUND,
        format!("not an intake note: {path}"),
    )
}

/// How long the `status` intake line reuses its unfinished-note pass (plan intake-stage-jobs
/// WP-7): a full pass over the window costs about a second on 1,000 notes, `status` is called
/// often; the queue verdicts are re-read on every call.
pub(super) const INTAKE_STATUS_TTL: Duration = Duration::from_secs(60);

impl Shared {
    /// Reads `f` over the facts environment (the index, a read-only `state.db`, `search.db`).
    fn with_fact_env<T>(
        &self,
        f: impl FnOnce(&FactEnv<'_>, &StateReader) -> anyhow::Result<T>,
    ) -> Result<T, RpcError> {
        let config = self.runner_or_err()?.config();
        FactPaths::of(self).read(&config, f)
    }

    /// The live path of note `id`; an id with no live note is `NOT_FOUND` (plan
    /// tn-review-2026-11-28-remediation WP-R2: the stage requests are id-addressed).
    pub(super) fn live_path(&self, id: cv_protocol::NoteId) -> Result<String, RpcError> {
        match lock(&self.state)
            .note_id_locate(id)
            .map_err(rpc_from_state)?
        {
            cv_protocol::NoteLocation::Live { path } => Ok(path),
            _ => Err(rpc_err(
                error_codes::NOT_FOUND,
                format!("no live note with id {}", id.0),
            )),
        }
    }

    /// `note_stages`: the stage states of the intake note `p.id` and what each unsettled stage's
    /// job is doing; an id that is not a live intake note is `NOT_FOUND`.
    pub(super) fn note_stages(
        &self,
        p: &cv_protocol::NoteStagesParams,
    ) -> Result<cv_protocol::NoteStagesResult, RpcError> {
        let path = self.live_path(p.id)?;
        self.stages_at(&path)?.ok_or_else(|| not_intake(&path))
    }

    /// The stages of the note at `path`; `None` when it is not a live intake note.
    fn stages_at(&self, path: &str) -> Result<Option<cv_protocol::NoteStagesResult>, RpcError> {
        self.with_fact_env(|env, state| {
            let jobs = state.job_activity(now_ms())?;
            crate::intake_status::note_stages(env, path, &jobs)
        })
    }

    /// `learned_hosts`.
    pub(super) fn learned_hosts(&self) -> Result<cv_protocol::LearnedHostsResult, RpcError> {
        let rows = self.reader()?.learned_hosts().map_err(rpc_from_state)?;
        Ok(cv_protocol::LearnedHostsResult {
            hosts: rows
                .into_iter()
                .map(|h| cv_protocol::LearnedHost {
                    host: h.host,
                    publication: h.publication,
                    first_ms: h.first_ms,
                    evidence: h.evidence,
                })
                .collect(),
        })
    }

    /// `note_stages_by_path`: [`Self::note_stages`] for a replica, without this host's note id.
    pub(super) fn note_stages_by_path(
        &self,
        p: &cv_protocol::NoteStagesByPathParams,
    ) -> Result<cv_protocol::NoteStagesByPathResult, RpcError> {
        use cv_protocol::NoteStagesByPathResult as R;
        // By the index: a note without an id is still a note, since ids are bound on first use.
        let index = cv_index::Reader::open_current(&self.config.index_db).map_err(internal)?;
        if index.query().file(&p.path).map_err(internal)?.is_none() {
            return Ok(R::NoNote);
        }
        Ok(match self.stages_at(&p.path)? {
            Some(mut stages) => {
                stages.states.id = None;
                R::Stages { stages }
            }
            None => R::NotIntake,
        })
    }

    /// The `status` intake aggregates: the unfinished notes of the window's last pass (cached
    /// for [`INTAKE_STATUS_TTL`]) judged against the queue's current verdicts. A stale pass is
    /// refreshed on its own thread and the stale one answers meanwhile (plan
    /// tn-review-2026-11-28-remediation WP-R5, A15; `age_secs` reports its age); only the first
    /// pass, when nothing is cached, runs in the call. `None` without a runner (no config), when
    /// no pass has succeeded yet, or when the queue read fails (the rest of `status` still
    /// answers).
    pub(super) fn intake_status(&self) -> Option<cv_protocol::IntakeStatus> {
        let config = self.runner()?.config();
        let days = config.pipelines().intake_converge.window_days;
        let (cached, claimed) = self.intake_cache.read(INTAKE_STATUS_TTL);
        let cached = if claimed {
            let paths = FactPaths::of(self);
            let since = crate::note_facts::window_start(now_ms(), days);
            let pass = move || {
                paths
                    .read(&config, |env, _| {
                        crate::intake_status::open_notes(env, since)
                    })
                    .map_err(|e| e.message)
            };
            if cached.is_none() {
                self.intake_cache.refresh(pass);
                self.intake_cache.read(INTAKE_STATUS_TTL).0
            } else {
                let cache = std::sync::Arc::clone(&self.intake_cache);
                let spawned = std::thread::Builder::new()
                    .name("cv-intake-status".into())
                    .spawn(move || cache.refresh(pass));
                if let Err(e) = spawned {
                    // No thread: log the failure and release the claim (the next call retries).
                    self.intake_cache
                        .refresh(|| Err(format!("spawning the refresh: {e}")));
                }
                cached
            }
        } else {
            cached
        };
        let (at, notes) = cached?;
        let jobs = self.reader().ok()?.job_activity(now_ms()).ok()?;
        let mut s = crate::intake_status::aggregate(&notes, &jobs, days);
        s.age_secs = at.elapsed().as_secs();
        Some(s)
    }
}

/// The daemon's fact handles by path, owned so a refresh can open them off the request path.
struct FactPaths {
    vault: std::path::PathBuf,
    index_db: std::path::PathBuf,
    state_db: std::path::PathBuf,
    search_db: std::path::PathBuf,
}

impl FactPaths {
    fn of(shared: &Shared) -> Self {
        Self {
            vault: shared.vault_root.clone(),
            index_db: shared.config.index_db.clone(),
            state_db: shared.config.state_db.clone(),
            search_db: shared.config.search_db.clone(),
        }
    }

    /// Opens the [`FactSource`] (the index and a read-only `state.db` must open; `search.db` is
    /// best-effort: no hashes, no index fact) and reads `f` over it.
    fn read<T>(
        &self,
        config: &cv_actions::ConfigSet,
        f: impl FnOnce(&FactEnv<'_>, &StateReader) -> anyhow::Result<T>,
    ) -> Result<T, RpcError> {
        let reader = cv_index::Reader::open_current(&self.index_db).map_err(internal)?;
        let state = StateReader::open(&self.state_db).map_err(rpc_from_state)?;
        let indexed = cv_search::IndexedHashes::open_read_only(&self.search_db).ok();
        let source = FactSource::new(reader, indexed);
        f(&source.env(&self.vault, config, Some(&state)), &state).map_err(internal)
    }
}

/// Longest `reconcile_intake`, `tracker_seed` and `tracker_backfill` wait for their job (plan
/// auto-intake-sprint WP-6).
pub(super) const RECONCILE_WAIT: Duration = Duration::from_secs(600);

/// The action `intake_retry` enqueues on the note: one `intake_admit` step (`fast`, `needs =
/// ["active_path"]`; `config/examples/actions.toml`).
pub(super) const RETRY_ACTION: &str = "clip-auto-file";

/// How long `intake_retry` waits for its admitting job (a fast, model-free step).
pub(super) const RETRY_WAIT: Duration = Duration::from_secs(60);

/// The step outcome vars of a job's checkpoints, merged in step order (later keys win).
pub(crate) fn checkpoint_vars(
    cps: &[cv_state::StepCheckpoint],
) -> serde_json::Map<String, serde_json::Value> {
    let mut vars = serde_json::Map::new();
    for cp in cps {
        if let Ok(serde_json::Value::Object(o)) =
            serde_json::from_str::<serde_json::Value>(&cp.outcome)
                .map(|v| v.get("vars").cloned().unwrap_or(serde_json::Value::Null))
        {
            vars.extend(o);
        }
    }
    vars
}

impl Shared {
    /// `reconcile_intake`: enqueues the `intake-reconcile` action, waits (at most
    /// [`RECONCILE_WAIT`]) for it to settle and returns its outcome vars, read from the job's
    /// step checkpoints (where the runner persists each step's outcome).
    pub(super) async fn reconcile_intake(
        &self,
        p: cv_protocol::ReconcileIntakeParams,
    ) -> Result<cv_protocol::ReconcileIntakeResult, RpcError> {
        let mut params = serde_json::Map::new();
        params.insert("dry_run".into(), Value::Bool(p.dry_run));
        if p.sources_only {
            crate::steps::reconcile::insert_only_sources(&mut params);
        }
        self.run_reconcile(params).await
    }

    /// `restore_stripped`: as [`Self::reconcile_intake`], with the restore run of the step.
    pub(super) async fn restore_stripped(
        &self,
        p: cv_protocol::RestoreStrippedParams,
    ) -> Result<cv_protocol::ReconcileIntakeResult, RpcError> {
        let mut params = serde_json::Map::new();
        params.insert("dry_run".into(), Value::Bool(p.dry_run));
        crate::steps::reconcile::Only::RestoreStripped.insert(&mut params);
        self.run_reconcile(params).await
    }

    /// Runs the `intake-reconcile` action with `params` and returns its counts.
    async fn run_reconcile(
        &self,
        params: serde_json::Map<String, Value>,
    ) -> Result<cv_protocol::ReconcileIntakeResult, RpcError> {
        let (status, vars) = self.run_and_settle("intake-reconcile", params).await?;
        Ok(cv_protocol::ReconcileIntakeResult {
            job_id: status.job_id,
            status: status.status,
            message: status.message,
            counts: vars.unwrap_or_default(),
        })
    }

    /// `tracker_seed` (plan multi-host-hub WP-4): enqueues the `tracker-seed` action, waits (at
    /// most [`RECONCILE_WAIT`]) for it to settle and returns its outcome.
    pub(super) async fn tracker_seed(
        &self,
        p: cv_protocol::TrackerSeedParams,
    ) -> Result<cv_protocol::TrackerSeedResult, RpcError> {
        crate::steps::tracker::seed::parse_cutoff(&p.before)
            .map_err(|m| rpc_err(error_codes::INVALID_PARAMS, format!("before: {m}")))?;
        let mut params = serde_json::Map::new();
        params.insert("before".into(), Value::String(p.before));
        params.insert("apply".into(), Value::Bool(p.apply));
        let (status, vars) = self.run_and_settle("tracker-seed", params).await?;
        Ok(cv_protocol::TrackerSeedResult {
            job_id: status.job_id,
            status: status.status,
            message: status.message,
            outcome: vars
                .map(|v| serde_json::from_value(Value::Object(v)))
                .transpose()
                .map_err(internal)?,
        })
    }

    /// `tracker_backfill` (plan tracker-backfill): checks the request, then runs the
    /// `track-blogs` action with the backfill params and returns its counts. A refused request
    /// queues nothing; an action that does not exist is left to the run's `NOT_FOUND`.
    pub(super) async fn tracker_backfill(
        &self,
        p: cv_protocol::TrackerBackfillParams,
    ) -> Result<cv_protocol::TrackerBackfillResult, RpcError> {
        use crate::steps::tracker::backfill;
        let config = self.runner_or_err()?.config();
        if config.is_known(backfill::ACTION) {
            backfill::check_request(&config, &p.source)
                .map_err(|m| rpc_err(error_codes::INVALID_PARAMS, m))?;
        }
        let mut params = serde_json::Map::new();
        backfill::insert_params(&mut params, &p.source, p.apply);
        let (status, vars) = self.run_and_settle(backfill::ACTION, params).await?;
        Ok(cv_protocol::TrackerBackfillResult {
            job_id: status.job_id,
            status: status.status,
            message: status.message,
            counts: vars.unwrap_or_default(),
        })
    }

    /// Runs `action_id` with `params`, waits (at most [`RECONCILE_WAIT`]) for the job and returns
    /// its last status with, only when it is done, the outcome vars of its checkpoints.
    async fn run_and_settle(
        &self,
        action_id: &str,
        params: serde_json::Map<String, Value>,
    ) -> Result<(JobStatus, Option<serde_json::Map<String, Value>>), RpcError> {
        let started = crate::runner::run_action(
            self,
            self.runner_or_err()?,
            cv_protocol::RunActionParams {
                action_id: action_id.to_owned(),
                params,
                context: cv_protocol::ActionContext::default(),
            },
        )
        .await?;
        let status = self.settle_job(&started.job_id, RECONCILE_WAIT).await?;
        let vars = if status.status == cv_protocol::JobState::Done {
            let cps = lock(&self.state)
                .checkpoints(&started.job_id)
                .map_err(rpc_from_state)?;
            Some(checkpoint_vars(&cps))
        } else {
            None
        };
        Ok((status, vars))
    }

    /// Polls job `job_id` until it is done, failed or cancelled, or `wait` has passed; returns
    /// its last status.
    async fn settle_job(&self, job_id: &str, wait: Duration) -> Result<JobStatus, RpcError> {
        let deadline = std::time::Instant::now() + wait;
        loop {
            let s = self.job(job_id)?;
            let settled = matches!(
                s.status,
                cv_protocol::JobState::Done
                    | cv_protocol::JobState::Failed
                    | cv_protocol::JobState::Cancelled
            );
            if settled || std::time::Instant::now() >= deadline {
                return Ok(s);
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    /// `intake_retry` (plan intake-stage-jobs WP-5): clears every stage outcome row of the
    /// intake note `p.id` (so an exhausted stage reads admissible again) and enqueues
    /// [`RETRY_ACTION`] on it in one transaction (plan tn-review-2026-11-28-remediation WP-R7: a
    /// failed enqueue leaves the rows in place), whose one `intake_admit` step admits the
    /// admissible stages through the stage seam, and waits (at most [`RETRY_WAIT`]) for that job.
    /// The retry runs no stage body and ignores the sweep window. An id that is not a live intake
    /// note is `NOT_FOUND` and clears nothing; so is a missing or disarmed admitting action, and
    /// every other check of the run, refused before anything is written.
    pub(super) async fn intake_retry(
        &self,
        p: cv_protocol::IntakeRetryParams,
    ) -> Result<cv_protocol::IntakeRetryResult, RpcError> {
        let runner = self.runner_or_err()?;
        if runner.config().armed(RETRY_ACTION).is_none() {
            return Err(rpc_err(
                error_codes::NOT_FOUND,
                format!("action {RETRY_ACTION:?} is not armed"),
            ));
        }
        let path = self.live_path(p.id)?;
        let target = {
            let reader = cv_index::Reader::open_current(&self.config.index_db).map_err(internal)?;
            crate::steps::intake_admit::retry_target(&lock(&self.state), &reader, &path)
                .map_err(internal)?
        };
        let Some(clear) = target else {
            return Err(rpc_err(
                error_codes::NOT_FOUND,
                format!("not an intake note: {path}"),
            ));
        };
        let mut cleared = 0;
        let started = crate::runner::run_action_with(
            self,
            runner,
            cv_protocol::RunActionParams {
                action_id: RETRY_ACTION.into(),
                params: serde_json::Map::new(),
                context: cv_protocol::ActionContext {
                    active_path: Some(path),
                    active_id: Some(p.id),
                    ..cv_protocol::ActionContext::default()
                },
            },
            |action, req| {
                let (id, n) = runner.enqueue_clearing_outcomes(action, req, clear)?;
                cleared = n;
                Ok(id)
            },
        )
        .await?;
        let status = self.settle_job(&started.job_id, RETRY_WAIT).await?;
        let admitted = if status.status == cv_protocol::JobState::Done {
            let cps = lock(&self.state)
                .checkpoints(&started.job_id)
                .map_err(rpc_from_state)?;
            checkpoint_vars(&cps)
                .get("admitted")
                .and_then(Value::as_u64)
                .unwrap_or(0)
        } else {
            0
        };
        Ok(cv_protocol::IntakeRetryResult {
            cleared: u64::try_from(cleared).unwrap_or(u64::MAX),
            job_id: started.job_id,
            status: status.status,
            message: status.message,
            admitted,
        })
    }
}

#[cfg(test)]
mod reconcile_tests {
    use cv_state::StepCheckpoint;

    use super::checkpoint_vars;

    #[test]
    fn checkpoint_vars_merge_in_step_order_and_skip_garbage() {
        let cp = |i, o: &str| StepCheckpoint {
            step_index: i,
            outcome: o.to_owned(),
            at_ms: 0,
        };
        let vars = checkpoint_vars(&[
            cp(0, r#"{"vars":{"linked":1,"ticked":9}}"#),
            cp(1, "not json"),
            cp(2, r#"{"output_paths":[]}"#),
            cp(3, r#"{"vars":{"ticked":2}}"#),
        ]);
        assert_eq!(vars["linked"], 1);
        assert_eq!(vars["ticked"], 2);
        assert_eq!(vars.len(), 2);
    }
}
