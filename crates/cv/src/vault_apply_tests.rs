//! Applies on scratch repositories with synthetic notes, a real writer and a real `state.db`. A
//! killed process is a run that returns at a [`Step`] without any clean-up.

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use cv_state::{QueueConfig, StageOutcomeRow, StateDb};
use cv_vault::VaultFs;

use super::*;

thread_local! {
    static STOP: Cell<Option<Step>> = const { Cell::new(None) };
    static KILLED: Cell<bool> = const { Cell::new(false) };
    static TIMES: RefCell<Vec<(Step, Instant)>> = const { RefCell::new(Vec::new()) };
}

pub(super) fn reached(step: Step) -> Result<()> {
    TIMES.with_borrow_mut(|t| t.push((step, Instant::now())));
    if STOP.get() != Some(step) {
        return Ok(());
    }
    STOP.set(None);
    KILLED.set(true);
    Err(fatal("killed"))
}

pub(super) fn killed() -> bool {
    KILLED.get()
}

/// Every step at which a visible change may have been made.
const LATE: [Step; 5] = [
    Step::MovedFile,
    Step::WroteFile,
    Step::IndexBuilt,
    Step::RefMoved,
    Step::IndexPlaced,
];

struct Env {
    dir: tempfile::TempDir,
    state: Arc<Mutex<StateDb>>,
}

/// A body long enough for git to see a small edit as the same file.
fn long(first: &str) -> String {
    let rest: String = (0..20).map(|i| format!("{first} line {i}\n")).collect();
    format!("{first}\n\n{rest}")
}

