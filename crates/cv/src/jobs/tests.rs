use super::*;
use cv_protocol::{IntakeListParams, JobsListParams};

fn a(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| (*s).to_owned()).collect()
}

#[test]
fn parse_accepts_and_rejects() {
    assert_eq!(
        parse(&a(&["jobs", "list", "--status", "failed", "--limit", "5"])),
        Some(Command::JobsList(JobsListParams {
            status: Some("failed".into()),
            limit: Some(5),
            ..JobsListParams::default()
        }))
    );
    assert_eq!(
        parse(&a(&["run", "link-scan", "--note", "a/b.md"])),
        Some(Command::Run {
            action_id: "link-scan".into(),
            note: Some("a/b.md".into())
        })
    );
    assert!(matches!(
        parse(&a(&[
            "intake",
            "list",
            "--day",
            "2026-10-15",
            "--outcome",
            "line"
        ])),
        Some(Command::IntakeList(_))
    ));
    assert_eq!(
        parse(&a(&["intake", "reconcile"])),
        Some(Command::IntakeReconcile { dry_run: false })
    );
    assert_eq!(
        parse(&a(&["intake", "reconcile", "--dry-run"])),
        Some(Command::IntakeReconcile { dry_run: true })
    );
    for (args, dry_run) in [
        (&["intake", "restore-stripped"][..], false),
        (&["intake", "restore-stripped", "--dry-run"], true),
    ] {
        assert_eq!(
            parse(&a(args)),
            Some(Command::IntakeRestoreStripped { dry_run })
        );
    }
    assert_eq!(
        parse(&a(&["intake", "pending"])),
        Some(Command::IntakePending {
            days: None,
            verbose: false
        })
    );
    assert_eq!(
        parse(&a(&["intake", "pending", "--verbose", "--days", "7"])),
        Some(Command::IntakePending {
            days: Some(7),
            verbose: true
        })
    );
    assert_eq!(
        parse(&a(&["sources", "rescan", "--dry-run"])),
        Some(Command::SourcesRescan { dry_run: true })
    );
    assert_eq!(
        parse(&a(&["sources", "rescan"])),
        Some(Command::SourcesRescan { dry_run: false })
    );
    assert_eq!(
        parse(&a(&["jobs", "retry", "j1"])),
        Some(Command::JobRetry("j1".into()))
    );
    let before = "2026-12-19T20:40:23-06:00";
    for (args, apply) in [
        (&["tracker", "seed", "--before", before][..], false),
        (&["tracker", "seed", "--before", before, "--apply"], true),
        (&["tracker", "seed", "--apply", "--before", before], true),
    ] {
        assert_eq!(
            parse(&a(args)),
            Some(Command::TrackerSeed {
                before: before.into(),
                apply
            })
        );
    }
    for bad in [
        &["tracker"][..],
        &["tracker", "seed"],
        &["tracker", "seed", "--apply"],
        &["tracker", "seed", "--before"],
        &["tracker", "seed", "--before", "--apply"],
        &["tracker", "seed", "--before", before, "--before", before],
        &["tracker", "seed", "--before", before, "--apply", "--apply"],
        &["tracker", "seed", "--before", before, "--dry-run"],
        &["jobs"],
        &["jobs", "list", "--limit"],
        &["jobs", "list", "--limit", "x"],
        &["jobs", "list", "--bogus", "1"],
        &["jobs", "retry"],
        &["jobs", "cancel", "a", "b"],
        &["run"],
        &["run", "x", "--note"],
        &["intake", "list", "stray", "x"],
        &["intake", "reconcile", "stray"],
        &["intake", "reconcile", "--dry-run", "x"],
        &["intake", "reconcile", "--dryrun"],
        &["intake", "restore-stripped", "--apply"],
        &["intake", "restore-stripped", "--dry-run", "x"],
        &["intake", "pending", "--days"],
        &["intake", "pending", "--days", "0"],
        &["intake", "pending", "--days", "x"],
        &["intake", "pending", "stray"],
    ] {
        assert_eq!(parse(&a(bad)), None, "{bad:?}");
        assert_eq!(run(&a(bad)), 2, "{bad:?}");
    }
}

