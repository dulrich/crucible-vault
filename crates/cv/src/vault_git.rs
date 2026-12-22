//! Git side of the vault sync (plan `multi-host-replica`): `cv vault merge <commit>` builds the
//! merge of `HEAD` and the hub's commit without touching a ref, the index or the work tree. `cv
//! vault apply <commit>` is a request to the daemon; its engine is [`crate::vault_apply`].
//!
//! - [`Git`]: the subprocess runner. Output is parsed from `-z` plumbing only, paths are bytes,
//!   and an error names the subcommand, the exit status or a count, never git's own words, which
//!   can hold note paths.
//! - [`Git::tree`], [`changes`], [`Git::moves`]: what is in a commit, what differs between two,
//!   and which files moved. Shared by the merge and the apply.
//! - [`merge`]: the merge. Notes changed on both sides go through [`cv_note::merge_note`]; what a
//!   merged file cannot hold is saved beside it as a conflict copy.
//!
//! The tree merge follows files, not paths: a file of the merge base is looked up on each side at
//! its own path or where it moved to. Two files that end at one path merge as if both hosts had
//! created it.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::io::Write as _;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use chrono::{DateTime, FixedOffset};
use cv_actions::vault::{day_folder_of, folder_key};
use cv_note::{FrontmatterDoc, JsValue, NoteKind, Overlap, is_blank, js_text, merge_lines};
use cv_protocol::client::{ClientError, RpcClient};
use cv_protocol::{VaultApplyParams, VaultApplyResult, error_codes, methods};

use crate::config::Config;
use crate::note_facts::CONFLICT_KEY;

/// Usage line(s) for `cv --help`.
pub const USAGE: &str = "  cv vault merge <commit>          daemon-free: merge HEAD of the vault's repository with the hub's <commit>\n                   and print the resulting commit id; no ref, index or file changes\n                   exit: 0 done, 1 fatal, 2 usage, 3 conflicts outside the vault, 75 busy git lock (try later)\n  cv vault apply <commit>          through the daemon: move the vault and its repository from HEAD to\n                   <commit>, which has to descend from it; prints nothing on stdout\n                   exit: 0 applied or already there, 1 fatal or refused, 2 usage, 75 not now (try later)\n";

/// Similarity from which git pairs a deleted and an added file as a move.
const SIMILARITY: &str = "-M50%";
/// Files per commit up to which git compares contents to find moves (exact ones are always found).
const RENAME_LIMIT: &str = "-l4000";
/// Longest file name a conflict copy may have, in bytes.
const NAME_MAX: usize = 255;

/// Environment that would point git at another repository, index or configuration.
const GIT_ENV: [&str; 20] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CEILING_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_CONFIG",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_PARAMETERS",
    "GIT_DIR",
    "GIT_GLOB_PATHSPECS",
    "GIT_GRAFT_FILE",
    "GIT_ICASE_PATHSPECS",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_NAMESPACE",
    "GIT_NOGLOB_PATHSPECS",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_OBJECT_DIRECTORY",
    "GIT_PREFIX",
    "GIT_REPLACE_REF_BASE",
    "GIT_SHALLOW_FILE",
    "GIT_WORK_TREE",
];

/// Why a vault git operation stopped. No variant carries a path or git's own output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VaultGitError {
    /// This many files outside the vault directory changed on both sides and do not merge.
    OutsideConflicts(usize),
    /// Another process holds a git lock file; nothing changed.
    Busy,
    /// Anything else.
    Fatal(String),
}

impl VaultGitError {
    /// The exit code of `cv vault …` for this error.
    #[must_use]
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Fatal(_) => 1,
            Self::OutsideConflicts(_) => 3,
            Self::Busy => 75,
        }
    }
}

impl fmt::Display for VaultGitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutsideConflicts(n) => write!(f, "{n} conflicts outside the vault"),
            Self::Busy => f.write_str("another process holds a git lock"),
            Self::Fatal(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for VaultGitError {}

type Result<T> = std::result::Result<T, VaultGitError>;

fn fatal(m: impl Into<String>) -> VaultGitError {
    VaultGitError::Fatal(m.into())
}

/// A repository path: bytes, `/`-separated, relative to the top of the work tree.
pub type RepoPath = Vec<u8>;

/// One file of a tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    /// The git mode: [`TreeEntry::FILE`], [`TreeEntry::EXECUTABLE`], [`TreeEntry::SYMLINK`] or a
    /// submodule's.
    pub mode: u32,
    /// The object id in hex.
    pub oid: String,
}

impl TreeEntry {
    pub const FILE: u32 = 0o100_644;
    pub const EXECUTABLE: u32 = 0o100_755;
    pub const SYMLINK: u32 = 0o120_000;

    /// A regular file, not a symlink or submodule.
    #[must_use]
    pub fn is_file(&self) -> bool {
        self.mode & 0o170_000 == 0o100_000
    }
}

/// Every file of a commit.
pub type Tree = BTreeMap<RepoPath, TreeEntry>;

/// A path whose entry differs between two trees; `None` is an absent file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub path: RepoPath,
    pub old: Option<TreeEntry>,
    pub new: Option<TreeEntry>,
}

/// The paths that differ between two trees, in path order.
#[must_use]
pub fn changes(old: &Tree, new: &Tree) -> Vec<Change> {
    let paths: BTreeSet<&RepoPath> = old.keys().chain(new.keys()).collect();
    paths
        .into_iter()
        .filter(|p| old.get(*p) != new.get(*p))
        .map(|p| Change {
            path: p.clone(),
            old: old.get(p).cloned(),
            new: new.get(p).cloned(),
        })
        .collect()
}

/// A file that is at `from` in the older commit and at `to` in the newer one, and at neither path
/// in the other. Its content may have changed too.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Move {
    pub from: RepoPath,
    pub to: RepoPath,
}

/// What git printed and how it ended.
pub(crate) struct Output {
    pub(crate) code: i32,
    pub(crate) stdout: Vec<u8>,
}

