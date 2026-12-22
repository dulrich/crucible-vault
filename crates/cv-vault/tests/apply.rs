//! What the daemon's `cv vault apply` uses, in the order it does: entry operations, `applied_*`
//! and `send_events`, here beside a running watcher.

mod common;

use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use common::Fx;
use cv_vault::apply::{self as disk, Entry};
use cv_vault::{
    EventKind, Origin, VaultEvent, VaultWriter, WatchConfig, spawn_writer_with_watcher,
};

const DEB: Duration = Duration::from_millis(50);

/// Every event up to a quiet time several debounces long.
fn events(rx: &Receiver<VaultEvent>) -> Vec<VaultEvent> {
    let end = Instant::now() + Duration::from_secs(10);
    let mut out = Vec::new();
    while Instant::now() < end {
        match rx.recv_timeout(DEB * 10) {
            Ok(e) => out.push(e),
            Err(_) => break,
        }
    }
    out
}

fn event(path: &str, kind: EventKind) -> VaultEvent {
    VaultEvent::new(path, kind, Origin::External)
}

fn renamed(from: &str, to: &str) -> VaultEvent {
    event(to, EventKind::Renamed { from: from.into() })
}

/// One apply inside a writer job.
struct Job<'a> {
    w: &'a mut VaultWriter,
    top: PathBuf,
    staging: PathBuf,
}

impl Job<'_> {
    fn write(&mut self, path: &str, text: &str) {
        let rel = Path::new(path);
        let staged = self.staging.join("0");
        std::fs::write(&staged, text).unwrap();
        let was = disk::entry(&self.top, rel).unwrap();
        disk::install(&self.top, rel, &staged, &was, false).unwrap();
        self.take_in(path);
    }

    fn take_in(&mut self, path: &str) {
        let full = self.top.join(path);
        let md = full.symlink_metadata().unwrap();
        self.w
            .applied_file(path, &std::fs::read(full).unwrap(), &md);
        self.w.bind_note(path).unwrap();
    }

    fn rename(&mut self, from: &str, to: &str, link: bool) {
        disk::move_entry(&self.top, Path::new(from), Path::new(to)).unwrap();
        self.w.applied_move(from, to, link).unwrap();
        if !link {
            self.take_in(to);
        }
    }

    fn remove(&mut self, path: &str) {
        disk::remove(&self.top, Path::new(path)).unwrap();
        self.w.applied_removal(path);
        self.w.retire_live_id(path).unwrap();
    }
}

#[test]
fn applied_changes_are_reported_once_and_later_edits_still_are() {
    // The second lifetime is over long before the job ends.
    for echo_ttl in [Duration::from_secs(5), Duration::from_millis(1)] {
        let fx = Fx::new(&[
            ("edit.md", "old"),
            ("gone.md", "gone"),
            ("plain.md", "plain"),
            ("edited.md", "edited"),
            ("target.md", "target"),
        ]);
        symlink("target.md", fx.root().join("link.md")).unwrap();
        let cfg = WatchConfig {
            debounce: DEB,
            echo_ttl,
        };
        let (wh, rx, _j) = spawn_writer_with_watcher(fx.live(), cfg).unwrap();
        let want = vec![
            renamed("plain.md", "sub/plain.md"),
            renamed("edited.md", "edited moved.md"),
            event("edited moved.md", EventKind::Modified),
            renamed("link.md", "link moved.md"),
            event("gone.md", EventKind::Deleted { replaced_by: None }),
            event("edit.md", EventKind::Modified),
            event("new.md", EventKind::Created),
        ];
        let (top, staging) = (fx.root(), fx.idx.path().to_path_buf());
        let send = want.clone();
        wh.call(move |w| {
            let mut job = Job { w, top, staging };
            job.rename("plain.md", "sub/plain.md", false);
            job.rename("edited.md", "edited moved.md", false);
            job.write("edited moved.md", "edited again");
            job.rename("link.md", "link moved.md", true);
            job.remove("gone.md");
            job.write("edit.md", "new");
            job.write("new.md", "new");
            std::thread::sleep(DEB * 4);
            job.w.applied_all(true).unwrap();
            job.w.send_events(send);
        })
        .unwrap();
        assert_eq!(events(&rx), want, "echo lifetime {echo_ttl:?}");

        for path in ["edit.md", "sub/plain.md"] {
            std::fs::write(fx.root().join(path), "by hand").unwrap();
            assert_eq!(events(&rx), [event(path, EventKind::Modified)]);
        }
    }
}

