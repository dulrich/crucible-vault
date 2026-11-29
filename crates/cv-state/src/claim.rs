//! Claim eligibility (plan tn-review-2026-10-29-remediation WP-R1, finding T1): the one rule
//! both [`crate::StateDb::claim`] and [`crate::StateDb::observe_pool_wait`] apply to a queued
//! candidate — a busy resource key (I3), then the service breaker.

use crate::error::{Result, StateError};
use crate::health::{self, ServiceHealth};
use crate::job::{Job, JobStatus};
use crate::query;
use crate::store::StateDb;
use crate::telemetry::{self, WaitCause};
use cv_protocol::BreakerState;
use rusqlite::{Connection, Transaction, TransactionBehavior, params};
use std::collections::HashMap;

/// Every resource key held by a running job, mapped to that job's action (`job_type`). Fails
/// on an unreadable running row's keys (I3 fail-closed).
pub(crate) fn running_keys(conn: &Connection) -> Result<HashMap<String, String>> {
    let mut busy = HashMap::new();
    let mut stmt =
        conn.prepare("SELECT resource_keys, job_type FROM jobs WHERE status = 'running'")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    for row in rows {
        let (raw, job_type) = row?;
        let keys: Vec<String> = serde_json::from_str(&raw)?;
        for k in keys {
            busy.entry(k).or_insert_with(|| job_type.clone());
        }
    }
    Ok(busy)
}

/// One undeferred queued row (`job_type` added by plan job-slots-fast-lane WP-2 for the pool
/// filter).
pub(crate) struct Candidate {
    /// The job id.
    pub(crate) id: String,
    /// The raw `resource_keys` JSON.
    pub(crate) raw_keys: String,
    /// The breaker service, if any.
    pub(crate) service: Option<String>,
    /// The job type (`action:<id>`).
    pub(crate) job_type: String,
}

/// Every undeferred queued row at `now_ms`, highest lane then oldest id (the claim order).
pub(crate) fn candidates(tx: &Transaction<'_>, now_ms: i64) -> Result<Vec<Candidate>> {
    let mut stmt = tx.prepare(
        "SELECT id, resource_keys, service, job_type FROM jobs WHERE status = 'queued' AND (defer_until_ms IS NULL OR defer_until_ms <= ?1) ORDER BY lane ASC, id ASC",
    )?;
    Ok(stmt
        .query_map(params![now_ms], |r| {
            Ok(Candidate {
                id: r.get(0)?,
                raw_keys: r.get(1)?,
                service: r.get(2)?,
                job_type: r.get(3)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?)
}

/// How a half-open breaker is treated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProbeMode {
    /// The claim: a free half-open probe is taken (the caller stores the health).
    Take,
    /// The permit-wait observation: read-only peek, never takes the probe (audit E2).
    Peek,
}

/// The classifier's verdict on one candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Eligibility {
    /// Claimable; `probe_taken` when [`ProbeMode::Take`] acquired the half-open probe (the
    /// caller must store the mutated health).
    Claimable { probe_taken: bool },
    /// Not claimable: waits for `cause`, named by `blocker` (key holder's action or service).
    Wait { cause: WaitCause, blocker: String },
}

/// The one eligibility rule over a candidate's parsed `keys`, its `service`, the busy-key map
/// ([`running_keys`]) and the service's loaded breaker `health` (`None` = no breaker entry).
pub(crate) fn classify(
    keys: &[String],
    service: Option<&str>,
    busy: &HashMap<String, String>,
    health: Option<&mut ServiceHealth>,
    mode: ProbeMode,
    now_ms: i64,
) -> Eligibility {
    if let Some(holder) = keys.iter().find_map(|k| busy.get(k)) {
        return Eligibility::Wait {
            cause: WaitCause::Key,
            blocker: holder.clone(),
        };
    }
    let (Some(svc), Some(h)) = (service, health) else {
        return Eligibility::Claimable { probe_taken: false };
    };
    let breaker = || Eligibility::Wait {
        cause: WaitCause::Breaker,
        blocker: svc.to_owned(),
    };
    match (h.state, mode) {
        (BreakerState::Closed, _) => Eligibility::Claimable { probe_taken: false },
        (BreakerState::Open, _) => breaker(),
        (BreakerState::HalfOpen, ProbeMode::Take) => {
            if h.try_acquire_probe(now_ms) {
                Eligibility::Claimable { probe_taken: true }
            } else {
                breaker()
            }
        }
        (BreakerState::HalfOpen, ProbeMode::Peek) => {
            if h.probe_in_flight() {
                breaker()
            } else {
                Eligibility::Claimable { probe_taken: false }
            }
        }
    }
}

/// What one queued or running job is doing now, by the claim's own rule (plan
/// `intake-stage-jobs` WP-7; read-only: [`ProbeMode::Peek`], nothing stored).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Activity {
    /// Running.
    Running,
    /// Queued and claimable now (a free half-open probe included).
    Claimable,
    /// Queued behind a busy resource key held by a running `blocker` action.
    WaitKey { blocker: String },
    /// Queued behind `service`: its breaker gates the claim, or the job is deferred with a
    /// service tag and its timer has not elapsed.
    WaitService { service: String },
    /// Queued with an untagged deferral whose timer has not elapsed.
    Deferred,
}

/// One pending job's [`Activity`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobActivity {
    /// The job type (`action:<id>`).
    pub job_type: String,
    /// Its resource keys (an unparseable row has none).
    pub resource_keys: Vec<String>,
    /// What it is doing.
    pub activity: Activity,
}

