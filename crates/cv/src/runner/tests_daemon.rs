//! Runner ↔ daemon tests: an in-process live daemon on a synthetic temp vault (asserted under the
//! temp dir), driven over its socket. Pattern from `tests/daemon.rs`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cv_actions::Step;
use cv_protocol::{
    ActionContext, ChangeKind, JobState, Notification, Origin, Request, RunActionParams,
    SubscribeParams, Topic, error_codes,
};
use cv_vault::{ContentHash, WatchConfig};
use serde_json::{Map, Value, json};

use super::{StepExecutor, Trigger};
use crate::steps::{StepCtx, StepError, StepOutcome};
use crate::{Client, ClientError, Config, Daemon, DaemonOptions, RunningDaemon};
use cv_testkit::{MockHttp, Reply};

struct Env {
    root: PathBuf,
    vars: HashMap<String, String>,
    _dir: tempfile::TempDir,
}

impl Env {
    fn new(actions: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let vault = root.join("vault").join("Synth");
        std::fs::create_dir_all(vault.join("inbox")).unwrap();
        cv_vault::test_support::assert_temp_root(&vault);
        std::fs::write(vault.join("a.md"), "# A\n").unwrap();
        std::fs::write(vault.join("inbox/x.md"), "# X\n").unwrap();
        std::fs::create_dir_all(root.join("config")).unwrap();
        std::fs::write(root.join("config/actions.toml"), actions).unwrap();
        // Hold tests (plan round-18) run an `agent` step validated against the shipped agents.
        for (name, text) in [
            (
                "agents.toml",
                include_str!("../../../../config/examples/agents.toml"),
            ),
            (
                "providers.toml",
                include_str!("../../../../config/examples/providers.toml"),
            ),
        ] {
            std::fs::write(root.join("config").join(name), text).unwrap();
        }
        let mut vars = HashMap::new();
        for (k, v) in [
            ("HOME", root.join("home")),
            ("CV_VAULT", vault),
            ("CV_STATE_DB", root.join("state/state.db")),
            ("CV_SEARCH_DB", root.join("state/search.db")),
            ("CV_INDEX_DB", root.join("cache/index.db")),
            ("CV_CONFIG_DIR", root.join("config")),
            ("CV_SOCKET", root.join("run/d.sock")),
        ] {
            vars.insert(k.to_owned(), v.display().to_string());
        }
        Self {
            root,
            vars,
            _dir: dir,
        }
    }
    fn config(&self) -> Config {
        let vars = self.vars.clone();
        Config::resolve(move |k| vars.get(k).cloned()).unwrap()
    }
    fn vault(&self) -> PathBuf {
        PathBuf::from(&self.vars["CV_VAULT"])
    }
    fn client(&self) -> Client {
        Client::connect(
            Path::new(&self.vars["CV_SOCKET"]),
            "test",
            cv_index::SCHEMA_VERSION,
        )
        .unwrap()
    }
}

async fn start(env: &Env, exec: Arc<dyn StepExecutor>) -> RunningDaemon {
    let opts = DaemonOptions {
        watch: WatchConfig {
            debounce: Duration::from_millis(50),
            echo_ttl: Duration::from_secs(5),
        },
        config_poll: Duration::from_millis(100),
        ..DaemonOptions::default()
    };
    Daemon::start(env.config(), opts)
        .unwrap()
        .spawn_with(exec)
        .await
        .unwrap()
}

