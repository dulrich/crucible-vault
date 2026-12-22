//! Watcher event normalization: echo suppression, dedupe, rename pairing (plan WP-7, "Watcher
//! handling").
//!
//! S2 measured ~5 raw events per tmp+rename write (Create/Modify/Name From/To/Both across the
//! temp and the final name — `docs/spikes/core-index/FINDINGS.md:64`). Raw events are therefore
//! only *hints*: a path is re-examined once it has been quiet for the debounce window, and its
//! current `(size, mtime)` then hash decide whether anything changed. The writer records
//! `(path → after_hash)` for its own writes and reports them itself (`Origin::Daemon`, plan
//! note-path-continuity D1); a change matching that echo is dropped here, so the watcher only
//! reports `Origin::External`. An apply ([`crate::apply`]) can outlive its echoes, so it hands over
//! the state it left each path in instead ([`WatchState::take_over`]). Crucible's equivalent (Obsidian's startup event replay and
//! write-queue echo handling) is dropped as Obsidian-induced: the initial scan here only seeds
//! the `(size, mtime)` map and emits nothing (I4).
//!
//! Layout: [`event`] (the event model and its wire conversion), [`echo`] (the writer's echo
//! records), [`watch_set`] (registrations, file links and the pending resync), and here the
//! seen/pending/rename state and the debounce/examine loop.

mod echo;
mod event;
mod watch_set;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use notify::Watcher;
use notify::event::{AccessKind, AccessMode, ModifyKind, RenameMode};

use crate::apply::Left;
use crate::fs::listed_under;
use crate::hash::ContentHash;
use crate::note_id::Reassigned;
use crate::path::is_ignored;
use crate::writer::VaultWriter;
use cv_index::{DiscoveredFile, Discovery, Ownership, discover_listing, file_times, rel_path};

pub(crate) use echo::{Echo, Echoes};
use event::external_id;
pub use event::{EventKind, Origin, VaultEvent, WatchConfig};
pub use watch_set::Resync;
use watch_set::WatchSet;

#[derive(Debug, Clone)]
struct Stat {
    size: u64,
    mtime: Option<SystemTime>,
    hash: Option<ContentHash>,
    /// The file's canonical location when last seen (a folder-link retarget changes it).
    canonical: Option<PathBuf>,
    /// Re-read even if `(size, mtime)` and content match (an equal-stat retarget).
    force: bool,
}

impl Stat {
    fn of(md: &std::fs::Metadata, canonical: Option<PathBuf>) -> Self {
        Self {
            size: md.len(),
            mtime: md.modified().ok(),
            hash: None,
            canonical,
            force: false,
        }
    }

    fn same(&self, md: &std::fs::Metadata) -> bool {
        !self.force && self.size == md.len() && self.mtime == md.modified().ok()
    }
}

/// How long an unpaired `Name(From)` waits for its `Name(To)` half before the source is examined
/// alone (a move out of the vault, reported `Deleted`). Bounds a notify-thread stall between the
/// halves; without it a stall past the debounce split an external rename into Deleted + Created.
const MOVE_PAIR_GRACE: Duration = Duration::from_millis(500);

/// Per-watcher state, living on the writer thread: what was seen, what is pending and which
/// renames await pairing; the watch set ([`WatchSet`]) is its own part.
pub(crate) struct WatchState {
    root: PathBuf,
    seen: HashMap<String, Stat>,
    pending: HashMap<String, Instant>,
    renames: Vec<(String, String, Instant)>,
    /// Rename sources (`Name(From)`) still waiting for their `Name(Both)` pairing: notify sends the
    /// halves one at a time, so a stalled notify thread can split them past the debounce. A source
    /// is held for [`MOVE_PAIR_GRACE`] before it may be examined (and reported deleted) alone.
    moving_from: HashMap<String, Instant>,
    debounce: Duration,
    set: WatchSet,
}

/// One discovery of `root` for the watcher: every file (excluded ones flagged, dot/temp
/// directories pruned) and the ownership map — the same walk the index uses (WP-2a).
pub(crate) fn discover_root(root: &Path) -> Option<Discovery> {
    match discover_listing(root, &|rel| is_ignored(rel)) {
        Ok(d) => Some(d),
        Err(e) => {
            tracing::warn!(error = %e, "watcher: vault discovery failed");
            None
        }
    }
}

