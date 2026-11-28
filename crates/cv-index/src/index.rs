//! The writer: atomic rebuild under a generation number, and incremental per-file updates.
//!
//! Layout (see [`crate::generation`]): the configured path is a *base*; generation `n` is its own
//! WAL database at `<stem>-<n>.<ext>`. A rebuild writes `<final>.building`, switches it to WAL,
//! closes it (no `-wal` left) and renames it to a never-before-used final name, so no `-wal`/`-shm`
//! can ever pair with the wrong main file. The writer then reopens on the new file, checkpoints
//! and closes the outgoing one, and retires generations older than the outgoing one; readers
//! holding a retired file keep its inode (POSIX) and reopen on `index_generation`.
//!
//! The daemon's single writer thread owns one [`Index`] (S2 "Recommendation": single writer
//! owning the `Connection`, in-memory resolver in sync, per-file transaction; on create/rename
//! re-resolve, on delete null inbound).

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::discovery::{Declined, DiscoveredFile, Discovery, Ownership, discover};
use crate::error::{Error, Result, io};
use crate::extract::{self, Extracted, is_parsed_path, is_skipped_path};
use crate::generation::{self as gen_files, generation_path, with_suffix};
use crate::ignore::IgnoreRules;
use crate::query::Query;
use crate::schema;
use cv_text::resolver::{Resolver, file_key, normalize, target_key};
use rusqlite::{Connection, OpenFlags, params};

/// What [`Index::reconcile`] changed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReconcileCounts {
    /// Files on disk with no row.
    pub added: usize,
    /// Files whose `(size, mtime)` differed from their row.
    pub updated: usize,
    /// Rows with no indexable file on disk.
    pub removed: usize,
    /// Files whose row already matched (stat only).
    pub unchanged: usize,
}

/// The writer handle on the current `index.db` generation.
pub struct Index {
    conn: Connection,
    base: PathBuf,
    generation: u64,
    resolver: Resolver,
    /// The vault's `.gitignore` rules (WP-1, plan editor-ui-round-3); loaded on create/rebuild
    /// and by [`Index::load_ignore`] after [`Index::open`].
    ignore: IgnoreRules,
    /// The folder-link ownership map of the last discovery (plan folder-links-follow Decision 5);
    /// a path it declines never gets a row.
    ownership: Ownership,
    /// The vault root of the last discovery (`None` straight after [`Index::open`]).
    root: Option<PathBuf>,
}

/// (folder, name, ext) of a vault path; `ext` lowercased, `name` without the extension.
fn split_path(path: &str) -> (String, String, String) {
    let (folder, file) = path
        .rsplit_once('/')
        .map_or((String::new(), path.to_string()), |(a, b)| {
            (a.to_string(), b.to_string())
        });
    let (name, ext) = match file.rsplit_once('.') {
        Some((a, b)) if !a.is_empty() => (a.to_string(), b.to_lowercase()),
        _ => (file.clone(), String::new()),
    };
    (folder, name, ext)
}

fn check_path(path: &str) -> Result<()> {
    if path.is_empty() || path.contains('\\') || normalize(path) != path {
        return Err(Error::InvalidPath(path.to_string()));
    }
    Ok(())
}

fn ms(t: std::io::Result<SystemTime>) -> Option<i64> {
    t.ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_millis()).ok())
}

/// `(mtime_ms, ctime_ms)` as the index records them (ctime falls back to mtime). The single
/// definition of the freshness contract: cv-vault compares against these exact values.
pub fn file_times(md: &std::fs::Metadata) -> (i64, i64) {
    let mtime = ms(md.modified()).unwrap_or(0);
    (mtime, ms(md.created()).unwrap_or(mtime))
}

fn file_id(conn: &Connection, path: &str) -> Result<Option<i64>> {
    use rusqlite::OptionalExtension;
    Ok(conn
        .query_row("SELECT id FROM files WHERE path = ?1", [path], |r| r.get(0))
        .optional()?)
}

