//! Vault walk counts (review 2026-11-28 C4): start-up walks the vault once for the index and the
//! watcher's seed, and an external `.gitignore` edit walks it once for the index rebuild and the
//! watch refresh. Counted through `cv_index::walk_count` (per canonical root, so parallel tests
//! do not interfere).

mod common;

use std::time::{Duration, Instant};

use cv_vault::{Origin, VaultWriter, WatchConfig};

const DEB: Duration = Duration::from_millis(40);

fn spawn(
    vault: &std::path::Path,
    idx: &std::path::Path,
) -> (
    cv_vault::WriterHandle,
    std::sync::mpsc::Receiver<cv_vault::VaultEvent>,
) {
    spawn_with(vault, idx, DEB)
}

fn spawn_with(
    vault: &std::path::Path,
    idx: &std::path::Path,
    debounce: Duration,
) -> (
    cv_vault::WriterHandle,
    std::sync::mpsc::Receiver<cv_vault::VaultEvent>,
) {
    let w = VaultWriter::open(
        common::live_fs(vault),
        &idx.join("index.db"),
        Box::new(common::MemIds::default()),
    )
    .unwrap();
    let cfg = WatchConfig {
        debounce,
        echo_ttl: Duration::from_secs(2),
    };
    let (wh, rx, _j) = cv_vault::spawn_writer_with_watcher(w, cfg).unwrap();
    (wh, rx)
}

#[test]
fn start_up_walks_the_vault_once() {
    let (vault, idx) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(vault.path().join("a.md"), "# A\n").unwrap();
    let (wh, _rx) = spawn(vault.path(), idx.path());
    // A round trip: the writer thread is running, so the seed is done.
    wh.call(|_| ()).unwrap();
    assert_eq!(cv_index::walk_count(vault.path()), 1);
}

/// Several folders appearing in one burst are expanded from one discovery per flush, and every
/// file in them is reported. The debounce is per path, so the folders' hints (microseconds
/// apart) may fall due on either side of one wake-up: the first flush walks once, and every
/// folder still pending is due by the next tick (the first flush outlasts the creation spread),
/// so a burst flushes at most twice. Three walks for three folders is the per-folder regression.
#[test]
fn a_burst_of_new_folders_walks_the_vault_once() {
    let (vault, idx) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(vault.path().join("a.md"), "# A\n").unwrap();
    let (wh, rx) = spawn_with(vault.path(), idx.path(), Duration::from_millis(400));
    wh.call(|_| ()).unwrap();
    let before = cv_index::walk_count(vault.path());
    let mut want = std::collections::BTreeSet::new();
    let dirs = ["d1", "d2", "d3"];
    // Folders back to back, so their hints land closer together than one flush takes.
    for d in dirs {
        std::fs::create_dir(vault.path().join(d)).unwrap();
    }
    for d in dirs {
        for f in ["x.md", "y.md"] {
            std::fs::write(vault.path().join(d).join(f), f).unwrap();
            want.insert(format!("{d}/{f}"));
        }
    }
    let end = Instant::now() + Duration::from_secs(5);
    while !want.is_empty() {
        let left = end
            .checked_duration_since(Instant::now())
            .unwrap_or_else(|| panic!("not reported: {want:?}"));
        if let Ok(e) = rx.recv_timeout(left) {
            want.remove(&e.path);
        }
    }
    let walks = cv_index::walk_count(vault.path()) - before;
    assert!(
        (1..dirs.len()).contains(&walks),
        "{walks} walks for {} folders",
        dirs.len()
    );
}

#[test]
fn an_external_gitignore_edit_walks_the_vault_once() {
    let (vault, idx) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(vault.path().join("a.md"), "# A\n").unwrap();
    std::fs::write(vault.path().join("b.md"), "# B\n").unwrap();
    let (wh, rx) = spawn(vault.path(), idx.path());
    let g0 = wh.call(|w| w.index().generation().unwrap()).unwrap();
    let (gtx, grx) = std::sync::mpsc::channel();
    wh.call(move |w| {
        w.set_generation_sink(Box::new(move |n| {
            let _ = gtx.send(n);
        }))
    })
    .unwrap();
    let before = cv_index::walk_count(vault.path());
    std::fs::write(vault.path().join(".gitignore"), "b.md\n").unwrap();
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        let left = end
            .checked_duration_since(Instant::now())
            .expect("no .gitignore event");
        if rx.recv_timeout(left).is_ok_and(|e| e.path == ".gitignore") {
            break;
        }
    }
    // What the daemon's event bridge runs for the event.
    let g = wh
        .call(|w| w.ignore_rebuild(Origin::External))
        .unwrap()
        .unwrap();
    assert!(g > g0, "a new generation is committed ({g0} -> {g})");
    // The writer's one publisher announced it exactly once (the resync's rebuild, reused here).
    assert_eq!(grx.try_iter().collect::<Vec<_>>(), vec![g]);
    while rx.recv_timeout(DEB * 5).is_ok() {}
    let indexed = wh
        .call(|w| w.index().query().file("b.md").unwrap().is_some())
        .unwrap();
    assert!(!indexed, "b.md is ignored after the rebuild");
    assert_eq!(cv_index::walk_count(vault.path()) - before, 1);
}