/// Runs git in one repository.
#[derive(Debug, Clone)]
pub struct Git {
    dir: PathBuf,
    env: Vec<(&'static str, String)>,
}

impl Git {
    /// Git in the repository that holds `dir`.
    #[must_use]
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            env: Vec::new(),
        }
    }

    /// The same repository with one more environment variable.
    #[must_use]
    pub fn with_env(&self, key: &'static str, value: impl Into<String>) -> Self {
        let mut git = self.clone();
        git.env.push((key, value.into()));
        git
    }

    /// The repository that holds the directory `vault`, at its top, and the vault's path in it
    /// (empty when the vault is the whole repository).
    pub fn open(vault: &Path) -> Result<(Self, RepoPath)> {
        use std::os::unix::ffi::OsStringExt as _;
        let line = |mut out: Vec<u8>| {
            if out.last() == Some(&b'\n') {
                out.pop();
            }
            out
        };
        let git = Self::new(vault);
        let top = line(git.run(&["rev-parse", "--show-toplevel"], b"")?);
        let mut prefix = line(git.run(&["rev-parse", "--show-prefix"], b"")?);
        if prefix.last() == Some(&b'/') {
            prefix.pop();
        }
        if top.is_empty() {
            return Err(fatal("the vault is not in a git work tree"));
        }
        let top = PathBuf::from(std::ffi::OsString::from_vec(top));
        Ok((Self::new(top), prefix))
    }

    /// The directory git runs in: the top of the work tree after [`Self::open`].
    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    /// Runs `git <args>` with `input` on stdin; a non-zero exit is an error.
    pub fn run(&self, args: &[&str], input: &[u8]) -> Result<Vec<u8>> {
        self.run_allowing(args, input, &[]).map(|o| o.stdout)
    }

    /// [`Self::run`] where the exit codes in `allowed` are answers too.
    pub(crate) fn run_allowing(
        &self,
        args: &[&str],
        input: &[u8],
        allowed: &[i32],
    ) -> Result<Output> {
        let name = args.first().copied().unwrap_or("");
        let failed = |what: &str| fatal(format!("git {name}: {what}"));
        let mut cmd = Command::new("git");
        for var in GIT_ENV {
            cmd.env_remove(var);
        }
        let mut child = cmd
            .arg("-C")
            .arg(&self.dir)
            .arg("--literal-pathspecs")
            .args(args)
            .env("LC_ALL", "C")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .envs(self.env.iter().map(|(k, v)| (*k, v.as_str())))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| failed(&format!("cannot start ({})", e.kind())))?;
        let stdin = child.stdin.take();
        let out = std::thread::scope(|s| {
            // Written beside the read, or both processes could wait on full pipes. A git that
            // exits early closes the pipe; its exit status tells why.
            s.spawn(move || stdin.map(|mut p| p.write_all(input)));
            child.wait_with_output()
        })
        .map_err(|e| failed(&format!("cannot read its output ({})", e.kind())))?;
        match out.status.code() {
            Some(code) if code == 0 || allowed.contains(&code) => Ok(Output {
                code,
                stdout: out.stdout,
            }),
            _ if holds_lock(&out.stderr) => Err(VaultGitError::Busy),
            Some(code) => Err(failed(&format!("exit status {code}"))),
            None => Err(failed("killed by a signal")),
        }
    }

    /// One object id printed by git.
    fn oid(&self, args: &[&str], input: &[u8]) -> Result<String> {
        let out = self.run(args, input)?;
        let id = String::from_utf8_lossy(&out).trim().to_owned();
        if id.len() >= 40 && id.bytes().all(|b| b.is_ascii_hexdigit()) {
            Ok(id)
        } else {
            Err(unexpected(args[0]))
        }
    }

    /// The commit id `rev` names.
    pub fn commit(&self, rev: &str) -> Result<String> {
        if rev.starts_with('-') {
            return Err(fatal("not a commit"));
        }
        self.oid(
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{rev}^{{commit}}"),
            ],
            b"",
        )
    }

    /// The best common ancestors of two commits.
    pub fn merge_bases(&self, a: &str, b: &str) -> Result<Vec<String>> {
        let out = self.run_allowing(&["merge-base", "--all", a, b], b"", &[1])?;
        if out.code == 1 {
            return Ok(Vec::new());
        }
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_owned)
            .collect())
    }

    /// Every file of `commit`.
    pub fn tree(&self, commit: &str) -> Result<Tree> {
        let out = self.run(&["ls-tree", "-r", "-z", "--full-tree", commit], b"")?;
        records(&out)
            .map(|r| {
                // `<mode> <type> <oid>\t<path>`
                let tab = r.iter().position(|b| *b == b'\t')?;
                let meta = std::str::from_utf8(&r[..tab]).ok()?;
                let mut meta = meta.split(' ');
                let mode = u32::from_str_radix(meta.next()?, 8).ok()?;
                let oid = meta.nth(1)?.to_owned();
                Some((r[tab + 1..].to_vec(), TreeEntry { mode, oid }))
            })
            .collect::<Option<Tree>>()
            .ok_or_else(|| unexpected("ls-tree"))
    }

    /// The contents of `oids`, in order, through one process.
    pub fn read_blobs(&self, oids: &[&str]) -> Result<Vec<Vec<u8>>> {
        if oids.is_empty() {
            return Ok(Vec::new());
        }
        let bad = || unexpected("cat-file");
        let out = self.run(
            &["cat-file", "--batch"],
            format!("{}\n", oids.join("\n")).as_bytes(),
        )?;
        let mut rest = out.as_slice();
        let mut blobs = Vec::with_capacity(oids.len());
        for _ in oids {
            // `<oid> blob <size>\n<content>\n`
            let nl = rest.iter().position(|b| *b == b'\n').ok_or_else(bad)?;
            let head = std::str::from_utf8(&rest[..nl]).map_err(|_| bad())?;
            let size = match head.split(' ').collect::<Vec<_>>()[..] {
                [_, "blob", size] => size.parse::<usize>().map_err(|_| bad())?,
                _ => return Err(bad()),
            };
            rest = &rest[nl + 1..];
            if rest.len() <= size {
                return Err(bad());
            }
            blobs.push(rest[..size].to_vec());
            rest = &rest[size + 1..];
        }
        Ok(blobs)
    }

    /// Splits `oids` into runs of consecutive blobs of at most `limit` bytes together (a larger
    /// one stands alone), each for one [`Self::read_blobs`].
    pub(crate) fn blob_batches(&self, oids: &[&str], limit: usize) -> Result<Vec<Range<usize>>> {
        if oids.is_empty() {
            return Ok(Vec::new());
        }
        let out = self.run(
            &["cat-file", "--batch-check"],
            format!("{}\n", oids.join("\n")).as_bytes(),
        )?;
        // `<oid> blob <size>`
        let sizes = String::from_utf8_lossy(&out)
            .lines()
            .map(|l| match l.split(' ').collect::<Vec<_>>()[..] {
                [_, "blob", size] => size.parse::<usize>().ok(),
                _ => None,
            })
            .collect::<Option<Vec<usize>>>()
            .filter(|s| s.len() == oids.len())
            .ok_or_else(|| unexpected("cat-file"))?;
        let mut batches = Vec::new();
        let (mut start, mut sum) = (0, 0);
        for (i, size) in sizes.into_iter().enumerate() {
            if i > start && sum + size > limit {
                batches.push(start..i);
                (start, sum) = (i, 0);
            }
            sum += size;
        }
        batches.push(start..oids.len());
        Ok(batches)
    }

    /// Stores `content` as a blob, byte for byte.
    pub fn write_blob(&self, content: &[u8]) -> Result<String> {
        self.oid(&["hash-object", "-w", "--no-filters", "--stdin"], content)
    }

    /// Stores `tree` through a temporary index outside the repository.
    pub fn write_tree(&self, tree: &Tree) -> Result<String> {
        let dir = TempDir::create()?;
        let index = dir.0.join("index");
        let git = self.with_env("GIT_INDEX_FILE", index.to_string_lossy());
        let mut lines = Vec::new();
        for (path, e) in tree {
            lines.extend_from_slice(format!("{:06o} {}\t", e.mode, e.oid).as_bytes());
            lines.extend_from_slice(path);
            lines.push(0);
        }
        git.run(&["update-index", "-z", "--index-info"], &lines)?;
        git.oid(&["write-tree"], b"")
    }

    /// The files that moved between two commits, sorted by source.
    ///
    /// Git records no moves, so its detection runs on every non-merge commit of `from..to` by
    /// itself, where few files change at once, and the steps are chained in topological order
    /// (`a → b`, `b → c` gives `a → c`). A chain counts only if the end trees agree: its source is
    /// in `from` and gone in `to`, its destination new in `to`. Two notes whose `source` or
    /// `post-id` are filled in and differ are never a move. The history between the commits may
    /// hold merges; a move made by a merge commit itself is not seen.
    pub fn moves(&self, from: &str, to: &str) -> Result<Vec<Move>> {
        let (old, new) = (self.tree(from)?, self.tree(to)?);
        self.moves_between(from, &old, to, &new)
    }

    /// [`Self::moves`] when the caller holds both trees.
    pub fn moves_between(&self, from: &str, old: &Tree, to: &str, new: &Tree) -> Result<Vec<Move>> {
        let range = format!("{from}..{to}");
        let commits = self.run(
            &[
                "rev-list",
                "--topo-order",
                "--reverse",
                "--no-merges",
                &range,
            ],
            b"",
        )?;
        if commits.is_empty() {
            return Ok(Vec::new());
        }
        let out = self.run(
            &[
                "diff-tree",
                "--stdin",
                "-r",
                "-z",
                "--raw",
                "--no-abbrev",
                SIMILARITY,
                RENAME_LIMIT,
                "--diff-filter=R",
            ],
            &commits,
        )?;
        let steps = parse_renames(&out).ok_or_else(|| unexpected("diff-tree"))?;
        let steps = self.same_notes(steps)?;

        // The current end of each chain, the latest last.
        let mut chains: Vec<Rename> = Vec::new();
        for s in steps {
            let mut extends = false;
            for c in chains.iter_mut().filter(|c| c.to == s.from) {
                c.to.clone_from(&s.to);
                extends = true;
            }
            if !extends || old.contains_key(&s.from) {
                chains.push(s);
            }
        }
        let ends = chains
            .into_iter()
            .filter(|c| !new.contains_key(&c.from) && !old.contains_key(&c.to))
            .filter_map(|c| {
                Some(Rename {
                    old: old.get(&c.from)?.clone(),
                    new: new.get(&c.to)?.clone(),
                    ..c
                })
            })
            .collect();
        let mut moves: Vec<Move> = Vec::new();
        for c in self.same_notes(ends)?.into_iter().rev() {
            if !moves.iter().any(|m| m.from == c.from || m.to == c.to) {
                moves.push(Move {
                    from: c.from,
                    to: c.to,
                });
            }
        }
        moves.sort();
        Ok(moves)
    }

    /// [`Self::moves_between`] for bringing a checkout of `head` to its descendant `target`.
    ///
    /// When both sides moved the same file, the merge ends at one side's path and no single
    /// commit shows the step from the other's. So when `target` is the merge of `head` and one
    /// other commit, their moves since the merge base are joined too: `a → l` in `head` and
    /// `a → h` in the other give `l → h`.
    pub fn moves_for_apply(
        &self,
        head: &str,
        old: &Tree,
        target: &str,
        new: &Tree,
    ) -> Result<Vec<Move>> {
        let mut moves = self.moves_between(head, old, target, new)?;
        let line = self.run(&["rev-list", "--parents", "-n", "1", target], b"")?;
        let line = String::from_utf8_lossy(&line);
        let other = match line.split_whitespace().collect::<Vec<_>>()[..] {
            [_, a, b] if a == head => b,
            [_, a, b] if b == head => a,
            _ => return Ok(moves),
        };
        let bases = self.merge_bases(head, other)?;
        let [base] = bases.as_slice() else {
            return Ok(moves);
        };
        let (base_tree, other_tree) = (self.tree(base)?, self.tree(other)?);
        let here = self.moves_between(base, &base_tree, head, old)?;
        let there = self.moves_between(base, &base_tree, other, &other_tree)?;
        let there: HashMap<RepoPath, RepoPath> =
            there.into_iter().map(|m| (m.from, m.to)).collect();
        let joined = here
            .into_iter()
            .filter_map(|m| {
                let (from, to) = (m.to, there.get(&m.from)?.clone());
                if new.contains_key(&from) || old.contains_key(&to) {
                    return None;
                }
                let (old, new) = (old.get(&from)?.clone(), new.get(&to)?.clone());
                (old.is_file() == new.is_file()).then_some(Rename { from, to, old, new })
            })
            .collect();
        for j in self.same_notes(joined)? {
            moves.retain(|m| m.from != j.from && m.to != j.to);
            moves.push(Move {
                from: j.from,
                to: j.to,
            });
        }
        moves.sort();
        Ok(moves)
    }

    /// Drops the pairs of notes that name different origins.
    fn same_notes(&self, pairs: Vec<Rename>) -> Result<Vec<Rename>> {
        let compared = |r: &Rename| {
            is_note(&r.from)
                && is_note(&r.to)
                && r.old.is_file()
                && r.new.is_file()
                && r.old.oid != r.new.oid
        };
        let oids: Vec<&str> = pairs
            .iter()
            .filter(|r| compared(r))
            .flat_map(|r| [r.old.oid.as_str(), r.new.oid.as_str()])
            .collect();
        let mut blobs = self.read_blobs(&oids)?.into_iter();
        let mut out = Vec::with_capacity(pairs.len());
        for r in pairs {
            if compared(&r) {
                let (a, b) = (blobs.next(), blobs.next());
                if differing_origin(&a.unwrap_or_default(), &b.unwrap_or_default()) {
                    continue;
                }
            }
            out.push(r);
        }
        Ok(out)
    }
}