#[test]
fn an_edit_right_after_an_apply_is_reported() {
    let fx = Fx::new(&[("edit.md", "old")]);
    let cfg = WatchConfig {
        debounce: DEB,
        echo_ttl: Duration::from_secs(5),
    };
    let (wh, rx, _j) = spawn_writer_with_watcher(fx.live(), cfg).unwrap();
    let (top, staging) = (fx.root(), fx.idx.path().to_path_buf());
    wh.call(move |w| {
        let file = top.join("edit.md");
        let mut job = Job { w, top, staging };
        job.write("edit.md", "new");
        job.w.applied_all(false).unwrap();
        // Before the watcher has looked at the apply's own events, but not in the same tick of the
        // file system's clock: a file of the same size and time counts as unchanged.
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(file, "own").unwrap();
    })
    .unwrap();
    assert_eq!(events(&rx), [event("edit.md", EventKind::Modified)]);
}

#[test]
fn an_applied_gitignore_is_noticed() {
    let fx = Fx::new(&[("a.md", "a"), ("draft.md", "d")]);
    let cfg = WatchConfig {
        debounce: DEB,
        echo_ttl: Duration::from_secs(5),
    };
    let (wh, rx, _j) = spawn_writer_with_watcher(fx.live(), cfg).unwrap();
    let top = fx.root();
    // No note rule covers the file, so the apply only puts it in place.
    wh.call(move |w| {
        disk::put_new(&top, Path::new(".gitignore"), b"draft.md\n").unwrap();
        w.applied_all(true).unwrap();
    })
    .unwrap();
    let got = events(&rx);
    let ignore: Vec<_> = got.iter().filter(|e| e.path == ".gitignore").collect();
    assert_eq!(ignore, [&event(".gitignore", EventKind::Created)]);
    let paths = wh
        .call(|w| w.index().query().file_paths().unwrap())
        .unwrap();
    let paths: Vec<_> = paths.into_iter().map(|(_, p)| p).collect();
    assert_eq!(paths, ["a.md"]);
}

#[test]
fn nothing_that_turned_up_meanwhile_is_overwritten() {
    let fx = Fx::new(&[("taken.md", "theirs"), ("from.md", "ours")]);
    let top = fx.root();
    let staged = fx.idx.path().join("0");
    std::fs::write(&staged, "ours").unwrap();
    let taken = Path::new("taken.md");
    let exists = std::io::ErrorKind::AlreadyExists;
    let e = disk::install(&top, taken, &staged, &Entry::Absent, false).unwrap_err();
    assert_eq!(e.kind(), exists);
    assert!(staged.exists(), "the staged file is still there");
    let e = disk::put_link(&top, taken, b"x", &Entry::Absent).unwrap_err();
    assert_eq!(e.kind(), exists);
    let e = disk::move_entry(&top, Path::new("from.md"), taken).unwrap_err();
    assert_eq!(e.kind(), exists);
    assert_eq!(
        (fx.read("taken.md"), fx.read("from.md")),
        ("theirs".into(), "ours".into())
    );
}

#[test]
fn a_link_above_a_path_blocks_it() {
    let fx = Fx::new(&[("real/a.md", "a")]);
    let top = fx.root();
    symlink("real", top.join("linked")).unwrap();
    let rel = Path::new("linked/a.md");
    assert_eq!(
        disk::entry(&top, rel).unwrap(),
        Entry::Blocked("linked".into())
    );
    let new = Path::new("linked/new.md");
    assert!(disk::put_new(&top, new, b"n").is_err());
    assert!(disk::move_entry(&top, Path::new("real/a.md"), new).is_err());
    assert_eq!(std::fs::read_dir(top.join("real")).unwrap().count(), 1);
}
