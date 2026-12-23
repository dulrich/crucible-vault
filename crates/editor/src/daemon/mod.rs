//! The editor's view of the core daemon (plan `v0-editor.md` WP-1, D1).
//!
//! [`DaemonClient`] covers the `cv-protocol` RPC surface (the daemon is the sole writer) plus the
//! local read API: note bytes straight from disk, a [`LocalIndex`] over `index.db` reopened on
//! `index_generation`, and the `state.db` path. Two implementations: [`SocketDaemon`] (the real
//! Unix-socket client) and, behind the `fake` cargo feature (and in tests), `FakeDaemon`
//! (directory-backed, for building editor features without the daemon's action layer).

#[cfg(any(test, feature = "fake"))]
mod fake;
mod local;
pub mod socket;

use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};

pub use cv_protocol::{
    ActionInfo, DeleteMode, DeleteNoteResult, DeletePreviewItem, DeletePreviewResult, HelloResult,
    JobStatus, LookupChannel, LookupCurrency, LookupGeoResult, LookupModel, LookupModelsResult,
    NoteId, NoteLocation, Notification, RunActionParams, RunActionResult, StatusResult, Topic,
    ViewResult, ViewsListResult,
};
pub use cv_vault::ContentHash;
#[cfg(test)]
pub use fake::bound_id;
#[cfg(any(test, feature = "fake"))]
pub use fake::{ActionHandler, FakeDaemon, FakeLookups};
pub use local::LocalIndex;
pub use socket::SocketDaemon;

/// The CAS "no base / create-only" sentinel: the empty hash. `write_note` with it creates a
/// file that must not exist yet; a `Conflict` carrying it means the file is absent.
pub fn no_base() -> ContentHash {
    ContentHash::from_hex(String::new())
}

/// Whether `hash` is the [`no_base`] sentinel.
pub fn is_no_base(hash: &ContentHash) -> bool {
    hash.as_str().is_empty()
}

/// Every topic the editor listens to.
pub const ALL_TOPICS: [Topic; 6] = [
    Topic::FileChanged,
    Topic::IndexGeneration,
    Topic::JobUpdated,
    Topic::ConfigReloaded,
    Topic::OpenRequested,
    Topic::ViewsInvalidated,
];

