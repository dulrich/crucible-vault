//! The pieces of a replica's mail delivery that need no daemon; the delivery itself is tested over
//! real daemons in `runner/tests_hub_mail.rs`.

use super::*;

const SETTLE: Duration = Duration::from_secs(60);

fn version(len: u64) -> Version {
    Version {
        dev: 1,
        ino: 2,
        len,
        mtime: (3, 4),
    }
}

#[test]
fn a_file_is_due_after_two_looks_a_pause_apart_that_agree() {
    let mut m = Memory::default();
    let p = Path::new("/m/a.eml");
    let start = Instant::now();
    let at = |n: u32| start + SETTLE * n;
    let soon = start + SETTLE / 2;
    assert!(!m.look(p, version(1), start, SETTLE), "first look");
    assert!(!m.look(p, version(1), soon, SETTLE), "a new link's pass");
    assert!(m.look(p, version(1), at(1), SETTLE));
    assert!(!m.look(p, version(2), at(2), SETTLE), "it grew");
    assert!(m.look(p, version(2), at(3), SETTLE));

    m.put_off(p, at(10));
    assert!(!m.look(p, version(2), at(9), SETTLE));
    assert!(m.look(p, version(2), at(10), SETTLE));
    m.put_off(p, at(30));
    assert!(!m.look(p, version(3), at(11), SETTLE));
    assert!(
        m.look(p, version(3), at(12), SETTLE),
        "another message is not put off"
    );

    m.stuck.insert((p.to_owned(), version(3)));
    assert!(!m.look(p, version(3), at(100), SETTLE), "its move failed");
    m.files.clear();
    assert!(!m.look(p, version(3), at(101), SETTLE));
    assert!(
        !m.look(p, version(3), at(102), SETTLE),
        "also when seen anew"
    );
}

#[test]
fn a_message_being_written_on_the_hub_is_seen_by_neither_the_scan_nor_the_watch() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let tmp = root.join(temp_name("0123.eml"));
    std::fs::write(&tmp, "From: a@b.example\n\nx\n").unwrap();
    assert!(scan(root).is_empty());
    assert!(!super::super::mail_watch::is_message(root, &tmp));
}

#[test]
fn only_the_version_that_was_seen_is_read_and_a_link_has_none() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("a.eml");
    std::fs::write(&p, "one").unwrap();
    let seen = Version::at(&p).unwrap();
    assert_eq!(
        read_version(&p, seen).unwrap().as_deref(),
        Some(&b"one"[..])
    );
    std::fs::write(&p, "three").unwrap();
    assert_eq!(read_version(&p, seen).unwrap(), None);
    let link = dir.path().join("b.eml");
    std::os::unix::fs::symlink(&p, &link).unwrap();
    assert_eq!(Version::at(&link), None);
    assert_eq!(Version::at(dir.path()), None);
}