type Behavior = dyn Fn(&Step, &mut StepCtx<'_>) -> Result<StepOutcome, StepError> + Send + Sync;
struct FnExec(Box<Behavior>);
impl StepExecutor for FnExec {
    fn execute(&self, step: &Step, ctx: &mut StepCtx<'_>) -> Result<StepOutcome, StepError> {
        (self.0)(step, ctx)
    }
}

/// `set_props` stand-in: appends a line to the active note through the writer (CAS on the hash
/// it read) and asks the client to open it.
fn appending_exec(calls: Arc<AtomicUsize>) -> Arc<dyn StepExecutor> {
    Arc::new(FnExec(Box::new(move |_, ctx| {
        calls.fetch_add(1, Ordering::SeqCst);
        let path = ctx
            .context
            .active_path
            .clone()
            .ok_or_else(|| StepError::failed("no path"))?;
        let (mut bytes, hash) = ctx
            .read(&path)?
            .ok_or_else(|| StepError::failed("missing"))?;
        bytes.extend_from_slice(b"touched\n");
        ctx.write(&path, bytes, Some(hash))?;
        Ok(StepOutcome {
            open_path: Some(path.clone()),
            output_paths: vec![path],
            ..StepOutcome::default()
        })
    })))
}

fn rpc_code(r: Result<Value, ClientError>) -> i64 {
    match r {
        Err(ClientError::Rpc(e)) => e.code,
        other => panic!("expected an RPC error, got {other:?}"),
    }
}

fn poll(mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if f() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("condition not reached");
}

fn run(action: &str, params: Value, ctx: ActionContext) -> Request {
    let params: Map<String, Value> = serde_json::from_value(params).unwrap();
    Request::RunAction(RunActionParams {
        action_id: action.into(),
        params,
        context: ctx,
    })
}

const ACTIONS: &str = r#"
[[action]]
id = "touch"
label = "Touch note"
group = "Notes"
keys = ["ctrl+t"]
needs = ["active_path"]
durable = false
[[action.params]]
name = "mode"
label = "Mode"
kind = "enum"
choices = ["a", "b"]
default = "a"
[[action.params]]
name = "why"
label = "Why"
kind = "text"
required = true
[[action.steps]]
type = "set_props"

[[action]]
id = "bg"
needs = ["active_path"]
[[action.steps]]
type = "set_props"

[[action]]
id = "broken"
[[action.steps]]
type = "run_action"
action = "nowhere"
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn run_action_end_to_end_over_the_socket() {
    let env = Env::new(ACTIONS);
    let calls = Arc::new(AtomicUsize::new(0));
    let d = start(&env, appending_exec(Arc::clone(&calls))).await;
    let c = env.client();

    // actions_list: armed actions only, with their ParamSpecs.
    let list = c.request(Request::ActionsList).unwrap();
    let ids: Vec<&str> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["bg", "touch"]);
    assert_eq!(list[1]["title"], "Touch note");
    assert_eq!(list[1]["durable"], false);
    assert_eq!(list[1]["params"][0]["kind"], "enum");
    assert_eq!(list[1]["params"][0]["choices"], json!(["a", "b"]));
    assert_eq!(list[1]["params"][1]["required"], true);
    let status = c.request(Request::Status).unwrap();
    assert_eq!(
        status["config_errors"].as_array().unwrap().len(),
        1,
        "broken disarmed + reported"
    );

    let a_hash = ContentHash::of(b"# A\n").as_str().to_owned();
    let ctx = |h: &str| ActionContext {
        active_path: Some("a.md".into()),
        buffer_hash: Some(h.into()),
        ..ActionContext::default()
    };
    // Unknown / disarmed / missing param / missing context.
    assert_eq!(
        rpc_code(c.request(run("nope", json!({}), ActionContext::default()))),
        error_codes::NOT_FOUND
    );
    assert_eq!(
        rpc_code(c.request(run("broken", json!({}), ActionContext::default()))),
        error_codes::INVALID_PARAMS
    );
    assert_eq!(
        rpc_code(c.request(run("touch", json!({}), ctx(&a_hash)))),
        error_codes::INVALID_PARAMS
    );
    assert_eq!(
        rpc_code(c.request(run("touch", json!({"why": "x"}), ActionContext::default()))),
        error_codes::INVALID_PARAMS
    );
    // Stale buffer_hash → CONFLICT, nothing enqueued.
    assert_eq!(
        rpc_code(c.request(run("touch", json!({"why": "x"}), ctx("deadbeef")))),
        error_codes::CONFLICT
    );
    assert!(
        d.shared()
            .state()
            .lock()
            .unwrap()
            .counts()
            .unwrap()
            .is_empty(),
        "nothing enqueued"
    );

    // Non-durable: returns after completion with open_path.
    let r = c
        .request(run("touch", json!({"why": "x"}), ctx(&a_hash)))
        .unwrap();
    assert_eq!(r["open_path"], "a.md");
    let job_id = r["job_id"].as_str().unwrap().to_owned();
    let job = d
        .shared()
        .state()
        .lock()
        .unwrap()
        .job(&job_id)
        .unwrap()
        .unwrap();
    assert_eq!(job.status, cv_state::JobStatus::Done);
    assert_eq!(job.lane, cv_protocol::Lane::User);
    assert_eq!(job.resource_keys, vec!["a.md".to_owned()]);
    let jp: super::JobParams = serde_json::from_value(job.params).unwrap();
    assert_eq!(jp.params["mode"], "a", "ParamSpec default applied");
    assert_eq!(jp.trigger, Trigger::Command);

    // Durable: job id at once; then completes.
    let r = c
        .request(run(
            "bg",
            json!({}),
            ActionContext {
                active_path: Some("a.md".into()),
                ..ActionContext::default()
            },
        ))
        .unwrap();
    assert!(r.get("open_path").is_none());
    let bg = r["job_id"].as_str().unwrap().to_owned();
    poll(|| {
        d.shared()
            .state()
            .lock()
            .unwrap()
            .job(&bg)
            .unwrap()
            .unwrap()
            .status
            == cv_state::JobStatus::Done
    });
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // Both jobs' writes landed in the (temp) vault.
    assert_eq!(
        std::fs::read_to_string(env.vault().join("a.md")).unwrap(),
        "# A\ntouched\ntouched\n"
    );

    // Hot reload: a broken actions.toml keeps the old actions and reports the error.
    c.request(Request::Subscribe(SubscribeParams {
        topics: vec![Topic::ConfigReloaded],
    }))
    .unwrap();
    std::fs::write(env.root.join("config/actions.toml"), "[[action]\n").unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let errors = loop {
        assert!(Instant::now() < deadline, "no config_reloaded");
        if let Some(Notification::ConfigReloaded { errors }) =
            c.next_notification(Duration::from_millis(200)).unwrap()
        {
            break errors;
        }
    };
    assert!(
        errors.iter().any(|e| e.starts_with("actions.toml:")),
        "{errors:?}"
    );
    assert_eq!(
        c.request(Request::ActionsList)
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        2,
        "last valid version kept"
    );
    drop(c);
    d.shutdown().await.unwrap();
}

const EVENTS: &str = r#"
[[action]]
id = "inbox"
starters = [{ type = "event", kinds = ["created", "modified"], origin = "any", selector = { folder = "inbox" } }]
[[action.steps]]
type = "set_props"
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn event_starter_fires_on_live_edits_only_and_cycle_guard_holds() {
    let env = Env::new(EVENTS);
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let s2 = Arc::clone(&seen);
    let calls = Arc::new(AtomicUsize::new(0));
    let inner = appending_exec(Arc::clone(&calls));
    let exec: Arc<dyn StepExecutor> = Arc::new(FnExec(Box::new(move |step, ctx| {
        s2.lock()
            .unwrap()
            .push(ctx.context.active_path.clone().unwrap_or_default());
        inner.execute(step, ctx)
    })));
    let d = start(&env, exec).await;
    // I4: the startup scan of inbox/x.md fires nothing.
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(calls.load(Ordering::SeqCst), 0, "no startup replay");

    // An external edit matching the selector starts a background run…
    std::fs::write(env.vault().join("inbox/x.md"), "# X\nedited\n").unwrap();
    poll(|| calls.load(Ordering::SeqCst) == 1);
    // …an external edit outside the selector does not.
    std::fs::write(env.vault().join("a.md"), "# A\nedited\n").unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(*seen.lock().unwrap(), vec!["inbox/x.md".to_owned()]);
    let jobs = d
        .shared()
        .state()
        .lock()
        .unwrap()
        .list(&cv_state::ListQuery::default())
        .unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].lane, cv_protocol::Lane::Background);
    poll(|| {
        d.shared()
            .state()
            .lock()
            .unwrap()
            .job(&jobs[0].id)
            .unwrap()
            .unwrap()
            .status
            == cv_state::JobStatus::Done
    });

    // The action wrote its own trigger note; that write's daemon-origin echo must not re-start it
    // (the echo is injected as the watcher would send it).
    let mut rx = d.subscribe();
    d.shared().publish(Notification::FileChanged {
        id: None,
        path: "inbox/x.md".into(),
        kind: ChangeKind::Modified,
        hash: None,
        origin: Origin::Daemon,
        from: None,
        replaced_by: None,
    });
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(calls.load(Ordering::SeqCst), 1, "cycle guard: no self-feed");
    while let Ok(n) = rx.try_recv() {
        assert!(
            !matches!(n, Notification::JobUpdated(ref s) if s.status == JobState::Pending),
            "no new job"
        );
    }
    d.shutdown().await.unwrap();
}

