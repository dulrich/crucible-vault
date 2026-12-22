//! `cv state snapshot <dest-dir>` (plan multi-host-hub WP-5): a transactionally consistent copy of
//! `state.db` at `<dest-dir>/state.db`, for the hub's off-site backup. Daemon-free; the daemon may
//! be running. The copy goes to a temp file and is renamed into place, so a failed run leaves the
//! previous snapshot as it was.

use std::fs::{self, File, TryLockError};
use std::io::ErrorKind;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use cv_state::StateReader;

use crate::config::Config;

/// Usage line(s) for `cv --help`.
pub const USAGE: &str = "  cv state snapshot <dest-dir>     write a consistent copy of state.db to <dest-dir>/state.db\n";

const SNAPSHOT: &str = "state.db";
const PARTIAL: &str = ".state.db.partial";
const PARTIAL_JOURNAL: &str = ".state.db.partial-journal";

/// `cv state …`; returns the exit code.
pub fn run(args: &[String]) -> i32 {
    if args.len() != 2 || args[0] != "snapshot" {
        eprint!("usage:\n{USAGE}");
        return 2;
    }
    let r = Config::from_env().and_then(|c| snapshot(&c.state_db, Path::new(&args[1])));
    match r {
        Ok(path) => {
            println!("snapshot={}", path.display());
            0
        }
        Err(e) => {
            eprintln!("cv: {e:#}");
            1
        }
    }
}

/// Snapshots the state database at `state_db` into `dest_dir` (created when missing) and returns
/// the snapshot's path.
pub fn snapshot(state_db: &Path, dest_dir: &Path) -> Result<PathBuf> {
    // The source first: an unreadable one must not create anything.
    let reader =
        StateReader::open(state_db).with_context(|| format!("opening {}", state_db.display()))?;
    fs::create_dir_all(dest_dir).with_context(|| format!("creating {}", dest_dir.display()))?;
    let dir =
        fs::canonicalize(dest_dir).with_context(|| format!("resolving {}", dest_dir.display()))?;
    refuse_live(state_db, &dir)?;

    // Held until this function returns; the handle also syncs the directory.
    let lock = File::open(&dir).with_context(|| format!("opening {}", dir.display()))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            bail!("another snapshot is running in {}", dir.display())
        }
        Err(TryLockError::Error(e)) => {
            return Err(e).with_context(|| format!("locking {}", dir.display()));
        }
    }

    let partial = dir.join(PARTIAL);
    let written = write_and_rename(&reader, &dir, &partial);
    if written.is_err() {
        // Best effort: the failure being reported is the one that matters.
        let _ = fs::remove_file(&partial);
        let _ = fs::remove_file(dir.join(PARTIAL_JOURNAL));
    }
    written?;
    lock.sync_all()
        .with_context(|| format!("syncing {}", dir.display()))?;
    Ok(dest_dir.join(SNAPSHOT))
}

/// Refuses a destination that is where the live database is (`dir` is canonical).
fn refuse_live(state_db: &Path, dir: &Path) -> Result<()> {
    let parent = match state_db.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let named =
        fs::canonicalize(parent).with_context(|| format!("resolving {}", parent.display()))?;
    let real =
        fs::canonicalize(state_db).with_context(|| format!("resolving {}", state_db.display()))?;
    if dir == named || real.parent() == Some(dir) {
        bail!(
            "refusing to snapshot into the state database's own directory {}",
            dir.display()
        );
    }
    let live = fs::metadata(&real).with_context(|| format!("reading {}", real.display()))?;
    let target = dir.join(SNAPSHOT);
    match fs::metadata(&target) {
        Ok(m) if m.dev() == live.dev() && m.ino() == live.ino() => {
            bail!("refusing: {} is the live state database", target.display())
        }
        Ok(_) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("reading {}", target.display())),
    }
}

