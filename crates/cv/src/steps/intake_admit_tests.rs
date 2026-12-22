//! `intake_admit` tests (plan intake-stage-jobs WP-4): the example config over a synthetic temp
//! vault + index and a temp `state.db`; a recording admitter stands in for the runner's seam.

use std::collections::BTreeSet;
use std::sync::Mutex;

use cv_actions::{ConfigSet, Step};
use cv_ingest::stage::Stage;
use cv_state::ServiceFailureKind;
use cv_vault::test_support::LiveFixture;
use serde_json::{Map, Value};

use super::stage_record::{Env, Happened, record};
use super::testkit::{StepEnv, active, config_of};
use super::{Admission, StageAdmitter, StepOutcome, execute};

/// Records every admission; refuses the actions in `refuse` (a disarmed stage action).
#[derive(Default)]
struct Admitted {
    calls: Mutex<Vec<String>>,
    refuse: BTreeSet<&'static str>,
}

impl StageAdmitter for Admitted {
    fn admit_stage(&self, id: &str, _: &str, _: Map<String, Value>) -> Result<Admission, String> {
        if self.refuse.contains(id) {
            return Err(format!("action {id:?} is not armed"));
        }
        let mut v = self.calls.lock().unwrap();
        v.push(id.to_owned());
        Ok(Admission::Inserted(format!("job-{}", v.len())))
    }
}

impl Admitted {
    fn stages(&self) -> BTreeSet<Stage> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|a| Stage::ALL.into_iter().find(|s| s.action_id() == a).unwrap())
            .collect()
    }
}

