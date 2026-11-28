//! Folder-link discovery (plan folder-links-follow Decision 5): the one walk of the vault every
//! enumerator, the index and the writer share.
//!
//! The walk follows folder links. Each canonical directory gets exactly one vault path, its
//! **owner**: a physical in-vault path always wins over a link alias; among aliases the first in
//! sorted vault-path order wins. A folder link is skipped (never descended, never owned) when it
//! is a **loop** (its target is an ancestor of the link's own location or of the vault root), a
//! **losing alias** (its target is already owned, or lies inside the vault root), or **dangling**.
//! Skips are counted and logged as aggregates. The vault's `.gitignore` files are loaded during
//! the same walk, so exclusions (dot components, `.gitignore` matches) apply inside linked
//! subtrees exactly as in physical ones and excluded directories are never owned. File links keep
//! their behaviour: indexed under their vault path with their target's metadata.
//!
//! The result is an [`Ownership`] map (vault dir ↔ canonical dir, plus the skipped links) the
//! writer admits mutations and note ids against, and the file list the index builds from.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap};
use std::path::{Path, PathBuf};

use crate::error::{Result, io};
use crate::ignore::{GITIGNORE, IgnoreRules};

/// Why a folder link was skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SkipReason {
    /// The target is an ancestor of the link's own location (or of the vault root).
    Loop,
    /// The target is already owned by another vault path (a physical path or an earlier alias),
    /// or lies inside the vault root.
    Alias,
    /// The link's target cannot be resolved.
    Dangling,
}

impl SkipReason {
    /// A short lowercase label for messages.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Loop => "a folder-link loop",
            Self::Alias => "a losing folder-link alias",
            Self::Dangling => "a dangling link",
        }
    }
}

/// A vault path addressed through a skipped link: the writer declines it (no index row, no note
/// id).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{path} is reached through {link}, {}; use the owning path", reason.as_str())]
pub struct Declined {
    /// The declined vault path.
    pub path: String,
    /// The skipped link (a vault path) it is reached through (`path` itself for a link).
    pub link: String,
    /// Why the link is skipped.
    pub reason: SkipReason,
}

/// Skips of one discovery.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SkipCounts {
    /// Folder links that loop.
    pub loops: usize,
    /// Losing folder-link aliases (including links into the vault root).
    pub aliases: usize,
    /// Dangling links (folder or file — a dangling link's kind is unknowable).
    pub dangling: usize,
}

#[derive(Debug, Clone)]
struct Skip {
    reason: SkipReason,
    /// The link's canonical target; for a dangling link its lexical target (`None` when even
    /// that cannot be read).
    target: Option<PathBuf>,
}

/// The vault-wide ownership map of one discovery: every owned (non-excluded) vault directory and
/// its canonical directory, and every skipped link. Consumed by the writer's admission rule, the
/// startup note-id repair and the watcher's watch set (WP-2b: [`Ownership::external_dirs`]).
#[derive(Debug, Clone, Default)]
pub struct Ownership {
    root: PathBuf,
    /// Vault dir ("" = root) → canonical dir.
    dirs: BTreeMap<String, PathBuf>,
    /// Canonical dir → owning vault dir.
    owners: HashMap<PathBuf, String>,
    /// Skipped link vault path → why.
    skipped: BTreeMap<String, Skip>,
    /// Owned directories reached through a folder link (the link's own vault path).
    link_roots: std::collections::BTreeSet<String>,
}

impl Ownership {
    /// The canonical vault root.
    pub fn canonical_root(&self) -> &Path {
        &self.root
    }

    /// Every owned vault directory ("" = root) with its canonical directory, sorted.
    pub fn dirs(&self) -> impl Iterator<Item = (&str, &Path)> {
        self.dirs.iter().map(|(k, v)| (k.as_str(), v.as_path()))
    }

    /// The canonical directory of owned vault directory `dir`.
    pub fn canonical_of(&self, dir: &str) -> Option<&Path> {
        self.dirs.get(dir).map(PathBuf::as_path)
    }

    /// The vault directory owning canonical directory `canonical`.
    pub fn owner_of(&self, canonical: &Path) -> Option<&str> {
        self.owners.get(canonical).map(String::as_str)
    }

    /// The vault path of the entry `canonical` (a file or directory whose parent is owned).
    pub fn vault_path_of(&self, canonical: &Path) -> Option<String> {
        let parent = self.owner_of(canonical.parent()?)?;
        let name = canonical.file_name()?.to_str()?;
        Some(join(parent, name))
    }

    /// The canonical directories of folder-link subtrees outside the vault root, sorted by vault
    /// path (what WP-2b watches).
    pub fn external_dirs(&self) -> impl Iterator<Item = &Path> {
        self.dirs
            .values()
            .filter(|c| !c.starts_with(&self.root))
            .map(PathBuf::as_path)
    }

