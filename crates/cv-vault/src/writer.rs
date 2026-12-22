//! [`VaultWriter`]: the single writer (I2). Owns the [`VaultFs`] and the `index.db` writer handle;
//! every vault mutation goes through it as a content-hash CAS.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::time::Duration;

use cv_index::{Index, LinkRow};

use crate::apply::Left;
use crate::error::{Result, VaultError};
use crate::fs::VaultFs;
use crate::hash::ContentHash;
use crate::note_id::{IdResult, NoteId, NoteIdSink, NoteLocation};
use crate::path::{is_ignored, validate_rel_path};
use crate::rewrite::rewrite_note;
use crate::trash::{TrashReason, TrashRecord};
use crate::watcher::{Echo, Echoes, EventKind, Origin, Resync, VaultEvent};
use cv_index::{DiscoveredFile, Discovery, file_times};

/// One mutation, as [`VaultWriter::guard`] sees it.
#[derive(Debug, Clone, Copy)]
enum Op<'a> {
    Write(&'a str),
    Touch(&'a str),
    Remove(&'a str),
    Move(&'a str, &'a str),
    FolderRename(&'a str, &'a str),
}

/// What a rename did to inbound links.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RenameOutcome {
    /// Source notes whose links were rewritten (post-rename paths), sorted.
    pub rewritten: Vec<String>,
    /// Source notes skipped because they changed since the index saw them (never clobbered).
    pub skipped_conflicts: Vec<String>,
    /// Folder renames only: files moved (post-rename paths), sorted.
    pub moved: Vec<String>,
    /// Folder renames only: `(source path, reason)` for files left in place (pre-flight
    /// collision, hash read failure, or a per-file move error), sorted.
    pub failed: Vec<(String, String)>,
}

impl RenameOutcome {
    fn merge(&mut self, other: RenameOutcome) {
        self.rewritten.extend(other.rewritten);
        self.skipped_conflicts.extend(other.skipped_conflicts);
        self.rewritten.sort();
        self.rewritten.dedup();
        self.skipped_conflicts.sort();
        self.skipped_conflicts.dedup();
        self.moved.extend(other.moved);
        self.moved.sort();
        self.failed.extend(other.failed);
        self.failed.sort();
    }
}

/// The vault writer; see the module docs. Run it on one thread ([`crate::spawn_writer`]).
pub struct VaultWriter {
    pub(crate) fs: VaultFs,
    pub(crate) index: Index,
    pub(crate) echoes: Echoes,
    /// Trash records not yet handed to a sink (plan tidiness-trash-orphans WP-1).
    trash_records: Vec<TrashRecord>,
    trash_sink: Option<TrashSink>,
    /// Events the writer sends itself (plan note-path-continuity D1): those of its own mutations,
    /// and those of an apply. `None` without a watcher.
    pub(crate) events: Option<Sender<VaultEvent>>,
    /// The note-id binding (plan note-identity D1), written at the transition sites.
    pub(crate) ids: Box<dyn NoteIdSink>,
    /// Decision 3: `Some` inside an automation scope ([`Self::automation`]), holding the vault
    /// paths whose removal or move the guard skipped.
    automation: Option<Vec<String>>,
    /// A requested watch-set refresh (plan folder-links-follow WP-2b), until the watcher thread
    /// takes it.
    watch_resync: Option<Resync>,
    /// The files of the writer's last vault discovery, not yet consumed by the watcher (its
    /// seed at start-up, its resync after a `.gitignore` rebuild): one walk serves both.
    pub(crate) walked: Option<Vec<DiscoveredFile>>,
    /// Paths an apply left behind, until the watcher takes them over as seen.
    pub(crate) left: Vec<Left>,
    /// An index update of an apply failed; the next [`Self::applied_all`] reconciles.
    pub(crate) index_behind: bool,
    /// The generation the watcher's resync rebuilt for a `.gitignore` change, until the event
    /// bridge's [`Self::ignore_rebuild`] takes it instead of rebuilding again. Publication is
    /// not its job: every committed generation goes through [`Self::publish_generation`].
    ignore_generation: Option<u64>,
    /// The one publisher of committed generations (plan index-generation-always-published).
    generation_sink: Option<GenerationSink>,
    /// The newest generation handed to `generation_sink` (or the baseline at install), so an
    /// older one is never announced after a newer one.
    published_generation: u64,
}

/// Receives each index generation the writer commits after [`VaultWriter::set_generation_sink`]
/// (the daemon broadcasts `index_generation{n}`), strictly increasing. Runs on the writer
/// thread: it must only hand the number off (e.g. a channel send), never block.
pub type GenerationSink = Box<dyn FnMut(u64) + Send>;

/// Receives each [`TrashRecord`] right after its move (the daemon persists it to `trash_entries`).
/// Runs on the writer thread: it must only hand the record off (e.g. a channel send), never block.
pub type TrashSink = Box<dyn FnMut(TrashRecord) + Send>;

impl std::fmt::Debug for VaultWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VaultWriter")
            .field("fs", &self.fs)
            .finish_non_exhaustive()
    }
}

