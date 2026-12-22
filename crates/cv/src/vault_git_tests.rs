//! Scratch repositories with synthetic notes: `hub` and `master` (local) branch off one commit.

use std::os::unix::fs::symlink;

use super::*;

struct Repo {
    dir: tempfile::TempDir,
}

const DAY: &str = "vault/daily/day/2026-01-02.md";
const COPY: &str = " (conflict lap 2026-01-02 0304)";

impl Repo {
    /// Commits `files` on `master` and points `hub` at the same commit.
    fn new(files: &[(&str, &str)]) -> Self {
        let r = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir_all(r.dir.path().join("home")).unwrap();
        std::fs::create_dir_all(r.path("vault")).unwrap();
        r.git(&["init", "-q", "-b", "master"]);
        r.git(&["config", "user.name", "Test"]);
        r.git(&["config", "user.email", "test@example.invalid"]);
        r.write("vault/seed.md", "seed\n");
        for (p, t) in files {
            r.write(p, t);
        }
        r.commit();
        r.git(&["branch", "hub"]);
        r
    }

    fn path(&self, p: &str) -> PathBuf {
        self.dir.path().join("repo").join(p)
    }

    fn git(&self, args: &[&str]) -> String {
        let mut cmd = Command::new("git");
        for var in GIT_ENV {
            cmd.env_remove(var);
        }
        let out = cmd
            .arg("-C")
            .arg(self.path(""))
            .args(args)
            .env("HOME", self.dir.path().join("home"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim_end().to_owned()
    }

    fn lib(&self) -> Git {
        let home = self.dir.path().join("home");
        Git::new(self.path(""))
            .with_env("HOME", home.to_string_lossy())
            .with_env("GIT_CONFIG_NOSYSTEM", "1")
    }

    fn write(&self, p: &str, text: impl AsRef<[u8]>) {
        let p = self.path(p);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    fn link(&self, p: &str, target: &str) {
        let p = self.path(p);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        let _ = std::fs::remove_file(&p);
        symlink(target, p).unwrap();
    }

    fn rename(&self, a: &str, b: &str) {
        std::fs::create_dir_all(self.path(b).parent().unwrap()).unwrap();
        std::fs::rename(self.path(a), self.path(b)).unwrap();
    }

    fn remove(&self, p: &str) {
        std::fs::remove_file(self.path(p)).unwrap();
    }

    fn commit(&self) -> String {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "--allow-empty", "-m", "c"]);
        self.git(&["rev-parse", "HEAD"])
    }

    /// One commit on the hub's branch.
    fn hub(&self, edit: impl FnOnce(&Self)) -> String {
        self.git(&["checkout", "-q", "hub"]);
        edit(self);
        let id = self.commit();
        self.git(&["checkout", "-q", "master"]);
        id
    }

    /// One commit on the local branch.
    fn local(&self, edit: impl FnOnce(&Self)) -> String {
        edit(self);
        self.commit()
    }

    fn try_merge(&self) -> Result<Merged> {
        merge(&self.lib(), "hub", &context("vault"))
    }

    fn merge(&self) -> Merged {
        self.try_merge().unwrap()
    }

    /// The files of a commit as `path → text` (`-> target` for a link), without the seed.
    fn files(&self, commit: &str) -> BTreeMap<String, String> {
        let git = self.lib();
        git.tree(commit)
            .unwrap()
            .into_iter()
            .map(|(p, e)| {
                let text = git.read_blobs(&[&e.oid]).unwrap().remove(0);
                let text = String::from_utf8_lossy(&text).into_owned();
                let link = if e.mode == TreeEntry::SYMLINK {
                    "-> "
                } else {
                    ""
                };
                (
                    String::from_utf8_lossy(&p).into_owned(),
                    format!("{link}{text}"),
                )
            })
            .filter(|(p, _)| p != "vault/seed.md")
            .collect()
    }

    fn moves(&self, from: &str, to: &str) -> Vec<(String, String)> {
        let text = |p: Vec<u8>| String::from_utf8(p).unwrap();
        self.lib()
            .moves(from, to)
            .unwrap()
            .into_iter()
            .map(|m| (text(m.from), text(m.to)))
            .collect()
    }
}

fn context(vault_dir: &str) -> MergeContext {
    MergeContext {
        vault_dir: vault_dir.into(),
        period_folders: vec!["daily/day".into(), "daily/week".into()],
        host: "lap".into(),
        time: DateTime::parse_from_rfc3339("2026-01-02T03:04:05+01:00").unwrap(),
    }
}

fn files(want: &[(&str, &str)]) -> BTreeMap<String, String> {
    want.iter()
        .map(|(p, t)| ((*p).to_owned(), (*t).to_owned()))
        .collect()
}

fn pairs(want: &[(&str, &str)]) -> Vec<(String, String)> {
    files(want).into_iter().collect()
}

/// A body long enough for git to see a small edit as the same file.
fn long(first: &str) -> String {
    let rest: String = (0..20).map(|i| format!("line {i}\n")).collect();
    format!("{first}\n\n{rest}")
}

#[test]
fn a_side_that_contains_the_other_is_the_result() {
    let r = Repo::new(&[]);
    let base = r.git(&["rev-parse", "HEAD"]);
    assert_eq!(r.merge().commit, base);
    let hub = r.hub(|r| r.write("vault/a.md", "a\n"));
    assert_eq!(r.merge().commit, hub);
    r.git(&["merge", "-q", "--ff-only", "hub"]);
    let head = r.local(|r| r.write("vault/b.md", "b\n"));
    let m = r.merge();
    assert_eq!((m.commit, m.files, m.copies), (head, 0, 0));
}

#[test]
fn no_or_several_merge_bases_are_fatal() {
    let r = Repo::new(&[]);
    r.git(&["checkout", "-q", "--orphan", "other"]);
    r.write("vault/other.md", "o\n");
    let other = r.commit();
    r.git(&["checkout", "-q", "master"]);
    let e = merge(&r.lib(), &other, &context("vault")).unwrap_err();
    assert_eq!(e, fatal("the two commits have no common ancestor"));
    assert_eq!(e.exit_code(), 1);

    let h = r.hub(|r| r.write("vault/a.md", "a\n"));
    let l = r.local(|r| r.write("vault/b.md", "b\n"));
    r.git(&["merge", "-q", "--no-edit", &h]);
    r.git(&["checkout", "-q", "hub"]);
    r.git(&["merge", "-q", "--no-edit", &l]);
    r.git(&["checkout", "-q", "master"]);
    let e = r.try_merge().unwrap_err();
    assert_eq!(e, fatal("the two commits have 2 merge bases"));
    assert!(matches!(
        merge(&r.lib(), "nowhere", &context("vault")),
        Err(VaultGitError::Fatal(_))
    ));
}

#[test]
fn the_merge_commit_is_complete_and_repeatable() {
    let r = Repo::new(&[("vault/a.md", "one\n\ntwo\n"), ("tools/x", "x\n")]);
    let hub = r.hub(|r| {
        r.write("vault/a.md", "ONE\n\ntwo\n");
        r.write("vault/h.md", "h\n");
        r.write("tools/x", "X\n");
    });
    let head = r.local(|r| {
        r.write("vault/a.md", "one\n\nTWO\n");
        r.write("vault/l.md", "l\n");
    });
    let m = r.merge();
    assert_eq!((m.files, m.copies), (3, 0));
    assert_eq!(
        r.files(&m.commit),
        files(&[
            ("tools/x", "X\n"),
            ("vault/a.md", "ONE\n\nTWO\n"),
            ("vault/h.md", "h\n"),
            ("vault/l.md", "l\n"),
        ])
    );
    assert_eq!(
        r.git(&["show", "-s", "--format=%P|%s|%aI", &m.commit]),
        format!(
            "{head} {hub}|vault: merge hub changes (3 files, 0 conflict copies)|2026-01-02T03:04:05+01:00"
        )
    );
    assert_eq!(r.merge(), m);
    r.git(&["fsck", "--strict"]);
}

#[test]
fn refs_index_and_work_tree_stay_as_they_are() {
    let r = Repo::new(&[("vault/a.md", "a\n"), ("vault/b.md", "b\n")]);
    r.hub(|r| r.write("vault/a.md", "hub\n"));
    r.local(|r| r.write("vault/a.md", "local\n"));
    r.write("vault/b.md", "staged\n");
    r.git(&["add", "vault/b.md"]);
    r.write("vault/b.md", "unstaged\n");
    r.write("vault/untracked.md", "u\n");
    let state = || {
        (
            std::fs::read(r.path(".git/index")).unwrap(),
            r.git(&["for-each-ref"]),
            std::fs::read(r.path(".git/HEAD")).unwrap(),
            r.git(&["--no-optional-locks", "status", "--porcelain=v2"]),
            std::fs::read(r.path("vault/a.md")).unwrap(),
            std::fs::read(r.path("vault/b.md")).unwrap(),
        )
    };
    let before = state();
    assert_eq!(r.merge().copies, 1);
    assert_eq!(state(), before);
}

#[test]
fn a_note_conflict_leaves_a_linked_copy() {
    let r = Repo::new(&[
        ("vault/n/a.md", "---\nt: 1\n---\nx\n"),
        ("vault/n/b.md", "---\nt: [\n---\nx\n"),
    ]);
    r.hub(|r| {
        r.write("vault/n/a.md", "---\nt: 1\n---\nhub\n");
        r.write("vault/n/b.md", "---\nt: [\n---\nhub\n");
    });
    r.local(|r| {
        r.write("vault/n/a.md", "---\nt: 1 # c\n---\r\nlocal");
        r.write("vault/n/b.md", "---\nt: [\n---\nlocal\n");
        // The first free name is taken.
        r.write(&format!("vault/n/a{COPY}.md"), "t\n");
    });
    let m = r.merge();
    assert_eq!((m.files, m.copies), (2, 2));
    assert_eq!(
        r.files(&m.commit),
        files(&[
            ("vault/n/a.md", "---\nt: 1\n---\nhub\n"),
            (&format!("vault/n/a{COPY}.md"), "t\n"),
            (
                "vault/n/a (conflict lap 2026-01-02 0304 2).md",
                "---\nt: 1 # c\nconflict-of: \"[[n/a]]\"\n---\r\nlocal"
            ),
            ("vault/n/b.md", "---\nt: [\n---\nhub\n"),
            (
                &format!("vault/n/b{COPY}.md"),
                "---\nconflict-of: \"[[n/b]]\"\n---\n---\nt: [\n---\nlocal\n"
            ),
        ])
    );
}

#[test]
fn a_clean_textual_merge_still_goes_through_the_note_merge() {
    // git would keep both `k` lines.
    let r = Repo::new(&[("vault/a.md", "---\na: 1\nb: 1\nc: 1\n---\n")]);
    r.hub(|r| r.write("vault/a.md", "---\nk: 1\na: 1\nb: 1\nc: 1\n---\n"));
    r.local(|r| r.write("vault/a.md", "---\na: 1\nb: 1\nc: 1\nk: 2\n---\n"));
    let m = r.merge();
    assert_eq!(m.copies, 1);
    assert_eq!(
        r.files(&m.commit)["vault/a.md"],
        "---\nk: 1\na: 1\nb: 1\nc: 1\n---\n"
    );
}

#[test]
fn period_notes_keep_both_sides_by_folder() {
    let deeper = "vault/daily/day/assets/x.md";
    let r = Repo::new(&[]);
    r.hub(|r| {
        r.write(DAY, "# Log\n- h\n\n# End\n");
        r.write(deeper, "h\n");
    });
    r.local(|r| {
        r.write(DAY, "# Log\n- l\n\n# End\n");
        r.write(deeper, "l\n");
    });
    let m = r.merge();
    let got = r.files(&m.commit);
    assert_eq!(got[DAY], "# Log\n- h\n- l\n\n# End\n");
    assert_eq!((got[deeper].as_str(), m.copies), ("h\n", 1));
}

#[test]
fn an_edit_wins_over_a_delete() {
    let r = Repo::new(&[
        ("vault/a.md", "a\n"),
        ("vault/b.md", "b\n"),
        ("vault/c.md", "c\n"),
        ("vault/d.md", "d\n"),
    ]);
    r.hub(|r| {
        r.remove("vault/a.md");
        r.write("vault/b.md", "B\n");
        r.remove("vault/c.md");
    });
    r.local(|r| {
        r.write("vault/a.md", "A\n");
        r.remove("vault/b.md");
        r.remove("vault/d.md");
    });
    let m = r.merge();
    assert_eq!(
        r.files(&m.commit),
        files(&[("vault/a.md", "A\n"), ("vault/b.md", "B\n")])
    );
}

#[test]
fn a_rename_carries_the_edit_of_the_other_side() {
    // One commit or two, and either side renaming.
    for (split, hub_renames) in [(false, true), (true, true), (false, false), (true, false)] {
        let r = Repo::new(&[("vault/a.md", &long("top"))]);
        let rename = |r: &Repo| r.rename("vault/a.md", "vault/sub/b.md");
        let own_edit = |r: &Repo| r.write("vault/sub/b.md", long("TOP"));
        let other = |r: &Repo| r.write("vault/a.md", long("top") + "end\n");
        let first = |r: &Repo| {
            rename(r);
            if !split {
                own_edit(r);
            }
        };
        if hub_renames {
            r.hub(first);
            if split {
                r.hub(own_edit);
            }
            r.local(other);
        } else {
            r.local(first);
            if split {
                r.local(own_edit);
            }
            r.hub(other);
        }
        let m = r.merge();
        assert_eq!(
            r.files(&m.commit),
            files(&[("vault/sub/b.md", &(long("TOP") + "end\n"))])
        );
        assert_eq!(m.copies, 0);
    }
}

#[test]
fn renamed_differently_ends_at_the_hub_path() {
    let r = Repo::new(&[("vault/a.md", &long("top")), ("vault/gone.md", &long("g"))]);
    r.hub(|r| {
        r.rename("vault/a.md", "vault/h.md");
        r.remove("vault/gone.md");
    });
    r.local(|r| {
        r.rename("vault/a.md", "vault/l.md");
        // Renamed here and deleted there: a rename is a change, so the note stays.
        r.rename("vault/gone.md", "vault/kept.md");
    });
    let m = r.merge();
    assert_eq!(
        r.files(&m.commit),
        files(&[("vault/h.md", &long("top")), ("vault/kept.md", &long("g"))])
    );
}

#[test]
fn a_rename_onto_a_new_file_merges_as_created_on_both() {
    for hub_renames in [true, false] {
        let r = Repo::new(&[("vault/a.md", &long("top"))]);
        let rename = |r: &Repo| r.rename("vault/a.md", "vault/x.md");
        let create = |r: &Repo| r.write("vault/x.md", "new\n");
        if hub_renames {
            r.hub(rename);
            r.local(create);
        } else {
            r.hub(create);
            r.local(rename);
        }
        let m = r.merge();
        let link = "---\nconflict-of: \"[[x]]\"\n---\n";
        let (stays, copied) = if hub_renames {
            (long("top"), "new\n".to_owned())
        } else {
            ("new\n".to_owned(), long("top"))
        };
        assert_eq!(
            r.files(&m.commit),
            files(&[
                ("vault/x.md", &stays),
                (&format!("vault/x{COPY}.md"), &format!("{link}{copied}")),
            ])
        );
    }
}

#[test]
fn moves_are_chained_and_checked_against_the_end_trees() {
    let r = Repo::new(&[
        ("vault/a.md", &long("a")),
        ("vault/back.md", &long("back")),
        ("vault/dropped.md", &long("dropped")),
    ]);
    let from = r.git(&["rev-parse", "HEAD"]);
    r.local(|r| {
        r.rename("vault/a.md", "vault/b.md");
        r.rename("vault/back.md", "vault/away.md");
        r.rename("vault/dropped.md", "vault/d2.md");
    });
    r.local(|r| r.write("vault/b.md", long("edited")));
    r.local(|r| {
        r.rename("vault/b.md", "vault/deep/c.md");
        r.rename("vault/away.md", "vault/back.md");
        r.remove("vault/d2.md");
    });
    assert_eq!(
        r.moves(&from, "HEAD"),
        pairs(&[("vault/a.md", "vault/deep/c.md")])
    );
    assert_eq!(r.moves("HEAD", "HEAD"), vec![]);
}

#[test]
fn a_rename_after_an_earlier_merge_is_found() {
    let r = Repo::new(&[("vault/a.md", &long("a")), ("vault/b.md", &long("b"))]);
    r.hub(|r| r.write("vault/h1.md", "h1\n"));
    r.local(|r| r.rename("vault/a.md", "vault/a2.md"));
    let first = r.merge().commit;
    r.git(&["reset", "-q", "--hard", &first]);
    r.local(|r| r.rename("vault/b.md", "vault/b2.md"));
    // The hub has not taken the first merge yet and edits both notes at their old paths.
    r.hub(|r| {
        r.write("vault/a.md", long("a") + "hub\n");
        r.write("vault/b.md", long("b") + "hub\n");
    });
    let m = r.merge();
    assert_eq!(
        r.files(&m.commit),
        files(&[
            ("vault/a2.md", &(long("a") + "hub\n")),
            ("vault/b2.md", &(long("b") + "hub\n")),
            ("vault/h1.md", "h1\n"),
        ])
    );
    let want = pairs(&[("vault/a.md", "vault/a2.md"), ("vault/b.md", "vault/b2.md")]);
    assert_eq!(r.moves("hub", &m.commit), want);
}

#[test]
fn notes_of_different_origin_are_never_a_move() {
    let note = |fm: &str| format!("---\n{fm}\n---\n{}", long("same"));
    for (old, new, moved) in [
        (
            "source: https://a.invalid/1",
            "source: https://a.invalid/2",
            false,
        ),
        ("post-id: 1", "post-id: 2", false),
        ("post-id: 1", "post-id: '1'", true),
        ("source: https://a.invalid/1", "source:", true),
        ("title: a", "title: b", true),
    ] {
        let r = Repo::new(&[("vault/a.md", &note(old))]);
        let from = r.git(&["rev-parse", "HEAD"]);
        r.local(|r| {
            r.remove("vault/a.md");
            r.write("vault/b.md", note(new));
        });
        assert_eq!(!r.moves(&from, "HEAD").is_empty(), moved, "{old} / {new}");
    }
}

#[test]
fn binary_files_keep_the_hub_and_copy_the_local() {
    let r = Repo::new(&[("vault/i.png", "\0base"), ("vault/bad.md", "x\n")]);
    r.hub(|r| {
        r.write("vault/i.png", "\0hub");
        r.write("vault/bad.md", b"\xffhub\n");
    });
    r.local(|r| {
        r.write("vault/i.png", "\0local");
        r.write("vault/bad.md", b"\xfelocal\n");
    });
    let m = r.merge();
    assert_eq!(
        r.files(&m.commit),
        files(&[
            ("vault/bad.md", "\u{fffd}hub\n"),
            (&format!("vault/bad{COPY}.md"), "\u{fffd}local\n"),
            ("vault/i.png", "\0hub"),
            (&format!("vault/i{COPY}.png"), "\0local"),
        ])
    );
}

#[test]
fn other_vault_text_merges_by_line() {
    let r = Repo::new(&[
        ("vault/a.toml", "a = 1\n\nb = 1\n"),
        ("vault/b.toml", "a\n"),
    ]);
    r.hub(|r| {
        r.write("vault/a.toml", "a = 2\n\nb = 1\n");
        r.write("vault/b.toml", "hub\n");
    });
    r.local(|r| {
        r.write("vault/a.toml", "a = 1\n\nb = 2\n");
        r.write("vault/b.toml", "local\n");
    });
    let m = r.merge();
    assert_eq!(
        r.files(&m.commit),
        files(&[
            ("vault/a.toml", "a = 2\n\nb = 2\n"),
            ("vault/b.toml", "hub\n"),
            (&format!("vault/b{COPY}.toml"), "local\n"),
        ])
    );
}

#[test]
fn links_merge_as_links() {
    let r = Repo::new(&[("vault/f.md", "text\n")]);
    r.local(|r| {
        r.link("vault/i/one.md", "/nowhere/one");
        r.link("vault/i/both.md", "/nowhere/base");
        r.link("vault/i/gone.md", "/nowhere/gone");
    });
    r.git(&["branch", "-f", "hub"]);
    r.hub(|r| {
        r.link("vault/i/one.md", "/nowhere/hub");
        r.link("vault/i/both.md", "/nowhere/hub");
        r.remove("vault/i/gone.md");
        r.link("vault/f.md", "/nowhere/f");
    });
    r.local(|r| {
        r.link("vault/i/both.md", "/nowhere/local");
        r.write("vault/f.md", "edited\n");
    });
    let m = r.merge();
    assert_eq!(
        r.files(&m.commit),
        files(&[
            ("vault/f.md", "-> /nowhere/f"),
            (
                &format!("vault/f{COPY}.md"),
                "---\nconflict-of: \"[[f]]\"\n---\nedited\n"
            ),
            ("vault/i/both.md", "-> /nowhere/hub"),
            (&format!("vault/i/both{COPY}.md"), "-> /nowhere/local"),
            ("vault/i/one.md", "-> /nowhere/hub"),
        ])
    );
}

#[test]
fn a_file_against_a_directory_keeps_the_hub_side() {
    let r = Repo::new(&[]);
    r.hub(|r| {
        r.write("vault/p", "hub file\n");
        r.write("vault/q/in.md", "hub note\n");
    });
    r.local(|r| {
        r.write("vault/p/deep/x.md", "local note\n");
        r.write("vault/q", "local file\n");
    });
    let m = r.merge();
    assert_eq!(
        r.files(&m.commit),
        files(&[
            ("vault/p", "hub file\n"),
            (
                &format!("vault/x{COPY}.md"),
                "---\nconflict-of: \"[[p]]\"\n---\nlocal note\n"
            ),
            ("vault/q/in.md", "hub note\n"),
            (&format!("vault/q{COPY}"), "local file\n"),
        ])
    );
    assert_eq!(m.copies, 2);
}

#[test]
fn modes_merge_apart_from_the_content() {
    use std::os::unix::fs::PermissionsExt as _;
    let r = Repo::new(&[("vault/s.sh", "a\n\nb\n")]);
    r.hub(|r| {
        let mode = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(r.path("vault/s.sh"), mode).unwrap();
    });
    r.local(|r| r.write("vault/s.sh", "a\n\nB\n"));
    let m = r.merge();
    let tree = r.lib().tree(&m.commit).unwrap();
    assert_eq!(tree[&b"vault/s.sh"[..]].mode, TreeEntry::EXECUTABLE);
    assert_eq!(r.files(&m.commit)["vault/s.sh"], "a\n\nB\n");
}

#[test]
fn conflicts_outside_the_vault_stop_the_merge() {
    let r = Repo::new(&[
        ("t/clean", "a\n\nb\n"),
        ("t/text", "a\n"),
        ("t/bin", "\0"),
        ("t/gone", "a\n"),
        ("vaults/v.md", "a\n"),
    ]);
    r.hub(|r| r.write("t/clean", "A\n\nb\n"));
    r.local(|r| r.write("t/clean", "a\n\nB\n"));
    let m = r.merge();
    assert_eq!(r.files(&m.commit)["t/clean"], "A\n\nB\n");

    r.hub(|r| {
        r.write("t/text", "hub\n");
        r.write("t/bin", "\0hub");
        r.remove("t/gone");
        r.write("t/new", "hub\n");
        r.write("vaults/v.md", "hub\n");
        r.write("vault/seed.md", "hub\n");
    });
    r.local(|r| {
        r.write("t/text", "local\n");
        r.write("t/bin", "\0local");
        r.write("t/gone", "local\n");
        r.write("t/new", "local\n");
        r.write("vaults/v.md", "local\n");
        r.write("vault/seed.md", "local\n");
    });
    let e = r.try_merge().unwrap_err();
    assert_eq!(e, VaultGitError::OutsideConflicts(5));
    assert_eq!(
        (e.exit_code(), e.to_string()),
        (3, "5 conflicts outside the vault".into())
    );
    // With the whole repository as the vault the same history merges.
    let m = merge(&r.lib(), "hub", &context("")).unwrap();
    assert_eq!(m.copies, 5);
}

#[test]
fn odd_names_survive() {
    use std::os::unix::ffi::OsStrExt as _;
    let r = Repo::new(&[]);
    let raw = |r: &Repo, text: &str| {
        let name = std::ffi::OsStr::from_bytes(b"vault/\xff\n\t\"x.md");
        std::fs::write(r.path("").join(name), text).unwrap();
    };
    let long_name = format!("vault/{}.md", "é".repeat(125));
    r.hub(|r| {
        raw(r, "hub\n");
        r.write(&long_name, "hub\n");
    });
    r.local(|r| {
        raw(r, "local\n");
        r.write(&long_name, "local\n");
    });
    let m = r.merge();
    assert_eq!(m.copies, 2);
    let tree = r.lib().tree(&m.commit).unwrap();
    assert!(tree.contains_key(&b"vault/\xff\n\t\"x.md"[..]));
    assert!(tree.keys().all(|p| name(p).len() <= NAME_MAX));
}

#[test]
fn a_held_lock_is_busy_and_errors_name_no_path() {
    let r = Repo::new(&[]);
    r.write(".git/index.lock", "");
    r.write("vault/secret-name.md", "x\n");
    let git = r.lib();
    let e = git.run(&["add", "vault/secret-name.md"], b"").unwrap_err();
    assert_eq!((e.exit_code(), &e), (75, &VaultGitError::Busy));
    let e = git
        .run(&["add", "vault/secret-missing.md"], b"")
        .unwrap_err();
    assert!(!e.to_string().contains("secret"), "{e}");
}

#[test]
fn open_finds_the_repository_and_the_vault_in_it() {
    let r = Repo::new(&[("vault/a.md", "a\n")]);
    let (git, dir) = Git::open(&r.path("vault")).unwrap();
    assert_eq!(dir, b"vault");
    assert_eq!(git.tree("HEAD").unwrap().len(), 2);
    assert_eq!(Git::open(&r.path("")).unwrap().1, b"");
}

#[test]
fn period_folders_come_from_captures_toml() {
    let d = tempfile::tempdir().unwrap();
    assert_eq!(period_folders(d.path()).unwrap(), ["daily/day"]);
    let write = |t: &str| std::fs::write(d.path().join("captures.toml"), t).unwrap();
    write("[periods.day]\nfolder = \"d/\"\n[periods.week]\nfolder = \"w\"\n[periods.month]\n");
    assert_eq!(period_folders(d.path()).unwrap(), ["d", "w"]);
    write("[periods.day\n");
    assert!(period_folders(d.path()).is_err());
}

#[test]
fn host_names_are_shortened_and_cleaned() {
    for (name, want) in [
        ("du-lap.example.org\n", "du-lap"),
        ("a b/[c]|#d", "abcd"),
        ("..", "unknown"),
    ] {
        assert_eq!(short_host(name), want);
    }
}

#[test]
fn bad_arguments_are_usage_errors() {
    for args in [
        &[][..],
        &["merge"],
        &["merge", "-x"],
        &["merge", "a", "b"],
        &["x", "a"],
    ] {
        let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
        assert_eq!(run(&args), 2);
    }
}

#[test]
fn line_merges_agree_with_git_merge_file() {
    let d = tempfile::tempdir().unwrap();
    let base = "# A\n\none\ntwo\n\n# B\n\nthree\n";
    for (hub, local) in [
        (
            "# A\n\nONE\ntwo\n\n# B\n\nthree\n",
            "# A\n\none\ntwo\n\n# B\n\nthree\nfour\n",
        ),
        ("one\ntwo\n\n# B\n\nthree\n", "# A\n\none\ntwo\n\n# B\n"),
        (
            "# A\n\none\ntwo\n\n# B\n\nzero\nthree\n",
            "# A\n- x\n\none\ntwo\n\n# B\n\nthree\n",
        ),
        // Overlaps, kept from both sides.
        (
            "# A\n\none\ntwo\nh1\n\nh2\n\n# B\n\nthree\n",
            "# A\n\none\ntwo\nl1\n\nl2\n\n# B\n\nthree\n",
        ),
        (
            "# A\n\nONE\ntwo\n\n# B\n\nthree\ns\nh\n",
            "# A\n\none\nTWO\n\n# B\n\nthree\ns\nl\n",
        ),
    ] {
        for (n, t) in [("b", base), ("h", hub), ("l", local)] {
            std::fs::write(d.path().join(n), t).unwrap();
        }
        let out = Command::new("git")
            .current_dir(d.path())
            .args(["merge-file", "-p", "--union", "h", "b", "l"])
            .output()
            .unwrap();
        let ours = merge_lines(base, hub, local, Overlap::KeepBoth).unwrap();
        assert_eq!(ours, String::from_utf8(out.stdout).unwrap());
    }
}