/// Plan intake-stage-jobs WP-5: `cv intake retry <note>`; a missing note is a usage error.
#[test]
fn intake_retry_parses_and_rejects_a_missing_note() {
    assert_eq!(
        parse(&a(&["intake", "retry", "Blog/p.md"])),
        Some(Command::IntakeRetry("Blog/p.md".into()))
    );
    for bad in [
        &["intake", "retry"][..],
        &["intake", "retry", "--note"],
        &["intake", "retry", "a.md", "b.md"],
    ] {
        assert_eq!(parse(&a(bad)), None, "{bad:?}");
        assert_eq!(run(&a(bad)), 2, "{bad:?}");
    }
    assert!(USAGE.contains("cv intake retry <vault-path>"));
}

#[test]
fn unreachable_daemon_exits_1() {
    let dir = std::env::temp_dir().join(format!("cv-wp11-jobs-{}", std::process::id()));
    let home = dir.to_string_lossy().into_owned();
    let sock = dir.join("none.sock").to_string_lossy().into_owned();
    let config = Config::resolve(|k| match k {
        "HOME" => Some(home.clone()),
        "CV_SOCKET" => Some(sock.clone()),
        _ => None,
    })
    .unwrap();
    for cmd in [
        Command::JobsList(JobsListParams::default()),
        Command::JobRetry("j".into()),
        Command::Run {
            action_id: "x".into(),
            note: None,
        },
    ] {
        assert_eq!(execute(&config, &cmd), 1);
    }
    // A bad cutoff is refused before the daemon is asked.
    let bad = Command::TrackerSeed {
        before: "2026-12-19".into(),
        apply: true,
    };
    let err = call(&config, &bad).unwrap_err().to_string();
    assert!(err.starts_with("--before: \"2026-12-19\" is not"), "{err}");
    assert!(
        !config.spool_dir().exists(),
        "nothing spooled for an unreachable daemon"
    );
}

#[test]
fn query_validation() {
    let bad = JobsListParams {
        status: Some("pending".into()),
        ..JobsListParams::default()
    };
    assert!(list_query(&bad, 0).is_err());
    let q = list_query(
        &JobsListParams {
            status: Some("deferred".into()),
            limit: Some(10_000),
            ..JobsListParams::default()
        },
        7,
    )
    .unwrap();
    assert_eq!((q.deferred, q.limit, q.now_ms), (Some(true), MAX_LIMIT, 7));
    assert!(q.recent_first);
    assert!(
        intake_query(&IntakeListParams {
            day: Some("2026-1-5".into()),
            ..IntakeListParams::default()
        })
        .is_err()
    );
    assert!(
        intake_query(&IntakeListParams {
            outcome: Some("maybe".into()),
            ..IntakeListParams::default()
        })
        .is_err()
    );
}

