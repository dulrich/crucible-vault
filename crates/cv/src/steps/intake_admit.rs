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
use cv_protocol::NoteId;
use cv_state::{JobStatus, ListQuery, StateDb};
use serde::Serialize;

use super::{Admission, StepCtx, StepError, StepModule, StepOutcome};
use crate::note_facts::{FactSource, admissible_now, attempt_cap, note_view};

/// The `intake_admit` step.
pub(crate) struct IntakeAdmit;

impl StepModule for IntakeAdmit {
    type Params = ();

    fn hub_only(_: StepKind) -> bool {
        false
    }

    fn service_key(
        _: cv_actions::StepKind,
        _: &toml::Table,
        _: &cv_actions::ConfigSet,
    ) -> crate::steps::ServiceKey {
        crate::steps::no_service()
    }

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

/// [`admit_for`] with `decided` (a decision already made on the same facts, so the sweep does not
/// decide a bound note twice; an [`Decision::Unbound`] one is bound and decided here) and `sweep`
/// (the convergence sweep itself admits: its model stages draw on the budget and an insertion
/// marks the note sweep-started).
pub(crate) fn admit_with(
    ctx: &StepCtx<'_>,
    path: &str,
    decided: Option<Decision>,
    sweep: bool,
) -> Result<Admitted, StepError> {
    let mut vars = Admitted::default();
    if ctx.admitter.replica() {
        return Ok(vars);
    }
    let decision = match decided {
        Some(d @ Decision::Bound { .. }) => d,
        Some(Decision::Unbound) | None => {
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
    let Decision::Bound { note_id, stages } = decision else {
        return Ok(vars);
    };
    let budget = ctx.admitter.budget();
    for stage in stages {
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

/// `cv intake retry`'s target (plan intake-stage-jobs WP-5), read without writing: `None` when
/// `path` is not an indexed, in-scope intake note; else the note's bound id (`Some(None)`: no id
/// yet, so no rows). The daemon clears the id's rows and enqueues the admitting action in one
/// transaction ([`cv_state::StateDb::enqueue_clearing_outcomes`]).
pub(crate) fn retry_target(
    db: &StateDb,
    reader: &cv_index::Reader,
    path: &str,
) -> anyhow::Result<Option<Option<NoteId>>> {
    if !crate::note_facts::in_scope(path) {
        return Ok(None);
    }
    let q = reader.query();
    if q.file(path)?.is_none() || crate::note_facts::intake_kind(&q.props(path)?).is_none() {
        return Ok(None);
    }
    Ok(Some(cv_state::IntakeRead::live_note_id(db, path)?))
}

/// Clears every recorded stage outcome of the intake note at `path` ([`retry_target`]), so its
/// exhausted stages read admissible again; returns how many rows went, or `None` (nothing
/// cleared) when `path` is not an intake note. It decides and admits nothing: the caller admits
/// through [`admit_for`] (the `clip-auto-file` action's `intake_admit` step).
#[cfg(test)]
pub(crate) fn clear_for_retry(
    db: &mut StateDb,
    reader: &cv_index::Reader,
    path: &str,
) -> anyhow::Result<Option<usize>> {
    Ok(match retry_target(db, reader, path)? {
        None => None,
        Some(None) => Some(0),
        Some(Some(id)) => Some(db.clear_stage_outcomes(id, None)?),
    })
}

/// The read handles one decision needs, opened once per caller (the sweep opens them once per
/// sweep).
pub(crate) struct Facts {
    /// The fact source (the index, `search.db` when it opens, the pass's channel lookup).
    source: FactSource,
    /// The one snapshot of the active stage jobs (`(stage action, note id)` of every queued job
    /// and every running job not of the action running the step), taken at open.
    active: BTreeSet<(String, NoteId)>,
}

impl Facts {
    pub(crate) fn open(ctx: &StepCtx<'_>) -> Result<Self, StepError> {
        Ok(Self {
            source: FactSource::new(
                ctx.index()?,
                ctx.search
                    .and_then(|s| cv_search::IndexedHashes::open_read_only(s.path()).ok()),
            ),
            active: snapshot_active(ctx)?,
        })
    }

    pub(crate) fn reader(&self) -> &cv_index::Reader {
        self.source.reader()
    }
}

/// The one snapshot of the active stage jobs (two queue listings, whatever the number of notes
/// and stages; plan intake-stage-jobs WP-5 scope 6, A11). A job that starts or ends after it is
/// judged by the snapshot; the next decision sees it.
fn snapshot_active(ctx: &StepCtx<'_>) -> Result<BTreeSet<(String, NoteId)>, StepError> {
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
                if let Some(id) = crate::runner::note_of_resource_key(k) {
                    set.insert((action.to_owned(), id));
                }
            }
        }
    }
    Ok(set)
}

/// One intake note's admission decision.
#[derive(Debug, Clone)]
pub(crate) enum Decision {
    /// The note has no bound id yet: nothing is decided for it (the admit loop binds it first).
    Unbound,
    /// The note's bound id and the stages to admit for it now.
    Bound { note_id: NoteId, stages: Vec<Stage> },
}

/// The decision for the note at `path` (`None`: not an intake note). The state lock is released
/// before the caller admits (the seam takes it).
pub(crate) fn decide(
    ctx: &StepCtx<'_>,
    facts: &Facts,
    path: &str,
) -> Result<Option<Decision>, StepError> {
    let db = ctx.state();
    let env = facts.source.env(ctx.vault_root, ctx.config, Some(&*db));
    let view = note_view(&env, path).map_err(|e| StepError::failed(format!("facts: {e}")))?;
    let Some(view) = view else {
        return Ok(None);
    };
    let Some(note_id) = view.note_id else {
        return Ok(Some(Decision::Unbound));
    };
    let states = view.states(attempt_cap(ctx.config));
    let active: Vec<Stage> = states
        .iter()
        .map(|(s, _)| *s)
        .filter(|s| facts.active.contains(&(s.action_id().to_owned(), note_id)))
        .collect();
    let stages = admissible_now(&states, ctx.config, &db, &active)
        .map_err(|e| StepError::failed(format!("admission: {e}")))?;
    Ok(Some(Decision::Bound { note_id, stages }))
}

/// `intake_admit` outcome vars (also [`admit_for`]'s count).
#[derive(Debug, Default, Serialize)]
pub(crate) struct Admitted {
    pub(crate) admitted: u64,
    pub(crate) duplicate: u64,
    pub(crate) deferred: u64,
}
