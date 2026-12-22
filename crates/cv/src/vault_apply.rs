//! `cv vault apply <commit>` (plan `multi-host-replica` WP-2): moves the live vault from `HEAD` to
//! a commit that descends from it, as one transaction a killed process can finish later.
//!
//! - [`prepare`]: off the writer thread. Resolves the commit and writes the new contents to a
//!   staging directory inside the git directory. Nothing visible changes.
//! - [`apply`]: on the writer. Writes the marker, takes git's index lock, checks everything once
//!   more, records that it starts, and rolls forward.
//! - [`recover`]: on the writer, before the daemon does anything else with the vault. Finishes an
//!   apply that was interrupted.
//!
//! On disk, all in the git directory: the marker [`MARKER`] names the two commits and the staging
//! directory; `index.lock` is a hard link to it, so it is ours exactly when both are one file. The
//! staging directory gets an empty file `started` before the first visible change and `finished`
//! after the last. A marker whose staging directory has no `started` stands for nothing done.
//!
//! [`Run::roll_forward`] is the only code that changes the vault, for a normal run and a recovery
//! alike. It can be repeated from any point: what is new already stays, what is old moves on, and
//! what is neither was edited meanwhile and is kept as a conflict copy first.
//!
//! Errors and log lines name no path.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::fs::File;
use std::io::{self, ErrorKind, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::{DateTime, FixedOffset};
pub use cv_protocol::{VaultApplyLater as Later, VaultApplyRefused as Refused};
use cv_vault::apply::{self as disk, Entry, note_path, rel_path_of};
use cv_vault::{ContentHash, EventKind, IdResult, NoteId, Origin, VaultEvent, VaultWriter};
use serde::{Deserialize, Serialize};

use crate::vault_git::{
    Change, Git, MergeContext, Move, RepoPath, TreeEntry, VaultGitError, changes, is_note, name,
    parent, parents, records, unexpected,
};

/// The marker of an unfinished apply, in the git directory. While it exists nothing else may
/// commit in the repository.
pub const MARKER: &str = "cv-vault-apply";
/// Held (`flock`) from [`prepare`] to the end of [`apply`], so one apply at a time is under way.
const TURN: &str = "cv-vault-apply.lock";
/// Start of a staging directory's name.
const STAGING: &str = "cv-vault-apply-new-";
/// In the staging directory: a visible change may have been made.
const STARTED: &str = "started";
/// In the staging directory: every visible change has been made and reported.
const FINISHED: &str = "finished";
/// In the staging directory: the paths of conflict copies, `copy.0` and so on.
const COPY: &str = "copy.";
const BRANCH: &str = "refs/heads/master";
const FORMAT: u32 = 1;
/// Blob contents held in memory at once; a larger blob is read alone.
const BATCH: usize = 16 << 20;
/// What the git directory holds during a merge, cherry-pick, revert or rebase.
const OPERATIONS: [&str; 6] = [
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "rebase-merge",
    "rebase-apply",
    "sequencer",
];

/// Why an apply or a recovery stopped. No variant carries a path or git's own output.
///
/// After [`Self::Later`] and [`Self::Refused`] the vault is as it was. After [`Self::Fatal`] the
/// marker tells: if it is there, the apply is unfinished and the next one or [`recover`] goes on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyError {
    Later(Later),
    Refused(Refused),
    Fatal(String),
}

