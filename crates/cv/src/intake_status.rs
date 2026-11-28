//! The read side of the intake stage model on the wire (plan `intake-stage-jobs` WP-7): one
//! note's stage states and what each unsettled stage's job is doing (`note_stages`), the compact
//! stage summary `cv intake list` shows per linked note, and the `cv status` intake aggregates.
//!
//! Stage states come from [`crate::note_facts`] under [`note_facts::attempt_cap`] (the one stage
//! decision); the job activity is `state.db`'s own read-only claim verdict
//! ([`cv_state::StateReader::job_activity`]): a queued stage job waits for a service only when
//! its breaker gates the claim or it is service-deferred and its timer has not elapsed. A tag
//! alone, a free half-open probe, or a busy resource key is not waiting for a service.

use std::collections::BTreeMap;

use anyhow::Result;
use cv_ingest::stage::{Stage, State};
use cv_protocol::{
    IntakeStatus, NoteId, NoteStage, NoteStageStates, NoteStagesResult, StageActivity, StageNow,
    StageStateWire,
};
use cv_state::{Activity, JobActivity};

use crate::note_facts::{self, FactEnv, NoteView};

/// The model's [`State`] as its wire form (the one conversion).
#[must_use]
pub fn stage_wire(s: &State) -> StageStateWire {
    match s {
        State::Done => StageStateWire::Done,
        State::Pending => StageStateWire::Pending,
        State::Skipped(r) => StageStateWire::Skipped { reason: r.clone() },
        State::Unfinished => StageStateWire::Unfinished,
        State::Failed(n) => StageStateWire::Failed { attempts: *n },
        State::Exhausted(n) => StageStateWire::Exhausted { attempts: *n },
        State::Stuck => StageStateWire::Stuck,
    }
}

/// A note's stage states on the wire.
#[must_use]
pub fn states_wire(view: &NoteView, states: &[(Stage, State)]) -> NoteStageStates {
    NoteStageStates {
        id: view.note_id.and_then(|i| u64::try_from(i).ok()).map(NoteId),
        kind: view.kind().as_str().to_owned(),
        stages: states
            .iter()
            .map(|(stage, s)| NoteStage {
                stage: stage.as_str().to_owned(),
                state: stage_wire(s),
            })
            .collect(),
    }
}

/// What `stage`'s job for note `note_id` is doing, from the queue's activity snapshot.
#[must_use]
pub fn stage_now(stage: Stage, note_id: Option<i64>, jobs: &[JobActivity]) -> StageNow {
    let Some(id) = note_id else {
        return StageNow::Idle;
    };
    let job_type = format!("action:{}", stage.action_id());
    let key = format!("note-id::{id}");
    let mine = jobs
        .iter()
        .filter(|j| j.job_type == job_type && j.resource_keys.contains(&key));
    let mut best = StageNow::Idle;
    for j in mine {
        let now = match &j.activity {
            Activity::Running => return StageNow::Running,
            Activity::Claimable | Activity::Deferred => StageNow::Queued,
            Activity::WaitKey { blocker } => StageNow::WaitingKey {
                blocker: blocker.clone(),
            },
            Activity::WaitService { service } => StageNow::WaitingService {
                service: service.clone(),
            },
        };
        if best == StageNow::Idle {
            best = now;
        }
    }
    best
}

/// The activity of every unsettled stage, in stage order.
#[must_use]
pub fn activity(
    states: &[(Stage, State)],
    note_id: Option<i64>,
    jobs: &[JobActivity],
) -> Vec<StageActivity> {
    states
        .iter()
        .filter(|(_, s)| !s.is_settled())
        .map(|(stage, _)| StageActivity {
            stage: stage.as_str().to_owned(),
            now: stage_now(*stage, note_id, jobs),
        })
        .collect()
}

/// `note_stages` for `path`; `None` when it is not a live intake note.
pub fn note_stages(
    env: &FactEnv<'_>,
    path: &str,
    jobs: &[JobActivity],
) -> Result<Option<NoteStagesResult>> {
    let Some(view) = note_facts::note_view(env, path)? else {
        return Ok(None);
    };
    let states = view.states(note_facts::attempt_cap(env.config));
    Ok(Some(NoteStagesResult {
        states: states_wire(&view, &states),
        activity: activity(&states, view.note_id, jobs),
    }))
}