/// Plan intake-stage-jobs WP-7: `cv intake list` golden — a linked unfinished note, a linked
/// finished one (closed row) and a line item; an older daemon's item (no new fields) keeps the
/// old layout.
#[test]
fn intake_list_golden() {
    // WP-R2 (B8): the wire carries typed stage states; the summary text is formatted here.
    let st =
        |states: serde_json::Value| Some(serde_json::json!({"kind": "blog", "stages": states}));
    let item = |id: &str,
                outcome: &str,
                note: Option<&str>,
                status: Option<&str>,
                st: Option<serde_json::Value>| {
        serde_json::from_value::<cv_protocol::IntakeItem>(serde_json::json!({
            "source_kind": "blog", "source_key": "k", "item_id": id, "title": format!("T {id}"),
            "url": format!("https://b.example/{id}"), "first_seen_ms": 1, "day": "2026-11-28",
            "outcome": outcome, "note_path": note, "status": status, "stages": st,
        }))
        .unwrap()
    };
    let r = cv_protocol::IntakeListResult {
        items: vec![
            item(
                "p1",
                "note",
                Some("Blog/p1.md"),
                None,
                st(serde_json::json!([
                    {"stage": "localize", "state": "done"},
                    {"stage": "image_describe", "state": "skipped", "reason": "no images"},
                    {"stage": "enrich", "state": "failed", "attempts": 1},
                    {"stage": "finalize", "state": "pending"},
                    {"stage": "index", "state": "pending"},
                ])),
            ),
            item(
                "p2",
                "note",
                Some("Blog/p2.md"),
                Some("x"),
                st(serde_json::json!([
                    {"stage": "localize", "state": "done"},
                    {"stage": "image_describe", "state": "done"},
                    {"stage": "enrich", "state": "done"},
                    {"stage": "finalize", "state": "skipped", "reason": "x"},
                    {"stage": "index", "state": "done"},
                ])),
            ),
            item("p3", "line", None, None, None),
        ],
    };
    assert_eq!(
        render::render_intake(&r),
        "2026-11-28  note  blog  p1  T p1  https://b.example/p1  note Blog/p1.md  stages 2/5 enrich=failed(1)\n\
         2026-11-28  note  blog  p2  T p2  https://b.example/p2  status x  note Blog/p2.md  stages 5/5 done\n\
         2026-11-28  line  blog  p3  T p3  https://b.example/p3\n"
    );
}

#[test]
fn tracker_backfill_parses() {
    let feed = "https://b.example/feed";
    for (args, apply) in [
        (&["tracker", "backfill", "--source", feed][..], false),
        (&["tracker", "backfill", "--source", feed, "--apply"], true),
        (&["tracker", "backfill", "--apply", "--source", feed], true),
    ] {
        assert_eq!(
            parse(&a(args)),
            Some(Command::TrackerBackfill {
                source: feed.into(),
                apply
            })
        );
    }
    for bad in [
        &["tracker", "backfill"][..],
        &["tracker", "backfill", "--apply"],
        &["tracker", "backfill", "--source"],
        &["tracker", "backfill", "--source", "--apply"],
        &["tracker", "backfill", "--source", feed, "--source", feed],
        &[
            "tracker", "backfill", "--source", feed, "--apply", "--apply",
        ],
        &["tracker", "backfill", "--source", feed, "--dry-run"],
        &["tracker", "backfill", feed],
    ] {
        assert_eq!(parse(&a(bad)), None, "{bad:?}");
    }
}

#[test]
fn tracker_backfill_renders_unfinished_failed_and_done_jobs() {
    let result = |status, message: Option<&str>, counts: serde_json::Value| {
        super::backfill::render(cv_protocol::TrackerBackfillResult {
            job_id: "j".into(),
            status,
            message: message.map(str::to_owned),
            counts: serde_json::from_value(counts).unwrap(),
        })
    };
    let none = || serde_json::json!({});
    for (status, name) in [
        (JobState::Pending, "pending"),
        (JobState::Running, "running"),
        (JobState::Deferred, "deferred"),
    ] {
        assert_eq!(
            result(status, None, none()).unwrap_err().to_string(),
            format!(
                "tracker backfill job j {name}; wait until `cv jobs show j` reports it done, then do a dry run, not a second --apply"
            )
        );
    }
    assert_eq!(
        result(JobState::Failed, Some("backfill: no"), none())
            .unwrap_err()
            .to_string(),
        "tracker backfill job j failed: backfill: no"
    );
    assert_eq!(
        result(JobState::Cancelled, None, none())
            .unwrap_err()
            .to_string(),
        "tracker backfill job j cancelled"
    );
    assert_eq!(
        result(
            JobState::Done,
            None,
            serde_json::json!({"apply": true, "failed": 2, "written": 1})
        )
        .unwrap(),
        "apply=true\nfailed=2\nwritten=1\n"
    );
}