pub(crate) fn unexpected(name: &str) -> VaultGitError {
    fatal(format!("git {name}: unexpected output"))
}

/// Whether git's message (in the C locale) says that a lock file exists already.
fn holds_lock(stderr: &[u8]) -> bool {
    let text = String::from_utf8_lossy(stderr);
    text.contains(".lock': File exists") || text.contains("Another git process seems to be running")
}

/// The NUL-terminated records of `-z` output.
pub(crate) fn records(out: &[u8]) -> impl Iterator<Item = &[u8]> {
    out.split(|b| *b == 0).filter(|r| !r.is_empty())
}

/// One rename git saw in one commit, or a chain of them.
struct Rename {
    from: RepoPath,
    to: RepoPath,
    old: TreeEntry,
    new: TreeEntry,
}

/// `diff-tree --stdin -z --raw` with renames only: a commit id, then per rename
/// `:<mode> <mode> <oid> <oid> R<score>`, the source and the destination.
fn parse_renames(out: &[u8]) -> Option<Vec<Rename>> {
    let mut fields = records(out);
    let mut renames = Vec::new();
    while let Some(f) = fields.next() {
        let Some(meta) = f.strip_prefix(b":") else {
            continue;
        };
        let mut meta = std::str::from_utf8(meta).ok()?.split(' ');
        let mode = |m: Option<&str>| u32::from_str_radix(m?, 8).ok();
        let (old_mode, new_mode) = (mode(meta.next())?, mode(meta.next())?);
        let (old, new) = (meta.next()?.to_owned(), meta.next()?.to_owned());
        renames.push(Rename {
            old: TreeEntry {
                mode: old_mode,
                oid: old,
            },
            new: TreeEntry {
                mode: new_mode,
                oid: new,
            },
            from: fields.next()?.to_vec(),
            to: fields.next()?.to_vec(),
        });
    }
    Some(renames)
}

