//! `intake_admit` (plan `intake-stage-jobs` WP-4): admits, through the runner's stage seam
//! ([`super::StageAdmitter`]), the stage action ([`Stage::action_id`]) of every stage the stage
//! model reads admissible for the run's note now. The decision is
//! [`crate::note_facts::admissible_now`], the one the runner's stage guard makes: pending, or
//! unfinished or failed below the configured attempt cap ([`attempt_cap`]), with its hard prerequisites done or skipped, and
//! Index under the soft rule. `held` is read from breaker state; `active` is the stages of this
//! note whose job is queued or running (found by the `note-id::` resource key on jobs of the
//! stage's action), never counting the job that runs this very step.
//!
//! No step params. It calls no service and records no stage outcome. A note that is not an
//! intake note, or has no bound id, is a no-op; a refused admission (a disarmed or missing stage
//! action) is logged and skipped. Outcome vars: `admitted` (new jobs), `duplicate` (already
//! queued or running), `deferred` (model stages held back by a spent sweep budget).

use std::collections::BTreeSet;

use cv_actions::{ConfigSet, StepKind};
use cv_ingest::stage::Stage;
use cv_state::{JobStatus, ListQuery, StateDb};
use serde::Serialize;

use super::{Admission, StepCtx, StepError, StepModule, StepOutcome};
use crate::note_facts::{FactEnv, admissible_now, attempt_cap, note_view};

/// The `intake_admit` step.
pub(crate) struct IntakeAdmit;

impl StepModule for IntakeAdmit {
    type Params = ();

    fn parse(kind: StepKind, t: &toml::Table, _config: &ConfigSet) -> Result<(), String> {
        super::no_params(kind, t)
    }

    fn run((): (), ctx: &mut StepCtx<'_>) -> Result<StepOutcome, StepError> {
        let mut out = StepOutcome::default();
        let vars = match ctx.context.active_path.clone() {
            Some(path) => admit_for(ctx, &path)?,
            None => Admitted::default(),
        };
        out.set_vars(&vars);
        Ok(out)
    }
}

/// Admits every admissible stage of the note at `path` (the one admit loop: the step, the
/// trackers, `auto_file` and the convergence sweep all call it). A note with no bound id is bound
/// first through the writer (a tracker's freshly written note, a supersede target), so the seam
/// never refuses it for that; with no writer it stays a no-op. A refused admission is logged and
/// skipped. A model stage of a note the current sweep started draws on the sweep budget
/// ([`super::intake_converge::SweepBudget`]); with the budget spent it is deferred to the next
/// sweep.
pub(crate) fn admit_for(ctx: &StepCtx<'_>, path: &str) -> Result<Admitted, StepError> {
    admit_with(ctx, path, None, false)
}

/// [`admit_for`] with `decided` (a decision already made on the same facts for a bound note, so
/// the sweep does not decide twice) and `sweep` (the convergence sweep itself admits: its model
/// stages draw on the budget and an insertion marks the note sweep-started).
pub(crate) fn admit_with(
    ctx: &StepCtx<'_>,
    path: &str,
    decided: Option<Decision>,
    sweep: bool,
) -> Result<Admitted, StepError> {
    let mut vars = Admitted::default();
    let decision = match decided {
        Some(d) if d.note_id.is_some() => d,
        _ => {
            if let Some(w) = &ctx.writer
                && let Err(e) = w.bind_note(path)
            {
                tracing::info!(error = %e, "intake_admit: note not bound; nothing admitted");
                return Ok(vars);
            }
            let facts = Facts::open(ctx)?;
            match decide(ctx, &facts, path)? {
                Some(d) => d,
                None => return Ok(vars),
            }
        }
    };
    let Some(note_id) = decision.note_id else {
        return Ok(vars);
    };
    let budget = ctx.admitter.budget();
    for stage in decision.stages {
        let admit = || {
            ctx.admitter
                .admit_stage(stage.action_id(), path, serde_json::Map::new())
        };
        let budgeted = budget.filter(|b| {
            super::intake_converge::is_model_stage(stage)
                && (sweep || crate::sync::lock(b).started(note_id))
        });
        let result = match budgeted {
            // The budget lock is held across the admission: check, insert and count are one
            // step (lock order: budget, then state).
            Some(b) => {
                let mut g = crate::sync::lock(b);
                if !g.has_room() {
                    vars.deferred += 1;
                    continue;
                }
                let r = admit();
                if matches!(r, Ok(Admission::Inserted(_))) {
                    g.spend();
                }
                r
            }
            None => admit(),
        };
        match result {
            Ok(Admission::Inserted(_)) => vars.admitted += 1,
            Ok(Admission::Duplicate(_)) => vars.duplicate += 1,
            Err(e) => tracing::info!(
                stage = stage.as_str(),
                error = %e,
                "intake_admit: stage not admitted; skipped"
            ),
        }
    }
    if sweep
        && vars.admitted > 0
        && let Some(b) = budget
    {
        crate::sync::lock(b).start(note_id);
    }
    Ok(vars)
}

