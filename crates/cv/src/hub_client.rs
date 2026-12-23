//! The replica's client of its hub's daemon over the forwarded socket (plan multi-host-replica
//! WP-7).
//!
//! Not [`cv_protocol::client::RpcClient`]: its connect and write have no deadline, and it refuses
//! a peer with another index schema, which does not matter here. Each [`call`] is a connection of
//! its own with one deadline over connect, hello, send and answer. [`Conn`] is also the link
//! task's standing connection (`daemon/hub.rs`).

use std::path::Path;
use std::time::Duration;

use cv_protocol::{
    HelloParams, JSONRPC_VERSION, Method, Notification, PROTOCOL_VERSION, Request, RpcError, RpcId,
    RpcNotification, RpcOutcome, RpcRequest, RpcResponse, error_codes,
};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

/// The longest line taken from the peer, so that a broken one cannot fill memory.
pub const MAX_LINE: usize = 32 * 1024 * 1024;

/// The deadlines and intervals of the link to the hub.
#[derive(Debug, Clone, Copy)]
pub struct HubTimes {
    /// One forwarded request: connect, hello, send and answer.
    pub call: Duration,
    /// One batch of removal verdicts, over the same steps.
    pub deliver: Duration,
    /// Bringing the link up: connect, hello, subscribe and the status answer.
    pub connect: Duration,
    /// Pause between a ping's answer and the next ping.
    pub ping_every: Duration,
    /// One ping.
    pub ping: Duration,
    /// Pause before the link is tried again.
    pub retry: Duration,
    /// One mail message, over the steps of a call.
    pub mail: Duration,
    /// Pause between two passes over the mail folder.
    pub mail_every: Duration,
    /// Pause before a message the hub did not take is sent again.
    pub mail_again: Duration,
}

impl Default for HubTimes {
    fn default() -> Self {
        Self {
            call: Duration::from_secs(3),
            deliver: Duration::from_secs(10),
            connect: Duration::from_secs(10),
            ping_every: Duration::from_secs(20),
            ping: Duration::from_secs(5),
            retry: Duration::from_secs(15),
            mail: Duration::from_secs(60),
            mail_every: Duration::from_secs(60),
            mail_again: Duration::from_secs(15 * 60),
        }
    }
}

/// Why a request to the hub has no result. A `reason` names no path and quotes nothing the peer
/// sent, since it reaches the log.
#[derive(Debug, Clone, PartialEq)]
pub enum HubError {
    /// No usable answer: I/O, deadline, closed connection, malformed or oversized answer.
    Unreachable {
        reason: String,
        /// The deadline passed.
        timed_out: bool,
        /// The request may have reached the hub.
        sent: bool,
    },
    /// The hub runs a version that does not speak this request.
    Incompatible { reason: String },
    /// The hub's own error answer.
    Rpc(RpcError),
}

impl HubError {
    pub(crate) fn unreachable(reason: impl Into<String>) -> Self {
        Self::Unreachable {
            reason: reason.into(),
            timed_out: false,
            sent: false,
        }
    }

    fn io(what: &str, e: &std::io::Error) -> Self {
        Self::unreachable(format!("{what}: {}", e.kind()))
    }

    fn malformed() -> Self {
        Self::unreachable("malformed answer")
    }

    /// The error answer `e`, by its code.
    fn answered(e: RpcError) -> Self {
        let reason = match e.code {
            error_codes::VERSION_MISMATCH => "it speaks another protocol version",
            error_codes::METHOD_NOT_FOUND => {
                "it runs another version, which does not know the request"
            }
            error_codes::HANDSHAKE_REQUIRED => "it does not accept the handshake",
            _ => return Self::Rpc(e),
        };
        Self::Incompatible {
            reason: reason.to_owned(),
        }
    }

    /// The text for a log or a status line.
    pub(crate) fn reason(&self) -> String {
        match self {
            Self::Unreachable { reason, .. } | Self::Incompatible { reason } => reason.clone(),
            Self::Rpc(e) => format!("it answered with error {}", e.code),
        }
    }
}

type Result<T> = std::result::Result<T, HubError>;

/// The error of a step that did not end within `bound`.
pub(crate) fn no_answer(bound: Duration, sent: bool) -> HubError {
    HubError::Unreachable {
        reason: format!("no answer within {} s", bound.as_secs_f64()),
        timed_out: true,
        sent,
    }
}

/// One line from the hub.
#[derive(Debug)]
pub(crate) enum Incoming {
    Reply(u64, std::result::Result<Value, RpcError>),
    Event(Notification),
    /// A notification this version does not know.
    Other,
}

