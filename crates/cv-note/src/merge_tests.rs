use super::*;
use NoteKind::{Note, Period};

/// `(name, base, hub, local, merged, copy)`; a `None` base is a note created on both hosts.
type Case<'a> = (&'a str, Option<&'a str>, &'a str, &'a str, &'a str, bool);

fn check(kind: NoteKind, cases: &[Case<'_>]) {
    for (name, base, hub, local, text, copy) in cases {
        let m = merge_note(*base, hub, local, kind);
        assert_eq!((m.text.as_str(), m.copy_local), (*text, *copy), "{name}");
    }
}

/// A note with `yaml` lines and a fixed body.
fn fm(yaml: &str) -> String {
    format!("---\n{yaml}---\nbody\n")
}

/// Frontmatter-only cases: `(name, base, hub, local, merged, copy)` as YAML lines.
fn check_fm(kind: NoteKind, cases: &[(&str, &str, &str, &str, &str, bool)]) {
    for (name, base, hub, local, want, copy) in cases {
        let m = merge_note(Some(&fm(base)), &fm(hub), &fm(local), kind);
        assert_eq!((m.text, m.copy_local), (fm(want), *copy), "{name}");
    }
}

#[test]
fn one_sided_and_identical_changes_are_byte_exact() {
    let odd = "---\r\na: 'x'  # c\r\nbroken: [\r\n---\r\nno newline";
    let plain = "---\na: 1\n---\nbody\n";
    for kind in [Note, Period] {
        for (b, x) in [(plain, odd), (odd, plain), ("", odd), (odd, "")] {
            for (h, l) in [(x, b), (b, x), (x, x)] {
                let m = merge_note(Some(b), h, l, kind);
                assert_eq!((m.text.as_str(), m.copy_local), (x, false));
            }
        }
        let m = merge_note(None, odd, odd, kind);
        assert_eq!((m.text.as_str(), m.copy_local), (odd, false));
    }
}

#[test]
fn keys_changed_on_one_side_take_that_side_with_its_bytes() {
    check_fm(
        Note,
        &[
            (
                "neighbouring keys",
                "a: 1\nb: 2\n",
                "a: 9\nb: 2\n",
                "a: 1\nb: 'two' # why\n",
                "a: 9\nb: 'two' # why\n",
                false,
            ),
            (
                "local key lands after its neighbour",
                "a: 1\nz: 1\n",
                "a: 1\nz: 2\n",
                "a: 1\nm: \"q\"\nz: 1\n",
                "a: 1\nm: \"q\"\nz: 2\n",
                false,
            ),
            (
                "local key before all others goes last",
                "a: 1\n",
                "a: 2\n",
                "m: 1\na: 1\n",
                "a: 2\nm: 1\n",
                false,
            ),
            (
                "removed locally, hub untouched",
                "a: 1\nb: 2\n",
                "a: 9\nb: 2\n",
                "a: 1\n",
                "a: 9\n",
                false,
            ),
            (
                "removed on the hub, local untouched",
                "a: 1\nb: 2\n",
                "a: 1\n",
                "a: 9\nb: 2\n",
                "a: 9\n",
                false,
            ),
            (
                "same change on both",
                "a: 1\nb: 1\n",
                "a: 2\nb: 1\n",
                "a: 2\nb: 3\n",
                "a: 2\nb: 3\n",
                false,
            ),
            (
                "a rewritten entry keeps its comment",
                "a: 1\nb: 1\n",
                "a: 1 # hub\nb: 1\n",
                "a: 2\nb: 1\n",
                "a: 2 # hub\nb: 1\n",
                false,
            ),
            (
                "a comment added to an unchanged value",
                "a: 1\nb: 1\n",
                "a: 1\nb: 2\n",
                "a: 1 # local\nb: 1\n",
                "a: 1 # local\nb: 2\n",
                false,
            ),
        ],
    );
}

#[test]
fn a_key_changed_on_both_sides_keeps_the_hub_and_asks_for_a_copy() {
    check_fm(
        Note,
        &[
            (
                "two values",
                "a: 1\nb: 1\n",
                "a: 2\nb: 1\n",
                "a: 3\nb: 5\n",
                "a: 2\nb: 5\n",
                true,
            ),
            (
                "removed on the hub, changed locally",
                "a: 1\nb: 1\n",
                "b: 1\n",
                "a: 3\nb: 1\n",
                "b: 1\n",
                true,
            ),
            (
                "changed on the hub, removed locally",
                "a: 1\nb: 1\n",
                "a: 2\nb: 1\n",
                "b: 1\n",
                "a: 2\nb: 1\n",
                true,
            ),
            (
                "scalar against list",
                "b: 1\n",
                "a: x\nb: 1\n",
                "a: [x, y]\nb: 1\n",
                "a: x\nb: 1\n",
                true,
            ),
        ],
    );
}

#[test]
fn a_frontmatter_conflict_still_merges_the_body() {
    let m = merge_note(
        Some("---\na: 1\n---\none\n\ntwo\n"),
        "---\na: 2\n---\nONE\n\ntwo\n",
        "---\na: 3\n---\none\n\nTWO\n",
        Note,
    );
    assert_eq!(m.text, "---\na: 2\n---\nONE\n\nTWO\n");
    assert!(m.copy_local);
}

#[test]
fn lists_take_additions_and_removals_of_both_sides() {
    check_fm(
        Note,
        &[
            (
                "additions",
                "t:\n  - a\n",
                "t:\n  - a\n  - h\n",
                "t:\n  - a\n  - l\n  - h\n",
                "t:\n  - a\n  - h\n  - l\n",
                false,
            ),
            (
                "addition and removal",
                "t:\n  - a\n  - b\n",
                "t:\n  - a\n  - b\n  - h\n",
                "t:\n  - b\n",
                "t:\n  - b\n  - h\n",
                false,
            ),
            (
                "added on both",
                "x: 1\n",
                "x: 1\nt: [h, s]\n",
                "x: 1\nt: [s, l]\n",
                "x: 1\nt:\n  - h\n  - s\n  - l\n",
                false,
            ),
            (
                "all removed",
                "t: [a, b]\n",
                "t: [a]\n",
                "t: [b]\n",
                "t: []\n",
                false,
            ),
            (
                "a blank value is an empty list",
                "x: 1\n",
                "x: 1\nt:\n",
                "x: 1\nt: [l]\n",
                "x: 1\nt: [l]\n",
                false,
            ),
            (
                "a scalar that became a list",
                "t: a\n",
                "t: [a, h]\n",
                "t: [a, l]\n",
                "t:\n  - a\n  - h\n  - l\n",
                false,
            ),
        ],
    );
}

#[test]
fn read_true_wins() {
    check_fm(
        Note,
        &[
            (
                "added on both, local true",
                "a: 1\n",
                "a: 1\nread: false\n",
                "a: 1\nread: true\n",
                "a: 1\nread: true\n",
                false,
            ),
            (
                "added on both, hub true",
                "a: 1\n",
                "a: 1\nread: true\n",
                "a: 1\nread: false\n",
                "a: 1\nread: true\n",
                false,
            ),
            (
                "removed against true",
                "a: 1\nread: false\n",
                "a: 1\n",
                "a: 1\nread: true\n",
                "a: 1\nread: true\n",
                false,
            ),
            (
                "unticked on one side only",
                "a: 1\nread: true\n",
                "a: 2\nread: true\n",
                "a: 1\nread: false\n",
                "a: 2\nread: false\n",
                false,
            ),
        ],
    );
}

#[test]
fn a_blank_value_loses_in_a_period_note() {
    check(
        Period,
        &[
            (
                "created on both",
                None,
                "---\nmood:\nsleep: 7\n---\n",
                "---\nmood: good\nsleep: \"\"\n---\n",
                "---\nmood: good\nsleep: 7\n---\n",
                false,
            ),
            (
                "both changed it",
                Some("---\nmood: a\n---\n"),
                "---\nmood:\n---\n",
                "---\nmood: b\n---\n",
                "---\nmood: b\n---\n",
                false,
            ),
            (
                "blanked on one side only",
                Some("---\nmood: a\nx: 1\n---\n"),
                "---\nmood:\nx: 1\n---\n",
                "---\nmood: a\nx: 2\n---\n",
                "---\nmood:\nx: 2\n---\n",
                false,
            ),
            (
                "two filled values lose nothing",
                None,
                "---\nmood: a\n---\n",
                "---\nmood: b\n---\n",
                "---\nmood: a\n---\n",
                true,
            ),
        ],
    );
}

#[test]
fn frontmatter_gained_or_lost_on_one_side() {
    check(
        Note,
        &[
            (
                "gained locally",
                Some("one\n\ntwo\n"),
                "ONE\n\ntwo\n",
                "---\na: 1 # c\n---\none\n\ntwo\n",
                "---\na: 1 # c\n---\nONE\n\ntwo\n",
                false,
            ),
            (
                "gained on both",
                Some("one\n"),
                "---\na: 1\n---\none\n",
                "---\nb: 1\n---\none\n",
                "---\na: 1\nb: 1\n---\none\n",
                false,
            ),
            (
                "lost locally",
                Some("---\na: 1\n---\none\n\ntwo\n"),
                "---\na: 1\n---\nONE\n\ntwo\n",
                "one\n\ntwo\n",
                "ONE\n\ntwo\n",
                false,
            ),
        ],
    );
}

#[test]
fn comments_are_never_dropped() {
    // A whole-line local comment has no place in the hub's block: the copy keeps it.
    let m = merge_note(
        Some(&fm("a: 1\nb: 1\n")),
        &fm("a: 2\nb: 1\n"),
        &fm("a: 1\n# local\nb: 1\n"),
        Note,
    );
    assert_eq!((m.text, m.copy_local), (fm("a: 2\nb: 1\n"), true));
    // The hub's comment inside a list the local side changed: the whole hub note stays.
    let hub = fm("t:\n  - a # hub\n  - b\n");
    let m = merge_note(
        Some(&fm("t:\n  - a\n  - b\n")),
        &hub,
        &fm("t:\n  - a\n"),
        Note,
    );
    assert_eq!((m.text, m.copy_local), (hub, true));
}

#[test]
fn unreadable_frontmatter_is_merged_as_text() {
    check(
        Note,
        &[
            (
                "broken in all, apart",
                Some("---\na: [\nb: 1\nc: 1\n---\none\n"),
                "---\na: [\nb: 1\nc: 2\n---\none\n",
                "---\na: [\nb: 1\nc: 1\n---\nONE\n",
                "---\na: [\nb: 1\nc: 2\n---\nONE\n",
                false,
            ),
            (
                "broken locally, overlapping",
                Some("---\na: 1\n---\none\n"),
                "---\na: 2\n---\none\n",
                "---\na: [\n---\none\n",
                "---\na: 2\n---\none\n",
                true,
            ),
            (
                "never closed",
                Some("---\na: 1\n\none\n"),
                "---\na: 2\n\none\n",
                "---\na: 1\n\none\nmore\n",
                "---\na: 2\n\none\nmore\n",
                false,
            ),
        ],
    );
}

#[test]
fn a_text_merge_that_repeats_a_key_is_refused() {
    // `{` makes the base unreadable, so the block merges as text; both sides add `k`.
    let base = "---\nx: {\na: 1\nb: 1\n---\n";
    let hub = "---\nx: {\nk: 1\na: 1\nb: 1\n---\n";
    let local = "---\nx: {\na: 1\nb: 1\nk: 2\n---\n";
    for kind in [Note, Period] {
        let m = merge_note(Some(base), hub, local, kind);
        assert_eq!((m.text.as_str(), m.copy_local), (hub, true));
    }
    // The same with sides that parse.
    let (hub, local) = (
        "---\nk: 1\na: 1\nb: 1\n---\n",
        "---\na: 1\nb: 1\nk: 2\n---\n",
    );
    let m = merge_note(Some(base), hub, local, Period);
    assert_eq!((m.text.as_str(), m.copy_local), (hub, true));
}

#[test]
fn a_rule_in_the_body_may_become_the_frontmatter_of_one_side() {
    // Local deleted the line above a `---` block, which made that block its frontmatter.
    let base = "t\n---\nb: 1\n---\nx\n\ny\n";
    let hub = "t\n---\nb: 1\n---\nx\n\nY\n";
    let local = "---\nb: 1\n---\nx\n\ny\n";
    let want = "---\nb: 1\n---\nx\n\nY\n";
    check(
        Note,
        &[
            ("local", Some(base), hub, local, want, false),
            ("hub", Some(base), local, hub, want, false),
        ],
    );
}

#[test]
fn note_bodies() {
    check(
        Note,
        &[
            (
                "apart",
                Some("a\nb\nc\nd\n"),
                "A\nb\nc\nd\n",
                "a\nb\nc\nD\ne\n",
                "A\nb\nc\nD\ne\n",
                false,
            ),
            (
                "touching lines overlap",
                Some("a\nb\nc\n"),
                "A\nb\nc\n",
                "a\nB\nc\n",
                "A\nb\nc\n",
                true,
            ),
            (
                "one identical change, one apart",
                Some("a\nb\nc\nd\n"),
                "A\nb\nc\nd\n",
                "A\nb\nc\nD\n",
                "A\nb\nc\nD\n",
                false,
            ),
            (
                "deleted against edited",
                Some("a\nb\nc\n"),
                "a\nc\n",
                "a\nB\nc\n",
                "a\nc\n",
                true,
            ),
            (
                "created on both",
                None,
                "---\na: 1\n---\nx\n",
                "---\nb: 1\n---\nx\n",
                "---\na: 1\n---\nx\n",
                true,
            ),
        ],
    );
    // An overlap keeps the hub's whole note, its frontmatter included.
    let hub = "---\na: 1\n---\nhub\n";
    let m = merge_note(
        Some("---\na: 1\n---\nx\n"),
        hub,
        "---\na: 1\nb: 2\n---\nlocal\n",
        Note,
    );
    assert_eq!((m.text.as_str(), m.copy_local), (hub, true));
}

#[test]
fn period_bodies_keep_both_sides() {
    check(
        Period,
        &[
            (
                "added at one place",
                Some("# Log\n\n# End\n"),
                "# Log\n- h\n\n# End\n",
                "# Log\n- l\n\n# End\n",
                "# Log\n- h\n- l\n\n# End\n",
                false,
            ),
            (
                "a shared addition appears once",
                Some("# Log\n"),
                "# Log\n- s\n- h\n",
                "# Log\n- s\n- l\n",
                "# Log\n- s\n- h\n- l\n",
                false,
            ),
            (
                "blocks parted by a blank line stay whole",
                Some("# Log\n"),
                "# Log\nh1\n\nh2\n",
                "# Log\nl1\n\nl2\n",
                "# Log\nh1\n\nh2\nl1\n\nl2\n",
                false,
            ),
            (
                "deleted against edited",
                Some("a\nb\nc\n"),
                "a\nc\n",
                "a\nB\nc\n",
                "a\nB\nc\n",
                false,
            ),
        ],
    );
}

#[test]
fn a_period_note_created_on_both_hosts_has_each_heading_once() {
    let m = merge_note(
        None,
        "---\nday: 1\n---\n# Tasks\n- h1\n- s\n\n# Log\n- h2\n\n# End\n",
        "---\nday: 1\n---\n# Tasks\n\n# Log\n- s\n- h1\n- l\n\n# End\n",
        Period,
    );
    assert_eq!(
        m.text,
        "---\nday: 1\n---\n# Tasks\n- h1\n- s\n\n# Log\n- h2\n- s\n- h1\n- l\n\n# End\n"
    );
    assert!(!m.copy_local);
}

#[test]
fn line_endings_belong_to_the_side_that_wrote_them() {
    check(
        Note,
        &[
            (
                "one side converts, the other edits",
                Some("a\nb\nc\n"),
                "a\r\nb\r\nc\r\n",
                "a\nb\nC\n",
                "a\r\nb\r\nC\n",
                false,
            ),
            (
                "a local CRLF line in an LF note",
                Some("a\nb\nc\n"),
                "A\nb\nc\n",
                "a\nb\nc\nd\r\n",
                "A\nb\nc\nd\r\n",
                false,
            ),
            (
                "no final newline stays so",
                Some("a\nb\nc"),
                "A\nb\nc",
                "a\nb\nc",
                "A\nb\nc",
                false,
            ),
            (
                "an appended line is not glued on",
                Some("a\nb\nc"),
                "A\nb\nc",
                "a\nb\nc\nd",
                "A\nb\nc\nd",
                false,
            ),
            (
                "final newline added",
                Some("a\nb\nc"),
                "A\nb\nc",
                "a\nb\nc\n",
                "A\nb\nc\n",
                false,
            ),
        ],
    );
    check(
        Period,
        &[
            (
                "two unfinished last lines",
                Some("a\n"),
                "a\nh",
                "a\nl",
                "a\nh\nl",
                false,
            ),
            (
                "CRLF newline between them",
                Some("a\r\n"),
                "a\r\nh",
                "a\r\nl",
                "a\r\nh\r\nl",
                false,
            ),
        ],
    );
}

/// xorshift64*: seeded, no dependency.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        usize::try_from(self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33).unwrap() % n
    }
}

