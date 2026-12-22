//! Plan intake-stage-jobs WP-4b: the event path ends in stage jobs (example config, a real
//! writer and `intake_admit`, every other step stubbed), and the start-up retirement of the
//! automatic legacy enrich jobs.

use super::*;

/// A runner over the example config whose vault is `<fixture>/vault` (holding `files`), with a
/// real writer binding ids into the fixture's `state.db`. `intake_admit` and `run_action` run for
/// real; every other step logs `action kind path` and succeeds.
fn staged(f: &Fixture, files: &[(&str, &str)], log: &Arc<Mutex<Vec<String>>>) -> Runner {
    let vault = f._dir.path().join("vault");
    std::fs::create_dir_all(&vault).unwrap();
    for (p, t) in files {
        let at = vault.join(p);
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::fs::write(at, t).unwrap();
    }
    let index_db = f._dir.path().join("index.db");
    let w = cv_vault::VaultWriter::open(
        cv_vault::VaultFs::live(&vault).unwrap(),
        &index_db,
        crate::note_id::sink(&f.state),
    )
    .unwrap();
    let writer = cv_vault::spawn_writer(w).unwrap().0;
    let l2 = Arc::clone(log);
    let exec = FnExec(Box::new(move |step, ctx| match step.kind {
        StepKind::IntakeAdmit | StepKind::IntakeConverge | StepKind::RunAction => {
            crate::steps::execute(step, ctx)
        }
        kind => {
            let path = ctx.context.active_path.clone().unwrap_or_default();
            l2.lock()
                .unwrap()
                .push(format!("{} {} {path}", ctx.action.id, kind.as_str()));
            // The stub stands in for the body; its stage outcome is recorded as `execute` does.
            let r = Ok(StepOutcome::default());
            crate::steps::stage_record::after_step(step, ctx, &r);
            r
        }
    }));
    let r = Runner::new(RunnerDeps {
        state: Arc::clone(&f.state),
        writer: Arc::new(Some(writer)),
        events: f.events.clone(),
        executor: Arc::new(exec),
        clock: Arc::new(SystemClock),
        concurrency: 1,
        fast_slots: 1,
        vault_root: vault.clone(),
        index_db,
        config_dir: f._dir.path().join("config"),
        search_db: f._dir.path().join("search.db"),
        data_home: None,
        automation: cv_protocol::Automation::On,
        role: cv_protocol::Role::Hub,
    });
    load_examples(&r);
    r.set_stage_guard(Arc::new(ModelGuard::new(
        Arc::clone(&f.state),
        vault,
        f._dir.path().join("index.db"),
        f._dir.path().join("search.db"),
    )));
    r
}

/// Waits until no job is queued or running.
async fn quiet(f: &Fixture) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let busy = {
            let db = f.state.lock().unwrap();
            [DbStatus::Queued, DbStatus::Running].iter().any(|s| {
                !db.list(&cv_state::ListQuery {
                    status: Some(*s),
                    ..cv_state::ListQuery::default()
                })
                .unwrap()
                .is_empty()
            })
        };
        if !busy {
            return;
        }
        assert!(Instant::now() < deadline, "queue never settled");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn jobs_of(f: &Fixture, action: &str) -> Vec<cv_state::Job> {
    f.state
        .lock()
        .unwrap()
        .list(&cv_state::ListQuery {
            job_type: Some(format!("action:{action}")),
            ..cv_state::ListQuery::default()
        })
        .unwrap()
}

/// On the real event path a new (plain, image-free) clip passes through every one of its stages
/// as stage jobs, filing first and Index last (Localize and describe read done from the note),
/// and no `clip-enrich` or `intake-enrich` job is ever enqueued.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_event_on_a_new_clip_ends_in_stage_jobs_and_never_clip_enrich() {
    use cv_protocol::{ChangeKind, Origin};
    let f = fixture();
    let log: Arc<Mutex<Vec<String>>> = Arc::default();
    let clip = "---\nsource: https://web.example/a\ntags:\n  - clippings\n---\n\nSome clipped words here.\n";
    let r = staged(&f, &[("Clippings/a.md", clip)], &log);
    let ids = events::on_change(&r, "Clippings/a.md", ChangeKind::Created, Origin::Daemon);
    assert!(!ids.is_empty());
    let (_stop_tx, stop) = watch::channel(false);
    let _h = r.spawn_claim_loop(stop);
    quiet(&f).await;
    let log = log.lock().unwrap().clone();
    let stages: Vec<&str> = log
        .iter()
        .filter(|l| l.starts_with("stage-"))
        .map(|l| l.split(' ').next().unwrap())
        .collect();
    assert_eq!(stages, ["stage-file", "stage-index"], "{log:?}");
    assert!(jobs_of(&f, "clip-enrich").is_empty());
    assert!(jobs_of(&f, "intake-enrich").is_empty());
}

