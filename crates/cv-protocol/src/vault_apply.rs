//! `vault_apply` (plan multi-host-replica WP-2): moving the vault to a commit.

use std::fmt;

use serde::{Deserialize, Serialize};

/// `vault_apply` params.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VaultApplyParams {
    /// A full commit id: 40 or 64 lower-case hex digits.
    pub commit: String,
}

/// `vault_apply` result. Counts and reasons only, never a path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum VaultApplyResult {
    /// The vault is at `commit` now.
    Applied {
        commit: String,
        /// Paths created, changed or removed; a move is not counted here.
        files: usize,
        /// Notes and attachments moved.
        moves: usize,
        /// Conflict copies written for files edited while the apply was interrupted.
        copies: usize,
    },
    /// `HEAD` was the commit already.
    AlreadyThere,
    /// Nothing changed; a later try can succeed.
    Later(VaultApplyLater),
    /// Nothing changed, and someone has to act first.
    Refused { reason: VaultApplyRefused },
}

/// Why an apply changed nothing for now; a later try can succeed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", content = "count", rename_all = "snake_case")]
pub enum VaultApplyLater {
    /// Another process holds a git lock, or another apply is under way.
    Busy,
    /// This many changed paths differ from `HEAD` in the work tree or the index.
    Uncommitted(usize),
    /// This many changed paths are held by a running job.
    Held(usize),
    /// `HEAD` is no longer the commit the apply was prepared for.
    HeadMoved,
    /// The commit does not descend from `HEAD`.
    NotDescendant,
}

impl fmt::Display for VaultApplyLater {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy => f.write_str("another process holds a git lock"),
            Self::Uncommitted(n) => write!(f, "{n} changed paths have uncommitted edits"),
            Self::Held(n) => write!(f, "{n} changed paths are in use"),
            Self::HeadMoved => f.write_str("HEAD has moved"),
            Self::NotDescendant => f.write_str("the commit does not descend from HEAD"),
        }
    }
}

/// Why the repository is in no state for an apply; someone has to act.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VaultApplyRefused {
    /// `HEAD` is detached or on another branch.
    NotOnMaster,
    /// A merge, rebase, cherry-pick or revert is in progress.
    InProgress,
    /// The index has unmerged entries.
    Unmerged,
}

impl fmt::Display for VaultApplyRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotOnMaster => "master is not checked out",
            Self::InProgress => "a merge, rebase, cherry-pick or revert is in progress",
            Self::Unmerged => "the git index has unmerged entries",
        })
    }
}