fn example() -> ConfigSet {
    let ex = |n: &str| -> String {
        std::fs::read_to_string(format!(
            "{}/../../config/examples/{n}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    };
    let files: Vec<(&str, String)> = [
        "actions.toml",
        "kinds.toml",
        "captures.toml",
        "agents.toml",
        "providers.toml",
    ]
    .into_iter()
    .map(|n| (n, ex(n)))
    .collect();
    let refs: Vec<(&str, &str)> = files.iter().map(|(n, s)| (*n, s.as_str())).collect();
    config_of(&refs)
}

const YT: &str = "Clips/v.md";
const CLIP: &str = "Clippings/c.md";

/// A fresh YouTube clip (long transcript, not filed).
fn youtube() -> String {
    let words = "word ".repeat(400);
    format!(
        "---\nsource: https://www.youtube.com/watch?v=dQw4w9WgXcQ\n---\n## Transcript\n\n{words}\n"
    )
}

/// A plain web clip in the clipper inbox.
fn plain_clip() -> String {
    "---\nsource: https://nowhere.example/a\n---\nSome clipped text.\n".to_owned()
}

struct Fx {
    env: StepEnv,
    path: &'static str,
}

fn fx(path: &'static str, text: &str) -> Fx {
    let config = example();
    let action = config.armed("stage-file").unwrap().clone();
    let env = StepEnv::new(LiveFixture::new([(path, text.to_owned())]), config, action);
    env.state.lock().unwrap().note_id_bind(path).unwrap();
    Fx { env, path }
}

impl Fx {
    /// Runs `intake_admit` on the note under `admitter`.
    fn admit(&self, admitter: &Admitted) -> StepOutcome {
        let step = Step::from_table("type = \"intake_admit\"".parse().unwrap()).unwrap();
        let context = active(self.path);
        let mut ctx = self.env.ctx();
        ctx.context = &context;
        ctx.admitter = admitter;
        execute(&step, &mut ctx).unwrap()
    }

    fn admitted(&self) -> BTreeSet<Stage> {
        let a = Admitted::default();
        self.admit(&a);
        a.stages()
    }

    /// Settles `stage` by a recorded skip (as a stage body's precondition no-op would).
    fn settle(&self, stage: Stage) {
        let env = Env {
            state: &self.env.state,
            vault: &self.env.fx.vault,
            index_db: &self.env.fx.index_db,
            search_db: None,
            config: &self.env.config,
        };
        let skip = Happened::Ok {
            skip: Some("test".into()),
        };
        record(&env, &active(self.path), stage, &skip).unwrap();
    }

    fn settle_all_but(&self, keep: &[Stage]) {
        for s in Stage::ALL {
            if !keep.contains(&s) {
                self.settle(s);
            }
        }
    }

    fn states(&self) -> Vec<(Stage, cv_ingest::stage::State)> {
        let reader = cv_index::Reader::open_current(&self.env.fx.index_db).unwrap();
        let db = self.env.state.lock().unwrap();
        let source = crate::note_facts::FactSource::new(reader, None);
        let fe = source.env(&self.env.fx.vault, &self.env.config, Some(&*db));
        let v = crate::note_facts::note_view(&fe, self.path)
            .unwrap()
            .unwrap();
        v.states(crate::note_facts::attempt_cap(&self.env.config))
    }

    fn open_breaker(&self, svc: &str) {
        let mut db = self.env.state.lock().unwrap();
        for _ in 0..3 {
            db.report_service_failure(svc, ServiceFailureKind::Timeout, "down", None, 1)
                .unwrap();
        }
    }
}

fn set(stages: &[Stage]) -> BTreeSet<Stage> {
    stages.iter().copied().collect()
}

/// A fresh YouTube clip: filing and the stages with no unsettled hard prerequisite are admitted;
/// Localize and tidy wait on filing, and Index waits while others progress.
#[test]
fn a_fresh_youtube_clip_admits_its_admissible_stages() {
    let f = fx(YT, &youtube());
    let a = Admitted::default();
    let out = f.admit(&a);
    let got = a.stages();
    assert!(got.contains(&Stage::AutoFile), "{got:?}");
    assert!(got.contains(&Stage::YtMetadata), "{got:?}");
    for blocked in [Stage::Localize, Stage::Enrich, Stage::Index] {
        assert!(!got.contains(&blocked), "{blocked:?} admitted: {got:?}");
    }
    assert_eq!(out.vars["admitted"], Value::from(got.len()));
    assert_eq!(out.vars["duplicate"], Value::from(0));
}

/// A plain web clip requires no Enrich: it is never admitted, and Finalize reads settled (no
/// tracker row to tick) with every other stage settled and no enrich job.
#[test]
fn a_plain_clip_is_finalized_without_an_enrich_stage() {
    let f = fx(CLIP, &plain_clip());
    let got = f.admitted();
    assert!(got.contains(&Stage::AutoFile), "{got:?}");
    assert!(!got.contains(&Stage::Enrich), "{got:?}");
    let states = f.states();
    assert!(
        states.iter().all(|(s, _)| *s != Stage::Enrich),
        "{states:?}"
    );
    f.settle_all_but(&[Stage::Finalize]);
    assert!(f.admitted().is_empty());
    let finalize = f.states().into_iter().find(|(s, _)| *s == Stage::Finalize);
    assert!(
        finalize.as_ref().is_some_and(|(_, st)| st.is_settled()),
        "{finalize:?}"
    );
}

/// Every stage settled: nothing is admitted.
#[test]
fn a_finished_note_admits_nothing() {
    let f = fx(YT, &youtube());
    f.settle_all_but(&[]);
    let a = Admitted::default();
    let out = f.admit(&a);
    assert!(a.stages().is_empty(), "{:?}", a.stages());
    assert_eq!(out.vars["admitted"], Value::from(0));
}

/// A refused admission (disarmed stage action) is skipped; the step still succeeds and the other
/// stages are admitted.
#[test]
fn a_disarmed_stage_action_is_skipped() {
    let f = fx(YT, &youtube());
    let a = Admitted {
        refuse: BTreeSet::from(["stage-yt-metadata"]),
        ..Admitted::default()
    };
    let out = f.admit(&a);
    let got = a.stages();
    assert!(!got.contains(&Stage::YtMetadata));
    assert!(got.contains(&Stage::AutoFile), "{got:?}");
    assert_eq!(out.vars["admitted"], Value::from(got.len()));
}

/// Index is admitted last: held back while another stage can progress, admitted once the rest
/// are settled, or when what is left waits behind an open breaker (only that stage waits; the
/// others are admitted).
#[test]
fn index_waits_for_progressing_stages_but_not_for_an_open_breaker() {
    let f = fx(YT, &youtube());
    f.settle_all_but(&[Stage::YtMetadata, Stage::Index]);
    let got = f.admitted();
    assert_eq!(got, set(&[Stage::YtMetadata]), "Index waits on YtMetadata");
    f.open_breaker(cv_providers::web::youtube::SERVICE);
    let got = f.admitted();
    assert_eq!(
        got,
        set(&[Stage::YtMetadata, Stage::Index]),
        "a held stage no longer holds Index back"
    );
    f.settle(Stage::YtMetadata);
    assert_eq!(f.admitted(), set(&[Stage::Index]));
}

/// A note that is not an intake note, and one with no bound id, are no-ops.
#[test]
fn a_non_intake_or_unbound_note_is_a_no_op() {
    for (path, text, bind) in [
        ("Notes/n.md", "plain\n".to_owned(), true),
        (YT, youtube(), false),
    ] {
        let config = example();
        let action = config.armed("stage-file").unwrap().clone();
        let env = StepEnv::new(LiveFixture::new([(path, text)]), config, action);
        if bind {
            env.state.lock().unwrap().note_id_bind(path).unwrap();
        }
        let f = Fx { env, path };
        assert!(f.admitted().is_empty(), "{path}");
    }
}

/// `cv intake retry`'s clear (WP-5): a path that is not an intake note clears nothing (its rows
/// stay); an intake note with nothing recorded clears nothing, and admission then takes only what
/// is admissible.
#[test]
fn a_retry_clear_refuses_non_intake_notes_and_clears_nothing_unrecorded() {
    let note = "Notes/n.md";
    let config = example();
    let action = config.armed("stage-file").unwrap().clone();
    let env = StepEnv::new(
        LiveFixture::new([(note, "plain\n".to_owned()), (YT, youtube())]),
        config,
        action,
    );
    let id = {
        let mut db = env.state.lock().unwrap();
        db.note_id_bind(YT).unwrap();
        let id = db.note_id_bind(note).unwrap();
        db.upsert_stage_outcome(&cv_state::StageOutcomeRow {
            note_id: id,
            stage: Stage::Enrich,
            outcome: cv_ingest::stage::OutcomeKind::Failed,
            reason: "x".into(),
            attempts: 9,
            fingerprint: "v1:x".into(),
            first_ms: 1,
            updated_ms: 1,
        })
        .unwrap();
        id
    };
    let reader = cv_index::Reader::open_current(&env.fx.index_db).unwrap();
    for p in [note, "Missing/m.md", "_custom/t.md"] {
        let r = super::intake_admit::clear_for_retry(&mut env.state.lock().unwrap(), &reader, p);
        assert_eq!(r.unwrap(), None, "{p}");
    }
    assert_eq!(
        env.state
            .lock()
            .unwrap()
            .stage_outcomes_for(&[id])
            .unwrap()
            .len(),
        1,
        "nothing cleared"
    );
    let f = Fx { env, path: YT };
    let before = f.admitted();
    let r = super::intake_admit::clear_for_retry(&mut f.env.state.lock().unwrap(), &reader, YT);
    assert_eq!(r.unwrap(), Some(0));
    assert_eq!(f.admitted(), before, "only what was admissible");
    assert!(!before.contains(&Stage::Index), "{before:?}");
}

/// Carried WP-4 clause: Index runs again after a late stage lands. Index reads done once the note
/// is indexed; a later stage then changes the note, Index reads stale, and admission takes
/// `stage-index` again.
#[test]
fn index_runs_again_after_a_late_stage_lands() {
    let f = fx(CLIP, &plain_clip());
    f.settle_all_but(&[Stage::Index]);
    let search = cv_search::SearchDb::new(f.env.fx.root().join("search.db"));
    // `search_upsert` blocks on the ambient runtime from this (non-worker) thread.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let _rt = rt.enter();
    let context = active(CLIP);
    let run = |kind: &str, admitter: &Admitted| {
        let step = Step::from_table(format!("type = \"{kind}\"").parse().unwrap()).unwrap();
        let mut ctx = f.env.ctx();
        ctx.context = &context;
        ctx.search = Some(&search);
        ctx.admitter = admitter;
        execute(&step, &mut ctx).unwrap()
    };
    let admitted = |run: &dyn Fn(&str, &Admitted) -> StepOutcome| {
        let a = Admitted::default();
        run("intake_admit", &a);
        a.stages()
    };
    assert_eq!(admitted(&run), set(&[Stage::Index]), "not indexed yet");
    run("search_upsert", &Admitted::default());
    assert!(admitted(&run).is_empty(), "Index reads done");
    // A late stage lands and changes the note's body.
    f.env.fx.write(
        CLIP,
        plain_clip().replace("Some clipped", "Enriched clipped"),
    );
    assert_eq!(admitted(&run), set(&[Stage::Index]), "Index reads stale");
}

/// Plan multi-host-replica WP-4: a conflict copy keeps its original's `source`, and is no intake
/// note: nothing is admitted, no retry target, no window candidate. A blank key is no mark.
#[test]
fn a_conflict_copy_is_no_intake_note() {
    let marked = |value: &str| {
        format!(
            "---\nsource: https://nowhere.example/a\ncreated: 2026-12-01\nconflict-of:{value}\n---\nText.\n"
        )
    };
    for (value, copy) in [
        (" \"[[c]]\"", true),
        (" x", true),
        ("", false),
        (" \" \"", false),
    ] {
        let f = fx(CLIP, &marked(value));
        assert_eq!(f.admitted().is_empty(), copy, "{value:?}");
        let reader = cv_index::Reader::open_current(&f.env.fx.index_db).unwrap();
        let db = f.env.state.lock().unwrap();
        let target = super::intake_admit::retry_target(&db, &reader, CLIP).unwrap();
        assert_eq!(target.is_none(), copy, "{value:?}");
        let window = crate::note_facts::windowed_candidates(&reader, &f.env.config, 0).unwrap();
        assert_eq!(window.is_empty(), copy, "{value:?}");
        let source = crate::note_facts::FactSource::new(reader, None);
        let env = source.env(&f.env.fx.vault, &f.env.config, Some(&*db));
        let view = crate::note_facts::note_view(&env, CLIP).unwrap();
        assert_eq!(view.is_none(), copy, "{value:?}");
    }
}
