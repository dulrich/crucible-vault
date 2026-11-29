//! `intake_converge` tests (plan intake-stage-jobs WP-5): the example config over a synthetic temp
//! vault + index and a temp `state.db`; a deduping, budget-carrying admitter stands in for the
//! runner's seam (a second admission of the same action and note is a duplicate, as the store's).

use std::collections::BTreeSet;
use std::sync::Mutex;

use cv_actions::{ConfigSet, Step};
use cv_ingest::stage::Stage;
use cv_state::ServiceFailureKind;
use cv_vault::test_support::LiveFixture;
use serde_json::{Map, Value};

use super::intake_converge::SweepBudget;
use super::stage_record::{Env, Happened, record};
use super::testkit::{StepEnv, active, config_of};
use super::{Admission, StageAdmitter, StepOutcome, execute};

/// Dedupes on `(action, path)` like the store; carries the runner's budget.
#[derive(Default)]
struct Seam {
    queued: Mutex<BTreeSet<(String, String)>>,
    inserted: Mutex<Vec<(String, String)>>,
    budget: Mutex<SweepBudget>,
}

impl StageAdmitter for Seam {
    fn admit_stage(
        &self,
        id: &str,
        path: &str,
        _: Map<String, Value>,
    ) -> Result<Admission, String> {
        let key = (id.to_owned(), path.to_owned());
        if !self.queued.lock().unwrap().insert(key.clone()) {
            return Ok(Admission::Duplicate("old".into()));
        }
        self.inserted.lock().unwrap().push(key);
        Ok(Admission::Inserted("new".into()))
    }

    fn budget(&self) -> Option<&Mutex<SweepBudget>> {
        Some(&self.budget)
    }
}

impl Seam {
    /// The paths admitted for `stage`.
    fn admitted(&self, stage: Stage) -> Vec<String> {
        self.inserted
            .lock()
            .unwrap()
            .iter()
            .filter(|(a, _)| a == stage.action_id())
            .map(|(_, p)| p.clone())
            .collect()
    }

    /// The job ran and settled: no longer queued.
    fn settle(&self) {
        self.queued.lock().unwrap().clear();
    }
}

fn today() -> String {
    chrono::Utc::now().format("%Y-%m-%d").to_string()
}

fn config(pipelines: &str) -> ConfigSet {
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
    .chain([("pipelines.toml", pipelines.to_owned())])
    .collect();
    let refs: Vec<(&str, &str)> = files.iter().map(|(n, s)| (*n, s.as_str())).collect();
    config_of(&refs)
}

/// A blog post created today: its one admissible stage is Enrich (a model stage).
fn blog(n: usize) -> (String, String) {
    (
        format!("Blog/p{n:02}.md"),
        format!(
            "---\npost-id: https://b.example/{n}\ncreated: {}\n---\nA post.\n",
            today()
        ),
    )
}

struct Fx {
    env: StepEnv,
}

fn fx(files: Vec<(String, String)>, pipelines: &str) -> Fx {
    let config = config(pipelines);
    let action = config.armed("intake-converge").unwrap().clone();
    let paths: Vec<String> = files.iter().map(|(p, _)| p.clone()).collect();
    let env = StepEnv::new(LiveFixture::new(files), config, action);
    for p in paths {
        env.state.lock().unwrap().note_id_bind(&p).unwrap();
    }
    Fx { env }
}

impl Fx {
    fn run(&self, kind: &str, path: Option<&str>, seam: &Seam) -> StepOutcome {
        let step = Step::from_table(format!("type = \"{kind}\"").parse().unwrap()).unwrap();
        let context = path.map(active).unwrap_or_default();
        let mut ctx = self.env.ctx();
        ctx.context = &context;
        ctx.admitter = seam;
        execute(&step, &mut ctx).unwrap()
    }

    fn sweep(&self, seam: &Seam) -> StepOutcome {
        self.run("intake_converge", None, seam)
    }