/// Whether two notes have a filled-in `source` or `post-id` each, and not the same.
fn differing_origin(a: &[u8], b: &[u8]) -> bool {
    let doc = |t: &[u8]| FrontmatterDoc::new(String::from_utf8_lossy(t));
    let (a, b) = (doc(a), doc(b));
    let filled = |d: &FrontmatterDoc, key| {
        let v = d.get(key).ok().flatten().filter(|v| !is_blank(v))?;
        Some(js_text(&v).trim().to_owned())
    };
    ["source", "post-id"]
        .into_iter()
        .any(|key| matches!((filled(&a, key), filled(&b, key)), (Some(x), Some(y)) if x != y))
}

/// A private temporary directory, removed when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn create() -> Result<Self> {
        use std::os::unix::fs::DirBuilderExt as _;
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let mut last = std::io::ErrorKind::AlreadyExists;
        // A killed run can leave a name behind that a later process id repeats.
        for _ in 0..100 {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("cv-vault-git-{}-{n}", std::process::id()));
            match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => return Ok(Self(dir)),
                Err(e) => last = e.kind(),
            }
            if last != std::io::ErrorKind::AlreadyExists {
                break;
            }
        }
        Err(fatal(format!(
            "cannot create a temporary directory ({last})"
        )))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// What a merge needs besides the two commits.
#[derive(Debug, Clone)]
pub struct MergeContext {
    /// The vault's path in the repository, without a trailing slash; empty for the whole of it.
    pub vault_dir: RepoPath,
    /// The vault folders whose notes are period notes ([`period_folders`]).
    pub period_folders: Vec<String>,
    /// The machine named in conflict copies ([`short_host`]).
    pub host: String,
    /// The time named in conflict copies, and the date of the commit.
    pub time: DateTime<FixedOffset>,
}

