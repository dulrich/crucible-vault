//! `vault_apply` (plan multi-host-replica WP-2): the engine is [`crate::vault_apply`].

use cv_protocol::{VaultApplyParams, VaultApplyResult};

use super::*;
use crate::vault_apply::{Applied, ApplyError, Preparation, apply, prepare};

/// Whether `s` is a full git object id as git prints it (SHA-1 or SHA-256).
fn is_object_id(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

impl Shared {
    /// `vault_apply`: prepares off the writer thread, then applies in one writer job. Both run in
    /// one blocking task, so a client that goes away does not stop an apply between the two. The
    /// writer sends the events.
    pub(super) async fn vault_apply(
        &self,
        p: VaultApplyParams,
    ) -> Result<VaultApplyResult, RpcError> {
        if !is_object_id(&p.commit) {
            return Err(rpc_err(
                error_codes::INVALID_PARAMS,
                "commit is not a full object id",
            ));
        }
        let vault = self.vault_root.clone();
        let holds = self.holds_view();
        self.with_writer(move |w| {
            let host = crate::vault_git::this_host();
            let time = chrono::Local::now().fixed_offset();
            let done = match prepare(&vault, &p.commit, &host, time) {
                Ok(Preparation::AlreadyAt) => return Ok(VaultApplyResult::AlreadyThere),
                Ok(Preparation::Ready(ready)) => w
                    .call(move |vw| apply(vw, *ready, |paths| holds.count(paths)))
                    .map_err(rpc_from_vault)?,
                Err(e) => Err(e),
            };
            answer(done)
        })
        .await?
    }
}

fn answer(done: Result<Applied, ApplyError>) -> Result<VaultApplyResult, RpcError> {
    match done {
        Ok(a) => {
            tracing::info!(
                files = a.files,
                moves = a.moves,
                copies = a.copies,
                "vault apply: done"
            );
            Ok(VaultApplyResult::Applied {
                commit: a.commit,
                files: a.files,
                moves: a.moves,
                copies: a.copies,
            })
        }
        Err(ApplyError::Later(why)) => Ok(VaultApplyResult::Later(why)),
        Err(ApplyError::Refused(reason)) => Ok(VaultApplyResult::Refused { reason }),
        Err(e @ ApplyError::Fatal(_)) => {
            tracing::error!(error = %e, "vault apply failed");
            Err(internal(e))
        }
    }
}
