//! `vault_apply` through a daemon on a scratch repository: the request, `cv vault apply`, and the
//! start after an interrupted apply.

use std::collections::HashMap;
use std::os::unix::net::UnixStream;

use cv_actions::{Step as ActionStep, StepKind};
use cv_protocol::client::{ClientError, RpcClient};
use cv_protocol::{
    ActionContext, CreateNoteParams, Notification, RpcError, RunActionParams, SubscribeParams,
    Topic, TrackerOutcome, VaultApplyParams, VaultApplyResult, error_codes, methods as m,
};
use cv_state::{ListQuery, TrackerItem};
use cv_vault::WatchConfig;

use super::*;
use crate::runner::StepExecutor;
use crate::steps::{StepCtx, StepError, StepOutcome};
use crate::vault_git::{apply_command, apply_outcome};
use crate::{Config, Daemon, DaemonOptions, RunningDaemon};

/// Starts on what others put into `inbox/`, and an action that holds its note.
const ACTIONS: &str = r#"
[[action]]
id = "on-inbox"
starters = [{ type = "event", kinds = ["created"], origin = "external", selector = { folder = "inbox" } }]
[[action.steps]]
type = "set_props"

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

/// Steps do nothing; an `agent` step waits for `go` first.
struct Exec {
    go: Mutex<std::sync::mpsc::Receiver<()>>,
}

impl StepExecutor for Exec {
    fn execute(
        &self,
        step: &ActionStep,
        _: &mut StepCtx<'_>,
    ) -> std::result::Result<StepOutcome, StepError> {
        if step.kind == StepKind::Agent {
            let go = self.go.lock().unwrap();
            let _ = go.recv_timeout(Duration::from_secs(10));
        }
        Ok(StepOutcome::default())
    }
}

fn config(env: &Env) -> Config {
    let dir = env.dir.path();
    let conf = dir.join("config");
    std::fs::create_dir_all(&conf).unwrap();
    for (name, text) in [
        ("actions.toml", ACTIONS),
        (
            "agents.toml",
            include_str!("../../../config/examples/agents.toml"),
        ),
        (
            "providers.toml",
            include_str!("../../../config/examples/providers.toml"),
        ),
    ] {
        std::fs::write(conf.join(name), text).unwrap();
    }
    resolved(env)
}

fn resolved(env: &Env) -> Config {
    let dir = env.dir.path();
    let vars: HashMap<&str, PathBuf> = HashMap::from([
        ("HOME", dir.join("home")),
        ("CV_VAULT", env.path("vault")),
        ("CV_STATE_DB", dir.join("state.db")),
        ("CV_SEARCH_DB", dir.join("search.db")),
        ("CV_INDEX_DB", dir.join("index.db")),
        ("CV_CONFIG_DIR", dir.join("config")),
        ("CV_SOCKET", dir.join("run/d.sock")),
    ]);
    Config::resolve(|k| vars.get(k).map(|v| v.display().to_string())).unwrap()
}

fn begin_start(env: &Env) -> anyhow::Result<Daemon> {
    let opts = DaemonOptions {
        watch: WatchConfig {
            debounce: Duration::from_millis(50),
            echo_ttl: Duration::from_secs(5),
        },
        config_poll: Duration::from_millis(100),
        ..DaemonOptions::default()
    };
    Daemon::start(config(env), opts)
}

/// Serves; the sender lets a waiting `agent` step go on.
async fn serve(d: Daemon) -> (RunningDaemon, std::sync::mpsc::Sender<()>) {
    let (go_tx, go) = std::sync::mpsc::channel();
    let exec = Arc::new(Exec { go: Mutex::new(go) });
    (d.spawn_with(exec).await.unwrap(), go_tx)
}

async fn start(env: &Env) -> (RunningDaemon, std::sync::mpsc::Sender<()>) {
    serve(begin_start(env).unwrap()).await
}

fn client(env: &Env) -> RpcClient {
    let socket = env.dir.path().join("run/d.sock");
    RpcClient::connect(&socket, "test", cv_index::SCHEMA_VERSION).unwrap()
}

fn request(c: &RpcClient, commit: &str) -> std::result::Result<VaultApplyResult, ClientError> {
    let commit = commit.to_owned();
    c.call::<m::VaultApply>(VaultApplyParams { commit })
}