impl WatchState {
    /// Seeds the `(size, mtime)` map from the discovery the writer already made (a fresh one
    /// when it has none, handed to the index); emits nothing (I4). Registers no watches: the
    /// caller's first [`Self::apply_watches`] does.
    pub(crate) fn seed(w: &mut VaultWriter, debounce: Duration) -> Self {
        let root = w.fs.root().to_path_buf();
        let files = w.take_walked().unwrap_or_else(|| {
            let Some(mut disc) = discover_root(&root) else {
                return Vec::new();
            };
            let files = std::mem::take(&mut disc.files);
            w.index.set_discovery(disc);
            files
        });
        Self::seed_from(&root, debounce, &files, w.index.ownership())
    }

    fn seed_from(
        root: &Path,
        debounce: Duration,
        files: &[DiscoveredFile],
        own: &Ownership,
    ) -> Self {
        let mut st = Self {
            root: root.to_path_buf(),
            seen: HashMap::new(),
            pending: HashMap::new(),
            renames: Vec::new(),
            moving_from: HashMap::new(),
            debounce,
            set: WatchSet::new(root, debounce),
        };
        for f in files {
            if is_ignored(&f.path) {
                continue;
            }
            st.seen
                .insert(f.path.clone(), Stat::of(&f.meta, Some(f.canonical.clone())));
        }
        st.set.refresh_links(files, own);
        st
    }

    /// Brings the owned registrations in line with the ownership map, then checks every newly
    /// registered directory for files that appeared before its watch (audit E3). Returns the
    /// number of new registrations.
    pub(crate) fn apply_watches<W: Watcher>(&mut self, watcher: &mut W, own: &Ownership) -> usize {
        let fresh = self.set.apply(watcher, own);
        // Queued already due: the resync itself is the settled state.
        let now = Instant::now()
            .checked_sub(self.debounce)
            .unwrap_or_else(Instant::now);
        for d in &fresh {
            let Ok(rd) = std::fs::read_dir(d) else {
                continue;
            };
            for e in rd.filter_map(|e| e.ok()) {
                if !e.file_type().is_ok_and(|t| t.is_file() || t.is_symlink()) {
                    continue;
                }
                let p = e.path();
                let Ok(md) = std::fs::metadata(&p) else {
                    continue;
                };
                for r in self.vault_paths(&p, own) {
                    if self.seen.get(&r).is_none_or(|s| !s.same(&md)) {
                        self.pending.insert(r, now);
                    }
                }
            }
        }
        fresh.len()
    }

    /// One turn of the writer thread's loop after its job and raw events: the resync asked for
    /// (by the writer) or due (topology, overflow) runs first — merged as the stronger of the two
    /// — so no path is examined against a stale ownership map; while one is still settling
    /// nothing is examined. Then every quiet path is examined and the events returned.
    pub(crate) fn tick<W: Watcher>(
        &mut self,
        w: &mut VaultWriter,
        watcher: &mut W,
    ) -> Vec<VaultEvent> {
        self.take_over(w);
        let asked = w.take_watch_resync();
        match asked.max(self.set.due(Instant::now())) {
            Some(r) => {
                if r == Resync::Full {
                    tracing::info!("watcher resync: re-registering every watch");
                }
                self.resync(w, watcher, r);
            }
            None if self.set.is_pending() => return Vec::new(),
            None if self.set.links_changed() => {
                self.apply_watches(watcher, w.index.ownership());
            }
            None => {}
        }
        self.flush(w)
    }

    /// Records the paths an apply changed as seen, before anything is examined: the writer reports
    /// them itself. A later edit differs from the recorded state and is reported as usual.
    fn take_over(&mut self, w: &mut VaultWriter) {
        for left in w.take_left() {
            match left {
                Left::File {
                    path,
                    size,
                    mtime,
                    hash,
                } => {
                    self.set.refresh_link(&path, w.index.ownership());
                    let stat = Stat {
                        size,
                        mtime,
                        hash: Some(hash),
                        canonical: Some(self.root.join(&path)),
                        force: false,
                    };
                    self.seen.insert(path, stat);
                }
                Left::Gone(path) => {
                    self.set.refresh_link(&path, w.index.ownership());
                    self.seen.remove(&path);
                }
                // The target's state stays; the resync the apply asks for checks it.
                Left::LinkMoved { from, to } => {
                    self.set.refresh_link(&from, w.index.ownership());
                    if let Some(stat) = self.seen.remove(&from) {
                        self.seen.insert(to, stat);
                    }
                }
            }
        }
    }