impl Env {
    /// Commits `files` on `master`; a text `-> x` is a link to `x`.
    fn new(files: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("home")).unwrap();
        std::fs::create_dir_all(dir.path().join("repo/vault")).unwrap();
        let state = StateDb::open(&dir.path().join("state.db"), 1, QueueConfig::default());
        let env = Self {
            state: Arc::new(Mutex::new(state.unwrap())),
            dir,
        };
        env.git(&["init", "-q", "-b", "master"]);
        env.git(&["config", "user.name", "Test"]);
        env.git(&["config", "user.email", "test@example.invalid"]);
        env.write("vault/seed.md", "seed\n");
        for (p, t) in files {
            env.write(p, t);
        }
        env.commit();
        env
    }

    fn path(&self, p: impl AsRef<OsStr>) -> PathBuf {
        self.dir.path().join("repo").join(Path::new(p.as_ref()))
    }

    fn try_git(&self, args: &[&str]) -> Output {
        Command::new("git")
            .arg("-C")
            .arg(self.path(""))
            .args(args)
            .env("HOME", self.dir.path().join("home"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap()
    }

    fn git(&self, args: &[&str]) -> String {
        let out = self.try_git(args);
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim_end().to_owned()
    }

    fn write(&self, p: impl AsRef<OsStr>, text: &str) {
        let p = self.path(p);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        if let Some(target) = text.strip_prefix("-> ") {
            let _ = std::fs::remove_file(&p);
            symlink(target, p).unwrap();
        } else {
            std::fs::write(p, text).unwrap();
        }
    }

    fn read(&self, p: &str) -> String {
        std::fs::read_to_string(self.path(p)).unwrap()
    }

    fn remove(&self, p: &str) {
        std::fs::remove_file(self.path(p)).unwrap();
    }

    fn rename(&self, a: &str, b: &str) {
        std::fs::create_dir_all(self.path(b).parent().unwrap()).unwrap();
        std::fs::rename(self.path(a), self.path(b)).unwrap();
    }

    fn commit(&self) -> String {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "--allow-empty", "-m", "c"]);
        self.head()
    }

    fn head(&self) -> String {
        self.git(&["rev-parse", "HEAD"])
    }

    /// A commit on top of `HEAD` that is not checked out.
    fn next(&self, edit: impl FnOnce(&Self)) -> String {
        self.git(&["checkout", "-q", "--detach"]);
        edit(self);
        let id = self.commit();
        self.git(&["checkout", "-q", "master"]);
        id
    }

    fn writer(&self) -> VaultWriter {
        let fs = VaultFs::live(&self.path("vault")).unwrap();
        let index = self.dir.path().join("index.db");
        VaultWriter::open(fs, &index, crate::note_id::sink(&self.state)).unwrap()
    }

    /// A writer whose notes all have an id with a stage outcome.
    fn bound_writer(&self) -> VaultWriter {
        let mut w = self.writer();
        for path in self.indexed(&w) {
            let id = w.bind_note(&path).unwrap();
            self.outcome(id, &path);
        }
        w
    }

    fn outcome(&self, note_id: NoteId, reason: &str) {
        let row = StageOutcomeRow {
            note_id,
            stage: cv_protocol::Stage::ALL[0],
            outcome: cv_protocol::OutcomeKind::Skipped,
            reason: reason.into(),
            attempts: 0,
            fingerprint: String::new(),
            first_ms: 1,
            updated_ms: 1,
        };
        self.state
            .lock()
            .unwrap()
            .upsert_stage_outcome(&row)
            .unwrap();
    }

    fn indexed(&self, w: &VaultWriter) -> BTreeSet<String> {
        let rows = w.index().query().file_paths().unwrap();
        rows.into_iter().map(|(_, p)| p).collect()
    }

    fn prepare(&self, commit: &str) -> Result<Preparation> {
        let time = DateTime::parse_from_rfc3339("2026-01-02T03:04:05+01:00").unwrap();
        prepare(&self.path("vault"), commit, "lap", time)
    }

    fn try_apply(&self, w: &mut VaultWriter, commit: &str) -> Result<Applied> {
        match self.prepare(commit)? {
            Preparation::Ready(p) => apply(w, *p, |_| 0),
            Preparation::AlreadyAt => panic!("already at the commit"),
        }
    }

    fn apply(&self, commit: &str) -> Applied {
        self.try_apply(&mut self.bound_writer(), commit).unwrap()
    }

    /// Runs an apply that is killed at `step`.
    fn kill(&self, w: &mut VaultWriter, commit: &str, step: Step) {
        STOP.set(Some(step));
        let e = self.try_apply(w, commit).unwrap_err();
        assert_eq!(e, fatal("killed"), "{step:?}");
        KILLED.set(false);
        assert!(self.path(".git").join(MARKER).exists());
    }

    fn recover(&self) -> Option<Applied> {
        recover(&mut self.writer(), Duration::ZERO).unwrap()
    }

    /// The work tree: `path → text`, `-> target` for a link, `*` before an executable.
    fn files(&self) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        for rel in disk::files_under(&self.path(""), Path::new("")).unwrap() {
            if rel.starts_with(".git") {
                continue;
            }
            let full = self.path(&rel);
            let md = full.symlink_metadata().unwrap();
            let text = if md.is_symlink() {
                format!("-> {}", std::fs::read_link(&full).unwrap().display())
            } else {
                let mark = if md.permissions().mode() & 0o100 != 0 {
                    "*"
                } else {
                    ""
                };
                let bytes = std::fs::read(&full).unwrap();
                format!("{mark}{}", String::from_utf8_lossy(&bytes))
            };
            out.insert(format!("{:?}", rel.as_os_str()), text);
        }
        out
    }

    /// Live ids as `path → the path the note had when its stage outcome was recorded`.
    fn ids(&self) -> BTreeMap<String, String> {
        let db = self.state.lock().unwrap();
        db.note_id_live_paths()
            .unwrap()
            .into_iter()
            .map(|p| {
                let id = db.note_id_at(&p).unwrap().unwrap();
                let rows = db.stage_outcomes(id).unwrap();
                let from = rows.first().map_or("new".to_owned(), |r| r.reason.clone());
                (p, from)
            })
            .collect()
    }

    /// Everything an interrupted and an uninterrupted run have to agree on.
    fn all(&self) -> [String; 6] {
        let w = self.writer();
        let left: Vec<_> = std::fs::read_dir(self.path(".git"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n == "index.lock" || (n.starts_with(MARKER) && n != TURN))
            .collect();
        [
            format!("{:#?}", self.files()),
            format!("{:#?}", self.ids()),
            format!("{:#?}", self.indexed(&w)),
            self.git(&["ls-files", "-s"]),
            self.git(&["status", "--porcelain", "-uall"]),
            format!("{:?} {left:?}", self.git(&["symbolic-ref", "HEAD"])),
        ]
    }
}

fn odd_name() -> &'static OsStr {
    OsStr::from_bytes(b"vault/odd \xff\n.md")
}