/// A connection to the hub. It has no deadline of its own: the caller puts one around it.
pub(crate) struct Conn {
    wr: OwnedWriteHalf,
    rd: BufReader<OwnedReadHalf>,
    /// The line being read; kept here so that a dropped [`Conn::next`] loses nothing.
    line: Vec<u8>,
    max_line: usize,
    last_id: u64,
}

impl Conn {
    pub(crate) async fn open(socket: &Path) -> Result<Self> {
        let stream = UnixStream::connect(socket)
            .await
            .map_err(|e| HubError::io("connecting", &e))?;
        let (rd, wr) = stream.into_split();
        Ok(Self {
            wr,
            rd: BufReader::new(rd),
            line: Vec::new(),
            max_line: MAX_LINE,
            last_id: 0,
        })
    }

    /// Sends `requests` in one write; returns the id of the first (the others follow it).
    pub(crate) async fn send(&mut self, requests: Vec<Request>) -> Result<u64> {
        let first = self.last_id + 1;
        let mut buf = Vec::new();
        for r in requests {
            self.last_id += 1;
            serde_json::to_writer(&mut buf, &RpcRequest::new(RpcId::Num(self.last_id), r))
                .map_err(|_| HubError::unreachable("the request cannot be encoded"))?;
            buf.push(b'\n');
        }
        self.wr
            .write_all(&buf)
            .await
            .map_err(|e| HubError::io("sending", &e))?;
        Ok(first)
    }

    /// The next line. Cancel-safe.
    pub(crate) async fn next(&mut self) -> Result<Incoming> {
        loop {
            let chunk = self
                .rd
                .fill_buf()
                .await
                .map_err(|e| HubError::io("reading", &e))?;
            if chunk.is_empty() {
                return Err(HubError::unreachable("the connection was closed"));
            }
            let end = chunk.iter().position(|b| *b == b'\n');
            let take = end.unwrap_or(chunk.len());
            if self.line.len() + take > self.max_line {
                return Err(HubError::unreachable(format!(
                    "an answer is longer than {} bytes",
                    self.max_line
                )));
            }
            self.line.extend_from_slice(&chunk[..take]);
            self.rd.consume(take + usize::from(end.is_some()));
            if end.is_some() {
                return parse(&std::mem::take(&mut self.line));
            }
        }
    }

    /// The answer to request `id`; whatever else arrives before it is dropped.
    pub(crate) async fn answer<T: DeserializeOwned>(&mut self, id: u64) -> Result<T> {
        loop {
            if let Incoming::Reply(got, outcome) = self.next().await?
                && got == id
            {
                let v = outcome.map_err(HubError::answered)?;
                return serde_json::from_value(v).map_err(|_| HubError::malformed());
            }
        }
    }
}

fn parse(line: &[u8]) -> Result<Incoming> {
    let v: Value = serde_json::from_slice(line).map_err(|_| HubError::malformed())?;
    if v.get("method").is_some() {
        return Ok(serde_json::from_value::<RpcNotification>(v)
            .map_or(Incoming::Other, |n| Incoming::Event(n.event)));
    }
    let r: RpcResponse = serde_json::from_value(v).map_err(|_| HubError::malformed())?;
    let RpcId::Num(id) = r.id else {
        return Err(HubError::malformed());
    };
    if r.jsonrpc != JSONRPC_VERSION {
        return Err(HubError::malformed());
    }
    Ok(Incoming::Reply(
        id,
        match r.outcome {
            RpcOutcome::Result(v) => Ok(v),
            RpcOutcome::Error(e) => Err(e),
        },
    ))
}

pub(crate) fn hello() -> Request {
    Request::Hello(HelloParams {
        protocol_version: PROTOCOL_VERSION,
        client: "cv-replica".into(),
    })
}

/// One request on a connection of its own, done within `bound`.
pub(crate) async fn call<M: Method>(
    socket: &Path,
    params: M::Params,
    bound: Duration,
) -> Result<M::Result> {
    let mut sent = false;
    let exchange = async {
        let mut conn = Conn::open(socket).await?;
        sent = true;
        let id = conn.send(vec![hello(), M::request(params)]).await?;
        conn.answer::<cv_protocol::HelloResult>(id).await?;
        conn.answer::<M::Result>(id + 1).await
    };
    match tokio::time::timeout(bound, exchange).await {
        Ok(Err(HubError::Unreachable { reason, .. })) => Err(HubError::Unreachable {
            reason,
            timed_out: false,
            sent,
        }),
        Ok(r) => r,
        Err(_) => Err(no_answer(bound, sent)),
    }
}

#[cfg(test)]
#[path = "hub_client_tests.rs"]
pub(crate) mod tests;