/// Round 11 WP-1 (Decision 1): a writer delete recorded as absorbed (auto-file's `trash`) reaches
/// clients as `file_changed { deleted, replaced_by }` through the watcher's echo path.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replaced_delete_reports_the_absorbing_note() {
    let env = Env::new("");
    let d = start(&env, appending_exec(Arc::new(AtomicUsize::new(0)))).await;
    let mut rx = d.subscribe();
    let w = d.shared().writer().expect("writer");
    w.call(|vw| {
        let h = vw.fs().hash("inbox/x.md")?.expect("present");
        vw.delete_replaced("inbox/x.md", h, "a.md")
    })
    .unwrap()
    .unwrap();
    drop(w); // a live handle would keep the writer thread (and shutdown) waiting
    assert!(!env.vault().join("inbox/x.md").exists());
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut got = None;
    while got.is_none() && Instant::now() < deadline {
        match rx.try_recv() {
            Ok(Notification::FileChanged {
                path,
                kind: ChangeKind::Deleted,
                replaced_by,
                ..
            }) if path == "inbox/x.md" => got = Some(replaced_by),
            Ok(_) => {}
            Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    }
    assert_eq!(got, Some(Some("a.md".to_owned())));
    d.shutdown().await.unwrap();
}

#[test]
fn example_config_files_load_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().to_path_buf();
    std::fs::write(
        dir.join("actions.toml"),
        include_str!("../../../../config/examples/actions.toml"),
    )
    .unwrap();
    std::fs::write(
        dir.join("schedules.toml"),
        include_str!("../../../../config/examples/schedules.toml"),
    )
    .unwrap();
    // WP-10's example files (period settings, capture presets, kinds).
    std::fs::write(
        dir.join("captures.toml"),
        include_str!("../../../../config/examples/captures.toml"),
    )
    .unwrap();
    std::fs::write(
        dir.join("kinds.toml"),
        include_str!("../../../../config/examples/kinds.toml"),
    )
    .unwrap();
    // WP-12's files: refine-transcript's agent step validates against them (WP-10 x WP-12 contract).
    std::fs::write(
        dir.join("agents.toml"),
        include_str!("../../../../config/examples/agents.toml"),
    )
    .unwrap();
    std::fs::write(
        dir.join("providers.toml"),
        include_str!("../../../../config/examples/providers.toml"),
    )
    .unwrap();
    // Plan v0-automation-pipelines WP-12: the pipeline config and the source registry.
    std::fs::write(
        dir.join("pipelines.toml"),
        include_str!("../../../../config/examples/pipelines.toml"),
    )
    .unwrap();
    std::fs::write(
        dir.join("sources.toml"),
        include_str!("../../../../config/examples/sources.toml"),
    )
    .unwrap();
    let mut set = cv_actions::ConfigSet::new();
    super::load_config_dir(&dir, &mut set);
    drop(tmp);
    assert!(set.errors().is_empty(), "{:?}", set.errors());
    // Required registrations, not a global count (plan intake-stage-jobs WP-4): the built-in
    // media cleanup, the filing action and every stage action, each armed with its stage marker
    // and at most one service key (the load-time check would have disarmed it otherwise).
    assert!(set.armed(cv_actions::MEDIA_CLEANUP_ACTION).is_some());
    assert_eq!(
        set.armed("intake-converge")
            .and_then(|a| a.steps.first().map(cv_actions::Step::kind)),
        Some(cv_actions::StepKind::IntakeConverge)
    );
    assert_eq!(
        set.armed("file-as-kind").and_then(|a| a.stage),
        Some(cv_ingest::stage::Stage::AutoFile)
    );
    for stage in cv_ingest::stage::Stage::ALL {
        let a = set
            .armed(stage.action_id())
            .unwrap_or_else(|| panic!("{} armed", stage.action_id()));
        assert_eq!(a.stage, Some(stage));
        assert!(crate::steps::action_service_key(a, &set).is_ok());
        assert_eq!(
            a.steps.last().map(cv_actions::Step::kind),
            Some(cv_actions::StepKind::IntakeAdmit)
        );
    }
    assert_eq!(set.pipelines().x.inbox.as_deref(), Some("Clippings"));
    // Plan sources-publication-model WP-1: the example is publication-shape.
    assert_eq!(set.sources().publications().len(), 2);
    assert!(
        set.sources()
            .by_feed("https://example.com/feed.xml")
            .is_some()
    );
    assert!(
        set.armed("search-refresh")
            .unwrap()
            .starters
            .iter()
            .any(|s| matches!(s, cv_actions::Starter::Schedule(_)))
    );
    // Plan intake-stage-jobs WP-8: the guarded reconcile is armed and scheduled; the plain
    // action is not (it stays user-started).
    let guarded = set.armed("intake-reconcile-guarded").unwrap();
    assert!(
        guarded
            .starters
            .iter()
            .any(|s| matches!(s, cv_actions::Starter::Schedule(_)))
    );
    assert!(
        !set.armed("intake-reconcile")
            .unwrap()
            .starters
            .iter()
            .any(|s| matches!(s, cv_actions::Starter::Schedule(_)))
    );
}

const MOVE_ACTIONS: &str = r#"
[[action]]
id = "file-away"
needs = ["active_path"]
[[action.steps]]
type = "move"
to = "archive"
"#;

