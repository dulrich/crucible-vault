//! What `cv vault apply` needs of the vault (plan `multi-host-replica` WP-2): moving many paths to
//! the state of a commit without the rewrites a user's edit gets.
//!
//! - Entry operations ([`entry`], [`install`], [`put_link`], [`move_entry`], [`remove`]): on one
//!   directory entry below a folder, never through a symlink. They know nothing of notes, so they
//!   serve dot paths and paths outside the vault too.
//! - [`VaultWriter`] methods (`applied_*`): the index row, the note id and the watcher's view of a
//!   path the caller has just moved, written or removed. They report nothing; the caller sends the
//!   events ([`VaultWriter::send_events`]) once the whole apply is done.
//!
//! Errors and log lines of this module name no path.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs::Metadata;
use std::io::{Error, ErrorKind, Result, Write as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::SystemTime;

use crate::hash::ContentHash;
use crate::note_id::{IdResult, NoteId};
use crate::path::{TMP_PREFIX, is_ignored, validate_rel_path};
use crate::watcher::{Resync, VaultEvent};
use crate::writer::VaultWriter;

/// Identifies one state of a regular file, as far as `stat` can tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
    mode: u32,
}

impl Stamp {
    fn of(md: &Metadata) -> Self {
        Self {
            dev: md.dev(),
            ino: md.ino(),
            size: md.len(),
            mtime: (md.mtime(), md.mtime_nsec()),
            ctime: (md.ctime(), md.ctime_nsec()),
            mode: md.mode(),
        }
    }

    /// Whether git would record the file as executable.
    #[must_use]
    pub fn executable(&self) -> bool {
        self.mode & 0o100 != 0
    }

    /// Whether this is the same file with, as far as `stat` can tell, the same content. A move
    /// changes neither.
    #[must_use]
    pub fn same_content(&self, other: &Self) -> bool {
        (self.dev, self.ino, self.size, self.mtime)
            == (other.dev, other.ino, other.size, other.mtime)
    }
}

/// What is at a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    /// Nothing; a folder above it may be missing too.
    Absent,
    /// Something that is not a real folder is above it, at this path.
    Blocked(PathBuf),
    Dir,
    File(Stamp),
    /// A symlink with this text.
    Link(Vec<u8>),
    /// A socket, pipe or device.
    Other,
}

fn lstat(p: &Path) -> Result<Option<Metadata>> {
    match p.symlink_metadata() {
        Ok(md) => Ok(Some(md)),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Ok(None),
        Err(e) => Err(e),
    }
}

/// The folders above `rel`, the outermost first.
fn folders(rel: &Path) -> Vec<&Path> {
    let mut v: Vec<&Path> = rel
        .ancestors()
        .skip(1)
        .filter(|p| !p.as_os_str().is_empty())
        .collect();
    v.reverse();
    v
}

/// What is at `top/rel`, without following a link at or above it (`top` itself is trusted).
pub fn entry(top: &Path, rel: &Path) -> Result<Entry> {
    for dir in folders(rel) {
        match lstat(&top.join(dir))? {
            None => return Ok(Entry::Absent),
            Some(md) if md.is_dir() => {}
            Some(_) => return Ok(Entry::Blocked(dir.to_path_buf())),
        }
    }
    let full = top.join(rel);
    let Some(md) = lstat(&full)? else {
        return Ok(Entry::Absent);
    };
    let kind = md.file_type();
    Ok(if kind.is_symlink() {
        Entry::Link(std::fs::read_link(&full)?.into_os_string().into_vec())
    } else if kind.is_dir() {
        Entry::Dir
    } else if kind.is_file() {
        Entry::File(Stamp::of(&md))
    } else {
        Entry::Other
    })
}

