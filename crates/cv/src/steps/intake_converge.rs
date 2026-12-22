//! `intake_converge` (plan `intake-stage-jobs` WP-5): the convergence sweep. Selects every intake
//! note inside the note-dated window ([`crate::note_facts::windowed_candidates`]: `created`, else
//! the day-folder date, never a file time; `pipelines.toml` `[intake_converge] window_days`) and
//! runs the one admit loop ([`super::intake_admit::admit_with`]) for each note with an admissible
//! stage. The decision is the one the stage guard and `intake_admit` make, under the configured
//! attempt cap, so an exhausted stage is never admitted and a breaker closing revives nothing.
//!
//! **Nothing to do, nothing written.** A note with a bound id and no admissible stage is skipped
//! before any writer call; only an unbound intake note is bound (through the writer) and then
//! decided.
//!
//! **Budget.** `[intake_converge] model_budget` caps the model-stage jobs ([`is_model_stage`])
//! inserted per sweep. The counter is the runner's [`SweepBudget`] (reached through
//! [`super::StageAdmitter::budget`]): each sweep resets it; the sweep's own model-stage
//! admissions and those of the stage jobs of every note the sweep inserted a job for draw on it,
//! until the next sweep. Only insertions count (a duplicate is free). The check, the insertion
//! and the count happen under the budget lock (lock order: budget, then state), so two
//! concurrent admissions cannot both take the last unit. A spent budget defers the stage; the
//! next sweep admits it.
//!
//! **Fairness.** Candidates run in path order, rotated to start at the first note the previous
//! sweep deferred for budget: notes whose stages are already queued cost nothing (duplicates),
//! and the notes a spent budget skipped come first next time.
//!
//! No step params. Outcome vars: `candidates` (in-window notes), `notes` (notes with an
//! insertion), `admitted`, `duplicate`, `deferred`.

use std::collections::BTreeSet;

use cv_actions::{ConfigSet, StepKind};
use cv_ingest::stage::Stage;
use cv_protocol::NoteId;
use serde::Serialize;

use super::intake_admit::{Decision, Facts, admit_with, decide};
use super::{StepCtx, StepError, StepModule, StepOutcome};
use crate::note_facts::{window_start, windowed_candidates};

/// The `intake_converge` step.
pub(crate) struct IntakeConverge;

/// The stages whose job calls a model (the budgeted ones).
#[must_use]
pub(crate) fn is_model_stage(s: Stage) -> bool {
    matches!(
        s,
        Stage::ImageDescribe | Stage::TranscriptRefine | Stage::Enrich
    )
}

/// The runner's sweep budget (one per runner, behind a mutex).
#[derive(Debug, Default)]
pub struct SweepBudget {
    remaining: u32,
    /// Notes the current sweep inserted a job for: their stage jobs' model stages draw on the
    /// budget until the next sweep begins.
    started: BTreeSet<NoteId>,
    /// Where the next sweep starts (the first note deferred for budget).
    resume_at: Option<String>,
}

impl SweepBudget {
    /// A new sweep: `limit` units, no sweep-started note (D40 Decision 5: a note draws on the
    /// budget "until the next sweep"), and the previous sweep's resume point (taken).
    pub(crate) fn begin(&mut self, limit: u32) -> Option<String> {
        self.remaining = limit;
        self.started.clear();
        self.resume_at.take()
    }

    pub(crate) fn has_room(&self) -> bool {
        self.remaining > 0
    }

    pub(crate) fn spend(&mut self) {
        self.remaining = self.remaining.saturating_sub(1);
    }

    pub(crate) fn started(&self, note: NoteId) -> bool {
        self.started.contains(&note)
    }

    pub(crate) fn start(&mut self, note: NoteId) {
        self.started.insert(note);
    }

    fn defer_from(&mut self, path: &str) {
        if self.resume_at.is_none() {
            self.resume_at = Some(path.to_owned());
        }
    }
}

/// Outcome vars.
#[derive(Debug, Default, Serialize)]
struct Swept {
    candidates: u64,
    notes: u64,
    admitted: u64,
    duplicate: u64,
    deferred: u64,
}

impl StepModule for IntakeConverge {
    type Params = ();

    fn hub_only(_: StepKind) -> bool {
        true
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
        let cfg = ctx.config.pipelines().intake_converge.clone();
        let facts = Facts::open(ctx)?;
        let since = window_start(crate::now_ms(), cfg.window_days);
        let mut paths = windowed_candidates(facts.reader(), ctx.config, since)
            .map_err(|e| StepError::failed(format!("candidates: {e}")))?;
        let budget = ctx.admitter.budget();
        let resume = budget.and_then(|b| crate::sync::lock(b).begin(cfg.model_budget));
        if let Some(at) = resume {
            let k = paths.partition_point(|p| p.as_str() < at.as_str());
            paths.rotate_left(k);
        }
        let mut vars = Swept {
            candidates: paths.len() as u64,
            ..Swept::default()
        };
        for path in &paths {
            let decided = match decide(ctx, &facts, path) {
                Ok(Some(d)) => d,
                Ok(None) => continue,
                Err(e) => {
                    tracing::warn!(path, error = %e, "intake_converge: note not decided; skipped");
                    continue;
                }
            };
            if matches!(&decided, Decision::Bound { stages, .. } if stages.is_empty()) {
                continue;
            }
            match admit_with(ctx, path, Some(decided), true) {
                Ok(a) => {
                    vars.notes += u64::from(a.admitted > 0);
                    vars.admitted += a.admitted;
                    vars.duplicate += a.duplicate;
                    vars.deferred += a.deferred;
                    if a.deferred > 0
                        && let Some(b) = budget
                    {
                        crate::sync::lock(b).defer_from(path);
                    }
                }
                Err(e) => {
                    tracing::warn!(path, error = %e, "intake_converge: note not admitted; skipped");
                }
            }
        }
        tracing::info!(
            candidates = vars.candidates,
            notes = vars.notes,
            admitted = vars.admitted,
            deferred = vars.deferred,
            "intake_converge: sweep done"
        );
        let mut out = StepOutcome::default();
        out.set_vars(&vars);
        Ok(out)
    }
}