/// Plan editor-usability-round WP-5 (audit B1): a durable action whose `move` step relocates the
/// note publishes the destination as `open_path` on its terminal `JobUpdated`, so the editor can
/// follow the note instead of orphaning its tab.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn durable_move_publishes_open_path_on_terminal_status() {
    let env = Env::new(MOVE_ACTIONS);
    let d = Daemon::start(
        env.config(),
        DaemonOptions {
            watch: WatchConfig {
                debounce: Duration::from_millis(50),
                echo_ttl: Duration::from_secs(5),
            },
            config_poll: Duration::from_millis(100),
            ..DaemonOptions::default()
        },
    )
    .unwrap()
    .spawn()
    .await
    .unwrap();
    let mut rx = d.subscribe();
    let c = env.client();
    let r = c
        .request(run(
            "file-away",
            json!({}),
            ActionContext {
                active_path: Some("inbox/x.md".into()),
                ..ActionContext::default()
            },
        ))
        .unwrap();
    assert!(r.get("open_path").is_none(), "durable: job id only");
    let job_id = r["job_id"].as_str().unwrap().to_owned();
    let deadline = Instant::now() + Duration::from_secs(10);
    let terminal = loop {
        assert!(Instant::now() < deadline, "no terminal status");
        match rx.try_recv() {
            Ok(Notification::JobUpdated(s)) if s.job_id == job_id => {
                if matches!(s.status, JobState::Pending | JobState::Running) {
                    assert_eq!(s.open_path, None, "non-terminal carries no open_path");
                } else {
                    break s;
                }
            }
            Ok(_) => {}
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    assert_eq!(terminal.status, JobState::Done, "{:?}", terminal.message);
    assert_eq!(terminal.open_path.as_deref(), Some("archive/x.md"));
    d.shutdown().await.unwrap();
}

// --- `search` request (plan semsearch-crate WP-4) ------------------------------------------

/// A fake OpenAI-compatible embedder: every `/embeddings` input gets [`SEARCH_VEC`].
fn fake_embedder() -> MockHttp {
    MockHttp::start(|req| {
        let body: Value = serde_json::from_slice(&req.body).unwrap_or_default();
        let n = body["input"].as_array().map_or(1, Vec::len);
        let data: Vec<Value> = (0..n)
            .map(|i| json!({"index": i, "embedding": SEARCH_VEC}))
            .collect();
        Reply::json(200, json!({ "data": data }).to_string())
    })
}

const SEARCH_VEC: [f32; 3] = [0.1, 0.2, 0.3];

/// A feed stand-in: writes one embedded chunk for `notes/zebra.md` through the runner's shared
/// handle (`StepCtx::search`), in the space the `embed = "emb:m1"` target maps to.
fn feeding_exec() -> Arc<dyn StepExecutor> {
    Arc::new(FnExec(Box::new(|_, ctx| {
        let db = ctx
            .search
            .ok_or_else(|| StepError::failed("no search db"))?;
        let shared = db.shared().map_err(|e| StepError::failed(e.to_string()))?;
        let chunk = cv_search::semsearch::Chunk::new(
            "c1",
            "Zebra",
            "Stripes",
            "synthetic zebra stripes text",
        )
        .with_embedding(SEARCH_VEC.to_vec());
        let space = cv_search::semsearch::Space::new("m1", 3);
        cv_search::index::lock(&shared)
            .upsert_source_in(&space, "notes/zebra.md", "h1", &[chunk])
            .map_err(|e| StepError::failed(e.to_string()))?;
        Ok(StepOutcome::default())
    })))
}

fn search_env(embed_base: &str) -> Env {
    let env = Env::new(
        "[[action]]\nid = \"feed\"\ndurable = false\n[[action.steps]]\ntype = \"search_upsert\"\nembed = \"emb:m1\"\n",
    );
    std::fs::write(
        env.root.join("config/providers.toml"),
        format!(
            "[[provider]]\nid = \"emb\"\nkind = \"openai-compatible\"\nbase_url = \"{embed_base}\"\nlocal = true\n"
        ),
    )
    .unwrap();
    env
}

fn search(c: &mut Client, q: &str) -> cv_protocol::SearchResult {
    let v = c
        .request(Request::Search(cv_protocol::SearchParams {
            query: q.into(),
            limit: 10,
        }))
        .unwrap();
    serde_json::from_value(v).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn search_sees_a_feed_write_in_the_same_daemon_and_is_semantic_with_the_embedder_up() {
    let embedder = fake_embedder();
    let env = search_env(&embedder.url());
    let d = start(&env, feeding_exec()).await;
    let mut c = env.client();
    assert!(
        c.request(Request::Status).unwrap()["config_errors"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    let r = search(&mut c, "zebra");
    assert!(r.hits.is_empty(), "nothing fed yet");
    assert!(!r.semantic, "empty index: keyword-only");

    c.request(run("feed", json!({}), ActionContext::default()))
        .unwrap();
    let r = search(&mut c, "zebra");
    assert!(r.semantic, "embedder up, matching space");
    assert_eq!(r.hits.len(), 1);
    assert_eq!(r.hits[0].path, "notes/zebra.md");
    assert_eq!(r.hits[0].heading, "Stripes");

    let r = search(&mut c, "   ");
    assert!(r.hits.is_empty() && !r.semantic);
    d.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn search_falls_back_to_keyword_only_when_the_embedder_is_down() {
    // Port 9 (discard) on loopback: connection refused → a transport error.
    let env = search_env("http://127.0.0.1:9");
    let d = start(&env, feeding_exec()).await;
    let mut c = env.client();
    c.request(run("feed", json!({}), ActionContext::default()))
        .unwrap();
    let r = search(&mut c, "zebra");
    assert!(!r.semantic, "embedder down: keyword-only");
    assert_eq!(r.hits.len(), 1, "hits still returned");
    assert_eq!(r.hits[0].path, "notes/zebra.md");
    d.shutdown().await.unwrap();
}

/// A slow call runs off the connection's read loop, so a `status` sent after it on
/// the same connection answers first.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_call_does_not_block_its_connection() {
    use cv_protocol::client::RpcClient;
    use cv_protocol::methods;
    const SLOW: &str = "[[action]]\nid = \"slow\"\nneeds = [\"active_path\"]\ndurable = false\n[[action.steps]]\ntype = \"set_props\"\n";
    let env = Env::new(SLOW);
    let exec: Arc<dyn StepExecutor> = Arc::new(FnExec(Box::new(|_, _| {
        std::thread::sleep(Duration::from_millis(1500));
        Ok(StepOutcome::default())
    })));
    let d = start(&env, exec).await;
    let c = Arc::new(
        RpcClient::connect(
            Path::new(&env.vars["CV_SOCKET"]),
            "test",
            cv_index::SCHEMA_VERSION,
        )
        .unwrap(),
    );
    let slow = {
        let c = Arc::clone(&c);
        std::thread::spawn(move || {
            let t = Instant::now();
            c.call::<methods::RunAction>(RunActionParams {
                action_id: "slow".into(),
                params: Map::new(),
                context: ActionContext {
                    active_path: Some("a.md".into()),
                    ..ActionContext::default()
                },
            })
            .unwrap();
            t.elapsed()
        })
    };
    std::thread::sleep(Duration::from_millis(200));
    let t = Instant::now();
    c.call::<methods::Status>(()).unwrap();
    let status_took = t.elapsed();
    let slow_took = slow.join().unwrap();
    assert!(slow_took >= Duration::from_millis(1200), "{slow_took:?}");
    assert!(status_took < Duration::from_millis(800), "{status_took:?}");
    d.shutdown().await.unwrap();
}

/// Plan round-17 WP-2 (audit E2): subscribing to `job_updated` while a job holds a note sends a
/// snapshot `running` notification for the hold right after the subscribe reply.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subscribe_snapshots_current_note_holds() {
    let env = Env::new(HOLD_ACTION);
    let (exec, go_tx) = gated_exec();
    let d = start(&env, exec).await;
    let c = env.client();
    let ctx = ActionContext {
        active_path: Some("a.md".into()),
        ..ActionContext::default()
    };
    let job = c.request(run("refine", json!({}), ctx)).unwrap();
    let job_id = job["job_id"].as_str().unwrap().to_owned();
    let runner = d.shared().runner().unwrap().clone();
    poll(|| !runner.held_notes().is_empty());
    let sub = env.client();
    sub.request(Request::Subscribe(SubscribeParams {
        topics: vec![Topic::JobUpdated],
    }))
    .unwrap();
    let n = sub.next_notification(Duration::from_secs(5)).unwrap();
    let Some(Notification::JobUpdated(s)) = n else {
        panic!("expected a job_updated snapshot, got {n:?}");
    };
    assert_eq!(
        (
            s.job_id.as_str(),
            s.status,
            s.hold.as_ref().map(|h| h.path.as_str()),
            s.hold.as_ref().map(|h| h.label.as_str())
        ),
        (
            job_id.as_str(),
            JobState::Running,
            Some("a.md"),
            Some("Refine")
        )
    );
    go_tx.send(()).unwrap();
    d.shutdown().await.unwrap();
}

/// A holding action (plan round-18 Decision 1: `agent` then a `replace` capture).
const HOLD_ACTION: &str = r#"
[[action]]
id = "refine"
label = "Refine"
needs = ["active_path"]
[[action.steps]]
type = "agent"
agent = "refine-transcript"
output_var = "out"
[[action.steps]]
type = "capture"
target = "active"
mode = "replace"
format = "{{vars.out}}"
"#;

/// An executor whose first step blocks until the returned sender fires (or 10 s pass).
fn gated_exec() -> (Arc<dyn StepExecutor>, std::sync::mpsc::Sender<()>) {
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let go = Mutex::new(go_rx);
    let exec: Arc<dyn StepExecutor> = Arc::new(FnExec(Box::new(move |_, ctx| {
        if ctx.step_index == 0 {
            let _ = go.lock().unwrap().recv_timeout(Duration::from_secs(10));
        }
        Ok(StepOutcome::default())
    })));
    (exec, go_tx)
}

fn active(path: &str) -> ActionContext {
    ActionContext {
        active_path: Some(path.into()),
        ..ActionContext::default()
    }
}

/// Asserts `r` is the `HELD` refusal of `path` by `Refine`.
fn assert_held(r: Result<Value, ClientError>, path: &str) {
    match r {
        Err(ClientError::Rpc(e)) => {
            assert_eq!(e.code, error_codes::HELD, "{e:?}");
            assert_eq!(e.data, Some(json!({ "path": path, "label": "Refine" })));
        }
        other => panic!("expected HELD, got {other:?}"),
    }
}

/// Plan round-18 Decision 2: each of the five client writes that would change a held note is
/// refused with `HELD` (nothing mutated) — its own path, a folder containing it, and a rename
/// whose inbound-link rewrite would touch it — and accepted once the hold is released.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn client_writes_to_a_held_note_are_refused_until_release() {
    let env = Env::new(HOLD_ACTION);
    let vault = env.vault();
    let held_text = "# X\n[[c]]\n";
    std::fs::write(vault.join("inbox/x.md"), held_text).unwrap();
    std::fs::write(vault.join("c.md"), "# C\n").unwrap();
    let (exec, go_tx) = gated_exec();
    let d = start(&env, exec).await;
    let c = env.client();
    c.request(run("refine", json!({}), active("inbox/x.md")))
        .unwrap();
    let runner = d.shared().runner().unwrap().clone();
    poll(|| !runner.held_notes().is_empty());
    let held = "inbox/x.md";
    let write = || {
        let cur = std::fs::read(vault.join(held)).unwrap();
        Request::WriteNote(cv_protocol::WriteNoteParams {
            id: None,
            path: held.into(),
            content: "# changed\n".into(),
            base_hash: ContentHash::of(&cur).as_str().to_owned(),
        })
    };
    assert_held(c.request(write()), held);
    assert_held(
        c.request(Request::NoteSetBool(cv_protocol::NoteSetBoolParams {
            id: None,
            path: held.into(),
            key: "done".into(),
            value: true,
        })),
        held,
    );
    assert_held(
        c.request(Request::Rename(cv_protocol::RenameParams {
            id: None,
            from: held.into(),
            to: "inbox/y.md".into(),
        })),
        held,
    );
    // An unheld note whose backlink source (the rewrite set) is held.
    assert_held(
        c.request(Request::Rename(cv_protocol::RenameParams {
            id: None,
            from: "c.md".into(),
            to: "d.md".into(),
        })),
        held,
    );
    assert_held(
        c.request(Request::Delete(cv_protocol::DeleteParams {
            id: None,
            path: held.into(),
            mode: cv_protocol::DeleteMode::Trash,
        })),
        held,
    );
    assert_held(
        c.request(Request::Delete(cv_protocol::DeleteParams {
            id: None,
            path: "inbox".into(),
            mode: cv_protocol::DeleteMode::Trash,
        })),
        held,
    );
    assert_held(
        c.request(Request::DeleteNote(cv_protocol::DeleteNoteParams {
            id: None,
            path: held.into(),
            attachments: Vec::new(),
            mode: cv_protocol::DeleteMode::Trash,
        })),
        held,
    );
    // Nothing moved, rewritten or trashed.
    assert_eq!(
        std::fs::read_to_string(vault.join(held)).unwrap(),
        held_text
    );
    assert!(vault.join("c.md").exists() && !vault.join("d.md").exists());
    assert!(!vault.join("inbox/y.md").exists());
    go_tx.send(()).unwrap();
    poll(|| runner.held_notes().is_empty());
    // Released: the same requests go through.
    c.request(Request::Rename(cv_protocol::RenameParams {
        id: None,
        from: "c.md".into(),
        to: "d.md".into(),
    }))
    .unwrap();
    assert!(c.request(write()).unwrap().get("written").is_some());
    assert_eq!(
        std::fs::read_to_string(vault.join(held)).unwrap(),
        "# changed\n"
    );
    d.shutdown().await.unwrap();
}

/// Plan round-18 Decision 2 (audit E2): the refusal runs inside the writer job, so a write that
/// entered its handler before the hold existed but reaches the writer after it is refused, while
/// one the writer executed before the hold lands.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn held_check_runs_in_the_writer_not_the_handler() {
    let env = Env::new(HOLD_ACTION);
    let vault = env.vault();
    let (exec, go_tx) = gated_exec();
    let d = start(&env, exec).await;
    let c = env.client();
    // Before the hold: executed by the writer, lands.
    let before = c
        .request(Request::WriteNote(cv_protocol::WriteNoteParams {
            id: None,
            path: "a.md".into(),
            content: "# before\n".into(),
            base_hash: ContentHash::of(b"# A\n").as_str().to_owned(),
        }))
        .unwrap();
    assert!(before.get("written").is_some(), "{before:?}");
    let before_hash = ContentHash::of(b"# before\n").as_str().to_owned();
    // Park the writer, queue a write behind it, then start the hold.
    let w = d.shared().writer().unwrap();
    let (park_tx, park_rx) = std::sync::mpsc::channel::<()>();
    let parked = std::thread::spawn(move || {
        w.call(move |_| {
            let _ = park_rx.recv_timeout(Duration::from_secs(10));
        })
        .unwrap();
    });
    let env_vars = env.vars.clone();
    let late = std::thread::spawn(move || {
        let c = Client::connect(
            Path::new(&env_vars["CV_SOCKET"]),
            "test",
            cv_index::SCHEMA_VERSION,
        )
        .unwrap();
        c.request(Request::WriteNote(cv_protocol::WriteNoteParams {
            id: None,
            path: "a.md".into(),
            content: "# late\n".into(),
            base_hash: before_hash,
        }))
    });
    // Let the late write reach (and queue behind) the parked writer.
    std::thread::sleep(Duration::from_millis(300));
    c.request(run("refine", json!({}), active("a.md"))).unwrap();
    let runner = d.shared().runner().unwrap().clone();
    poll(|| !runner.held_notes().is_empty());
    park_tx.send(()).unwrap();
    parked.join().unwrap();
    assert_held(late.join().unwrap(), "a.md");
    assert_eq!(
        std::fs::read_to_string(vault.join("a.md")).unwrap(),
        "# before\n"
    );
    go_tx.send(()).unwrap();
    d.shutdown().await.unwrap();
}
#[cfg(test)]
#[path = "tests_note_id.rs"]
mod tests_note_id;

#[cfg(test)]
#[path = "tests_replica.rs"]
mod tests_replica;

#[cfg(test)]
#[path = "tests_hub.rs"]
mod tests_hub;

/// Every start-time and live trigger armed at once: a schedule, an event starter on `inbox/`, the
/// convergence sweep and the maildir watch.
const TRIGGERS: &str = r#"
[[action]]
id = "tick"
starters = [{ type = "schedule", every = "1h" }]
[[action.steps]]
type = "set_props"

[[action]]
id = "on-inbox"
starters = [{ type = "event", kinds = ["created", "modified"], origin = "external", selector = { folder = "inbox" } }]
[[action.steps]]
type = "set_props"

[[action]]
id = "intake-converge"
resources = { note = false, keys = ["intake::converge"] }
[[action.steps]]
type = "intake_converge"

[[action]]
id = "track-mail"
resources = { note = false, keys = ["tracker::mail"] }
[[action.steps]]
type = "track_mail"

[[action]]
id = "asked"
[[action.steps]]
type = "set_props"
"#;

fn noop_exec() -> Arc<dyn StepExecutor> {
    Arc::new(FnExec(Box::new(|_, _| Ok(StepOutcome::default()))))
}

/// The action ids of every job in the queue, whatever its state, sorted.
fn queued_actions(d: &RunningDaemon) -> Vec<String> {
    let mut ids: Vec<String> = d
        .shared()
        .state()
        .lock()
        .unwrap()
        .list(&cv_state::ListQuery::default())
        .unwrap()
        .into_iter()
        .map(|j| serde_json::from_value::<super::JobParams>(j.params).unwrap())
        .map(|p| p.action_id)
        .collect();
    ids.sort();
    ids
}

fn scheduled(d: &RunningDaemon) -> bool {
    let state = d.shared().state().lock().unwrap();
    state.schedule_last_run("tick").unwrap().is_some()
}

/// Plan multi-host-hub WP-3: the same start, external edit and mail drop enqueue three runs and
/// seed the schedule with automation on, and nothing at all with it off, where a command run
/// still completes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn automation_off_holds_every_trigger_but_runs_commands() {
    for off in [false, true] {
        let mut env = Env::new(TRIGGERS);
        let maildir = env.root.join("mail");
        std::fs::create_dir_all(maildir.join("new")).unwrap();
        std::fs::write(
            env.root.join("config/pipelines.toml"),
            format!(
                "[mail]\nenabled = true\nmaildir = \"{}\"\n",
                maildir.display()
            ),
        )
        .unwrap();
        if off {
            env.vars.insert("CV_AUTOMATION".into(), "off".into());
        }
        let d = start(&env, noop_exec()).await;
        let c = env.client();
        let status = c.request(Request::Status).unwrap();
        assert_eq!(status["config_errors"], json!([]));
        assert_eq!(status["automation"], if off { "off" } else { "on" });

        // Time for the maildir watcher (if any) to be built before the drop.
        std::thread::sleep(Duration::from_millis(300));
        let mut rx = d.subscribe();
        std::fs::write(env.vault().join("inbox/x.md"), "# X\nedited\n").unwrap();
        let drop_mail = || {
            std::fs::write(
                maildir.join("new/1"),
                "From: a@x.example\r\nSubject: hi\r\n\r\nbody\r\n",
            )
            .unwrap();
        };
        drop_mail();
        poll(
            || matches!(rx.try_recv(), Ok(Notification::FileChanged { ref path, .. }) if path == "inbox/x.md"),
        );

        if off {
            // The watcher delivered the edit; allow a starter or mail watch time to act on it.
            std::thread::sleep(Duration::from_millis(500));
            assert_eq!(queued_actions(&d), Vec::<String>::new());
            assert!(!scheduled(&d), "no schedule_runs row");

            let r = c
                .request(run(
                    "asked",
                    json!({}),
                    ActionContext {
                        active_path: Some("a.md".into()),
                        ..ActionContext::default()
                    },
                ))
                .unwrap();
            let id = r["job_id"].as_str().unwrap().to_owned();
            poll(|| {
                d.shared()
                    .state()
                    .lock()
                    .unwrap()
                    .job(&id)
                    .unwrap()
                    .unwrap()
                    .status
                    == cv_state::JobStatus::Done
            });
            assert_eq!(queued_actions(&d), ["asked"]);
            assert!(!scheduled(&d), "no schedule_runs row");
        } else {
            poll(|| {
                drop_mail();
                queued_actions(&d) == ["intake-converge", "on-inbox", "track-mail"] && scheduled(&d)
            });
        }
        drop(c);
        d.shutdown().await.unwrap();
    }
}