    /// Every skipped link with its reason, sorted by vault path.
    pub fn skipped(&self) -> impl Iterator<Item = (&str, SkipReason)> {
        self.skipped.iter().map(|(k, s)| (k.as_str(), s.reason))
    }

    /// The owned folder-link roots (vault paths of links that won ownership), sorted.
    pub fn link_roots(&self) -> impl Iterator<Item = &str> {
        self.link_roots.iter().map(String::as_str)
    }

    /// Every dangling link with its lexical target (the link text resolved against its
    /// canonical directory; `None` when unreadable), sorted by vault path.
    pub fn dangling(&self) -> impl Iterator<Item = (&str, Option<&Path>)> {
        self.skipped
            .iter()
            .filter(|(_, s)| s.reason == SkipReason::Dangling)
            .map(|(k, s)| (k.as_str(), s.target.as_deref()))
    }

    /// The lexical target of dangling link `path` (see [`Self::dangling`]).
    pub fn dangling_target(&self, path: &str) -> Option<&Path> {
        self.skipped
            .get(path)
            .filter(|s| s.reason == SkipReason::Dangling)
            .and_then(|s| s.target.as_deref())
    }

    /// Whether `rel` is a folder-link entry (an owned link root or a skipped link) or has one
    /// below it.
    pub fn link_at_or_under(&self, rel: &str) -> bool {
        if self.link_roots.contains(rel) || self.skipped.contains_key(rel) {
            return true;
        }
        let prefix = format!("{rel}/");
        let under = |k: Option<&String>| k.is_some_and(|k| k.starts_with(&prefix));
        under(self.link_roots.range(prefix.clone()..).next())
            || under(self.skipped.range(prefix.clone()..).next().map(|(k, _)| k))
    }

    /// The admission rule: `path` is declined when it is reached through a skipped link (a
    /// proper ancestor is one), or is itself a skipped folder link (loop or alias). A dangling
    /// link entry itself stays admissible (it may be a file link).
    pub fn admit(&self, path: &str) -> std::result::Result<(), Declined> {
        let decline = |link: &str, s: &Skip| Declined {
            path: path.to_string(),
            link: link.to_string(),
            reason: s.reason,
        };
        for (i, b) in path.bytes().enumerate() {
            if b == b'/'
                && let Some(s) = self.skipped.get(&path[..i])
            {
                return Err(decline(&path[..i], s));
            }
        }
        match self.skipped.get(path) {
            Some(s) if s.reason != SkipReason::Dangling => Err(decline(path, s)),
            _ => Ok(()),
        }
    }

    /// For a path declined through a losing alias: the owning vault path of the same canonical
    /// location (`None` for loops, dangling links, or an alias of an unowned directory).
    pub fn winner_of(&self, path: &str) -> Option<String> {
        let d = self.admit(path).err()?;
        if d.reason != SkipReason::Alias {
            return None;
        }
        let target = self.skipped.get(&d.link)?.target.as_ref()?;
        let owner = self.owner_of(target)?;
        let rest = &path[d.link.len()..];
        let rest = rest.strip_prefix('/').unwrap_or(rest);
        Some(if rest.is_empty() {
            owner.to_string()
        } else {
            join(owner, rest)
        })
    }
}

/// One discovered file.
#[derive(Debug, Clone)]
pub struct DiscoveredFile {
    /// Vault-relative `/` path.
    pub path: String,
    /// The full path through the vault root (links unresolved).
    pub full: PathBuf,
    /// Metadata (a file link's target's).
    pub meta: std::fs::Metadata,
    /// The entry itself is a symlink to a regular file.
    pub file_link: bool,
    /// Excluded from the index (only in a [`discover_listing`] result).
    pub excluded: bool,
    /// The file's canonical location (what reconcile compares).
    pub canonical: PathBuf,
}

/// The result of one walk.
#[derive(Debug, Clone, Default)]
pub struct Discovery {
    /// Every file, sorted by vault path.
    pub files: Vec<DiscoveredFile>,
    /// The ownership map.
    pub ownership: Ownership,
    /// The `.gitignore` rules loaded during the walk.
    pub rules: IgnoreRules,
    /// What was skipped.
    pub counts: SkipCounts,
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

/// A directory to scan.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Pending {
    rel: String,
    full: PathBuf,
    canon: PathBuf,
    /// The canonical directory holding the entry (for loop detection).
    parent: PathBuf,
    /// Only listed (an excluded subtree in listing mode), never owned.
    excluded: bool,
    /// The entry itself is a folder link.
    link: bool,
}