/// [`admit_for`] for a caller whose own work already happened (a tracker capture, a filing):
/// a failure is logged, never fatal (the convergence sweep covers the note later).
pub(crate) fn admit_or_log(ctx: &StepCtx<'_>, path: &str) -> Option<u64> {
    match admit_for(ctx, path) {
        Ok(a) => Some(a.admitted),
        Err(e) => {
            tracing::warn!(path, error = %e, "could not admit the note's stages");
            None
        }
    }
}

/// `cv intake retry` (plan intake-stage-jobs WP-5): clears every recorded stage outcome of the
/// intake note at `path`, so its exhausted stages read admissible again; returns how many rows
/// went, or `None` (nothing cleared) when `path` is not an indexed, in-scope intake note. An
/// intake note with no bound id yet has no rows (`Some(0)`). It decides and admits nothing: the
/// caller admits through [`admit_for`] (the `clip-auto-file` action's `intake_admit` step).
pub(crate) fn clear_for_retry(
    db: &mut StateDb,
    reader: &cv_index::Reader,
    path: &str,
) -> anyhow::Result<Option<usize>> {
    if !crate::note_facts::in_scope(path) {
        return Ok(None);
    }
    let q = reader.query();
    if q.file(path)?.is_none() || crate::note_facts::intake_kind(&q.props(path)?).is_none() {
        return Ok(None);
    }
    match cv_state::IntakeRead::live_note_id(&*db, path)? {
        Some(id) => Ok(Some(db.clear_stage_outcomes(id, None)?)),
        None => Ok(Some(0)),
    }
}

/// The read handles one decision needs, opened once per caller (the sweep opens them once per
/// sweep).
pub(crate) struct Facts {
    reader: cv_index::Reader,
    indexed: Option<cv_search::IndexedHashes>,
    /// The sweep's one snapshot of the active stage jobs (`(stage action, note id)` of every
    /// queued job and every running job not of the action running the step); `None` lists per
    /// note.
    active: Option<BTreeSet<(String, i64)>>,
}

impl Facts {
    pub(crate) fn open(ctx: &StepCtx<'_>) -> Result<Self, StepError> {
        Ok(Self {
            reader: ctx.index()?,
            indexed: ctx
                .search
                .and_then(|s| cv_search::IndexedHashes::open_read_only(s.path()).ok()),
            active: None,
        })
    }

