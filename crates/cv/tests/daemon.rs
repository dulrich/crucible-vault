//! In-process daemon tests on a synthetic temp vault (live mode; [`Env::new`] asserts the vault lies
//! under the temp dir). Never touches the live vault, the real clipboard, or any scheme handler.

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use cv::{Client, ClientError, Config, Daemon, DaemonOptions, RunningDaemon};
use cv_protocol::{
    ChangeKind, CreateNoteParams, DeleteMode, DeleteParams, JobIdParams, NoteSetBoolParams,
    NoteSetBoolResult, Notification, Origin, PathParams, RenameParams, Request, SubscribeParams,
    Topic, UriParams, UriResult, ViewRunParams, WriteAttachmentParams, WriteNoteParams,
    WriteNoteResult, error_codes,
};
use cv_state::IntakeRead;
use cv_vault::{ContentHash, WatchConfig};
use serde_json::{Value, json};

struct Env {
    tmp: tempfile::TempDir,
    vars: HashMap<String, String>,
}

impl Env {
    /// Synthetic vault `<tmp>/vault/Synth` with two notes.
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let vault = tmp.path().join("vault").join("Synth");
        std::fs::create_dir_all(vault.join("notes")).unwrap();
        cv_vault::test_support::assert_temp_root(&vault);
        std::fs::write(vault.join("a.md"), "# A\nsee [[b]]\n").unwrap();
        std::fs::write(vault.join("notes/b.md"), "# B\n").unwrap();
        let r = tmp.path();
        let mut vars = HashMap::new();
        for (k, v) in [
            ("HOME", r.join("home")),
            ("CV_VAULT", vault.clone()),
            ("CV_STATE_DB", r.join("state/state.db")),
            ("CV_INDEX_DB", r.join("cache/index.db")),
            ("CV_CONFIG_DIR", r.join("config")),
            ("CV_SOCKET", r.join("run/d.sock")),
        ] {
            vars.insert(k.to_owned(), v.display().to_string());
        }
        Self { tmp, vars }
    }
    fn set(&mut self, k: &str, v: impl Into<String>) {
        self.vars.insert(k.to_owned(), v.into());
    }
    fn config(&self) -> Config {
        let vars = self.vars.clone();
        Config::resolve(move |k| vars.get(k).cloned()).unwrap()
    }
    fn vault(&self) -> PathBuf {
        PathBuf::from(&self.vars["CV_VAULT"])
    }
    fn socket(&self) -> PathBuf {
        PathBuf::from(&self.vars["CV_SOCKET"])
    }
    /// An executable `/bin/sh` script in the temp dir.
    fn script(&self, name: &str, body: &str) -> PathBuf {
        let p = self.tmp.path().join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }
}

fn opts() -> DaemonOptions {
    DaemonOptions {
        watch: WatchConfig {
            debounce: Duration::from_millis(50),
            echo_ttl: Duration::from_secs(5),
        },
        config_poll: Duration::from_millis(100),
        ..DaemonOptions::default()
    }
}

async fn start(env: &Env) -> RunningDaemon {
    Daemon::start(env.config(), opts())
        .unwrap()
        .spawn()
        .await
        .unwrap()
}

fn client(env: &Env) -> Client {
    Client::connect(&env.socket(), "test", cv_index::SCHEMA_VERSION).unwrap()
}

fn rpc_code(r: Result<Value, ClientError>) -> i64 {
    match r {
        Err(ClientError::Rpc(e)) => e.code,
        other => panic!("expected an RPC error, got {other:?}"),
    }
}

/// The id of the file at `path`, polled until the daemon's writer binds it.
fn bind_polled(c: &Client, path: &str) -> cv_protocol::NoteId {
    let mut id = None;
    poll(|| {
        id = c
            .request(Request::BindNote(cv_protocol::BindNoteParams {
                path: path.into(),
            }))
            .ok()
            .and_then(|v| serde_json::from_value::<cv_protocol::BindNoteResult>(v).ok());
        id.is_some()
    });
    id.expect("bound").id
}

fn hash_of(p: &Path) -> String {
    ContentHash::of(&std::fs::read(p).unwrap())
        .as_str()
        .to_owned()
}