impl fmt::Display for ApplyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Later(why) => why.fmt(f),
            Self::Refused(why) => why.fmt(f),
            Self::Fatal(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for ApplyError {}

impl From<VaultGitError> for ApplyError {
    fn from(e: VaultGitError) -> Self {
        match e {
            VaultGitError::Busy => Self::Later(Later::Busy),
            e => Self::Fatal(e.to_string()),
        }
    }
}

type Result<T> = std::result::Result<T, ApplyError>;

fn fatal(m: impl Into<String>) -> ApplyError {
    ApplyError::Fatal(m.into())
}

/// For `map_err`: what was being done and the kind of error, since its text can hold a path.
fn cannot(what: &'static str) -> impl Fn(io::Error) -> ApplyError {
    move |e| fatal(format!("cannot {what} ({})", e.kind()))
}

/// The note-id store's error text can hold a path.
fn stored<T>(r: IdResult<T>) -> Result<T> {
    r.map_err(|_| fatal("the note-id store failed"))
}

/// A finished apply.
#[derive(Debug, Clone)]
pub struct Applied {
    /// The commit `HEAD` is at now.
    pub commit: String,
    /// Paths created, changed or removed; a move is not counted here.
    pub files: usize,
    /// Notes and attachments moved.
    pub moves: usize,
    /// Conflict copies written for files edited while the apply was interrupted.
    pub copies: usize,
    /// What changed for the vault's subscribers. [`apply`] has sent them; after [`recover`]
    /// sending them is the caller's ([`VaultWriter::send_events`]).
    pub events: Vec<VaultEvent>,
}

/// What [`prepare`] found.
#[derive(Debug)]
pub enum Preparation {
    /// `HEAD` is the commit already.
    AlreadyAt,
    /// To be handed to [`apply`].
    Ready(Box<Prepared>),
}

/// An apply that is ready to run.
#[derive(Debug)]
pub struct Prepared {
    repo: Repo,
    marker: Marker,
    plan: Plan,
    _turn: Turn,
}

/// The lock on [`TURN`]. Unlocked by hand, because a child process being started holds a copy of
/// the descriptor for a moment.
#[derive(Debug)]
struct Turn(File);

impl Drop for Turn {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// The marker's content. Host and time go into the names of conflict copies, so a repeated run
/// finds its own.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Marker {
    format: u32,
    old: String,
    target: String,
    staging: String,
    host: String,
    time: String,
}

impl Marker {
    fn context(&self, vault_dir: &RepoPath) -> Result<MergeContext> {
        Ok(MergeContext {
            vault_dir: vault_dir.clone(),
            period_folders: Vec::new(),
            host: self.host.clone(),
            time: DateTime::parse_from_rfc3339(&self.time).map_err(|_| Self::unreadable())?,
        })
    }

    fn parse(bytes: &[u8]) -> Result<Self> {
        let id = |s: &str| s.len() >= 40 && s.bytes().all(|b| b.is_ascii_hexdigit());
        serde_json::from_slice::<Self>(bytes)
            .ok()
            .filter(|m| {
                m.format == FORMAT
                    && id(&m.old)
                    && id(&m.target)
                    && m.staging.starts_with(STAGING)
                    && !m.staging.contains('/')
                    && !m.host.contains('/')
            })
            .ok_or_else(Self::unreadable)
    }

    fn unreadable() -> ApplyError {
        fatal("the marker of an interrupted apply cannot be read")
    }
}

/// What differs between the two commits.
#[derive(Debug)]
struct Plan {
    /// In path order.
    changes: Vec<Change>,
    /// Moves between two paths the note rules cover. Any other is a removal and a new file.
    moves: Vec<Move>,
    /// Destination to source of `moves`.
    sources: HashMap<RepoPath, RepoPath>,
    /// The texts of the links on either side, by object id.
    texts: HashMap<String, Vec<u8>>,
}

impl Plan {
    fn of(git: &Git, vault_dir: &RepoPath, old: &str, target: &str) -> Result<Self> {
        let (old_tree, new_tree) = (git.tree(old)?, git.tree(target)?);
        let changes = changes(&old_tree, &new_tree);
        let entries = || changes.iter().flat_map(|c| [&c.old, &c.new]).flatten();
        if entries().any(|e| !e.is_file() && e.mode != TreeEntry::SYMLINK) {
            return Err(fatal("the commit changes a submodule"));
        }
        let oids: Vec<&str> = entries()
            .filter(|e| !e.is_file())
            .map(|e| e.oid.as_str())
            .collect();
        let texts = git.read_blobs(&oids)?;
        let texts = oids.iter().map(|o| (*o).to_owned()).zip(texts).collect();
        let mut moves = git.moves_for_apply(old, &old_tree, target, &new_tree)?;
        moves.retain(|m| {
            note(vault_dir, &m.from).is_some()
                && note(vault_dir, &m.to).is_some()
                && old_tree[&m.from].is_file() == new_tree[&m.to].is_file()
        });
        Ok(Self {
            sources: moves
                .iter()
                .map(|m| (m.to.clone(), m.from.clone()))
                .collect(),
            changes,
            moves,
            texts,
        })
    }

    fn change(&self, path: &[u8]) -> Option<&Change> {
        self.changes
            .binary_search_by(|c| c.path.as_slice().cmp(path))
            .ok()
            .map(|i| &self.changes[i])
    }

    /// Whether the commit removes the file at `path`.
    fn gone(&self, path: &[u8]) -> bool {
        self.change(path).is_some_and(|c| c.new.is_none())
    }

    /// The entry the file at `c` had before the apply, at its old path if it moved.
    fn before<'c>(&'c self, c: &'c Change) -> Option<&'c TreeEntry> {
        c.old
            .as_ref()
            .or_else(|| self.change(self.sources.get(&c.path)?)?.old.as_ref())
    }

    /// Whether `seen` is exactly `want`; a folder counts as no file.
    fn matches(&self, seen: &Seen, want: Option<&TreeEntry>) -> bool {
        match (&seen.entry, want) {
            (Entry::Absent | Entry::Blocked(_) | Entry::Dir, None) => true,
            (Entry::File(s), Some(e)) => {
                e.is_file()
                    && s.executable() == (e.mode & 0o100 != 0)
                    && seen.oid.as_ref() == Some(&e.oid)
            }
            (Entry::Link(t), Some(e)) => !e.is_file() && self.texts.get(&e.oid) == Some(t),
            _ => false,
        }
    }

    /// Whether the content of `seen` is in one of the two commits, so replacing it loses nothing.
    fn known(&self, seen: &Seen, c: &Change) -> bool {
        let mut sides = [self.before(c), c.new.as_ref()].into_iter().flatten();
        match &seen.entry {
            Entry::Absent => true,
            Entry::File(_) => sides.any(|e| e.is_file() && seen.oid.as_ref() == Some(&e.oid)),
            Entry::Link(t) => sides.any(|e| !e.is_file() && self.texts.get(&e.oid) == Some(t)),
            _ => false,
        }
    }
}

/// `path` relative to the vault, if the note rules cover it.
fn note<'p>(vault_dir: &[u8], path: &'p [u8]) -> Option<&'p str> {
    let inside = if vault_dir.is_empty() {
        path
    } else {
        path.strip_prefix(vault_dir)?.strip_prefix(b"/")?
    };
    note_path(inside)
}

/// What was found at a path.
#[derive(Debug, Clone)]
struct Seen {
    entry: Entry,
    /// A file's content as a blob id; `None` for anything else, and for a file that kept changing
    /// while it was read.
    oid: Option<String>,
}

fn exists(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(cannot("inspect the git directory")(e)),
    }
}

fn sync_dir(dir: &Path) -> Result<()> {
    File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(cannot("sync the git directory"))
}

/// Creates or replaces a small file and syncs it, its folder not included.
fn put_synced(path: &Path, bytes: &[u8]) -> Result<()> {
    File::create(path)
        .and_then(|mut f| f.write_all(bytes).and_then(|()| f.sync_all()))
        .map_err(cannot("write to the git directory"))
}

/// The vault's repository and the files of its git directory this module uses.
#[derive(Debug)]
struct Repo {
    git: Git,
    /// The vault's path in the repository.
    vault_dir: RepoPath,
    /// The git directory of this work tree.
    dir: PathBuf,
    index: PathBuf,
    /// Git's lock on the index.
    lock: PathBuf,
    marker: PathBuf,
    operations: Vec<PathBuf>,
}

impl Repo {
    fn open(vault: &Path) -> std::result::Result<Self, VaultGitError> {
        let (git, vault_dir) = Git::open(vault)?;
        let mut args = vec!["rev-parse"];
        let names = [MARKER, "index", "index.lock"];
        for n in names.iter().chain(&OPERATIONS) {
            args.extend(["--git-path", n]);
        }
        let out = git.run(&args, b"")?;
        let mut paths = out
            .split(|b| *b == b'\n')
            .filter(|l| !l.is_empty())
            .map(|l| git.dir().join(rel_path_of(l)));
        let mut next = || paths.next().ok_or_else(|| unexpected("rev-parse"));
        let (marker, index, lock) = (next()?, next()?, next()?);
        let operations: Vec<PathBuf> = paths.collect();
        let dir = marker.parent().map(Path::to_path_buf);
        match dir {
            Some(dir) if operations.len() == OPERATIONS.len() => Ok(Self {
                git,
                vault_dir,
                dir,
                index,
                lock,
                marker,
                operations,
            }),
            _ => Err(unexpected("rev-parse")),
        }
    }

    fn top(&self) -> &Path {
        self.git.dir()
    }

    fn on_master(&self) -> Result<bool> {
        let out = self
            .git
            .run_allowing(&["symbolic-ref", "-q", "HEAD"], b"", &[1])?;
        Ok(out.stdout.trim_ascii_end() == BRANCH.as_bytes())
    }

    /// An error unless `master` is checked out and nothing is under way in the repository.
    fn standing(&self) -> Result<()> {
        if !self.on_master()? {
            return Err(ApplyError::Refused(Refused::NotOnMaster));
        }
        for p in &self.operations {
            if exists(p)? {
                return Err(ApplyError::Refused(Refused::InProgress));
            }
        }
        if !self.git.run(&["ls-files", "-u", "-z"], b"")?.is_empty() {
            return Err(ApplyError::Refused(Refused::Unmerged));
        }
        Ok(())
    }

    fn read_marker(&self) -> Result<Option<Marker>> {
        match std::fs::read(&self.marker) {
            Ok(bytes) => Marker::parse(&bytes).map(Some),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(_) => Err(Marker::unreadable()),
        }
    }