fn write_and_rename(reader: &StateReader, dir: &Path, partial: &Path) -> Result<()> {
    for leftover in [partial, &dir.join(PARTIAL_JOURNAL)] {
        match fs::remove_file(leftover) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                return Err(e).with_context(|| format!("removing {}", leftover.display()));
            }
        }
    }
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(partial)
        .with_context(|| format!("creating {}", partial.display()))?;
    // Exactly 0600, whatever the umask took away.
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .with_context(|| format!("setting the mode of {}", partial.display()))?;
    let target = partial
        .to_str()
        .ok_or_else(|| anyhow!("destination path is not UTF-8: {}", partial.display()))?;
    reader
        .vacuum_into(target)
        .with_context(|| format!("copying the state database to {}", partial.display()))?;
    file.sync_all()
        .with_context(|| format!("syncing {}", partial.display()))?;
    let dest = dir.join(SNAPSHOT);
    fs::rename(partial, &dest).with_context(|| format!("renaming to {}", dest.display()))
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::{Path, PathBuf};

    use cv_state::{QueueConfig, ServiceFailureKind, StateDb, StateReader};

    use super::{PARTIAL, run, snapshot};

    fn live(dir: &Path) -> (PathBuf, StateDb) {
        let state = dir.join("state");
        fs::create_dir_all(&state).unwrap();
        let p = state.join("state.db");
        let db = StateDb::open(&p, 1, QueueConfig::default()).unwrap();
        (p, db)
    }

    fn fail(db: &mut StateDb, service: &str) {
        db.report_service_failure(service, ServiceFailureKind::Timeout, "t", None, 0)
            .unwrap();
    }

    fn services(p: &Path) -> usize {
        StateReader::open(p)
            .unwrap()
            .service_health()
            .unwrap()
            .len()
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    fn message(r: anyhow::Result<PathBuf>) -> String {
        format!("{:#}", r.unwrap_err())
    }

    #[test]
    fn creates_the_directory_and_replaces_the_previous_snapshot() {
        let t = tempfile::tempdir().unwrap();
        let (p, mut db) = live(t.path());
        fail(&mut db, "a");
        let dest = t.path().join("new/snap");
        let out = snapshot(&p, &dest).unwrap();
        assert_eq!(out, dest.join("state.db"));
        assert_eq!(services(&out), 1);
        assert_eq!(
            fs::metadata(&out).unwrap().permissions().mode() & 0o777,
            0o600
        );
        fail(&mut db, "b");
        fs::write(dest.join(PARTIAL), "leftover of a killed run").unwrap();
        snapshot(&p, &dest).unwrap();
        assert_eq!(services(&out), 2);
        assert_eq!(names(&dest), ["state.db"]);
        // A subdirectory of the state dir is allowed.
        snapshot(&p, &p.parent().unwrap().join("snapshot")).unwrap();
    }

    #[test]
    fn a_failure_keeps_the_old_snapshot_and_leaves_no_temp_file() {
        let t = tempfile::tempdir().unwrap();
        let (p, mut db) = live(t.path());
        fail(&mut db, "a");
        drop(db);
        let dest = t.path().join("snap");
        let out = snapshot(&p, &dest).unwrap();
        let old = fs::read(&out).unwrap();

        let e = message(snapshot(&t.path().join("none.db"), &dest));
        assert!(e.contains("opening"), "{e}");
        assert_eq!(fs::read(&out).unwrap(), old);

        // A source whose later pages are garbage opens, then fails while being copied.
        let mut bytes = fs::read(&p).unwrap();
        let page = usize::from(u16::from_be_bytes([bytes[16], bytes[17]]));
        let pages = bytes.len() / page;
        bytes[(pages - pages / 2) * page..].fill(0xff);
        fs::write(&p, bytes).unwrap();
        let e = message(snapshot(&p, &dest));
        assert!(e.contains("copying the state database"), "{e}");
        assert_eq!(fs::read(&out).unwrap(), old);
        assert_eq!(names(&dest), ["state.db"]);
    }

    #[test]
    fn a_failed_rename_removes_the_temp_file() {
        let t = tempfile::tempdir().unwrap();
        let (p, _db) = live(t.path());
        let dest = t.path().join("snap");
        fs::create_dir_all(dest.join("state.db/occupied")).unwrap();
        let e = message(snapshot(&p, &dest));
        assert!(e.contains("renaming"), "{e}");
        assert_eq!(names(&dest), ["state.db"]);
    }

    #[test]
    fn refuses_the_live_directory_and_a_held_lock() {
        let t = tempfile::tempdir().unwrap();
        let (p, _db) = live(t.path());
        let state = p.parent().unwrap().to_path_buf();
        let before = names(&state);

        let e = message(snapshot(&p, &state));
        assert!(e.contains("own directory"), "{e}");
        let link = t.path().join("link");
        symlink(&state, &link).unwrap();
        let e = message(snapshot(&p, &link));
        assert!(e.contains("own directory"), "{e}");
        assert_eq!(names(&state), before);

        // state.db reached through a symlink: both its directory and the file's are refused.
        let via = t.path().join("via");
        fs::create_dir(&via).unwrap();
        symlink(&p, via.join("state.db")).unwrap();
        for dest in [&via, &state] {
            let e = message(snapshot(&via.join("state.db"), dest));
            assert!(e.contains("own directory"), "{e}");
        }

        let hard = t.path().join("hard");
        fs::create_dir(&hard).unwrap();
        fs::hard_link(&p, hard.join("state.db")).unwrap();
        let e = message(snapshot(&p, &hard));
        assert!(e.contains("is the live state database"), "{e}");
        assert_eq!(names(&hard), ["state.db"]);

        let dest = t.path().join("busy");
        fs::create_dir(&dest).unwrap();
        let held = File::open(&dest).unwrap();
        held.try_lock().unwrap();
        let e = message(snapshot(&p, &dest));
        assert!(e.contains("another snapshot is running"), "{e}");
        assert!(names(&dest).is_empty());
        drop(held);
        snapshot(&p, &dest).unwrap();
    }

    #[test]
    fn usage_errors() {
        let v = |a: &[&str]| a.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        for args in [
            v(&[]),
            v(&["snapshot"]),
            v(&["snapshot", "a", "b"]),
            v(&["restore", "a"]),
        ] {
            assert_eq!(run(&args), 2, "{args:?}");
        }
    }
}
