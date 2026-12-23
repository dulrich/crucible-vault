//! Removal verdicts made on a replica, delivered to the hub exactly once (plan multi-host-replica
//! WP-7).
//!
//! Each verdict gets a random key in the transaction that inserts it and is sent until the hub
//! has answered; the hub stores a key once. So a lost answer, or either daemon stopping at any
//! point, only sends the same keys again.

use std::convert::Infallible;
use std::io::Read;

use cv_ingest::boilerplate::{line_key, normalize_line};
use cv_protocol::{
    DeliverRemovalLabelsParams, DeliverRemovalLabelsResult, DeliveredRemovalLabel, NoteId,
    NoteLocation, methods,
};
use cv_state::{DeliveredLabel, RemovalLabel, WaitingLabel};

use super::images::is_hex32;
use super::*;
use crate::hub_client::HubError;

/// The most verdicts one `deliver_removal_labels` may carry.
pub(super) const MAX_BATCH: usize = 200;

/// `n` delivery keys: 128 random bits each, in hex.
fn mint(n: usize) -> std::io::Result<Vec<String>> {
    let mut random = std::fs::File::open("/dev/urandom")?;
    (0..n)
        .map(|_| {
            let mut bits = [0u8; 16];
            random.read_exact(&mut bits)?;
            Ok(format!("{:032x}", u128::from_be_bytes(bits)))
        })
        .collect()
}

/// Inserts the verdicts `rows` of a replica, each with its delivery key. Without random bits they
/// are stored without keys, which [`key_old`] adds at the next start.
pub(super) fn insert(state: &Mutex<StateDb>, rows: Vec<RemovalLabel>) -> cv_state::Result<()> {
    match mint(rows.len()) {
        Ok(keys) => {
            let rows: Vec<_> = rows.into_iter().zip(keys).collect();
            lock(state).insert_waiting_removal_labels(&rows)
        }
        Err(e) => {
            tracing::warn!(error = %e, rows = rows.len(), "no delivery keys; the verdicts wait for the next start");
            lock(state).insert_removal_labels(&rows).map(drop)
        }
    }
}

/// Gives the verdicts without a key one, at a replica's start: those made before there were keys.
pub(super) fn key_old(state: &Mutex<StateDb>) -> Result<()> {
    let mut db = lock(state);
    let ids = db.unkeyed_removal_labels()?;
    if ids.is_empty() {
        return Ok(());
    }
    let keys = mint(ids.len()).context("reading /dev/urandom")?;
    let rows: Vec<_> = ids.into_iter().zip(keys).collect();
    db.key_removal_labels(&rows)?;
    tracing::info!(rows = rows.len(), "removal verdicts now wait for delivery");
    Ok(())
}

fn invalid(m: String) -> RpcError {
    rpc_err(error_codes::INVALID_PARAMS, m)
}

/// The rows of `p` as the hub stores them, or what is wrong with it.
fn checked(p: DeliverRemovalLabelsParams) -> Result<Vec<DeliveredLabel>, RpcError> {
    let n = p.labels.len();
    if n > MAX_BATCH {
        return Err(invalid(format!("at most {MAX_BATCH} labels, got {n}")));
    }
    p.labels
        .into_iter()
        .enumerate()
        .map(|(i, l)| {
            if !is_hex32(&l.key) {
                return Err(invalid(format!(
                    "labels[{i}].key is not 32 lower-case hex digits"
                )));
            }
            if normalize_line(&l.line).as_deref() != Some(l.line.as_str()) {
                return Err(invalid(format!("labels[{i}].line is not normalized")));
            }
            Ok(DeliveredLabel {
                key: l.key,
                path: l.path,
                label: RemovalLabel {
                    note_id: None,
                    publication: l.publication,
                    kind: l.kind,
                    verdict: l.verdict,
                    origin: l.origin,
                    line_key: line_key(&l.line),
                    line: l.line,
                    at_ms: l.at_ms,
                },
            })
        })
        .collect()
}

