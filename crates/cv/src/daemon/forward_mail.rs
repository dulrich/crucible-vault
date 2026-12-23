//! A replica's mail, handed to its hub (plan replica-mail-forwarding).
//!
//! **Hub** ([`Shared::deliver_mail`]): the message is stored as `<maildir>/<md5 of its bytes>.eml`
//! by a durable rename, and `track_mail` keeps that name when it moves it to `processed/`. So the
//! name is the receipt: bytes found under it in either folder are not stored again, and a message
//! sent again after a lost answer makes no second note.
//!
//! **Replica** ([`Shared::forward_mail_while_up`]): while the link is up, a pass over its own mail
//! folder sends each file that the previous pass saw unchanged and moves it on once the hub has
//! it. No message is deleted on either host.
//!
//! Logs and error texts carry counts and reasons only: no path, file name, sender or subject.

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use cv_ingest::mail;
use cv_protocol::{DeliverMailParams, DeliverMailResult, methods};
use tokio::time::Instant;

use super::*;
use crate::hub_client::HubError;
use crate::steps::mail::{Where, move_file, scan};

/// The largest message taken, decoded.
pub(super) const MAX_MAIL_BYTES: usize = 25 * 1024 * 1024;

/// Held from the look for a receipt to the end of the write, so that equal requests store once.
static STORING: Mutex<()> = Mutex::new(());

fn invalid(m: &str) -> RpcError {
    rpc_err(error_codes::INVALID_PARAMS, m)
}

fn too_large() -> RpcError {
    invalid("the message is larger than 25 MiB")
}

/// The name a message is written under before the rename: a leading dot and no `.eml`
/// extension, so that neither `scan` nor the mail watch takes it.
fn temp_name(name: &str) -> String {
    format!(".{name}.part")
}

#[derive(Debug, PartialEq, Eq)]
enum Stored {
    New,
    Known,
    /// The name holds other bytes.
    Taken,
}

/// Writes `bytes` as `name` into `root` unless the receipt is there, and returns only once the
/// folders that may hold it are synced.
fn store(root: &Path, name: &str, bytes: &[u8]) -> io::Result<Stored> {
    let _one = lock(&STORING);
    let processed = root.join("processed");
    let mut found = Stored::New;
    // The folder first: `track_mail` moves from it to `processed/`, so a file on its way is seen.
    for dir in [root, processed.as_path()] {
        match std::fs::read(dir.join(name)) {
            Ok(held) if held == bytes => found = Stored::Known,
            Ok(_) => return Ok(Stored::Taken),
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        }
        break;
    }
    if found == Stored::New {
        let tmp = root.join(temp_name(name));
        let written = File::create(&tmp)
            .and_then(|mut f| {
                f.write_all(bytes)?;
                f.sync_all()
            })
            .and_then(|()| std::fs::rename(&tmp, root.join(name)));
        if let Err(e) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
    }
    File::open(root)?.sync_all()?;
    match File::open(&processed) {
        Ok(dir) => dir.sync_all()?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    Ok(found)
}

/// Checks a delivered message and stores it in `root`.
fn accept(root: &Path, data_base64: &str) -> Result<DeliverMailResult, RpcError> {
    // Reject before decoding: base64 is 4/3 of the decoded size.
    if data_base64.len() / 4 * 3 > MAX_MAIL_BYTES + 3 {
        return Err(too_large());
    }
    let bytes = STANDARD
        .decode(data_base64.as_bytes())
        .map_err(|_| invalid("bad base64"))?;
    if bytes.len() > MAX_MAIL_BYTES {
        return Err(too_large());
    }
    if !mail::is_complete(&bytes) {
        return Err(invalid("the message is incomplete"));
    }
    if mail::parse_eml(&bytes).is_none() {
        return Err(invalid("not a message"));
    }
    let name = format!("{}.eml", crate::steps::util::md5_hex(&bytes));
    match store(root, &name, &bytes) {
        Ok(Stored::New) => Ok(DeliverMailResult { stored: true }),
        Ok(Stored::Known) => Ok(DeliverMailResult { stored: false }),
        Ok(Stored::Taken) => Err(invalid("the message's name holds other bytes")),
        Err(e) => {
            tracing::warn!(reason = %e.kind(), "a replica's mail was not stored");
            Err(unavailable("the mail folder cannot be written"))
        }
    }
}

/// What makes a file the same one at two looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Version {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: (i64, i64),
}