fn insert_file(
    tx: &Connection,
    path: &str,
    size: i64,
    mtime: i64,
    ctime: i64,
    loc: &str,
) -> Result<i64> {
    let (folder, name, ext) = split_path(path);
    tx.execute(
        "INSERT INTO files(path, folder, name, ext, is_md, size, mtime, ctime, has_fm, loc) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9)",
        params![path, folder, name, ext, is_parsed_path(path), size, mtime, ctime, loc],
    )?;
    Ok(tx.last_insert_rowid())
}

fn delete_children(tx: &Connection, id: i64) -> Result<()> {
    for t in ["props", "tags", "blocks", "tasks"] {
        tx.execute(&format!("DELETE FROM {t} WHERE file_id = ?1"), [id])?;
    }
    tx.execute("DELETE FROM links WHERE src_id = ?1", [id])?;
    tx.execute("DELETE FROM fts WHERE rowid = ?1", [id])?;
    Ok(())
}

fn write_children(
    tx: &Connection,
    id: i64,
    path: &str,
    ex: &Extracted,
    resolver: &Resolver,
) -> Result<()> {
    tx.execute(
        "UPDATE files SET has_fm = ?2 WHERE id = ?1",
        params![id, ex.has_fm],
    )?;
    {
        let mut s =
            tx.prepare_cached("INSERT INTO props(file_id, key, value) VALUES(?1, ?2, ?3)")?;
        for (k, v) in &ex.props {
            s.execute(params![id, k, v])?;
        }
    }
    {
        let mut s = tx.prepare_cached(
            "INSERT INTO links(src_id, kind, raw, target, fragment, alias, external, base_key, resolved_id, line, span_start, span_end) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        )?;
        for l in &ex.links {
            let (key, resolved) = if l.external {
                (String::new(), None)
            } else {
                (target_key(&l.target), resolver.resolve(path, id, &l.target))
            };
            s.execute(params![
                id,
                l.kind.as_str(),
                l.raw,
                l.target,
                l.fragment,
                l.alias,
                l.external,
                key,
                resolved,
                l.line,
                l.span.map(|s| s.0),
                l.span.map(|s| s.1),
            ])?;
        }
    }
    {
        let mut s = tx.prepare_cached(
            "INSERT INTO tags(file_id, tag, source, line) VALUES(?1, ?2, ?3, ?4)",
        )?;
        for (tag, src, line) in &ex.tags {
            s.execute(params![id, tag, src, line])?;
        }
    }
    {
        let mut s = tx.prepare_cached(
            "INSERT INTO blocks(file_id, kind, label, line) VALUES(?1, ?2, ?3, ?4)",
        )?;
        for (kind, label, line) in &ex.blocks {
            s.execute(params![id, kind, label, line])?;
        }
    }
    {
        let mut s = tx.prepare_cached(
            "INSERT INTO tasks(file_id, line, status, text, heading, heading_level) VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
        )?;
        for t in &ex.tasks {
            s.execute(params![
                id,
                t.line,
                t.status.to_string(),
                t.text,
                t.heading.as_ref().map(|h| h.0.as_str()),
                t.heading.as_ref().map(|h| h.1),
            ])?;
        }
    }
    tx.execute(
        "INSERT INTO fts(rowid, body) VALUES(?1, ?2)",
        params![id, ex.body],
    )?;
    Ok(())
}

/// Parses `bytes` when `path` is a note; invalid UTF-8 is recorded as a file without content.
fn extract_bytes(path: &str, bytes: &[u8]) -> Option<Extracted> {
    if !is_parsed_path(path) {
        return None;
    }
    match std::str::from_utf8(bytes) {
        Ok(s) => Some(extract::extract(s)),
        Err(e) => {
            tracing::warn!(error = %e, "note is not UTF-8; indexed without content");
            None
        }
    }
}

/// Re-resolves every non-external link matching `filter` (an SQL predicate over `l`/`s`).
fn reresolve(
    tx: &Connection,
    resolver: &Resolver,
    filter: &str,
    p: impl rusqlite::Params,
) -> Result<usize> {
    let rows: Vec<(i64, String, i64, String, Option<i64>)> = {
        let mut s = tx.prepare(&format!(
            "SELECT l.id, s.path, l.src_id, l.target, l.resolved_id FROM links l JOIN files s ON s.id = l.src_id WHERE l.external = 0 AND ({filter})"
        ))?;
        let it = s.query_map(p, |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?;
        it.collect::<rusqlite::Result<_>>()?
    };
    let mut changed = 0;
    let mut up = tx.prepare_cached("UPDATE links SET resolved_id = ?2 WHERE id = ?1")?;
    for (lid, src_path, src_id, target, old) in rows {
        let new = resolver.resolve(&src_path, src_id, &target);
        if new != old {
            up.execute(params![lid, new])?;
            changed += 1;
        }
    }
    Ok(changed)
}

fn load_resolver(conn: &Connection) -> Result<Resolver> {
    let mut r = Resolver::default();
    let mut s = conn.prepare("SELECT id, path FROM files")?;
    let rows = s.query_map([], |x| Ok((x.get::<_, i64>(0)?, x.get::<_, String>(1)?)))?;
    for row in rows {
        let (id, p) = row?;
        r.add(id, &p);
    }
    Ok(r)
}

/// Vault-relative `/` path of `p` under `root`, or `None` (root itself, outside paths, non-UTF-8).
pub fn rel_path(root: &Path, p: &Path) -> Option<String> {
    let rel = p.strip_prefix(root).ok()?;
    let parts: Option<Vec<&str>> = rel.components().map(|c| c.as_os_str().to_str()).collect();
    let s = parts?.join("/");
    (!s.is_empty()).then_some(s)
}

fn open_writer(base: &Path, generation: u64) -> Result<Connection> {
    let path = generation_path(base, generation);
    if !path.is_file() {
        return Err(Error::GenerationMissing {
            generation,
            path: path.display().to_string(),
        });
    }
    let conn = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    schema::configure_writer(&conn)?;
    gen_files::validate(&conn, generation)?;
    Ok(conn)
}

/// The canonical location string a row records (`files.loc`).
fn loc_of(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// Drops the row `id` of a file that vanished between discovery and read (E2), inside `tx`:
/// no row and no resolver entry stay behind; links already resolved to it re-resolve.
fn drop_vanished(tx: &Connection, resolver: &mut Resolver, id: i64, path: &str) -> Result<()> {
    delete_children(tx, id)?;
    tx.execute("DELETE FROM files WHERE id = ?1", [id])?;
    resolver.remove(id, path);
    reresolve(
        tx,
        resolver,
        "l.resolved_id = ?1 OR l.base_key = ?2",
        params![id, file_key(path)],
    )?;
    Ok(())
}

/// Builds a complete index of `vault_root` at `building` in one transaction, then switches it to
/// WAL and closes it.
/// The walk is a discovery's `files` (excluded ones skipped); a file that vanished before it is
/// read leaves no row.
fn build(building: &Path, generation: u64, files: &[DiscoveredFile]) -> Result<()> {
    let mut conn = Connection::open(building)?;
    schema::configure_build(&conn)?;
    schema::create(&conn, generation)?;
    let entries: Vec<&DiscoveredFile> = files.iter().filter(|f| !f.excluded).collect();

    let tx = conn.transaction()?;
    let mut resolver = Resolver::default();
    let mut ids = Vec::with_capacity(entries.len());
    // Pass 1: every file is a link target before any link resolves.
    for f in &entries {
        let (mtime, ctime) = file_times(&f.meta);
        let size = i64::try_from(f.meta.len()).unwrap_or(i64::MAX);
        let id = insert_file(&tx, &f.path, size, mtime, ctime, &loc_of(&f.canonical))?;
        resolver.add(id, &f.path);
        ids.push(id);
    }
    // Pass 2: parse notes.
    for (f, id) in entries.iter().zip(&ids) {
        if !is_parsed_path(&f.path) {
            continue;
        }
        let bytes = match std::fs::read(&f.full) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                drop_vanished(&tx, &mut resolver, *id, &f.path)?;
                continue;
            }
            Err(e) => return Err(io(&f.full, e)),
        };
        if let Some(ex) = extract_bytes(&f.path, &bytes) {
            write_children(&tx, *id, &f.path, &ex, &resolver)?;
        }
    }
    tx.commit()?;
    schema::set_wal(&conn)?;
    conn.close().map_err(|(_, e)| Error::Sqlite(e))?;
    Ok(())
}

const SIDE_FILES: [&str; 4] = ["", "-journal", "-wal", "-shm"];

fn remove_if_exists(p: &Path) -> Result<()> {
    match std::fs::remove_file(p) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io(p, e)),
    }
}