    fn record(&self, path: &str, stage: Stage, h: &Happened) {
        let env = Env {
            state: &self.env.state,
            vault: &self.env.fx.vault,
            index_db: &self.env.fx.index_db,
            search_db: None,
            config: &self.env.config,
        };
        record(&env, &active(path), stage, h).unwrap();
    }
}

fn var(o: &StepOutcome, k: &str) -> u64 {
    o.vars[k].as_u64().unwrap()
}

/// The sweep's window is dated by the note: a day-folder note with an old date and no `created`,
/// freshly written, is never admitted; an in-window `created` with an older published date is.
#[test]
fn the_sweep_window_is_dated_by_the_note_never_the_file() {
    let old = (
        "daily/day/2020-01-02/old.md".to_owned(),
        "---\npost-id: https://b.example/old\n---\nx\n".to_owned(),
    );
    let new = (
        "Blog/new.md".to_owned(),
        format!(
            "---\npost-id: https://b.example/new\ncreated: {}\npublished: 2019-01-01\n---\nx\n",
            today()
        ),
    );
    let f = fx(vec![old, new], "");
    let seam = Seam::default();
    let out = f.sweep(&seam);
    assert_eq!(var(&out, "candidates"), 1);
    assert_eq!(seam.admitted(Stage::Enrich), ["Blog/new.md"]);
}

/// A stage whose own job left it unfinished is re-admitted by the next sweep, until the
/// configured cap exhausts it; a failed stage likewise. An exhausted stage is never admitted,
/// and a breaker closing does not revive it.
#[test]
fn unfinished_and_failed_stages_exhaust_at_the_configured_cap() {
    let f = fx(
        vec![blog(1), blog(2)],
        "[intake_converge]\nattempt_cap = 2\n",
    );
    let (unfinished, failed) = (blog(1).0, blog(2).0);
    for round in 0..2 {
        let seam = Seam::default();
        f.sweep(&seam);
        assert_eq!(
            seam.admitted(Stage::Enrich),
            [unfinished.clone(), failed.clone()],
            "round {round}"
        );
        // The stage jobs ran: one left its stage unfinished, the other failed.
        f.record(&unfinished, Stage::Enrich, &Happened::Ok { skip: None });
        f.record(
            &failed,
            Stage::Enrich,
            &Happened::Failed("bad output".into()),
        );
    }
    let seam = Seam::default();
    let out = f.sweep(&seam);
    assert!(seam.admitted(Stage::Enrich).is_empty(), "exhausted at 2");
    // Index runs on what is there (the exhausted stage no longer holds it back).
    assert_eq!(var(&out, "admitted"), 2);
    assert_eq!(seam.admitted(Stage::Index).len(), 2);
    // A breaker opening and closing on the enrich service revives nothing.
    let svc = {
        let a = f.env.config.armed(Stage::Enrich.action_id()).unwrap();
        super::action_service_key(a, &f.env.config).unwrap()
    };
    let svc = svc.expect("the enrich stage is breaker-gated");
    {
        let mut db = f.env.state.lock().unwrap();
        for _ in 0..3 {
            db.report_service_failure(&svc, ServiceFailureKind::Timeout, "down", None, 1)
                .unwrap();
        }
        db.report_service_success(&svc).unwrap();
    }
    let seam = Seam::default();
    f.sweep(&seam);
    assert!(seam.admitted(Stage::Enrich).is_empty());
}

