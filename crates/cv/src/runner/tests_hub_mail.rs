//! A replica's mail on its way to the hub, over two daemons (plan replica-mail-forwarding). Every
//! message is synthetic.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

use super::*;
use crate::runner::ProductionExecutor;
use crate::steps::util::md5_hex;

const MAX: usize = 25 * 1024 * 1024;
const HUB_ACTIONS: &str = "[[action]]\nid = \"track-mail\"\nresources = { note = false, keys = [\"tracker::mail\"] }\n[[action.steps]]\ntype = \"track_mail\"\n";

fn mail_dir(env: &Env) -> PathBuf {
    env.root.join("mail")
}

fn mail_on(env: &Env) {
    let dir = mail_dir(env);
    std::fs::create_dir_all(&dir).unwrap();
    let text = format!(
        "[mail]\nenabled = true\nmaildir = {:?}\n",
        dir.to_str().unwrap()
    );
    std::fs::write(env.root.join("config/pipelines.toml"), text).unwrap();
}

/// Two hosts with mail on; the hub files what arrives.
fn mail_hosts() -> (Env, Env) {
    let (hub, rep) = hosts();
    mail_on(&hub);
    mail_on(&rep);
    let config = hub.root.join("config");
    std::fs::write(config.join("actions.toml"), HUB_ACTIONS).unwrap();
    std::fs::write(
        config.join("captures.toml"),
        "[periods.day]\nfolder = \"daily\"\nformat = \"YYYY-MM-DD\"\n",
    )
    .unwrap();
    (hub, rep)
}

async fn start_hub(env: &Env) -> RunningDaemon {
    start_with(env, Arc::new(ProductionExecutor), times()).await
}

fn eml(id: &str, body: &str) -> Vec<u8> {
    format!(
        "From: Sender <who@stranger.example>\r\nSubject: Letter {id}\r\nMessage-ID: <{id}@x.example>\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{body}\r\n"
    )
    .into_bytes()
}

/// As a browser saves one: written beside, then renamed into place.
fn put(env: &Env, rel: &str, bytes: &[u8]) {
    let at = mail_dir(env).join(rel);
    std::fs::create_dir_all(at.parent().unwrap()).unwrap();
    let part = mail_dir(env).join("download.part");
    std::fs::write(&part, bytes).unwrap();
    std::fs::rename(part, at).unwrap();
}

fn has(env: &Env, rel: &str) -> bool {
    mail_dir(env).join(rel).exists()
}

/// The copies of `bytes` in the hub's folder and its `processed/`.
fn held(hub: &Env, bytes: &[u8]) -> usize {
    let name = format!("{}.eml", md5_hex(bytes));
    ["", "processed"]
        .iter()
        .filter(|d| std::fs::read(mail_dir(hub).join(d).join(&name)).is_ok_and(|b| b == bytes))
        .count()
}

/// The notes of the message `id` in `env`'s vault.
fn notes(env: &Env, id: &str) -> usize {
    fn walk(dir: &Path, needle: &str) -> usize {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return 0;
        };
        entries
            .flatten()
            .map(|e| match e.path() {
                p if p.is_dir() => walk(&p, needle),
                p => usize::from(std::fs::read_to_string(p).is_ok_and(|t| t.contains(needle))),
            })
            .sum()
    }
    walk(&env.vault(), &format!("{id}@x.example"))
}

/// Filed by the hub: one note, and the one copy moved to `processed/`.
fn filed(hub: &Env, id: &str, bytes: &[u8]) {
    let name = format!("{}.eml", md5_hex(bytes));
    poll(|| has(hub, &format!("processed/{name}")) && notes(hub, id) == 1);
    assert_eq!(held(hub, bytes), 1);
}

fn deliver(c: &Client, data_base64: String) -> Result<bool, ClientError> {
    c.call::<methods::DeliverMail>(cv_protocol::DeliverMailParams { data_base64 })
        .map(|r| r.stored)
}