/// Builds the next generation beside `base` and renames it into place; returns its number.
/// On failure the `.building` files are removed and the current generation stays live.
fn build_generation(base: &Path, disc: &[DiscoveredFile]) -> Result<u64> {
    let generation = gen_files::next(&gen_files::scan(base)?);
    let fin = generation_path(base, generation);
    let building = with_suffix(&fin, ".building");
    for s in SIDE_FILES {
        remove_if_exists(&with_suffix(&building, s))?;
    }
    let res = build(&building, generation, disc).and_then(|()| {
        let wal = with_suffix(&building, "-wal");
        if wal.exists() {
            return Err(Error::JournalMode(format!(
                "{} left behind after close",
                wal.display()
            )));
        }
        std::fs::rename(&building, &fin).map_err(|e| io(&fin, e))
    });
    if let Err(e) = res {
        for s in SIDE_FILES {
            gen_files::remove_best_effort(&with_suffix(&building, s));
        }
        return Err(e);
    }
    gen_files::sync_dir(&gen_files::dir(base));
    tracing::info!(generation, "index generation built");
    Ok(generation)
}

impl Index {
    /// Opens the current generation beside `base` for writing (sweeping stale `.building` files,
    /// retired generations and orphan `-wal`/`-shm` first). No valid generation →
    /// [`Error::NoIndex`] (the caller runs [`Index::create`]); when the newest file exists but
    /// fails validation its error ([`Error::SchemaMismatch`], …) is returned instead — rebuild
    /// (D14 — derived, never migrated).
    pub fn open(base: &Path) -> Result<Self> {
        let entries = gen_files::scan(base)?;
        let Some(generation) = gen_files::current_in(base, &entries) else {
            if let Some(&newest) = gen_files::finals(&entries).first() {
                gen_files::open_read_only(base, newest)?;
            }
            return Err(Error::NoIndex(base.display().to_string()));
        };
        let prev = gen_files::finals(&entries)
            .into_iter()
            .find(|&g| g < generation);
        let keep: Vec<u64> = std::iter::once(generation).chain(prev).collect();
        gen_files::sweep(base, &keep)?;
        Self::open_generation(base, generation, None)
    }