impl Version {
    fn of(m: &std::fs::Metadata) -> Self {
        Self {
            dev: m.dev(),
            ino: m.ino(),
            len: m.len(),
            mtime: (m.mtime(), m.mtime_nsec()),
        }
    }

    /// The version of the regular file at `path`; a symbolic link is none.
    fn at(path: &Path) -> Option<Self> {
        let m = std::fs::symlink_metadata(path).ok()?;
        m.is_file().then(|| Self::of(&m))
    }
}

/// One file as the passes know it.
#[derive(Debug)]
struct Seen {
    version: Version,
    /// The first look at this version.
    since: Instant,
    /// Not to be sent before this.
    again: Option<Instant>,
    /// The log has a line saying why it is not sent.
    logged: bool,
}

/// What the passes of a replica know. It is kept outside the link, so that a new connection
/// forgets neither a failed move nor a retry time.
#[derive(Debug, Default)]
pub(super) struct Memory {
    files: HashMap<PathBuf, Seen>,
    /// Sent, but the move failed: not to be sent again until the daemon restarts.
    stuck: HashSet<(PathBuf, Version)>,
}

impl Memory {
    /// Takes a look at a file; whether it is to be sent now: an earlier look, at least `settle`
    /// ago, saw the same version, no retry time is ahead and no move of it failed.
    fn look(&mut self, path: &Path, version: Version, now: Instant, settle: Duration) -> bool {
        match self.files.get(path) {
            Some(s) if s.version == version => {
                now.duration_since(s.since) >= settle
                    && s.again.is_none_or(|at| now >= at)
                    && !self.stuck.contains(&(path.to_owned(), version))
            }
            _ => {
                let seen = Seen {
                    version,
                    since: now,
                    again: None,
                    logged: false,
                };
                self.files.insert(path.to_owned(), seen);
                false
            }
        }
    }

    fn put_off(&mut self, path: &Path, until: Instant) {
        if let Some(s) = self.files.get_mut(path) {
            s.again = Some(until);
        }
    }

    /// Logs `reason` once per version of the file.
    fn not_sent(&mut self, path: &Path, reason: &str) {
        if let Some(s) = self.files.get_mut(path)
            && !std::mem::replace(&mut s.logged, true)
        {
            tracing::warn!(reason, "mail not sent; the message stays");
        }
    }
}

/// A file to be sent.
struct Due {
    path: PathBuf,
    origin: Where,
    version: Version,
}

/// The files of `root` that are due.
fn due(root: &Path, memory: &Mutex<Memory>, settle: Duration) -> Vec<Due> {
    let found = scan(root);
    let now = Instant::now();
    let mut memory = lock(memory);
    memory
        .files
        .retain(|p, _| found.iter().any(|(q, _)| q == p));
    let mut out = Vec::new();
    for (path, origin) in found {
        let Some(version) = Version::at(&path) else {
            continue;
        };
        if memory.look(&path, version, now, settle) {
            out.push(Due {
                path,
                origin,
                version,
            });
        }
    }
    out
}

/// The bytes of the file at `path`, read from one open file that is `version` before and after;
/// `None` when it is another by now.
fn read_version(path: &Path, version: Version) -> io::Result<Option<Vec<u8>>> {
    let file = File::open(path)?;
    if Version::of(&file.metadata()?) != version {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    (&file)
        .take(version.len.saturating_add(1))
        .read_to_end(&mut bytes)?;
    Ok((Version::of(&file.metadata()?) == version).then_some(bytes))
}

/// The request for `d`, or why there is none (`Ok(None)`: it changed; a later pass sees it).
fn encode(d: &Due) -> Result<Option<String>, &'static str> {
    if d.version.len > MAX_MAIL_BYTES as u64 {
        return Err("larger than 25 MiB");
    }
    let Some(bytes) = read_version(&d.path, d.version).map_err(|_| "unreadable")? else {
        return Ok(None);
    };
    if !mail::is_complete(&bytes) {
        return Err("incomplete");
    }
    if mail::parse_eml(&bytes).is_none() {
        return Err("not a message");
    }
    Ok(Some(STANDARD.encode(&bytes)))
}