/// Default lifetime of a recorded echo.
pub(crate) const DEFAULT_ECHO_TTL: Duration = Duration::from_secs(5);

impl VaultWriter {
    /// A writer over `fs` and the index writer handle `index` (which must index `fs.root()`),
    /// keeping note ids through `ids`.
    pub fn new(fs: VaultFs, index: Index, ids: Box<dyn NoteIdSink>) -> Self {
        Self {
            fs,
            index,
            echoes: Echoes::new(DEFAULT_ECHO_TTL),
            trash_records: Vec::new(),
            trash_sink: None,
            events: None,
            ids,
            automation: None,
            watch_resync: None,
            walked: None,
            left: Vec::new(),
            index_behind: false,
            ignore_generation: None,
            generation_sink: None,
            published_generation: 0,
        }
    }

    /// Opens the index at base path `index_base` for `fs.root()`, creating it when there is none
    /// and rebuilding it on a schema/generation mismatch (D14: derived, never migrated).
    /// One vault discovery feeds the index and, kept for it, the watcher's seed.
    pub fn open(fs: VaultFs, index_base: &Path, ids: Box<dyn NoteIdSink>) -> Result<Self> {
        let root = fs.root().to_path_buf();
        let mut disc = cv_index::discover_listing(&root, &is_ignored)?;
        let files = std::mem::take(&mut disc.files);
        let index = match Index::open(index_base) {
            Ok(mut i) => {
                // Reconcile loads the `.gitignore` rules and folder-link ownership itself.
                // Catch up with changes made while the daemon was stopped (I4: no events).
                let started = std::time::Instant::now();
                match i.reconcile_with(&files, disc) {
                    Ok(c) => {
                        tracing::info!(
                            added = c.added,
                            updated = c.updated,
                            removed = c.removed,
                            unchanged = c.unchanged,
                            elapsed_ms =
                                u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                            "index reconciled with the vault"
                        );
                        i
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "index reconcile failed; rebuilding");
                        drop(i);
                        Index::create(fs.root(), index_base)?
                    }
                }
            }
            Err(
                cv_index::Error::NoIndex(_)
                | cv_index::Error::SchemaMismatch { .. }
                | cv_index::Error::GenerationMismatch { .. },
            ) => Index::create_with(index_base, &files, disc)?,
            Err(e) => return Err(e.into()),
        };
        let mut w = Self::new(fs, index, ids);
        w.walked = Some(files);
        Ok(w)
    }

    /// Echo entries expire after `ttl` (tests use short values).
    pub fn with_echo_ttl(mut self, ttl: Duration) -> Self {
        self.echoes = Echoes::new(ttl);
        self
    }

    /// The filesystem.
    pub fn fs(&self) -> &VaultFs {
        &self.fs
    }

    /// The filesystem, mutably.
    pub fn fs_mut(&mut self) -> &mut VaultFs {
        &mut self.fs
    }

    /// The index (writer handle).
    pub fn index(&self) -> &Index {
        &self.index
    }

    /// Rebuilds the index from the live root; on failure reopens the newest generation so the
    /// writer converges (cv-index contract).
    pub fn rebuild(&mut self) -> Result<u64> {
        let root = self.fs.root().to_path_buf();
        let r = self.index.rebuild(&root);
        self.rebuilt_or_reopened(r)
    }

    /// [`Self::rebuild`] over an already-walked discovery (`files` plus `disc`'s rules and
    /// ownership), recording the generation for [`Self::ignore_rebuild`]: the watcher's resync
    /// after a `.gitignore` change.
    pub(crate) fn rebuild_ignored(
        &mut self,
        files: &[DiscoveredFile],
        disc: Discovery,
    ) -> Result<u64> {
        let r = self.index.rebuild_with(files, disc);
        let g = self.rebuilt_or_reopened(r)?;
        self.ignore_generation = Some(g);
        Ok(g)
    }

    /// The `.gitignore` rebuild the event bridge runs for an ignore-file event, returning the
    /// generation to publish. For an [`Origin::External`] event the watcher's resync has already
    /// rebuilt from its one discovery (it runs before the event is emitted), so that generation is
    /// returned. Otherwise one discovery rebuilds the index and, with a watcher, is handed to the
    /// watch refresh it requests. An apply sends no event for a `.gitignore` it changed: the watcher
    /// sees the file by itself and reports it as external.
    pub fn ignore_rebuild(&mut self, origin: Origin) -> Result<u64> {
        if let Some(g) = self.ignore_generation.take()
            && origin == Origin::External
        {
            return Ok(g);
        }
        let root = self.fs.root().to_path_buf();
        let mut disc = cv_index::discover_listing(&root, &is_ignored)?;
        let files = std::mem::take(&mut disc.files);
        let r = self.index.rebuild_with(&files, disc);
        let g = self.rebuilt_or_reopened(r)?;
        if self.events.is_some() {
            self.walked = Some(files);
            self.request_watch_resync(Resync::Refresh);
        }
        Ok(g)
    }

    /// A rebuild's result; on failure reopens the newest generation so the writer converges
    /// (cv-index contract).
    fn rebuilt_or_reopened(&mut self, r: cv_index::Result<u64>) -> Result<u64> {
        let root = self.fs.root().to_path_buf();
        match r {
            Ok(g) => {
                self.publish_generation(g);
                Ok(g)
            }
            Err(e) => {
                let base = self.index.base_path().to_path_buf();
                match Index::open(&base) {
                    Ok(mut i) => {
                        // A reopened generation has no rules or ownership yet.
                        match cv_index::discover(&root) {
                            Ok(d) => i.set_discovery(d),
                            Err(e) => {
                                tracing::warn!(error = %e, "vault discovery failed; rules kept");
                            }
                        }
                        self.index = i;
                        // Recovery may adopt a generation newer than the last announced one.
                        if let Ok(g) = self.index.generation() {
                            self.publish_generation(g);
                        }
                    }
                    Err(e2) => tracing::warn!(error = %e2, "reopening index after failed rebuild"),
                }
                Err(e.into())
            }
        }
    }

    /// Installs the generation publisher. The current generation (the one `open` created or
    /// reopened) is the baseline and is not announced; each later commit newer than the last
    /// announced generation is.
    pub fn set_generation_sink(&mut self, sink: GenerationSink) {
        self.published_generation = self.index.generation().unwrap_or(0);
        self.generation_sink = Some(sink);
    }

    /// Hands `g` to the generation sink when it is newer than the last one announced.
    fn publish_generation(&mut self, g: u64) {
        if g <= self.published_generation {
            return;
        }
        if let Some(sink) = &mut self.generation_sink {
            self.published_generation = g;
            sink(g);
        }
    }

    /// Reads `path` as the filesystem sees it.
    pub fn read(&self, path: &str) -> Result<Option<Vec<u8>>> {
        self.fs.read(path)
    }

    /// Indexes a just-written live file and records its echo. An index failure is logged and
    /// the echo is recorded [`Echo::Unindexed`], so the watcher re-applies the change to the
    /// index (but still drops the event: the writer reports it).
    fn index_written(&mut self, path: &str, bytes: &[u8], full: &Path, hash: &ContentHash) {
        let res = std::fs::metadata(full)
            .map_err(|e| crate::error::io(full, e))
            .and_then(|md| {
                let (m, c) = file_times(&md);
                let canonical = self.canonical(path);
                Ok(self.index.upsert_file(path, bytes, m, c, &canonical)?)
            });
        match res {
            Ok(_) => self
                .echoes
                .register(path, Some(hash.clone()), Echo::Indexed),
            Err(e) => {
                tracing::warn!(path, error = %e, "index update after write failed");
                self.echoes
                    .register(path, Some(hash.clone()), Echo::Unindexed);
            }
        }
    }

    /// `path`'s canonical location as the index records it (empty when it cannot be resolved).
    fn canonical(&self, path: &str) -> PathBuf {
        std::fs::canonicalize(self.fs.root().join(path)).unwrap_or_default()
    }

    /// Hands the writer its event sender (the watcher thread's channel).
    pub(crate) fn set_event_sender(&mut self, tx: Sender<VaultEvent>) {
        self.events = Some(tx);
    }

    /// The note-id sink (the watcher retires External transitions through it; binds and moves
    /// go through the admission-gated [`Self::bind_note`] / [`Self::moved_external`]).
    pub(crate) fn note_ids_mut(&mut self) -> &mut dyn NoteIdSink {
        self.ids.as_mut()
    }

    /// The watcher's External move, gated like [`Self::bind_note`] on the destination (plan
    /// folder-links-follow WP-2b): a declined path never gets an id.
    pub(crate) fn moved_external(&mut self, from: &str, to: &str) -> IdResult<NoteId> {
        self.index.admit(to)?;
        self.ids.moved(from, to)
    }

    /// Asks the watcher (if any) to recompute folder-link ownership and refresh its watch set
    /// after the current job — the one seam a link change, a `.gitignore` rebuild and an
    /// overflow share (plan folder-links-follow WP-2b). [`Resync::Full`] drops and re-adds every
    /// registration and reconciles the whole vault (the `Rescan` resync); requests merge as the
    /// stronger. Without a watcher it is a no-op.
    pub fn request_watch_resync(&mut self, r: Resync) {
        self.watch_resync = self.watch_resync.max(Some(r));
    }

    /// Takes a pending [`Self::request_watch_resync`].
    pub(crate) fn take_watch_resync(&mut self) -> Option<Resync> {
        self.watch_resync.take()
    }

    /// Takes the paths applies left behind since the last call.
    pub(crate) fn take_left(&mut self) -> Vec<Left> {
        std::mem::take(&mut self.left)
    }

    /// Takes the files of the writer's last discovery not yet consumed by the watcher.
    pub(crate) fn take_walked(&mut self) -> Option<Vec<DiscoveredFile>> {
        self.walked.take()
    }

    /// The id of the file at `path`, minted if it has none. Runs on the writer thread, so it
    /// observes every mutation that returned before it (plan note-identity D2 `bind_note`; call
    /// through [`crate::WriterHandle::bind_note`]).
    /// A path the ownership map declines (a losing alias, loop or dangling link, Decision 5) is
    /// never bound.
    pub fn bind_note(&mut self, path: &str) -> IdResult<NoteId> {
        self.index.admit(path)?;
        self.ids.bind(path)
    }

    /// Decision 5's admission rule over `paths`: [`VaultError::Declined`] for the first path
    /// reached through a losing alias, loop or dangling link. [`Self::guard`] runs it before every
    /// mutation, so an alias never gets a file write, an index row or a note id.
    pub fn admit(&self, paths: &[&str]) -> Result<()> {
        for p in paths {
            self.index.admit(p)?;
        }
        Ok(())
    }

    /// Where `id` is now; writer-thread ordered like [`Self::bind_note`].
    pub fn locate_note(&mut self, id: NoteId) -> IdResult<NoteLocation> {
        self.ids.locate(id)
    }

    /// Makes the retired `id` live again at `path` (plan note-identity D3, storage half); `false`
    /// if it cannot be (unknown, live elsewhere, or `path` taken).
    pub fn revive_note(&mut self, id: NoteId, path: &str) -> IdResult<bool> {
        self.ids.revive(id, path)
    }

    /// Runs `f` as automation (a step's writer job, Decision 3): every delete, trash or move
    /// inside it whose canonical location is outside the vault root is skipped with
    /// [`VaultError::AutomationSkipped`] — whatever the link-write roots say — and its paths
    /// (both endpoints for a move) are returned beside `f`'s result. User RPCs never enter this
    /// scope, so they follow Decision 2 only.
    pub fn automation<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> (T, Vec<String>) {
        let outer = self.automation.replace(Vec::new());
        let out = f(self);
        let skipped = std::mem::replace(&mut self.automation, outer).unwrap_or_default();
        if let Some(o) = &mut self.automation {
            o.extend(skipped.iter().cloned());
        }
        (out, skipped)
    }

    /// The one guard every mutator starts with, and the authoritative admission layer: the
    /// index's own re-check in `upsert_file` / `rename_file` is only its backstop. It validates
    /// the paths and admits them (Decision 5) for every operation, then applies what the
    /// operation owes:
    /// - write and touch stay confined by Decision 2's entry-versus-referent rule in
    ///   [`VaultFs`] and are **never** skipped by the automation scope (an automation write
    ///   through a link under a write root is allowed);
    /// - remove, trash and move apply Decision 3's automation skip ([`Self::automation_guard`]);
    /// - a folder rename refuses unconditionally (Decision 4) a folder reached through a link —
    ///   at the source, the destination or anywhere under the source — whatever the scope.
    fn guard(&mut self, op: Op<'_>) -> Result<()> {
        let (first, second) = match op {
            Op::Write(p) | Op::Touch(p) | Op::Remove(p) => (p, None),
            Op::Move(from, to) | Op::FolderRename(from, to) => (from, Some(to)),
        };
        let paths: Vec<&str> = std::iter::once(first).chain(second).collect();
        for p in &paths {
            validate_rel_path(p)?;
        }
        self.admit(&paths)?;
        match op {
            Op::Write(_) | Op::Touch(_) => Ok(()),
            Op::Remove(_) | Op::Move(..) => self.automation_guard(&paths),
            Op::FolderRename(from, to) => self.refuse_folder_links(from, to),
        }
    }

    /// Decision 4: a folder rename never moves a file through a link, at the source (the folder
    /// itself, or a folder link anywhere under it) or the destination.
    fn refuse_folder_links(&self, from: &str, to: &str) -> Result<()> {
        let refuse = |path: &str, reason: &str| VaultError::LinkWriteRefused {
            path: path.to_string(),
            reason: reason.to_string(),
        };
        if self.fs.dir_through_link(from) {
            return Err(refuse(from, "the folder is reached through a folder link"));
        }
        if self.fs.dir_through_link(to) {
            return Err(refuse(to, "the destination runs through a folder link"));
        }
        if let Some(link) = self.fs.folder_link_under(from) {
            return Err(refuse(
                &link,
                "a folder link inside the folder would be renamed through",
            ));
        }
        Ok(())
    }

    /// Decision 3's skip, for removals and moves only: inside an automation scope, skips (and
    /// records) an operation on `paths` when any of them lies outside the vault root.
    fn automation_guard(&mut self, paths: &[&str]) -> Result<()> {
        if self.automation.is_none() || !paths.iter().any(|p| self.fs.outside_root(p)) {
            return Ok(());
        }
        let first = paths.first().copied().unwrap_or_default().to_string();
        tracing::info!("automation skipped a removal or move outside the vault root");
        if let Some(s) = &mut self.automation {
            s.extend(paths.iter().map(|p| (*p).to_string()));
        }
        Err(VaultError::AutomationSkipped { path: first })
    }

    /// Bumps `path`'s mtime to now, confined like a write (the attachment-reuse touch).
    pub fn touch(&mut self, path: &str) -> Result<()> {
        self.guard(Op::Touch(path))?;
        self.fs.touch(path)
    }

    /// Emits the event of one of the writer's own mutations (`Origin::Daemon`), synchronously. The
    /// changes of an apply are not its own: they go out as `Origin::External` through
    /// [`Self::send_events`].
    fn emit(&self, path: &str, kind: EventKind, id: Option<NoteId>, hash: Option<&ContentHash>) {
        if let Some(tx) = &self.events
            && tx
                .send(VaultEvent {
                    path: path.to_string(),
                    kind,
                    origin: Origin::Daemon,
                    id,
                    hash: hash.cloned(),
                })
                .is_err()
        {
            tracing::debug!("vault event dropped: no subscriber");
        }
    }

    /// CAS write: `expected` is the hash the caller read (`None` = must not exist). Returns the
    /// new hash.
    pub fn write(
        &mut self,
        path: &str,
        bytes: &[u8],
        expected: Option<ContentHash>,
    ) -> Result<ContentHash> {
        let kind = if expected.is_none() {
            EventKind::Created
        } else {
            EventKind::Modified
        };
        self.guard(Op::Write(path))?;
        let (h, full) = self.fs.put(path, bytes, expected.as_ref())?;
        self.index_written(path, bytes, &full, &h);
        // Decision 4: a binding failure is reported after the event (the file is written and
        // not rolled back); startup repair reconciles a row left stale.
        let id = self.ids.bind(path);
        self.emit(path, kind, id.as_ref().ok().copied(), Some(&h));
        id?;
        Ok(h)
    }

    /// Creates `path`; [`VaultError::Exists`] if it exists.
    pub fn create(&mut self, path: &str, bytes: &[u8]) -> Result<ContentHash> {
        if self.fs.read(path)?.is_some() {
            return Err(VaultError::Exists(path.to_string()));
        }
        self.write(path, bytes, None)
    }

    /// Recoverable delete (into `.trash/`). CAS on `expected`.
    pub fn delete(&mut self, path: &str, expected: ContentHash) -> Result<()> {
        self.delete_with(path, expected, false)
    }

    /// Round 11 WP-1 (Decision 1): [`Self::delete`] of a note absorbed by `by` (auto-file's
    /// replacement / containment trash). The writer emits `Deleted { replaced_by: Some(by) }`
    /// itself, so the bridge sends
    /// `file_changed { kind: deleted, replaced_by }` and clients retarget instead.
    pub fn delete_replaced(&mut self, path: &str, expected: ContentHash, by: &str) -> Result<()> {
        self.remove(path, expected, false, TrashReason::Replaced, Some(by))
    }

    /// Recoverable delete recorded with `reason` (WP-2's sweep passes [`TrashReason::Orphan`]).
    pub fn trash_with_reason(
        &mut self,
        path: &str,
        expected: ContentHash,
        reason: TrashReason,
    ) -> Result<()> {
        self.remove(path, expected, false, reason, None)
    }

    /// Installs the trash-record sink; records queued before it are handed over now.
    pub fn set_trash_sink(&mut self, mut sink: TrashSink) {
        for r in self.trash_records.drain(..) {
            sink(r);
        }
        self.trash_sink = Some(sink);
    }

    /// Drains the queued trash records (only filled while no sink is installed).
    pub fn take_trash_records(&mut self) -> Vec<TrashRecord> {
        std::mem::take(&mut self.trash_records)
    }

    /// [`Self::delete`] with a mode: `permanent` removes the file outright instead of the
    /// `.trash/` move.
    pub fn delete_with(
        &mut self,
        path: &str,
        expected: ContentHash,
        permanent: bool,
    ) -> Result<()> {
        self.remove(path, expected, permanent, TrashReason::Deleted, None)
    }

    /// The one delete path: CAS remove, then a [`TrashRecord`] for a recoverable move (only
    /// after the move succeeded, so a record never names a file that was not moved).
    fn remove(
        &mut self,
        path: &str,
        expected: ContentHash,
        permanent: bool,
        reason: TrashReason,
        replaced_by: Option<&str>,
    ) -> Result<()> {
        self.guard(Op::Remove(path))?;
        if let Some(moved) = self.fs.remove_with(path, &expected, permanent)? {
            let trashed_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
            let rec = TrashRecord {
                moved,
                original_path: path.to_string(),
                trashed_ms,
                reason,
            };
            match &mut self.trash_sink {
                Some(s) => s(rec),
                None => self.trash_records.push(rec),
            }
        }
        match self.index.remove_file(path) {
            Ok(_) => self.echoes.register(path, None, Echo::Indexed),
            Err(e) => {
                tracing::warn!(path, error = %e, "index update after delete failed");
                self.echoes.register(path, None, Echo::Unindexed);
            }
        }
        let id = self.ids.retired(path, replaced_by);
        self.emit(
            path,
            EventKind::Deleted {
                replaced_by: replaced_by.map(str::to_string),
            },
            id.as_ref().ok().copied(),
            None,
        );
        id?;
        Ok(())
    }

    /// Deletes `note` (CAS on its current hash, `permanent` as in [`Self::delete_with`]), then
    /// each of `attachments` that no indexed file other than `note` references *at this moment*
    /// (plan editor-ui-round-3 WP-3: never removes a path referenced after the preview). Returns
    /// `(removed, skipped)`; `removed` starts with the note.
    pub fn delete_note(
        &mut self,
        note: &str,
        attachments: &[String],
        permanent: bool,
    ) -> Result<(Vec<String>, Vec<String>)> {
        let h = self
            .fs
            .hash(note)?
            .ok_or_else(|| VaultError::NotFound(note.to_string()))?;
        self.delete_with(note, h, permanent)?;
        let mut removed = vec![note.to_string()];
        let mut skipped = Vec::new();
        for a in attachments {
            if a == note || cv_index::referenced_elsewhere(&self.index.query(), a, note)? {
                skipped.push(a.clone());
                continue;
            }
            let Some(ah) = self.fs.hash(a)? else {
                skipped.push(a.clone());
                continue;
            };
            match self.remove(a, ah, permanent, TrashReason::NoteAttachment, None) {
                Ok(()) => removed.push(a.clone()),
                Err(e) => {
                    tracing::warn!(path = %a, error = %e, "delete_note: attachment kept");
                    skipped.push(a.clone());
                }
            }
        }
        Ok((removed, skipped))
    }

    /// Whether the index's view of `src` still matches what the filesystem holds (size and mtime
    /// equal the indexed row).
    fn fresh(&self, src: &str, bytes: &[u8]) -> Result<bool> {
        let Some(row) = self.index.query().file(src)? else {
            return Ok(false);
        };
        let full = self.fs.root().join(src);
        let md = std::fs::metadata(&full).map_err(|e| crate::error::io(&full, e))?;
        let (m, _) = file_times(&md);
        Ok(usize::try_from(row.size).ok() == Some(bytes.len()) && row.mtime == m)
    }

    /// The inbound links of `from`, grouped by source note: the notes a rename of `from` rewrites.
    fn backlink_groups(&self, from: &str) -> Result<BTreeMap<String, Vec<LinkRow>>> {
        let mut groups: BTreeMap<String, Vec<LinkRow>> = BTreeMap::new();
        for row in self.index.query().backlinks(from)? {
            groups.entry(row.src_path.clone()).or_default().push(row);
        }
        Ok(groups)
    }

    /// Every path renaming `from` to `to` touches: both endpoints plus the backlink sources it
    /// rewrites (the same grouping [`Self::rename`] gathers). Daemon hold checks use it.
    pub fn rename_touched(&self, from: &str, to: &str) -> Result<Vec<String>> {
        let mut touched = vec![from.to_owned(), to.to_owned()];
        touched.extend(self.backlink_groups(from)?.into_keys());
        Ok(touched)
    }

    /// Renames `from` to `to` (CAS on `expected`), then rewrites inbound links (Obsidian's
    /// `alwaysUpdateLinks: true`): see [`crate::rewrite`]'s rules. Source notes that changed
    /// since the index saw them are skipped and reported, never clobbered.
    pub fn rename(&mut self, from: &str, to: &str, expected: ContentHash) -> Result<RenameOutcome> {
        self.guard(Op::Move(from, to))?;
        if self.fs.read(to)?.is_some() {
            return Err(VaultError::Exists(to.to_string()));
        }
        let mut groups = self.backlink_groups(from)?;
        // The moved note's own folder-relative outgoing links (to other files) are rebased onto
        // its new folder in the same CAS write as its self-link rewrites.
        let outgoing: Vec<LinkRow> = self
            .index
            .query()
            .outgoing(from)?
            .into_iter()
            .filter(|l| l.span.is_some() && l.resolved_path.as_deref().is_some_and(|r| r != from))
            .collect();
        if !outgoing.is_empty() {
            groups.entry(from.to_string()).or_default();
        }
        let mut outcome = RenameOutcome::default();
        // Freshness check before the move: remember the hash each source had.
        let mut pre: BTreeMap<String, ContentHash> = BTreeMap::new();
        for src in groups.keys() {
            let new_src = if src == from { to } else { src.as_str() };
            match self.fs.read(src)? {
                Some(b) if self.fresh(src, &b)? => {
                    pre.insert(src.clone(), ContentHash::of(&b));
                }
                _ => outcome.skipped_conflicts.push(new_src.to_string()),
            }
        }
        let moved = self.index.query().file(from)?.map(|r| r.id);
        let (h, full) = self.fs.move_file(from, to, &expected)?;
        let bytes = self
            .fs
            .read(to)?
            .ok_or_else(|| VaultError::NotFound(to.to_string()))?;
        let res = (|| -> Result<()> {
            match self.index.rename_file(from, to) {
                Ok(_) | Err(cv_index::Error::NotFound(_)) => {}
                Err(e) => return Err(e.into()),
            }
            let md = std::fs::metadata(&full).map_err(|e| crate::error::io(&full, e))?;
            let (m, c) = file_times(&md);
            self.index
                .upsert_file(to, &bytes, m, c, &self.canonical(to))?;
            Ok(())
        })();
        let echo = match res {
            Ok(()) => Echo::Indexed,
            Err(e) => {
                tracing::warn!(from, to, error = %e, "index update after rename failed");
                Echo::Unindexed
            }
        };
        self.echoes.register(from, None, echo);
        self.echoes.register(to, Some(h.clone()), echo);
        let id = self.ids.moved(from, to);
        self.emit(
            to,
            EventKind::Renamed {
                from: from.to_string(),
            },
            id.as_ref().ok().copied(),
            Some(&h),
        );
        // Decision 4: reported after the link rewrites below, which the move already committed.
        let id_failed = id.err();
        // Resolver after the rename, and the same without the moved file (uniqueness check).
        let with = self.index.resolver().clone();
        let mut without = with.clone();
        if let Some(id) = moved {
            without.remove(id, to);
        }
        for (src, links) in groups {
            let Some(pre_hash) = pre.remove(&src) else {
                continue;
            };
            let src_new = if src == from {
                to.to_string()
            } else {
                src.clone()
            };
            let src_id = if src == from {
                moved
            } else {
                self.index.query().file(&src_new)?.map(|r| r.id)
            };
            let cur = self.fs.read(&src_new)?;
            let text = match cur {
                Some(b) if ContentHash::of(&b) == pre_hash => String::from_utf8(b).ok(),
                _ => None,
            };
            let Some(text) = text else {
                outcome.skipped_conflicts.push(src_new);
                continue;
            };
            let unique = |cand: &str| match (moved, src_id) {
                (Some(m), Some(sid)) => {
                    with.resolve(&src_new, sid, cand) == Some(m)
                        && without.resolve(&src_new, sid, cand).is_none()
                }
                _ => false,
            };
            let Some(new) = rewrite_note(
                &text,
                &links,
                if src == from { &outgoing } else { &[] },
                &src_new,
                from,
                to,
                &unique,
            ) else {
                outcome.skipped_conflicts.push(src_new);
                continue;
            };
            if new == text {
                continue;
            }
            match self.write(&src_new, new.as_bytes(), Some(pre_hash)) {
                Ok(_) => outcome.rewritten.push(src_new),
                Err(VaultError::Conflict { .. }) => outcome.skipped_conflicts.push(src_new),
                Err(e) => {
                    tracing::warn!(path = %src_new, error = %e, "link rewrite write failed");
                    outcome.skipped_conflicts.push(src_new);
                }
            }
        }
        outcome.rewritten.sort();
        outcome.skipped_conflicts.sort();
        if let Some(e) = id_failed {
            return Err(e.into());
        }
        Ok(outcome)
    }

    /// Renames folder `from` to `to` by renaming every file under it (each with its current
    /// hash, each rewriting inbound links). Every target and source hash is pre-flighted before
    /// anything moves; a file that fails pre-flight or its own move is reported in
    /// [`RenameOutcome::failed`] and the rest still move, so the merged outcome always covers the
    /// files already moved. Empty live source folders are removed best-effort.
    pub fn rename_folder(&mut self, from: &str, to: &str) -> Result<RenameOutcome> {
        self.guard(Op::FolderRename(from, to))?;
        let mut outcome = RenameOutcome::default();
        let mut plan = Vec::new();
        for f in self.fs.list_files(from)? {
            let Some(rest) = f.strip_prefix(&format!("{from}/")) else {
                continue;
            };
            let target = format!("{to}/{rest}");
            match (self.fs.hash(&f), self.fs.read(&target)) {
                (Ok(None), _) => {}
                (Ok(Some(_)), Ok(Some(_))) => outcome
                    .failed
                    .push((f, VaultError::Exists(target).to_string())),
                (Ok(Some(h)), Ok(None)) => plan.push((f, target, h)),
                (Err(e), _) | (_, Err(e)) => outcome.failed.push((f, e.to_string())),
            }
        }
        for (f, target, h) in plan {
            match self.rename(&f, &target, h) {
                Ok(mut o) => {
                    o.moved.push(target);
                    outcome.merge(o);
                }
                Err(e) => {
                    tracing::warn!(path = %f, error = %e, "folder rename: file left in place");
                    outcome.failed.push((f, e.to_string()));
                }
            }
        }
        outcome.failed.sort();
        remove_empty_dirs(&self.fs.root().join(from));
        Ok(outcome)
    }
}

/// Removes `dir` and its empty subfolders (best-effort; failures are logged).
fn remove_empty_dirs(dir: &Path) {
    let mut dirs: Vec<PathBuf> = walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_dir())
        .map(|e| e.into_path())
        .collect();
    dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    for d in dirs {
        if let Err(e) = std::fs::remove_dir(&d) {
            tracing::warn!(dir = %d.display(), error = %e, "leaving non-empty or busy folder");
        }
    }
}