    /// Puts the marker in place, whole or not at all.
    fn write_marker(&self, marker: &Marker) -> Result<()> {
        let tmp = self.dir.join(format!("{MARKER}.tmp"));
        let bytes = serde_json::to_vec(marker).map_err(|_| fatal("cannot encode the marker"))?;
        put_synced(&tmp, &bytes)?;
        std::fs::rename(&tmp, &self.marker).map_err(cannot("write the marker"))?;
        sync_dir(&self.dir)
    }

    /// Whether `index.lock` is the marker.
    fn lock_is_ours(&self) -> Result<bool> {
        let id = |p: &Path| match p.symlink_metadata() {
            Ok(md) => Ok(Some((md.dev(), md.ino()))),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(cannot("inspect the git directory")(e)),
        };
        let lock = id(&self.lock)?;
        Ok(lock.is_some() && lock == id(&self.marker)?)
    }

    /// Takes the index lock by linking the marker to it, waiting up to `wait` for another holder.
    fn take_lock(&self, wait: Duration) -> Result<()> {
        let start = Instant::now();
        loop {
            match std::fs::hard_link(&self.marker, &self.lock) {
                Ok(()) => return sync_dir(&self.dir),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                Err(e) => return Err(cannot("take the git index lock")(e)),
            }
            if self.lock_is_ours()? {
                return Ok(());
            }
            let left = wait.saturating_sub(start.elapsed());
            if left.is_zero() {
                return Err(ApplyError::Later(Later::Busy));
            }
            std::thread::sleep(left.min(Duration::from_millis(100)));
        }
    }

    fn drop_lock(&self) -> Result<()> {
        if self.lock_is_ours()? {
            std::fs::remove_file(&self.lock).map_err(cannot("release the git index lock"))?;
        }
        Ok(())
    }

    /// Removes our lock, the marker and the staging directory, in that order, so that a marker
    /// never outlives what it names.
    fn leave(&self, staging: &Path) -> Result<()> {
        self.drop_lock()?;
        std::fs::remove_file(&self.marker).map_err(cannot("remove the marker"))?;
        sync_dir(&self.dir)?;
        self.drop_staging(staging);
        Ok(())
    }

    /// What cannot be removed goes with the next [`Self::clear_staging`].
    fn drop_staging(&self, staging: &Path) {
        if let Err(e) = std::fs::remove_dir_all(staging)
            && e.kind() != ErrorKind::NotFound
        {
            tracing::warn!(kind = %e.kind(), "vault apply: the staging directory stays");
        }
    }

    /// Removes the staging directories of runs that never got to their marker. Only for the holder
    /// of [`TURN`], while there is no marker.
    fn clear_staging(&self) -> Result<()> {
        let list = std::fs::read_dir(&self.dir).map_err(cannot("list the git directory"))?;
        for e in list.flatten() {
            if e.file_name().as_bytes().starts_with(STAGING.as_bytes()) {
                self.drop_staging(&e.path());
            }
        }
        Ok(())
    }

    fn new_staging(&self) -> Result<String> {
        for n in 0..1000 {
            let name = format!("{STAGING}{n}");
            match std::fs::create_dir(self.dir.join(&name)) {
                Ok(()) => return Ok(name),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                Err(e) => return Err(cannot("create the staging directory")(e)),
            }
        }
        Err(fatal("cannot create the staging directory"))
    }

    /// Writes the files of `items` to `staging` under their numbers, synced. A new inode each: one
    /// left from an interrupted run can be linked into the vault.
    fn stage(&self, staging: &Path, items: &[(usize, &TreeEntry)]) -> Result<()> {
        let oids: Vec<&str> = items.iter().map(|(_, e)| e.oid.as_str()).collect();
        for batch in self.git.blob_batches(&oids, BATCH)? {
            let blobs = self.git.read_blobs(&oids[batch.clone()])?;
            for ((i, e), blob) in items[batch].iter().zip(blobs) {
                let path = staging.join(i.to_string());
                match std::fs::remove_file(&path) {
                    Err(e) if e.kind() != ErrorKind::NotFound => {
                        return Err(cannot("replace a staged file")(e));
                    }
                    _ => {}
                }
                std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(if e.mode & 0o100 == 0 { 0o666 } else { 0o777 })
                    .open(&path)
                    .and_then(|mut f| f.write_all(&blob).and_then(|()| f.sync_all()))
                    .map_err(cannot("write a staged file"))?;
            }
        }
        sync_dir(staging)
    }

    /// What is at each of `paths`, contents compared by blob id through one process.
    fn observe(&self, paths: &[&[u8]]) -> Result<Vec<Seen>> {
        let look = |p: &[u8]| {
            disk::entry(self.top(), &rel_path_of(p)).map_err(cannot("inspect a changed path"))
        };
        let mut seen = paths
            .iter()
            .map(|p| {
                Ok(Seen {
                    entry: look(p)?,
                    oid: None,
                })
            })
            .collect::<Result<Vec<Seen>>>()?;
        // A file written to while it was read is read again, a few times.
        for _ in 0..5 {
            let open: Vec<usize> = (0..seen.len())
                .filter(|i| matches!(seen[*i].entry, Entry::File(_)) && seen[*i].oid.is_none())
                .collect();
            if open.is_empty() {
                break;
            }
            let mut input = Vec::new();
            for i in &open {
                input.extend_from_slice(&quoted(paths[*i]));
                input.push(b'\n');
            }
            let out = self
                .git
                .run(&["hash-object", "--no-filters", "--stdin-paths"], &input)?;
            let out = String::from_utf8_lossy(&out);
            let oids: Vec<&str> = out.lines().collect();
            if oids.len() != open.len() {
                return Err(unexpected("hash-object").into());
            }
            for (i, oid) in open.into_iter().zip(oids) {
                let now = look(paths[i])?;
                if now == seen[i].entry {
                    seen[i].oid = Some(oid.to_owned());
                } else {
                    seen[i].entry = now;
                }
            }
        }
        Ok(seen)
    }

    /// An error unless `HEAD` is on `master`, at one of the marker's two commits. Whether it is
    /// the target.
    fn at_target(&self, marker: &Marker) -> Result<bool> {
        let head = self.git.commit("HEAD")?;
        if self.on_master()? && (head == marker.old || head == marker.target) {
            Ok(head == marker.target)
        } else {
            Err(fatal(
                "an interrupted apply cannot go on: HEAD is at neither of its two commits",
            ))
        }
    }
}

/// A path as a line for `--stdin-paths`: git takes off a trailing CR and undoes C quoting.
fn quoted(path: &[u8]) -> Vec<u8> {
    if path.first() != Some(&b'"') && !path.iter().any(|b| matches!(b, b'\n' | b'\r')) {
        return path.to_vec();
    }
    let mut out = vec![b'"'];
    for b in path {
        match b {
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'"' | b'\\' => out.extend_from_slice(&[b'\\', *b]),
            _ => out.push(*b),
        }
    }
    out.push(b'"');
    out
}

