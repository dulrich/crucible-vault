//! The replica's client against peers that misbehave (plan multi-host-replica WP-7). [`Peer`] is
//! also the scripted hub of `runner/tests_hub.rs`.

use std::io::{BufRead, BufReader as StdReader, Write};
use std::os::unix::net::{UnixListener, UnixStream as StdStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use cv_protocol::methods;
use serde_json::json;

use super::*;

/// What a [`Peer`] does with one request.
pub(crate) enum Act {
    /// Answers with this outcome: an object with `result` or `error`.
    Answer(Value),
    /// Writes these bytes and goes on.
    Raw(Vec<u8>),
    /// Writes these bytes and closes the connection.
    RawClose(Vec<u8>),
    Silent,
    /// Writes a line without an end for as long as the other side reads.
    Endless,
}

pub(crate) fn ok(result: Value) -> Act {
    Act::Answer(json!({ "result": result }))
}

pub(crate) fn fails(code: i64) -> Act {
    Act::Answer(json!({"error": {"code": code, "message": "m"}}))
}

/// The answers that bring a link up: a hub that answers `hello`, `subscribe` and `status`.
pub(crate) fn greets(method: &str) -> Option<Act> {
    match method {
        "hello" => Some(ok(
            json!({"protocol_version": PROTOCOL_VERSION, "index_schema": 1,
            "vault_root": "", "index_db": "", "state_db": "", "generation": 0}),
        )),
        "subscribe" => Some(ok(json!({"topics": []}))),
        "status" => Some(ok(
            json!({"generation": 0, "queue": {}, "config_errors": [],
            "services": [], "role": "hub"}),
        )),
        _ => None,
    }
}

/// A scripted peer on a socket of its own: one thread per connection, one [`Act`] per request.
pub(crate) struct Peer {
    pub(crate) socket: PathBuf,
    /// Every request received, as sent.
    pub(crate) seen: Arc<Mutex<Vec<Value>>>,
    stop: Arc<AtomicBool>,
    _dir: tempfile::TempDir,
}

impl Peer {
    pub(crate) fn start(act: impl Fn(&Value) -> Act + Send + Sync + 'static) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("p.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let (seen, stop) = (Arc::default(), Arc::new(AtomicBool::new(false)));
        let (act, log, ends) = (Arc::new(act), Arc::clone(&seen), Arc::clone(&stop));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                if ends.load(Ordering::SeqCst) {
                    return;
                }
                let (act, log) = (Arc::clone(&act), Arc::clone(&log));
                std::thread::spawn(move || serve(&stream.unwrap(), &*act, &log));
            }
        });
        Self {
            socket,
            seen,
            stop,
            _dir: dir,
        }
    }

    pub(crate) fn count(&self, method: &str) -> usize {
        let seen = self.seen.lock().unwrap();
        seen.iter().filter(|r| r["method"] == method).count()
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = StdStream::connect(&self.socket);
    }
}

fn serve(stream: &StdStream, act: &dyn Fn(&Value) -> Act, seen: &Mutex<Vec<Value>>) {
    let mut wr = stream;
    for line in StdReader::new(stream).lines() {
        let Ok(line) = line else { return };
        let req: Value = serde_json::from_str(&line).unwrap();
        seen.lock().unwrap().push(req.clone());
        let written = match act(&req) {
            Act::Answer(mut v) => {
                v["jsonrpc"] = json!("2.0");
                v["id"] = req["id"].clone();
                wr.write_all(format!("{v}\n").as_bytes())
            }
            Act::Raw(b) => wr.write_all(&b),
            Act::RawClose(b) => {
                let _ = wr.write_all(&b);
                return;
            }
            Act::Silent => Ok(()),
            Act::Endless => {
                let block = [b'x'; 64 * 1024];
                while wr.write_all(&block).is_ok() {}
                return;
            }
        };
        if written.is_err() {
            return;
        }
    }
}

const SHORT: Duration = Duration::from_millis(200);
/// Not reached: the test expects an answer or an error well before.
const LONG: Duration = Duration::from_secs(30);

/// One `views_list` to `peer`, which must end without waiting much longer than `bound`.
async fn ask(socket: &Path, bound: Duration) -> Result<cv_protocol::ViewsListResult> {
    let start = Instant::now();
    let r = call::<methods::ViewsList>(socket, (), bound).await;
    assert!(start.elapsed() < bound + Duration::from_secs(5));
    r
}

fn unreachable(r: Result<cv_protocol::ViewsListResult>) -> (String, bool, bool) {
    match r {
        Err(HubError::Unreachable {
            reason,
            timed_out,
            sent,
        }) => (reason, timed_out, sent),
        other => panic!("expected unreachable, got {other:?}"),
    }
}

/// After `hello`, the request gets `act`.
fn then(act: impl Fn() -> Act + Send + Sync + 'static) -> Peer {
    Peer::start(move |r| greets(r["method"].as_str().unwrap()).unwrap_or_else(&act))
}

