//! A replica and its hub, two daemons in one process over the hub's socket (plan multi-host-replica
//! WP-7). A [`Peer`] stands in for the hub, or relays to it, where an answer has to go wrong.

use cv_protocol::{
    HubStatus, ImageDescriptionParams, ImageNarrativeParams, IntakeListParams, LearnedHostsResult,
    NoteId, NoteStagesParams, NoteStagesResult, RemovalOp, RemovalOrigin, RemovalVerdict,
    ResolveRemovalsParams, ResolveRemovalsResult, SearchParams, SearchResult, StatusResult,
    TrackerItemSetStatusParams, ViewRunParams, methods,
};
use cv_state::{QueueConfig, RemovalLabel, StateDb, TrackerItem};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;

use super::*;
use crate::hub_client::tests::{Act, Peer, fails, greets, ok};
use crate::hub_client::{Conn, HubTimes, hello};

#[path = "tests_hub_mail.rs"]
mod mail;

/// The md5 of the bytes `described`.
const MD5_OF_PNG: &str = "e764d1a0bbe357da8b48d3bc08c68415";
const TRACKED: &str = "tracked#All";
const INDEXED: &str = "indexed#All";
const FOLDED: &str = "---\npublication: Synth Pub\n---\nIntro of the synthetic post.\n\n%% cv-enrich %%\n%% cv-fold lines=2 kind=sponsor at=start gap=0 join=0 %%\n> [!removed]-\n> Sponsored by the synthetic widget company\n> Buy the synthetic widget today\n\n%% /cv-enrich %%\n";

/// Bounds no test waits for, and short pauses.
fn times() -> HubTimes {
    let long = Duration::from_secs(20);
    HubTimes {
        call: long,
        deliver: long,
        connect: long,
        ping_every: Duration::from_millis(100),
        ping: long,
        retry: Duration::from_millis(50),
        mail: long,
        mail_every: Duration::from_millis(100),
        mail_again: long,
    }
}

fn state_db(env: &Env) -> StateDb {
    let config = env.config();
    std::fs::create_dir_all(config.state_dir()).unwrap();
    StateDb::open(&config.state_db, 1, QueueConfig::default()).unwrap()
}

/// Two hosts with the same notes and views, whose ids for them differ.
fn hosts() -> (Env, Env) {
    let make = || {
        let env = Env::new("");
        for (path, text) in [
            (
                "Blog/p.md",
                "---\npost-id: https://b.example/1\n---\nA post.\n",
            ),
            ("post.md", FOLDED),
        ] {
            let p = env.vault().join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        let views = env.root.join("config/views");
        std::fs::create_dir_all(&views).unwrap();
        for (name, text) in [
            (
                "tracked.toml",
                "source='tracker_items'\n[[views]]\ntype='table'\nname='All'\norder=['title','status']\n",
            ),
            (
                "indexed.toml",
                "[[views]]\ntype='table'\nname='All'\norder=['file.name']\n",
            ),
        ] {
            std::fs::write(views.join(name), text).unwrap();
        }
        env
    };
    let (hub, mut rep) = (make(), make());
    let mut db = state_db(&rep);
    for i in 0..50 {
        db.note_id_bind(&format!("pad{i}.md")).unwrap();
    }
    let socket = hub.vars["CV_SOCKET"].clone();
    rep.vars.insert("CV_ROLE".into(), "replica".into());
    rep.vars.insert("CV_HUB_SOCKET".into(), socket);
    (hub, rep)
}

async fn start_in(env: &Env, hub: HubTimes) -> RunningDaemon {
    start_with(env, noop_exec(), hub).await
}

async fn start_with(env: &Env, exec: Arc<dyn StepExecutor>, hub: HubTimes) -> RunningDaemon {
    let opts = DaemonOptions {
        watch: WatchConfig {
            debounce: Duration::from_millis(50),
            echo_ttl: Duration::from_secs(5),
        },
        config_poll: Duration::from_millis(100),
        hub,
    };
    Daemon::start(env.config(), opts)
        .unwrap()
        .spawn_with(exec)
        .await
        .unwrap()
}

/// Ends within a time that shows it waits for no peer.
async fn stop(d: RunningDaemon) {
    tokio::time::timeout(Duration::from_secs(10), d.shutdown())
        .await
        .expect("the shutdown hangs")
        .unwrap();
}

fn status(c: &Client) -> StatusResult {
    c.call::<methods::Status>(()).unwrap()
}

fn link(c: &Client) -> HubStatus {
    status(c).hub.expect("a replica's status has the hub")
}

fn until_up(c: &Client) {
    poll(|| link(c).reachable);
}

fn error<T: std::fmt::Debug>(r: Result<T, ClientError>) -> (i64, String) {
    match r {
        Err(ClientError::Rpc(e)) => (e.code, e.message),
        other => panic!("expected an RPC error, got {other:?}"),
    }
}

fn view(c: &Client, id: &str) -> Result<Value, ClientError> {
    c.call::<methods::ViewRun>(ViewRunParams {
        view_id: id.into(),
        this_path: None,
        sort: None,
        select: None,
    })
    .map(|v| v.0)
}

fn rows(v: &Value) -> usize {
    let groups = v["groups"].as_array().unwrap();
    groups
        .iter()
        .map(|g| g["rows"].as_array().unwrap().len())
        .sum()
}

fn item(id: &str, note: Option<&str>) -> TrackerItem {
    TrackerItem {
        source_kind: "blog".into(),
        source_key: "https://b.example/feed".into(),
        item_id: id.into(),
        title: format!("Item {id}"),
        url: format!("https://b.example/{id}"),
        first_seen_ms: 1,
        day: "2026-10-17".into(),
        outcome: note.map_or(cv_protocol::TrackerOutcome::Line, |_| {
            cv_protocol::TrackerOutcome::Note
        }),
        score: None,
        full_body: None,
        note_path: note.map(Into::into),
        source_name: None,
        duration_s: None,
        word_count: None,
        access: None,
        complete: None,
        full_word_count: None,
    }
}

fn set_status(c: &Client, item: &str) -> Result<(), ClientError> {
    c.call::<methods::TrackerItemSetStatus>(TrackerItemSetStatusParams {
        source_kind: "blog".into(),
        source_key: "https://b.example/feed".into(),
        item_id: item.into(),
        status: Some('x'),
    })
}

fn bind(c: &Client, path: &str) -> NoteId {
    c.call::<methods::BindNote>(cv_protocol::BindNoteParams { path: path.into() })
        .unwrap()
        .id
}

/// Waits for an invalidation of `id`; returns the ids of every one received until then.
fn invalidated(c: &Client, id: &str) -> Vec<String> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut all = Vec::new();
    while Instant::now() < deadline {
        if let Some(Notification::ViewsInvalidated { view_ids }) =
            c.next_notification(Duration::from_millis(100)).unwrap()
        {
            all.extend(view_ids);
            if all.iter().any(|i| i == id) {
                return all;
            }
        }
    }
    panic!("no invalidation of {id}: {all:?}");
}

