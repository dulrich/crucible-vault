//! Store tests: retry transitions, queue listing filters, the reader's intake view and the
//! oldest-first order of the queued-job read. Synthetic data only (I1).

use crate::*;
use cv_protocol::{Lane, TrackerOutcome};
use serde_json::json;

fn new_job(key: &str) -> NewJob {
    NewJob {
        job_type: "t".into(),
        lane: Lane::Background,
        dedupe_key: Some(key.into()),
        params: json!({}),
        resource_keys: vec![],
        service: None,
    }
}

fn enq(s: &mut StateDb, key: &str, now: i64) -> String {
    match s.enqueue(new_job(key), now).unwrap() {
        EnqueueOutcome::Enqueued(id) | EnqueueOutcome::Duplicate(id) => id,
    }
}

#[test]
fn retry_job_transitions_and_refusals() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = StateDb::open(&dir.path().join("state.db"), 1, QueueConfig::default()).unwrap();
    let a = enq(&mut s, "a", 1);
    assert!(matches!(
        s.retry_job("nope", 2),
        Err(StateError::NoSuchJob(_))
    ));
    assert!(matches!(
        s.retry_job(&a, 2),
        Err(StateError::WrongStatus { .. })
    ));
    let claimed = s.claim(3).unwrap().unwrap();
    assert_eq!(claimed.id, a);
    assert!(
        matches!(s.retry_job(&a, 4), Err(StateError::WrongStatus { .. })),
        "running refused"
    );
    s.settle(
        &a,
        &JobResult::Failed {
            error: "boom".into(),
            reason: None,
        },
        5,
    )
    .unwrap();
    assert_eq!(s.retry_job(&a, 6).unwrap(), RetryOutcome::Retried);
    let j = s.job(&a).unwrap().unwrap();
    assert_eq!(j.status, JobStatus::Queued);
    assert_eq!(j.attempts, 0);
    assert!(j.error.is_none() && j.settled_at_ms.is_none() && j.claim_token.is_none());
    // Cancelled → retried; a pending sibling with the same key → Duplicate, nothing changes.
    s.cancel(&a, 7).unwrap();
    let b = enq(&mut s, "a", 8);
    assert_ne!(a, b);
    assert_eq!(s.retry_job(&a, 9).unwrap(), RetryOutcome::Duplicate(b));
    assert_eq!(s.job(&a).unwrap().unwrap().status, JobStatus::Cancelled);
}

fn item(kind: &str, id: &str, seen: i64, day: &str, outcome: TrackerOutcome) -> TrackerItem {
    TrackerItem {
        source_kind: kind.into(),
        source_key: "src".into(),
        item_id: id.into(),
        title: "T".into(),
        url: "u".into(),
        first_seen_ms: seen,
        day: day.into(),
        outcome,
        score: None,
        full_body: None,
        note_path: None,
        source_name: None,
        duration_s: None,
        word_count: None,
        access: None,
        complete: None,
        full_word_count: None,
    }
}

#[test]
fn list_filters_deferred_and_reader_intake() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("state.db");
    let mut s = StateDb::open(&p, 1, QueueConfig::default()).unwrap();
    let a = enq(&mut s, "a", 1);
    let _b = enq(&mut s, "b", 2);
    assert_eq!(s.claim(3).unwrap().unwrap().id, a);
    s.settle(
        &a,
        &JobResult::Deferred {
            retry_after_ms: 1_000,
            service_unhealthy: None,
        },
        4,
    )
    .unwrap();
    let q = |deferred| ListQuery {
        status: Some(JobStatus::Queued),
        deferred,
        now_ms: 10,
        ..ListQuery::default()
    };
    let deferred = s.list(&q(Some(true))).unwrap();
    assert_eq!(deferred.len(), 1);
    assert_eq!(deferred[0].id, a);
    assert_eq!(s.list(&q(Some(false))).unwrap().len(), 1);
    assert_eq!(s.list(&q(None)).unwrap().len(), 2);
    s.insert_tracker_item(&item(
        "youtube",
        "v1",
        5,
        "2026-10-15",
        TrackerOutcome::Line,
    ))
    .unwrap();
    s.insert_tracker_item(&item(
        "blog",
        "p0",
        6,
        "2026-10-14",
        TrackerOutcome::Ignored,
    ))
    .unwrap();
    s.insert_tracker_item(&item("blog", "p1", 7, "2026-10-15", TrackerOutcome::Note))
        .unwrap();
    let r = StateReader::open(&p).unwrap();
    assert_eq!(r.tracker_item_count().unwrap(), 3);
    assert_eq!(r.link_record_count().unwrap(), 0);
    let ids = |q: IntakeQuery| {
        r.tracker_items(&q)
            .unwrap()
            .into_iter()
            .map(|i| i.item_id)
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(IntakeQuery::default()), ["p1", "p0", "v1"]);
    assert_eq!(
        ids(IntakeQuery {
            day: Some("2026-10-15".into()),
            ..IntakeQuery::default()
        }),
        ["p1", "v1"]
    );
    assert_eq!(
        ids(IntakeQuery {
            source_kind: Some("blog".into()),
            outcome: Some(TrackerOutcome::Ignored),
            ..IntakeQuery::default()
        }),
        ["p0"]
    );
    assert_eq!(
        ids(IntakeQuery {
            limit: 1,
            offset: 1,
            ..IntakeQuery::default()
        }),
        ["p0"]
    );
}

/// `queued_jobs` reads oldest first (job id order) whatever the lane, which is not the claim
/// order, and leaves out every job that is not queued.
#[test]
fn queued_jobs_are_oldest_first_across_lanes() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = StateDb::open(&dir.path().join("state.db"), 1, QueueConfig::default()).unwrap();
    let mut ids = Vec::new();
    for (i, lane) in [Lane::Background, Lane::User, Lane::Background]
        .into_iter()
        .enumerate()
    {
        let mut j = new_job(&format!("k{i}"));
        j.lane = lane;
        match s.enqueue(j, 10 + i64::try_from(i).unwrap()).unwrap() {
            EnqueueOutcome::Enqueued(id) | EnqueueOutcome::Duplicate(id) => ids.push(id),
        }
    }
    let got: Vec<String> = s.queued_jobs().unwrap().into_iter().map(|j| j.id).collect();
    assert_eq!(got, ids, "oldest first, lanes mixed");
    // The user-lane job claims first; it is running, so it drops out of the queued read.
    assert_eq!(s.claim(20).unwrap().unwrap().id, ids[1]);
    let got: Vec<String> = s.queued_jobs().unwrap().into_iter().map(|j| j.id).collect();
    assert_eq!(got, [ids[0].clone(), ids[2].clone()]);
}