fn encoded(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

fn waiting(c: &Client) -> Option<u64> {
    link(c).mail_waiting
}

/// The messages `peer` was asked to take, as sent.
fn sent(peer: &Peer) -> Vec<Vec<u8>> {
    let seen = peer.seen.lock().unwrap();
    seen.iter()
        .filter(|r| r["method"] == "deliver_mail")
        .map(|r| {
            let data = r["params"]["data_base64"].as_str().unwrap();
            STANDARD.decode(data).unwrap()
        })
        .collect()
}

/// The hub's socket behind a relay; `change` may replace the answer to a `deliver_mail`, whose
/// number from 0 it gets.
fn relaying(hub: &Env, change: impl Fn(usize, Act) -> Act + Send + Sync + 'static) -> Peer {
    let socket = PathBuf::from(&hub.vars["CV_SOCKET"]);
    let n = AtomicUsize::new(0);
    Peer::start(move |r| {
        if r["method"] == "learned_hosts" {
            return Act::RawClose(vec![]);
        }
        let answer = relay(&socket, r);
        if r["method"] == "deliver_mail" {
            return change(n.fetch_add(1, Ordering::SeqCst), answer);
        }
        answer
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_saved_on_the_replica_becomes_a_note_on_the_hub() {
    let (hub, rep) = mail_hosts();
    let (a, b, c_) = (eml("a", "alpha"), eml("b", "beta"), eml("c", "gamma"));
    put(&rep, "a.eml", &a);
    put(&rep, "new/b", &b);
    let dr = start_in(&rep, times()).await;
    let c = rep.client();
    assert!(!link(&c).reachable);
    assert_eq!(waiting(&c), Some(2), "also without the hub");

    let dh = start_hub(&hub).await;
    poll(|| waiting(&c) == Some(0));
    assert!(has(&rep, "processed/a.eml") && has(&rep, "cur/b:2,S"));
    filed(&hub, "a", &a);
    filed(&hub, "b", &b);
    put(&rep, "c.eml", &c_);
    poll(|| has(&rep, "processed/c.eml"));
    filed(&hub, "c", &c_);
    assert_eq!(queued_actions(&dr), Vec::<String>::new(), "no run here");
    assert_eq!(notes(&rep, "a"), 0, "the note comes by the sync");
    drop(c);
    stop(dr).await;
    stop(dh).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_sent_again_makes_one_file_and_one_note() {
    let (hub, mut rep) = mail_hosts();
    let dh = start_hub(&hub).await;
    // The hub has stored it; its answer never arrives.
    let peer = relaying(&hub, |n, answer| {
        if n == 0 {
            Act::RawClose(b"{\"jsonrpc\"".to_vec())
        } else {
            answer
        }
    });
    behind(&mut rep, &peer);
    let a = eml("a", "alpha");
    put(&rep, "a.eml", &a);
    let dr = start_in(&rep, times()).await;
    poll(|| has(&rep, "processed/a.eml"));
    assert_eq!(sent(&peer), [a.clone(), a.clone()]);
    filed(&hub, "a", &a);
    stop(dr).await;

    // After `track_mail` moved it, and after a restart.
    assert!(!deliver(&hub.client(), encoded(&a)).unwrap());
    stop(dh).await;
    let dh = start_hub(&hub).await;
    assert!(!deliver(&hub.client(), encoded(&a)).unwrap());
    assert_eq!((held(&hub, &a), notes(&hub, "a")), (1, 1));

    // Two equal requests at once.
    for i in 0..5 {
        let id = format!("twice{i}");
        let m = eml(&id, "delta");
        let data = encoded(&m);
        let clients = [hub.client(), hub.client()];
        let go = std::sync::Barrier::new(2);
        let mut stored: Vec<bool> = std::thread::scope(|s| {
            let each: Vec<_> = clients
                .iter()
                .map(|c| {
                    s.spawn(|| {
                        go.wait();
                        deliver(c, data.clone()).unwrap()
                    })
                })
                .collect();
            each.into_iter().map(|t| t.join().unwrap()).collect()
        });
        stored.sort_unstable();
        assert_eq!(stored, [false, true]);
        filed(&hub, &id, &m);
    }

    // The name is taken by other bytes, in either folder.
    for dir in ["processed", ""] {
        let m = eml(&format!("taken{dir}"), "epsilon");
        let name = format!("{}.eml", md5_hex(&m));
        let at = mail_dir(&hub).join(dir).join(&name);
        // Not a message, so `track_mail` leaves it where it is.
        std::fs::write(&at, "other").unwrap();
        let (code, text) = error(deliver(&hub.client(), encoded(&m)));
        assert_eq!(code, error_codes::INVALID_PARAMS);
        assert_eq!(text, "the message's name holds other bytes");
        assert_eq!(std::fs::read_to_string(&at).unwrap(), "other");
        assert_eq!(held(&hub, &m), 0);
    }
    stop(dh).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_is_sent_once_it_stops_changing_and_a_replaced_file_stays() {
    let (hub, mut rep) = mail_hosts();
    let dh = start_hub(&hub).await;
    let second = eml("second", "the file that took its place");
    let target = mail_dir(&rep).join("g.eml");
    let (path, bytes) = (target.clone(), second.clone());
    let peer = relaying(&hub, move |n, answer| {
        if n == 0 {
            let part = path.with_extension("part");
            std::fs::write(&part, &bytes).unwrap();
            std::fs::rename(part, &path).unwrap();
        }
        answer
    });
    behind(&mut rep, &peer);
    let pause = Duration::from_millis(500);
    let dr = start_in(
        &rep,
        HubTimes {
            mail_every: pause,
            ..times()
        },
    )
    .await;
    // Without parts it is complete once its headers are.
    let mut first = eml("first", "a body that");
    std::fs::write(&target, &first).unwrap();
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&target)
        .unwrap();
    let growing = Instant::now();
    while growing.elapsed() < pause * 4 {
        file.write_all(b"grows ").unwrap();
        first.extend_from_slice(b"grows ");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(peer.count("deliver_mail"), 0, "not while it grows");
    drop(file);
    poll(|| peer.count("deliver_mail") == 2);
    assert_eq!(sent(&peer), [first.clone(), second.clone()]);
    poll(|| has(&rep, "processed/g.eml"));
    assert_eq!(
        std::fs::read(mail_dir(&rep).join("processed/g.eml")).unwrap(),
        second,
        "the file that replaced the sent one was not moved as if sent"
    );
    assert!(!has(&rep, "processed/g-dup1.eml"));
    filed(&hub, "first", &first);
    filed(&hub, "second", &second);
    stop(dr).await;
    stop(dh).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_cannot_be_delivered_stays_and_a_failed_move_is_not_sent_again() {
    let (hub, mut rep) = mail_hosts();
    let dh = start_hub(&hub).await;
    let peer = relaying(&hub, |n, answer| {
        if n == 0 {
            fails(error_codes::INVALID_PARAMS)
        } else {
            answer
        }
    });
    behind(&mut rep, &peer);
    let big = eml("big", &"x".repeat(MAX));
    let (b, c_, d, e) = (
        eml("b", "refused"),
        eml("c", "goes"),
        eml("d", "stuck"),
        eml("e", "later"),
    );
    put(&rep, "a.eml", &big);
    put(&rep, "b.eml", &b);
    put(&rep, "c.eml", &c_);
    let dr = start_in(&rep, times()).await;
    let c = rep.client();
    poll(|| has(&rep, "processed/c.eml"));
    assert_eq!(sent(&peer), [b.clone(), c_.clone()]);
    assert_eq!(waiting(&c), Some(2));

    // From here on no move of a loose file succeeds.
    std::fs::rename(
        mail_dir(&rep).join("processed"),
        mail_dir(&rep).join("kept"),
    )
    .unwrap();
    std::fs::write(mail_dir(&rep).join("processed"), "in the way").unwrap();
    put(&rep, "d.eml", &d);
    poll(|| peer.count("deliver_mail") == 3);

    // A new link forgets neither the failed move nor the refusal.
    error(c.call::<methods::LearnedHosts>(()));
    poll(|| peer.count("subscribe") == 2);
    until_up(&c);
    // `e` comes after them in every pass, so a pass has been over both when it is sent.
    put(&rep, "e.eml", &e);
    poll(|| peer.count("deliver_mail") >= 4);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(sent(&peer), [b, c_, d, e]);
    assert!(has(&rep, "a.eml") && has(&rep, "b.eml") && has(&rep, "d.eml"));
    assert_eq!(waiting(&c), Some(4));
    drop(c);
    stop(dr).await;
    stop(dh).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hub_without_the_request_leaves_the_mail_and_takes_verdicts() {
    let (hub, mut rep) = mail_hosts();
    let dh = start_hub(&hub).await;
    let socket = PathBuf::from(&hub.vars["CV_SOCKET"]);
    let peer = Peer::start(move |r| match r["method"].as_str().unwrap() {
        "deliver_mail" => fails(error_codes::METHOD_NOT_FOUND),
        _ => relay(&socket, r),
    });
    behind(&mut rep, &peer);
    put(&rep, "a.eml", &eml("a", "alpha"));
    put(&rep, "b.eml", &eml("b", "beta"));
    let dr = start_in(&rep, times()).await;
    let c = rep.client();
    poll(|| peer.count("deliver_mail") == 1);
    assert!(verdicts(&rep, &c, "post.md") > 0);
    poll(|| link(&c).verdicts_waiting == 0);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(peer.count("deliver_mail"), 1, "not again on this link");
    assert!(has(&rep, "a.eml") && has(&rep, "b.eml"));
    let l = link(&c);
    assert!(l.reachable);
    assert_eq!(l.mail_waiting, Some(2));
    drop(c);
    stop(dr).await;
    stop(dh).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_late_mail_answer_holds_up_no_verdict_and_leaves_the_link_up() {
    let (hub, mut rep) = mail_hosts();
    let dh = start_hub(&hub).await;
    let socket = PathBuf::from(&hub.vars["CV_SOCKET"]);
    let peer = Peer::start(move |r| match r["method"].as_str().unwrap() {
        "deliver_mail" => Act::Silent,
        _ => relay(&socket, r),
    });
    behind(&mut rep, &peer);
    put(&rep, "a.eml", &eml("a", "alpha"));
    put(&rep, "b.eml", &eml("b", "beta"));

    // The mail deadline is far off: the verdicts go while the answer is out.
    let dr = start_in(&rep, times()).await;
    let c = rep.client();
    poll(|| peer.count("deliver_mail") == 1);
    assert!(verdicts(&rep, &c, "post.md") > 0);
    poll(|| link(&c).verdicts_waiting == 0);
    assert_eq!(
        peer.count("deliver_mail"),
        1,
        "still waiting for its answer"
    );
    drop(c);
    stop(dr).await;

    let subscribed = peer.count("subscribe");
    let dr = start_in(
        &rep,
        HubTimes {
            mail: Duration::from_millis(300),
            ..times()
        },
    )
    .await;
    let c = rep.client();
    // `a` runs out of time, then `b` has its turn on the same link.
    poll(|| peer.count("deliver_mail") == 3);
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(peer.count("deliver_mail"), 3, "neither again so soon");
    assert!(link(&c).reachable);
    assert_eq!(peer.count("subscribe"), subscribed + 1);
    assert!(has(&rep, "a.eml") && has(&rep, "b.eml"));
    drop(c);
    stop(dr).await;
    stop(dh).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_of_the_full_size_crosses_the_socket() {
    let (hub, rep) = hosts();
    mail_on(&hub);
    mail_on(&rep);
    let head = eml("full", "").len();
    let full = eml("full", &"x".repeat(MAX - head));
    assert_eq!(full.len(), MAX);
    put(&rep, "full.eml", &full);
    let long = Duration::from_secs(120);
    let dh = start_in(&hub, times()).await;
    let dr = start_in(
        &rep,
        HubTimes {
            mail: long,
            ..times()
        },
    )
    .await;
    let start = Instant::now();
    while !has(&rep, "processed/full.eml") {
        assert!(start.elapsed() < long, "not delivered");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(held(&hub, &full), 1);
    stop(dr).await;
    stop(dh).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_hub_takes_only_a_finished_message_and_a_replica_takes_none() {
    let (hub, rep) = mail_hosts();
    let dh = start_hub(&hub).await;
    let dr = start_in(&rep, times()).await;
    let (h, r) = (hub.client(), rep.client());

    let (code, text) = error(deliver(&r, encoded(&eml("a", "alpha"))));
    assert_eq!(code, error_codes::INVALID_PARAMS);
    assert_eq!(
        text,
        "request \"deliver_mail\" runs on the hub only; this daemon is a replica"
    );
    assert_eq!(queued_actions(&dr), Vec::<String>::new());

    let large = "the message is larger than 25 MiB";
    let unfinished =
        b"From: a@b.example\r\nContent-Type: multipart/mixed; boundary=z\r\n\r\n--z\r\n";
    for (data, want) in [
        ("!!".to_owned(), "bad base64"),
        ("A".repeat((MAX + 8) / 3 * 4 + 4), large),
        (encoded(&vec![b'x'; MAX + 1]), large),
        (encoded(unfinished), "the message is incomplete"),
        (encoded(b"x-only: y\r\n\r\nbody\r\n"), "not a message"),
    ] {
        let (code, text) = error(deliver(&h, data));
        assert_eq!((code, text.as_str()), (error_codes::INVALID_PARAMS, want));
    }
    let left = std::fs::read_dir(mail_dir(&hub)).unwrap().count();
    assert_eq!(left, 0, "nothing was written");

    // A folder that cannot be written is told without its path.
    std::fs::remove_dir_all(mail_dir(&hub)).unwrap();
    assert_eq!(
        error(deliver(&h, encoded(&eml("a", "alpha")))),
        (
            error_codes::UNAVAILABLE,
            "the mail folder cannot be written".to_owned()
        )
    );
    drop((h, r));
    stop(dr).await;
    stop(dh).await;

    let (off, _) = hosts();
    let d = start_in(&off, times()).await;
    assert_eq!(
        error(deliver(&off.client(), encoded(&eml("a", "alpha")))).0,
        error_codes::UNAVAILABLE
    );
    stop(d).await;
}
