//! The normalized event model the watcher and the writer emit, and its one wire conversion.

use std::time::Duration;

use crate::hash::ContentHash;

/// What happened to a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventKind {
    Created,
    Modified,
    /// Gone; `replaced_by` names the note that absorbed it when the writer deleted it via
    /// `VaultWriter::delete_replaced` (round 11 WP-1, Decision 1; emitted by the writer).
    Deleted {
        replaced_by: Option<String>,
    },
    /// Moved from `from` to the event's path.
    Renamed {
        from: String,
    },
}

/// Who caused it: [`Origin::Daemon`] for the daemon's own mutation (reported by the writer before
/// its call returns), [`Origin::External`] for anyone else's (applied to the index before it is
/// emitted). What an apply brings in from another host's commits is `External` too, although the
/// writer puts it in place and reports it.
pub use cv_protocol::Origin;

/// A normalized vault change. Equality compares the change itself (`path`, `kind`, `origin`);
/// `id` and `hash` are delivery metadata (plan note-path-continuity D2).
#[derive(Debug, Clone)]
pub struct VaultEvent {
    /// Vault-relative path.
    pub path: String,
    pub kind: EventKind,
    pub origin: Origin,
    /// The note id of the file this event concerns (plan note-identity D1; minted on demand,
    /// `None` without an id sink or on a store failure). A rename keeps it; a delete carries the
    /// retired id.
    pub id: Option<crate::NoteId>,
    /// The content hash this change produced (`None` for deletes, or when unknown), captured
    /// at mutation time so the event never reports a later state of the path.
    pub hash: Option<ContentHash>,
}

impl VaultEvent {
    /// An event without delivery metadata.
    #[must_use]
    pub fn new(path: impl Into<String>, kind: EventKind, origin: Origin) -> Self {
        Self {
            path: path.into(),
            kind,
            origin,
            id: None,
            hash: None,
        }
    }
}

impl PartialEq for VaultEvent {
    fn eq(&self, o: &Self) -> bool {
        self.path == o.path && self.kind == o.kind && self.origin == o.origin
    }
}

impl Eq for VaultEvent {}

/// The one typed conversion to the wire's flat [`cv_protocol::FileChange`] (`from` is set only
/// for a rename, `replaced_by` only for a delete). The hash is the one the mutation produced,
/// carried on the event (plan note-path-continuity WP-2); renames and deletes report none.
impl From<VaultEvent> for cv_protocol::FileChange {
    fn from(ev: VaultEvent) -> Self {
        use cv_protocol::ChangeKind;
        let (kind, from, replaced_by) = match ev.kind {
            EventKind::Created => (ChangeKind::Created, None, None),
            EventKind::Modified => (ChangeKind::Modified, None, None),
            EventKind::Deleted { replaced_by } => (ChangeKind::Deleted, None, replaced_by),
            EventKind::Renamed { from } => (ChangeKind::Renamed, Some(from), None),
        };
        let hash = match kind {
            ChangeKind::Created | ChangeKind::Modified => ev.hash.map(|h| h.as_str().to_owned()),
            ChangeKind::Deleted | ChangeKind::Renamed => None,
        };
        Self {
            path: ev.path,
            kind,
            hash,
            origin: ev.origin,
            from,
            replaced_by,
            id: ev.id,
        }
    }
}

/// Watcher timings.
#[derive(Debug, Clone, Copy)]
pub struct WatchConfig {
    /// A path is examined once no raw event touched it for this long.
    pub debounce: Duration,
    /// How long the writer's echo records live.
    pub echo_ttl: Duration,
}

impl Default for WatchConfig {
    fn default() -> Self {
        Self {
            debounce: Duration::from_millis(150),
            echo_ttl: Duration::from_secs(5),
        }
    }
}

/// An External transition's id: there is no caller to report a store failure to, so it is logged
/// and the event carries no id; startup repair reconciles a row left stale (Decision 3/4).
pub(super) fn external_id(
    r: crate::note_id::IdResult<crate::note_id::NoteId>,
) -> Option<crate::note_id::NoteId> {
    r.map_err(|e| tracing::warn!(error = %e, "note id: external transition not recorded"))
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The typed event → flat wire input: `from` only on a rename, `replaced_by` only on a
    /// delete, and only a create/modify carries its hash.
    #[test]
    fn event_converts_to_file_change() {
        use cv_protocol::{ChangeKind, FileChange, NoteId};
        let mut ev = VaultEvent::new(
            "b.md",
            EventKind::Renamed {
                from: "a.md".into(),
            },
            Origin::Daemon,
        );
        ev.id = Some(NoteId(3));
        ev.hash = Some(ContentHash::of(b"x"));
        let c = FileChange::from(ev);
        assert_eq!(
            (c.kind, c.from.as_deref(), c.hash, c.id),
            (ChangeKind::Renamed, Some("a.md"), None, Some(NoteId(3)))
        );
        let mut ev = VaultEvent::new("b.md", EventKind::Modified, Origin::External);
        ev.hash = Some(ContentHash::of(b"x"));
        let c = FileChange::from(ev);
        assert_eq!(
            (c.kind, c.from, c.hash),
            (
                ChangeKind::Modified,
                None,
                Some(ContentHash::of(b"x").as_str().to_owned())
            )
        );
        let c = FileChange::from(VaultEvent::new(
            "a.md",
            EventKind::Deleted {
                replaced_by: Some("k.md".into()),
            },
            Origin::Daemon,
        ));
        assert_eq!(
            (c.kind, c.from, c.replaced_by.as_deref()),
            (ChangeKind::Deleted, None, Some("k.md"))
        );
    }
}