/// Moves a sent file on, unless another has taken its place.
fn retire(root: &Path, processed: &str, d: &Due, memory: &Mutex<Memory>) {
    if Version::at(&d.path) != Some(d.version) {
        return;
    }
    if let Err(e) = move_file(root, processed, &d.path, d.origin) {
        lock(memory).stuck.insert((d.path.clone(), d.version));
        tracing::warn!(reason = %e.kind(), "mail sent, but not moved; it is not sent again");
    }
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, HubError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| HubError::Rpc(rpc_err(error_codes::INTERNAL_ERROR, "a mail task failed")))
}

impl Shared {
    /// The mail folder and the `processed` name of the live `[mail]` config; `None` when off or
    /// unset.
    fn mail_folder(&self) -> Option<(PathBuf, String)> {
        let config = self.runner()?.config();
        let mail = &config.pipelines().mail;
        let dir = mail.maildir.trim();
        (mail.enabled && !dir.is_empty()).then(|| (PathBuf::from(dir), mail.processed.clone()))
    }

    /// `deliver_mail` on the hub.
    pub(super) async fn deliver_mail(
        &self,
        p: DeliverMailParams,
    ) -> Result<DeliverMailResult, RpcError> {
        let Some((root, _)) = self.mail_folder() else {
            return Err(unavailable("mail intake is off on the hub"));
        };
        let result = tokio::task::spawn_blocking(move || accept(&root, &p.data_base64))
            .await
            .map_err(internal)??;
        tracing::info!(stored = result.stored, "mail of a replica");
        Ok(result)
    }

    /// The messages in this host's mail folder; `None` when mail intake is off.
    pub(super) async fn mail_waiting(&self) -> Option<u64> {
        let (root, _) = self.mail_folder()?;
        tokio::task::spawn_blocking(move || scan(&root).len() as u64)
            .await
            .ok()
    }

    /// A pass, a pause, and again, for as long as the link (`epoch`) is up: the link task drops
    /// this when it goes down.
    pub(super) async fn forward_mail_while_up(&self, epoch: u64) -> Infallible {
        if let Ok(hub) = self.hub() {
            let every = hub.times.mail_every;
            loop {
                match self.mail_pass(epoch).await {
                    Ok(()) => tokio::time::sleep(every).await,
                    Err(HubError::Unreachable { reason, .. }) => {
                        self.hub_down(epoch, &reason);
                        break;
                    }
                    Err(e) => {
                        tracing::warn!(reason = %e.reason(), "mail waits: the hub does not take it");
                        break;
                    }
                }
            }
        }
        std::future::pending().await
    }

    /// Sends what is due. An error ends the passes on this link.
    async fn mail_pass(&self, epoch: u64) -> Result<(), HubError> {
        let Some((root, processed)) = self.mail_folder() else {
            return Ok(());
        };
        let hub = self.hub()?;
        let (times, memory) = (hub.times, Arc::clone(&hub.mail));
        let files = {
            let (root, memory) = (root.clone(), Arc::clone(&memory));
            blocking(move || due(&root, &memory, times.mail_every)).await?
        };
        let (mut sent, mut refused, mut late) = (0, 0, 0);
        for d in files {
            let (d, encoded) = blocking(move || {
                let encoded = encode(&d);
                (d, encoded)
            })
            .await?;
            let data_base64 = match encoded {
                Ok(Some(data)) => data,
                Ok(None) => continue,
                Err(reason) => {
                    lock(&memory).not_sent(&d.path, reason);
                    continue;
                }
            };
            let answer = self
                .call_on::<methods::DeliverMail>(
                    epoch,
                    DeliverMailParams { data_base64 },
                    times.mail,
                )
                .await;
            match answer {
                Ok(_) => {
                    sent += 1;
                    let (root, processed) = (root.clone(), processed.clone());
                    let memory = Arc::clone(&memory);
                    blocking(move || retire(&root, &processed, &d, &memory)).await?;
                }
                Err(e @ HubError::Rpc(_)) => {
                    refused += 1;
                    tracing::warn!(reason = %e.reason(), "mail refused; tried again later");
                    lock(&memory).put_off(&d.path, Instant::now() + times.mail_again);
                }
                Err(HubError::Unreachable {
                    timed_out: true, ..
                }) => {
                    late += 1;
                    lock(&memory).put_off(&d.path, Instant::now() + times.mail_again);
                }
                Err(e) => return Err(e),
            }
        }
        if sent + refused + late > 0 {
            tracing::info!(sent, refused, late, "mail passed to the hub");
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "forward_mail_tests.rs"]
mod tests;
