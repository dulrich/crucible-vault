//! The owned watch set (plan folder-links-follow WP-2b): the repo-owned `NonRecursive`
//! registrations outside the vault root, the file links whose targets they cover, and the
//! pending resync a topology change or an overflow asks for. It reads the folder-link
//! [`Ownership`] the index holds; it never keeps a copy.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use notify::event::ModifyKind;
use notify::{RecursiveMode, Watcher};

use cv_index::{DiscoveredFile, Ownership, rel_path};

use crate::path::is_ignored;

/// A requested watch-set refresh, ordered by strength: merging two requests keeps the `max`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Resync {
    /// Recompute ownership and bring the registrations in line.
    Refresh,
    /// [`Resync::Refresh`] after dropping and re-adding the root watch and every owned
    /// registration (the overflow `Rescan`), never keeping one because its path is unchanged.
    Full,
}

impl Resync {
    /// `Full` when `full`, else `Refresh`.
    #[must_use]
    pub fn from_full(full: bool) -> Self {
        if full { Self::Full } else { Self::Refresh }
    }
}

/// The nearest existing directory at or above `p`, canonical.
fn nearest_existing(p: &Path) -> Option<PathBuf> {
    let mut cur = Some(p);
    while let Some(c) = cur {
        if c.is_dir() {
            return std::fs::canonicalize(c).ok();
        }
        cur = c.parent();
    }
    None
}

/// The watch set; see the module docs.
pub(crate) struct WatchSet {
    root: PathBuf,
    debounce: Duration,
    /// Symlinked vault entries → their resolved target file (plan editor-cutover-blockers WP-1).
    links: HashMap<String, PathBuf>,
    /// Target file → the vault paths linking to it.
    by_target: HashMap<PathBuf, BTreeSet<String>>,
    /// Set when `links` changed since the last [`Self::apply`].
    links_changed: bool,
    /// The repo-owned `NonRecursive` registrations, keyed by canonical directory (all outside
    /// the vault root; the root itself is the one `Recursive` watch).
    registered: BTreeSet<PathBuf>,
    /// Registrations whose directory went away (removed, moved out, `MOVE_SELF`): dropped at the
    /// next resync so a directory reappearing at the same path is watched afresh.
    dropped: BTreeSet<PathBuf>,
    /// When the link topology last changed (ownership must be recomputed once it is quiet).
    topology: Option<Instant>,
    /// An overflow (`Flag::Rescan`) was seen: full reconcile and re-registration.
    rescan: bool,
    /// A `.gitignore` changed: the resync's discovery also rebuilds the index.
    ignore: bool,
}

impl WatchSet {
    pub(crate) fn new(root: &Path, debounce: Duration) -> Self {
        Self {
            root: root.to_path_buf(),
            debounce,
            links: HashMap::new(),
            by_target: HashMap::new(),
            links_changed: true,
            registered: BTreeSet::new(),
            dropped: BTreeSet::new(),
            topology: None,
            rescan: false,
            ignore: false,
        }
    }

    /// Records every file link and dangling link of a discovery.
    pub(crate) fn refresh_links(&mut self, files: &[DiscoveredFile], own: &Ownership) {
        for f in files.iter().filter(|f| f.file_link && !is_ignored(&f.path)) {
            self.refresh_link(&f.path, own);
        }
        for (p, _) in own.dangling() {
            self.refresh_link(p, own);
        }
    }