/// Enqueues a job of `action` on `path` with `trigger` and `chain` (a stand-in for what an older
/// build left in the queue).
fn legacy(r: &Runner, action: &str, path: &str, trigger: Trigger, chain: &[&str]) -> String {
    let cfg = r.config();
    let a = cfg.armed(action).unwrap();
    let context = ActionContext {
        active_path: Some(path.to_owned()),
        ..ActionContext::default()
    };
    let req = RunRequest {
        trigger,
        chain: chain.iter().map(|s| (*s).to_owned()).collect(),
        ..RunRequest::command(Map::new(), context)
    };
    r.enqueue(a, req).unwrap()
}

/// At start, before any claim: a queued automatic legacy job and an interrupted one (left
/// running by the previous process) are cancelled; a backfill child and a direct command are
/// kept; a second pass changes nothing.
#[test]
fn start_retires_automatic_legacy_jobs_before_any_claim() {
    let f = fixture();
    let log: Arc<Mutex<Vec<String>>> = Arc::default();
    let r = staged(&f, &[], &log);
    let child = |p: &str| Trigger::Child { parent: p.into() };
    // `interrupted` was claimed by a process that is gone (another claim token).
    let interrupted = legacy(&r, "intake-enrich", "b.md", child("j1"), &["track-mail"]);
    {
        let mut gone =
            StateDb::open(&f._dir.path().join("state.db"), 1, QueueConfig::default()).unwrap();
        let j = gone.claim(i64::MAX / 2).unwrap().unwrap();
        assert_eq!(j.id, interrupted);
    }
    let queued = legacy(
        &r,
        "clip-enrich",
        "a.md",
        child("j0"),
        &["clip-images", "clip-auto-file"],
    );
    let backfill = legacy(
        &r,
        "intake-enrich",
        "c.md",
        child("j2"),
        &["intake-enrich-backfill"],
    );
    let direct = legacy(&r, "clip-enrich", "d.md", Trigger::Command, &[]);
    assert_eq!(status(&f, &interrupted), DbStatus::Running);
    r.inner().recover();
    assert_eq!(status(&f, &queued), DbStatus::Cancelled);
    assert_eq!(status(&f, &interrupted), DbStatus::Cancelled);
    assert_eq!(status(&f, &backfill), DbStatus::Queued);
    assert_eq!(status(&f, &direct), DbStatus::Queued);
    // Idempotent: a second pass finds nothing to retire.
    assert!(r.inner().legacy_automatic_jobs().is_empty());
    r.inner().recover();
    assert_eq!(status(&f, &backfill), DbStatus::Queued);
    assert_eq!(status(&f, &direct), DbStatus::Queued);
}

/// The WP-1 guard: a legacy `clip-enrich` (a direct command, so kept by the retirement) that
/// completes the note's last stage first turns the note's queued stage job into a no-op.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_legacy_clip_enrich_that_completes_first_makes_the_queued_stage_job_a_no_op() {
    let f = fixture();
    let log: Arc<Mutex<Vec<String>>> = Arc::default();
    let clip = "---\nsource: https://web.example/a\ntags:\n  - clippings\n---\n\nSome clipped words here.\n";
    let r = staged(&f, &[("Clippings/a.md", clip)], &log);
    f.state
        .lock()
        .unwrap()
        .note_id_bind("Clippings/a.md")
        .unwrap();
    let stage = match r
        .admit_stage("stage-index", "Clippings/a.md", Map::new())
        .unwrap()
    {
        Admission::Inserted(id) => id,
        Admission::Duplicate(id) => panic!("duplicate {id}"),
    };
    // User lane: claimed before the background stage job, and one slot runs one job at a time.
    let legacy_id = legacy(&r, "clip-enrich", "Clippings/a.md", Trigger::Command, &[]);
    let (_stop_tx, stop) = watch::channel(false);
    let _h = r.spawn_claim_loop(stop);
    assert_eq!(wait_terminal(&f, &legacy_id).await, DbStatus::Done);
    assert_eq!(wait_terminal(&f, &stage).await, DbStatus::Done);
    let log = log.lock().unwrap().clone();
    assert!(
        log.contains(&"clip-enrich search_upsert Clippings/a.md".to_owned()),
        "{log:?}"
    );
    assert!(!log.iter().any(|l| l.starts_with("stage-index")), "{log:?}");
}