impl MergeContext {
    /// `path` relative to the vault; `None` outside it.
    pub(crate) fn vault_path<'p>(&self, path: &'p [u8]) -> Option<&'p [u8]> {
        if self.vault_dir.is_empty() {
            return Some(path);
        }
        path.strip_prefix(self.vault_dir.as_slice())?
            .strip_prefix(b"/")
    }

    /// The local text with `conflict-of` pointing at the note that stayed.
    pub(crate) fn linked_copy(&self, text: String, of: &[u8]) -> String {
        let inside = self.vault_path(of).unwrap_or(of);
        let link = cv_text::wikilink::link_to(&String::from_utf8_lossy(inside));
        let link = JsValue::Str(link);
        let mut doc = FrontmatterDoc::new(text.as_str());
        if doc.set(CONFLICT_KEY, &link).is_ok() {
            return doc.into_text();
        }
        let mut block = FrontmatterDoc::new("");
        // An empty text always takes a new block.
        let _ = block.set(CONFLICT_KEY, &link);
        block.into_text() + &text
    }

    /// The first path `<stem> (conflict <host> <time>)<ext>` beside `path` that is `free`.
    pub(crate) fn copy_path(&self, path: &[u8], free: impl Fn(&[u8]) -> bool) -> RepoPath {
        let file = name(path);
        // A dot far from the end is a full stop, not an extension.
        let dot = file
            .iter()
            .rposition(|b| *b == b'.')
            .filter(|i| *i > 0 && file.len() - i <= 16);
        let (stem, ext) = file.split_at(dot.unwrap_or(file.len()));
        let time = self.time.format("%Y-%m-%d %H%M");
        let mut n = 1;
        loop {
            let number = if n == 1 {
                String::new()
            } else {
                format!(" {n}")
            };
            let mark = format!(" (conflict {} {time}{number})", self.host);
            let room = NAME_MAX.saturating_sub(mark.len() + ext.len());
            let mut out = parent(path).map_or_else(Vec::new, |d| [d, b"/"].concat());
            out.extend_from_slice(shorten(stem, room));
            out.extend_from_slice(mark.as_bytes());
            out.extend_from_slice(ext);
            if free(&out) {
                return out;
            }
            n += 1;
        }
    }
}

/// The outcome of [`merge`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Merged {
    /// The commit that holds both sides: a new merge commit, or one of the two.
    pub commit: String,
    /// Files that differ from `HEAD`, conflict copies not counted; 0 without a new commit.
    pub files: usize,
    /// Conflict copies written.
    pub copies: usize,
}

/// Merges `HEAD` (the local side) with `hub`. Writes objects only: no ref, index or file changes.
pub fn merge(git: &Git, hub: &str, cx: &MergeContext) -> Result<Merged> {
    let (head, hub) = (git.commit("HEAD")?, git.commit(hub)?);
    let done = |commit: &str| {
        Ok(Merged {
            commit: commit.to_owned(),
            files: 0,
            copies: 0,
        })
    };
    let bases = git.merge_bases(&head, &hub)?;
    let base = match bases.as_slice() {
        [] => return Err(fatal("the two commits have no common ancestor")),
        [b] if *b == hub => return done(&head),
        [b] if *b == head => return done(&hub),
        [b] => b,
        more => {
            return Err(fatal(format!(
                "the two commits have {} merge bases",
                more.len()
            )));
        }
    };
    let trees = Trees {
        base: git.tree(base)?,
        hub: git.tree(&hub)?,
        local: git.tree(&head)?,
    };
    let hub_moves = git.moves_between(base, &trees.base, &hub, &trees.hub)?;
    let local_moves = git.moves_between(base, &trees.base, &head, &trees.local)?;
    let mut m = TreeMerge {
        git,
        cx,
        blobs: HashMap::new(),
        tree: BTreeMap::new(),
        copies: Vec::new(),
        outside: 0,
    };
    m.place(&trees, &hub_moves, &local_moves)?;
    let (tree, files, copies) = m.finish(&trees.local)?;

    let date = cx.time.format("@%s %z").to_string();
    let commit = git
        .with_env("GIT_AUTHOR_DATE", date.as_str())
        .with_env("GIT_COMMITTER_DATE", date)
        .oid(
            &[
                "commit-tree",
                &git.write_tree(&tree)?,
                "-p",
                &head,
                "-p",
                &hub,
                "-m",
                &format!("vault: merge hub changes ({files} files, {copies} conflict copies)"),
            ],
            b"",
        )?;
    Ok(Merged {
        commit,
        files,
        copies,
    })
}

struct Trees {
    base: Tree,
    hub: Tree,
    local: Tree,
}

/// One file followed through the three trees: its path and entry in each.
#[derive(Default)]
struct File<'t> {
    base: Option<(&'t RepoPath, &'t TreeEntry)>,
    hub: Option<(&'t RepoPath, &'t TreeEntry)>,
    local: Option<(&'t RepoPath, &'t TreeEntry)>,
}

/// A file of the merged tree.
struct Placed {
    entry: TreeEntry,
    /// The hub has this file at this path.
    hub: bool,
}

/// A conflict copy to be named once every other path is known.
struct Copy {
    /// The path it is named after and put beside.
    beside: RepoPath,
    /// The merged path of the file that stayed.
    of: RepoPath,
    entry: TreeEntry,
}

/// The entry of a merged file, and whether the local version needs a copy (or, outside the vault,
/// is a conflict).
type Settled = (TreeEntry, bool);

struct TreeMerge<'a> {
    git: &'a Git,
    cx: &'a MergeContext,
    /// Contents by object id, read ahead in batches.
    blobs: HashMap<String, Vec<u8>>,
    tree: BTreeMap<RepoPath, Placed>,
    copies: Vec<Copy>,
    /// Conflicts outside the vault.
    outside: usize,
}

