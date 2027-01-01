//! `CV_ROLE=replica` over a running daemon (plan multi-host-replica WP-4).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use cv_protocol::{ActionContext, NoteId, Request, error_codes};
use cv_state::{JobStatus, NewJob, StageOutcomeRow, StateDb};
use serde_json::{Value, json};

use super::*;
use crate::runner::{JobParams, ProductionExecutor};

/// The production executor, recording each step kind it is asked to run.
struct Recording(Arc<Mutex<Vec<String>>>);

impl StepExecutor for Recording {
    fn execute(&self, step: &Step, ctx: &mut StepCtx<'_>) -> Result<StepOutcome, StepError> {
        self.0.lock().unwrap().push(step.kind.as_str().to_owned());
        ProductionExecutor.execute(step, ctx)
    }
}

const CLIP: &str = "inbox/clip.md";
const CLIP_TEXT: &str = "---\nsource: https://nowhere.example/a\n---\nSome clipped text.\n";

fn replica_env() -> Env {
    let mut env = Env::new(include_str!("../../../../config/examples/actions.toml"));
    for (name, text) in [
        (
            "captures.toml",
            include_str!("../../../../config/examples/captures.toml"),
        ),
        (
            "kinds.toml",
            include_str!("../../../../config/examples/kinds.toml"),
        ),
    ] {
        std::fs::write(env.root.join("config").join(name), text).unwrap();
    }
    std::fs::write(env.vault().join(CLIP), CLIP_TEXT).unwrap();
    env.vars.insert("CV_ROLE".into(), "replica".into());
    env
}

fn db(env: &Env) -> StateDb {
    let config = env.config();
    std::fs::create_dir_all(config.state_dir()).unwrap();
    StateDb::open(&config.state_db, 1, cv_state::QueueConfig::default()).unwrap()
}

fn on(path: &str) -> ActionContext {
    ActionContext {
        active_path: Some(path.into()),
        ..ActionContext::default()
    }
}

fn refusal(r: Result<Value, ClientError>) -> (i64, String) {
    match r {
        Err(ClientError::Rpc(e)) => (e.code, e.message),
        other => panic!("expected an RPC error, got {other:?}"),
    }
}

fn settled(d: &RunningDaemon, id: &str) -> cv_state::Job {
    let job = || d.shared().state().lock().unwrap().job(id).unwrap().unwrap();
    poll(|| matches!(job().status, JobStatus::Done | JobStatus::Failed));
    job()
}