/// Prepares moving the repository that holds `vault` to `commit`. `host` and `time` name conflict
/// copies, should the apply be interrupted and files edited before it is finished.
///
/// Runs off the writer thread and changes nothing visible. Only one [`Prepared`] exists per
/// repository; while it does, another call answers [`Later::Busy`].
pub fn prepare(
    vault: &Path,
    commit: &str,
    host: &str,
    time: DateTime<FixedOffset>,
) -> Result<Preparation> {
    let repo = Repo::open(vault)?;
    let turn = File::create(repo.dir.join(TURN)).map_err(cannot("write to the git directory"))?;
    match turn.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Err(ApplyError::Later(Later::Busy)),
        Err(std::fs::TryLockError::Error(e)) => return Err(cannot("lock the git directory")(e)),
    }
    let turn = Turn(turn);
    let interrupted = exists(&repo.marker)?;
    if !interrupted {
        repo.clear_staging()?;
    }
    repo.standing()?;
    let (old, target) = (repo.git.commit("HEAD")?, repo.git.commit(commit)?);
    if old == target {
        if !interrupted {
            return Ok(Preparation::AlreadyAt);
        }
    } else if !repo.git.merge_bases(&old, &target)?.contains(&old) {
        return Err(ApplyError::Later(Later::NotDescendant));
    }
    let plan = Plan::of(&repo.git, &repo.vault_dir, &old, &target)?;
    let marker = Marker {
        format: FORMAT,
        old,
        target,
        staging: repo.new_staging()?,
        host: host.to_owned(),
        time: time.to_rfc3339(),
    };
    let staging = repo.dir.join(&marker.staging);
    let staged = marker.context(&repo.vault_dir).and_then(|_| {
        // A file that only moves needs no new content.
        let files: Vec<(usize, &TreeEntry)> = new_files(&plan)
            .filter(|(i, e)| {
                let c = &plan.changes[*i];
                c.old.is_some() || plan.before(c).is_none_or(|b| b.oid != e.oid)
            })
            .collect();
        repo.stage(&staging, &files)
    });
    if let Err(e) = staged {
        repo.drop_staging(&staging);
        return Err(e);
    }
    Ok(Preparation::Ready(Box::new(Prepared {
        repo,
        marker,
        plan,
        _turn: turn,
    })))
}

/// The changes that end in a regular file, with their numbers.
fn new_files(plan: &Plan) -> impl Iterator<Item = (usize, &TreeEntry)> {
    let files = plan.changes.iter().enumerate();
    files.filter_map(|(i, c)| Some((i, c.new.as_ref().filter(|e| e.is_file())?)))
}

/// Runs a prepared apply on the writer and sends its events. An interrupted earlier one is
/// finished first; if that moved `HEAD` elsewhere than to this commit, the answer is
/// [`Later::HeadMoved`].
///
/// `held` gets every vault path the commit changes and says how many of them must not change now.
pub fn apply(
    w: &mut VaultWriter,
    prepared: Prepared,
    held: impl FnOnce(&[String]) -> usize,
) -> Result<Applied> {
    let Prepared {
        repo,
        marker,
        plan,
        _turn,
    } = prepared;
    let staging = repo.dir.join(&marker.staging);
    let begun = begin(w, &repo, &marker, &plan, held);
    let seen = match begun {
        Ok(Begun::Checked(seen)) => seen,
        Ok(Begun::Recovered(done)) => {
            repo.drop_staging(&staging);
            return Ok(done);
        }
        Err(e) => {
            if !killed() {
                repo.drop_staging(&staging);
            }
            return Err(e);
        }
    };
    let done = Run::new(w, &repo, &marker, &plan, seen, false)?.roll_forward(true)?;
    Ok(done)
}

enum Begun {
    /// Marker and lock are in place, everything is checked, and `started` is written.
    Checked(HashMap<RepoPath, Seen>),
    /// An interrupted apply led to the same commit.
    Recovered(Applied),
}

/// Everything of an apply before the first visible change. An error leaves neither marker nor
/// lock, except those of an earlier apply that could not be finished.
fn begin(
    w: &mut VaultWriter,
    repo: &Repo,
    marker: &Marker,
    plan: &Plan,
    held: impl FnOnce(&[String]) -> usize,
) -> Result<Begun> {
    if exists(&repo.marker)? {
        if let Some(done) = resume(w, repo, Duration::ZERO, true)? {
            tracing::info!(
                files = done.files,
                moves = done.moves,
                copies = done.copies,
                "vault apply: finished an interrupted one"
            );
            if done.commit == marker.target {
                return Ok(Begun::Recovered(done));
            }
        }
        if marker.old == marker.target && repo.at_target(marker)? {
            return Ok(Begun::Recovered(Applied {
                commit: marker.target.clone(),
                files: 0,
                moves: 0,
                copies: 0,
                events: Vec::new(),
            }));
        }
    }
    let ready = (|| {
        repo.write_marker(marker)?;
        reached(Step::Marker)?;
        repo.take_lock(Duration::ZERO)?;
        reached(Step::Lock)?;
        let seen = check(repo, marker, plan, held)?;
        let staging = repo.dir.join(&marker.staging);
        put_synced(&staging.join(STARTED), b"")?;
        sync_dir(&staging)?;
        Ok(Begun::Checked(seen))
    })();
    if ready.is_err() && !killed() {
        // The first error is the one to report; what stays is an apply that never started.
        let _ = repo.drop_lock();
        let _ = std::fs::remove_file(&repo.marker);
    }
    ready
}

/// The checks under the lock: the repository stands as it did in [`prepare`], no changed path is
/// held, and each is what `HEAD` says in the work tree and in the index.
fn check(
    repo: &Repo,
    marker: &Marker,
    plan: &Plan,
    held: impl FnOnce(&[String]) -> usize,
) -> Result<HashMap<RepoPath, Seen>> {
    repo.standing()?;
    if repo.git.commit("HEAD")? != marker.old {
        return Err(ApplyError::Later(Later::HeadMoved));
    }
    let notes: Vec<String> = plan
        .changes
        .iter()
        .filter_map(|c| note(&repo.vault_dir, &c.path).map(str::to_owned))
        .collect();
    let held = held(&notes);
    if held > 0 {
        return Err(ApplyError::Later(Later::Held(held)));
    }
    let index = repo.git.run(&["ls-files", "-s", "-z"], b"")?;
    let index: BTreeMap<&[u8], &[u8]> = records(&index)
        .map(|r| {
            // `<mode> <oid> <stage>\t<path>`
            let tab = r.iter().position(|b| *b == b'\t')?;
            Some((&r[tab + 1..], &r[..tab]))
        })
        .collect::<Option<_>>()
        .ok_or_else(|| unexpected("ls-files"))?;
    let paths: Vec<&[u8]> = plan.changes.iter().map(|c| c.path.as_slice()).collect();
    let seen = repo.observe(&paths)?;
    let mut unclean = 0;
    for (c, s) in plan.changes.iter().zip(&seen) {
        if !clean(repo, plan, &index, c, s)? {
            unclean += 1;
        }
    }
    if unclean > 0 {
        return Err(ApplyError::Later(Later::Uncommitted(unclean)));
    }
    reached(Step::Checked)?;
    let paths = plan.changes.iter().map(|c| c.path.clone());
    Ok(paths.zip(seen).collect())
}