/// Creates the folders above `rel`; an error if anything but a real folder is in the way.
fn make_folders(top: &Path, rel: &Path) -> Result<()> {
    for dir in folders(rel) {
        let full = top.join(dir);
        match std::fs::create_dir(&full) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                if !lstat(&full)?.is_some_and(|m| m.is_dir()) {
                    return Err(Error::new(
                        ErrorKind::NotADirectory,
                        "a link or file is where a folder should be",
                    ));
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Puts the file `staged` at `rel`, where the caller last saw `was`: over a file or link, or, when
/// there was nothing, only if there is still nothing ([`ErrorKind::AlreadyExists`]). `staged` is
/// gone afterwards. A replaced file hands on its permissions, except that `executable` decides the
/// executable bits. Returns the metadata of the file as it was installed.
pub fn install(
    top: &Path,
    rel: &Path,
    staged: &Path,
    was: &Entry,
    executable: bool,
) -> Result<Metadata> {
    if let Entry::File(old) = was {
        let mode = old.mode & 0o7777;
        let mode = match (old.executable(), executable) {
            (false, true) => mode | ((mode & 0o444) >> 2),
            (true, false) => mode & !0o111,
            _ => mode,
        };
        std::fs::set_permissions(staged, std::fs::Permissions::from_mode(mode))?;
    }
    make_folders(top, rel)?;
    let full = top.join(rel);
    // Neither a rename nor a link changes size and modification time.
    let md = staged.symlink_metadata()?;
    let new = *was == Entry::Absent;
    let put = if new {
        std::fs::hard_link(staged, &full).and_then(|()| std::fs::remove_file(staged))
    } else {
        std::fs::rename(staged, &full)
    };
    match put {
        Ok(()) => Ok(md),
        Err(e) if e.kind() == ErrorKind::CrossesDevices => across(staged, &full, new),
        Err(e) => Err(e),
    }
}

/// [`install`] from another filesystem: through a temporary file beside the destination.
fn across(staged: &Path, full: &Path, new: bool) -> Result<Metadata> {
    let dir = full.parent().unwrap_or(Path::new("/"));
    let mut tmp = tempfile::Builder::new()
        .prefix(TMP_PREFIX)
        .tempfile_in(dir)?;
    std::io::copy(&mut std::fs::File::open(staged)?, tmp.as_file_mut())?;
    tmp.as_file()
        .set_permissions(staged.metadata()?.permissions())?;
    tmp.as_file().sync_all()?;
    let md = tmp.as_file().metadata()?;
    if new {
        tmp.persist_noclobber(full).map_err(|e| e.error)?;
    } else {
        tmp.persist(full).map_err(|e| e.error)?;
    }
    std::fs::remove_file(staged)?;
    Ok(md)
}

/// Puts a symlink with exactly `text` at `rel`, under the same rule as [`install`].
pub fn put_link(top: &Path, rel: &Path, text: &[u8], was: &Entry) -> Result<()> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    make_folders(top, rel)?;
    let full = top.join(rel);
    let text = OsStr::from_bytes(text);
    if *was == Entry::Absent {
        return std::os::unix::fs::symlink(text, &full);
    }
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let tmp = full.with_file_name(format!("{TMP_PREFIX}link-{}-{n}", std::process::id()));
    std::os::unix::fs::symlink(text, &tmp)?;
    std::fs::rename(&tmp, &full).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// Writes a new file (its folder exists or is created) and syncs it; never over anything.
pub fn put_new(top: &Path, rel: &Path, bytes: &[u8]) -> Result<Metadata> {
    make_folders(top, rel)?;
    let full = top.join(rel);
    let dir = full.parent().unwrap_or(top);
    let mut tmp = tempfile::Builder::new()
        .prefix(TMP_PREFIX)
        .permissions(std::fs::Permissions::from_mode(0o666))
        .tempfile_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    let md = tmp.as_file().metadata()?;
    tmp.persist_noclobber(&full).map_err(|e| e.error)?;
    Ok(md)
}

/// Moves the file or link itself, unchanged, to a path where nothing is. Interrupted, it can leave
/// both names on one file.
pub fn move_entry(top: &Path, from: &Path, to: &Path) -> Result<()> {
    make_folders(top, to)?;
    std::fs::hard_link(top.join(from), top.join(to))?;
    std::fs::remove_file(top.join(from))
}

/// Removes the file or link at `rel`.
pub fn remove(top: &Path, rel: &Path) -> Result<()> {
    std::fs::remove_file(top.join(rel))
}

/// Everything but folders below the folder `rel`, relative to `top`; links are not followed.
pub fn files_under(top: &Path, rel: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for e in walkdir::WalkDir::new(top.join(rel)).follow_links(false) {
        let e = e?;
        if !e.file_type().is_dir()
            && let Ok(p) = e.path().strip_prefix(top)
        {
            out.push(p.to_path_buf());
        }
    }
    Ok(out)
}

/// Removes the folder `rel` with its empty subfolders; an error if a file is left in it.
pub fn remove_empty_tree(top: &Path, rel: &Path) -> Result<()> {
    for e in walkdir::WalkDir::new(top.join(rel)).contents_first(true) {
        std::fs::remove_dir(e?.path())?;
    }
    Ok(())
}

/// Removes the folders above `rel` that are empty, up to but not including `floor` (relative to
/// `top`). What cannot be removed stays.
pub fn prune_folders(top: &Path, floor: &Path, rel: &Path) {
    for dir in rel.ancestors().skip(1) {
        if dir.as_os_str().is_empty() || dir == floor {
            return;
        }
        let real = matches!(entry(top, dir), Ok(Entry::Dir));
        if real && std::fs::remove_dir(top.join(dir)).is_err() {
            return;
        }
    }
}

/// Syncs the folders that hold `paths`, or the nearest ones that still exist.
pub fn sync_folders<'p>(top: &Path, paths: impl Iterator<Item = &'p Path>) -> Result<()> {
    let mut done: BTreeSet<&Path> = BTreeSet::new();
    for path in paths {
        for dir in path.ancestors().skip(1) {
            if done.contains(dir) {
                break;
            }
            match std::fs::File::open(top.join(dir)) {
                Ok(f) => {
                    f.sync_all()?;
                    done.insert(dir);
                    break;
                }
                Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(())
}

/// Whether the note rules cover `path` (relative to the vault): only then does it get an index
/// row, an id and events from an apply. Dot paths and names that are not UTF-8 are not covered.
#[must_use]
pub fn note_path(path: &[u8]) -> Option<&str> {
    let p = std::str::from_utf8(path).ok()?;
    let plain = validate_rel_path(p).is_ok() && !p.split('/').any(|s| s.starts_with('.'));
    plain.then_some(p)
}

/// A path as an apply left it, for the watcher: it takes these over as seen, so the raw events of
/// the apply find nothing new however late they are examined.
#[derive(Debug)]
pub(crate) enum Left {
    File {
        path: String,
        size: u64,
        mtime: Option<SystemTime>,
        hash: ContentHash,
    },
    Gone(String),
    LinkMoved {
        from: String,
        to: String,
    },
}

impl VaultWriter {
    fn left(&mut self, left: Left) {
        match &left {
            Left::File { path, .. } | Left::Gone(path) => self.echoes.forget(path),
            Left::LinkMoved { from, to } => {
                self.echoes.forget(from);
                self.echoes.forget(to);
            }
        }
        if self.watched() {
            self.left.push(left);
        }
    }

    /// An index update that failed is made up for by [`Self::applied_all`]; a path the index never
    /// takes is no failure.
    fn indexed<T>(&mut self, r: cv_index::Result<T>) {
        if r.is_err_and(|e| !matches!(e, cv_index::Error::InvalidPath(_))) {
            self.index_behind = true;
        }
    }

    /// The live id of the file at `path`; none is minted.
    pub fn live_id(&mut self, path: &str) -> IdResult<Option<NoteId>> {
        self.ids.live(path)
    }

    /// Retires the live id at `path`, if there is one.
    pub fn retire_live_id(&mut self, path: &str) -> IdResult<Option<NoteId>> {
        match self.ids.live(path)? {
            Some(_) => self.ids.retired(path, None).map(Some),
            None => Ok(None),
        }
    }

    /// Moves the id at `from` to `to`, unless that has happened already or the ownership map
    /// declines `to`.
    pub fn move_live_id(&mut self, from: &str, to: &str) -> IdResult<()> {
        if self.index.admit(to).is_ok()
            && self.ids.live(from)?.is_some()
            && self.ids.live(to)?.is_none()
        {
            self.ids.moved(from, to)?;
        }
        Ok(())
    }

    /// The file or link at `from` is now at `to`: moves its id and its index row. For a file,
    /// [`Self::applied_file`] on `to` has to follow.
    pub fn applied_move(&mut self, from: &str, to: &str, link: bool) -> IdResult<()> {
        self.move_live_id(from, to)?;
        match self.index.rename_file(from, to) {
            Ok(_) | Err(cv_index::Error::NotFound(_)) => {}
            Err(_) => {
                let r = self.index.remove_file(from);
                self.indexed(r);
            }
        }
        self.left(if link {
            Left::LinkMoved {
                from: from.to_owned(),
                to: to.to_owned(),
            }
        } else {
            Left::Gone(from.to_owned())
        });
        Ok(())
    }

    /// `path` is a regular file with content `bytes`, and `md` was read before `bytes`.
    pub fn applied_file(&mut self, path: &str, bytes: &[u8], md: &Metadata) -> ContentHash {
        let hash = ContentHash::of(bytes);
        let (m, c) = cv_index::file_times(md);
        // Every folder above it is a real one, so its canonical location is its own path.
        let full = self.fs.root().join(path);
        let r = self.index.upsert_file(path, bytes, m, c, &full);
        self.indexed(r);
        self.left(Left::File {
            path: path.to_owned(),
            size: md.len(),
            mtime: md.modified().ok(),
            hash: hash.clone(),
        });
        hash
    }

    /// The file at `path` is gone; its id is the caller's to retire.
    pub fn applied_removal(&mut self, path: &str) {
        let r = self.index.remove_file(path);
        self.indexed(r);
        self.left(Left::Gone(path.to_owned()));
    }

    /// Ends the file part of an apply. `rediscover`: links or ignore rules changed, or no watcher
    /// has started yet, so folder-link ownership is read again and the index brought in line with
    /// the disk. A running watcher is asked to follow; one that starts later is seeded from this
    /// walk.
    pub fn applied_all(&mut self, rediscover: bool) -> crate::Result<()> {
        if !rediscover && !self.index_behind {
            return Ok(());
        }
        let root = self.fs.root().to_path_buf();
        let mut disc = cv_index::discover_listing(&root, &is_ignored)?;
        let files = std::mem::take(&mut disc.files);
        self.index.reconcile_with(&files, disc)?;
        self.index_behind = false;
        if self.watched() {
            self.request_watch_resync(Resync::Refresh);
        } else {
            self.walked = Some(files);
        }
        Ok(())
    }

    /// Sends events the writer did not author by a mutation of its own, in order. Without a
    /// watcher nobody receives them.
    pub fn send_events(&self, events: Vec<VaultEvent>) {
        let Some(tx) = &self.events else { return };
        for ev in events {
            if tx.send(ev).is_err() {
                tracing::debug!("vault event dropped: no subscriber");
                return;
            }
        }
    }

    /// Whether a watcher runs beside this writer.
    #[must_use]
    pub fn watched(&self) -> bool {
        self.events.is_some()
    }
}

/// The bytes of a path as an [`OsString`]-backed relative path.
#[must_use]
pub fn rel_path_of(bytes: &[u8]) -> PathBuf {
    PathBuf::from(OsString::from_vec(bytes.to_vec()))
}