/// Plan multi-host-hub WP-3: a hot reload that changes `sources.toml` reloads either way but
/// enqueues the re-match only with automation on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn automation_off_reloads_sources_without_a_rematch() {
    const REMATCH: &str = r#"
[[action]]
id = "intake-reconcile"
resources = { note = false, keys = ["tracker::reconcile"] }
[[action.steps]]
type = "intake_reconcile"
"#;
    for off in [false, true] {
        let mut env = Env::new(REMATCH);
        if off {
            env.vars.insert("CV_AUTOMATION".into(), "off".into());
        }
        let d = start(&env, noop_exec()).await;
        let mut c = env.client();
        c.request(Request::Subscribe(SubscribeParams {
            topics: vec![Topic::ConfigReloaded],
        }))
        .unwrap();
        std::fs::write(
            env.root.join("config/sources.toml"),
            include_str!("../../../../config/examples/sources.toml"),
        )
        .unwrap();
        // The reload enqueues (or not) before it broadcasts.
        let errors = loop_reloaded(&mut c);
        assert!(errors.is_empty(), "{errors:?}");
        let runner = d.shared().runner().unwrap();
        assert!(!runner.config().sources().publications().is_empty());
        let want: &[&str] = if off { &[] } else { &["intake-reconcile"] };
        assert_eq!(queued_actions(&d), want);
        drop(c);
        d.shutdown().await.unwrap();
    }
}