/// Whether the changed path is as in the old commit. For a new path that means free, or taken only
/// by files the commit removes.
fn clean(
    repo: &Repo,
    plan: &Plan,
    index: &BTreeMap<&[u8], &[u8]>,
    c: &Change,
    seen: &Seen,
) -> Result<bool> {
    let entry = index.get(c.path.as_slice()).copied();
    if let Some(old) = &c.old {
        let staged = format!("{:06o} {} 0", old.mode, old.oid);
        return Ok(entry == Some(staged.as_bytes()) && plan.matches(seen, Some(old)));
    }
    let below = [c.path.as_slice(), b"/"].concat();
    let free = entry.is_none()
        && parents(&c.path).all(|d| !index.contains_key(d) || plan.gone(d))
        && index
            .range(below.as_slice()..)
            .take_while(|(p, _)| p.starts_with(&below))
            .all(|(p, _)| plan.gone(p));
    Ok(free
        && match &seen.entry {
            Entry::Absent => true,
            Entry::Blocked(by) => plan.gone(by.as_os_str().as_bytes()),
            Entry::Dir => disk::files_under(repo.top(), &rel_path_of(&c.path))
                .map_err(cannot("list a folder"))?
                .iter()
                .all(|p| plan.gone(p.as_os_str().as_bytes())),
            _ => false,
        })
}

/// Finishes an interrupted apply before the vault is used. `None` when there was none, or none
/// that had changed anything; also, silently, when the vault is in no git repository or git is
/// missing.
///
/// Another process's git lock is waited for up to `wait` and never removed. The events of the
/// whole apply are returned, not sent.
pub fn recover(w: &mut VaultWriter, wait: Duration) -> Result<Option<Applied>> {
    let vault = w.fs().root().to_path_buf();
    let repo = match Repo::open(&vault) {
        Ok(repo) => repo,
        Err(e) => {
            // The usual place of the marker, for when git cannot tell.
            let marked = vault
                .ancestors()
                .any(|d| matches!(exists(&d.join(".git").join(MARKER)), Ok(true)));
            return if marked { Err(e.into()) } else { Ok(None) };
        }
    };
    match resume(w, &repo, wait, false) {
        Err(ApplyError::Later(_)) => Err(fatal(
            "an interrupted apply cannot go on: index.lock in the git directory is held by \
             another process",
        )),
        r => r,
    }
}

/// Finishes the apply the marker names, if there is one.
fn resume(w: &mut VaultWriter, repo: &Repo, wait: Duration, send: bool) -> Result<Option<Applied>> {
    let Some(marker) = repo.read_marker()? else {
        return Ok(None);
    };
    let staging = repo.dir.join(&marker.staging);
    let staged = exists(&staging)?;
    if staged && (exists(&staging.join(FINISHED))? || !exists(&staging.join(STARTED))?) {
        repo.leave(&staging)?;
        return Ok(None);
    }
    if repo.lock_is_ours()? {
        repo.at_target(&marker)?;
    } else {
        // Before the lock, so that a stop here does not block git for the user; and after it,
        // because `HEAD` could still move until then.
        repo.at_target(&marker)?;
        repo.take_lock(wait)?;
        if let Err(e) = repo.at_target(&marker) {
            repo.drop_lock()?;
            return Err(e);
        }
    }
    if !staged {
        // Never a staging directory without `started`: that would say nothing was done.
        let tmp = repo.dir.join(format!("{}.tmp", marker.staging));
        repo.drop_staging(&tmp);
        std::fs::create_dir(&tmp).map_err(cannot("create the staging directory"))?;
        put_synced(&tmp.join(STARTED), b"")?;
        sync_dir(&tmp)?;
        std::fs::rename(&tmp, &staging).map_err(cannot("create the staging directory"))?;
        sync_dir(&repo.dir)?;
    }
    let plan = Plan::of(&repo.git, &repo.vault_dir, &marker.old, &marker.target)?;
    let paths: Vec<&[u8]> = plan.changes.iter().map(|c| c.path.as_slice()).collect();
    let seen = repo.observe(&paths)?;
    let paths = plan.changes.iter().map(|c| c.path.clone());
    let seen = paths.zip(seen).collect();
    Run::new(w, repo, &marker, &plan, seen, true)?
        .roll_forward(send)
        .map(Some)
}

/// The roll-forward of one apply.
struct Run<'a> {
    w: &'a mut VaultWriter,
    repo: &'a Repo,
    marker: &'a Marker,
    plan: &'a Plan,
    cx: MergeContext,
    staging: PathBuf,
    /// What was last seen at a path; valid while the entry is still the same.
    seen: HashMap<RepoPath, Seen>,
    /// Finishing an interrupted run: staged files are not trusted.
    resumed: bool,
    copies: Vec<RepoPath>,
    /// Content of the new files, by path.
    hashes: HashMap<RepoPath, ContentHash>,
    /// Ids retired with their file.
    retired: HashMap<RepoPath, NoteId>,
}

impl<'a> Run<'a> {
    fn new(
        w: &'a mut VaultWriter,
        repo: &'a Repo,
        marker: &'a Marker,
        plan: &'a Plan,
        seen: HashMap<RepoPath, Seen>,
        resumed: bool,
    ) -> Result<Self> {
        Ok(Self {
            w,
            repo,
            marker,
            plan,
            cx: marker.context(&repo.vault_dir)?,
            staging: repo.dir.join(&marker.staging),
            seen,
            resumed,
            copies: Vec::new(),
            hashes: HashMap::new(),
            retired: HashMap::new(),
        })
    }

    /// Brings vault, ids, index, git index and `HEAD` to the target commit, from wherever an
    /// earlier run stopped. An error leaves marker and lock for the next one.
    fn roll_forward(mut self, send: bool) -> Result<Applied> {
        self.steps(send).map_err(|e| match e {
            ApplyError::Fatal(m) => ApplyError::Fatal(m),
            // Too late for "nothing changed".
            e => fatal(format!("the apply is unfinished: {e}")),
        })
    }