/// What a walk enumerates.
#[derive(Clone, Copy)]
enum Mode<'a> {
    /// Owned, non-excluded files only ([`discover`]).
    Index,
    /// Excluded subtrees too, walked physically unless `prune(dir)` ([`discover_listing`]).
    Listing(&'a dyn Fn(&str) -> bool),
}

/// One directory entry, classified once.
enum Entry {
    Dir,
    /// A regular file, or a link to one (`link`: its canonical target).
    File {
        meta: std::fs::Metadata,
        link: Option<PathBuf>,
    },
    /// A link to a directory (`None`: its target does not canonicalise).
    FolderLink(Option<PathBuf>),
    Dangling,
    Other,
}

fn classify(ft: std::fs::FileType, full: &Path) -> std::io::Result<Entry> {
    if ft.is_dir() {
        return Ok(Entry::Dir);
    }
    if ft.is_file() {
        return std::fs::metadata(full).map(|meta| Entry::File { meta, link: None });
    }
    if !ft.is_symlink() {
        return Ok(Entry::Other);
    }
    Ok(match std::fs::metadata(full) {
        Ok(m) if m.is_file() => Entry::File {
            link: Some(std::fs::canonicalize(full).unwrap_or_else(|_| full.to_path_buf())),
            meta: m,
        },
        Ok(m) if m.is_dir() => Entry::FolderLink(std::fs::canonicalize(full).ok()),
        Ok(_) => Entry::Other,
        Err(_) => Entry::Dangling,
    })
}

/// The lexical target of the dangling link at `full` in canonical directory `dir`: the link's
/// text resolved against `dir`, its parent canonicalised when it exists (so the target's
/// directory can be watched until the target appears, audit E2).
fn lexical_target(full: &Path, dir: &Path) -> Option<PathBuf> {
    let link = std::fs::read_link(full).ok()?;
    let abs = if link.is_absolute() {
        link
    } else {
        dir.join(link)
    };
    let name = abs.file_name()?.to_owned();
    let parent = abs.parent()?;
    Some(
        std::fs::canonicalize(parent)
            .unwrap_or_else(|_| parent.to_path_buf())
            .join(name),
    )
}

/// Vault walks run per canonical root (a test-only counting seam: `walk_count`).
static WALKS: std::sync::Mutex<BTreeMap<PathBuf, usize>> = std::sync::Mutex::new(BTreeMap::new());

/// How many discoveries of `root` ran in this process (tests prove walk counts with it).
#[doc(hidden)]
pub fn walk_count(root: &Path) -> usize {
    let Ok(canon) = std::fs::canonicalize(root) else {
        return 0;
    };
    WALKS
        .lock()
        .map_or(0, |m| m.get(&canon).copied().unwrap_or(0))
}

struct Walk<'a> {
    d: Discovery,
    mode: Mode<'a>,
}