/// One of everything.
fn scenario() -> (Env, String) {
    let long_texts: Vec<String> = ["plain", "edited", "folder"].map(long).into();
    let env = Env::new(&[
        ("vault/edit.md", "old\n"),
        ("vault/gone/only.md", "x\n"),
        ("vault/plain.md", &long_texts[0]),
        ("vault/edited.md", &long_texts[1]),
        ("vault/deep.md", &long_texts[2]),
        ("vault/links.md", "[[plain]] [[edited]]\n"),
        ("vault/to-folder.md", "file\n"),
        ("vault/to-file.md/in.md", "inside\n"),
        ("vault/run.sh", "run\n"),
        ("vault/.gitignore", "*.tmp\n"),
        ("vault/retarget.md", "-> seed.md"),
        ("vault/unlink.md", "-> seed.md"),
        ("vault/moving.md", "-> nowhere/at/all.md"),
        ("other/tool.txt", "one\n"),
    ]);
    env.write(odd_name(), "odd\n");
    env.commit();
    let target = env.next(|e| {
        e.write("vault/edit.md", "new\n");
        e.remove("vault/gone/only.md");
        e.write("vault/fresh/new.md", "fresh\n");
        e.write("vault/image.png", "png\0bytes");
        e.rename("vault/plain.md", "vault/plain moved.md");
        e.rename("vault/edited.md", "vault/edited moved.md");
        e.write("vault/edited moved.md", &(long("edited") + "more\n"));
        e.rename("vault/deep.md", "vault/a/b/deep.md");
        e.remove("vault/to-folder.md");
        e.write("vault/to-folder.md/in.md", "now inside\n");
        std::fs::remove_dir_all(e.path("vault/to-file.md")).unwrap();
        e.write("vault/to-file.md", "now a file\n");
        let exec = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(e.path("vault/run.sh"), exec).unwrap();
        e.write("vault/.gitignore", "*.tmp\n*.bak\n");
        e.write("vault/retarget.md", "-> links.md");
        e.remove("vault/unlink.md");
        e.write("vault/dangling.md", "-> not there.md");
        e.rename("vault/moving.md", "vault/moved link.md");
        e.write("other/tool.txt", "two\n");
        e.write(odd_name(), "odder\n");
    });
    (env, target)
}

fn event(path: &str, kind: EventKind) -> VaultEvent {
    VaultEvent::new(path, kind, Origin::External)
}

fn renamed(from: &str, to: &str) -> VaultEvent {
    event(to, EventKind::Renamed { from: from.into() })
}

fn deleted(path: &str) -> VaultEvent {
    event(path, EventKind::Deleted { replaced_by: None })
}

#[test]
fn an_apply_brings_files_ids_index_and_head_to_the_commit() {
    let (env, target) = scenario();
    let mut w = env.bound_writer();
    let done = env.try_apply(&mut w, &target).unwrap();
    assert_eq!(env.head(), target);
    assert_eq!(done.commit, target);
    assert_eq!((done.moves, done.copies), (4, 0));
    let (created, modified) = (EventKind::Created, EventKind::Modified);
    assert_eq!(
        done.events,
        [
            renamed("deep.md", "a/b/deep.md"),
            renamed("edited.md", "edited moved.md"),
            event("edited moved.md", modified.clone()),
            renamed("moving.md", "moved link.md"),
            renamed("plain.md", "plain moved.md"),
            event("edit.md", modified),
            event("fresh/new.md", created.clone()),
            deleted("gone/only.md"),
            event("image.png", created.clone()),
            event("to-file.md", created.clone()),
            deleted("to-file.md/in.md"),
            deleted("to-folder.md"),
            event("to-folder.md/in.md", created),
        ]
    );
    let named = |e: &&VaultEvent| e.id.is_none() && !matches!(e.path.as_str(), "moved link.md");
    assert_eq!(done.events.iter().find(named), None);
    let ids = env.ids();
    assert_eq!(ids["plain moved.md"], "plain.md");
    assert_eq!(ids["edited moved.md"], "edited.md");
    assert_eq!(ids["a/b/deep.md"], "deep.md");
    assert_eq!(ids["to-folder.md/in.md"], "new");
    assert!(!ids.contains_key("plain.md") && !ids.contains_key("to-folder.md"));
    // The index is right without a walk: the same writer, then a fresh one.
    assert_eq!(env.indexed(&w), env.indexed(&env.writer()));
    // Links to moved notes are the commit's business.
    assert_eq!(env.read("vault/links.md"), "[[plain]] [[edited]]\n");
    assert!(!env.path("vault/gone").exists());
    let all = env.all();
    assert_eq!(all[4], "", "a clean status");
    assert_eq!(all[5], "\"refs/heads/master\" []");
    env.git(&["commit", "-q", "--allow-empty", "-m", "after"]);
}