    fn steps(&mut self, send: bool) -> Result<Applied> {
        let plan = self.plan;
        self.load_copies()?;
        for m in &plan.moves {
            self.move_file(m)?;
        }
        reached(Step::Moved)?;
        for c in plan.changes.iter().filter(|c| c.new.is_none()) {
            self.remove_file(c)?;
        }
        reached(Step::Removed)?;
        self.write_files()?;
        reached(Step::Written)?;
        for c in &plan.changes {
            if let Some(new) = c.new.as_ref().filter(|e| !e.is_file()) {
                self.settle(c, new, None)?;
            }
        }
        for c in plan.changes.iter().filter(|c| c.new.is_none()) {
            disk::prune_folders(
                self.repo.top(),
                &rel_path_of(&self.repo.vault_dir),
                &rel_path_of(&c.path),
            );
        }
        for i in 0..self.copies.len() {
            let path = self.copies[i].clone();
            self.take_in(&path)?;
        }
        self.w
            .applied_all(self.resumed || self.rediscover())
            .map_err(|_| fatal("the vault index cannot be brought up to date"))?;
        reached(Step::Indexed)?;
        let events = self.settle_ids()?;
        reached(Step::Bound)?;
        self.sync()?;
        reached(Step::Synced)?;

        let index = self.build_index()?;
        reached(Step::IndexBuilt)?;
        if !self.repo.at_target(self.marker)? {
            let m = self.marker;
            let args = [
                "update-ref",
                "-m",
                "cv vault apply",
                BRANCH,
                &m.target,
                &m.old,
            ];
            self.repo.git.run(&args, b"")?;
        }
        reached(Step::RefMoved)?;
        std::fs::rename(&index, &self.repo.index).map_err(cannot("replace the git index"))?;
        sync_dir(&self.repo.dir)?;
        reached(Step::IndexPlaced)?;
        if send {
            self.w.send_events(events.clone());
        }
        put_synced(&self.staging.join(FINISHED), b"")?;
        sync_dir(&self.staging)?;
        self.repo.leave(&self.staging)?;
        Ok(Applied {
            commit: self.marker.target.clone(),
            files: plan.changes.len() - 2 * plan.moves.len(),
            moves: plan.moves.len(),
            copies: self.copies.len(),
            events,
        })
    }