fn watching(env: &Env) -> Client {
    let c = env.client();
    c.request(Request::Subscribe(SubscribeParams {
        topics: vec![Topic::ViewsInvalidated],
    }))
    .unwrap();
    c
}

/// Removes every fold of `path`; returns how many verdicts that made.
fn verdicts(env: &Env, c: &Client, path: &str) -> u64 {
    let bytes = std::fs::read(env.vault().join(path)).unwrap();
    let r = c
        .call::<methods::ResolveRemovals>(ResolveRemovalsParams {
            id: bind(c, path),
            base_hash: ContentHash::of(&bytes).as_str().to_owned(),
            op: RemovalOp::All {
                verdict: RemovalVerdict::Delete,
            },
        })
        .unwrap();
    match r {
        ResolveRemovalsResult::Applied(a) => {
            assert!(!a.labels_failed);
            u64::from(a.lines_labelled)
        }
        other => panic!("expected applied, got {other:?}"),
    }
}

fn labels(d: &RunningDaemon) -> Vec<RemovalLabel> {
    d.shared().state().lock().unwrap().removal_labels().unwrap()
}

fn old_label(line: &str) -> RemovalLabel {
    RemovalLabel {
        note_id: None,
        publication: "P".into(),
        kind: String::new(),
        verdict: RemovalVerdict::Keep,
        origin: RemovalOrigin::Fold,
        line_key: cv_ingest::boilerplate::line_key(line),
        line: line.into(),
        at_ms: 3,
    }
}

/// `req` put to the daemon at `socket` on a connection of its own; its answer as it came.
fn relay(socket: &Path, req: &Value) -> Act {
    let Ok(mut s) = UnixStream::connect(socket) else {
        return Act::RawClose(vec![]);
    };
    let greeting = json!({"jsonrpc": "2.0", "id": 1_000_000, "method": "hello",
        "params": {"protocol_version": cv_protocol::PROTOCOL_VERSION, "client": "relay"}});
    s.write_all(format!("{greeting}\n{req}\n").as_bytes())
        .unwrap();
    for line in BufReader::new(s).lines().map_while(Result::ok) {
        let v: Value = serde_json::from_str(&line).unwrap();
        if v["id"] == req["id"] {
            return Act::Raw(format!("{line}\n").into_bytes());
        }
    }
    Act::RawClose(vec![])
}