#[test]
fn a_run_killed_after_its_first_change_is_finished_by_recover() {
    let (env, target) = scenario();
    let events = env.apply(&target).events;
    let want = env.all();
    for step in LATE {
        let (env, target) = scenario();
        env.kill(&mut env.bound_writer(), &target, step);
        let commit = env.try_git(&["commit", "-q", "--allow-empty", "-m", "x"]);
        assert!(!commit.status.success(), "{step:?}: git commits meanwhile");
        let done = env.recover().expect("an interrupted apply");
        assert_eq!(env.all(), want, "{step:?}");
        assert_eq!(done.events, events, "{step:?}");
        assert_eq!((env.head(), done.copies), (target, 0), "{step:?}");
        assert!(env.recover().is_none(), "{step:?}: nothing is left");
    }
}

#[test]
fn a_recovery_killed_itself_is_finished_by_the_next() {
    let (env, target) = scenario();
    let events = env.apply(&target).events;
    let want = env.all();
    for (first, second) in [
        (Step::MovedFile, Step::MovedFile),
        (Step::MovedFile, Step::WroteFile),
        (Step::WroteFile, Step::IndexBuilt),
        (Step::RefMoved, Step::RefMoved),
    ] {
        let (env, target) = scenario();
        env.kill(&mut env.bound_writer(), &target, first);
        STOP.set(Some(second));
        assert!(recover(&mut env.writer(), Duration::ZERO).is_err());
        KILLED.set(false);
        let done = env.recover().expect("an interrupted apply");
        assert_eq!(env.all(), want, "{first:?} {second:?}");
        assert_eq!(done.events, events, "{first:?} {second:?}");
    }
}

#[test]
fn a_run_killed_before_its_first_change_counts_as_none() {
    let (env, target) = scenario();
    let events = env.apply(&target).events;
    let want = env.all();
    for step in [Step::Marker, Step::Lock, Step::Checked] {
        let (env, target) = scenario();
        let mut w = env.bound_writer();
        let before = env.all();
        env.kill(&mut w, &target, step);
        assert!(env.recover().is_none(), "{step:?}");
        assert_eq!(env.all(), before, "{step:?}");
        let done = env.try_apply(&mut w, &target).unwrap();
        assert_eq!(env.all(), want, "{step:?}");
        assert_eq!(done.events, events, "{step:?}");
    }
    // Nothing locks git before the lock, so a commit can come between.
    let (env, target) = scenario();
    env.kill(&mut env.bound_writer(), &target, Step::Marker);
    env.write("vault/edit.md", "mine\n");
    let mine = env.commit();
    assert!(env.recover().is_none());
    assert_eq!(
        (env.head(), env.read("vault/edit.md")),
        (mine, "mine\n".into())
    );
}

#[test]
fn edits_made_while_interrupted_become_conflict_copies() {
    let (env, target) = scenario();
    env.kill(&mut env.bound_writer(), &target, Step::MovedFile);
    // Still at the old path, at the new path, and removed by the commit.
    env.write("vault/edit.md", "mine\n");
    env.write("vault/a/b/deep.md", "mine, moved\n");
    env.write("vault/gone/only.md", "mine, removed\n");
    env.write("vault/to-folder.md", "mine, a file\n");
    env.write("vault/to-file.md/extra.md", "mine, extra\n");
    env.write("other/tool.txt", "mine, outside\n");
    // Killed again right after the first copy was made and its file replaced.
    STOP.set(Some(Step::WroteFile));
    assert!(recover(&mut env.writer(), Duration::ZERO).is_err());
    KILLED.set(false);
    let done = env.recover().unwrap();
    let mark = " (conflict lap 2026-01-02 0304)";
    for (path, of, text) in [
        ("edit", "edit", "mine\n"),
        ("a/b/deep", "deep", "mine, moved\n"),
        ("gone/only", "only", "mine, removed\n"),
        ("to-folder", "to-folder", "mine, a file\n"),
        ("extra", "extra", "mine, extra\n"),
    ] {
        let copy = env.read(&format!("vault/{path}{mark}.md"));
        assert!(copy.ends_with(text), "{path}: {copy}");
        assert!(
            copy.contains("conflict-of") && copy.contains(of),
            "{path}: {copy}"
        );
        let ev = event(&format!("{path}{mark}.md"), EventKind::Created);
        assert!(done.events.contains(&ev), "{path}");
    }
    assert_eq!(
        env.read(&format!("other/tool{mark}.txt")),
        "mine, outside\n"
    );
    assert_eq!(done.copies, 6);
    // The commit's version stands, and only the copies are left to commit.
    let status = env.git(&["status", "--porcelain", "-uall"]);
    assert_eq!(status.lines().count(), 6, "{status}");
    assert!(status.lines().all(|l| l.starts_with("??")), "{status}");
    assert_eq!(env.ids()["a/b/deep.md"], "deep.md");
}