fn random_note(rng: &mut Rng) -> Vec<String> {
    let mut v = Vec::new();
    if rng.below(3) > 0 {
        v.push("---".to_owned());
        for k in ["a", "b", "read", "t"] {
            match rng.below(4) {
                0 => {}
                1 => v.push(format!("{k}: {}", rng.below(3))),
                2 => v.push(format!("{k}: [x{}, y]", rng.below(3))),
                _ => v.push(format!("{k}: {} # n{}", rng.below(2) == 0, rng.below(3))),
            }
        }
        v.push("---".to_owned());
    }
    for _ in 0..rng.below(9) {
        v.push(["# H", "", "p", "q", "r", "- x"][rng.below(6)].to_owned());
    }
    v
}

fn edited(rng: &mut Rng, base: &[String], tag: &str) -> Vec<String> {
    let mut v = base.to_vec();
    let body = v.iter().rposition(|l| l == "---").map_or(0, |i| i + 1);
    for n in 0..rng.below(4) {
        let at = body + rng.below(v.len() - body + 1);
        match rng.below(3) {
            0 if at < v.len() => {
                v.remove(at);
            }
            1 if at < v.len() => v[at] = format!("{tag}{n}"),
            _ => v.insert(at, format!("{tag}{n}")),
        }
    }
    if body > 0 && rng.below(2) == 0 {
        v.insert(1, format!("{tag}key: {tag}"));
    }
    v
}