/// The compact summary `cv intake list` shows: settled over required, then the first open stage
/// and its state (`4/7 enrich=failed(2)`), or `7/7 done`.
#[must_use]
pub fn summary(states: &[(Stage, State)]) -> String {
    let settled = states.iter().filter(|(_, s)| s.is_settled()).count();
    let head = format!("{settled}/{}", states.len());
    match states.iter().find(|(_, s)| !s.is_settled()) {
        None => format!("{head} done"),
        Some((stage, s)) => format!("{head} {}={}", stage.as_str(), describe(s)),
    }
}

/// A state's short text (the `cv intake pending` naming).
fn describe(s: &State) -> String {
    match s {
        State::Skipped(r) => format!("skipped({r})"),
        State::Failed(n) => format!("failed({n})"),
        State::Exhausted(n) => format!("exhausted({n})"),
        other => other.as_str().to_owned(),
    }
}

/// One unfinished note in the window: its id and every stage state (finished notes are dropped).
#[derive(Debug, Clone)]
pub struct OpenNote {
    /// The live note id.
    pub note_id: Option<i64>,
    /// Its stage states.
    pub states: Vec<(Stage, State)>,
}

/// Every required stage done or skipped (a not-purchased closure included).
#[must_use]
pub fn is_finished(states: &[(Stage, State)]) -> bool {
    states.iter().all(|(_, s)| s.is_settled())
}

/// Every unfinished intake note dated at or after `since_ms` (the sweep's and `cv intake
/// pending`'s population).
pub fn open_notes(env: &FactEnv<'_>, since_ms: i64) -> Result<Vec<OpenNote>> {
    let cap = note_facts::attempt_cap(env.config);
    let mut out = Vec::new();
    for path in note_facts::windowed_candidates(env.reader, env.config, since_ms)? {
        let Some(view) = note_facts::note_view(env, &path)? else {
            continue;
        };
        let states = view.states(cap);
        if is_finished(&states) {
            continue;
        }
        out.push(OpenNote {
            note_id: view.note_id,
            states,
        });
    }
    Ok(out)
}

/// The `cv status` aggregates over `notes` with the queue's current `jobs`; a note counts once in
/// each condition it has.
#[must_use]
pub fn aggregate(notes: &[OpenNote], jobs: &[JobActivity], window_days: u32) -> IntakeStatus {
    let mut st = IntakeStatus {
        window_days,
        ..IntakeStatus::default()
    };
    for n in notes {
        let mut pending = false;
        let mut failed = false;
        let mut exhausted = false;
        let mut services: Vec<String> = Vec::new();
        for (stage, s) in &n.states {
            if s.is_settled() {
                continue;
            }
            let waiting = match stage_now(*stage, n.note_id, jobs) {
                StageNow::WaitingService { service } => Some(service),
                _ => None,
            };
            match s {
                State::Exhausted(_) => exhausted = true,
                State::Failed(_) => failed = true,
                _ => {}
            }
            match waiting {
                Some(svc) => {
                    if !services.contains(&svc) {
                        services.push(svc);
                    }
                }
                None => {
                    if matches!(s, State::Pending | State::Unfinished | State::Stuck) {
                        pending = true;
                    }
                }
            }
        }
        st.pending += u64::from(pending);
        st.failed += u64::from(failed);
        st.exhausted += u64::from(exhausted);
        for svc in services {
            *st.waiting.entry(svc).or_default() += 1;
        }
    }
    st
}