#[test]
fn a_refused_apply_leaves_everything_as_it_was() {
    type Prepare = fn(&Env);
    let base = |e: &Env| e.git(&["rev-parse", "HEAD~1"]);
    let later = ApplyError::Later;
    let cases: [(&str, Prepare, ApplyError); 11] = [
        (
            "dirty",
            |e| e.write("vault/edit.md", "mine\n"),
            later(Later::Uncommitted(1)),
        ),
        (
            "dirty source of a move",
            |e| e.write("vault/plain.md", "mine\n"),
            later(Later::Uncommitted(1)),
        ),
        (
            "staged only",
            |e| {
                e.write("vault/edit.md", "mine\n");
                e.git(&["add", "vault/edit.md"]);
                e.write("vault/edit.md", "old\n");
            },
            later(Later::Uncommitted(1)),
        ),
        (
            "untracked in the way",
            |e| {
                e.write("vault/image.png", "mine");
                e.write("vault/to-file.md/mine.md", "mine");
            },
            later(Later::Uncommitted(2)),
        ),
        (
            "dirty outside the vault",
            |e| e.write("other/tool.txt", "mine\n"),
            later(Later::Uncommitted(1)),
        ),
        (
            "executable bit",
            |e| {
                let exec = std::fs::Permissions::from_mode(0o755);
                std::fs::set_permissions(e.path("vault/edit.md"), exec).unwrap();
            },
            later(Later::Uncommitted(1)),
        ),
        (
            "a link where a folder should be",
            |e| {
                std::fs::create_dir(e.path("elsewhere")).unwrap();
                e.write("vault/fresh", "-> ../elsewhere");
            },
            later(Later::Uncommitted(1)),
        ),
        (
            "foreign lock",
            |e| e.write(".git/index.lock", ""),
            later(Later::Busy),
        ),
        (
            "detached",
            |e| drop(e.git(&["checkout", "-q", "--detach"])),
            ApplyError::Refused(Refused::NotOnMaster),
        ),
        (
            "merge in progress",
            |e| {
                let head = e.head();
                e.write(".git/MERGE_HEAD", &format!("{head}\n"));
            },
            ApplyError::Refused(Refused::InProgress),
        ),
        (
            "unmerged",
            |e| {
                let oid = e.git(&["rev-parse", "HEAD:vault/seed.md"]);
                let line = format!("100644 {oid} 1\tvault/seed.md\n");
                Git::new(e.path(""))
                    .run(&["update-index", "--index-info"], line.as_bytes())
                    .unwrap();
            },
            ApplyError::Refused(Refused::Unmerged),
        ),
    ];
    for (name, change, want) in cases {
        let (env, target) = scenario();
        let mut w = env.bound_writer();
        change(&env);
        let state = |e: &Env| {
            let index = std::fs::read(e.path(".git/index")).unwrap();
            (e.files(), e.ids(), index, e.head())
        };
        let before = state(&env);
        assert_eq!(env.try_apply(&mut w, &target).unwrap_err(), want, "{name}");
        assert!(state(&env) == before, "{name}: something changed");
        assert!(!env.path(".git").join(MARKER).exists(), "{name}");
        let lock = env.path(".git/index.lock").exists();
        assert_eq!(lock, name == "foreign lock", "{name}");
        assert!(!env.path("elsewhere/new.md").exists(), "{name}");
    }

    let (env, target) = scenario();
    let mut w = env.bound_writer();
    let before = env.all();
    let Preparation::Ready(p) = env.prepare(&target).unwrap() else {
        panic!("there is something to apply");
    };
    assert_eq!(env.prepare(&target).unwrap_err(), later(Later::Busy));
    let held = |paths: &[String]| {
        assert!(paths.iter().all(|p| !p.contains(".gitignore")));
        paths.iter().filter(|p| *p == "edit.md").count()
    };
    assert_eq!(apply(&mut w, *p, held).unwrap_err(), later(Later::Held(1)));
    assert_eq!(env.all(), before);
    let old = base(&env);
    assert_eq!(env.prepare(&old).unwrap_err(), later(Later::NotDescendant));
    let head = env.head();
    assert!(matches!(env.prepare(&head), Ok(Preparation::AlreadyAt)));
    // A commit between the two halves.
    let Preparation::Ready(p) = env.prepare(&target).unwrap() else {
        panic!("there is something to apply");
    };
    env.commit();
    let (files, head) = (env.files(), env.head());
    assert_eq!(
        apply(&mut w, *p, |_| 0).unwrap_err(),
        later(Later::HeadMoved)
    );
    assert_eq!((env.files(), env.head()), (files, head));
    assert_eq!(env.all()[5], "\"refs/heads/master\" []");
}