/// The budget counts insertions across the sweep and the stage jobs of the notes it started:
/// with two units, the sweep inserts two model stages and defers the third; a started note's own
/// stage job then finds the budget spent, while a note the sweep did not start is unbudgeted. The
/// next sweep starts at the deferred note.
#[test]
fn the_budget_holds_across_a_sweep_and_its_started_stages() {
    let mut files: Vec<_> = (1..=3).map(blog).collect();
    files.push((
        "Mail/m.md".into(),
        format!(
            "---\nmessage-id: <m@x>\ncreated: {}\n---\nmail\n",
            "2001-01-01"
        ),
    ));
    let f = fx(files, "[intake_converge]\nmodel_budget = 2\n");
    let seam = Seam::default();
    let out = f.sweep(&seam);
    assert_eq!(
        seam.admitted(Stage::Enrich),
        [blog(1).0, blog(2).0],
        "two units"
    );
    assert_eq!((var(&out, "admitted"), var(&out, "deferred")), (2, 1));
    // A started note's stage job admits again (its job settled): the budget is spent.
    seam.settle();
    let out = f.run("intake_admit", Some(&blog(1).0), &seam);
    assert_eq!((var(&out, "admitted"), var(&out, "deferred")), (0, 1));
    // A note the sweep never started (outside its window) is not budgeted.
    let out = f.run("intake_admit", Some("Mail/m.md"), &seam);
    assert_eq!(var(&out, "admitted"), 1);
    // The next sweep resets the budget and starts at the deferred note.
    let seam3 = Seam {
        budget: Mutex::new(std::mem::take(&mut *seam.budget.lock().unwrap())),
        ..Seam::default()
    };
    f.sweep(&seam3);
    assert_eq!(
        seam3.admitted(Stage::Enrich),
        [blog(3).0, blog(1).0],
        "resumes at the deferred note"
    );
}

/// With the first notes' stages already queued (duplicates cost nothing), later candidates are
/// still admitted under a small budget.
#[test]
fn a_first_page_of_queued_jobs_does_not_starve_later_candidates() {
    let f = fx(
        (1..=5).map(blog).collect(),
        "[intake_converge]\nmodel_budget = 2\n",
    );
    let seam = Seam::default();
    for n in 1..=3 {
        seam.queued
            .lock()
            .unwrap()
            .insert((Stage::Enrich.action_id().into(), blog(n).0));
    }
    let out = f.sweep(&seam);
    assert_eq!(seam.admitted(Stage::Enrich), [blog(4).0, blog(5).0]);
    assert_eq!((var(&out, "duplicate"), var(&out, "deferred")), (3, 0));
}

/// A sweep with nothing to do admits nothing and writes nothing (no note or state change).
#[test]
fn a_sweep_with_nothing_to_do_writes_nothing() {
    let f = fx(vec![blog(1)], "");
    for stage in Stage::ALL {
        let skip = Happened::Ok {
            skip: Some("test".into()),
        };
        f.record(&blog(1).0, stage, &skip);
    }
    let before = std::fs::read(f.env.fx.vault.join(blog(1).0)).unwrap();
    let rows = |f: &Fx| {
        let db = f.env.state.lock().unwrap();
        let r: &dyn cv_state::IntakeRead = &*db;
        let id = r.live_note_id(&blog(1).0).unwrap().unwrap();
        format!("{:?}", r.stage_outcomes_for(&[id]).unwrap())
    };
    let r0 = rows(&f);
    let seam = Seam::default();
    let out = f.sweep(&seam);
    assert_eq!(var(&out, "admitted") + var(&out, "duplicate"), 0);
    assert_eq!(
        std::fs::read(f.env.fx.vault.join(blog(1).0)).unwrap(),
        before
    );
    assert_eq!(rows(&f), r0);
}

