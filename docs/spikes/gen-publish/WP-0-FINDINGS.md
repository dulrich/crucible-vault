# WP-0 findings — an unpublished index generation (2026-12-06)

Spike for plan `index-generation-always-published`. Measured at `3fb74ced`, as a throwaway test appended to `crates/cv/tests/daemon.rs` in a scratch worktree (never committed).

Command: `cargo test -q -p cv --test daemon spike_skipped -- --nocapture`

Result: `SPIKE g0=1 g1=2 published=false` (test passed: it asserts nothing, it only reports).

Meaning: writing `.obsidian/.gitignore` (a skipped directory) makes the watcher's resync rebuild the index (generation 1 → 2 on disk) through `rebuild_ignored`, but no `IndexGeneration` notification reaches a subscriber within 5 s. Generation consumers (the daemon's view host, the editor's `Reader`) stay on generation 1.

Live evidence (aggregates only): on 2026-12-06 the daemon built generation 5 at 21:15:57 local with no restart; the view host kept reading `index-4.db`, which stopped updating then; 3 notes under `daily/day/` read `read: true` on disk and in generation 5, `false` in generation 4. A daemon restart cleared it.

Test body:

```rust
/// SPIKE (throwaway): a `.gitignore` in a skipped dir rebuilds the index but publishes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn spike_skipped_dir_gitignore_strands_generation() {
    let env = Env::new();
    std::fs::create_dir_all(env.vault().join(".obsidian")).unwrap();
    let d = start(&env).await;
    let mut sub = client(&env);
    sub.request(Request::Subscribe(SubscribeParams { topics: vec![Topic::IndexGeneration] })).unwrap();
    let base = PathBuf::from(&env.vars["CV_INDEX_DB"]);
    let g0 = cv_index::current_generation(&base).unwrap().unwrap();
    std::fs::write(env.vault().join(".obsidian/.gitignore"), "x\n").unwrap();
    let mut published = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Some(Notification::IndexGeneration { .. }) = sub.next_notification(Duration::from_millis(200)).unwrap() { published = true; }
    }
    let g1 = cv_index::current_generation(&base).unwrap().unwrap();
    eprintln!("SPIKE g0={g0} g1={g1} published={published}");
    drop(sub);
    d.shutdown().await.unwrap();
}
```