    /// The one refresh seam (plan folder-links-follow WP-2b) a link change, a `.gitignore`
    /// change and an overflow share: one discovery (the writer's, when it just made one)
    /// replaces the index's ownership map — rebuilding the index when a `.gitignore` changed —
    /// the watch set is brought in line (`Full` first drops and re-adds every registration),
    /// and every path whose discovered state differs from what was seen (new, gone, changed
    /// stat or canonical location, declined) is queued for examination.
    fn resync<W: Watcher>(&mut self, w: &mut VaultWriter, watcher: &mut W, r: Resync) {
        let ignore = self.set.begin(watcher, r);
        let files = match w.take_walked() {
            Some(files) => files,
            None => {
                let Some(mut disc) = discover_root(&self.root) else {
                    return;
                };
                let files = std::mem::take(&mut disc.files);
                if ignore {
                    if let Err(e) = w.rebuild_ignored(&files, disc) {
                        tracing::error!(error = %e, "index rebuild after .gitignore change failed");
                    }
                } else {
                    w.index.set_discovery(disc);
                }
                files
            }
        };
        self.set.refresh_links(&files, w.index.ownership());
        let now = Instant::now()
            .checked_sub(self.debounce)
            .unwrap_or_else(Instant::now);
        let mut listed = std::collections::HashSet::new();
        for f in &files {
            if is_ignored(&f.path) {
                continue;
            }
            listed.insert(f.path.as_str());
            match self.seen.get_mut(&f.path) {
                None => {
                    self.pending.insert(f.path.clone(), now);
                }
                Some(s) if !s.same(&f.meta) => {
                    self.pending.insert(f.path.clone(), now);
                }
                Some(s) if s.canonical.as_ref() != Some(&f.canonical) => {
                    // A live equal-stat retarget: the content must be re-read and reindexed.
                    s.force = true;
                    self.pending.insert(f.path.clone(), now);
                }
                Some(_) => {}
            }
        }
        let gone: Vec<String> = self
            .seen
            .keys()
            .filter(|k| !listed.contains(k.as_str()))
            .cloned()
            .collect();
        for k in gone {
            self.pending.insert(k, now);
        }
        let n = self.apply_watches(watcher, w.index.ownership());
        tracing::debug!(
            full = r == Resync::Full,
            registered = self.set.registered(),
            new = n,
            "watch set resynced"
        );
    }