/// `waiting` as sent: the note's path instead of its id.
fn on_wire(db: &StateDb, waiting: &WaitingLabel) -> cv_state::Result<DeliveredRemovalLabel> {
    let id = waiting.label.note_id.and_then(|id| u64::try_from(id).ok());
    let path = match id.map(|id| db.note_id_locate(NoteId(id))).transpose()? {
        Some(NoteLocation::Live { path }) => Some(path),
        _ => None,
    };
    let l = &waiting.label;
    Ok(DeliveredRemovalLabel {
        key: waiting.key.clone(),
        path,
        publication: l.publication.clone(),
        kind: l.kind.clone(),
        verdict: l.verdict,
        origin: l.origin,
        line: l.line.clone(),
        at_ms: l.at_ms,
    })
}

impl Shared {
    /// `deliver_removal_labels` on the hub: all of `p` in one transaction, or nothing.
    pub(super) fn accept_removal_labels(
        &self,
        p: DeliverRemovalLabelsParams,
    ) -> Result<DeliverRemovalLabelsResult, RpcError> {
        let rows = checked(p)?;
        let stored = lock(&self.state)
            .accept_removal_labels(&rows, now_ms())
            .map_err(rpc_from_state)?;
        let known = (rows.len() as u64).saturating_sub(stored);
        tracing::info!(stored, known, "removal verdicts of a replica");
        Ok(DeliverRemovalLabelsResult { stored, known })
    }

    /// Delivers what waits, then whatever is added, for as long as the link (`epoch`) is up: the
    /// link task drops this when it goes down.
    pub(super) async fn deliver_while_up(&self, epoch: u64) -> Infallible {
        let Err(e) = self.deliver_loop(epoch).await;
        match &e {
            HubError::Unreachable { reason, .. } => self.hub_down(epoch, reason),
            HubError::Incompatible { reason } => {
                tracing::warn!(%reason, "removal verdicts wait: the hub does not take them");
            }
            HubError::Rpc(e) => {
                tracing::warn!(error = %e.message, "removal verdicts wait: reading them");
            }
        }
        std::future::pending().await
    }

    /// Returns only with an error. A row the hub refuses is passed over until the next connection.
    async fn deliver_loop(&self, epoch: u64) -> Result<Infallible, HubError> {
        let mut after = 0;
        let (mut delivered, mut refused) = (0, 0);
        loop {
            let batch = lock(&self.state)
                .waiting_removal_labels(after, MAX_BATCH)
                .map_err(|e| HubError::Rpc(rpc_from_state(e)))?;
            let Some(last) = batch.last() else {
                if delivered + refused > 0 {
                    tracing::info!(delivered, refused, "removal verdicts sent to the hub");
                }
                (delivered, refused) = (0, 0);
                self.delivery_woken().await;
                continue;
            };
            after = last.id;
            match self.deliver(epoch, &batch).await {
                Ok(()) => delivered += batch.len(),
                Err(HubError::Rpc(_)) if batch.len() > 1 => {
                    for one in batch.chunks(1) {
                        match self.deliver(epoch, one).await {
                            Ok(()) => delivered += 1,
                            Err(HubError::Rpc(_)) => refused += 1,
                            Err(e) => return Err(e),
                        }
                    }
                }
                Err(HubError::Rpc(_)) => refused += 1,
                Err(e) => return Err(e),
            }
        }
    }

    /// Sends `batch` and marks it delivered once the hub has accounted for every row.
    async fn deliver(&self, epoch: u64, batch: &[WaitingLabel]) -> Result<(), HubError> {
        let state_err = |e| HubError::Rpc(rpc_from_state(e));
        let labels = {
            let db = lock(&self.state);
            batch
                .iter()
                .map(|w| on_wire(&db, w))
                .collect::<cv_state::Result<Vec<_>>>()
                .map_err(state_err)?
        };
        let answer = self
            .deliver_call::<methods::DeliverRemovalLabels>(
                epoch,
                DeliverRemovalLabelsParams { labels },
            )
            .await?;
        if answer.stored.saturating_add(answer.known) != batch.len() as u64 {
            return Err(HubError::unreachable("malformed answer"));
        }
        let ids: Vec<i64> = batch.iter().map(|w| w.id).collect();
        lock(&self.state)
            .mark_removal_labels_delivered(&ids, now_ms())
            .map_err(state_err)
    }
}