#[test]
fn edits_on_other_paths_survive() {
    let env = Env::new(&[
        ("vault/a.md", "a\n"),
        ("vault/staged.md", "s\n"),
        ("vault/both.md", "b\n"),
        ("vault/edited.md", "e\n"),
    ]);
    let target = env.next(|e| e.write("vault/a.md", "a2\n"));
    env.write("vault/staged.md", "s2\n");
    env.write("vault/both.md", "b2\n");
    env.git(&["add", "-A"]);
    env.write("vault/both.md", "b3\n");
    env.write("vault/edited.md", "e2\n");
    env.write("vault/new.md", "n\n");
    let done = env.apply(&target);
    assert_eq!((done.files, done.moves), (1, 0));
    assert_eq!(
        env.git(&["status", "--porcelain"]),
        "MM vault/both.md\n M vault/edited.md\nM  vault/staged.md\n?? vault/new.md"
    );
    assert_eq!(env.git(&["show", ":vault/both.md"]), "b2");
    assert_eq!(env.read("vault/both.md"), "b3\n");
}

/// Both sides moved `a.md`: `l.md` here, `h.md` in the other commit.
fn moved_on_both_sides(here: &str, there: &str) -> (Env, String) {
    let env = Env::new(&[("vault/a.md", &long("a")), ("vault/links.md", "[[l]]\n")]);
    let other = env.next(|e| {
        e.rename("vault/a.md", "vault/h.md");
        e.write("vault/h.md", there);
    });
    env.rename("vault/a.md", "vault/l.md");
    env.write("vault/l.md", here);
    let head = env.commit();
    env.git(&["checkout", "-q", "--detach", &other]);
    let tree = env.git(&["rev-parse", "HEAD^{tree}"]);
    env.git(&["checkout", "-q", "master"]);
    let merge = env.git(&["commit-tree", &tree, "-p", &head, "-p", &other, "-m", "m"]);
    (env, merge)
}

#[test]
fn a_note_moved_on_both_sides_keeps_its_id() {
    let (env, merge) = moved_on_both_sides(&long("a"), &(long("a") + "there\n"));
    let done = env.apply(&merge);
    assert_eq!(
        done.events,
        [renamed("l.md", "h.md"), event("h.md", EventKind::Modified)]
    );
    assert_eq!((done.files, done.moves), (0, 1));
    assert_eq!(env.ids()["h.md"], "l.md");
    assert_eq!(env.read("vault/links.md"), "[[l]]\n");

    // Two notes with different origins are never one.
    let from = |url: &str| format!("---\nsource: {url}\n---\n{}", long("a"));
    let (env, merge) = moved_on_both_sides(
        &from("https://example.invalid/1"),
        &from("https://example.invalid/2"),
    );
    assert_eq!(env.apply(&merge).moves, 0);
    assert_eq!(env.ids()["h.md"], "new");
}

#[test]
fn a_stale_id_at_the_target_of_a_move_does_not_stay() {
    for step in [None, Some(Step::MovedFile), Some(Step::WroteFile)] {
        let env = Env::new(&[("vault/a.md", &long("a")), ("vault/x.md", "x\n")]);
        let target = env.next(|e| {
            e.rename("vault/a.md", "vault/b.md");
            e.write("vault/x.md", "x2\n");
        });
        let mut w = env.bound_writer();
        let stale = env.state.lock().unwrap().note_id_bind("b.md").unwrap();
        env.outcome(stale, "stale");
        match step {
            None => drop(env.try_apply(&mut w, &target).unwrap()),
            Some(step) => {
                env.kill(&mut w, &target, step);
                env.recover().unwrap();
            }
        }
        assert_eq!(env.ids()["b.md"], "a.md", "{step:?}");
    }
}