/// The errors of the next `config_reloaded` notification.
fn loop_reloaded(c: &mut Client) -> Vec<String> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(Instant::now() < deadline, "no config_reloaded");
        if let Some(Notification::ConfigReloaded { errors }) =
            c.next_notification(Duration::from_millis(200)).unwrap()
        {
            return errors;
        }
    }
}

/// Plan multi-host-hub WP-4: `cv tracker seed` over the socket, with automation off. A failed
/// feed beside a good one is a completed job whose output is printed, and an error exit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tracker_seed_reports_a_failed_source_and_exits_non_zero() {
    let feed = "<rss><channel><item><title>Secret title</title><link>https://b.example/1</link><pubDate>Tue, 01 Dec 2026 08:00:00 GMT</pubDate></item></channel></rss>";
    let http = MockHttp::start(move |req| match req.target.as_str() {
        "/good" => Reply::new(200, feed.to_owned()),
        _ => Reply::new(404, Vec::new()),
    });
    let mut env = Env::new(include_str!("../../../../config/examples/actions.toml"));
    env.vars.insert("CV_AUTOMATION".into(), "off".into());
    for (name, text) in [
        (
            "captures.toml",
            include_str!("../../../../config/examples/captures.toml").to_owned(),
        ),
        (
            "kinds.toml",
            include_str!("../../../../config/examples/kinds.toml").to_owned(),
        ),
        ("pipelines.toml", "[blogs]\nenabled = true\n".to_owned()),
        (
            "sources.toml",
            format!(
                "[[blog]]\nname = \"Good\"\nlink = \"{0}/good\"\n[[blog]]\nname = \"Gone\"\nlink = \"{0}/gone\"\n",
                http.url()
            ),
        ),
    ] {
        std::fs::write(env.root.join("config").join(name), text).unwrap();
    }
    let d = start(&env, Arc::new(super::ProductionExecutor)).await;
    let config = env.config();
    let (exit, err) = tokio::task::spawn_blocking(move || {
        let cmd = crate::jobs::Command::TrackerSeed {
            before: "2026-12-10T12:00:00-06:00".into(),
            apply: true,
        };
        let exit = crate::jobs::execute(&config, &cmd);
        (exit, crate::jobs::call(&config, &cmd).unwrap_err())
    })
    .await
    .unwrap();
    assert_eq!(exit, 1);
    assert_eq!(
        err.to_string(),
        "1 source(s) could not be read; nothing was recorded for them"
    );
    let rows = cv_state::StateReader::open(&env.config().state_db)
        .unwrap()
        .tracker_items_with_status(&cv_state::IntakeQuery::default())
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1, Some('-'));
    // The typed result: the counts, the failed source, and no item title.
    let c = env.client();
    let r = c
        .call::<cv_protocol::methods::TrackerSeed>(cv_protocol::TrackerSeedParams {
            before: "2026-12-10T12:00:00-06:00".into(),
            apply: false,
        })
        .unwrap();
    assert_eq!(r.status, JobState::Done);
    assert!(!serde_json::to_string(&r).unwrap().contains("Secret title"));
    let o = r.outcome.unwrap();
    assert_eq!((o.kinds[1].seen, o.kinds[1].failed), (1, 1));
    assert_eq!(o.failed_sources[0].name, "Gone");
    assert_eq!(
        rpc_code(
            c.request(Request::TrackerSeed(cv_protocol::TrackerSeedParams {
                before: "2026-12-10".into(),
                apply: false,
            }))
        ),
        error_codes::INVALID_PARAMS
    );
    drop(c);
    d.shutdown().await.unwrap();
}

