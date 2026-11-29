//! Plan clip filing order: filing runs first, enrichment follows the final path.

use super::*;

/// Plan round-16 WP-5's chain shape (as `config/examples/actions.toml`), with stand-in steps.
const FILING_FIRST: &str = r#"
[[action]]
id = "clip-images"
[[action.steps]]
type = "run_action"
action = "clip-auto-file"

[[action]]
id = "clip-auto-file"
needs = ["active_path"]
[[action.steps]]
type = "auto_file"

[[action]]
id = "file-as-kind"
needs = ["active_path"]
[[action.steps]]
type = "set_props"
[[action.steps]]
type = "run_action"
action = "clip-enrich"

[[action]]
id = "clip-enrich"
needs = ["active_path"]
resources = { note = true, keys = ["clip::enrich"] }
[[action.steps]]
type = "localize"
[[action.steps]]
type = "image_describe"
scope = "note"
[[action.steps]]
type = "intake_enrich"
"#;

/// Plan round-16 WP-5: filing settles before any localize/describe of the same clip; enrichment
/// runs on the final path in all three outcomes (moved, supersede target, left in place); and
/// enrichment jobs never overlap, so the 2-slot queue keeps a slot for filing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn clip_filing_runs_first_and_enrichment_follows_the_final_path_serialized() {
    let f = fixture();
    let log: Arc<Mutex<Vec<String>>> = Arc::default();
    let live = Arc::new(AtomicUsize::new(0));
    let max_live = Arc::new(AtomicUsize::new(0));
    let (l2, lv, ml) = (Arc::clone(&log), Arc::clone(&live), Arc::clone(&max_live));
    let clips = ["Clippings/a.md", "Clippings/b.md", "Clippings/c.md"];
    let w = vault_writer(&f, &clips);
    let w2 = w.clone();
    let exec = FnExec(Box::new(move |step, ctx| {
        let path = ctx.context.active_path.clone().unwrap_or_default();
        let name = path.rsplit('/').next().unwrap_or_default().to_owned();
        match (ctx.action.id.as_str(), step.kind) {
            (_, StepKind::RunAction) => crate::steps::execute(step, ctx),
            ("clip-auto-file", _) => {
                l2.lock().unwrap().push(format!("dedup {path}"));
                // a: kind match (filed by the child); b: left in place; c: replaced a target.
                let r = match name.as_str() {
                    "a.md" => ctx.children.spawn_child("file-as-kind", Map::new()),
                    "b.md" => ctx
                        .children
                        .spawn_child_at("clip-enrich", Map::new(), &path),
                    _ => ctx
                        .children
                        .spawn_child_at("clip-enrich", Map::new(), "Notes/target.md"),
                };
                r.map_err(StepError::failed)?;
                Ok(StepOutcome::default())
            }
            ("file-as-kind", _) => {
                let to = format!("Kind/{name}");
                l2.lock().unwrap().push(format!("filed {to}"));
                // The move goes through the writer; the runner follows the clip by id.
                move_on(&w2, &path, &to);
                let mut o = StepOutcome::default();
                o.vars.insert("moved_path".into(), serde_json::json!(to));
                Ok(o)
            }
            ("clip-enrich", kind) => {
                let now = lv.fetch_add(1, Ordering::SeqCst) + 1;
                ml.fetch_max(now, Ordering::SeqCst);
                l2.lock().unwrap().push(format!("{} {path}", kind.as_str()));
                std::thread::sleep(Duration::from_millis(40));
                lv.fetch_sub(1, Ordering::SeqCst);
                Ok(StepOutcome::default())
            }
            _ => Ok(StepOutcome::default()),
        }
    }));
    let r = runner_on(
        &f,
        Some(w),
        Arc::new(exec),
        Arc::new(SystemClock),
        2,
        0,
        FILING_FIRST,
    );
    let ids: Vec<String> = clips
        .iter()
        .map(|p| enqueue(&r, "clip-images", Some(p), Lane::Background))
        .collect();
    let (_stop_tx, stop) = watch::channel(false);
    let _h = r.spawn_claim_loop(stop);
    for id in &ids {
        assert_eq!(wait_terminal(&f, id).await, DbStatus::Done);
    }
    // Wait for the whole job tree (children settle after their parents).
    let deadline = Instant::now() + Duration::from_secs(10);
    while log
        .lock()
        .unwrap()
        .iter()
        .filter(|l| l.starts_with("intake_enrich"))
        .count()
        < 3
    {
        assert!(Instant::now() < deadline, "{:?}", log.lock().unwrap());
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let log = log.lock().unwrap().clone();
    let at = |s: &str| {
        log.iter()
            .position(|l| l == s)
            .unwrap_or_else(|| panic!("{s}: {log:?}"))
    };
    // (2) final paths, localize before describe; never the clip's pre-move or trashed path.
    for (dedup, last_filing, fin) in [
        ("Clippings/a.md", "filed Kind/a.md", "Kind/a.md"),
        ("Clippings/b.md", "dedup Clippings/b.md", "Clippings/b.md"),
        ("Clippings/c.md", "dedup Clippings/c.md", "Notes/target.md"),
    ] {
        // (1) filing (dedup, and the move when filed) precedes the clip's enrichment.
        assert!(at(&format!("dedup {dedup}")) <= at(last_filing));
        assert!(at(last_filing) < at(&format!("localize {fin}")), "{log:?}");
        assert!(at(&format!("localize {fin}")) < at(&format!("image_describe {fin}")));
        // Plan intake-auto-enrich WP-3: every filed clip reaches the enrich pass, last, on the
        // final path, from `clip-images` (the chain is already at MAX_CHAIN_DEPTH, so the pass
        // is a step of `clip-enrich`, not another action).
        assert!(
            at(&format!("image_describe {fin}")) < at(&format!("intake_enrich {fin}")),
            "{log:?}"
        );
    }
    assert!(
        !log.iter()
            .any(|l| l == "localize Clippings/a.md" || l == "localize Clippings/c.md")
    );
    // (3) one enrichment at a time.
    assert_eq!(max_live.load(Ordering::SeqCst), 1, "{log:?}");
}

/// WP-5b no-event-loop proof: `file-as-kind`'s daemon move arrives as `Renamed` (WP-5a:
/// `crates/cv-vault/src/watcher.rs` move-echo classification, bridge `file_changes`), so the
/// `["created"]` tag starter does not re-fire `clip-images` for the filed note, while a genuine
/// create still does.
#[test]
fn clip_images_tag_starter_ignores_the_daemon_move_that_files_the_clip() {
    use cv_protocol::{ChangeKind, Origin};
    let f = fixture();
    index_notes(
        &f,
        &[(
            "daily/day/2026-10-21/f.md",
            "---\ntags:\n  - clippings\n  - fanfic\n---\nbody\n",
        )],
    );
    let r = runner(
        &f,
        Arc::new(ProductionExecutor),
        Arc::new(SystemClock),
        1,
        EVENTED,
    );
    load_examples(&r);
    let p = "daily/day/2026-10-21/f.md";
    assert!(events::on_change(&r, p, ChangeKind::Renamed, Origin::Daemon).is_empty());
    assert!(events::on_change(&r, p, ChangeKind::Deleted, Origin::Daemon).is_empty());
    assert!(!events::on_change(&r, p, ChangeKind::Created, Origin::Daemon).is_empty());
}