    fn note<'p>(&self, path: &'p [u8]) -> Option<&'p str> {
        note(&self.repo.vault_dir, path)
    }

    fn entry(&self, path: &[u8]) -> Result<Entry> {
        disk::entry(self.repo.top(), &rel_path_of(path)).map_err(cannot("inspect a changed path"))
    }

    /// What is at `path` now.
    fn look(&mut self, path: &[u8]) -> Result<Seen> {
        let entry = self.entry(path)?;
        if let Some(s) = self.seen.get(path)
            && s.entry == entry
        {
            return Ok(s.clone());
        }
        let seen = self.repo.observe(&[path])?.remove(0);
        self.seen.insert(path.to_vec(), seen.clone());
        Ok(seen)
    }

    /// Moves the file or link as it is, edited or not, then its id and index row. Where the
    /// destination is not free, removal and new content do the file part.
    fn move_file(&mut self, m: &Move) -> Result<()> {
        // The plan has only moves between paths the note rules cover.
        let (Some(from), Some(to)) = (self.note(&m.from), self.note(&m.to)) else {
            return Ok(());
        };
        let link = self.links(&m.to);
        let top = self.repo.top();
        let (rel_from, rel_to) = (rel_path_of(&m.from), rel_path_of(&m.to));
        let source = self.look(&m.from)?;
        let there = self.entry(&m.to)?;
        let expected = match source.entry {
            Entry::File(_) => !link,
            Entry::Link(_) => link,
            _ => false,
        };
        match (&source.entry, &there) {
            (_, Entry::Absent) if expected => {
                // Whatever id is live at a path without a file is not this file's.
                stored(self.w.retire_live_id(to))?;
                disk::move_entry(top, &rel_from, &rel_to).map_err(cannot("move a file"))?;
                let now = self.entry(&m.to)?;
                let same = match (&source.entry, &now) {
                    (Entry::File(a), Entry::File(b)) => a.same_content(b),
                    (a, b) => a == b,
                };
                if same {
                    let oid = source.oid;
                    self.seen.insert(m.to.clone(), Seen { entry: now, oid });
                }
                reached(Step::MovedFile)?;
            }
            // Stopped between the new name and the end of the old one.
            (Entry::File(a), Entry::File(b)) if a.same_content(b) => {
                disk::remove(top, &rel_from).map_err(cannot("move a file"))?;
            }
            (Entry::Link(a), Entry::Link(b)) if a == b => {
                disk::remove(top, &rel_from).map_err(cannot("move a link"))?;
            }
            (_, Entry::Absent | Entry::Blocked(_) | Entry::Dir)
                if stored(self.w.live_id(from))?.is_some() =>
            {
                stored(self.w.retire_live_id(to))?;
            }
            _ => {}
        }
        if link && self.folder_link(m) {
            return Ok(());
        }
        stored(self.w.applied_move(from, to, link))
    }

    /// Whether the commit has a link at `path`.
    fn links(&self, path: &[u8]) -> bool {
        let new = self.plan.change(path).and_then(|c| c.new.as_ref());
        new.is_some_and(|e| !e.is_file())
    }

    /// Whether a moved link leads to a folder, from its old or its new place.
    fn folder_link(&self, m: &Move) -> bool {
        let text = self
            .plan
            .change(&m.to)
            .and_then(|c| self.plan.texts.get(&c.new.as_ref()?.oid));
        text.is_some_and(|t| {
            [&m.from, &m.to].into_iter().any(|p| {
                let dir = rel_path_of(parent(p).unwrap_or(b""));
                self.repo.top().join(dir).join(rel_path_of(t)).is_dir()
            })
        })
    }

    /// Takes the file or link at a removed path away.
    fn remove_file(&mut self, c: &Change) -> Result<()> {
        loop {
            let seen = self.look(&c.path)?;
            if self.plan.matches(&seen, None) {
                break;
            }
            if !self.plan.known(&seen, c) && !self.save_copy(&c.path, &seen)? {
                continue;
            }
            disk::remove(self.repo.top(), &rel_path_of(&c.path))
                .map_err(cannot("remove a file"))?;
        }
        // A removed link is the watcher's to report, and a moved file went with its id.
        let file = c.old.as_ref().is_some_and(TreeEntry::is_file);
        let moved = self.plan.moves.binary_search_by(|m| m.from.cmp(&c.path));
        if let Some(path) = self.note(&c.path)
            && file
            && moved.is_err()
        {
            self.w.applied_removal(path);
            if let Some(id) = stored(self.w.retire_live_id(path))? {
                self.retired.insert(c.path.clone(), id);
            }
        }
        Ok(())
    }

    /// Puts every new and changed regular file in place.
    fn write_files(&mut self) -> Result<()> {
        let plan = self.plan;
        let mut missing = Vec::new();
        for (i, new) in new_files(plan) {
            let seen = self.look(&plan.changes[i].path)?;
            if !plan.matches(&seen, Some(new))
                && (self.resumed || !exists(&self.staging.join(i.to_string()))?)
            {
                missing.push((i, new));
            }
        }
        self.repo.stage(&self.staging, &missing)?;
        for (i, new) in new_files(plan) {
            let c = &plan.changes[i];
            self.settle(c, new, Some(i))?;
            self.take_in(&c.path)?;
        }
        Ok(())
    }

    /// Makes `c.path` the file or link of the commit; `staged` is the number of a file.
    fn settle(&mut self, c: &Change, new: &TreeEntry, staged: Option<usize>) -> Result<()> {
        let top = self.repo.top();
        let rel = rel_path_of(&c.path);
        // Each round but the last answers someone else's change to the path.
        for _ in 0..10 {
            let seen = self.look(&c.path)?;
            if self.plan.matches(&seen, Some(new)) {
                return Ok(());
            }
            match seen.entry {
                Entry::Blocked(_) => {
                    return Err(fatal("a link or a file is where a folder should be"));
                }
                Entry::Dir => {
                    self.clear_folder(&c.path)?;
                    continue;
                }
                _ => {}
            }
            if !self.plan.known(&seen, c) && !self.save_copy(&c.path, &seen)? {
                continue;
            }
            let put = match staged {
                Some(i) => {
                    let file = self.staging.join(i.to_string());
                    if !exists(&file)? {
                        self.repo.stage(&self.staging, &[(i, new)])?;
                    }
                    disk::install(top, &rel, &file, &seen.entry, new.mode & 0o100 != 0).map(|_| ())
                }
                None => {
                    let text = self.plan.texts.get(&new.oid);
                    let text = text.ok_or_else(|| fatal("a link was not read ahead"))?;
                    disk::put_link(top, &rel, text, &seen.entry)
                }
            };
            match put {
                Ok(()) => reached(Step::WroteFile)?,
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                Err(e) => return Err(cannot("put a file in place")(e)),
            }
            if let Some(i) = staged {
                self.trust(&c.path, new, i)?;
            }
        }
        Err(fatal("a changed path keeps changing"))
    }

    /// After an install from the staged file `i`: notes its content as seen, to save reading it
    /// again. Only when the staged file is gone, that is, now at `path`.
    fn trust(&mut self, path: &[u8], new: &TreeEntry, i: usize) -> Result<()> {
        if !exists(&self.staging.join(i.to_string()))? {
            let entry = self.entry(path)?;
            let oid = Some(new.oid.clone());
            self.seen.insert(path.to_vec(), Seen { entry, oid });
        }
        Ok(())
    }

    /// Empties and removes a folder where the commit has a file; what is left in it is kept as
    /// copies beside it.
    fn clear_folder(&mut self, path: &[u8]) -> Result<()> {
        let top = self.repo.top();
        let rel = rel_path_of(path);
        for left in disk::files_under(top, &rel).map_err(cannot("list a folder"))? {
            let file = left.as_os_str().as_bytes();
            let seen = self.look(file)?;
            if self.save_copy(file, &seen)? {
                disk::remove(top, &left).map_err(cannot("remove a file"))?;
                if let Some(p) = self.note(file) {
                    self.w.applied_removal(p);
                    stored(self.w.retire_live_id(p))?;
                }
            }
        }
        match disk::remove_empty_tree(top, &rel) {
            // Something new in it is for the next round.
            Err(e) if e.kind() != ErrorKind::DirectoryNotEmpty => Err(cannot("remove a folder")(e)),
            _ => Ok(()),
        }
    }

    /// Keeps what someone put at `path` meanwhile as a conflict copy, named and marked as the
    /// merge does. `false` if it changed again and has to be looked at anew.
    fn save_copy(&mut self, path: &[u8], seen: &Seen) -> Result<bool> {
        let top = self.repo.top();
        let what = cannot("save a conflict copy");
        let content = match &seen.entry {
            Entry::File(_) => {
                let mut bytes = std::fs::read(top.join(rel_path_of(path))).map_err(&what)?;
                if is_note(path) {
                    bytes = match String::from_utf8(bytes) {
                        Ok(text) => self.cx.linked_copy(text, path).into_bytes(),
                        Err(e) => e.into_bytes(),
                    };
                }
                bytes
            }
            Entry::Link(text) => text.clone(),
            Entry::Absent => return Ok(true),
            _ => return Err(fatal("something that is no file is at a changed path")),
        };
        if self.entry(path)? != seen.entry {
            return Ok(false);
        }
        // Beside the outermost folder the commit replaces with a file, if there is one.
        let folder = parents(path)
            .filter(|d| self.plan.change(d).is_some_and(|c| c.new.is_some()))
            .last();
        let beside = match folder.map(parent) {
            None => path.to_vec(),
            Some(None) => name(path).to_vec(),
            Some(Some(d)) => [d, b"/", name(path)].concat(),
        };
        let link = matches!(seen.entry, Entry::Link(_));
        // A copy with this content is the one an interrupted run wrote.
        let same = |rel: &Path| match disk::entry(top, rel) {
            Ok(Entry::File(_)) => !link && std::fs::read(top.join(rel)).is_ok_and(|b| b == content),
            Ok(Entry::Link(t)) => link && t == content,
            _ => false,
        };
        let copy = self.cx.copy_path(&beside, |p| {
            let rel = rel_path_of(p);
            self.plan.change(p).is_none()
                && (matches!(disk::entry(top, &rel), Ok(Entry::Absent)) || same(&rel))
        });
        let rel = rel_path_of(&copy);
        if !self.copies.contains(&copy) {
            let record = self.staging.join(format!("{COPY}{}", self.copies.len()));
            put_synced(&record, &copy)?;
            sync_dir(&self.staging)?;
            self.copies.push(copy);
        }
        if !same(&rel) {
            if link {
                disk::put_link(top, &rel, &content, &Entry::Absent).map_err(&what)?;
            } else {
                disk::put_new(top, &rel, &content).map_err(&what)?;
            }
        }
        Ok(true)
    }

    /// The copies an interrupted run has written.
    fn load_copies(&mut self) -> Result<()> {
        if !self.resumed {
            return Ok(());
        }
        let mut found = Vec::new();
        loop {
            match std::fs::read(self.staging.join(format!("{COPY}{}", found.len()))) {
                Ok(path) => found.push(path),
                Err(e) if e.kind() == ErrorKind::NotFound => break,
                Err(e) => return Err(cannot("read the staging directory")(e)),
            }
        }
        for path in found {
            // One that was only recorded is written again under the same name.
            if self.entry(&path)? != Entry::Absent {
                self.copies.push(path);
            }
        }
        Ok(())
    }

    /// Index row and watcher handover of the regular file now at `path`.
    fn take_in(&mut self, path: &[u8]) -> Result<()> {
        let Some(note) = self.note(path) else {
            return Ok(());
        };
        if !matches!(self.entry(path)?, Entry::File(_)) {
            return Ok(());
        }
        let full = self.repo.top().join(rel_path_of(path));
        let read = full
            .symlink_metadata()
            .and_then(|md| Ok((md, std::fs::read(&full)?)));
        let (md, bytes) = read.map_err(cannot("read a new file"))?;
        let hash = self.w.applied_file(note, &bytes, &md);
        self.hashes.insert(path.to_vec(), hash);
        Ok(())
    }

    /// Whether the commit changes what the index and the watcher cannot take over path by path.
    fn rediscover(&self) -> bool {
        self.plan.changes.iter().any(|c| {
            let link = [&c.old, &c.new].into_iter().flatten().any(|e| !e.is_file());
            self.cx.vault_path(&c.path).is_some() && (link || name(&c.path) == b".gitignore")
        }) || self.copies.iter().any(|p| !self.hashes.contains_key(p))
    }

    /// Settles the ids, now that the index knows every link again, and lists the events: computed
    /// from the commits, so a recovery reports what the interrupted run did, too.
    fn settle_ids(&mut self) -> Result<Vec<VaultEvent>> {
        let plan = self.plan;
        let mut events = Vec::new();
        for m in &plan.moves {
            let (Some(from), Some(to)) = (self.note(&m.from), self.note(&m.to)) else {
                continue;
            };
            let link = self.links(&m.to);
            if link && self.folder_link(m) {
                continue;
            }
            stored(self.w.move_live_id(from, to))?;
            if !link {
                stored(self.w.retire_live_id(from))?;
            }
            if self.w.admit(&[to]).is_err() {
                continue;
            }
            let kind = EventKind::Renamed {
                from: from.to_owned(),
            };
            let mut ev = VaultEvent::new(to, kind, Origin::External);
            ev.id = if link {
                stored(self.w.live_id(to))?
            } else {
                Some(stored(self.w.bind_note(to))?)
            };
            events.push(ev);
            let oid = |p: &[u8], new: bool| {
                let c = plan.change(p)?;
                let e = if new { &c.new } else { &c.old };
                e.as_ref().map(|e| &e.oid)
            };
            if !link && oid(&m.from, false) != oid(&m.to, true) {
                self.report(&m.to, EventKind::Modified, &mut events)?;
            }
        }
        let moved: HashSet<&RepoPath> = plan.moves.iter().flat_map(|m| [&m.from, &m.to]).collect();
        for c in plan.changes.iter().filter(|c| !moved.contains(&c.path)) {
            let file = |e: &&TreeEntry| e.is_file();
            match (c.old.as_ref(), c.new.as_ref().filter(file)) {
                (Some(old), None) if old.is_file() && c.new.is_none() => {
                    if let Some(path) = self.note(&c.path) {
                        let kind = EventKind::Deleted { replaced_by: None };
                        let mut ev = VaultEvent::new(path, kind, Origin::External);
                        ev.id = self.retired.get(&c.path).copied();
                        events.push(ev);
                    }
                }
                (None, Some(_)) => self.report(&c.path, EventKind::Created, &mut events)?,
                (Some(old), Some(new)) if !old.is_file() || old.oid != new.oid => {
                    self.report(&c.path, EventKind::Modified, &mut events)?;
                }
                _ => {}
            }
        }
        for i in 0..self.copies.len() {
            let path = self.copies[i].clone();
            if self.hashes.contains_key(&path) {
                self.report(&path, EventKind::Created, &mut events)?;
            }
        }
        Ok(events)
    }

    /// Binds the id of a new or changed file and lists its event.
    fn report(&mut self, path: &[u8], kind: EventKind, events: &mut Vec<VaultEvent>) -> Result<()> {
        if let Some(note) = self.note(path)
            && self.w.admit(&[note]).is_ok()
        {
            let mut ev = VaultEvent::new(note, kind, Origin::External);
            ev.id = Some(stored(self.w.bind_note(note))?);
            ev.hash = self.hashes.get(path).cloned();
            events.push(ev);
        }
        Ok(())
    }

    /// Syncs every folder whose entries changed, new folders' parents included.
    fn sync(&self) -> Result<()> {
        let mut paths: HashSet<PathBuf> = HashSet::new();
        for path in self
            .plan
            .changes
            .iter()
            .map(|c| &c.path)
            .chain(&self.copies)
        {
            let rel = rel_path_of(path);
            for p in rel.ancestors().filter(|p| !p.as_os_str().is_empty()) {
                if !paths.insert(p.to_path_buf()) {
                    break;
                }
            }
        }
        disk::sync_folders(self.repo.top(), paths.iter().map(PathBuf::as_path))
            .map_err(cannot("sync a folder"))
    }

    /// The git index after the apply, beside the current one: the changed paths as in the commit,
    /// all others as they are staged now.
    fn build_index(&self) -> Result<PathBuf> {
        let index = self.staging.join("index");
        let what = cannot("copy the git index");
        for old in [index.clone(), self.staging.join("index.lock")] {
            match std::fs::remove_file(old) {
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(what(e)),
                _ => {}
            }
        }
        if exists(&self.repo.index)? {
            std::fs::copy(&self.repo.index, &index).map_err(&what)?;
            // Git tells from the index's time which files may have changed since unnoticed.
            let time = self.repo.index.metadata().and_then(|m| m.modified());
            let file = File::options().write(true).open(&index).map_err(&what)?;
            file.set_modified(time.map_err(&what)?).map_err(&what)?;
        }
        let at = index
            .to_str()
            .ok_or_else(|| fatal("the git directory's path is not UTF-8"))?;
        let git = self.repo.git.with_env("GIT_INDEX_FILE", at);
        let zeros = "0".repeat(self.marker.target.len());
        let mut lines = Vec::new();
        // Removals first: a removed file can be a folder now.
        for c in self.plan.changes.iter().filter(|c| c.new.is_none()) {
            lines.extend_from_slice(format!("0 {zeros}\t").as_bytes());
            lines.extend_from_slice(&c.path);
            lines.push(0);
        }
        for c in &self.plan.changes {
            if let Some(e) = &c.new {
                lines.extend_from_slice(format!("{:06o} {}\t", e.mode, e.oid).as_bytes());
                lines.extend_from_slice(&c.path);
                lines.push(0);
            }
        }
        git.run(&["update-index", "-z", "--index-info"], &lines)?;
        // Exit status 1: other files have edits.
        git.run_allowing(&["update-index", "-q", "--refresh"], b"", &[1])?;
        File::open(&index)
            .and_then(|f| f.sync_all())
            .map_err(&what)?;
        Ok(index)
    }
}

/// Points of the transaction, in order; the tests stop at one or take times.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Marker,
    Lock,
    Checked,
    /// A file is moved, its id not yet.
    MovedFile,
    Moved,
    Removed,
    /// A file or link is in place, its index row not yet.
    WroteFile,
    Written,
    Indexed,
    Bound,
    Synced,
    IndexBuilt,
    RefMoved,
    IndexPlaced,
}

#[cfg(not(test))]
#[inline]
fn reached(_: Step) -> Result<()> {
    Ok(())
}

/// Whether the run was stopped as if killed, so nothing may be tidied.
#[cfg(not(test))]
#[inline]
fn killed() -> bool {
    false
}

#[cfg(test)]
use tests::{killed, reached};

#[cfg(test)]
#[path = "vault_apply_tests.rs"]
mod tests;