    /// Every vault path an event at `p` concerns: `p` itself inside the root, else the owning
    /// vault path of a canonical directory or entry (WP-2b translation); plus every file link
    /// whose target is `p`.
    fn vault_paths(&self, p: &Path, own: &Ownership) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(r) = rel_path(&self.root, p) {
            if !is_ignored(&r) {
                out.push(r);
            }
        } else if let Some(r) = own
            .owner_of(p)
            .map(str::to_string)
            .or_else(|| own.vault_path_of(p))
            && !r.is_empty()
            && !is_ignored(&r)
        {
            out.push(r);
        }
        out.extend(self.set.linking_to(p).cloned());
        out
    }

    fn rel(&self, p: &Path, own: &Ownership) -> Option<String> {
        self.vault_paths(p, own).into_iter().next()
    }

    /// Records a raw notify event as hints.
    pub(crate) fn on_notify(&mut self, ev: &notify::Event, own: &Ownership) {
        use notify::EventKind as K;
        if ev.need_rescan() {
            self.set.mark_rescan();
            return;
        }
        let now = Instant::now();
        if !matches!(ev.kind, K::Access(_)) {
            for p in &ev.paths {
                self.set.note_topology(&ev.kind, p, now, own);
            }
        }
        match ev.kind {
            K::Access(AccessKind::Close(AccessMode::Write)) => {}
            K::Access(_) => return,
            K::Modify(ModifyKind::Name(RenameMode::From)) => {
                for p in &ev.paths {
                    if let Some(r) = self.rel(p, own) {
                        self.moving_from.insert(r, now);
                    }
                }
            }
            K::Modify(ModifyKind::Name(RenameMode::Both)) if ev.paths.len() == 2 => {
                let f = rel_path(&self.root, &ev.paths[0]).or_else(|| self.rel(&ev.paths[0], own));
                if let Some(f) = f {
                    self.moving_from.remove(&f);
                }
                if let (Some(f), Some(t)) =
                    (self.rel(&ev.paths[0], own), self.rel(&ev.paths[1], own))
                {
                    self.renames.push((f, t, now));
                    return;
                }
            }
            _ => {}
        }
        for p in &ev.paths {
            for r in self.vault_paths(p, own) {
                self.pending.insert(r, now);
            }
        }
    }

    /// How long until the next pending path is due (`None` = nothing pending).
    pub(crate) fn next_due(&self, now: Instant) -> Option<Duration> {
        self.pending
            .iter()
            .map(|(p, at)| self.hold_until(p, *at))
            .chain(self.renames.iter().map(|r| r.2))
            .chain(self.set.topology_at())
            .map(|at| (at + self.debounce).saturating_duration_since(now))
            .min()
    }

    /// When pending `path` (last hinted at `at`) may be examined: quiet for the debounce window,
    /// and past the pairing grace if it is an unpaired rename source.
    fn hold_until(&self, path: &str, at: Instant) -> Instant {
        let grace = self
            .moving_from
            .get(path)
            .map(|t| *t + MOVE_PAIR_GRACE.saturating_sub(self.debounce));
        grace.map_or(at, |g| g.max(at))
    }

    /// Examines every path quiet for the debounce window; applies external changes to the index
    /// on `w` and returns the events. Only [`Self::tick`] calls it, after any pending resync.
    fn flush(&mut self, w: &mut VaultWriter) -> Vec<VaultEvent> {
        let now = Instant::now();
        let deb = self.debounce;
        let due = |at: Instant| now.duration_since(at) >= deb;
        // The writer's own moves (into `.trash`, or by link + unlink) need no pairing grace.
        self.moving_from.retain(|p, _| !w.echoes.is_removal(p));
        let mut out = Vec::new();
        let mut listing = None;
        // Renames whose halves are both quiet.
        let busy = |p: &str, pending: &HashMap<String, Instant>| {
            pending.get(p).is_some_and(|at| !due(*at))
        };
        let (ready, keep): (Vec<_>, Vec<_>) = std::mem::take(&mut self.renames)
            .into_iter()
            .partition(|(f, t, at)| due(*at) && !busy(f, &self.pending) && !busy(t, &self.pending));
        self.renames = keep;
        for (from, to, _) in ready {
            self.pending.remove(&from);
            self.pending.remove(&to);
            if !self.paired_rename(w, &from, &to, &mut out) {
                self.examine(w, &from, &mut listing, &mut out);
                self.examine(w, &to, &mut listing, &mut out);
            }
        }
        // A half of a rename still waiting to pair waits with it (its hint and the pairing land
        // microseconds apart, so the hint alone can fall due first).
        let pairing: std::collections::HashSet<&str> = self
            .renames
            .iter()
            .flat_map(|(f, t, _)| [f.as_str(), t.as_str()])
            .collect();
        let mut paths: Vec<String> = self
            .pending
            .iter()
            .filter(|(p, at)| due(self.hold_until(p, **at)) && !pairing.contains(p.as_str()))
            .map(|(p, _)| p.clone())
            .collect();
        // Declined paths first, so an alias id moves to its winner before the winner is bound.
        paths.sort_by_key(|p| (w.index.admit(p).is_ok(), p.clone()));
        for p in paths {
            self.pending.remove(&p);
            self.moving_from.remove(&p);
            self.examine(w, &p, &mut listing, &mut out);
        }
        out
    }

    /// A notify-paired rename of one file whose content moved unchanged.
    fn paired_rename(
        &mut self,
        w: &mut VaultWriter,
        from: &str,
        to: &str,
        out: &mut Vec<VaultEvent>,
    ) -> bool {
        let to_full = self.root.join(to);
        let Ok(md) = std::fs::metadata(&to_full) else {
            return false;
        };
        if !md.is_file() || self.root.join(from).symlink_metadata().is_ok() {
            return false;
        }
        // `from` is either a path the watcher has seen unchanged, or one the writer just put
        // there and the watcher has not flushed yet (its live echo carries the content hash).
        let seen_same = match self.seen.get(from) {
            Some(prev) if !prev.same(&md) => return false,
            Some(_) => true,
            None => false,
        };
        let Ok(bytes) = std::fs::read(&to_full) else {
            return false;
        };
        let h = ContentHash::of(&bytes);
        if !seen_same && !w.echoes.is_written(from, &h) {
            return false;
        }
        self.seen.remove(from);
        let canonical = std::fs::canonicalize(&to_full).ok();
        let mut st = Stat::of(&md, canonical.clone());
        st.hash = Some(h.clone());
        self.seen.insert(to.to_string(), st);
        let echo = w.echoes.take_match(to, Some(&h));
        w.echoes.take_match(from, None);
        if !seen_same {
            w.echoes.take_match(from, Some(&h)); // the writer's state at `from`, now moved on
        }
        if echo == Some(Echo::Indexed) {
            return true; // the writer's own move: already reported by the writer
        }
        let (m, c) = file_times(&md);
        let res = match w.index.rename_file(from, to) {
            Ok(_) | Err(cv_index::Error::NotFound(_)) => w
                .index
                .upsert_file(to, &bytes, m, c, &canonical.unwrap_or_default())
                .map(|_| ()),
            Err(e) => Err(e),
        };
        if let Err(e) = res {
            tracing::warn!(from, to, error = %e, "index update for external rename failed");
        }
        if echo.is_some() {
            return true;
        }
        let id = external_id(w.moved_external(from, to));
        out.push(VaultEvent {
            path: to.to_string(),
            kind: EventKind::Renamed {
                from: from.to_string(),
            },
            origin: Origin::External,
            id,
            hash: Some(ContentHash::of(&bytes)),
        });
        true
    }

    /// Re-examines one path (a folder expands to its files, current and previously seen; the
    /// current ones filtered from a discovery, so folder links follow the one link policy).
    /// `listing` is the flush's one discovery, walked on the first folder that needs it.
    fn examine(
        &mut self,
        w: &mut VaultWriter,
        path: &str,
        listing: &mut Option<Vec<String>>,
        out: &mut Vec<VaultEvent>,
    ) {
        let full = self.root.join(path);
        let md = std::fs::metadata(&full).ok();
        if md.as_ref().is_some_and(|m| m.is_dir())
            || (md.is_none() && !self.seen.contains_key(path))
        {
            let prefix = format!("{path}/");
            let mut files: Vec<String> = self
                .seen
                .keys()
                .filter(|k| k.starts_with(&prefix))
                .cloned()
                .collect();
            if md.is_some() {
                let all = listing.get_or_insert_with(|| {
                    discover_root(&self.root)
                        .map(|d| d.files.into_iter().map(|f| f.path).collect())
                        .unwrap_or_default()
                });
                files.extend(all.iter().filter(|p| listed_under(path, p)).cloned());
            }
            files.sort();
            files.dedup();
            for f in files {
                self.examine_file(w, &f, out);
            }
            return;
        }
        self.examine_file(w, path, out);
    }

    fn examine_file(&mut self, w: &mut VaultWriter, path: &str, out: &mut Vec<VaultEvent>) {
        self.set.refresh_link(path, w.index.ownership());
        if w.index.admit(path).is_err() {
            self.retire_declined(w, path, out);
            return;
        }
        let full = self.root.join(path);
        let md = match std::fs::metadata(&full) {
            Ok(md) if md.is_file() => md,
            Ok(_) => return,
            Err(_) => {
                if self.seen.remove(path).is_none() {
                    return; // created and gone between hints: nothing to report
                }
                match w.echoes.take_match(path, None) {
                    Some(Echo::Indexed) => {}
                    echo => {
                        if let Err(e) = w.index.remove_file(path) {
                            tracing::warn!(path, error = %e, "index update for external delete failed");
                        }
                        if echo.is_none() {
                            let id = external_id(w.note_ids_mut().retired(path, None));
                            out.push(VaultEvent {
                                path: path.to_string(),
                                kind: EventKind::Deleted { replaced_by: None },
                                origin: Origin::External,
                                id,
                                hash: None,
                            });
                        }
                    }
                }
                return;
            }
        };
        let prev = self.seen.get(path).cloned();
        if prev.as_ref().is_some_and(|p| p.same(&md)) {
            return;
        }
        let forced = prev.as_ref().is_some_and(|p| p.force);
        let bytes = match std::fs::read(&full) {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!(path, error = %e, "reading changed file failed");
                return;
            }
        };
        let h = ContentHash::of(&bytes);
        let canonical = std::fs::canonicalize(&full).ok();
        let mut stat = Stat::of(&md, canonical.clone());
        stat.hash = Some(h.clone());
        self.seen.insert(path.to_string(), stat);
        if !forced && prev.as_ref().and_then(|p| p.hash.as_ref()) == Some(&h) {
            return;
        }
        let echo = w.echoes.take_match(path, Some(&h));
        if echo != Some(Echo::Indexed) {
            let (m, c) = file_times(&md);
            if let Err(e) = w
                .index
                .upsert_file(path, &bytes, m, c, &canonical.unwrap_or_default())
            {
                tracing::warn!(path, error = %e, "index update for external change failed");
            }
        }
        if echo.is_some() {
            return; // the writer's own mutation: already reported by the writer
        }
        let id = external_id(w.bind_note(path));
        out.push(VaultEvent {
            path: path.to_string(),
            kind: if prev.is_none() {
                EventKind::Created
            } else {
                EventKind::Modified
            },
            origin: Origin::External,
            id,
            hash: Some(h),
        });
    }

    /// A seen path the ownership map now declines (its link lost to another alias, looped or
    /// went dangling — Decision 5): its row is dropped, and its id follows the WP-2a rule — it
    /// moves to the winning path when that has none (reported as a rename), else it retires.
    fn retire_declined(&mut self, w: &mut VaultWriter, path: &str, out: &mut Vec<VaultEvent>) {
        if self.seen.remove(path).is_none() {
            return;
        }
        if let Err(e) = w.index.remove_file(path) {
            tracing::warn!(path, error = %e, "index update for a declined path failed");
        }
        let winner = w.index.ownership().winner_of(path);
        let id = match w.note_ids_mut().reassign_declined(path, winner.as_deref()) {
            Ok(Reassigned::Moved(id)) => {
                out.push(VaultEvent {
                    path: winner.unwrap_or_default(),
                    kind: EventKind::Renamed {
                        from: path.to_string(),
                    },
                    origin: Origin::External,
                    id: Some(id),
                    hash: None,
                });
                return;
            }
            Ok(Reassigned::Retired(id)) => Some(id),
            Err(e) => {
                tracing::warn!(error = %e, "note id: external transition not recorded");
                None
            }
        };
        out.push(VaultEvent {
            path: path.to_string(),
            kind: EventKind::Deleted { replaced_by: None },
            origin: Origin::External,
            id,
            hash: None,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{EventKind as K, ModifyKind, RenameMode};

    fn name(mode: RenameMode, paths: &[&Path]) -> notify::Event {
        paths.iter().fold(
            notify::Event::new(K::Modify(ModifyKind::Name(mode))),
            |e, p| e.add_path(p.to_path_buf()),
        )
    }

    /// WP-3 (plan test-flake-pass): a rename source stays held past the debounce until its
    /// `Both` half pairs it, so a notify-thread stall cannot split an external rename.
    #[test]
    fn unpaired_rename_source_is_held_until_paired() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("c.md"), "C").unwrap();
        let deb = Duration::from_millis(50);
        let mut disc = discover_root(dir.path()).unwrap();
        let files = std::mem::take(&mut disc.files);
        let own = disc.ownership;
        let mut st = WatchState::seed_from(dir.path(), deb, &files, &own);
        let (c, d) = (dir.path().join("c.md"), dir.path().join("d.md"));
        st.on_notify(&name(RenameMode::From, &[&c]), &own);
        let wait = st.next_due(Instant::now()).unwrap();
        assert!(wait > deb * 4, "From half held for the grace, got {wait:?}");
        st.on_notify(&name(RenameMode::To, &[&d]), &own);
        st.on_notify(&name(RenameMode::Both, &[&c, &d]), &own);
        assert!(st.moving_from.is_empty());
        assert!(st.next_due(Instant::now()).unwrap() <= deb);
    }
}