impl TreeMerge<'_> {
    /// Puts every file of the three trees at its merged path.
    fn place(&mut self, t: &Trees, hub_moves: &[Move], local_moves: &[Move]) -> Result<()> {
        let files = follow(t, hub_moves, local_moves);
        let both_changed = files.iter().filter_map(|f| match (f.base, f.hub, f.local) {
            (Some(b), Some(h), Some(l)) if h.1 != l.1 && b.1 != h.1 && b.1 != l.1 => {
                Some([b.1, h.1, l.1])
            }
            _ => None,
        });
        self.read_ahead(both_changed.flatten())?;

        let mut second: Vec<(RepoPath, Placed)> = Vec::new();
        for f in files {
            let Some((path, entry)) = self.settle(&f)? else {
                continue;
            };
            let placed = Placed {
                entry,
                hub: f.hub.is_some_and(|(p, _)| *p == path),
            };
            match self.tree.remove(&path) {
                None => {
                    self.tree.insert(path, placed);
                }
                // At most two files meet at a path: one there on the hub, one there locally.
                Some(other) if other.hub => {
                    self.tree.insert(path.clone(), other);
                    second.push((path, placed));
                }
                Some(other) => {
                    self.tree.insert(path.clone(), placed);
                    second.push((path, other));
                }
            }
        }
        let meeting: Vec<TreeEntry> = second
            .iter()
            .flat_map(|(p, l)| [self.tree[p].entry.clone(), l.entry.clone()])
            .collect();
        self.read_ahead(meeting.iter())?;
        for (path, l) in second {
            let h = self.tree[&path].entry.clone();
            let (entry, copy) = self.merge_entry(&path, None, &h, &l.entry)?;
            self.tree.insert(path.clone(), Placed { entry, hub: true });
            if copy {
                self.conflict(&path, &path, l.entry);
            }
        }
        self.part_files_from_directories();
        Ok(())
    }

    /// The merged path and entry of one file; `None` when it is deleted.
    fn settle(&mut self, f: &File<'_>) -> Result<Option<(RepoPath, TreeEntry)>> {
        let (h, l) = match (f.hub, f.local) {
            (Some(h), Some(l)) => (h, l),
            (None, None) => return Ok(None),
            (Some(one), None) | (None, Some(one)) => {
                // New on one side, or deleted on the other: a change, a move included, keeps it.
                if f.base == Some(one) {
                    return Ok(None);
                }
                if f.base.is_some() && !self.in_vault(one.0) {
                    self.outside += 1;
                }
                return Ok(Some((one.0.clone(), one.1.clone())));
            }
        };
        let base_path = f.base.map(|b| b.0);
        let path = if base_path == Some(h.0) { l.0 } else { h.0 };
        if !self.in_vault(path) && h.0 != l.0 && base_path != Some(h.0) && base_path != Some(l.0) {
            self.outside += 1;
        }
        let (entry, copy) = self.merge_entry(path, f.base.map(|b| b.1), h.1, l.1)?;
        if copy {
            self.conflict(path, path, l.1.clone());
        }
        Ok(Some((path.clone(), entry)))
    }

    /// Three-way merge of one entry whose merged path is `path`.
    fn merge_entry(
        &mut self,
        path: &RepoPath,
        base: Option<&TreeEntry>,
        hub: &TreeEntry,
        local: &TreeEntry,
    ) -> Result<Settled> {
        if hub == local || base == Some(local) {
            return Ok((hub.clone(), false));
        }
        if base == Some(hub) {
            return Ok((local.clone(), false));
        }
        if !hub.is_file() || !local.is_file() {
            return Ok((hub.clone(), true));
        }
        let base = base.filter(|b| b.is_file());
        let mode = match base {
            Some(b) if b.mode == hub.mode => local.mode,
            _ => hub.mode,
        };
        let (oid, copy) = if hub.oid == local.oid || base.is_some_and(|b| b.oid == local.oid) {
            (hub.oid.clone(), false)
        } else if base.is_some_and(|b| b.oid == hub.oid) {
            (local.oid.clone(), false)
        } else {
            match self.merge_text(path, base, hub, local)? {
                Some((text, copy)) => (self.write(text.into_bytes())?, copy),
                None => (hub.oid.clone(), true),
            }
        };
        Ok((TreeEntry { mode, oid }, copy))
    }

    /// The merged text and whether the local one needs a copy; `None` when the contents are not
    /// text or do not merge.
    fn merge_text(
        &mut self,
        path: &RepoPath,
        base: Option<&TreeEntry>,
        hub: &TreeEntry,
        local: &TreeEntry,
    ) -> Result<Option<(String, bool)>> {
        let note = self.in_vault(path) && is_note(path);
        let (h, l) = (self.read(&hub.oid)?, self.read(&local.oid)?);
        let b = base.map(|b| self.read(&b.oid)).transpose()?;
        let text = |bytes: Vec<u8>| {
            String::from_utf8(bytes)
                .ok()
                .filter(|t| note || !t.contains('\0'))
        };
        let (Some(h), Some(l)) = (text(h), text(l)) else {
            return Ok(None);
        };
        // An ancestor that is not text is no help: the two sides count as created apart.
        let b = b.and_then(text);
        if !note {
            let merged = b.and_then(|b| merge_lines(&b, &h, &l, Overlap::Refuse));
            return Ok(merged.map(|t| (t, false)));
        }
        let m = cv_note::merge_note(b.as_deref(), &h, &l, self.note_kind(path));
        Ok(Some((m.text, m.copy_local)))
    }

    /// Where one side has a file and the other a directory, the hub's stays and the local file
    /// moves aside.
    fn part_files_from_directories(&mut self) {
        let mut aside: BTreeMap<RepoPath, RepoPath> = BTreeMap::new();
        for (path, placed) in &self.tree {
            for dir in parents(path) {
                match self.tree.get(dir) {
                    Some(file) if file.hub => {
                        aside.insert(path.clone(), dir.to_vec());
                    }
                    Some(_) => {
                        debug_assert!(placed.hub);
                        aside.insert(dir.to_vec(), dir.to_vec());
                    }
                    None => {}
                }
            }
        }
        for (path, file) in aside {
            if let Some(p) = self.tree.remove(&path) {
                // A file from inside the lost directory goes beside the file that took its place.
                let mut beside = parent(&file).map_or_else(Vec::new, |d| [d, b"/"].concat());
                beside.extend_from_slice(name(&path));
                self.conflict(&beside, &file, p.entry);
            }
        }
    }

    /// A local version that could not be merged: a conflict copy, or outside the vault a conflict.
    fn conflict(&mut self, beside: &RepoPath, of: &RepoPath, entry: TreeEntry) {
        if self.in_vault(beside) {
            self.copies.push(Copy {
                beside: beside.clone(),
                of: of.clone(),
                entry,
            });
        } else {
            self.outside += 1;
        }
    }

    /// Names and writes the conflict copies; the merged tree, its number of files that differ from
    /// `local` without the copies, and the number of copies.
    fn finish(mut self, local: &Tree) -> Result<(Tree, usize, usize)> {
        if self.outside > 0 {
            return Err(VaultGitError::OutsideConflicts(self.outside));
        }
        let plain: Tree = self
            .tree
            .iter()
            .map(|(p, f)| (p.clone(), f.entry.clone()))
            .collect();
        let files = changes(local, &plain).len();
        let mut tree = plain;
        let mut copies = std::mem::take(&mut self.copies);
        copies.sort_by(|a, b| (&a.beside, &a.of).cmp(&(&b.beside, &b.of)));
        let notes: Vec<TreeEntry> = copies
            .iter()
            .filter(|c| is_note(&c.beside) && c.entry.is_file())
            .map(|c| c.entry.clone())
            .collect();
        self.read_ahead(notes.iter())?;
        let count = copies.len();
        for c in copies {
            let path = self.cx.copy_path(&c.beside, |p| !occupied(&tree, p));
            let mut entry = c.entry;
            if is_note(&c.beside)
                && entry.is_file()
                && let Ok(text) = String::from_utf8(self.read(&entry.oid)?)
            {
                let text = self.cx.linked_copy(text, &c.of);
                entry.oid = self.write(text.into_bytes())?;
            }
            tree.insert(path, entry);
        }
        Ok((tree, files, count))
    }

    fn note_kind(&self, path: &RepoPath) -> NoteKind {
        let folder = self
            .cx
            .vault_path(path)
            .map(|p| parent(p).unwrap_or(b""))
            .unwrap_or(b"");
        let period = self
            .cx
            .period_folders
            .iter()
            .any(|f| !f.is_empty() && f.as_bytes() == folder);
        if period {
            NoteKind::Period
        } else {
            NoteKind::Note
        }
    }

    fn in_vault(&self, path: &[u8]) -> bool {
        self.cx.vault_path(path).is_some()
    }

    /// Reads the regular files among `entries` that are not known yet, in one process.
    fn read_ahead<'e>(&mut self, entries: impl Iterator<Item = &'e TreeEntry>) -> Result<()> {
        let oids: BTreeSet<&str> = entries
            .filter(|e| e.is_file() && !self.blobs.contains_key(&e.oid))
            .map(|e| e.oid.as_str())
            .collect();
        let oids: Vec<&str> = oids.into_iter().collect();
        let blobs = self.git.read_blobs(&oids)?;
        self.blobs
            .extend(oids.into_iter().map(str::to_owned).zip(blobs));
        Ok(())
    }

    fn read(&self, oid: &str) -> Result<Vec<u8>> {
        self.blobs
            .get(oid)
            .cloned()
            .ok_or_else(|| fatal("a file was not read ahead"))
    }

    fn write(&mut self, content: Vec<u8>) -> Result<String> {
        let oid = self.git.write_blob(&content)?;
        self.blobs.insert(oid.clone(), content);
        Ok(oid)
    }
}