/// An [`Env`] whose config has the blog tracker on with `sources`, and automation off.
fn blog_env(actions: &str, sources: String) -> Env {
    let mut env = Env::new(actions);
    env.vars.insert("CV_AUTOMATION".into(), "off".into());
    for (name, text) in [
        (
            "captures.toml",
            include_str!("../../../../config/examples/captures.toml").to_owned(),
        ),
        (
            "kinds.toml",
            include_str!("../../../../config/examples/kinds.toml").to_owned(),
        ),
        ("pipelines.toml", "[blogs]\nenabled = true\n".to_owned()),
        ("sources.toml", sources),
    ] {
        std::fs::write(env.root.join("config").join(name), text).unwrap();
    }
    env
}

fn backfill_request(source: &str) -> Request {
    Request::TrackerBackfill(cv_protocol::TrackerBackfillParams {
        source: source.into(),
        apply: false,
    })
}

/// Plan tracker-backfill: a dry run over the socket, and the requests that queue nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tracker_backfill_dry_run_over_the_socket_and_refusals() {
    let body = "word ".repeat(120);
    let feed = format!(
        "<rss xmlns:content=\"http://purl.org/rss/1.0/modules/content/\"><channel><item><title>Secret title</title><link>https://b.example/secret-post</link><pubDate>Tue, 01 Dec 2026 08:00:00 GMT</pubDate><content:encoded><![CDATA[<p>{body}</p>]]></content:encoded></item></channel></rss>"
    );
    let http = MockHttp::start(move |req| match req.target.as_str() {
        "/full" => Reply::new(200, feed.clone()),
        "/auto" => Reply::new(200, "<rss><channel></channel></rss>".to_owned()),
        _ => Reply::new(404, Vec::new()),
    });
    let full = format!("{}/full", http.url());
    let env = blog_env(
        include_str!("../../../../config/examples/actions.toml"),
        format!(
            "[[blog]]\nname = \"Full\"\nlink = \"{full}\"\nbody = \"full\"\n[[blog]]\nname = \"Auto\"\nlink = \"{0}/auto\"\n",
            http.url()
        ),
    );
    let d = start(&env, Arc::new(super::ProductionExecutor)).await;
    let c = env.client();
    // The cutoff seed records the post as `skipped`.
    let seeded = c
        .call::<cv_protocol::methods::TrackerSeed>(cv_protocol::TrackerSeedParams {
            before: "2026-12-10T12:00:00-06:00".into(),
            apply: true,
        })
        .unwrap();
    assert_eq!(seeded.status, JobState::Done);
    let r = c
        .call::<cv_protocol::methods::TrackerBackfill>(cv_protocol::TrackerBackfillParams {
            source: full.clone(),
            apply: false,
        })
        .unwrap();
    assert_eq!(r.status, JobState::Done, "{:?}", r.message);
    assert_eq!(
        (&r.counts["apply"], &r.counts["listed"]),
        (&json!(false), &json!(1))
    );
    assert_eq!(
        (&r.counts["missing"], &r.counts["failed"]),
        (&json!(1), &json!(0))
    );
    let wire = serde_json::to_string(&r).unwrap();
    for secret in ["Secret title", "secret-post", http.url().as_str()] {
        assert!(!wire.contains(secret), "{secret}");
    }
    let queued = queued_actions(&d);
    for source in [
        "https://unknown.example/feed".to_owned(),
        format!("{}/auto", http.url()),
    ] {
        assert_eq!(
            rpc_code(c.request(backfill_request(&source))),
            error_codes::INVALID_PARAMS
        );
    }
    assert_eq!(queued_actions(&d), queued);
    drop(c);
    d.shutdown().await.unwrap();
}