/// The `cv status` intake line, or `None` when the daemon sent none (an older daemon).
#[must_use]
pub fn render_line(s: Option<&IntakeStatus>) -> Option<String> {
    let s = s?;
    let waiting: u64 = s.waiting.values().sum();
    if s.pending == 0 && waiting == 0 && s.failed == 0 && s.exhausted == 0 {
        return Some(format!(
            "intake: nothing open ({}d window)\n",
            s.window_days
        ));
    }
    let by: BTreeMap<&String, &u64> = s.waiting.iter().collect();
    let by = if by.is_empty() {
        String::new()
    } else {
        let parts: Vec<String> = by.iter().map(|(k, v)| format!("{k} {v}")).collect();
        format!(" ({})", parts.join(", "))
    };
    Some(format!(
        "intake: {} pending, {waiting} waiting{by}, {} failed, {} exhausted ({}d window)\n",
        s.pending, s.failed, s.exhausted, s.window_days
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use cv_ingest::stage::NOT_PURCHASED;

    fn job(stage: Stage, note: i64, activity: Activity) -> JobActivity {
        JobActivity {
            job_type: format!("action:{}", stage.action_id()),
            resource_keys: vec![format!("note-id::{note}")],
            activity,
        }
    }

    fn note(id: i64, states: &[(Stage, State)]) -> OpenNote {
        OpenNote {
            note_id: Some(id),
            states: states.to_vec(),
        }
    }

    /// The `cv status` line: pending, waiting by two services, failed and exhausted; nothing
    /// open; an older daemon (no field) prints no line. A stage job behind a busy key or with a
    /// claimable tag is pending, never waiting for a service.
    #[test]
    fn status_line_golden() {
        let svc = |s: &str| Activity::WaitService { service: s.into() };
        let notes = vec![
            note(
                1,
                &[
                    (Stage::Localize, State::Done),
                    (Stage::Enrich, State::Pending),
                ],
            ),
            note(2, &[(Stage::Enrich, State::Pending)]),
            note(3, &[(Stage::YtMetadata, State::Pending)]),
            note(
                4,
                &[
                    (Stage::Enrich, State::Failed(1)),
                    (Stage::Index, State::Pending),
                ],
            ),
            note(
                5,
                &[
                    (Stage::Enrich, State::Exhausted(3)),
                    (Stage::Index, State::Stuck),
                ],
            ),
            note(6, &[(Stage::Enrich, State::Pending)]),
            note(7, &[(Stage::Enrich, State::Pending)]),
        ];
        let jobs = vec![
            job(Stage::Enrich, 2, svc("llm")),
            job(Stage::YtMetadata, 3, svc("youtube-api")),
            job(Stage::Enrich, 4, svc("llm")),
            job(
                Stage::Enrich,
                6,
                Activity::WaitKey {
                    blocker: "action:stage-localize".into(),
                },
            ),
            job(Stage::Enrich, 7, Activity::Claimable),
        ];
        let s = aggregate(&notes, &jobs, 14);
        assert_eq!(
            render_line(Some(&s)).unwrap(),
            "intake: 5 pending, 3 waiting (llm 2, youtube-api 1), 1 failed, 1 exhausted (14d window)\n"
        );
        assert_eq!(
            render_line(Some(&aggregate(&[], &jobs, 14))).unwrap(),
            "intake: nothing open (14d window)\n"
        );
        assert_eq!(render_line(None), None);
    }

    /// A note closed as not purchased (every stage skipped "not purchased" or done) is finished:
    /// its summary reads done, it is no open note, and it counts nowhere.
    #[test]
    fn not_purchased_note_counts_as_finished() {
        let closed = vec![
            (Stage::Localize, State::Done),
            (Stage::Enrich, State::Skipped(NOT_PURCHASED.into())),
            (Stage::Index, State::Skipped(NOT_PURCHASED.into())),
        ];
        assert!(is_finished(&closed));
        assert_eq!(summary(&closed), "3/3 done");
        assert!(activity(&closed, Some(1), &[]).is_empty());
        let s = aggregate(&[note(1, &closed)], &[], 7);
        assert_eq!(
            render_line(Some(&s)).unwrap(),
            "intake: nothing open (7d window)\n"
        );
        let open = vec![
            (Stage::Localize, State::Done),
            (Stage::Enrich, State::Failed(2)),
            (Stage::Index, State::Pending),
        ];
        assert!(!is_finished(&open));
        assert_eq!(summary(&open), "1/3 enrich=failed(2)");
        assert_eq!(
            stage_now(
                Stage::Enrich,
                Some(1),
                &[job(Stage::Enrich, 1, Activity::Running)]
            ),
            StageNow::Running
        );
    }
}