/// Every queued or running job's [`Activity`] at `now_ms`.
pub(crate) fn activity(conn: &Connection, now_ms: i64) -> Result<Vec<JobActivity>> {
    let busy = running_keys(conn)?;
    let mut stmt = conn.prepare(
        "SELECT status, resource_keys, service, job_type, defer_until_ms FROM jobs WHERE status IN ('queued', 'running') ORDER BY lane ASC, id ASC",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<i64>>(4)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut out = Vec::with_capacity(rows.len());
    for (status, raw, service, job_type, defer) in rows {
        let keys: Vec<String> = serde_json::from_str(&raw).unwrap_or_default();
        let activity = if status == "running" {
            Activity::Running
        } else if defer.is_some_and(|d| d > now_ms) {
            match service {
                Some(service) => Activity::WaitService { service },
                None => Activity::Deferred,
            }
        } else {
            let mut h = match &service {
                Some(svc) => crate::health::load(conn, svc)?,
                None => None,
            };
            // The claim ticks every breaker first (an elapsed open window reads half-open); the
            // same tick here, in memory only.
            if let Some(h) = h.as_mut() {
                h.tick(now_ms);
            }
            match classify(
                &keys,
                service.as_deref(),
                &busy,
                h.as_mut(),
                ProbeMode::Peek,
                now_ms,
            ) {
                Eligibility::Claimable { .. } => Activity::Claimable,
                Eligibility::Wait {
                    cause: WaitCause::Key,
                    blocker,
                } => Activity::WaitKey { blocker },
                Eligibility::Wait { blocker, .. } => Activity::WaitService { service: blocker },
            }
        };
        out.push(JobActivity {
            job_type,
            resource_keys: keys,
            activity,
        });
    }
    Ok(out)
}

impl StateDb {
    /// Every queued job, oldest first (the reload re-tag reads their params).
    pub fn queued_jobs(&self) -> Result<Vec<Job>> {
        query::queued(&self.conn)
    }

    /// Sets a queued job's breaker tag (`None` = untagged); a non-queued row is untouched.
    pub fn retag_queued(&mut self, id: &str, service: Option<&str>) -> Result<bool> {
        let n = self.conn.execute(
            "UPDATE jobs SET service = ?2 WHERE id = ?1 AND status = 'queued'",
            params![id, service],
        )?;
        Ok(n > 0)
    }

    /// A claimed job whose tag went stale: back to queued under `service`, without running and
    /// without spending an attempt. The old service's held half-open probe is retired (released,
    /// never credited); the new service's breaker is not touched.
    pub fn requeue_retagged(&mut self, id: &str, service: Option<&str>, now_ms: i64) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(job) = query::get(&tx, id)? else {
            return Err(StateError::NoSuchJob(id.to_owned()));
        };
        if job.status != JobStatus::Running || job.claim_token.as_deref() != Some(&self.token) {
            return Err(StateError::WrongStatus {
                id: id.to_owned(),
                status: job.status,
                expected: "running under this claim token",
            });
        }
        tx.execute(
            "UPDATE jobs SET status = 'queued', service = ?2, attempts = MAX(attempts - 1, 0), claim_token = NULL, claimed_at_ms = NULL WHERE id = ?1",
            params![id, service],
        )?;
        telemetry::record_settle(&tx, id, now_ms)?;
        if let Some(old) = &job.service
            && let Some(mut h) = health::load(&tx, old)?
            && h.state == BreakerState::HalfOpen
            && h.probe_in_flight()
        {
            h.release_probe();
            health::store(&tx, &h)?;
        }
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn health(state: BreakerState, probe: Option<i64>) -> ServiceHealth {
        let mut h = ServiceHealth::fresh("svc");
        h.state = state;
        h.probe_acquired_at_ms = probe;
        h
    }

    #[test]
    fn classifier_covers_key_breaker_probe_and_claimable() {
        let busy: HashMap<String, String> = [("n".to_owned(), "holder".to_owned())].into();
        let keys = |k: &str| vec![k.to_owned()];
        let wait = |cause, b: &str| Eligibility::Wait {
            cause,
            blocker: b.to_owned(),
        };
        let free = |probe_taken| Eligibility::Claimable { probe_taken };
        for mode in [ProbeMode::Take, ProbeMode::Peek] {
            // Busy key wins over any breaker.
            let mut h = health(BreakerState::Open, None);
            let got = classify(&keys("n"), Some("svc"), &busy, Some(&mut h), mode, 5);
            assert_eq!(got, wait(WaitCause::Key, "holder"));
            // Open breaker.
            let got = classify(&keys("m"), Some("svc"), &busy, Some(&mut h), mode, 5);
            assert_eq!(got, wait(WaitCause::Breaker, "svc"));
            // Half-open, probe already taken.
            let mut h = health(BreakerState::HalfOpen, Some(1));
            let got = classify(&keys("m"), Some("svc"), &busy, Some(&mut h), mode, 5);
            assert_eq!(got, wait(WaitCause::Breaker, "svc"));
            // Claimable: closed breaker, no breaker entry, no service.
            let mut h = health(BreakerState::Closed, None);
            let got = classify(&keys("m"), Some("svc"), &busy, Some(&mut h), mode, 5);
            assert_eq!(got, free(false));
            assert_eq!(
                classify(&[], Some("svc"), &busy, None, mode, 5),
                free(false)
            );
            assert_eq!(classify(&[], None, &busy, None, mode, 5), free(false));
        }
        // Half-open, probe free: the claim takes it, the observation only peeks.
        let mut h = health(BreakerState::HalfOpen, None);
        let got = classify(&[], Some("svc"), &busy, Some(&mut h), ProbeMode::Peek, 5);
        assert_eq!((got, h.probe_acquired_at_ms), (free(false), None));
        let got = classify(&[], Some("svc"), &busy, Some(&mut h), ProbeMode::Take, 5);
        assert_eq!((got, h.probe_acquired_at_ms), (free(true), Some(5)));
    }
}