fn text_of(rng: &mut Rng, lines: &[String]) -> String {
    let nl = if rng.below(6) == 0 { "\r\n" } else { "\n" };
    let end = if rng.below(4) == 0 { "" } else { nl };
    lines.join(nl) + if lines.is_empty() { "" } else { end }
}

#[test]
fn random_merges_keep_the_invariants() {
    let mut rng = Rng(0x5EED_1234);
    let mut clean = 0;
    for round in 0..800 {
        let b = random_note(&mut rng);
        let (h, l) = (edited(&mut rng, &b, "hub"), edited(&mut rng, &b, "loc"));
        let base = text_of(&mut rng, &b);
        let (hub, local) = (text_of(&mut rng, &h), text_of(&mut rng, &l));
        for kind in [Note, Period] {
            for (x, y) in [(&hub, &base), (&base, &hub), (&hub, &hub)] {
                let m = merge_note(Some(&base), x, y, kind);
                assert_eq!((&m.text, m.copy_local), (&hub, false), "round {round}");
            }
            for anc in [Some(base.as_str()), None] {
                let m = merge_note(anc, &hub, &local, kind);
                assert_eq!(m, merge_note(anc, &hub, &local, kind));
                let has = |line: &str| m.text.lines().any(|x| x == line);
                for line in h.iter().filter(|x| x.starts_with("hub")) {
                    assert!(has(line), "round {round}: hub line lost");
                }
                for line in l.iter().filter(|x| x.starts_with("loc")) {
                    assert!(m.copy_local || has(line), "round {round}: local line lost");
                }
                assert!(
                    m.text.lines().all(|x| h.iter().chain(&l).any(|y| x == y)),
                    "round {round}: lines glued"
                );
                if Side::read(&hub).is_some() && Side::read(&local).is_some() {
                    assert!(Side::read(&m.text).is_some(), "round {round}: unreadable");
                }
                clean += usize::from(!m.copy_local);
            }
        }
    }
    assert!(clean > 800, "only {clean} merges without a copy");
}

#[test]
fn a_long_note_merges() {
    let lines = |f: &dyn Fn(usize) -> String| (0..5000).map(f).collect::<String>();
    // Few distinct lines in unrelated orders: nothing to set aside, the full alignment runs.
    let a = lines(&|i| format!("w{}\n", i * i % 97));
    let b = lines(&|i| format!("w{}\n", i * 7 % 89));
    let base = lines(&|i| format!("w{}\n", i * i * i % 83));
    assert!(merge_note(Some(&base), &a, &b, Note).copy_local);
    let both = merge_note(Some(&base), &a, &b, Period);
    assert!(both.text.lines().count() >= 5000);
    // Entirely different texts.
    let (x, y) = (lines(&|i| format!("x{i}\n")), lines(&|i| format!("y{i}\n")));
    let both = merge_note(None, &x, &y, Period);
    assert_eq!(both.text, x + &y);
}