/// Every file of the three trees once: those of the base with where each side has them now, then
/// those new on one side.
fn follow<'t>(t: &'t Trees, hub_moves: &[Move], local_moves: &[Move]) -> Vec<File<'t>> {
    fn index(moves: &[Move]) -> (HashMap<&RepoPath, &RepoPath>, BTreeSet<&RepoPath>) {
        (
            moves.iter().map(|m| (&m.from, &m.to)).collect(),
            moves.iter().map(|m| &m.to).collect(),
        )
    }
    let (hub_to, hub_new) = index(hub_moves);
    let (local_to, local_new) = index(local_moves);
    let at = |tree: &'t Tree, to: &HashMap<&RepoPath, &RepoPath>, p: &RepoPath| {
        tree.get_key_value(*to.get(p).unwrap_or(&p))
    };
    let mut files: Vec<File<'t>> = t
        .base
        .iter()
        .map(|(p, e)| File {
            base: Some((p, e)),
            hub: at(&t.hub, &hub_to, p),
            local: at(&t.local, &local_to, p),
        })
        .collect();
    let created = |tree: &'t Tree, moved: &BTreeSet<&RepoPath>| -> Vec<_> {
        tree.iter()
            .filter(|(p, _)| !t.base.contains_key(*p) && !moved.contains(p))
            .collect()
    };
    files.extend(created(&t.hub, &hub_new).into_iter().map(|f| File {
        hub: Some(f),
        ..File::default()
    }));
    files.extend(created(&t.local, &local_new).into_iter().map(|f| File {
        local: Some(f),
        ..File::default()
    }));
    files
}

/// Whether `tree` has a file or a folder at `path`.
fn occupied(tree: &Tree, path: &[u8]) -> bool {
    let below = [path, b"/"].concat();
    tree.contains_key(path)
        || tree
            .range(below.clone()..)
            .next()
            .is_some_and(|(p, _)| p.starts_with(&below))
}

pub(crate) fn is_note(path: &[u8]) -> bool {
    path.ends_with(b".md")
}

pub(crate) fn parent(path: &[u8]) -> Option<&[u8]> {
    let i = path.iter().rposition(|b| *b == b'/')?;
    Some(&path[..i])
}

pub(crate) fn name(path: &[u8]) -> &[u8] {
    parent(path).map_or(path, |d| &path[d.len() + 1..])
}