/// Client-side failures.
#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    /// Socket or file I/O.
    #[error("i/o: {0}")]
    Io(#[from] std::io::Error),
    /// The daemon answered with a JSON-RPC error.
    #[error("daemon error {}: {}", .0.code, .0.message)]
    Rpc(cv_protocol::RpcError),
    /// The daemon's `index_schema` is not the one this client reads.
    #[error("index_schema mismatch: editor reads {expected}, daemon has {found}")]
    SchemaMismatch { expected: u32, found: u32 },
    /// Malformed traffic.
    #[error("protocol: {0}")]
    Protocol(String),
    /// `write_note` CAS refusal: the file on disk no longer has the base hash.
    #[error("conflict: file changed on disk")]
    Conflict { current_hash: ContentHash },
    /// The connection is gone.
    #[error("daemon disconnected")]
    Disconnected,
    /// No such file, job or action.
    #[error("not found: {0}")]
    NotFound(String),
    /// A vault path that is absolute or escapes the vault.
    #[error("invalid vault path")]
    InvalidPath,
    /// Local index read.
    #[error("index: {0}")]
    Index(#[from] cv_index::Error),
    /// Local state read.
    #[error("state: {0}")]
    State(#[from] cv_state::StateError),
}

/// Tags an error string as a daemon `HELD` refusal (see [`rpc_err`]).
const HELD_TAG: &str = "\u{1f}held\u{1f}";

/// Plan round-18 WP-2: the error string a stringifying RPC site carries for `e`. A daemon
/// `HELD` refusal keeps its code as a tagged string (label from `data.label`, else the
/// message), so [`held_label`] recovers it where the result is reported; any other error is
/// its plain `Display`.
pub fn rpc_err(e: &DaemonError) -> String {
    if let DaemonError::Rpc(r) = e
        && r.code == cv_protocol::error_codes::HELD
    {
        let label = r
            .data
            .as_ref()
            .and_then(|d| d.get("label"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or(&r.message);
        return format!("{HELD_TAG}{label}");
    }
    e.to_string()
}

/// The holder label when `e` came from [`rpc_err`] on a `HELD` refusal.
pub fn held_label(e: &str) -> Option<&str> {
    e.strip_prefix(HELD_TAG)
}

/// Result alias.
pub type Result<T> = std::result::Result<T, DaemonError>;

/// The editor↔daemon seam. Methods block: callers in the iced app run them off the UI thread
/// (`tokio::task::spawn_blocking` inside `Task::perform`). Implementations are shared across threads (`Arc<dyn DaemonClient>`).
pub trait DaemonClient: Send + Sync {
    /// The `hello` answer captured at connect time (generation as of the handshake).
    fn hello(&self) -> &HelloResult;
    /// CAS write: `Ok(new hash)` or [`DaemonError::Conflict`] with the on-disk hash.
    fn write_note(&self, path: &str, content: &str, base_hash: &ContentHash)
    -> Result<ContentHash>;
    /// Plan note-identity D2/D3: [`Self::write_note`] addressed to the note `id`. The daemon
    /// writes at the id's current path (ignoring a stale `path`), or revives a retired id at
    /// `path` when `base_hash` is [`no_base`]; an unresolvable id is [`DaemonError::NotFound`],
    /// never a write at `path`. Returns the new hash and the path the daemon acted on (a
    /// `Conflict` error carries only the on-disk hash).
    fn write_note_by_id(
        &self,
        id: NoteId,
        path: &str,
        content: &str,
        base_hash: &ContentHash,
    ) -> Result<(ContentHash, String)>;
    /// The id of the file now at `path`, minted if it has none; a path with no file is
    /// [`DaemonError::NotFound`] (plan note-identity D2).
    fn bind_note(&self, path: &str) -> Result<NoteId>;
    /// Where the note `id` is now (plan note-identity D2).
    fn locate_note(&self, id: NoteId) -> Result<NoteLocation>;
    /// [`Self::rename`] addressed to the note `id`: renames the id's current path to `to` and
    /// returns that source path; an unresolvable id is [`DaemonError::NotFound`].
    fn rename_by_id(&self, id: NoteId, to: &str) -> Result<String>;
    /// Creates a note; the daemon may suffix the name, so the final path is returned.
    fn create_note(&self, path: &str, content: &str) -> Result<String>;
    /// Stores attachment `bytes` (extension `ext`) for `note_path` in the vault's attachment
    /// folder; returns the vault path (content-addressed, so identical bytes reuse one file).
    fn write_attachment(&self, note_path: &str, ext: &str, bytes: &[u8]) -> Result<String>;
    /// Renames (the daemon rewrites links).
    fn rename(&self, from: &str, to: &str) -> Result<()>;
    /// Deletes.
    fn delete(&self, path: &str) -> Result<()>;
    /// The note's embeds / attachments with whether something else references them
    /// (plan editor-ui-round-3 WP-3). With `id` (an open document, WP-R2's by-id addressing)
    /// the daemon acts on the note's current path and names it in the result.
    fn delete_preview(&self, id: Option<NoteId>, path: &str) -> Result<DeletePreviewResult>;
    /// Deletes `path` (by `id` when given, as [`Self::delete_preview`]) and those of
    /// `attachments` nothing else references at delete time.
    fn delete_note(
        &self,
        id: Option<NoteId>,
        path: &str,
        attachments: &[String],
        mode: DeleteMode,
    ) -> Result<DeleteNoteResult>;
    /// The action registry.
    fn actions_list(&self) -> Result<Vec<ActionInfo>>;
    /// Runs an action.
    fn run_action(&self, params: RunActionParams) -> Result<RunActionResult>;
    /// Daemon status (generation, queue).
    fn status(&self) -> Result<StatusResult>;
    /// View ids.
    fn views_list(&self) -> Result<ViewsListResult>;
    /// Evaluates one view. `select` = the host's in-place selection (plan round-13 WP-4).
    fn view_run(
        &self,
        view_id: &str,
        this_path: Option<&str>,
        sort: Option<&cv_protocol::ViewSort>,
        select: Option<&cv_protocol::ViewSelect>,
    ) -> Result<ViewResult>;
    /// Supported currencies, sorted by code (plan round-5-reading-pickers-intake WP-5).
    fn lookup_currencies(&self) -> Result<Vec<LookupCurrency>>;
    /// Place search (`City, CC` labels).
    fn lookup_geocode(&self, query: &str) -> Result<Vec<LookupGeoResult>>;
    /// `provider`'s model list; `live: false` = declared models only (provider unreachable).
    fn lookup_models(&self, provider: &str) -> Result<LookupModelsResult>;
    /// YouTube channel titles for `ids` (unknown ids absent).
    fn lookup_channels(&self, ids: &[String]) -> Result<Vec<LookupChannel>>;
    /// Hybrid search through the daemon's `semsearch` index (plan semsearch-crate WP-4); the
    /// editor never opens the index itself.
    fn search(&self, query: &str, limit: u32) -> Result<cv_protocol::SearchResult>;
    /// Sets one `tracker_items` row's task status (`None` = open; plan round-6-feedback-todos
    /// WP-6); the refresh arrives as `views_invalidated`.
    fn tracker_item_set_status(&self, p: &cv_protocol::TrackerItemSetStatusParams) -> Result<()>;
    /// Sets one boolean frontmatter key of a note the editor has not open (plan
    /// round-8-intake-views-anchor WP-3); the refresh arrives as a file change.
    fn note_set_bool(&self, p: &cv_protocol::NoteSetBoolParams) -> Result<()>;
    /// Reports this process's memory snapshot to the daemon (plan memory-instrumentation-and-
    /// reduction WP-M2); an old daemon answers method-not-found, which callers drop.
    fn memory_report(&self, report: &cv_protocol::MemoryReport) -> Result<()>;
    /// Plan round-24 WP-3: the stored description of vault image `path`, if any. An old daemon
    /// answers method-not-found, which reads as `None`. Defaults to `None` (fakes).
    fn image_description(&self, _path: &str) -> Result<Option<String>> {
        Ok(None)
    }
    /// The publication hosts learned by the hub. An old daemon answers method-not-found (the
    /// default here); a replica without its hub answers `UNAVAILABLE`.
    fn learned_hosts(&self) -> Result<Vec<cv_protocol::LearnedHost>> {
        Err(method_not_found("learned_hosts"))
    }
    /// Plan sources-publication-model WP-7: the publication record the note `id` belongs to, or
    /// a proposed one (read-only). An old daemon answers method-not-found (the default here, for
    /// fakes), which the command reports as "restart the daemon".
    fn propose_source(&self, _id: NoteId) -> Result<cv_protocol::ProposeSourceResult> {
        Err(method_not_found("propose_source"))
    }
    /// Plan intake-removals-sources-rescan WP-6: resolves one fold group, all groups, or trims a
    /// line range of note `p.id` (the daemon is the only writer). A refusal is a result, not an
    /// error. An old daemon answers method-not-found (the default here, for fakes), which the
    /// caller reports as "restart the daemon".
    fn resolve_removals(
        &self,
        _p: &cv_protocol::ResolveRemovalsParams,
    ) -> Result<cv_protocol::ResolveRemovalsResult> {
        Err(method_not_found("resolve_removals"))
    }
    /// Plan intake-removals-sources-rescan WP-6: the next note after the given one that still has
    /// a removed-content fold. Defaults to method-not-found like [`Self::resolve_removals`].
    fn next_fold_note(
        &self,
        _p: &cv_protocol::NextFoldNoteParams,
    ) -> Result<cv_protocol::NextFoldNoteResult> {
        Err(method_not_found("next_fold_note"))
    }
    /// Plan intake-stage-jobs WP-5: clears the intake note `id`'s recorded stage outcomes, then admits
    /// its admissible stages (`cv intake retry`). Defaults to method-not-found (an old daemon).
    fn intake_retry(&self, _id: NoteId) -> Result<cv_protocol::IntakeRetryResult> {
        Err(method_not_found("intake_retry"))
    }
    /// Plan intake-stage-jobs WP-7: the intake note's stage states and what each unsettled
    /// stage is doing (`NOT_FOUND` for an id with no live intake note). Defaults to
    /// method-not-found (an old daemon).
    fn note_stages(&self, _id: NoteId) -> Result<cv_protocol::NoteStagesResult> {
        Err(method_not_found("note_stages"))
    }
    /// Subscribes to `topics`; notifications arrive on the returned channel, which closes when
    /// the connection drops. A later call replaces the earlier receiver.
    fn subscribe(&self, topics: &[Topic]) -> Result<Receiver<Notification>>;
    /// The vault root on disk (from `hello`).
    fn vault_root(&self) -> &Path;
    /// The local read-only index handle.
    fn index(&self) -> &LocalIndex;
    /// The `state.db` path (from `hello`).
    fn state_db(&self) -> &Path;

    /// Reads a note from disk with the same content hash the daemon uses for CAS.
    fn read_file(&self, path: &str) -> Result<(Vec<u8>, ContentHash)> {
        let abs = vault_abs(self.vault_root(), path)?;
        let bytes = std::fs::read(abs).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => DaemonError::NotFound(path.to_owned()),
            _ => DaemonError::Io(e),
        })?;
        let hash = ContentHash::of(&bytes);
        Ok((bytes, hash))
    }
}

/// The daemon's "method not found" answer for `method` (what an older daemon sends).
pub fn method_not_found(method: &str) -> DaemonError {
    DaemonError::Rpc(cv_protocol::RpcError {
        code: cv_protocol::error_codes::METHOD_NOT_FOUND,
        message: format!("method not found: {method}"),
        data: None,
    })
}

/// Whether `e` is the daemon's "method not found" answer.
pub fn is_method_not_found(e: &DaemonError) -> bool {
    matches!(e, DaemonError::Rpc(r) if r.code == cv_protocol::error_codes::METHOD_NOT_FOUND)
}

/// Whether `e` says that a replica cannot reach its hub.
pub fn is_unavailable(e: &DaemonError) -> bool {
    matches!(e, DaemonError::Rpc(r) if r.code == cv_protocol::error_codes::UNAVAILABLE)
}

/// The user-facing text of a failed call, prefixed with `what`; an older daemon that lacks the
/// request answers method-not-found.
#[must_use]
pub fn call_error_text(what: &str, e: &DaemonError) -> String {
    if is_method_not_found(e) {
        format!("{what}: the running daemon does not support this — restart it after installing")
    } else {
        format!("{what}: {e}")
    }
}

/// Joins a vault-relative path onto `root`, refusing absolute paths and `..`.
pub fn vault_abs(root: &Path, rel: &str) -> Result<PathBuf> {
    cv_vault::validate_rel_path(rel).map_err(|_| DaemonError::InvalidPath)?;
    Ok(root.join(rel))
}

/// Opens a fresh daemon client (plan editor-data-safety WP-1). Production:
/// `SocketDaemon::connect(default_socket())`; tests: a `FakeDaemon` factory. Blocking.
pub type Connector = Arc<dyn Fn() -> Result<Arc<dyn DaemonClient>> + Send + Sync>;

/// A fresh connection: the client and its notification receiver (subscribed to
/// [`ALL_TOPICS`]), carried from the reconnect task to the UI thread.
#[derive(Clone)]
pub struct Connection {
    pub client: Arc<dyn DaemonClient>,
    pub rx: Arc<Mutex<Option<Receiver<Notification>>>>,
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection").finish_non_exhaustive()
    }
}

/// Runs `connector` and subscribes the new client; any failure is a failed attempt.
pub fn connect(connector: &Connector) -> Result<Connection> {
    let client = connector()?;
    let rx = client.subscribe(&ALL_TOPICS)?;
    Ok(Connection {
        client,
        rx: Arc::new(Mutex::new(Some(rx))),
    })
}