/// A `track-blogs` action that does more than the one step is refused, and no action at all is
/// unknown; neither queues a job.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tracker_backfill_refuses_a_changed_or_absent_action() {
    let two_steps = "[[action]]\nid = \"track-blogs\"\nlabel = \"Track blogs\"\nresources = { note = false, keys = [\"tracker::blogs\"] }\n[[action.steps]]\ntype = \"track_blogs\"\n[[action.steps]]\ntype = \"track_blogs\"\n";
    let feed = "https://b.example/feed";
    for (actions, code) in [
        (two_steps, error_codes::INVALID_PARAMS),
        ("", error_codes::NOT_FOUND),
    ] {
        let env = blog_env(
            actions,
            format!("[[blog]]\nname = \"Full\"\nlink = \"{feed}\"\nbody = \"full\"\n"),
        );
        let d = start(&env, noop_exec()).await;
        let c = env.client();
        assert_eq!(rpc_code(c.request(backfill_request(feed))), code);
        assert!(queued_actions(&d).is_empty());
        drop(c);
        d.shutdown().await.unwrap();
    }
}

/// A scheduled `track-blogs` job and a backfill job are two jobs, whichever is queued first, and
/// the shared resource keys let only one run at a time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tracker_backfill_and_a_scheduled_run_both_run_one_after_the_other() {
    for scheduled_first in [true, false] {
        let env = blog_env(
            include_str!("../../../../config/examples/actions.toml"),
            String::new(),
        );
        let running = Arc::new(AtomicUsize::new(0));
        let most = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(AtomicUsize::new(0));
        let exec: Arc<dyn StepExecutor> = {
            let (running, most, release) = (
                Arc::clone(&running),
                Arc::clone(&most),
                Arc::clone(&release),
            );
            Arc::new(FnExec(Box::new(move |_, _| {
                most.fetch_max(running.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                while release.load(Ordering::SeqCst) == 0 {
                    std::thread::sleep(Duration::from_millis(10));
                }
                running.fetch_sub(1, Ordering::SeqCst);
                Ok(StepOutcome::default())
            })))
        };
        let d = start(&env, exec).await;
        let runner = d.shared().runner().unwrap();
        let config = runner.config();
        let action = config.armed("track-blogs").unwrap();
        let enqueue = |scheduled: bool| {
            if scheduled {
                let req = super::RunRequest::schedule(action, 0);
                runner.inner.enqueue_scheduled(action, req).unwrap()
            } else {
                let mut params = Map::new();
                crate::steps::tracker::backfill::insert_params(&mut params, "a", true);
                let req = super::RunRequest::command(params, ActionContext::default());
                runner.enqueue(action, req).unwrap()
            }
        };
        let status = |id: &str| {
            let state = d.shared().state().lock().unwrap();
            state.job(id).unwrap().unwrap().status
        };
        let first = enqueue(scheduled_first);
        poll(|| running.load(Ordering::SeqCst) == 1);
        let second = enqueue(!scheduled_first);
        assert_ne!(first, second);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(status(&second), cv_state::JobStatus::Queued);
        release.store(1, Ordering::SeqCst);
        poll(|| {
            [&first, &second]
                .iter()
                .all(|id| status(id) == cv_state::JobStatus::Done)
        });
        assert_eq!(most.load(Ordering::SeqCst), 1);
        d.shutdown().await.unwrap();
    }
}