    /// Takes the one per-sweep snapshot of the active stage jobs (two queue listings in place of
    /// two per stage and note; plan intake-stage-jobs WP-5 scope 6). A job that starts or ends
    /// during the sweep is judged by the snapshot; the next sweep sees it.
    pub(crate) fn snapshot_active(&mut self, ctx: &StepCtx<'_>) -> Result<(), StepError> {
        let db = ctx.state();
        let mut set = BTreeSet::new();
        for status in [JobStatus::Queued, JobStatus::Running] {
            for j in db.list(&ListQuery {
                status: Some(status),
                ..ListQuery::default()
            })? {
                let Some(action) = j.job_type.strip_prefix("action:") else {
                    continue;
                };
                if !Stage::ALL.iter().any(|s| s.action_id() == action)
                    || (status == JobStatus::Running && action == ctx.action.id)
                {
                    continue;
                }
                for k in &j.resource_keys {
                    if let Some(id) = k.strip_prefix("note-id::").and_then(|n| n.parse().ok()) {
                        set.insert((action.to_owned(), id));
                    }
                }
            }
        }
        self.active = Some(set);
        Ok(())
    }

    pub(crate) fn reader(&self) -> &cv_index::Reader {
        &self.reader
    }
}

/// One note's admission decision.
#[derive(Debug, Clone)]
pub(crate) struct Decision {
    /// The note's bound id (`None`: not bound yet; nothing is decided for it).
    pub(crate) note_id: Option<i64>,
    /// The stages to admit (empty when unbound).
    pub(crate) stages: Vec<Stage>,
}

/// The decision for the note at `path` (`None`: not an intake note). The state lock is released
/// before the caller admits (the seam takes it).
pub(crate) fn decide(
    ctx: &StepCtx<'_>,
    facts: &Facts,
    path: &str,
) -> Result<Option<Decision>, StepError> {
    let db = ctx.state();
    let env = FactEnv {
        vault: ctx.vault_root,
        config: ctx.config,
        reader: &facts.reader,
        state: Some(&*db),
        indexed: facts.indexed.as_ref(),
    };
    let view = note_view(&env, path).map_err(|e| StepError::failed(format!("facts: {e}")))?;
    let Some(view) = view else {
        return Ok(None);
    };
    let Some(note_id) = view.note_id else {
        return Ok(Some(Decision {
            note_id: None,
            stages: Vec::new(),
        }));
    };
    let states = view.states(attempt_cap(ctx.config));
    let active = match &facts.active {
        Some(set) => states
            .iter()
            .map(|(s, _)| *s)
            .filter(|s| set.contains(&(s.action_id().to_owned(), note_id)))
            .collect(),
        None => active_stages(&db, &states, note_id, &ctx.action.id)?,
    };
    let stages = admissible_now(&states, ctx.config, &db, &active)
        .map_err(|e| StepError::failed(format!("admission: {e}")))?;
    Ok(Some(Decision {
        note_id: Some(note_id),
        stages,
    }))
}

/// The stages of `states` whose stage job for note `note_id` is queued or running; a running job
/// of `running_action` (the job running this step) is not counted.
fn active_stages(
    db: &StateDb,
    states: &[(Stage, cv_ingest::stage::State)],
    note_id: i64,
    running_action: &str,
) -> Result<Vec<Stage>, StepError> {
    // `crate::runner::note_resource_key` over the stored (signed) id.
    let key = format!("note-id::{note_id}");
    let mut active = Vec::new();
    for (stage, _) in states {
        let action = stage.action_id();
        let mut found = false;
        for status in [JobStatus::Queued, JobStatus::Running] {
            if status == JobStatus::Running && action == running_action {
                continue;
            }
            let jobs = db.list(&ListQuery {
                status: Some(status),
                job_type: Some(format!("action:{action}")),
                ..ListQuery::default()
            })?;
            if jobs.iter().any(|j| j.resource_keys.contains(&key)) {
                found = true;
                break;
            }
        }
        if found {
            active.push(*stage);
        }
    }
    Ok(active)
}

/// `intake_admit` outcome vars (also [`admit_for`]'s count).
#[derive(Debug, Default, Serialize)]
pub(crate) struct Admitted {
    pub(crate) admitted: u64,
    pub(crate) duplicate: u64,
    pub(crate) deferred: u64,
}