/// Plan intake-stage-jobs WP-5: runs one convergence sweep and waits for the queue to settle.
async fn sweep(f: &Fixture, r: &Runner) {
    let cfg = r.config();
    let a = cfg.armed(CONVERGE_ACTION).unwrap();
    r.enqueue(a, RunRequest::schedule(a, crate::now_ms()))
        .unwrap();
    quiet(f).await;
}

fn stage_log(log: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
    log.lock()
        .unwrap()
        .iter()
        .filter(|l| l.starts_with("stage-"))
        .map(|l| l.split(' ').next().unwrap().to_owned())
        .collect()
}

fn clip_today() -> String {
    format!(
        "---\nsource: https://web.example/a\ncreated: {}\ntags:\n  - clippings\n---\n\nSome clipped words here.\n",
        chrono::Utc::now().format("%Y-%m-%d")
    )
}

/// A clip written to `Clippings/` with no event starter running is filed and carried through its
/// stages by one sweep; a second sweep enqueues nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_sweep_files_a_clip_the_event_path_missed_and_a_second_enqueues_nothing() {
    let f = fixture();
    let log: Arc<Mutex<Vec<String>>> = Arc::default();
    let r = staged(&f, &[("Clippings/a.md", &clip_today())], &log);
    let (_stop_tx, stop) = watch::channel(false);
    let _h = r.spawn_claim_loop(stop);
    sweep(&f, &r).await;
    assert_eq!(stage_log(&log), ["stage-file", "stage-index"], "{log:?}");
    let all = |f: &Fixture| {
        f.state
            .lock()
            .unwrap()
            .list(&cv_state::ListQuery::default())
            .unwrap()
            .len()
    };
    // The stubbed `search_upsert` leaves `search.db` without the note, so its Index fact stays
    // not current; settle Index as a real upsert would before the second sweep.
    let vault = f._dir.path().join("vault");
    let search_db = f._dir.path().join("search.db");
    let index_db = f._dir.path().join("index.db");
    let cfg = r.config();
    let env = crate::steps::stage_record::Env {
        state: &f.state,
        vault: &vault,
        index_db: &index_db,
        search_db: Some(&search_db),
        config: &cfg,
    };
    // (The stubbed filing move leaves the note where it is.)
    let path = "Clippings/a.md".to_owned();
    let skip = crate::steps::stage_record::Happened::Ok {
        skip: Some("indexed".into()),
    };
    let context = ActionContext {
        active_path: Some(path),
        ..ActionContext::default()
    };
    crate::steps::stage_record::record(&env, &context, cv_ingest::stage::Stage::Index, &skip)
        .unwrap();
    let before = all(&f);
    sweep(&f, &r).await;
    assert_eq!(all(&f), before + 1, "only the sweep job itself");
    assert_eq!(stage_log(&log).len(), 2);
}

/// A real sweep overlapping the event path files a clip once (the seam dedupes on the note).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sweep_overlapping_the_event_path_files_a_clip_once() {
    use cv_protocol::{ChangeKind, Origin};
    let f = fixture();
    let log: Arc<Mutex<Vec<String>>> = Arc::default();
    let r = staged(&f, &[("Clippings/a.md", &clip_today())], &log);
    assert!(
        !events::on_change(&r, "Clippings/a.md", ChangeKind::Created, Origin::Daemon).is_empty()
    );
    let cfg = r.config();
    let a = cfg.armed(CONVERGE_ACTION).unwrap();
    r.enqueue(a, RunRequest::schedule(a, crate::now_ms()))
        .unwrap();
    let (_stop_tx, stop) = watch::channel(false);
    let _h = r.spawn_claim_loop(stop);
    quiet(&f).await;
    let stages = stage_log(&log);
    assert_eq!(
        stages.iter().filter(|s| *s == "stage-file").count(),
        1,
        "{log:?}"
    );
    assert_eq!(jobs_of(&f, "stage-file").len(), 1);
}