    /// Records (or clears) `rel`'s symlink target from the current filesystem state: its
    /// canonical target file, or for a dangling link the lexical target the discovery recorded.
    pub(crate) fn refresh_link(&mut self, rel: &str, own: &Ownership) {
        let full = self.root.join(rel);
        let is_link = full
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_symlink());
        let new = if !is_link {
            None
        } else if let Ok(t) = std::fs::canonicalize(&full) {
            Some(t).filter(|t| !t.is_dir())
        } else {
            own.dangling_target(rel).map(Path::to_path_buf)
        };
        if self.links.get(rel) == new.as_ref() {
            return;
        }
        if let Some(old) = self.links.remove(rel)
            && let Some(set) = self.by_target.get_mut(&old)
        {
            set.remove(rel);
            if set.is_empty() {
                self.by_target.remove(&old);
            }
        }
        if let Some(t) = new {
            self.by_target
                .entry(t.clone())
                .or_default()
                .insert(rel.to_string());
            self.links.insert(rel.to_string(), t);
        }
        self.links_changed = true;
    }

    /// The vault paths linking to target file `p`.
    pub(crate) fn linking_to(&self, p: &Path) -> impl Iterator<Item = &String> {
        self.by_target.get(p).into_iter().flatten()
    }

    /// The directories the owned set should watch: every folder-link subtree directory outside
    /// the vault root (descendants included — one `NonRecursive` watch each), every file-link
    /// target directory, and the nearest existing ancestor of each dangling link's target (so
    /// its appearance is seen). Canonical and deduped, so no two registrations share an inode;
    /// never inside the vault root (the root's own recursive watch covers it).
    pub(crate) fn want_dirs(&self, own: &Ownership) -> BTreeSet<PathBuf> {
        let croot = own.canonical_root();
        if croot.as_os_str().is_empty() {
            return BTreeSet::new();
        }
        let mut want: BTreeSet<PathBuf> = own.external_dirs().map(Path::to_path_buf).collect();
        for t in self.by_target.keys() {
            if let Some(d) = t.parent().and_then(nearest_existing) {
                want.insert(d);
            }
        }
        for (_, t) in own.dangling() {
            if let Some(d) = t.and_then(nearest_existing) {
                want.insert(d);
            }
        }
        want.retain(|d| !d.starts_with(croot));
        want
    }

    /// Brings the owned registrations in line with [`Self::want_dirs`] (dropping the ones whose
    /// directory went away first, so they are re-added fresh). Returns the newly registered
    /// directories, for the caller to check for files that appeared before their watch (E3).
    pub(crate) fn apply<W: Watcher>(&mut self, watcher: &mut W, own: &Ownership) -> Vec<PathBuf> {
        self.links_changed = false;
        for d in std::mem::take(&mut self.dropped) {
            if self.registered.remove(&d)
                && let Err(e) = watcher.unwatch(&d)
            {
                tracing::debug!(error = %e, "unwatching a vanished directory");
            }
        }
        let want = self.want_dirs(own);
        for d in self.registered.difference(&want) {
            if let Err(e) = watcher.unwatch(d) {
                tracing::debug!(error = %e, "unwatching an owned directory");
            }
        }
        self.registered.retain(|d| want.contains(d));
        let mut fresh = Vec::new();
        for d in want {
            if self.registered.contains(&d) {
                continue;
            }
            match watcher.watch(&d, RecursiveMode::NonRecursive) {
                Ok(()) => {
                    self.registered.insert(d.clone());
                    fresh.push(d);
                }
                Err(e) => tracing::warn!(error = %e, "watching an owned directory failed"),
            }
        }
        fresh
    }

    /// The file-link set changed since the last [`Self::apply`].
    pub(crate) fn links_changed(&self) -> bool {
        self.links_changed
    }

    /// The number of owned registrations.
    pub(crate) fn registered(&self) -> usize {
        self.registered.len()
    }

    /// A resync is pending (due or still waiting for the topology to settle): no path may be
    /// examined against the stale ownership map until it ran.
    pub(crate) fn is_pending(&self) -> bool {
        self.topology.is_some() || self.rescan
    }

    /// When the pending topology change was last touched.
    pub(crate) fn topology_at(&self) -> Option<Instant> {
        self.topology
    }

    /// The resync due now: `Full` after an overflow, `Refresh` once a topology change has been
    /// quiet for the debounce window.
    pub(crate) fn due(&self, now: Instant) -> Option<Resync> {
        if self.rescan {
            return Some(Resync::Full);
        }
        self.topology
            .filter(|at| now.duration_since(*at) >= self.debounce)
            .map(|_| Resync::Refresh)
    }

    /// An overflow was seen.
    pub(crate) fn mark_rescan(&mut self) {
        self.rescan = true;
    }

    /// Starts a resync: clears the pending request and, for `Full`, drops and re-adds the root
    /// and every owned registration (cycle-1 B2). Returns whether a `.gitignore` changed since
    /// the last resync (its discovery must rebuild the index).
    pub(crate) fn begin<W: Watcher>(&mut self, watcher: &mut W, r: Resync) -> bool {
        self.topology = None;
        self.rescan = false;
        if r == Resync::Full {
            if let Err(e) = watcher.unwatch(&self.root) {
                tracing::debug!(error = %e, "unwatching the vault root for a rescan");
            }
            if let Err(e) = watcher.watch(&self.root, RecursiveMode::Recursive) {
                tracing::warn!(error = %e, "re-watching the vault root failed");
            }
            for d in std::mem::take(&mut self.registered) {
                if let Err(e) = watcher.unwatch(&d) {
                    tracing::debug!(error = %e, "unwatching an owned directory for a rescan");
                }
            }
            self.dropped.clear();
        }
        std::mem::take(&mut self.ignore)
    }

    /// Notes a topology change at raw event path `p`: a folder-link entry created, removed or
    /// retargeted in the vault, a directory moved into or out of the vault, a `.gitignore`
    /// change, or a directory created, moved or removed outside the root (an owned subtree
    /// growing or shrinking, a dangling target appearing). A directory that went away loses its
    /// registrations.
    pub(crate) fn note_topology(
        &mut self,
        kind: &notify::EventKind,
        p: &Path,
        now: Instant,
        own: &Ownership,
    ) {
        use notify::EventKind as K;
        use notify::event::{CreateKind, RemoveKind};
        let dir_kind = matches!(
            kind,
            K::Create(CreateKind::Folder)
                | K::Remove(RemoveKind::Folder)
                | K::Modify(ModifyKind::Name(_))
        );
        let ignore = p.file_name().is_some_and(|n| n == cv_index::GITIGNORE);
        let mut dirty = ignore;
        let lmd = p.symlink_metadata().ok();
        let is_dir = lmd.as_ref().is_some_and(std::fs::Metadata::is_dir);
        if let Some(rel) = rel_path(&self.root, p) {
            let is_link = lmd.as_ref().is_some_and(|m| m.file_type().is_symlink());
            if is_link && (p.is_dir() || std::fs::metadata(p).is_err()) {
                dirty = true;
            }
            if (is_link || dir_kind || lmd.is_none()) && own.link_at_or_under(&rel) {
                dirty = true;
            }
            if is_dir && matches!(kind, K::Modify(ModifyKind::Name(_))) {
                dirty = true; // a directory moved in may hold folder links
            }
        } else if dir_kind {
            if is_dir || own.owner_of(p).is_some() || self.registered.contains(p) {
                dirty = true;
            }
            if !is_dir {
                let gone: Vec<PathBuf> = self
                    .registered
                    .iter()
                    .filter(|d| d.starts_with(p))
                    .cloned()
                    .collect();
                self.dropped.extend(gone);
            }
        }
        self.ignore |= ignore;
        if dirty {
            self.topology = Some(now);
        }
    }
}