/// `env` with `peer` for its hub.
fn behind(env: &mut Env, peer: &Peer) {
    let socket = peer.socket.display().to_string();
    env.vars.insert("CV_HUB_SOCKET".into(), socket);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_answers_with_the_hubs_state() {
    let (hub, rep) = hosts();
    let mut db = state_db(&hub);
    db.insert_tracker_item(&item("1", Some("Blog/p.md")))
        .unwrap();
    let png = b"described";
    let md5 = MD5_OF_PNG.to_owned();
    db.put_image_description(&cv_state::ImageDescription {
        md5: md5.clone(),
        kind: "vision".into(),
        narrative: "a red bicycle".into(),
        extraction: String::new(),
        description_hash: String::new(),
        described_at: "2026-01-01T00:00:00Z".into(),
        raw: "{}".into(),
    })
    .unwrap();
    drop(db);
    std::fs::write(rep.vault().join("elsewhere.png"), png).unwrap();
    std::fs::write(rep.vault().join("only-here.md"), "# Only here\n").unwrap();
    std::fs::write(
        rep.root.join("config/views/extra.toml"),
        "source='tracker_items'\n[[views]]\ntype='table'\nname='All'\norder=['title']\n",
    )
    .unwrap();
    let (dh, dr) = (start_in(&hub, times()).await, start_in(&rep, times()).await);
    let (h, r) = (hub.client(), rep.client());
    until_up(&r);

    // Status: the hub's counts beside this daemon's own.
    let s = status(&r);
    assert_eq!(s.role, Some(cv_protocol::Role::Replica));
    assert_eq!((s.tracker_items, s.link_records), (Some(1), Some(0)));
    assert!(s.intake.is_some());
    let l = s.hub.unwrap();
    assert!(l.reachable && l.reason.is_none() && l.last_contact_ms.is_some());
    assert_eq!(l.verdicts_waiting, 0);
    assert_eq!(status(&h).hub, None, "a hub has none");

    // Views: the hub's rows for a tracker view, this host's for a view of the index.
    let theirs = view(&r, TRACKED).unwrap();
    assert_eq!(rows(&theirs), 1);
    assert_eq!(theirs["groups"], view(&h, TRACKED).unwrap()["groups"]);
    assert_eq!(theirs.get("stale_since_ms"), None);
    let more = rows(&view(&r, INDEXED).unwrap());
    assert_eq!(more, rows(&view(&h, INDEXED).unwrap()) + 1);
    let unknown = error(view(&h, "extra#All"));
    assert_eq!(error(view(&r, "extra#All")), unknown, "the hub's own error");

    // Learned hosts.
    // After the start, which drops hosts of publications that are not configured.
    dh.shared()
        .state()
        .lock()
        .unwrap()
        .insert_learned_host(&cv_state::LearnedHost {
            host: "b.example".into(),
            publication: "B".into(),
            first_ms: 4,
            evidence: "rss-link".into(),
        })
        .unwrap();
    let theirs: LearnedHostsResult = r.call::<methods::LearnedHosts>(()).unwrap();
    assert_eq!(theirs.hosts.len(), 1);
    assert_eq!(theirs, h.call::<methods::LearnedHosts>(()).unwrap());

    // Stages: by path, each host with its own id.
    let ids = (bind(&h, "Blog/p.md"), bind(&r, "Blog/p.md"));
    assert_ne!(ids.0, ids.1);
    let stages = |c: &Client, id| c.call::<methods::NoteStages>(NoteStagesParams { id });
    let (theirs, mut ours): (NoteStagesResult, NoteStagesResult) =
        (stages(&h, ids.0).unwrap(), stages(&r, ids.1).unwrap());
    assert_eq!(ours.states.id, Some(ids.1));
    ours.states.id = Some(ids.0);
    assert_eq!(ours, theirs);
    let not_found = |m: &str| (error_codes::NOT_FOUND, m.to_owned());
    let id = bind(&r, "only-here.md");
    assert_eq!(
        error(stages(&r, id)),
        not_found("not synced to the hub yet")
    );
    let id = bind(&r, "a.md");
    assert_eq!(error(stages(&r, id)), not_found("not an intake note: a.md"));
    assert_eq!(
        error(stages(&r, ids.0)).0,
        error_codes::NOT_FOUND,
        "the hub's id means nothing here"
    );

    // Intake rows: no id on the socket, this host's in the answer.
    let list = |c: &Client, omit_note_ids| {
        let p = IntakeListParams {
            omit_note_ids,
            ..IntakeListParams::default()
        };
        let r = c.call::<methods::IntakeList>(p).unwrap();
        assert_eq!(r.items.len(), 1);
        r.items[0].stages.clone().expect("stages").id
    };
    assert_eq!(list(&h, false), Some(ids.0));
    assert_eq!(list(&h, true), None);
    assert_eq!(list(&r, false), Some(ids.1));

    // An image by its content, whatever its path.
    let describe = |path: &str| {
        let p = ImageDescriptionParams { path: path.into() };
        r.call::<methods::ImageDescription>(p).unwrap().narrative
    };
    assert_eq!(describe("elsewhere.png").as_deref(), Some("a red bicycle"));
    assert_eq!(describe("absent.png"), None);
    let narrative = |c: &Client, md5s: Vec<String>| {
        c.call::<methods::ImageNarrative>(ImageNarrativeParams { md5s })
    };
    assert!(narrative(&h, vec![md5.clone(); 4]).is_ok());
    for bad in [
        vec![],
        vec![md5.clone(); 5],
        vec![md5.to_uppercase()],
        vec![md5[1..].to_owned()],
        vec![md5.clone(), "../a.png".into()],
    ] {
        assert_eq!(error(narrative(&h, bad)).0, error_codes::INVALID_PARAMS);
    }

    // A task status is written on the hub only; its refusal passes through.
    set_status(&r, "1").unwrap();
    let stored = |d: &RunningDaemon| {
        let db = d.shared().state().lock().unwrap();
        db.tracker_item_status("blog", "https://b.example/feed", "1")
            .unwrap()
    };
    assert_eq!(stored(&dh), Some(Some('x')));
    assert_eq!(stored(&dr), None);
    assert_eq!(error(set_status(&r, "no")), error(set_status(&h, "no")));

    // What only a hub answers.
    let (code, text) = error(narrative(&r, vec![md5]));
    assert_eq!(code, error_codes::INVALID_PARAMS);
    assert_eq!(
        text,
        "request \"image_narrative\" runs on the hub only; this daemon is a replica"
    );
    drop((h, r));
    stop(dr).await;
    stop(dh).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tracker_views_turn_stale_without_the_hub_and_fresh_with_it() {
    let (hub, rep) = hosts();
    state_db(&hub)
        .insert_tracker_item(&item("1", None))
        .unwrap();
    let dh = start_in(&hub, times()).await;
    let dr = start_in(&rep, times()).await;
    let (c, w) = (rep.client(), watching(&rep));
    until_up(&c);
    assert_eq!(rows(&view(&c, TRACKED).unwrap()), 1);
    poll(|| {
        w.next_notification(Duration::from_millis(300))
            .unwrap()
            .is_none()
    });

    // A change on the hub.
    set_status(&hub.client(), "1").unwrap();
    assert_eq!(
        invalidated(&w, TRACKED),
        [TRACKED],
        "only what the hub runs"
    );
    let fresh = view(&c, TRACKED).unwrap();

    // A note saved here concerns the views of the index only.
    std::fs::write(rep.vault().join("new.md"), "# New\n").unwrap();
    assert!(!invalidated(&w, INDEXED).contains(&TRACKED.to_owned()));
    assert_eq!(rows(&view(&c, INDEXED).unwrap()), 5);

    let before = crate::now_ms();
    stop(dh).await;
    invalidated(&w, TRACKED);
    let l = link(&c);
    assert!(!l.reachable);
    assert_eq!(l.reason.as_deref().map(|r| r.is_empty()), Some(false));
    assert!(l.last_contact_ms.unwrap() <= before + 10_000);
    let s = status(&c);
    assert_eq!((s.tracker_items, s.link_records), (None, None));
    assert_eq!(s.intake, None);
    let mut stale = view(&c, TRACKED).unwrap();
    let since = stale.as_object_mut().unwrap().remove("stale_since_ms");
    assert!(since.unwrap().as_i64().unwrap() <= before);
    assert_eq!(stale["groups"], fresh["groups"]);
    // Other parameters have no earlier result.
    let other = c.call::<methods::ViewRun>(ViewRunParams {
        view_id: TRACKED.into(),
        this_path: Some("a.md".into()),
        sort: None,
        select: None,
    });
    let (code, text) = error(other);
    assert_eq!(code, error_codes::UNAVAILABLE);
    assert!(text.starts_with("the hub is not reachable: "), "{text}");
    let (code, text) = error(set_status(&c, "1"));
    assert_eq!(code, error_codes::UNAVAILABLE);
    assert!(!text.contains("not confirmed"), "nothing was sent: {text}");
    assert_eq!(rows(&view(&c, INDEXED).unwrap()), 5, "local as ever");

    // The hub is back: the same subscription hears it, and later changes on the hub.
    let dh = start_in(&hub, times()).await;
    until_up(&c);
    invalidated(&w, TRACKED);
    assert_eq!(view(&c, TRACKED).unwrap().get("stale_since_ms"), None);
    poll(|| {
        w.next_notification(Duration::from_millis(300))
            .unwrap()
            .is_none()
    });
    dh.shared()
        .state()
        .lock()
        .unwrap()
        .insert_tracker_item(&item("2", None))
        .unwrap();
    invalidated(&w, TRACKED);
    assert_eq!(rows(&view(&c, TRACKED).unwrap()), 2);
    drop((c, w));
    stop(dr).await;
    stop(dh).await;
}

/// Each peer keeps the link down with its reason, and no request waits for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_socket_without_a_hub_behind_it_keeps_the_link_down() {
    let short = HubTimes {
        connect: Duration::from_millis(200),
        ..times()
    };
    let after_hello = |act: fn() -> Act| {
        Peer::start(move |r| match r["method"].as_str() {
            Some("hello") => greets("hello").unwrap(),
            _ => act(),
        })
    };
    let replica = Peer::start(|r| match r["method"].as_str().unwrap() {
        "status" => ok(json!({"generation": 0, "queue": {}, "config_errors": [],
            "services": [], "role": "replica"})),
        m => greets(m).unwrap(),
    });
    let late = "no answer within 0.2 s";
    let no_hub = "the daemon behind CV_HUB_SOCKET is not a hub";
    let peers = [
        (Peer::start(|_| Act::Silent), short, late),
        (after_hello(|| Act::Silent), short, late),
        (
            after_hello(|| Act::Endless),
            times(),
            "an answer is longer than 33554432 bytes",
        ),
        (
            after_hello(|| Act::RawClose(b"{\"jsonrpc\":\"2.0\",\"id".to_vec())),
            times(),
            "the connection was closed",
        ),
        (
            after_hello(|| fails(error_codes::METHOD_NOT_FOUND)),
            times(),
            "it runs another version, which does not know the request",
        ),
        (replica, times(), no_hub),
    ];
    let own = {
        let (_, mut rep) = hosts();
        let socket = rep.vars["CV_SOCKET"].clone();
        rep.vars.insert("CV_HUB_SOCKET".into(), socket);
        (rep, times(), no_hub)
    };
    let unset = {
        let (_, mut rep) = hosts();
        rep.vars.remove("CV_HUB_SOCKET");
        (rep, times(), "CV_HUB_SOCKET is not set")
    };
    let absent = (hosts().1, times(), "connecting: entity not found");
    let mut cases = vec![own, unset, absent];
    for (peer, times, reason) in &peers {
        let mut rep = hosts().1;
        behind(&mut rep, peer);
        cases.push((rep, *times, reason));
    }
    for (env, times, reason) in &cases {
        let d = start_in(env, *times).await;
        let c = env.client();
        poll(|| link(&c).reason.as_deref() == Some(reason));
        let start = Instant::now();
        for _ in 0..5 {
            assert_eq!(
                error(c.call::<methods::LearnedHosts>(())),
                (
                    error_codes::UNAVAILABLE,
                    format!("the hub is not reachable: {reason}")
                )
            );
        }
        assert!(start.elapsed() < Duration::from_secs(5), "{reason}: waits");
        let l = link(&c);
        assert!(!l.reachable && l.last_contact_ms.is_none(), "{reason}");
        drop(c);
        stop(d).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_searches_through_its_hub() {
    let embedder = fake_embedder();
    let hub = search_env(&embedder.url());
    let (_, mut rep) = hosts();
    rep.vars
        .insert("CV_HUB_SOCKET".into(), hub.vars["CV_SOCKET"].clone());
    let dh = start_with(&hub, feeding_exec(), times()).await;
    let mut h = hub.client();
    h.request(run("feed", json!({}), ActionContext::default()))
        .unwrap();
    let dr = start_in(&rep, times()).await;
    let mut c = rep.client();
    until_up(&c);
    let r = search(&mut c, "zebra");
    assert!(r.semantic && !r.offline);
    assert_eq!(r.hits.len(), 1);
    assert_eq!(r, search(&mut h, "zebra"));
    drop((c, h));
    stop(dh).await;
    stop(dr).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_late_search_leaves_the_link_up_and_any_other_late_call_takes_it_down() {
    let peer = Peer::start(|r| match r["method"].as_str().unwrap() {
        "search" | "learned_hosts" => Act::Silent,
        m => greets(m).unwrap(),
    });
    let (_, mut rep) = hosts();
    behind(&mut rep, &peer);
    let d = start_in(
        &rep,
        HubTimes {
            call: Duration::from_millis(300),
            ..times()
        },
    )
    .await;
    let c = rep.client();
    until_up(&c);
    let r: SearchResult = c
        .call::<methods::Search>(SearchParams {
            query: "synthetic post".into(),
            limit: 10,
        })
        .unwrap();
    assert!(r.offline && !r.semantic);
    assert_eq!(r.hits.len(), 1);
    assert_eq!(r.hits[0].path, "post.md");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!((peer.count("search"), peer.count("subscribe")), (1, 1));
    assert!(link(&c).reachable, "a slow search is no lost hub");

    let (code, text) = error(c.call::<methods::LearnedHosts>(()));
    assert_eq!(code, error_codes::UNAVAILABLE);
    assert_eq!(text, "the hub is not reachable: no answer within 0.3 s");
    // Down, and up again by itself.
    poll(|| peer.count("subscribe") == 2);
    until_up(&c);
    drop(c);
    stop(d).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_late_failure_on_an_earlier_link_does_not_end_the_newer_one() {
    let peer = Peer::start(|r| match r["method"].as_str().unwrap() {
        "learned_hosts" => Act::Silent,
        "tracker_item_set_status" => Act::RawClose(vec![]),
        m => greets(m).unwrap(),
    });
    let (_, mut rep) = hosts();
    behind(&mut rep, &peer);
    let d = start_in(
        &rep,
        HubTimes {
            call: Duration::from_secs(3),
            ..times()
        },
    )
    .await;
    let c = rep.client();
    until_up(&c);
    let slow = rep.client();
    let late = std::thread::spawn(move || error(slow.call::<methods::LearnedHosts>(())));
    poll(|| peer.count("learned_hosts") == 1);
    let (code, text) = error(set_status(&c, "1"));
    assert_eq!(code, error_codes::UNAVAILABLE);
    assert_eq!(
        text,
        "the hub is not reachable: the connection was closed; the change is not confirmed and may have been made"
    );
    poll(|| peer.count("subscribe") == 2);
    until_up(&c);
    assert!(!late.is_finished(), "the slow call outlives its link");
    let (code, text) = late.join().unwrap();
    assert_eq!(code, error_codes::UNAVAILABLE);
    assert!(text.contains("no answer within 3 s"), "{text}");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(peer.count("subscribe"), 2, "the newer link stands");
    assert!(link(&c).reachable);
    drop(c);
    stop(d).await;
}

/// A hub of an older version: what it does not know has the offline answer, the link stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_older_hub_answers_what_it_knows() {
    let peer = Peer::start(|r| {
        greets(r["method"].as_str().unwrap())
            .unwrap_or_else(|| fails(error_codes::METHOD_NOT_FOUND))
    });
    let (_, mut rep) = hosts();
    behind(&mut rep, &peer);
    let d = start_in(&rep, times()).await;
    let mut c = rep.client();
    until_up(&c);
    assert_eq!(
        error(c.call::<methods::LearnedHosts>(())),
        (
            error_codes::UNAVAILABLE,
            "the hub is not reachable: it runs another version, which does not know the request"
                .to_owned()
        )
    );
    assert!(search(&mut c, "synthetic").offline);
    let made = verdicts(&rep, &c, "post.md");
    poll(|| peer.count("deliver_removal_labels") == 1);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        peer.count("deliver_removal_labels"),
        1,
        "not again and again"
    );
    let l = link(&c);
    assert!(l.reachable);
    assert_eq!(l.verdicts_waiting, made);
    assert_eq!(peer.count("subscribe"), 1);
    drop(c);
    stop(d).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_idle_link_stays_up_by_its_pings_and_ends_when_one_is_not_answered() {
    let (hub, rep) = hosts();
    let dh = start_in(&hub, times()).await;
    // A real daemon answers `hello` again on an open connection.
    let mut conn = Conn::open(Path::new(&hub.vars["CV_SOCKET"])).await.unwrap();
    for _ in 0..3 {
        let id = conn.send(vec![hello()]).await.unwrap();
        conn.answer::<cv_protocol::HelloResult>(id).await.unwrap();
    }
    let quick = HubTimes {
        ping_every: Duration::from_millis(30),
        ping: Duration::from_secs(10),
        ..times()
    };
    let dr = start_in(&rep, quick).await;
    let c = rep.client();
    until_up(&c);
    let mut events = dr.subscribe();
    let contact = link(&c).last_contact_ms;
    tokio::time::sleep(Duration::from_millis(600)).await;
    while let Ok(n) = events.try_recv() {
        assert!(!matches!(n, Notification::ViewsInvalidated { .. }), "{n:?}");
    }
    let l = link(&c);
    assert!(l.reachable && l.last_contact_ms > contact);
    drop(c);
    stop(dr).await;
    stop(dh).await;

    let greeted = AtomicUsize::new(0);
    let mute = Peer::start(move |r| match r["method"].as_str().unwrap() {
        "hello" if greeted.fetch_add(1, Ordering::SeqCst) > 0 => Act::Silent,
        m => greets(m).unwrap(),
    });
    let (_, mut rep) = hosts();
    behind(&mut rep, &mute);
    let d = start_in(
        &rep,
        HubTimes {
            ping: Duration::from_millis(100),
            ping_every: Duration::from_millis(100),
            call: Duration::from_millis(100),
            ..times()
        },
    )
    .await;
    let mut events = d.subscribe();
    let mut came_and_went = 0;
    while came_and_went < 2 {
        let n = tokio::time::timeout(Duration::from_secs(10), events.recv()).await;
        if let Notification::ViewsInvalidated { view_ids } = n.expect("no event").unwrap() {
            came_and_went += usize::from(view_ids == [TRACKED]);
        }
    }
    let l = link(&rep.client());
    assert_eq!(l.reason.as_deref(), Some("no answer within 0.1 s"));
    assert!(l.last_contact_ms.is_some());
    stop(d).await;
}

/// Verdicts from before there were keys and verdicts made offline, over a restart of each daemon.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn verdicts_made_offline_are_delivered_once_with_the_hubs_note_ids() {
    let (hub, rep) = hosts();
    std::fs::write(rep.vault().join("only-here.md"), FOLDED).unwrap();
    let old = [old_label("an old line"), old_label("another old line")];
    state_db(&rep).insert_removal_labels(&old).unwrap();
    let d = start_in(&rep, times()).await;
    let c = rep.client();
    assert_eq!(link(&c).verdicts_waiting, 2, "the old rows have keys");
    let made = verdicts(&rep, &c, "post.md");
    assert!(made >= 2);
    assert_eq!(link(&c).verdicts_waiting, 2 + made);
    drop(c);
    stop(d).await;
    let dr = start_in(&rep, times()).await;
    let c = rep.client();
    let made = 2 + made + verdicts(&rep, &c, "only-here.md");
    assert_eq!(link(&c).verdicts_waiting, made);
    let ours = labels(&dr);

    let dh = start_in(&hub, times()).await;
    let h = hub.client();
    let own = i64::try_from(bind(&h, "post.md").0).unwrap();
    let theirs = i64::try_from(bind(&c, "post.md").0).unwrap();
    assert_ne!(own, theirs);
    poll(|| link(&c).verdicts_waiting == 0);
    let stored = labels(&dh);
    assert_eq!(stored.len() as u64, made);
    for (s, o) in stored.iter().zip(&ours) {
        let on_post = o.note_id == Some(theirs);
        assert_eq!(s.note_id, on_post.then_some(own));
        let note_id = o.note_id;
        assert_eq!(
            RemovalLabel {
                note_id,
                ..s.clone()
            },
            *o,
            "oldest first"
        );
    }
    let known = dh
        .shared()
        .state()
        .lock()
        .unwrap()
        .note_id_at("only-here.md");
    assert_eq!(known.unwrap(), None, "the hub minted no id");
    assert_eq!(labels(&dr), ours, "the replica keeps its rows");

    // A verdict while the link is up needs no reconnect, and a restart of the hub repeats nothing.
    std::fs::write(rep.vault().join("late.md"), FOLDED).unwrap();
    let more = verdicts(&rep, &c, "late.md");
    poll(|| link(&c).verdicts_waiting == 0);
    assert_eq!(labels(&dh).len() as u64, made + more);
    drop(h);
    stop(dh).await;
    let dh = start_in(&hub, times()).await;
    until_up(&c);
    assert_eq!(labels(&dh).len() as u64, made + more);
    assert_eq!(status(&hub.client()).hub, None);
    let waiting = |d: &RunningDaemon| {
        let db = d.shared().state().lock().unwrap();
        db.waiting_removal_label_count().unwrap()
    };
    assert_eq!(waiting(&dh), 0);
    drop(c);
    stop(dr).await;
    stop(dh).await;
}

/// The keys of each `deliver_removal_labels` that `peer` received.
fn sent_keys(peer: &Peer) -> Vec<Vec<String>> {
    let seen = peer.seen.lock().unwrap();
    seen.iter()
        .filter(|r| r["method"] == "deliver_removal_labels")
        .map(|r| {
            let labels = r["params"]["labels"].as_array().unwrap();
            labels
                .iter()
                .map(|l| {
                    assert_eq!(l.get("note_id"), None);
                    l["key"].as_str().unwrap().to_owned()
                })
                .collect()
        })
        .collect()
}

/// The hub's socket behind a relay which does `first` with the answers to the first delivery.
fn relayed(hub: &Env, first: impl Fn(Act) -> Act + Send + Sync + 'static) -> Peer {
    let socket = PathBuf::from(&hub.vars["CV_SOCKET"]);
    let n = AtomicUsize::new(0);
    Peer::start(move |r| {
        let answer = relay(&socket, r);
        if r["method"] == "deliver_removal_labels" && n.fetch_add(1, Ordering::SeqCst) == 0 {
            return first(answer);
        }
        answer
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lost_answer_sends_the_same_keys_again_and_stores_nothing_twice() {
    let (hub, mut rep) = hosts();
    let dh = start_in(&hub, times()).await;
    // The hub has stored them; its answer never arrives, then one that does not add up.
    for lost in [
        || Act::RawClose(b"{\"jsonrpc\"".to_vec()),
        || ok(json!({"stored": 0, "known": 0})),
    ] {
        let before = labels(&dh).len();
        let peer = relayed(&hub, move |_| lost());
        behind(&mut rep, &peer);
        std::fs::write(rep.vault().join("post.md"), FOLDED).unwrap();
        let dr = start_in(&rep, times()).await;
        let c = rep.client();
        until_up(&c);
        let made = verdicts(&rep, &c, "post.md");
        poll(|| link(&c).verdicts_waiting == 0);
        let sent = sent_keys(&peer);
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0], sent[1]);
        assert_eq!(sent[0].len() as u64, made);
        assert_eq!((labels(&dh).len() - before) as u64, made);
        drop(c);
        stop(dr).await;
    }
    stop(dh).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_verdict_does_not_hold_up_the_others() {
    let (hub, mut rep) = hosts();
    let dh = start_in(&hub, times()).await;
    let socket = PathBuf::from(&hub.vars["CV_SOCKET"]);
    let peer = Peer::start(move |r| match r["method"].as_str().unwrap() {
        "learned_hosts" => Act::RawClose(vec![]),
        _ => relay(&socket, r),
    });
    behind(&mut rep, &peer);
    let rows = [
        old_label("one line"),
        old_label("  Not  NORMALIZED "),
        old_label("two lines"),
    ];
    state_db(&rep).insert_removal_labels(&rows).unwrap();
    let dr = start_in(&rep, times()).await;
    let c = rep.client();
    until_up(&c);
    let sizes = || sent_keys(&peer).iter().map(Vec::len).collect::<Vec<_>>();
    poll(|| sizes() == [3, 1, 1, 1] && link(&c).verdicts_waiting == 1);
    assert_eq!(labels(&dh).len(), 2);
    let made = verdicts(&rep, &c, "post.md");
    poll(|| link(&c).verdicts_waiting == 1);
    std::thread::sleep(Duration::from_millis(300));
    let new = usize::try_from(made).unwrap();
    assert_eq!(sizes(), [3, 1, 1, 1, new], "refused once, not again");
    assert!(link(&c).reachable);
    // Tried again on the next connection.
    error(c.call::<methods::LearnedHosts>(()));
    poll(|| sizes() == [3, 1, 1, 1, new, 1]);
    until_up(&c);
    assert_eq!(link(&c).verdicts_waiting, 1);
    assert_eq!(labels(&dh).len(), 2 + new);
    drop(c);
    stop(dr).await;
    stop(dh).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn verdicts_made_during_a_delivery_all_arrive_in_bounded_batches() {
    let (hub, mut rep) = hosts();
    let dh = start_in(&hub, times()).await;
    let (go, wait) = std::sync::mpsc::channel::<()>();
    let wait = Mutex::new(wait);
    let peer = relayed(&hub, move |answer| {
        wait.lock().unwrap().recv().unwrap();
        answer
    });
    behind(&mut rep, &peer);
    let notes: Vec<String> = (0..6).map(|i| format!("post{i}.md")).collect();
    for n in &notes {
        std::fs::write(rep.vault().join(n), FOLDED).unwrap();
    }
    let old: Vec<_> = (0..450).map(|i| old_label(&format!("line {i}"))).collect();
    let old: Vec<_> = old
        .into_iter()
        .map(|l| {
            let line = cv_ingest::boilerplate::normalize_line(&l.line).unwrap();
            old_label(&line)
        })
        .collect();
    state_db(&rep).insert_removal_labels(&old).unwrap();
    let dr = start_in(&rep, times()).await;
    let c = rep.client();
    poll(|| sent_keys(&peer).len() == 1);
    // The first batch is on its way: the link serves other requests, and verdicts are made.
    assert!(link(&c).reachable);
    let made: u64 = std::thread::scope(|s| {
        let each: Vec<_> = notes
            .iter()
            .map(|n| s.spawn(|| verdicts(&rep, &rep.client(), n)))
            .collect();
        each.into_iter().map(|t| t.join().unwrap()).sum()
    });
    assert_eq!(link(&c).verdicts_waiting, 450 + made);
    go.send(()).unwrap();
    poll(|| link(&c).verdicts_waiting == 0);
    assert_eq!(labels(&dh).len() as u64, 450 + made);
    let sent = sent_keys(&peer);
    assert_eq!((sent[0].len(), sent[1].len()), (200, 200));
    let mut keys = sent.concat();
    let n = keys.len();
    keys.sort_unstable();
    keys.dedup();
    assert_eq!(
        (keys.len(), n as u64),
        (n, 450 + made),
        "each key went once"
    );
    drop(c);
    stop(dr).await;
    stop(dh).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_stops_while_a_delivery_is_not_answered() {
    let peer = Peer::start(|r| greets(r["method"].as_str().unwrap()).unwrap_or(Act::Silent));
    let (_, mut rep) = hosts();
    behind(&mut rep, &peer);
    let long = Duration::from_secs(3600);
    let d = start_in(
        &rep,
        HubTimes {
            deliver: long,
            ..times()
        },
    )
    .await;
    let c = rep.client();
    until_up(&c);
    let made = verdicts(&rep, &c, "post.md");
    poll(|| peer.count("deliver_removal_labels") == 1);
    assert_eq!(link(&c).verdicts_waiting, made);
    drop(c);
    stop(d).await;
    assert_eq!(state_db(&rep).waiting_removal_label_count().unwrap(), made);
}

/// `deliver_removal_labels` on the hub: all of a call or nothing, and a key once for good.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_hub_refuses_a_bad_batch_whole_and_knows_a_key_after_a_restart() {
    let (hub, _) = hosts();
    let d = start_in(&hub, times()).await;
    let c = hub.client();
    let row = |i: usize| cv_protocol::DeliveredRemovalLabel {
        key: format!("{i:032x}"),
        path: Some("post.md".into()),
        publication: "P".into(),
        kind: String::new(),
        verdict: RemovalVerdict::Keep,
        origin: RemovalOrigin::Fold,
        line: "a line".into(),
        at_ms: 1,
    };
    let deliver = |c: &Client, labels| {
        let p = cv_protocol::DeliverRemovalLabelsParams { labels };
        c.call::<methods::DeliverRemovalLabels>(p)
    };
    let bad = |f: fn(&mut cv_protocol::DeliveredRemovalLabel)| {
        let mut l = row(1);
        f(&mut l);
        vec![row(0), l]
    };
    for batch in [
        (0..201).map(row).collect(),
        bad(|l| l.key = "A".repeat(32)),
        bad(|l| l.key = "a".repeat(31)),
        bad(|l| l.key.clear()),
        bad(|l| l.line = " A  Line ".into()),
        bad(|l| l.line.clear()),
    ] {
        assert_eq!(error(deliver(&c, batch)).0, error_codes::INVALID_PARAMS);
        assert!(labels(&d).is_empty());
    }
    let counts = |c: &Client, n: usize| {
        let r = deliver(c, (0..n).map(row).collect()).unwrap();
        (r.stored, r.known)
    };
    assert_eq!(counts(&c, 0), (0, 0));
    assert_eq!(counts(&c, 150), (150, 0));
    drop(c);
    stop(d).await;
    let d = start_in(&hub, times()).await;
    let c = hub.client();
    assert_eq!(counts(&c, 200), (50, 150));
    let stored = labels(&d);
    assert_eq!(stored.len(), 200);
    let key = cv_ingest::boilerplate::line_key("a line");
    assert!(stored.iter().all(|l| l.line_key == key));
    drop(c);
    stop(d).await;
}