fn failed_row(note_id: NoteId) -> StageOutcomeRow {
    StageOutcomeRow {
        note_id,
        stage: cv_ingest::stage::Stage::Enrich,
        outcome: cv_ingest::stage::OutcomeKind::Failed,
        reason: "x".into(),
        attempts: 9,
        fingerprint: "v1:x".into(),
        first_ms: 1,
        updated_ms: 1,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_refuses_hub_work_and_keeps_local_work() {
    let env = replica_env();
    let id = {
        let mut db = db(&env);
        let id = db.note_id_bind(CLIP).unwrap();
        db.upsert_stage_outcome(&failed_row(id)).unwrap();
        id
    };
    let steps = Arc::new(Mutex::new(Vec::new()));
    let d = start(&env, Arc::new(Recording(Arc::clone(&steps)))).await;
    let c = env.client();

    // A client run: refused before anything, no job.
    let asked = c.request(run("track-youtube", json!({}), ActionContext::default()));
    assert_eq!(
        refusal(asked),
        (
            error_codes::INVALID_PARAMS,
            "action \"track-youtube\" runs on the hub only; this daemon is a replica".to_owned()
        )
    );
    // Through the chain: `localize-vault-sweep` also starts a child action.
    let asked = c.request(run(
        "localize-vault-sweep",
        json!({}),
        ActionContext::default(),
    ));
    assert_eq!(refusal(asked).0, error_codes::INVALID_PARAMS);

    // The four requests.
    for (request, subject) in [
        (
            Request::ReconcileIntake(cv_protocol::ReconcileIntakeParams {
                dry_run: false,
                sources_only: false,
            }),
            "action \"intake-reconcile\"",
        ),
        (
            Request::RestoreStripped(cv_protocol::RestoreStrippedParams { dry_run: false }),
            "action \"intake-reconcile\"",
        ),
        (
            Request::TrackerSeed(cv_protocol::TrackerSeedParams {
                before: "2026-12-10T12:00:00-06:00".into(),
                apply: true,
            }),
            "action \"tracker-seed\"",
        ),
        (
            Request::TrackerBackfill(cv_protocol::TrackerBackfillParams {
                source: "https://b.example/feed".into(),
                apply: true,
            }),
            "action \"track-blogs\"",
        ),
        (
            Request::IntakeRetry(cv_protocol::IntakeRetryParams { id }),
            "intake retry",
        ),
    ] {
        assert_eq!(
            refusal(c.request(request)),
            (
                error_codes::INVALID_PARAMS,
                format!("{subject} runs on the hub only; this daemon is a replica")
            )
        );
    }
    assert_eq!(queued_actions(&d), Vec::<String>::new());
    assert!(steps.lock().unwrap().is_empty());
    assert_eq!(
        d.shared()
            .state()
            .lock()
            .unwrap()
            .stage_outcomes_for(&[id])
            .unwrap(),
        [failed_row(id)],
        "outcome rows are unchanged"
    );

    // The stage seam refuses on its own.
    let runner = d.shared().runner().unwrap();
    let refused = runner
        .admit_stage("stage-localize", CLIP, serde_json::Map::new())
        .unwrap_err();
    assert!(matches!(refused, crate::runner::EnqueueError::HubOnly(_)));
    assert_eq!(queued_actions(&d), Vec::<String>::new());

    // Lint runs.
    let r = c.request(run("lint-note", json!({}), on("a.md"))).unwrap();
    let job = settled(&d, r["job_id"].as_str().unwrap());
    assert_eq!(job.status, JobStatus::Done);

    // Filing a clip carries a stage marker and runs; its `intake_admit` admits nothing.
    let r = c
        .request(run("file-as-kind", json!({"kind": "post"}), on(CLIP)))
        .unwrap();
    let job = settled(&d, r["job_id"].as_str().unwrap());
    assert_eq!(job.status, JobStatus::Done, "{:?}", job.error);
    assert!(!env.vault().join(CLIP).exists(), "filed");
    assert!(
        steps.lock().unwrap().iter().any(|s| s == "intake_admit"),
        "the admit step ran"
    );
    assert_eq!(queued_actions(&d), ["file-as-kind", "lint-note"]);
    drop(c);
    d.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn actions_list_marks_the_refused_actions_on_a_replica_only() {
    let mut hub = replica_env();
    hub.vars.remove("CV_ROLE");
    for (env, replica) in [(replica_env(), true), (hub, false)] {
        let d = start(&env, Arc::new(Recording(Arc::default()))).await;
        let listed = env.client().request(Request::ActionsList).unwrap();
        let listed: Vec<cv_protocol::ActionInfo> = serde_json::from_value(listed).unwrap();
        let hub_only = |id: &str| listed.iter().find(|a| a.id == id).unwrap().hub_only;
        assert_eq!(hub_only("track-youtube"), replica);
        assert_eq!(hub_only("localize-vault-sweep"), replica);
        assert!(!hub_only("lint-note"));
        d.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_queued_hub_job_fails_before_its_first_step_and_records_nothing() {
    let env = replica_env();
    let (id, jobs) = {
        let mut db = db(&env);
        let id = db.note_id_bind(CLIP).unwrap();
        let mut queue = |action: &str, context: ActionContext, trigger: Trigger| {
            let params = JobParams {
                action_id: action.into(),
                params: serde_json::Map::new(),
                context,
                trigger,
                chain: Vec::new(),
            };
            let job = NewJob {
                job_type: format!("action:{action}"),
                lane: cv_protocol::Lane::Background,
                dedupe_key: None,
                params: serde_json::to_value(&params).unwrap(),
                resource_keys: vec![format!("test::{action}")],
                service: Some("svc".into()),
            };
            match db.enqueue(job, 1).unwrap() {
                cv_state::EnqueueOutcome::Enqueued(id) => id,
                other => panic!("{other:?}"),
            }
        };
        let jobs = [
            queue(
                "stage-localize",
                ActionContext {
                    active_id: Some(id),
                    ..on(CLIP)
                },
                Trigger::Stage { note: id },
            ),
            queue("track-youtube", ActionContext::default(), Trigger::Command),
        ];
        (id, jobs)
    };
    let steps = Arc::new(Mutex::new(Vec::new()));
    let d = start(&env, Arc::new(Recording(Arc::clone(&steps)))).await;
    for (job_id, action) in jobs.iter().zip(["stage-localize", "track-youtube"]) {
        let job = settled(&d, job_id);
        assert_eq!(job.status, JobStatus::Failed);
        assert_eq!(
            job.error.as_deref(),
            Some(
                format!("action {action:?} runs on the hub only; this daemon is a replica")
                    .as_str()
            )
        );
    }
    assert!(steps.lock().unwrap().is_empty(), "no step ran");
    {
        let state = d.shared().state().lock().unwrap();
        assert!(state.stage_outcomes_for(&[id]).unwrap().is_empty());
        let health = state.service_health("svc").unwrap();
        assert_eq!(health.state, cv_protocol::BreakerState::Closed);
        assert_eq!(health.failure_score, 0, "no service failure");
    }
    d.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_without_its_hub_searches_its_own_index_and_asks_no_embedder() {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&calls);
    let embedder = MockHttp::start(move |_| {
        seen.fetch_add(1, Ordering::SeqCst);
        Reply::json(
            200,
            json!({"data": [{"index": 0, "embedding": SEARCH_VEC}]}).to_string(),
        )
    });
    // The hub's daemon feeds an embedded chunk; the same index then serves a replica.
    let mut env = search_env(&embedder.url());
    let d = start(&env, feeding_exec()).await;
    let mut c = env.client();
    c.request(run("feed", json!({}), ActionContext::default()))
        .unwrap();
    assert!(search(&mut c, "zebra").semantic);
    drop(c);
    d.shutdown().await.unwrap();
    let before = calls.load(Ordering::SeqCst);
    assert!(before > 0);

    // Its answer comes from the notes it has, not from the chunk in `search.db`.
    std::fs::write(env.vault().join("own.md"), "# Own\nA zebra here.\n").unwrap();
    env.vars.insert("CV_ROLE".into(), "replica".into());
    let d = start(&env, feeding_exec()).await;
    let mut c = env.client();
    let r = search(&mut c, "zebra");
    assert!(!r.semantic && r.offline);
    let paths: Vec<_> = r.hits.iter().map(|h| h.path.as_str()).collect();
    assert_eq!(paths, ["own.md"]);
    assert_eq!(calls.load(Ordering::SeqCst), before, "no embedder asked");
    drop(c);
    d.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn status_shows_the_role_and_the_last_sync_and_a_replica_has_no_counts() {
    for role in ["hub", "replica"] {
        let mut env = replica_env();
        env.vars.insert("CV_ROLE".into(), role.into());
        let d = start(&env, noop_exec()).await;
        let c = env.client();
        let status = || c.request(Request::Status).unwrap();
        let s = status();
        assert_eq!(s["role"], role);
        assert_eq!(s.get("sync"), None, "no state file");
        let hub = role == "hub";
        assert_eq!(s.get("tracker_items").is_some(), hub, "{s}");
        assert_eq!(s.get("link_records").is_some(), hub, "{s}");
        if !hub {
            assert_eq!(s.get("intake"), None);
        }
        let file = env.config().state_dir().join(crate::vault_sync::FILE);
        std::fs::write(
            &file,
            "role=replica\nresult=unreachable\nlast_run=20\nlast_success=\ncopies=0\n",
        )
        .unwrap();
        assert_eq!(
            status()["sync"],
            json!({"state": "read", "result": "unreachable", "last_run": 20, "copies": 0})
        );
        std::fs::write(&file, "nonsense\n").unwrap();
        assert_eq!(status()["sync"]["state"], "unreadable");
        drop(c);
        d.shutdown().await.unwrap();
    }
}

/// The shipped `file-as-kind` with the live action's extra step, `intake_finalize`.
fn live_file_as_kind(env: &Env) {
    let at = env.root.join("config/actions.toml");
    let shipped = std::fs::read_to_string(&at).unwrap();
    let lint = "[[action.steps]]\ntype = \"lint\"\npath = \"{vars.moved_path}\"";
    assert_eq!(shipped.matches(lint).count(), 1);
    let both = format!(
        "[[action.steps]]\ntype = \"intake_finalize\"\npath = \"{{vars.moved_path}}\"\n{lint}"
    );
    std::fs::write(at, shipped.replace(lint, &both)).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_files_a_note_and_leaves_its_rows_and_stages_to_the_hub() {
    let env = replica_env();
    live_file_as_kind(&env);
    let outcome = |note_id| StageOutcomeRow {
        stage: cv_ingest::stage::Stage::Finalize,
        ..failed_row(note_id)
    };
    let row = cv_state::TrackerItem {
        source_kind: "blog".into(),
        source_key: "k".into(),
        item_id: "1".into(),
        title: "T".into(),
        url: "https://nowhere.example/a".into(),
        first_seen_ms: 1,
        day: "2026-01-02".into(),
        outcome: cv_protocol::TrackerOutcome::Note,
        score: None,
        full_body: None,
        note_path: None,
        source_name: None,
        duration_s: None,
        word_count: None,
        access: None,
        complete: None,
        full_word_count: None,
    };
    let rows_of = |db: &StateDb| {
        (
            db.tracker_item("blog", "k", "1").unwrap().unwrap(),
            db.tracker_item_status("blog", "k", "1").unwrap(),
        )
    };
    // The stage action has no command starter, so its job is queued before the daemon starts.
    let (id, stage_job, before) = {
        let mut db = db(&env);
        db.insert_tracker_item(&row).unwrap();
        let id = db.note_id_bind(CLIP).unwrap();
        db.upsert_stage_outcome(&outcome(id)).unwrap();
        let params = JobParams {
            action_id: "stage-finalize".into(),
            params: serde_json::Map::new(),
            context: ActionContext {
                active_id: Some(id),
                ..on(CLIP)
            },
            trigger: Trigger::Stage { note: id },
            chain: Vec::new(),
        };
        let job = NewJob {
            job_type: "action:stage-finalize".into(),
            lane: cv_protocol::Lane::Background,
            dedupe_key: None,
            params: serde_json::to_value(&params).unwrap(),
            resource_keys: Vec::new(),
            service: None,
        };
        let stage_job = match db.enqueue(job, 1).unwrap() {
            cv_state::EnqueueOutcome::Enqueued(id) => id,
            other => panic!("{other:?}"),
        };
        (id, stage_job, rows_of(&db))
    };
    let steps = Arc::new(Mutex::new(Vec::new()));
    let d = start(&env, Arc::new(Recording(Arc::clone(&steps)))).await;
    let c = env.client();
    let rows = || rows_of(&d.shared().state().lock().unwrap());
    let outcomes = || {
        let state = d.shared().state().lock().unwrap();
        state.stage_outcomes_for(&[id]).unwrap()
    };

    // The stage action itself: its step has nothing to say about the stage here.
    let job = settled(&d, &stage_job);
    assert_eq!(job.status, JobStatus::Done, "{:?}", job.error);
    assert_eq!(outcomes(), [outcome(id)]);
    assert_eq!(rows(), before);

    let r = c
        .request(run("file-as-kind", json!({"kind": "post"}), on(CLIP)))
        .unwrap();
    let job = settled(&d, r["job_id"].as_str().unwrap());
    assert_eq!(job.status, JobStatus::Done, "{:?}", job.error);
    assert!(!env.vault().join(CLIP).exists(), "filed");
    assert_eq!(
        steps.lock().unwrap().as_slice(),
        [
            "intake_finalize",
            "intake_admit",
            "move",
            "fanfic_title",
            "upsert_tags",
            "intake_finalize",
            "lint",
            "intake_admit"
        ]
    );
    assert_eq!(rows(), before, "no row written");
    drop(c);
    d.shutdown().await.unwrap();
}
