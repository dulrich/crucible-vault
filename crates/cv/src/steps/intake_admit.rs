//! `intake_admit` (plan `intake-stage-jobs` WP-4): admits, through the runner's stage seam
//! ([`super::StageAdmitter`]), the stage action ([`Stage::action_id`]) of every stage the stage
//! model reads admissible for the run's note now. The decision is
//! [`crate::note_facts::admissible_now`], the one the runner's stage guard makes: pending, or
//! unfinished or failed below [`ATTEMPT_CAP`], with its hard prerequisites done or skipped, and
//! Index under the soft rule. `held` is read from breaker state; `active` is the stages of this
//! note whose job is queued or running (found by the `note-id::` resource key on jobs of the
//! stage's action), never counting the job that runs this very step.
//!
//! No step params. It calls no service and records no stage outcome. A note that is not an
//! intake note, or has no bound id, is a no-op; a refused admission (a disarmed or missing stage
//! action) is logged and skipped. Outcome vars: `admitted` (new jobs), `duplicate` (already
//! queued or running).

use cv_actions::{ConfigSet, StepKind};
use cv_ingest::stage::Stage;
use cv_state::{JobStatus, ListQuery, StateDb};
use serde::Serialize;

use super::{Admission, StepCtx, StepError, StepModule, StepOutcome};
use crate::note_facts::{ATTEMPT_CAP, FactEnv, admissible_now, note_view};

/// The `intake_admit` step.
pub(crate) struct IntakeAdmit;

impl StepModule for IntakeAdmit {
    type Params = ();

    fn parse(kind: StepKind, t: &toml::Table, _config: &ConfigSet) -> Result<(), String> {
        super::no_params(kind, t)
    }

    fn run((): (), ctx: &mut StepCtx<'_>) -> Result<StepOutcome, StepError> {
        let mut vars = Vars::default();
        let mut out = StepOutcome::default();
        let Some(path) = ctx.context.active_path.clone() else {
            out.set_vars(&vars);
            return Ok(out);
        };
        for stage in decide(ctx, &path)? {
            match ctx
                .admitter
                .admit_stage(stage.action_id(), &path, serde_json::Map::new())
            {
                Ok(Admission::Inserted(_)) => vars.admitted += 1,
                Ok(Admission::Duplicate(_)) => vars.duplicate += 1,
                Err(e) => tracing::info!(
                    stage = stage.as_str(),
                    error = %e,
                    "intake_admit: stage not admitted; skipped"
                ),
            }
        }
        out.set_vars(&vars);
        Ok(out)
    }
}

/// The stages to admit for the note at `path` (empty: not an intake note, or no bound id). The
/// state lock is released before the caller admits (the seam takes it).
fn decide(ctx: &StepCtx<'_>, path: &str) -> Result<Vec<Stage>, StepError> {
    let reader = ctx.index()?;
    let indexed = ctx
        .search
        .and_then(|s| cv_search::IndexedHashes::open_read_only(s.path()).ok());
    let db = ctx.state();
    let env = FactEnv {
        vault: ctx.vault_root,
        config: ctx.config,
        reader: &reader,
        state: Some(&*db),
        indexed: indexed.as_ref(),
    };
    let view = note_view(&env, path).map_err(|e| StepError::failed(format!("facts: {e}")))?;
    let Some(view) = view else {
        return Ok(Vec::new());
    };
    let Some(note_id) = view.note_id else {
        return Ok(Vec::new());
    };
    let states = view.states(ATTEMPT_CAP);
    let active = active_stages(&db, &states, note_id, &ctx.action.id)?;
    admissible_now(&states, ctx.config, &db, &active)
        .map_err(|e| StepError::failed(format!("admission: {e}")))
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

/// `intake_admit` outcome vars.
#[derive(Debug, Default, Serialize)]
struct Vars {
    admitted: u64,
    duplicate: u64,
}