/// `cv intake retry` (WP-5): a failed and an unfinished stage exhausted at the cap are not
/// admitted by a sweep; the retry's clear (every row of the note) makes each admissible again, and
/// the admitting `intake_admit` step admits it. Only the retried note is revived.
#[test]
fn a_retry_clears_exhausted_stages_and_admission_takes_them_again() {
    let f = fx(
        vec![blog(1), blog(2), blog(3)],
        "[intake_converge]\nattempt_cap = 1\n",
    );
    let (unfinished, failed, other) = (blog(1).0, blog(2).0, blog(3).0);
    f.sweep(&Seam::default());
    f.record(&unfinished, Stage::Enrich, &Happened::Ok { skip: None });
    for p in [&failed, &other] {
        f.record(p, Stage::Enrich, &Happened::Failed("bad output".into()));
    }
    let seam = Seam::default();
    f.sweep(&seam);
    assert!(seam.admitted(Stage::Enrich).is_empty(), "exhausted at 1");
    let reader = cv_index::Reader::open_current(&f.env.fx.index_db).unwrap();
    for p in [&unfinished, &failed] {
        let cleared =
            super::intake_admit::clear_for_retry(&mut f.env.state.lock().unwrap(), &reader, p)
                .unwrap();
        assert_eq!(cleared, Some(1), "{p}");
        let seam = Seam::default();
        let out = f.run("intake_admit", Some(p), &seam);
        assert_eq!(seam.admitted(Stage::Enrich), std::slice::from_ref(p), "{p}");
        assert!(var(&out, "admitted") >= 1);
    }
    // The note not retried stays exhausted.
    let seam = Seam::default();
    f.sweep(&seam);
    assert!(
        !seam.admitted(Stage::Enrich).contains(&other),
        "{:?}",
        seam.admitted(Stage::Enrich)
    );
}

/// Plan tn-review-2026-11-28-remediation WP-R6 (D40 Decision 5, audit M12): a note started in
/// sweep one draws on the budget only until sweep two begins; sweep two's budget is drawn on by
/// the notes sweep two starts (re-started ones included), never by one it did not start.
#[test]
fn a_note_started_in_one_sweep_does_not_draw_on_the_next_unless_restarted() {
    let f = fx(
        (1..=3).map(blog).collect(),
        "[intake_converge]\nmodel_budget = 2\n",
    );
    let seam = Seam::default();
    f.sweep(&seam);
    assert_eq!(seam.admitted(Stage::Enrich), [blog(1).0, blog(2).0]);
    seam.settle();
    // Sweep two resumes at the deferred note: it starts blog 3 and re-starts blog 1; blog 2,
    // started by sweep one only, is deferred for budget.
    let seam2 = Seam {
        budget: Mutex::new(std::mem::take(&mut *seam.budget.lock().unwrap())),
        ..Seam::default()
    };
    let out = f.sweep(&seam2);
    assert_eq!(seam2.admitted(Stage::Enrich), [blog(3).0, blog(1).0]);
    assert_eq!((var(&out, "admitted"), var(&out, "deferred")), (2, 1));
    seam2.settle();
    // Sweep two's budget is spent: the re-started note's stage job is deferred ...
    let out = f.run("intake_admit", Some(&blog(1).0), &seam2);
    assert_eq!((var(&out, "admitted"), var(&out, "deferred")), (0, 1));
    // ... while the note only sweep one started no longer draws on it.
    let out = f.run("intake_admit", Some(&blog(2).0), &seam2);
    assert_eq!((var(&out, "admitted"), var(&out, "deferred")), (1, 0));
}

/// D40 Decision 5: an event-path admission (`intake_admit` run for a note no sweep started, as
/// `file-as-kind` runs it) is never budgeted: a spent budget neither defers it nor is spent by it.
#[test]
fn an_event_path_admission_is_never_budgeted() {
    let f = fx(
        (1..=2).map(blog).collect(),
        "[intake_converge]\nmodel_budget = 1\n",
    );
    let seam = Seam::default();
    let out = f.sweep(&seam);
    assert_eq!((var(&out, "admitted"), var(&out, "deferred")), (1, 1));
    assert!(!seam.budget.lock().unwrap().has_room());
    // Blog 2 was deferred, so no sweep started it: its event-path admission goes through.
    let out = f.run("intake_admit", Some(&blog(2).0), &seam);
    assert_eq!((var(&out, "admitted"), var(&out, "deferred")), (1, 0));
    assert_eq!(seam.admitted(Stage::Enrich), [blog(1).0, blog(2).0]);
}
