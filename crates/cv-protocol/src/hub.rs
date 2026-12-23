//! What a replica asks its hub (plan multi-host-replica WP-7). No type here carries a note id: ids
//! differ between hosts, so a note is named by its path and an image by its content.

use serde::{Deserialize, Serialize};

use crate::{NoteStagesResult, RemovalOrigin, RemovalVerdict};

/// `note_stages_by_path` params.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoteStagesByPathParams {
    /// Vault-relative note path.
    pub path: String,
}

/// `note_stages_by_path` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum NoteStagesByPathResult {
    /// The stages of the intake note at the path.
    Stages { stages: NoteStagesResult },
    /// The note at the path is not an intake note.
    NotIntake,
    /// The hub has no live note at the path.
    NoNote,
}

/// `image_narrative` params.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageNarrativeParams {
    /// 1 to 4 content keys, each 32 lower-case hex digits.
    pub md5s: Vec<String>,
}

/// `deliver_removal_labels` params.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliverRemovalLabelsParams {
    /// At most 200 verdicts, oldest first.
    pub labels: Vec<DeliveredRemovalLabel>,
}

/// One removal verdict on its way to the hub.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliveredRemovalLabel {
    /// The delivery key: 32 lower-case hex digits, unique across hosts.
    pub key: String,
    /// The note's live path when sent; absent when the note is gone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The note's `publication`, blank when none.
    pub publication: String,
    /// The span kind, blank when none.
    pub kind: String,
    pub verdict: RemovalVerdict,
    pub origin: RemovalOrigin,
    /// The line, normalized.
    pub line: String,
    /// When the verdict was made.
    pub at_ms: i64,
}

/// `deliver_removal_labels` result; the two counts add up to the verdicts sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliverRemovalLabelsResult {
    /// Stored by this call.
    pub stored: u64,
    /// Stored before under the same key.
    pub known: u64,
}

/// `deliver_mail` params: one `.eml` message of a replica.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliverMailParams {
    /// The message's bytes, at most 25 MiB decoded.
    pub data_base64: String,
}

/// `deliver_mail` result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliverMailResult {
    /// False when the hub had these bytes already.
    pub stored: bool,
}

/// `learned_hosts` result.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LearnedHostsResult {
    /// Every learned host, by host.
    pub hosts: Vec<LearnedHost>,
}

/// A publication host proved by a tracker observation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LearnedHost {
    /// The host, in canonical form.
    pub host: String,
    /// The publication that first proved it.
    pub publication: String,
    /// When it was first proved.
    pub first_ms: i64,
    /// The kind of evidence (e.g. `rss-link`, `mail-url`).
    pub evidence: String,
}

/// The replica's link to its hub, in `status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubStatus {
    /// Whether hub-owned state is read from the hub right now.
    pub reachable: bool,
    /// Why not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The hub's last answer, in milliseconds since the epoch; absent if there was none since the
    /// daemon started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_contact_ms: Option<i64>,
    /// Removal verdicts made here that the hub has not confirmed.
    pub verdicts_waiting: u64,
    /// Messages in this host's mail folder; absent when mail intake is off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mail_waiting: Option<u64>,
}