    fn open_generation(
        base: &Path,
        generation: u64,
        disc: Option<(&Path, Discovery)>,
    ) -> Result<Self> {
        let conn = open_writer(base, generation)?;
        let resolver = load_resolver(&conn)?;
        let mut index = Self {
            conn,
            base: base.to_path_buf(),
            generation,
            resolver,
            ignore: IgnoreRules::default(),
            ownership: Ownership::default(),
            root: None,
        };
        if let Some((root, d)) = disc {
            index.set_discovery(root, d);
        }
        Ok(index)
    }

    fn set_discovery(&mut self, root: &Path, d: Discovery) {
        self.ignore = d.rules;
        self.ownership = d.ownership;
        self.root = Some(root.to_path_buf());
    }

    /// Builds the next generation of `vault_root` beside `base` and opens it. The previous valid
    /// generation (if any) is kept one more round for readers still on it; older ones retire.
    pub fn create(vault_root: &Path, base: &Path) -> Result<Self> {
        let mut disc = discover(vault_root)?;
        let files = std::mem::take(&mut disc.files);
        Self::create_with(vault_root, base, &files, disc)
    }

    /// [`Index::create`] over an already-walked discovery: `files` (excluded ones skipped) and
    /// the rules and ownership of `disc` (whose own `files` are ignored).
    pub fn create_with(
        vault_root: &Path,
        base: &Path,
        files: &[DiscoveredFile],
        disc: Discovery,
    ) -> Result<Self> {
        let entries = gen_files::scan(base)?;
        let prev = gen_files::current_in(base, &entries);
        gen_files::sweep(base, &prev.into_iter().collect::<Vec<_>>())?;
        let generation = build_generation(base, files)?;
        let index = Self::open_generation(base, generation, Some((vault_root, disc)))?;
        let keep: Vec<u64> = std::iter::once(generation).chain(prev).collect();
        gen_files::sweep(base, &keep)?;
        Ok(index)
    }