#[test]
fn links_are_changed_as_links() {
    let env = Env::new(&[
        ("vault/target.md", "target\n"),
        ("outside/dir/note.md", "outside\n"),
        ("vault/a/link.md", "-> ../target.md"),
        ("vault/folder", "-> ../outside/dir"),
        ("vault/becomes-file.md", "-> target.md"),
        ("vault/becomes-link.md", "text\n"),
    ]);
    let target = env.next(|e| {
        e.rename("vault/a/link.md", "vault/b/link.md");
        e.rename("vault/folder", "vault/folder moved");
        e.remove("vault/becomes-file.md");
        e.write("vault/becomes-file.md", "a file\n");
        e.remove("vault/becomes-link.md");
        e.write("vault/becomes-link.md", "-> target.md");
    });
    let mut w = env.bound_writer();
    let done = env.try_apply(&mut w, &target).unwrap();
    assert_eq!(
        done.events,
        [
            renamed("a/link.md", "b/link.md"),
            event("becomes-file.md", EventKind::Modified),
        ]
    );
    let files = env.files();
    assert_eq!(files["\"vault/target.md\""], "target\n");
    assert_eq!(files["\"outside/dir/note.md\""], "outside\n");
    assert_eq!(files["\"vault/b/link.md\""], "-> ../target.md");
    assert_eq!(files["\"vault/folder moved\""], "-> ../outside/dir");
    assert_eq!(files["\"vault/becomes-file.md\""], "a file\n");
    assert_eq!(files["\"vault/becomes-link.md\""], "-> target.md");
    assert_eq!(env.git(&["status", "--porcelain"]), "");
    assert_eq!(env.indexed(&w), env.indexed(&env.writer()));
}

#[test]
fn permission_bits_other_than_executable_stay() {
    let env = Env::new(&[("vault/a.md", "a\n"), ("vault/b.md", "b\n")]);
    let target = env.next(|e| {
        e.write("vault/a.md", "a2\n");
        let exec = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(e.path("vault/b.md"), exec).unwrap();
    });
    for f in ["vault/a.md", "vault/b.md"] {
        std::fs::set_permissions(env.path(f), std::fs::Permissions::from_mode(0o640)).unwrap();
    }
    env.apply(&target);
    let mode = |p| env.path(p).metadata().unwrap().permissions().mode() & 0o777;
    assert_eq!((mode("vault/a.md"), mode("vault/b.md")), (0o640, 0o750));
}

#[test]
fn recovery_minds_the_lock_and_the_marker() {
    let killed = || {
        let (env, target) = scenario();
        env.kill(&mut env.bound_writer(), &target, Step::WroteFile);
        (env, target)
    };
    let refused = |env: &Env| {
        let e = recover(&mut env.writer(), Duration::from_millis(150)).unwrap_err();
        assert!(matches!(e, ApplyError::Fatal(_)));
        assert!(env.path(".git").join(MARKER).exists());
        e.to_string()
    };

    // The lock deleted by hand proves nothing; one of another process stays.
    let (env, target) = killed();
    env.remove(".git/index.lock");
    assert_eq!(env.recover().unwrap().commit, target);
    let (env, target) = killed();
    env.remove(".git/index.lock");
    env.write(".git/index.lock", "");
    assert!(refused(&env).contains("index.lock"));
    let mut w = env.writer();
    let busy = env.try_apply(&mut w, &target).unwrap_err();
    assert_eq!(busy, ApplyError::Later(Later::Busy));
    assert!(env.path(".git/index.lock").exists());
    env.remove(".git/index.lock");
    assert_eq!(env.recover().unwrap().commit, target);

    // HEAD somewhere else.
    let (env, _) = killed();
    env.remove(".git/index.lock");
    env.commit();
    refused(&env);
    assert!(!env.path(".git/index.lock").exists(), "git is not blocked");

    let (env, _) = killed();
    std::fs::write(env.path(".git").join(MARKER), "{").unwrap();
    refused(&env);

    // Without its staging directory the apply may have changed anything.
    let (env, target) = killed();
    std::fs::remove_dir_all(env.path(".git").join(format!("{STAGING}0"))).unwrap();
    assert_eq!(env.recover().unwrap().commit, target);
    assert_eq!(env.git(&["status", "--porcelain"]), "");
}