/// Waits (bounded) for a notification matching `pred`.
fn wait_for(c: &mut Client, pred: impl Fn(&Notification) -> bool) -> Notification {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Some(n) = c.next_notification(Duration::from_millis(200)).unwrap()
            && pred(&n)
        {
            return n;
        }
    }
    panic!("notification not received");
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn handshake_rules() {
    let env = Env::new();
    let d = start(&env).await;
    let raw = Client::connect_raw(&env.socket()).unwrap();
    let r = raw
        .raw(r#"{"jsonrpc":"2.0","id":1,"method":"status"}"#)
        .unwrap();
    assert_eq!(r["error"]["code"], error_codes::HANDSHAKE_REQUIRED);
    let r = raw
        .raw(r#"{"jsonrpc":"2.0","id":2,"method":"hello","params":{"protocol_version":1,"client":"t"}}"#)
        .unwrap();
    // Plan tn-review-2026-11-28-remediation Decision 3: a version-1 peer (path-addressed stage
    // requests, rendered intake summaries) is refused at `hello`, never degraded.
    assert_eq!(r["error"]["code"], error_codes::VERSION_MISMATCH);
    assert!(
        r["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("protocol_version 1 is not the daemon's 2")),
        "{r}"
    );
    let r = raw
        .raw(r#"{"jsonrpc":"2.0","id":3,"method":"status"}"#)
        .unwrap();
    assert_eq!(r["error"]["code"], error_codes::HANDSHAKE_REQUIRED);
    let r = raw.raw("{not json").unwrap();
    assert_eq!(r["error"]["code"], error_codes::PARSE_ERROR);
    assert_eq!(r["id"], Value::Null);
    let r = raw
        .raw(r#"{"jsonrpc":"2.0","id":4,"method":"hello","params":{"protocol_version":2,"client":"t"}}"#)
        .unwrap();
    assert_eq!(r["result"]["index_schema"], cv_index::SCHEMA_VERSION);
    assert!(r["result"].get("mode").is_none());
    let r = raw
        .raw(r#"{"jsonrpc":"2.0","id":5,"method":"frobnicate"}"#)
        .unwrap();
    assert_eq!(r["error"]["code"], error_codes::METHOD_NOT_FOUND);
    assert_eq!(r["id"], 5);
    let r = raw
        .raw(r#"{"jsonrpc":"2.0","id":6,"method":"delete","params":{}}"#)
        .unwrap();
    assert_eq!(r["error"]["code"], error_codes::INVALID_PARAMS);
    // Every known method answers bad params with INVALID_PARAMS, never
    // METHOD_NOT_FOUND — the known-method set is the protocol's own list.
    for (i, method) in cv_protocol::METHOD_NAMES.iter().enumerate() {
        let line = json!({"jsonrpc": "2.0", "id": 100 + i, "method": method, "params": "bogus"});
        let r = raw.raw(&line.to_string()).unwrap();
        assert_eq!(r["error"]["code"], error_codes::INVALID_PARAMS, "{method}");
        assert_eq!(r["id"], 100 + i);
    }

    // Client-side index_schema check: a mismatch is refused, never degraded.
    match Client::connect(&env.socket(), "t", cv_index::SCHEMA_VERSION + 1) {
        Err(ClientError::SchemaMismatch { expected, found }) => {
            assert_eq!(expected, cv_index::SCHEMA_VERSION + 1);
            assert_eq!(found, cv_index::SCHEMA_VERSION);
        }
        other => panic!("expected SchemaMismatch, got {other:?}"),
    }
    let c = client(&env);
    assert_eq!(c.hello.index_db, env.vars["CV_INDEX_DB"]);
    assert!(c.hello.generation >= 1);
    drop((raw, c));
    d.shutdown().await.unwrap();
    assert!(!env.socket().exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn write_note_cas_conflict_does_not_clobber() {
    let env = Env::new();
    let d = start(&env).await;
    let c = client(&env);
    let live_a = env.vault().join("a.md");
    let h0 = hash_of(&live_a);
    // External edit between the client's read and its write.
    std::fs::write(&live_a, "# A\nexternally changed\n").unwrap();
    let h1 = hash_of(&live_a);
    let v = c
        .request(Request::WriteNote(WriteNoteParams {
            id: None,
            path: "a.md".into(),
            content: "client version".into(),
            base_hash: h0.clone(),
        }))
        .unwrap();
    let r: WriteNoteResult = serde_json::from_value(v).unwrap();
    assert_eq!(
        r,
        WriteNoteResult::Conflict {
            path: None,
            current_hash: h1.clone()
        }
    );
    assert_eq!(hash_of(&live_a), h1, "losing write must not land");
    // A correct base hash wins.
    let v = c
        .request(Request::WriteNote(WriteNoteParams {
            id: None,
            path: "a.md".into(),
            content: "client version".into(),
            base_hash: h1.clone(),
        }))
        .unwrap();
    assert!(matches!(
        serde_json::from_value(v).unwrap(),
        WriteNoteResult::Written { .. }
    ));
    assert_eq!(std::fs::read_to_string(&live_a).unwrap(), "client version");
    drop(c);
    d.shutdown().await.unwrap();
}

/// Plan round-8-intake-views-anchor WP-3: `note_set_bool` edits one frontmatter key through the
/// writer, creating key / block as needed; equal values write nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn note_set_bool_edits_frontmatter() {
    let env = Env::new();
    std::fs::write(
        env.vault().join("r.md"),
        "---\nread: false\ntitle: R\n---\nbody\n",
    )
    .unwrap();
    std::fs::write(env.vault().join("k.md"), "---\ntitle: K\n---\nbody\n").unwrap();
    let d = start(&env).await;
    let mut c = client(&env);
    let set = |c: &mut Client, path: &str, value: bool| {
        c.request(Request::NoteSetBool(NoteSetBoolParams {
            id: None,
            path: path.into(),
            key: "read".into(),
            value,
        }))
    };
    let on_disk = |p: &str| std::fs::read_to_string(env.vault().join(p)).unwrap();
    // Existing `false` → `true`; the returned hash is the written file's.
    let r: NoteSetBoolResult = serde_json::from_value(set(&mut c, "r.md", true).unwrap()).unwrap();
    assert_eq!(on_disk("r.md"), "---\nread: true\ntitle: R\n---\nbody\n");
    assert_eq!(r.hash, hash_of(&env.vault().join("r.md")));
    // Missing key → appended `true`.
    set(&mut c, "k.md", true).unwrap();
    assert_eq!(on_disk("k.md"), "---\ntitle: K\nread: true\n---\nbody\n");
    // No frontmatter → a new block.
    set(&mut c, "notes/b.md", true).unwrap();
    assert!(on_disk("notes/b.md").starts_with("---\nread: true\n---\n"));
    assert!(on_disk("notes/b.md").ends_with("# B\n"));
    // Unchanged value → no write, current hash returned.
    let before = std::fs::metadata(env.vault().join("r.md"))
        .unwrap()
        .modified()
        .unwrap();
    let r2: NoteSetBoolResult = serde_json::from_value(set(&mut c, "r.md", true).unwrap()).unwrap();
    assert_eq!(r2.hash, r.hash);
    assert_eq!(
        std::fs::metadata(env.vault().join("r.md"))
            .unwrap()
            .modified()
            .unwrap(),
        before
    );
    // Missing note → NOT_FOUND.
    assert_eq!(
        rpc_code(set(&mut c, "nope.md", true)),
        error_codes::NOT_FOUND
    );
    drop(c);
    d.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mutations_land_in_the_vault() {
    let env = Env::new();
    let d = start(&env).await;
    let c = client(&env);
    let v = c
        .request(Request::CreateNote(CreateNoteParams {
            path: "a.md".into(),
            content: "dup".into(),
        }))
        .unwrap();
    assert_eq!(v["path"], "a 1.md");
    let h = hash_of(&env.vault().join("a 1.md"));
    c.request(Request::WriteNote(WriteNoteParams {
        id: None,
        path: "a 1.md".into(),
        content: "dup2".into(),
        base_hash: h,
    }))
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(env.vault().join("a 1.md")).unwrap(),
        "dup2"
    );
    c.request(Request::Rename(RenameParams {
        id: None,
        from: "notes/b.md".into(),
        to: "notes/c.md".into(),
    }))
    .unwrap();
    assert!(!env.vault().join("notes/b.md").exists());
    assert!(env.vault().join("notes/c.md").exists());
    c.request(Request::Delete(DeleteParams {
        id: None,
        mode: DeleteMode::Trash,
        path: "a 1.md".into(),
    }))
    .unwrap();
    assert!(!env.vault().join("a 1.md").exists());
    assert!(env.vault().join(".trash/a 1.md").exists());
    assert_eq!(
        rpc_code(c.request(Request::Delete(DeleteParams {
            id: None,
            mode: DeleteMode::Trash,
            path: "nope.md".into()
        }))),
        error_codes::NOT_FOUND
    );
    // plan editor-ui-round-3 WP-3: the preview / delete_note RPCs are wired.
    let pv = c
        .request(Request::DeletePreview(PathParams {
            id: None,
            path: "notes/c.md".into(),
        }))
        .unwrap();
    assert!(pv["items"].is_array(), "{pv}");
    let dn = c
        .request(Request::DeleteNote(cv_protocol::DeleteNoteParams {
            id: None,
            path: "notes/c.md".into(),
            attachments: vec!["missing.png".into()],
            mode: DeleteMode::Permanent,
        }))
        .unwrap();
    assert_eq!(dn["removed"], json!(["notes/c.md"]), "{dn}");
    assert_eq!(dn["skipped"], json!(["missing.png"]), "{dn}");
    assert!(!env.vault().join("notes/c.md").exists());
    drop(c);
    d.shutdown().await.unwrap();
}

/// Plan tidiness-trash-orphans WP-1: a daemon delete lands a `trash_entries` row; a
/// `vault.toml` `location = "system"` reload sends the next delete to the (temp) XDG trash.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn trash_moves_reach_the_ledger_and_follow_vault_toml() {
    let mut env = Env::new();
    let data_home = env.tmp.path().join("data");
    env.set("XDG_DATA_HOME", data_home.display().to_string());
    let d = start(&env).await;
    let c = client(&env);
    let rows = || lock_rows(&d);
    c.request(Request::Delete(DeleteParams {
        id: None,
        mode: DeleteMode::Trash,
        path: "a.md".into(),
    }))
    .unwrap();
    poll(|| rows().len() == 1);
    let r = &rows()[0];
    assert_eq!(
        (
            r.location.as_str(),
            r.trash_path.as_str(),
            r.original_path.as_str()
        ),
        ("vault", ".trash/a.md", "a.md")
    );
    assert_eq!(r.reason.as_str(), "deleted");
    let mut sub = client(&env);
    sub.request(Request::Subscribe(SubscribeParams {
        topics: vec![Topic::ConfigReloaded],
    }))
    .unwrap();
    let cfg = PathBuf::from(&env.vars["CV_CONFIG_DIR"]);
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::write(cfg.join("vault.toml"), "[trash]\nlocation = \"system\"\n").unwrap();
    wait_for(&mut sub, |n| {
        matches!(n, Notification::ConfigReloaded { .. })
    });
    c.request(Request::Delete(DeleteParams {
        id: None,
        mode: DeleteMode::Trash,
        path: "notes/b.md".into(),
    }))
    .unwrap();
    poll(|| rows().len() == 2);
    let r = &rows()[1];
    assert_eq!(
        (r.location.as_str(), r.trash_path.as_str()),
        ("system", "b.md")
    );
    assert!(data_home.join("Trash/files/b.md").exists());
    assert!(data_home.join("Trash/info/b.md.trashinfo").exists());
    drop((c, sub));
    d.shutdown().await.unwrap();
}

fn lock_rows(d: &RunningDaemon) -> Vec<cv_state::NewTrashEntry> {
    d.shared()
        .state()
        .lock()
        .unwrap()
        .trash_entries()
        .unwrap()
        .into_iter()
        .map(|e| e.entry)
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subscriptions_filter_topics() {
    let env = Env::new();
    let d = start(&env).await;
    let mut sub = client(&env);
    sub.request(Request::Subscribe(SubscribeParams {
        topics: vec![Topic::FileChanged, Topic::IndexGeneration],
    }))
    .unwrap();
    let other = client(&env);
    let mut inproc = d.subscribe();

    std::fs::write(env.vault().join("ext.md"), "# external\n").unwrap();
    let n = wait_for(
        &mut sub,
        |n| matches!(n, Notification::FileChanged { path, .. } if path == "ext.md"),
    );
    let Notification::FileChanged {
        kind, hash, origin, ..
    } = n
    else {
        unreachable!()
    };
    assert_eq!(kind, ChangeKind::Created);
    assert_eq!(origin, Origin::External);
    assert_eq!(hash, Some(hash_of(&env.vault().join("ext.md"))));
    // The in-process hook (WP-9's runner) sees it too.
    let got = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(Notification::FileChanged { path, .. }) = inproc.recv().await
                && path == "ext.md"
            {
                return;
            }
        }
    })
    .await;
    assert!(got.is_ok());

    let n = d.shared().rebuild_index().await.unwrap();
    wait_for(&mut sub, |x| *x == Notification::IndexGeneration { n });
    assert!(
        other
            .next_notification(Duration::from_millis(300))
            .unwrap()
            .is_none()
    );
    // The status reflects the new generation.
    let v = other.request(Request::Status).unwrap();
    assert_eq!(v["generation"], n);
    std::fs::remove_file(env.vault().join("ext.md")).unwrap();
    drop((sub, other));
    d.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a1_registry_and_stub_methods() {
    let env = Env::new();
    let d = start(&env).await;
    let mut c = client(&env);
    assert_eq!(
        c.request(Request::ViewsList).unwrap(),
        json!({"view_ids": []})
    );
    assert_eq!(
        rpc_code(c.request(Request::ViewRun(ViewRunParams {
            view_id: "x".into(),
            this_path: None,
            sort: None,
            select: None,
        }))),
        error_codes::NOT_FOUND
    );
    assert_eq!(c.request(Request::ActionsList).unwrap(), json!([]));
    assert_eq!(
        rpc_code(c.request(Request::Job(JobIdParams {
            job_id: "nope".into()
        }))),
        error_codes::NOT_FOUND
    );
    assert_eq!(
        rpc_code(c.request(Request::Cancel(JobIdParams {
            job_id: "nope".into()
        }))),
        error_codes::NOT_FOUND
    );
    let s = c.request(Request::Status).unwrap();
    assert!(s.get("mode").is_none(), "{s}");
    // A second daemon on the same socket refuses to start serving.
    let mut e2 = Env::new();
    e2.set("CV_SOCKET", env.vars["CV_SOCKET"].clone());
    let second = Daemon::start(e2.config(), opts()).unwrap().spawn().await;
    assert!(second.unwrap_err().to_string().contains("already running"));
    // Config dir change → config_reloaded.
    c.request(Request::Subscribe(SubscribeParams {
        topics: vec![Topic::ConfigReloaded],
    }))
    .unwrap();
    std::fs::write(
        Path::new(&env.vars["CV_CONFIG_DIR"]).join("actions.toml"),
        "",
    )
    .unwrap();
    wait_for(&mut c, |n| matches!(n, Notification::ConfigReloaded { .. }));
    drop(c);
    d.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_concurrent_clients() {
    let env = Env::new();
    let d = start(&env).await;
    let sock = env.socket();
    let hs: Vec<_> = (0..2)
        .map(|i| {
            let sock = sock.clone();
            std::thread::spawn(move || {
                let c = Client::connect(&sock, "t", cv_index::SCHEMA_VERSION).unwrap();
                for _ in 0..5 {
                    c.request(Request::Status).unwrap();
                }
                c.request(Request::CreateNote(CreateNoteParams {
                    path: format!("conc{i}.md"),
                    content: "x".into(),
                }))
                .unwrap()
            })
        })
        .collect();
    let mut both = Vec::new();
    // Hold both connections open at once before either finishes.
    let a = client(&env);
    let b = client(&env);
    for h in hs {
        both.push(h.join().unwrap()["path"].as_str().unwrap().to_owned());
    }
    both.sort();
    assert_eq!(both, vec!["conc0.md", "conc1.md"]);
    drop((a, b));
    d.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn uri_intake_over_rpc_and_cli() {
    let mut env = Env::new();
    let clip = env.script("clip.sh", "printf 'clip body \\303\\251'");
    env.set("CV_CLIPBOARD_CMD", clip.display().to_string());
    let out = env.tmp.path().join("opened.txt");
    let open = env.script(
        "open.sh",
        &format!("printf '%s' \"$1\" > '{}'", out.display()),
    );
    env.set("CV_OPEN_CMD", open.display().to_string());
    let d = start(&env).await;
    let cfg = env.config();
    let mut c = client(&env);

    let v = c
        .request(Request::Uri(UriParams {
            url: "obsidian://new?vault=Synth&file=..%2F..%2Fescape&content=hi".into(),
        }))
        .unwrap();
    assert_eq!(
        serde_json::from_value::<UriResult>(v).unwrap(),
        UriResult::Created {
            path: "escape.md".into()
        }
    );
    assert_eq!(
        std::fs::read_to_string(env.vault().join("escape.md")).unwrap(),
        "hi"
    );
    assert_eq!(
        rpc_code(c.request(Request::Uri(UriParams {
            url: "obsidian://new?vault=Other&file=x".into()
        }))),
        error_codes::INVALID_PARAMS
    );
    assert_eq!(
        rpc_code(c.request(Request::Uri(UriParams {
            url: "obsidian://new?file=x&clipboard".into()
        }))),
        error_codes::INVALID_PARAMS
    );
    assert_eq!(
        rpc_code(c.request(Request::Uri(UriParams {
            url: "obsidian://search?q=x".into()
        }))),
        error_codes::INVALID_PARAMS
    );

    // Clipboard resolved in the client via the stub command.
    let r = cv::cli::uri_command(&cfg, "obsidian://new?vault=Synth&file=Clip&clipboard").unwrap();
    assert_eq!(
        r,
        UriResult::Created {
            path: "Clip.md".into()
        }
    );
    assert_eq!(
        std::fs::read_to_string(env.vault().join("Clip.md")).unwrap(),
        "clip body é"
    );
    let r = cv::cli::uri_command(&cfg, "obsidian://new?file=Clip&content=x").unwrap();
    assert_eq!(
        r,
        UriResult::Created {
            path: "Clip 1.md".into()
        }
    );

    // open with no subscriber runs CV_OPEN_CMD with the absolute path as one argument.
    let r = cv::cli::uri_command(&cfg, "obsidian://open?vault=Synth&file=notes%2Fb").unwrap();
    assert_eq!(
        r,
        UriResult::OpenRequested {
            path: "notes/b.md".into()
        }
    );
    poll(|| std::fs::read_to_string(&out).is_ok_and(|s| !s.is_empty()));
    let want = std::fs::canonicalize(env.vault())
        .unwrap()
        .join("notes/b.md");
    assert_eq!(
        std::fs::read_to_string(&out).unwrap(),
        want.display().to_string()
    );

    // With a subscriber, open_requested is broadcast instead.
    std::fs::remove_file(&out).unwrap();
    c.request(Request::Subscribe(SubscribeParams {
        topics: vec![Topic::OpenRequested],
    }))
    .unwrap();
    cv::cli::uri_command(&cfg, "obsidian://open?file=a").unwrap();
    wait_for(&mut c, |n| {
        *n == Notification::OpenRequested {
            path: "a.md".into(),
        }
    });
    assert!(!out.exists());
    drop(c);
    d.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn spool_then_drain_and_clipboard_failure() {
    let mut env = Env::new();
    env.set("CV_CLIPBOARD_CMD", "/bin/false");
    let cfg = env.config();
    let spool = cfg.spool_dir();
    // Clipboard failure: explicit error, nothing spooled.
    assert!(cv::cli::uri_command(&cfg, "obsidian://new?file=x&clipboard").is_err());
    let mut env2 = Env::new();
    env2.set("CV_CLIPBOARD_CMD", "/nonexistent/clip-cmd");
    assert!(cv::cli::uri_command(&env2.config(), "obsidian://new?file=x&clipboard").is_err());
    assert!(cv::spool::pending(&spool).unwrap().is_empty());
    assert!(
        cv::spool::pending(&env2.config().spool_dir())
            .unwrap()
            .is_empty()
    );

    // No daemon: spooled, exit-0 semantics.
    let r = cv::cli::uri_command(
        &cfg,
        "obsidian://new?vault=Synth&file=Spooled%20Clip&content=%C3%A9",
    )
    .unwrap();
    assert_eq!(r, UriResult::Spooled);
    let r = cv::cli::uri_command(&cfg, "obsidian://new?vault=Wrong&file=y").unwrap();
    assert_eq!(r, UriResult::Spooled);
    assert_eq!(cv::spool::pending(&spool).unwrap().len(), 2);

    let d = start(&env).await;
    assert_eq!(
        std::fs::read_to_string(env.vault().join("Spooled Clip.md")).unwrap(),
        "é"
    );
    assert!(cv::spool::pending(&spool).unwrap().is_empty());
    let failed: Vec<_> = std::fs::read_dir(spool.join("failed")).unwrap().collect();
    assert_eq!(
        failed.len(),
        1,
        "the refused URL is quarantined, not deleted"
    );
    d.shutdown().await.unwrap();
}

#[test]
fn binary_cli_contract() {
    let mut env = Env::new();
    let missing = env.tmp.path().join("missing-vault").display().to_string();
    env.set("CV_VAULT", missing);
    let bin = env!("CARGO_BIN_EXE_cv");
    let run = |args: &[&str]| {
        let mut cmd = std::process::Command::new(bin);
        cmd.args(args).env_clear();
        for (k, v) in &env.vars {
            cmd.env(k, v);
        }
        cmd.output().unwrap()
    };
    let o = run(&["daemon"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stderr).contains("opening the vault"));
    assert_eq!(run(&["bogus"]).status.code(), Some(2));
    assert_eq!(run(&["--help"]).status.code(), Some(0));
    // Status with no daemon falls back to state.db (created by the failed start above).
    let o = run(&["status"]);
    assert_eq!(
        o.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(String::from_utf8_lossy(&o.stdout).contains("daemon: not running"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn write_attachment_is_content_addressed_and_idempotent() {
    use base64::Engine as _;
    let b64 = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);
    let env = Env::new();
    let d = start(&env).await;
    let c = client(&env);
    let bytes = b"\x89PNG fake image bytes";
    let req = |ext: &str, data: String| {
        Request::WriteAttachment(WriteAttachmentParams {
            note_path: "notes/b.md".into(),
            ext: ext.into(),
            data_base64: data,
        })
    };
    let v = c.request(req("png", b64(bytes))).unwrap();
    let path = v["path"].as_str().unwrap().to_owned();
    use md5::Digest as _;
    let md5 = hex::encode(md5::Md5::digest(bytes));
    assert_eq!(path, format!("notes/_attachments/b/{md5}_MD5.png"));
    let on_disk = env.vault().join(&path);
    assert_eq!(std::fs::read(&on_disk).unwrap(), bytes);
    // Tamper with the stored file: a second identical call must reuse it, not write again.
    std::fs::write(&on_disk, b"marker").unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3 * 86_400);
    std::fs::File::options()
        .write(true)
        .open(&on_disk)
        .unwrap()
        .set_modified(old)
        .unwrap();
    let v2 = c.request(req("png", b64(bytes))).unwrap();
    assert_eq!(v2["path"].as_str().unwrap(), path);
    assert_eq!(std::fs::read(&on_disk).unwrap(), b"marker");
    // The reuse bumped the mtime (the tidy sweep's grace period protects it).
    let age = std::time::SystemTime::now()
        .duration_since(on_disk.metadata().unwrap().modified().unwrap())
        .unwrap();
    assert!(age < std::time::Duration::from_secs(60), "{age:?}");
    // Refusals.
    assert_eq!(
        rpc_code(c.request(req("png", "!!not base64!!".into()))),
        error_codes::INVALID_PARAMS
    );
    for bad in ["", "PNG", "p.g", "toolongext"] {
        assert_eq!(
            rpc_code(c.request(req(bad, b64(bytes)))),
            error_codes::INVALID_PARAMS
        );
    }
    let big = vec![0u8; 25 * 1024 * 1024 + 1];
    assert_eq!(
        rpc_code(c.request(req("png", b64(&big)))),
        error_codes::INVALID_PARAMS
    );
    drop(c);
    d.shutdown().await.unwrap();
}

/// Every `IndexGeneration` up to a quiet second after the first (waits up to 10 s for that): the
/// sequence is strictly increasing (no repeat, never backwards) and ends at the current generation
/// (plan index-generation-always-published I1/I2).
fn generations(sub: &mut Client, base: &std::path::Path) -> Vec<u64> {
    let Notification::IndexGeneration { n } =
        wait_for(sub, |x| matches!(x, Notification::IndexGeneration { .. }))
    else {
        unreachable!()
    };
    let mut seen = vec![n];
    while let Some(x) = sub.next_notification(Duration::from_millis(1000)).unwrap() {
        if let Notification::IndexGeneration { n } = x {
            seen.push(n);
        }
    }
    assert!(seen.windows(2).all(|w| w[0] < w[1]), "{seen:?}");
    assert_eq!(
        Some(*seen.last().unwrap()),
        cv_index::current_generation(base).unwrap(),
        "{seen:?}"
    );
    seen
}

/// Plan index-generation-always-published (a): a `.gitignore` in a skipped folder rebuilds the
/// index without emitting a vault event; the generation is still published.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn skipped_dir_gitignore_publishes_its_generation() {
    let env = Env::new();
    std::fs::create_dir_all(env.vault().join(".obsidian")).unwrap();
    let d = start(&env).await;
    let mut sub = client(&env);
    sub.request(Request::Subscribe(SubscribeParams {
        topics: vec![Topic::IndexGeneration],
    }))
    .unwrap();
    let base = PathBuf::from(&env.vars["CV_INDEX_DB"]);
    let g0 = cv_index::current_generation(&base).unwrap().unwrap();
    std::fs::write(env.vault().join(".obsidian/.gitignore"), "x\n").unwrap();
    let seen = generations(&mut sub, &base);
    assert!(seen[0] > g0, "{g0} then {seen:?}");
    drop(sub);
    d.shutdown().await.unwrap();
}

/// Plan index-generation-always-published (c): a view whose reader is open before a case-(a)
/// rebuild shows a frontmatter boolean flipped after it (the reader follows the new generation).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn view_follows_a_skipped_dir_gitignore_rebuild() {
    let env = Env::new();
    let views = PathBuf::from(&env.vars["CV_CONFIG_DIR"]).join("views");
    std::fs::create_dir_all(&views).unwrap();
    std::fs::write(
        views.join("d.toml"),
        "[[views]]\ntype='table'\nname='Done'\nfilters='note.done == true'\norder=['file.name']\n",
    )
    .unwrap();
    std::fs::create_dir_all(env.vault().join(".obsidian")).unwrap();
    std::fs::write(env.vault().join("flip.md"), "---\ndone: false\n---\n# F\n").unwrap();
    let d = start(&env).await;
    let c = client(&env);
    let mut sub = client(&env);
    sub.request(Request::Subscribe(SubscribeParams {
        topics: vec![Topic::IndexGeneration],
    }))
    .unwrap();
    let run = || {
        c.request(Request::ViewRun(ViewRunParams {
            view_id: "d#Done".into(),
            this_path: None,
            sort: None,
            select: None,
        }))
        .unwrap()
        .to_string()
    };
    // The view reader opens now, on the start-up generation.
    assert!(!run().contains("flip.md"));
    let base = PathBuf::from(&env.vars["CV_INDEX_DB"]);
    std::fs::write(env.vault().join(".obsidian/.gitignore"), "x\n").unwrap();
    generations(&mut sub, &base);
    std::fs::write(env.vault().join("flip.md"), "---\ndone: true\n---\n# F\n").unwrap();
    let end = Instant::now() + Duration::from_secs(10);
    while !run().contains("flip.md") {
        assert!(Instant::now() < end, "the view still shows the stale index");
        std::thread::sleep(Duration::from_millis(100));
    }
    drop((c, sub));
    d.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gitignore_change_rebuilds_index() {
    let env = Env::new();
    std::fs::create_dir_all(env.vault().join("drop")).unwrap();
    std::fs::write(env.vault().join("drop/x.md"), "# x\n").unwrap();
    let d = start(&env).await;
    let mut sub = client(&env);
    sub.request(Request::Subscribe(SubscribeParams {
        topics: vec![Topic::IndexGeneration],
    }))
    .unwrap();
    let base = PathBuf::from(&env.vars["CV_INDEX_DB"]);
    let has = |n: u64, p: &str| {
        cv_index::Reader::open(&base, n)
            .unwrap()
            .query()
            .file(p)
            .unwrap()
            .is_some()
    };
    std::fs::write(env.vault().join(".gitignore"), "drop/\n").unwrap();
    let first = generations(&mut sub, &base);
    let n = *first.last().unwrap();
    assert!(!has(n, "drop/x.md") && has(n, "a.md"));
    std::fs::remove_file(env.vault().join(".gitignore")).unwrap();
    let second = generations(&mut sub, &base);
    assert!(second[0] > n, "{first:?} then {second:?}");
    assert!(has(*second.last().unwrap(), "drop/x.md"));
    drop(sub);
    d.shutdown().await.unwrap();
}

/// plan editor-ui-round-3 WP-2: incremental note changes (daemon writes and external edits)
/// invalidate views, coalesced into one `views_invalidated` per short window.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn incremental_changes_invalidate_views_coalesced() {
    let env = Env::new();
    let views = PathBuf::from(&env.vars["CV_CONFIG_DIR"]).join("views");
    std::fs::create_dir_all(&views).unwrap();
    std::fs::write(
        views.join("t.toml"),
        "[[views]]\ntype='tasks'\nname='All'\n",
    )
    .unwrap();
    let d = start(&env).await;
    let c = client(&env);
    let mut sub = client(&env);
    sub.request(Request::Subscribe(SubscribeParams {
        topics: vec![Topic::ViewsInvalidated],
    }))
    .unwrap();

    // Two daemon-origin writes back to back → one coalesced invalidation of every view.
    let mut base = hash_of(&env.vault().join("a.md"));
    for body in ["# A\n- [ ] one\n", "# A\n- [ ] one\n- [ ] two\n"] {
        let v = c
            .request(Request::WriteNote(WriteNoteParams {
                id: None,
                path: "a.md".into(),
                content: body.into(),
                base_hash: base.clone(),
            }))
            .unwrap();
        assert!(matches!(
            serde_json::from_value(v).unwrap(),
            WriteNoteResult::Written { .. }
        ));
        base = ContentHash::of(body.as_bytes()).as_str().to_owned();
    }
    let Notification::ViewsInvalidated { view_ids } = wait_for(&mut sub, |n| {
        matches!(n, Notification::ViewsInvalidated { .. })
    }) else {
        unreachable!()
    };
    assert_eq!(view_ids, vec!["t#All".to_owned()]);
    // Under load the watcher's late echo of the writes can land after the 150 ms window and
    // open one more batch; that is at most one extra re-run, never one per event.
    let mut extra = 0;
    while let Some(n) = sub.next_notification(Duration::from_millis(600)).unwrap() {
        assert!(matches!(n, Notification::ViewsInvalidated { .. }), "{n:?}");
        extra += 1;
    }
    assert!(extra <= 1, "coalesced: got {} invalidations", extra + 1);

    // An external edit invalidates too.
    std::fs::write(env.vault().join("notes/b.md"), "# B\n- [ ] ext\n").unwrap();
    wait_for(&mut sub, |n| {
        matches!(n, Notification::ViewsInvalidated { .. })
    });
    drop((c, sub));
    d.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lookup_models_round_trip_falls_back_to_declared() {
    let env = Env::new();
    let cfg = PathBuf::from(&env.vars["CV_CONFIG_DIR"]);
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::write(
        cfg.join("providers.toml"),
        "[[provider]]\nid = \"local\"\nkind = \"openai-compatible\"\nbase_url = \"http://127.0.0.1:1/v1\"\nmodels = [{ id = \"gemma-4\" }]\n",
    )
    .unwrap();
    let d = start(&env).await;
    let c = client(&env);
    let v = c
        .request(Request::LookupModels(cv_protocol::LookupModelsParams {
            provider: "local".into(),
        }))
        .unwrap();
    assert_eq!(v, json!({"models": [{"id": "gemma-4"}], "live": false}));
    assert_eq!(
        rpc_code(
            c.request(Request::LookupModels(cv_protocol::LookupModelsParams {
                provider: "missing".into(),
            }))
        ),
        error_codes::NOT_FOUND
    );
    assert_eq!(
        c.request(Request::LookupGeocode(cv_protocol::LookupGeocodeParams {
            query: " ".into(),
        }))
        .unwrap(),
        json!([])
    );
    drop(c);
    d.shutdown().await.unwrap();
}

/// Plan memory-instrumentation-and-reduction WP-M1: `status.memory` carries the daemon snapshot
/// and the latest `memory_report`, and `cv status` renders the memory block.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn memory_report_reaches_status() {
    use cv_protocol::{GaugeValue, MemoryReport, methods as m};
    let env = Env::new();
    let d = start(&env).await;
    let c = client(&env);
    let s = c.call::<m::Status>(()).unwrap();
    let mem = s.memory.expect("memory");
    assert!(mem.daemon.rss.unwrap_or(0) > 0);
    assert!(mem.editor.is_none());
    let names: Vec<&str> = mem.daemon.gauges.iter().map(|g| g.name.as_str()).collect();
    assert!(names.contains(&"resolver_entries"), "{names:?}");
    c.call::<m::MemoryReport>(MemoryReport {
        uptime_secs: 7,
        rss: Some(64 << 20),
        gauges: vec![GaugeValue {
            name: "image_cache_bytes".into(),
            value: Some(1 << 20),
            error: None,
        }],
        ..MemoryReport::default()
    })
    .unwrap();
    let e = c
        .call::<m::Status>(())
        .unwrap()
        .memory
        .expect("memory")
        .editor
        .expect("editor");
    assert_eq!(e.report.uptime_secs, 7);
    let out = cv::cli::status_command(&env.config()).unwrap();
    println!("{out}");
    assert!(out.contains("memory:\n  daemon: rss+swap "), "{out}");
    assert!(out.contains("  editor: rss+swap 64.0 MiB"), "{out}");
    drop(c);
    d.shutdown().await.unwrap();
}

/// Cancelling a queued job answers with the cancelled job and leaves the daemon serving: the
/// handler once read the job back under the `state.db` lock it still held.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_of_a_queued_job_answers_and_the_daemon_keeps_serving() {
    use cv_protocol::{JobState, Lane, methods as m};
    use cv_state::{EnqueueOutcome, JobResult, NewJob, QueueConfig, StateDb};
    let env = Env::new();
    let db_path = PathBuf::from(&env.vars["CV_STATE_DB"]);
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let now = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    // Deferred for an hour, so that the runner does not claim it first.
    let id = {
        let mut s = StateDb::open(&db_path, now, QueueConfig::default()).unwrap();
        let job = NewJob {
            job_type: "synth".into(),
            lane: Lane::Background,
            dedupe_key: None,
            params: json!({}),
            resource_keys: vec![],
            service: None,
        };
        let EnqueueOutcome::Enqueued(id) = s.enqueue(job, now).unwrap() else {
            panic!("a first job is no duplicate");
        };
        s.claim(now).unwrap().unwrap();
        let later = JobResult::Deferred {
            retry_after_ms: 3_600_000,
            service_unhealthy: None,
        };
        s.settle(&id, &later, now).unwrap();
        id
    };
    let d = start(&env).await;
    let c = client(&env);
    let job = c.call::<m::Cancel>(JobIdParams { job_id: id }).unwrap();
    assert_eq!(job.status, JobState::Cancelled);
    c.request(Request::Status).unwrap();
    drop(c);
    d.shutdown().await.unwrap();
}

/// Plan job-telemetry WP-2: `job_timeline` maps a failed-then-retried job's two attempts and
/// their steps, a cancelled-while-queued job has no split (partial coverage), an unknown id is NOT_FOUND,
/// and `jobs_stats` carries aggregates only (no params text).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn job_timeline_and_stats_over_rpc() {
    use cv_protocol::{JobsStatsParams, Lane, methods as m};
    use cv_state::{EnqueueOutcome, JobResult, NewJob, QueueConfig, StateDb};
    const SENTINEL: &str = "SENTINEL-PARAMS-TEXT";
    let env = Env::new();
    let db_path = PathBuf::from(&env.vars["CV_STATE_DB"]);
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let new_job = |t: &str| NewJob {
        job_type: t.into(),
        lane: Lane::Background,
        dedupe_key: None,
        params: json!({"note": SENTINEL}),
        resource_keys: vec![],
        service: None,
    };
    let id_of = |o: EnqueueOutcome| match o {
        EnqueueOutcome::Enqueued(id) | EnqueueOutcome::Duplicate(id) => id,
    };
    // Seed settled rows before the daemon starts (its runner would claim a queued row).
    let base = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
        - 100_000;
    let (retried, queued_cancelled) = {
        let mut s = StateDb::open(&db_path, base, QueueConfig::default()).unwrap();
        let a = id_of(s.enqueue(new_job("synth"), base).unwrap());
        s.claim(base + 10).unwrap().unwrap();
        s.step_started(&a, 0, "guard", base + 10).unwrap();
        s.step_ended(&a, 0, base + 14).unwrap();
        s.settle(
            &a,
            &JobResult::Failed {
                error: "boom".into(),
                reason: None,
            },
            base + 20,
        )
        .unwrap();
        s.retry_job(&a, base + 100).unwrap();
        s.claim(base + 110).unwrap().unwrap();
        s.step_started(&a, 0, "guard", base + 110).unwrap();
        s.step_ended(&a, 0, base + 112).unwrap();
        s.step_started(&a, 1, "shell", base + 112).unwrap();
        s.step_ended(&a, 1, base + 150).unwrap();
        s.settle(&a, &JobResult::Done, base + 160).unwrap();
        let q = id_of(s.enqueue(new_job("synth"), base + 200).unwrap());
        s.cancel(&q, base + 210).unwrap();
        (a, q)
    };
    let d = start(&env).await;
    let c = client(&env);
    let t = c
        .call::<m::JobTimeline>(JobIdParams {
            job_id: retried.clone(),
        })
        .unwrap();
    assert!(t.split.is_some() && t.unavailable.is_none(), "{t:?}");
    assert_eq!(t.attempts.len(), 2);
    assert_eq!(t.attempts[0].steps.len(), 1);
    assert_eq!(t.attempts[1].steps.len(), 2);
    assert_eq!(t.attempts[1].steps[1].kind, "shell");
    let sp = t.split.as_ref().unwrap();
    assert_eq!(sp.total_ms, 160);
    assert_eq!(sp.run_ms, 10 + 50);
    let p = c
        .call::<m::JobTimeline>(JobIdParams {
            job_id: queued_cancelled,
        })
        .unwrap();
    assert!(p.split.is_none());
    assert_eq!(
        p.unavailable,
        Some(cv_protocol::TimelineUnavailable::PartialCoverage)
    );
    let e = c
        .call::<m::JobTimeline>(JobIdParams {
            job_id: "nope".into(),
        })
        .unwrap_err();
    assert!(
        matches!(&e, ClientError::Rpc(r) if r.code == error_codes::NOT_FOUND),
        "{e:?}"
    );
    let st = c.call::<m::JobsStats>(JobsStatsParams::default()).unwrap();
    assert_eq!(st.types.len(), 1);
    assert_eq!((st.types[0].n, st.types[0].partial), (1, 1));
    assert_eq!(st.partial_total, 1);
    let wire = format!(
        "{}{}{}",
        serde_json::to_string(&t).unwrap(),
        serde_json::to_string(&p).unwrap(),
        serde_json::to_string(&st).unwrap()
    );
    assert!(!wire.contains(SENTINEL), "params text leaked: {wire}");
    drop(c);
    d.shutdown().await.unwrap();
}

/// Plan tn-review-2026-11-10-remediation D2: delete, delete_preview, delete_note and
/// note_set_bool follow an id past a stale path and echo the path acted on; by-path replies keep
/// their shape; a retired id is `NOT_FOUND`, never a fallback to the stale path.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn by_id_delete_preview_delete_note_and_set_bool_follow_the_id() {
    let env = Env::new();
    let d = start(&env).await;
    let c = client(&env);
    let bind = |p: &str| {
        let v = c
            .request(Request::BindNote(cv_protocol::BindNoteParams {
                path: p.into(),
            }))
            .unwrap();
        serde_json::from_value::<cv_protocol::NoteId>(v["id"].clone()).unwrap()
    };
    let rename = |from: &str, to: &str| {
        c.request(Request::Rename(RenameParams {
            id: None,
            from: from.into(),
            to: to.into(),
        }))
        .unwrap();
    };
    let a = bind("a.md");
    rename("a.md", "moved.md");
    // By path: the reply has no `path`.
    let r = c
        .request(Request::NoteSetBool(NoteSetBoolParams {
            id: None,
            path: "moved.md".into(),
            key: "k".into(),
            value: false,
        }))
        .unwrap();
    assert!(r.get("path").is_none(), "{r}");
    let r = c
        .request(Request::NoteSetBool(NoteSetBoolParams {
            id: Some(a),
            path: "a.md".into(),
            key: "k".into(),
            value: true,
        }))
        .unwrap();
    assert_eq!(r["path"], json!("moved.md"), "{r}");
    let text = std::fs::read_to_string(env.vault().join("moved.md")).unwrap();
    assert!(text.contains("k: true"), "{text}");
    assert!(
        !env.vault().join("a.md").exists(),
        "never a write at the stale path"
    );
    let pv = c
        .request(Request::DeletePreview(PathParams {
            id: Some(a),
            path: "a.md".into(),
        }))
        .unwrap();
    assert_eq!(pv["path"], json!("moved.md"), "{pv}");
    let del = c
        .request(Request::Delete(DeleteParams {
            id: Some(a),
            mode: DeleteMode::Trash,
            path: "a.md".into(),
        }))
        .unwrap();
    assert_eq!(del, json!({"path":"moved.md"}));
    assert!(!env.vault().join("moved.md").exists());
    // The id is retired now: no fallback to the stale path.
    std::fs::write(env.vault().join("a.md"), "x").unwrap();
    for req in [
        Request::Delete(DeleteParams {
            id: Some(a),
            mode: DeleteMode::Trash,
            path: "a.md".into(),
        }),
        Request::NoteSetBool(NoteSetBoolParams {
            id: Some(a),
            path: "a.md".into(),
            key: "k".into(),
            value: true,
        }),
    ] {
        assert_eq!(rpc_code(c.request(req)), error_codes::NOT_FOUND);
    }
    assert!(env.vault().join("a.md").exists());
    let b = bind("notes/b.md");
    rename("notes/b.md", "notes/c.md");
    let dn = c
        .request(Request::DeleteNote(cv_protocol::DeleteNoteParams {
            id: Some(b),
            path: "notes/b.md".into(),
            attachments: vec![],
            mode: DeleteMode::Permanent,
        }))
        .unwrap();
    assert_eq!(dn["path"], json!("notes/c.md"), "{dn}");
    assert_eq!(dn["removed"], json!(["notes/c.md"]), "{dn}");
    assert!(!env.vault().join("notes/c.md").exists());
    drop(c);
    d.shutdown().await.unwrap();
}

/// Plan sources-publication-model WP-7: `propose_source` answers a proposal for a web note,
/// by note id, writes nothing (note bytes, mtime and the job list unchanged) and answers
/// `NOT_FOUND` for an id with no note.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn propose_source_is_read_only_and_not_found_for_unknown_notes() {
    let env = Env::new();
    let note = env.vault().join("clip.md");
    std::fs::write(
        &note,
        "---\nsource: https://www.site.example/essays/one\n---\nbody\n",
    )
    .unwrap();
    let d = start(&env).await;
    let c = client(&env);
    let jobs = |c: &Client| {
        c.request(Request::JobsList(cv_protocol::JobsListParams::default()))
            .unwrap()["jobs"]
            .as_array()
            .map_or(0, Vec::len)
    };
    let id: cv_protocol::BindNoteResult = serde_json::from_value(
        c.request(Request::BindNote(cv_protocol::BindNoteParams {
            path: "clip.md".into(),
        }))
        .unwrap(),
    )
    .unwrap();
    let id = id.id;
    let before_jobs = jobs(&c);
    let before = (
        std::fs::read(&note).unwrap(),
        std::fs::metadata(&note).unwrap().modified().unwrap(),
    );
    let r = c
        .request(Request::ProposeSource(cv_protocol::ProposeSourceParams {
            id,
        }))
        .unwrap();
    assert_eq!(r["match"], json!("proposed"), "{r}");
    // A prefix proposal leaves the host out (intake-stage-jobs WP-6).
    assert_eq!(r["record"]["hosts"], json!(null), "{r}");
    assert_eq!(
        r["record"]["prefix"],
        json!(["https://www.site.example/essays/"]),
        "{r}"
    );
    assert_eq!(
        (
            std::fs::read(&note).unwrap(),
            std::fs::metadata(&note).unwrap().modified().unwrap()
        ),
        before
    );
    assert_eq!(jobs(&c), before_jobs);
    let missing = c.request(Request::ProposeSource(cv_protocol::ProposeSourceParams {
        id: cv_protocol::NoteId(999_999),
    }));
    assert_eq!(rpc_code(missing), error_codes::NOT_FOUND);
    drop(c);
    d.shutdown().await.unwrap();
}

/// Plan intake-stage-jobs WP-5: the event starter subscribes before the spool drains, so a
/// spooled clip written at start-up starts its event action (here a plain filing move).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_spooled_clip_drained_at_start_is_filed() {
    let env = Env::new();
    let cfg = PathBuf::from(&env.vars["CV_CONFIG_DIR"]);
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::write(
        cfg.join("actions.toml"),
        r#"
[[action]]
id = "clip-file"
label = "File clip"
starters = [{ type = "event", kinds = ["created"], origin = "any", selector = { folder = "Clippings" } }]
[[action.steps]]
type = "move"
path = "{path}"
to = "Filed"
name = "clip.md"
"#,
    )
    .unwrap();
    let r = cv::cli::uri_command(
        &env.config(),
        "obsidian://new?vault=Synth&file=Clippings%2FSpooled&content=clipped",
    )
    .unwrap();
    assert_eq!(r, UriResult::Spooled);
    let d = start(&env).await;
    let filed = env.vault().join("Filed/clip.md");
    poll(|| filed.exists());
    assert_eq!(std::fs::read_to_string(&filed).unwrap(), "clipped");
    assert!(!env.vault().join("Clippings/Spooled.md").exists());
    d.shutdown().await.unwrap();
}

/// Plan intake-stage-jobs WP-5: `intake_retry` through a real daemon. An id that is not a live
/// intake note is `NOT_FOUND` and enqueues nothing; an intake note with nothing recorded clears
/// nothing, and its admitting `clip-auto-file` job completes (no stage action is configured, so
/// nothing is admissible to insert).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn intake_retry_refuses_non_intake_notes_and_admits_through_clip_auto_file() {
    let env = Env::new();
    let cfg = PathBuf::from(&env.vars["CV_CONFIG_DIR"]);
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::write(
        cfg.join("actions.toml"),
        "[[action]]\nid = \"clip-auto-file\"\nfast = true\nlabel = \"Admit\"\nneeds = [\"active_path\"]\n[[action.steps]]\ntype = \"intake_admit\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(env.vault().join("Blog")).unwrap();
    std::fs::write(
        env.vault().join("Blog/p.md"),
        "---\npost-id: https://b.example/1\n---\nA post.\n",
    )
    .unwrap();
    std::fs::write(env.vault().join("a.md"), "plain\n").unwrap();
    let d = start(&env).await;
    let c = client(&env);
    let jobs = |c: &Client| {
        c.request(Request::JobsList(cv_protocol::JobsListParams::default()))
            .unwrap()["jobs"]
            .as_array()
            .map_or(0, Vec::len)
    };
    let retry = |c: &Client, id: cv_protocol::NoteId| {
        c.request(Request::IntakeRetry(cv_protocol::IntakeRetryParams { id }))
    };
    let before = jobs(&c);
    let plain = bind_polled(&c, "a.md");
    for id in [plain, cv_protocol::NoteId(999_999)] {
        assert_eq!(rpc_code(retry(&c, id)), error_codes::NOT_FOUND, "{id:?}");
    }
    assert_eq!(jobs(&c), before, "nothing enqueued");
    let id = bind_polled(&c, "Blog/p.md");
    let r: cv_protocol::IntakeRetryResult = serde_json::from_value(retry(&c, id).unwrap()).unwrap();
    assert_eq!(r.cleared, 0);
    assert_eq!(r.status, cv_protocol::JobState::Done, "{r:?}");
    assert_eq!(r.admitted, 0);
    assert_eq!(jobs(&c), before + 1, "one admitting job");
    drop(c);
    d.shutdown().await.unwrap();
}

/// Plan tn-review-2026-11-28-remediation WP-R2 (audit M3): `cv intake retry <path>` binds an
/// intake note that has no id yet, then retries it by id and admits, printing what it printed
/// when the request was path-addressed; a path with no file still reads `not an intake note`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cli_intake_retry_binds_an_unbound_note_then_admits() {
    let env = Env::new();
    let cfg = PathBuf::from(&env.vars["CV_CONFIG_DIR"]);
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::write(
        cfg.join("actions.toml"),
        "[[action]]\nid = \"clip-auto-file\"\nfast = true\nlabel = \"Admit\"\nneeds = [\"active_path\"]\n[[action.steps]]\ntype = \"intake_admit\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(env.vault().join("Blog")).unwrap();
    std::fs::write(
        env.vault().join("Blog/p.md"),
        "---\npost-id: https://b.example/1\n---\nA post.\n",
    )
    .unwrap();
    let d = start(&env).await;
    let state = PathBuf::from(&env.vars["CV_STATE_DB"]);
    let unbound = cv_state::StateReader::open(&state)
        .unwrap()
        .live_note_id("Blog/p.md")
        .unwrap();
    assert_eq!(unbound, None, "the note has no id before the retry");
    let config = env.config();
    let run =
        move |path: &str| cv::jobs::call(&config, &cv::jobs::Command::IntakeRetry(path.into()));
    let out = tokio::task::spawn_blocking({
        let run = run.clone();
        move || run("Blog/p.md")
    })
    .await
    .unwrap()
    .unwrap();
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 3, "{out}");
    assert_eq!((lines[0], lines[2]), ("cleared=0", "admitted=0"));
    assert!(lines[1].starts_with("job "), "{out}");
    let bound = cv_state::StateReader::open(&state)
        .unwrap()
        .live_note_id("Blog/p.md")
        .unwrap();
    assert!(bound.is_some(), "the retry bound the note");
    let err = tokio::task::spawn_blocking(move || run("Blog/missing.md"))
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        err.to_string()
            .ends_with("not an intake note: Blog/missing.md"),
        "{err}"
    );
    d.shutdown().await.unwrap();
}

/// Plan intake-stage-jobs WP-7: `note_stages` through a real daemon. An id that is not a live
/// intake note is `NOT_FOUND`; an intake note answers its kind's stages in order, every unsettled
/// one with nothing queued (no stage action is configured); `status` carries the intake line.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn note_stages_refuses_non_intake_notes_and_reports_stages() {
    let env = Env::new();
    std::fs::create_dir_all(env.vault().join("Blog")).unwrap();
    std::fs::write(
        env.vault().join("Blog/p.md"),
        "---\npost-id: https://b.example/1\n---\nA post.\n",
    )
    .unwrap();
    std::fs::write(env.vault().join("a.md"), "plain\n").unwrap();
    let d = start(&env).await;
    let c = client(&env);
    let ask = |c: &Client, id: cv_protocol::NoteId| {
        c.request(Request::NoteStages(cv_protocol::NoteStagesParams { id }))
    };
    let id = bind_polled(&c, "Blog/p.md");
    poll(|| ask(&c, id).is_ok());
    let plain = bind_polled(&c, "a.md");
    for id in [plain, cv_protocol::NoteId(999_999)] {
        assert_eq!(rpc_code(ask(&c, id)), error_codes::NOT_FOUND, "{id:?}");
    }
    let r: cv_protocol::NoteStagesResult = serde_json::from_value(ask(&c, id).unwrap()).unwrap();
    assert_eq!(r.states.id, Some(id));
    assert_eq!(r.states.kind, cv_protocol::IntakeKind::Blog);
    let names: Vec<&str> = r.states.stages.iter().map(|s| s.stage.as_str()).collect();
    assert_eq!(
        names,
        ["localize", "image_describe", "enrich", "finalize", "index"]
    );
    assert!(!r.activity.is_empty());
    assert!(
        r.activity
            .iter()
            .all(|a| a.now == cv_protocol::StageNow::Idle),
        "{r:?}"
    );
    let s: cv_protocol::StatusResult =
        serde_json::from_value(c.request(Request::Status).unwrap()).unwrap();
    assert!(s.intake.is_some(), "{s:?}");
    drop(c);
    d.shutdown().await.unwrap();
}