/// Every directory above `path`, the nearest first.
pub(crate) fn parents(path: &[u8]) -> impl Iterator<Item = &[u8]> {
    std::iter::successors(parent(path), |d| parent(d))
}

/// At most `max` bytes of `name`, not cutting a UTF-8 character.
fn shorten(name: &[u8], max: usize) -> &[u8] {
    if name.len() <= max {
        return name;
    }
    let mut end = max;
    while end > 0 && name[end] & 0xC0 == 0x80 {
        end -= 1;
    }
    &name[..end]
}

/// The short host name, reduced to characters safe in a file name and a wikilink.
#[must_use]
pub fn short_host(name: &str) -> String {
    let short: String = name
        .trim()
        .split('.')
        .next()
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .collect();
    if short.is_empty() {
        "unknown".to_owned()
    } else {
        short
    }
}

/// [`short_host`] of this machine.
pub(crate) fn this_host() -> String {
    short_host(&std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default())
}

/// The period-note folders of `captures.toml` in `config_dir` (`[periods.day|week|month].folder`;
/// only the day has a default). A missing file means the default; one that cannot be read or
/// parsed is an error, since its notes would merge by the wrong rule.
pub fn period_folders(config_dir: &Path) -> Result<Vec<String>> {
    let table = match std::fs::read_to_string(config_dir.join("captures.toml")) {
        Ok(text) => text
            .parse::<toml::Table>()
            .map_err(|_| fatal("captures.toml does not parse"))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => toml::Table::new(),
        Err(e) => return Err(fatal(format!("cannot read captures.toml ({})", e.kind()))),
    };
    let mut folders = vec![day_folder_of(&table)];
    for period in ["week", "month"] {
        let folder = table
            .get("periods")
            .and_then(|p| p.get(period))
            .and_then(|p| p.get("folder"))
            .and_then(toml::Value::as_str);
        folders.extend(folder_key(folder).map(str::to_owned));
    }
    Ok(folders)
}

/// `cv vault …`; returns the exit code.
pub fn run(args: &[String]) -> i32 {
    let commit = match args {
        [cmd, commit] if !commit.is_empty() && !commit.starts_with('-') => match cmd.as_str() {
            "merge" => commit,
            "apply" => {
                let (code, line) = apply_command(Config::from_env(), commit);
                eprintln!("cv: {line}");
                return code;
            }
            _ => return usage(),
        },
        _ => return usage(),
    };
    match merge_command(commit) {
        Ok(m) => {
            println!("{}", m.commit);
            eprintln!("cv: merged {} files, {} conflict copies", m.files, m.copies);
            0
        }
        Err(e) => {
            eprintln!("cv: {e}");
            e.exit_code()
        }
    }
}

fn usage() -> i32 {
    eprint!("usage:\n{USAGE}");
    2
}

/// How long `cv vault apply` waits for the daemon's answer.
const APPLY_WAIT: Duration = Duration::from_secs(300);
/// "Try again later" (`EX_TEMPFAIL`).
const LATER: i32 = 75;

/// `cv vault apply`: the exit code and the line for stderr. The daemon does the work; the commit
/// is only resolved to its id here.
pub(crate) fn apply_command(config: anyhow::Result<Config>, commit: &str) -> (i32, String) {
    let config = match config {
        Ok(c) => c,
        Err(e) => return (1, format!("{e:#}")),
    };
    let commit = match Git::open(&config.vault).and_then(|(git, _)| git.commit(commit)) {
        Ok(id) => id,
        Err(e) => return (e.exit_code(), e.to_string()),
    };
    apply_outcome(
        RpcClient::connect(&config.socket, "cv", cv_index::SCHEMA_VERSION).and_then(|c| {
            c.call_within::<methods::VaultApply>(VaultApplyParams { commit }, APPLY_WAIT)
        }),
    )
}

pub(crate) fn apply_outcome(
    r: std::result::Result<VaultApplyResult, ClientError>,
) -> (i32, String) {
    match r {
        Ok(VaultApplyResult::Applied {
            files,
            moves,
            copies,
            ..
        }) => (
            0,
            format!("applied {files} files, {moves} moves, {copies} conflict copies"),
        ),
        Ok(VaultApplyResult::AlreadyThere) => (0, "already at the commit".to_owned()),
        Ok(VaultApplyResult::Later(why)) => (LATER, format!("not now: {why}")),
        Ok(VaultApplyResult::Refused { reason }) => (1, format!("refused: {reason}")),
        Err(ClientError::Rpc(e)) if e.code == error_codes::UNAVAILABLE => {
            (LATER, format!("not now: {}", e.message))
        }
        Err(ClientError::Rpc(e)) => (1, e.message),
        Err(ClientError::Io(_)) => (LATER, "not now: the daemon is not running".to_owned()),
        Err(ClientError::Disconnected) => (LATER, "not now: the daemon went away".to_owned()),
        Err(ClientError::TimedOut(_)) => (LATER, "not now: no answer in time".to_owned()),
        Err(e @ (ClientError::SchemaMismatch { .. } | ClientError::Protocol(_))) => {
            (1, e.to_string())
        }
    }
}

fn merge_command(commit: &str) -> Result<Merged> {
    // The socket is unused; a missing XDG_RUNTIME_DIR must not stop a daemon-free command.
    let config = Config::resolve(|k| {
        std::env::var(k)
            .ok()
            .or_else(|| (k == "CV_SOCKET").then(|| "/nonexistent".to_owned()))
    })
    .map_err(|e| fatal(format!("{e:#}")))?;
    let (git, vault_dir) = Git::open(&config.vault)?;
    let cx = MergeContext {
        vault_dir,
        period_folders: period_folders(&config.config_dir)?,
        host: this_host(),
        time: chrono::Local::now().fixed_offset(),
    };
    merge(&git, commit, &cx)
}

#[cfg(test)]
#[path = "vault_git_tests.rs"]
mod tests;