#[test]
fn the_next_apply_finishes_an_interrupted_one_first() {
    let (env, target) = scenario();
    let events = env.apply(&target).events;
    let want = env.all();

    let (env, target) = scenario();
    let mut w = env.bound_writer();
    env.kill(&mut w, &target, Step::WroteFile);
    let done = env.try_apply(&mut w, &target).unwrap();
    assert_eq!(done.events, events);
    assert_eq!(env.all(), want);

    // Another commit has to wait for the next try.
    let (env, target) = scenario();
    let mut w = env.bound_writer();
    let other = env.next(|e| e.write("vault/other.md", "other\n"));
    env.kill(&mut w, &target, Step::WroteFile);
    let moved = env.try_apply(&mut w, &other).unwrap_err();
    assert_eq!(moved, ApplyError::Later(Later::HeadMoved));
    assert_eq!(env.all(), want);

    // With HEAD there already, only the rest is done.
    let (env, target) = scenario();
    let mut w = env.bound_writer();
    env.kill(&mut w, &target, Step::RefMoved);
    assert_eq!(env.try_apply(&mut w, &target).unwrap().events, events);
    assert_eq!(env.all(), want);
}

#[test]
fn recover_is_silent_without_a_repository() {
    let env = Env::new(&[]);
    assert!(env.recover().is_none());
    std::fs::remove_dir_all(env.path(".git")).unwrap();
    assert!(env.recover().is_none());
}

#[test]
fn paths_for_hash_object_are_quoted_when_git_would_misread_them() {
    let q = |p: &[u8]| String::from_utf8(quoted(p)).unwrap();
    assert_eq!(q(b"a b\\c.md"), "a b\\c.md");
    assert_eq!(q(b"\"a\\.md"), "\"\\\"a\\\\.md\"");
    assert_eq!(q(b"a\nb\r"), "\"a\\nb\\r\"");
}

/// Indicative: the time in the writer job for 1,000 changes among 18,000 files. Run it in a
/// release build with `--ignored --nocapture`.
#[test]
#[ignore = "a measurement"]
fn measure_a_large_apply() {
    let env = Env::new(&[]);
    // 2 to 10 KB in paragraphs, with a link in every fifth.
    let text = |i: usize| {
        let mut t = format!("---\ntitle: n{i}\n---\n");
        for p in 0..7 + i % 27 {
            let words = format!("word{} of note {i} ", p * i % 997).repeat(15);
            let link = if p % 5 == 0 { "[[n7]]" } else { "" };
            t += &format!("{words}{link}\n\n");
        }
        t
    };
    let path = |i: usize| format!("vault/d{}/n{i}.md", i % 200);
    for i in 0..18_000 {
        env.write(path(i), &text(i));
    }
    env.commit();
    let target = env.next(|e| {
        for i in 0..900 {
            e.write(path(i * 19), &(text(i * 19) + "edited\n"));
        }
        for i in 0..50 {
            e.rename(&path(i * 19 + 1), &format!("vault/moved/m{i}.md"));
            e.write(format!("vault/new/w{i}.md"), &text(20_000 + i));
        }
    });
    for bound in [true, false] {
        env.git(&["reset", "-q", "--hard", "HEAD"]);
        let mut w = if bound {
            env.bound_writer()
        } else {
            env.writer()
        };
        let start = Instant::now();
        let Preparation::Ready(p) = env.prepare(&target).unwrap() else {
            panic!("there is something to apply");
        };
        println!("ids bound before: {bound}; prepare {:?}", start.elapsed());
        TIMES.take();
        let start = Instant::now();
        let done = apply(&mut w, *p, |_| 0).unwrap();
        println!(
            "apply {:?}: {} files, {} moves",
            start.elapsed(),
            done.files,
            done.moves
        );
        let mut last = start;
        for (step, at) in TIMES.take() {
            if !matches!(step, Step::MovedFile | Step::WroteFile) {
                println!("  to {step:?}: {:?}", at - last);
                last = at;
            }
        }
        println!("  to the end: {:?}", start.elapsed() - (last - start));
        drop(w);
        env.git(&["reset", "-q", "--hard", "HEAD~1"]);
        std::fs::remove_file(env.dir.path().join("index.db")).ok();
        let mut db = env.state.lock().unwrap();
        for p in db.note_id_live_paths().unwrap() {
            db.note_id_retire(&p, None, 1).unwrap();
        }
    }
}

#[path = "vault_apply_daemon_tests.rs"]
mod daemon;