impl Walk<'_> {
    fn skip(&mut self, rel: String, reason: SkipReason, target: Option<PathBuf>) {
        tracing::debug!(path = %rel, reason = reason.as_str(), "folder link skipped");
        match reason {
            SkipReason::Loop => self.d.counts.loops += 1,
            SkipReason::Alias => self.d.counts.aliases += 1,
            SkipReason::Dangling => self.d.counts.dangling += 1,
        }
        self.d
            .ownership
            .skipped
            .insert(rel, Skip { reason, target });
    }

    fn own(&mut self, p: &Pending) {
        self.d.ownership.dirs.insert(p.rel.clone(), p.canon.clone());
        self.d
            .ownership
            .owners
            .insert(p.canon.clone(), p.rel.clone());
        if p.link {
            self.d.ownership.link_roots.insert(p.rel.clone());
        }
        let file = p.full.join(GITIGNORE);
        match std::fs::read_to_string(&file) {
            Ok(text) => self.d.rules.add(&p.rel, &text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!(error = %e, "reading a vault .gitignore"),
        }
    }

    /// Scans `p`'s entries: records its files, returns its subdirectories (physical ones and
    /// followable folder links) to scan.
    fn scan(&mut self, p: &Pending, linked: bool) -> Result<Vec<Pending>> {
        let rd = match std::fs::read_dir(&p.full) {
            Ok(rd) => rd,
            // A linked target that vanished after discovery is treated as gone (E2).
            Err(e) if linked && e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(io(&p.full, e)),
        };
        let mut out = Vec::new();
        for entry in rd {
            let entry = entry.map_err(|e| io(&p.full, e))?;
            let Ok(name) = entry.file_name().into_string() else {
                tracing::warn!("skipping a non-UTF-8 vault path");
                continue;
            };
            let rel = join(&p.rel, &name);
            let full = entry.path();
            let kind = match entry.file_type().and_then(|ft| classify(ft, &full)) {
                Ok(k) => k,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(io(&full, e)),
            };
            let is_dir = matches!(kind, Entry::Dir | Entry::FolderLink(_));
            let excluded = p.excluded || self.d.rules.is_excluded(&rel, is_dir);
            let sub = |rel: String, full: PathBuf, canon: PathBuf, link: bool| Pending {
                rel,
                full,
                canon,
                parent: p.canon.clone(),
                excluded,
                link,
            };
            match kind {
                Entry::Dir => {
                    let pruned = match self.mode {
                        Mode::Index => true,
                        Mode::Listing(prune) => prune(&rel),
                    };
                    if !(excluded && pruned) {
                        out.push(sub(rel, full, p.canon.join(&name), false));
                    }
                }
                Entry::File { .. } if excluded && matches!(self.mode, Mode::Index) => {}
                Entry::File { meta, link } => self.d.files.push(DiscoveredFile {
                    path: rel,
                    file_link: link.is_some(),
                    canonical: link.unwrap_or_else(|| p.canon.join(&name)),
                    full,
                    meta,
                    excluded,
                }),
                // Links inside excluded subtrees are never followed nor counted.
                Entry::FolderLink(_) | Entry::Dangling if excluded => {}
                Entry::FolderLink(Some(canon)) => out.push(sub(rel, full, canon, true)),
                Entry::FolderLink(None) | Entry::Dangling => {
                    let target = lexical_target(&full, &p.canon);
                    self.skip(rel, SkipReason::Dangling, target);
                }
                Entry::Other => {}
            }
        }
        Ok(out)
    }

    fn run(mut self, root: &Path) -> Result<Discovery> {
        let canon_root = std::fs::canonicalize(root).map_err(|e| io(root, e))?;
        if let Ok(mut m) = WALKS.lock() {
            *m.entry(canon_root.clone()).or_default() += 1;
        }
        self.d.ownership.root = canon_root.clone();
        // Phase 1: the physical tree (physical paths always win).
        let mut links: Vec<Pending> = Vec::new();
        let mut stack = vec![Pending {
            rel: String::new(),
            full: root.to_path_buf(),
            canon: canon_root.clone(),
            parent: canon_root.clone(),
            excluded: false,
            link: false,
        }];
        while let Some(p) = stack.pop() {
            if !p.excluded {
                self.own(&p);
            }
            for c in self.scan(&p, false)? {
                if c.link {
                    links.push(c);
                } else {
                    stack.push(c);
                }
            }
        }
        // Phase 2: folder links and their subtrees, in sorted vault-path order (a min-heap: any
        // newly found entry is a descendant of the one being scanned, so it sorts after it).
        let mut heap: BinaryHeap<Reverse<Pending>> = links.into_iter().map(Reverse).collect();
        while let Some(Reverse(p)) = heap.pop() {
            let is_link = p.link;
            if p.excluded {
                if !self.d.ownership.owners.contains_key(&p.canon) {
                    for c in self.scan(&p, true)? {
                        heap.push(Reverse(c));
                    }
                }
                continue;
            }
            if is_link && (canon_root.starts_with(&p.canon) || p.parent.starts_with(&p.canon)) {
                self.skip(p.rel, SkipReason::Loop, Some(p.canon));
                continue;
            }
            if (is_link && p.canon.starts_with(&canon_root))
                || self.d.ownership.owners.contains_key(&p.canon)
            {
                self.skip(p.rel, SkipReason::Alias, Some(p.canon));
                continue;
            }
            self.own(&p);
            for c in self.scan(&p, true)? {
                heap.push(Reverse(c));
            }
        }
        self.d.files.sort_by(|a, b| a.path.cmp(&b.path));
        let c = self.d.counts;
        if c != SkipCounts::default() {
            tracing::info!(
                loops = c.loops,
                aliases = c.aliases,
                dangling = c.dangling,
                "vault discovery skipped links"
            );
        }
        Ok(self.d)
    }
}

/// The index's view of `root` (Decision 5): owned, non-excluded files only.
pub fn discover(root: &Path) -> Result<Discovery> {
    Walk {
        d: Discovery::default(),
        mode: Mode::Index,
    }
    .run(root)
}

/// [`discover`], plus the files of excluded subtrees (flagged [`DiscoveredFile::excluded`]) for
/// enumerators that list more than the index does. `prune(dir)` is asked for each excluded
/// directory and skips it when true. Ownership is identical to [`discover`]'s: excluded subtrees
/// are listed physically and their folder links are never followed.
pub fn discover_listing(root: &Path, prune: &dyn Fn(&str) -> bool) -> Result<Discovery> {
    Walk {
        d: Discovery::default(),
        mode: Mode::Listing(prune),
    }
    .run(root)
}