fn poll(mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while Instant::now() < end {
        if f() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("condition not reached");
}

/// The notes `on-inbox` was started for.
fn started(env: &Env) -> Vec<String> {
    let jobs = env.state.lock().unwrap().list(&ListQuery::default());
    let mut paths: Vec<String> = jobs
        .unwrap()
        .into_iter()
        .filter(|j| j.job_type == "action:on-inbox")
        .map(|j| {
            let path = &j.params["context"]["active_path"];
            path.as_str().unwrap().to_owned()
        })
        .collect();
    paths.sort();
    paths
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_applies_the_commit_and_reports_each_change_once() {
    let (env, target) = scenario();
    drop(env.bound_writer());
    let (d, _go) = start(&env).await;
    let c = client(&env);
    let topics = vec![Topic::FileChanged];
    c.call::<m::Subscribe>(SubscribeParams { topics }).unwrap();

    let VaultApplyResult::Applied {
        commit,
        files,
        moves,
        copies,
    } = request(&c, &target).unwrap()
    else {
        panic!("not applied");
    };
    assert_eq!((commit.as_str(), moves, copies), (target.as_str(), 4, 0));
    assert!(files > 0);
    assert_eq!(env.head(), target);
    assert_eq!(env.git(&["status", "--porcelain", "-uall"]), "");
    assert_eq!(env.ids()["edited moved.md"], "edited.md");

    let mut seen = BTreeMap::new();
    while let Some(n) = c.next_notification(Duration::from_millis(600)).unwrap() {
        if let Notification::FileChanged {
            path, kind, origin, ..
        } = n
        {
            assert_eq!(origin, Origin::External);
            *seen.entry(format!("{path} {kind:?}")).or_insert(0) += 1;
        }
    }
    assert_eq!(seen["fresh/new.md Created"], 1);
    assert_eq!(seen["edit.md Modified"], 1);
    assert_eq!(seen["gone/only.md Deleted"], 1);
    assert_eq!(seen["edited moved.md Modified"], 1);
    assert_eq!(seen.values().max(), Some(&1), "{seen:?}");

    assert_eq!(
        request(&c, &target).unwrap(),
        VaultApplyResult::AlreadyThere
    );
    d.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_a_full_commit_id_reaches_git() {
    let env = Env::new(&[]);
    let (d, _go) = start(&env).await;
    let c = client(&env);
    let code = |commit: &str| match request(&c, commit) {
        Err(ClientError::Rpc(RpcError { code, .. })) => code,
        other => panic!("{commit}: {other:?}"),
    };
    let upper = "A".repeat(40);
    for bad in ["", "HEAD", "master", &env.head()[..12], &upper, "--all"] {
        assert_eq!(code(bad), error_codes::INVALID_PARAMS, "{bad}");
    }
    assert_eq!(code(&"a".repeat(41)), error_codes::INVALID_PARAMS);
    assert_eq!(code(&"a".repeat(40)), error_codes::INTERNAL_ERROR);
    d.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_command_has_an_exit_code_and_a_line_for_every_answer() {
    let env = Env::new(&[]);
    let target = env.next(|e| e.write("vault/seed.md", "new\n"));
    let orphan = env.git(&["commit-tree", "HEAD^{tree}", "-m", "orphan"]);
    let command = |commit: &str| apply_command(Ok(config(&env)), commit);
    assert_eq!(
        command(&target),
        (75, "not now: the daemon is not running".into())
    );
    let (d, _go) = start(&env).await;

    let marker = || env.write(".git/MERGE_HEAD", "x\n");
    let unmerged = || {
        let blob = env.git(&["rev-parse", "HEAD:vault/seed.md"]);
        for stage in ["1", "2"] {
            // Two stages of a path outside the vault, as a failed merge leaves them.
            let line = format!("100644 {blob} {stage}\tconflict\n");
            let git = Git::new(env.path(""));
            git.run(&["update-index", "--index-info"], line.as_bytes())
                .unwrap();
        }
    };
    type Act<'a> = &'a dyn Fn();
    let cases: [(&str, Act<'_>, Act<'_>, i32, &str); 7] = [
        (
            &target,
            &|| env.write("vault/seed.md", "mine\n"),
            &|| env.write("vault/seed.md", "seed\n"),
            75,
            "not now: 1 changed paths have uncommitted edits",
        ),
        (
            &target,
            &|| env.write(".git/index.lock", ""),
            &|| env.remove(".git/index.lock"),
            75,
            "not now: another process holds a git lock",
        ),
        (
            &orphan,
            &|| {},
            &|| {},
            75,
            "not now: the commit does not descend from HEAD",
        ),
        (
            &target,
            &|| drop(env.git(&["checkout", "-q", "--detach"])),
            &|| drop(env.git(&["checkout", "-q", "master"])),
            1,
            "refused: master is not checked out",
        ),
        (
            &target,
            &marker,
            &|| env.remove(".git/MERGE_HEAD"),
            1,
            "refused: a merge, rebase, cherry-pick or revert is in progress",
        ),
        (
            &target,
            &unmerged,
            &|| drop(env.git(&["update-index", "--force-remove", "conflict"])),
            1,
            "refused: the git index has unmerged entries",
        ),
        (
            "no-such-branch",
            &|| {},
            &|| {},
            1,
            "git rev-parse: exit status 1",
        ),
    ];
    let head = env.head();
    for (commit, set, undo, code, line) in cases {
        set();
        assert_eq!(command(commit), (code, line.to_owned()));
        undo();
        assert_eq!(env.head(), head, "{line}");
    }
    assert_eq!(
        command(&target),
        (0, "applied 1 files, 0 moves, 0 conflict copies".to_owned())
    );
    // Any name git knows will do here.
    assert_eq!(command("master"), (0, "already at the commit".into()));
    d.shutdown().await.unwrap();
}

/// The answers no scratch repository gives on demand.
#[test]
fn answers_that_need_a_race_or_a_broken_daemon_have_exit_codes() {
    let rpc = |code| {
        Err(ClientError::Rpc(RpcError {
            code,
            message: "text".into(),
            data: None,
        }))
    };
    let later = |why| Ok(VaultApplyResult::Later(why));
    for (answer, want) in [
        (later(Later::HeadMoved), 75),
        (later(Later::Held(2)), 75),
        (rpc(error_codes::UNAVAILABLE), 75),
        (Err(ClientError::TimedOut(1)), 75),
        (Err(ClientError::Disconnected), 75),
        (rpc(error_codes::INTERNAL_ERROR), 1),
        (rpc(error_codes::METHOD_NOT_FOUND), 1),
        (Err(ClientError::Protocol("text".into())), 1),
    ] {
        let label = format!("{answer:?}");
        assert_eq!(apply_outcome(answer).0, want, "{label}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_note_in_use_by_a_job_puts_the_apply_off() {
    let env = Env::new(&[("vault/held.md", "old\n"), ("vault/free.md", "old\n")]);
    let target = env.next(|e| {
        e.write("vault/held.md", "new\n");
        e.write("vault/free.md", "new\n");
    });
    let (d, go) = start(&env).await;
    let c = client(&env);
    c.call::<m::RunAction>(RunActionParams {
        action_id: "refine".into(),
        params: serde_json::Map::new(),
        context: ActionContext {
            active_path: Some("held.md".into()),
            ..ActionContext::default()
        },
    })
    .unwrap();
    let runner = d.shared().runner().unwrap().clone();
    poll(|| !runner.held_notes().is_empty());
    let held = VaultApplyResult::Later(Later::Held(1));
    assert_eq!(request(&c, &target).unwrap(), held);
    assert_eq!(env.read("vault/free.md"), "old\n");

    go.send(()).unwrap();
    poll(|| runner.held_notes().is_empty());
    let done = request(&c, &target).unwrap();
    assert!(matches!(done, VaultApplyResult::Applied { files: 2, .. }));
    d.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_applied_note_starts_external_actions_and_the_daemons_own_does_not() {
    let env = Env::new(&[]);
    let target = env.next(|e| e.write("vault/inbox/applied.md", "applied\n"));
    let (d, _go) = start(&env).await;
    let c = client(&env);
    c.call::<m::CreateNote>(CreateNoteParams {
        path: "inbox/own.md".into(),
        content: "own\n".into(),
    })
    .unwrap();
    // The daemon's own event is handled before those of the apply.
    request(&c, &target).unwrap();
    poll(|| !started(&env).is_empty());
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(started(&env), ["inbox/applied.md"]);
    d.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_read_tick_that_came_with_a_rename_reaches_read_sync() {
    let note = |read: bool| format!("---\nread: {read}\n---\n{}", long("body"));
    let env = Env::new(&[("vault/item.md", &note(false))]);
    let target = env.next(|e| {
        e.rename("vault/item.md", "vault/filed/item.md");
        e.write("vault/filed/item.md", &note(true));
    });
    drop(env.bound_writer());
    let item = TrackerItem {
        source_kind: "blog".into(),
        source_key: "k".into(),
        item_id: "1".into(),
        title: "T".into(),
        url: "https://example.test/1".into(),
        first_seen_ms: 1,
        day: "2026-01-02".into(),
        outcome: TrackerOutcome::Note,
        score: None,
        full_body: None,
        // Rows do not follow a rename by themselves, so this one names the new path already.
        note_path: Some("filed/item.md".into()),
        source_name: None,
        duration_s: None,
        word_count: None,
        access: None,
        complete: None,
        full_word_count: None,
    };
    env.state
        .lock()
        .unwrap()
        .insert_tracker_item(&item)
        .unwrap();
    let status = || {
        let db = env.state.lock().unwrap();
        db.tracker_item_status("blog", "k", "1").unwrap().unwrap()
    };
    let (d, _go) = start(&env).await;
    // Read-sync takes its first look at the notes in the background.
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(status(), None);
    let done = request(&client(&env), &target).unwrap();
    assert!(matches!(done, VaultApplyResult::Applied { moves: 1, .. }));
    poll(|| status() == Some('x'));
    d.shutdown().await.unwrap();
}

/// The writer is kept busy, so the client is gone before the apply's turn comes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_apply_outlives_its_client() {
    let env = Env::new(&[]);
    let target = env.next(|e| e.write("vault/seed.md", "new\n"));
    let (d, _go) = start(&env).await;
    let writer = d.shared().writer().unwrap();
    let (release, wait) = std::sync::mpsc::channel::<()>();
    let busy = std::thread::spawn(move || {
        writer.call(move |_| wait.recv_timeout(Duration::from_secs(10)).is_ok())
    });

    let mut socket = UnixStream::connect(env.dir.path().join("run/d.sock")).unwrap();
    let version = cv_protocol::PROTOCOL_VERSION;
    for (id, method, params) in [
        (
            1,
            "hello",
            serde_json::json!({"protocol_version": version, "client": "t"}),
        ),
        (2, "vault_apply", serde_json::json!({"commit": target})),
    ] {
        let line =
            serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(socket, "{line}").unwrap();
    }
    poll(|| env.path(".git").join(format!("{STAGING}0")).exists());
    drop(socket);
    std::thread::sleep(Duration::from_millis(200));
    assert_ne!(env.head(), target);
    release.send(()).unwrap();
    assert!(busy.join().unwrap().unwrap());
    poll(|| env.head() == target && !env.path(".git").join(MARKER).exists());
    assert_eq!(env.read("vault/seed.md"), "new\n");
    d.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_start_finishes_an_interrupted_apply_first_and_then_reports_it() {
    for step in [Step::MovedFile, Step::WroteFile, Step::IndexBuilt] {
        let env = Env::new(&[("vault/a.md", &long("a")), ("vault/b.md", "b\n")]);
        let target = env.next(|e| {
            e.rename("vault/a.md", "vault/moved/a.md");
            e.write("vault/b.md", "b2\n");
            e.write("vault/inbox/new.md", "new\n");
        });
        env.kill(&mut env.bound_writer(), &target, step);
        assert_ne!(env.head(), target);

        // Everything is in place before there is a socket to ask at.
        let d = begin_start(&env).unwrap();
        assert!(!env.dir.path().join("run/d.sock").exists());
        assert_eq!(env.head(), target, "{step:?}");
        assert!(!env.path(".git").join(MARKER).exists());
        assert_eq!(env.git(&["status", "--porcelain", "-uall"]), "");
        assert_eq!(env.read("vault/b.md"), "b2\n");
        let ids = env.ids();
        assert_eq!(ids["moved/a.md"], "a.md", "its stage outcome went along");
        assert!(!ids.contains_key("a.md"));
        assert_eq!(started(&env), [""; 0]);

        let (d, _go) = serve(d).await;
        poll(|| !started(&env).is_empty());
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(started(&env), ["inbox/new.md"], "{step:?}");
        let again = request(&client(&env), &target).unwrap();
        assert_eq!(again, VaultApplyResult::AlreadyThere);
        d.shutdown().await.unwrap();
    }
}

#[test]
fn a_start_stops_when_the_interrupted_apply_cannot_be_finished() {
    let env = Env::new(&[]);
    let target = env.next(|e| e.write("vault/seed.md", "new\n"));
    env.kill(&mut env.bound_writer(), &target, Step::WroteFile);
    env.write(format!(".git/{MARKER}"), "{");
    let e = format!("{:#}", begin_start(&env).unwrap_err());
    assert_eq!(
        e,
        "finishing an interrupted vault apply: the marker of an interrupted apply cannot be read"
    );
}

/// A daemon over the shipped actions, with the production executor.
async fn serve_intake(env: &Env) -> RunningDaemon {
    // The shipped actions replace those `config` writes, before a daemon reads them.
    drop(config(env));
    let conf = env.dir.path().join("config");
    for (name, text) in [
        (
            "actions.toml",
            include_str!("../../../config/examples/actions.toml"),
        ),
        (
            "captures.toml",
            include_str!("../../../config/examples/captures.toml"),
        ),
        (
            "kinds.toml",
            include_str!("../../../config/examples/kinds.toml"),
        ),
    ] {
        std::fs::write(conf.join(name), text).unwrap();
    }
    let opts = DaemonOptions {
        watch: WatchConfig {
            debounce: Duration::from_millis(50),
            echo_ttl: Duration::from_secs(5),
        },
        ..DaemonOptions::default()
    };
    Daemon::start(resolved(env), opts)
        .unwrap()
        .spawn()
        .await
        .unwrap()
}

/// Rows of clippings filed on a replica are the hub's to tick (plan replica-mail-forwarding):
/// when the unfiled clipping arrives, and by the sweep when only the filed version finds the row
/// open.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_hub_ticks_the_row_of_a_clipping_that_arrives_and_of_one_filed_elsewhere() {
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    // Each clipping has its own words: the same body would be taken for a duplicate.
    let clip = |url: &str, tag: &str, words: &str| {
        format!(
            "---\nsource: {url}\ncreated: {today}\ncomplete: true\ntags:\n  - {tag}\n---\n{}",
            long(words)
        )
    };
    let item = |id: &str, url: &str| TrackerItem {
        source_kind: "blog".into(),
        source_key: "k".into(),
        item_id: id.into(),
        title: "T".into(),
        url: url.into(),
        first_seen_ms: 1,
        day: today.clone(),
        outcome: TrackerOutcome::Note,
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
    let (first, second) = ("https://example.test/1", "https://example.test/2");
    let env = Env::new(&[(
        "vault/Clippings/old.md",
        &clip(second, "clippings", "older"),
    )]);
    let arrives =
        env.next(|e| e.write("vault/Clippings/new.md", &clip(first, "clippings", "newer")));
    let d = serve_intake(&env).await;
    let c = client(&env);
    let insert = |i: &TrackerItem| env.state.lock().unwrap().insert_tracker_item(i).unwrap();
    let status = |id: &str| {
        let db = env.state.lock().unwrap();
        db.tracker_item_status("blog", "k", id).unwrap().unwrap()
    };

    insert(&item("1", first));
    let done = request(&c, &arrives).unwrap();
    assert!(matches!(done, VaultApplyResult::Applied { .. }));
    poll(|| status("1") == Some('x'));
    // The start-up sweep's stage jobs for `old.md` would tick a row inserted while they wait.
    poll(|| {
        let jobs = env.state.lock().unwrap().list(&ListQuery::default());
        jobs.unwrap().iter().all(|j| j.status.is_terminal())
    });

    insert(&item("2", second));
    let filed = env.next(|e| {
        e.rename("vault/Clippings/old.md", "vault/post/old.md");
        e.write("vault/post/old.md", &clip(second, "post", "older"));
    });
    let done = request(&c, &filed).unwrap();
    assert!(matches!(done, VaultApplyResult::Applied { moves: 1, .. }));
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(status("2"), None, "a move starts nothing");
    c.call::<m::RunAction>(RunActionParams {
        action_id: "intake-converge".into(),
        params: serde_json::Map::new(),
        context: ActionContext::default(),
    })
    .unwrap();
    poll(|| status("2") == Some('x'));
    d.shutdown().await.unwrap();
}