#[tokio::test]
async fn a_peer_that_does_not_answer_ends_at_the_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let (reason, timed_out, sent) = unreachable(ask(&dir.path().join("none"), LONG).await);
    assert!(reason.starts_with("connecting: "), "{reason}");
    assert!(!timed_out && !sent);

    let late = ("no answer within 0.2 s".to_owned(), true, true);
    let silent = Peer::start(|_| Act::Silent);
    assert_eq!(unreachable(ask(&silent.socket, SHORT).await), late);
    let hello_only = then(|| Act::Silent);
    assert_eq!(unreachable(ask(&hello_only.socket, SHORT).await), late);

    // Bound but never accepted, and more to send than the socket buffers hold.
    let path = dir.path().join("deaf");
    let _deaf = UnixListener::bind(&path).unwrap();
    let query = "x".repeat(8 * 1024 * 1024);
    let params = cv_protocol::SearchParams { query, limit: 1 };
    let r = call::<methods::Search>(&path, params, SHORT).await;
    assert_eq!(r.unwrap_err(), no_answer(SHORT, true));

    // Lines that keep coming are not an answer.
    let chatty = then(|| {
        let line = b"{\"jsonrpc\":\"2.0\",\"method\":\"from_the_future\",\"params\":{}}\n";
        Act::Raw(line.repeat(100))
    });
    assert_eq!(unreachable(ask(&chatty.socket, SHORT).await), late);
}

#[tokio::test]
async fn a_broken_answer_ends_at_once() {
    let endless = then(|| Act::Endless);
    let (reason, timed_out, _) = unreachable(ask(&endless.socket, LONG).await);
    assert_eq!(reason, format!("an answer is longer than {MAX_LINE} bytes"));
    assert!(!timed_out);

    let cut = then(|| Act::RawClose(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"resu".to_vec()));
    let closed = ("the connection was closed".to_owned(), false, true);
    assert_eq!(unreachable(ask(&cut.socket, LONG).await), closed);

    for bad in [
        "nonsense\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2}\n",
        "{\"jsonrpc\":\"1.0\",\"id\":2,\"result\":{\"view_ids\":[]}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"other\":1}}\n",
    ] {
        let peer = then(move || Act::Raw(bad.into()));
        let malformed = ("malformed answer".to_owned(), false, true);
        assert_eq!(
            unreachable(ask(&peer.socket, LONG).await),
            malformed,
            "{bad}"
        );
    }
}

#[tokio::test]
async fn an_error_answer_says_another_version_or_passes_through() {
    for code in [
        error_codes::VERSION_MISMATCH,
        error_codes::METHOD_NOT_FOUND,
        error_codes::HANDSHAKE_REQUIRED,
    ] {
        let peer = then(move || fails(code));
        let e = ask(&peer.socket, LONG).await.unwrap_err();
        assert!(matches!(e, HubError::Incompatible { .. }), "{code}: {e:?}");
    }
    // The handshake itself refused.
    let other = Peer::start(|_| fails(error_codes::VERSION_MISMATCH));
    let e = ask(&other.socket, LONG).await.unwrap_err();
    assert_eq!(e.reason(), "it speaks another protocol version");

    let peer = then(|| fails(error_codes::INVALID_PARAMS));
    match ask(&peer.socket, LONG).await.unwrap_err() {
        HubError::Rpc(e) => assert_eq!((e.code, &*e.message), (error_codes::INVALID_PARAMS, "m")),
        other => panic!("{other:?}"),
    }
    let peer = then(|| ok(json!({"view_ids": ["a"]})));
    assert_eq!(ask(&peer.socket, LONG).await.unwrap().view_ids, ["a"]);
}

/// The link drops [`Conn::next`] in its `select!` in the middle of a line: nothing is lost.
#[tokio::test]
async fn a_dropped_read_loses_no_bytes_and_a_line_is_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let mut conn = Conn::open(&path).await.unwrap();
    let (mut far, _) = listener.accept().await.unwrap();
    far.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":")
        .await
        .unwrap();
    let cut = tokio::time::timeout(Duration::from_millis(50), conn.next()).await;
    assert!(cut.is_err());
    far.write_all(b"4,\"result\":1}\n{\"jsonrpc\"")
        .await
        .unwrap();
    assert!(matches!(conn.next().await, Ok(Incoming::Reply(4, Ok(v))) if v == 1));
    far.write_all(b":\"2.0\",\"id\":5,\"result\":2}\n")
        .await
        .unwrap();
    assert!(matches!(conn.next().await, Ok(Incoming::Reply(5, Ok(v))) if v == 2));

    conn.max_line = 1000;
    far.write_all(&[b'y'; 1001]).await.unwrap();
    let e = conn.next().await.unwrap_err();
    assert_eq!(e.reason(), "an answer is longer than 1000 bytes");
}
