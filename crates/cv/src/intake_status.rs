//! The read side of the intake stage model on the wire (plan `intake-stage-jobs` WP-7): one
//! note's stage states and what each unsettled stage's job is doing (`note_stages`), the typed
//! stage states `cv intake list` carries per linked note (rendered by `jobs::render`), and the
//! `cv status` intake aggregates.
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
};
use cv_state::{Activity, JobActivity};

use crate::note_facts::{self, FactEnv, NoteView};

/// A note's stage states on the wire.
#[must_use]
pub fn states_wire(view: &NoteView, states: &[(Stage, State)]) -> NoteStageStates {
    NoteStageStates {
        id: view.note_id,
        kind: view.kind(),
        stages: states
            .iter()
            .map(|(stage, s)| NoteStage {
                stage: *stage,
                state: s.clone(),
            })
            .collect(),
    }
}

/// What `stage`'s job for note `note_id` is doing, from the queue's activity snapshot.
#[must_use]
pub fn stage_now(stage: Stage, note_id: Option<NoteId>, jobs: &[JobActivity]) -> StageNow {
    let Some(id) = note_id else {
        return StageNow::Idle;
    };
    let job_type = crate::runner::action_job_type(stage.action_id());
    let key = crate::runner::note_resource_key(id);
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
    note_id: Option<NoteId>,
    jobs: &[JobActivity],
) -> Vec<StageActivity> {
    states
        .iter()
        .filter(|(_, s)| !s.is_settled())
        .map(|(stage, _)| StageActivity {
            stage: *stage,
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

/// One unfinished note in the window: its id and every stage state (finished notes are dropped).
#[derive(Debug, Clone)]
pub struct OpenNote {
    /// The live note id.
    pub note_id: Option<NoteId>,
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
                State::Exhausted { .. } => exhausted = true,
                State::Failed { .. } => failed = true,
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

/// The `cv status` intake line's cached window pass (plan tn-review-2026-11-28-remediation
/// WP-R5, A15): the unfinished notes of the last pass and when it ran. A reader never waits for
/// a pass: [`IntakeCache::read`] clones the cached notes out under a short lock and claims the
/// one refresh when they are stale; [`IntakeCache::refresh`] runs the claimed pass with no lock
/// held and swaps the result in. A failed pass is logged and the previous notes stay served
/// (their `age_secs` keeps growing).
#[derive(Debug, Default)]
pub struct IntakeCache {
    slot: std::sync::Mutex<Option<(std::time::Instant, std::sync::Arc<Vec<OpenNote>>)>>,
    refreshing: std::sync::atomic::AtomicBool,
}

/// A cached pass: when it ran and its unfinished notes.
pub type CachedPass = (std::time::Instant, std::sync::Arc<Vec<OpenNote>>);

impl IntakeCache {
    /// The cached pass and whether this caller now owns its refresh (`true` when the pass is
    /// missing or older than `ttl` and no refresh is in flight; the caller must then call
    /// [`IntakeCache::refresh`]).
    pub fn read(&self, ttl: std::time::Duration) -> (Option<CachedPass>, bool) {
        let cached = crate::sync::lock(&self.slot).clone();
        let stale = cached.as_ref().is_none_or(|(at, _)| at.elapsed() >= ttl);
        let claimed = stale
            && !self
                .refreshing
                .swap(true, std::sync::atomic::Ordering::AcqRel);
        (cached, claimed)
    }

    /// Runs the claimed refresh `pass` (no lock held while it runs), stores its notes, and
    /// releases the claim (also when `pass` panics). A failed pass keeps the previous notes.
    pub fn refresh(&self, pass: impl FnOnce() -> Result<Vec<OpenNote>, String>) {
        struct Release<'a>(&'a std::sync::atomic::AtomicBool);
        impl Drop for Release<'_> {
            fn drop(&mut self) {
                self.0.store(false, std::sync::atomic::Ordering::Release);
            }
        }
        let _release = Release(&self.refreshing);
        match pass() {
            Ok(notes) => {
                *crate::sync::lock(&self.slot) =
                    Some((std::time::Instant::now(), std::sync::Arc::new(notes)));
            }
            Err(e) => {
                tracing::warn!(error = %e, "intake status pass failed; the previous pass is served");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cv_ingest::stage::NOT_PURCHASED;

    fn job(stage: Stage, note: u64, activity: Activity) -> JobActivity {
        JobActivity {
            job_type: crate::runner::action_job_type(stage.action_id()),
            resource_keys: vec![crate::runner::note_resource_key(NoteId(note))],
            activity,
        }
    }

    fn note(id: u64, states: &[(Stage, State)]) -> OpenNote {
        OpenNote {
            note_id: Some(NoteId(id)),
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
                    (Stage::Enrich, State::Failed { attempts: 1 }),
                    (Stage::Index, State::Pending),
                ],
            ),
            note(
                5,
                &[
                    (Stage::Enrich, State::Exhausted { attempts: 3 }),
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
    /// it is no open note, and it counts nowhere.
    #[test]
    fn not_purchased_note_counts_as_finished() {
        let closed = vec![
            (Stage::Localize, State::Done),
            (
                Stage::Enrich,
                State::Skipped {
                    reason: NOT_PURCHASED.into(),
                },
            ),
            (
                Stage::Index,
                State::Skipped {
                    reason: NOT_PURCHASED.into(),
                },
            ),
        ];
        assert!(is_finished(&closed));
        assert!(activity(&closed, Some(NoteId(1)), &[]).is_empty());
        let s = aggregate(&[note(1, &closed)], &[], 7);
        assert_eq!(
            render_line(Some(&s)).unwrap(),
            "intake: nothing open (7d window)\n"
        );
        let open = vec![
            (Stage::Localize, State::Done),
            (Stage::Enrich, State::Failed { attempts: 2 }),
            (Stage::Index, State::Pending),
        ];
        assert!(!is_finished(&open));
        assert_eq!(
            stage_now(
                Stage::Enrich,
                Some(NoteId(1)),
                &[job(Stage::Enrich, 1, Activity::Running)]
            ),
            StageNow::Running
        );
    }

    /// Plan tn-review-2026-11-28-remediation WP-R5 (A15): a `status` read during a refresh
    /// returns the previous pass at once (no claim, no wait) while the refresh is held on a gate
    /// the test controls; the refresh then swaps its notes in, and a failed refresh keeps them.
    #[test]
    fn a_read_during_a_refresh_answers_the_previous_pass() {
        use std::sync::{Arc, mpsc};
        use std::time::Duration;
        let note = |id| OpenNote {
            note_id: Some(NoteId(id)),
            states: vec![(Stage::Index, State::Pending)],
        };
        let cache = Arc::new(IntakeCache::default());
        let (cached, claimed) = cache.read(Duration::ZERO);
        assert!(
            cached.is_none() && claimed,
            "cold: the caller owns the first pass"
        );
        cache.refresh(|| Ok(vec![note(1)]));
        // TTL zero: every read is stale; the first claims the refresh, which blocks on `gate`.
        let (cached, claimed) = cache.read(Duration::ZERO);
        assert!(claimed);
        assert_eq!(cached.unwrap().1[0].note_id, Some(NoteId(1)));
        let (gate, wait) = mpsc::channel::<()>();
        let (started, running) = mpsc::channel::<()>();
        let c = Arc::clone(&cache);
        let refresh = std::thread::spawn(move || {
            c.refresh(|| {
                started.send(()).unwrap();
                wait.recv().unwrap();
                Ok(vec![note(2)])
            });
        });
        running.recv().unwrap();
        // The refresh is in flight and holds no lock: this read answers the previous pass.
        let (cached, claimed) = cache.read(Duration::ZERO);
        assert!(!claimed, "one refresh at a time");
        assert_eq!(cached.unwrap().1[0].note_id, Some(NoteId(1)));
        gate.send(()).unwrap();
        refresh.join().unwrap();
        let (cached, claimed) = cache.read(Duration::ZERO);
        assert!(claimed);
        assert_eq!(cached.unwrap().1[0].note_id, Some(NoteId(2)));
        cache.refresh(|| Err("index gone".into()));
        let (cached, _) = cache.read(Duration::ZERO);
        assert_eq!(
            cached.unwrap().1[0].note_id,
            Some(NoteId(2)),
            "a failed pass keeps the last"
        );
    }
}