    /// Builds generation `g` (one past every generation file on disk), reopens the writer on it,
    /// checkpoints (best-effort) and closes the outgoing generation, then retires every generation
    /// except `g` and the outgoing one. A failed build leaves the current generation live.
    /// Returns `g`.
    pub fn rebuild(&mut self, vault_root: &Path) -> Result<u64> {
        let mut disc = discover(vault_root)?;
        let files = std::mem::take(&mut disc.files);
        self.rebuild_with(vault_root, &files, disc)
    }

    /// [`Index::rebuild`] over an already-walked discovery (see [`Index::create_with`]).
    pub fn rebuild_with(
        &mut self,
        vault_root: &Path,
        files: &[DiscoveredFile],
        disc: Discovery,
    ) -> Result<u64> {
        let generation = build_generation(&self.base, files)?;
        let fresh = Self::open_generation(&self.base, generation, Some((vault_root, disc)))?;
        let old = std::mem::replace(self, fresh);
        let outgoing = old.generation;
        // PASSIVE, never TRUNCATE/RESTART: those invoke the busy handler and would let a reader
        // still on the outgoing generation stall the writer thread (plan :95/:298). The outgoing
        // file keeps its own `-wal` beside it until it retires, so a partial checkpoint is safe.
        if let Err(e) = old
            .conn
            .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_| Ok(()))
        {
            tracing::warn!(generation = outgoing, error = %e, "outgoing checkpoint failed");
        }
        if let Err((_, e)) = old.conn.close() {
            tracing::warn!(generation = outgoing, error = %e, "closing outgoing generation failed");
        }
        if let Err(e) = gen_files::sweep(&self.base, &[generation, outgoing]) {
            tracing::warn!(error = %e, "retiring old generations failed");
        }
        Ok(generation)
    }

    /// (Re)loads the vault's `.gitignore` rules and folder-link ownership for incremental updates
    /// (call after [`Index::open`], which has no vault root; create/rebuild/reconcile load them
    /// themselves). A failed walk keeps the previous rules and ownership (logged).
    pub fn load_ignore(&mut self, vault_root: &Path) {
        match discover(vault_root) {
            Ok(d) => self.set_discovery(vault_root, d),
            Err(e) => tracing::warn!(error = %e, "vault discovery failed; rules kept"),
        }
    }

    /// The folder-link ownership map of the last discovery (Decision 5).
    pub fn ownership(&self) -> &Ownership {
        &self.ownership
    }

    /// Replaces the rules and ownership with a fresh discovery of `vault_root` (the WP-2b
    /// recompute seam).
    pub fn refresh_discovery(&mut self, vault_root: &Path, d: Discovery) {
        self.set_discovery(vault_root, d);
    }

    /// The writer's admission rule ([`Ownership::admit`]): `Err` for a path reached through a
    /// losing alias, loop or dangling link.
    pub fn admit(&self, path: &str) -> std::result::Result<(), Declined> {
        self.ownership.admit(path)
    }

    /// Brings a reopened generation in line with `vault_root` on disk, in place (the generation
    /// number is unchanged): walks the vault with the same exclusions as a build, upserts files
    /// that are new or whose `(size, mtime)` differs from their row, and removes rows whose path
    /// is no longer an indexable file. Unchanged files are only stat'ed, never read. Uses the
    /// rules from [`Index::load_ignore`]; call it after that. Emits nothing — callers decide.
    pub fn reconcile(&mut self, vault_root: &Path) -> Result<ReconcileCounts> {
        let mut disc = discover(vault_root)?;
        let files = std::mem::take(&mut disc.files);
        self.reconcile_with(vault_root, &files, disc)
    }

    /// [`Index::reconcile`] over an already-walked discovery (see [`Index::create_with`]). A row
    /// is fresh only when its `(size, mtime, loc)` all match, so a folder-link retarget onto an
    /// equal-stat file reindexes (schema v3). A file that vanished before it is read is treated
    /// as gone (E2).
    pub fn reconcile_with(
        &mut self,
        vault_root: &Path,
        files: &[DiscoveredFile],
        disc: Discovery,
    ) -> Result<ReconcileCounts> {
        let entries: Vec<&DiscoveredFile> = files.iter().filter(|f| !f.excluded).collect();
        self.set_discovery(vault_root, disc);
        let mut rows: std::collections::HashMap<String, (i64, i64, String)> =
            Query::new(&self.conn)
                .file_stats()?
                .into_iter()
                .map(|(path, size, mtime, loc)| (path, (size, mtime, loc)))
                .collect();
        let mut counts = ReconcileCounts::default();
        let mut gone: Vec<String> = Vec::new();
        for f in &entries {
            let (mtime, ctime) = file_times(&f.meta);
            let size = i64::try_from(f.meta.len()).unwrap_or(i64::MAX);
            let loc = loc_of(&f.canonical);
            let known = rows.remove(&f.path);
            if known.as_ref() == Some(&(size, mtime, loc.clone())) {
                counts.unchanged += 1;
                continue;
            }
            let bytes = match std::fs::read(&f.full) {
                Ok(b) => b,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    if known.is_some() {
                        gone.push(f.path.clone());
                    }
                    continue;
                }
                Err(e) => return Err(io(&f.full, e)),
            };
            if self
                .upsert_at(&f.path, &bytes, mtime, ctime, &loc)?
                .is_some()
            {
                if known.is_some() {
                    counts.updated += 1;
                } else {
                    counts.added += 1;
                }
            }
        }
        // Whatever is left has no indexable file on disk any more.
        gone.extend(rows.into_keys());
        gone.sort();
        for path in gone {
            if self.remove_file(&path)? {
                counts.removed += 1;
            }
        }
        Ok(counts)
    }

    /// `path` is never indexed: a skipped folder, a dot-prefixed component or a `.gitignore`
    /// match (or under an excluded directory).
    pub fn is_excluded(&self, path: &str) -> bool {
        is_skipped_path(path) || self.ignore.is_excluded(path, false)
    }

    /// The canonical location of `path` under the last discovery's root (`""` when unknown).
    fn location(&self, path: &str) -> String {
        self.root
            .as_ref()
            .and_then(|r| std::fs::canonicalize(r.join(path)).ok())
            .map(|c| loc_of(&c))
            .unwrap_or_default()
    }

    /// The current generation's file.
    pub fn db_path(&self) -> PathBuf {
        generation_path(&self.base, self.generation)
    }

    /// The configured base path (what `hello`'s `index_db` carries; never itself a DB).
    pub fn base_path(&self) -> &Path {
        &self.base
    }

    /// The current generation (equal to the file's number and to `meta.generation`).
    pub fn generation(&self) -> Result<u64> {
        Ok(self.generation)
    }

    /// The in-memory resolver (in sync with `files`).
    pub fn resolver(&self) -> &Resolver {
        &self.resolver
    }

    /// The query API over the writer's connection.
    pub fn query(&self) -> Query<'_> {
        Query::new(&self.conn)
    }

    /// Indexes `path` with content `bytes` (one transaction). A new file re-resolves every link
    /// whose basename could now land on it; a modified file keeps its id and rewrites its rows.
    /// Returns the file id, or `None` for an excluded path ([`Index::is_excluded`]) or one the
    /// ownership map declines ([`Index::admit`]); a stale row for it is dropped.
    pub fn upsert_file(
        &mut self,
        path: &str,
        bytes: &[u8],
        mtime: i64,
        ctime: i64,
    ) -> Result<Option<i64>> {
        check_path(path)?;
        let loc = self.location(path);
        self.upsert_at(path, bytes, mtime, ctime, &loc)
    }

    fn upsert_at(
        &mut self,
        path: &str,
        bytes: &[u8],
        mtime: i64,
        ctime: i64,
        loc: &str,
    ) -> Result<Option<i64>> {
        check_path(path)?;
        if self.is_excluded(path) || self.admit(path).is_err() {
            self.remove_file(path)?;
            return Ok(None);
        }
        let ex = extract_bytes(path, bytes);
        let size = i64::try_from(bytes.len()).unwrap_or(i64::MAX);
        let tx = self.conn.transaction()?;
        let existing = file_id(&tx, path)?;
        let id = match existing {
            Some(id) => {
                tx.execute(
                    "UPDATE files SET size = ?2, mtime = ?3, ctime = ?4, has_fm = 0, loc = ?5 WHERE id = ?1",
                    params![id, size, mtime, ctime, loc],
                )?;
                delete_children(&tx, id)?;
                id
            }
            None => {
                let id = insert_file(&tx, path, size, mtime, ctime, loc)?;
                self.resolver.add(id, path);
                id
            }
        };
        let res = (|| -> Result<()> {
            if let Some(ex) = &ex {
                write_children(&tx, id, path, ex, &self.resolver)?;
            }
            if existing.is_none() {
                reresolve(&tx, &self.resolver, "l.base_key = ?1", [file_key(path)])?;
            }
            Ok(())
        })();
        match res.and_then(|()| tx.commit().map_err(Error::from)) {
            Ok(()) => Ok(Some(id)),
            Err(e) => {
                if existing.is_none() {
                    self.resolver.remove(id, path);
                }
                Err(e)
            }
        }
    }

    /// Drops `path` and its rows; inbound links re-resolve (to another candidate, else NULL).
    /// Returns whether it was indexed.
    pub fn remove_file(&mut self, path: &str) -> Result<bool> {
        check_path(path)?;
        let tx = self.conn.transaction()?;
        let Some(id) = file_id(&tx, path)? else {
            return Ok(false);
        };
        delete_children(&tx, id)?;
        tx.execute("DELETE FROM files WHERE id = ?1", [id])?;
        self.resolver.remove(id, path);
        let res = reresolve(
            &tx,
            &self.resolver,
            "l.resolved_id = ?1 OR l.base_key = ?2",
            params![id, file_key(path)],
        )
        .and_then(|_| tx.commit().map_err(Error::from));
        if let Err(e) = res {
            self.resolver.add(id, path);
            return Err(e);
        }
        Ok(true)
    }

    /// Moves `from` to `to`, keeping the file id. Inbound links, links whose basename matches
    /// either name, and the file's own (folder-relative) outgoing links re-resolve. If the move
    /// changes whether the file is a parsed note, its content rows are dropped and the caller
    /// re-indexes it with [`Index::upsert_file`]. A move to an excluded (ignored) path drops
    /// `from` and returns [`Error::NotFound`], so callers' "not indexed → upsert" path runs and
    /// the upsert is dropped too.
    pub fn rename_file(&mut self, from: &str, to: &str) -> Result<i64> {
        check_path(from)?;
        check_path(to)?;
        if is_skipped_path(to) {
            return Err(Error::InvalidPath(to.to_string()));
        }
        if self.is_excluded(to) || self.admit(to).is_err() {
            self.remove_file(from)?;
            return Err(Error::NotFound(from.to_string()));
        }
        let loc = self.location(to);
        let tx = self.conn.transaction()?;
        let id = file_id(&tx, from)?.ok_or_else(|| Error::NotFound(from.to_string()))?;
        if file_id(&tx, to)?.is_some() {
            return Err(Error::AlreadyExists(to.to_string()));
        }
        let (folder, name, ext) = split_path(to);
        tx.execute(
            "UPDATE files SET path = ?2, folder = ?3, name = ?4, ext = ?5, is_md = ?6, loc = ?7 WHERE id = ?1",
            params![id, to, folder, name, ext, is_parsed_path(to), loc],
        )?;
        if is_parsed_path(from) != is_parsed_path(to) {
            delete_children(&tx, id)?;
            tx.execute("UPDATE files SET has_fm = 0 WHERE id = ?1", [id])?;
        }
        self.resolver.remove(id, from);
        self.resolver.add(id, to);
        let res = reresolve(
            &tx,
            &self.resolver,
            "l.resolved_id = ?1 OR l.src_id = ?1 OR l.base_key IN (?2, ?3)",
            params![id, file_key(from), file_key(to)],
        )
        .and_then(|_| tx.commit().map_err(Error::from));
        if let Err(e) = res {
            self.resolver.remove(id, to);
            self.resolver.add(id, from);
            return Err(e);
        }
        Ok(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    /// A vault with `a.md` linking to `ext/gone.md` through the folder link `l`.
    fn fixture() -> (tempfile::TempDir, PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let vault = d.path().join("vault");
        std::fs::create_dir_all(&vault).unwrap();
        std::fs::create_dir_all(d.path().join("ext")).unwrap();
        std::fs::write(vault.join("a.md"), "[[gone]]\n").unwrap();
        std::fs::write(d.path().join("ext/gone.md"), "# gone\n").unwrap();
        symlink(d.path().join("ext"), vault.join("l")).unwrap();
        (d, vault)
    }

    #[test]
    fn e2_target_vanishing_after_discovery_leaves_no_row_or_resolver_entry() {
        let (d, vault) = fixture();
        let base = d.path().join("index.db");
        // Build: discovered, then the linked target disappears before it is read.
        let disc = discover(&vault).unwrap();
        assert!(disc.files.iter().any(|f| f.path == "l/gone.md"));
        std::fs::remove_file(d.path().join("ext/gone.md")).unwrap();
        let g = build_generation(&base, &disc.files).unwrap();
        let mut idx = Index::open_generation(&base, g, Some((&vault, disc))).unwrap();
        assert!(idx.query().file("l/gone.md").unwrap().is_none());
        assert_eq!(idx.resolver().resolve("a.md", 0, "gone"), None);
        let a = idx.query().outgoing("a.md").unwrap();
        assert!(a.iter().all(|l| l.resolved_path.is_none()));
        // Reconcile: a row exists, the target reappears for the walk, vanishes before the read.
        std::fs::write(d.path().join("ext/gone.md"), "# back, longer\n").unwrap();
        idx.reconcile(&vault).unwrap();
        assert!(idx.query().file("l/gone.md").unwrap().is_some());
        std::fs::write(d.path().join("ext/gone.md"), "# changed again, longer\n").unwrap();
        let mut disc = discover(&vault).unwrap();
        let files = std::mem::take(&mut disc.files);
        std::fs::remove_file(d.path().join("ext/gone.md")).unwrap();
        let c = idx.reconcile_with(&vault, &files, disc).unwrap();
        assert_eq!(c.removed, 1);
        assert!(idx.query().file("l/gone.md").unwrap().is_none());
        assert_eq!(idx.resolver().resolve("a.md", 0, "gone"), None);
    }

    #[test]
    fn e2_unrelated_read_failures_still_surface() {
        use std::os::unix::fs::PermissionsExt;
        let (d, vault) = fixture();
        let p = d.path().join("ext/gone.md");
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&p).is_ok() {
            return; // running as root: permissions are not enforced
        }
        let r = Index::create(&vault, &d.path().join("index.db"));
        assert!(matches!(r, Err(Error::Io { .. })), "{:?}", r.err());
    }
}
