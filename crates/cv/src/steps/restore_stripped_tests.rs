//! `cv intake restore-stripped` tests (plan mail-strip-double-count WP-2): notes captured by the
//! real mail step in the synthetic world of the reconcile tests, then cut as the old strip rule
//! left them (there is no old binary to do it).

use std::collections::BTreeMap;

use cv_ingest::boilerplate::{line_key, normalize_line};
use cv_ingest::enrich::{
    FoldRange, GroupTarget, SpanKind, Verdict, fold_groups, fold_ranges, resolve_groups,
};
use cv_note::{FrontmatterDoc, JsValue};
use cv_protocol::{ActionContext, RemovalOrigin, RemovalVerdict};
use cv_testkit::{MockHttp, Reply};

use super::boilerplate::{add_labels, both_eml, label};
use super::*;
use crate::steps::mail::mail_description;
use crate::steps::race;

/// One publication with a feed and a mail sender, as a post that comes twice needs.
const PUB: &str = "[[publication]]\nname = \"Both Pub\"\nfeeds = [\"https://feed.example/feed\"]\nfrom = [\"hello@plain.example\"]\n";
const ID: &str = "m1@plain.example";
const FIRST: &str = "The harbour opens at dawn.";
const SECOND: &str = "Boats leave before the bells.";
const LAST: &str = "Nobody waits for the last ferry.";
/// Twelve words or more: today's rule ends a run here.
const LONG: &str = "The harbour master rang the old bell twice before the first boats left.";

/// A post captured from its mail, whole.
struct Post {
    w: World,
    path: String,
    /// The note as captured.
    whole: String,
}

/// Captures a post that came by feed first and then by mail: `open`, five middle lines, `close`
/// (HTML of one paragraph each). The feed's copy has the plain ones of them too, so they are at
/// count 2; its middle differs.
fn post(open: &[&str], close: &[&str]) -> Post {
    let copy = |middle: &str| -> Vec<String> {
        let mut v: Vec<String> = open.iter().map(|l| (*l).to_owned()).collect();
        v.extend(["one", "two", "three", "four", "five"].map(|n| format!("{middle} passage {n}.")));
        v.extend(close.iter().map(|l| (*l).to_owned()));
        v
    };
    let mut feed = copy("Feed");
    feed.retain(|l| !l.contains('<'));
    let feed = format!(
        "---\ntitle: \"P\"\npublication: \"Both Pub\"\npost-id: \"p0\"\n---\n\n{}\n",
        feed.join("\n\n")
    );
    let mut w = world(&[("Blogs/p0.md", feed.clone())]);
    w.sources(PUB);
    crate::steps::reconcile_boilerplate::learn_and_fold_rss(
        &w.env.ctx(),
        "Both Pub",
        "Both Pub",
        "p0",
        &feed,
    )
    .unwrap();
    let url = "https://feed.example/feed";
    add_row(
        &w,
        "blog",
        url,
        "p0",
        TrackerOutcome::Line,
        Some("Blogs/p0.md"),
    );
    w.put("new/m1", &both_eml(ID, 14, &copy("Mail")));
    w.track();
    captured(w, "Both Pub")
}

fn captured(w: World, key: &str) -> Post {
    let path = w.row(KIND, key, ID).unwrap().0.note_path.unwrap();
    let whole = w.env.read(&path).unwrap();
    Post { w, path, whole }
}

impl Post {
    fn text(&self) -> String {
        self.w.env.read(&self.path).unwrap()
    }

    fn body(&self) -> String {
        FrontmatterDoc::new(self.text().as_str()).body().to_owned()
    }

    fn edit(&self, f: impl FnOnce(String) -> String) {
        let mut ctx = self.w.env.ctx();
        let (bytes, hash) = ctx.read(&self.path).unwrap().unwrap();
        let new = f(String::from_utf8(bytes).unwrap());
        ctx.write(&self.path, new.into_bytes(), Some(hash)).unwrap();
    }

    /// Edits the body, the frontmatter kept byte for byte.
    fn edit_body(&self, f: impl FnOnce(&str) -> String) {
        self.edit(|t| {
            let body = FrontmatterDoc::new(t.as_str()).body().to_owned();
            format!("{}{}", &t[..t.len() - body.len()], f(&body))
        });
    }

    /// Cuts the paragraphs `gone` as the old strip did: the description follows, `word-count`
    /// does not.
    fn cut(&self, gone: &[&str]) {
        self.edit_body(|b| {
            gone.iter().fold(b.to_owned(), |b, g| {
                let lead = format!("{g}\n\n");
                let part = if b.contains(&lead) {
                    lead
                } else {
                    format!("\n\n{g}")
                };
                assert_eq!(b.matches(&part).count(), 1, "{g}: {b}");
                b.replacen(&part, "", 1)
            })
        });
        self.edit(|t| {
            let mut doc = FrontmatterDoc::new(t);
            let d = mail_description(doc.body());
            doc.set("description", &JsValue::Str(d)).unwrap();
            doc.into_text()
        });
    }

    /// Moves the body lines that contain one of `marks` into the `[!removed]` fold.
    fn fold(&self, marks: &[&str]) {
        self.edit_body(|b| {
            let hit = |l: &str| marks.iter().any(|m| l.contains(m));
            let ranges: Vec<FoldRange> = b
                .split('\n')
                .enumerate()
                .filter(|(_, l)| hit(l))
                .map(|(i, _)| FoldRange {
                    first: i,
                    last: i,
                    kind: SpanKind::Chrome,
                })
                .collect();
            assert_eq!(ranges.len(), marks.len());
            fold_ranges(b, &ranges).unwrap()
        });
    }

    fn note_id(&self) -> i64 {
        let mut db = self.w.env.state.lock().unwrap();
        i64::try_from(db.note_id_bind(&self.path).unwrap().0).unwrap()
    }

    /// "Delete all" on the fold: the body and the label rows as `daemon/removals.rs` writes them
    /// (its `label_lines` is private).
    fn delete_all(&self, publication: &str) {
        let note_id = Some(self.note_id());
        let body = self.body();
        let r = resolve_groups(&body, &GroupTarget::All, Verdict::Delete).unwrap();
        let rows: Vec<cv_state::RemovalLabel> = r
            .groups
            .iter()
            .flat_map(|g| &g.lines)
            .filter_map(|l| normalize_line(l))
            .map(|line| cv_state::RemovalLabel {
                note_id,
                publication: publication.to_owned(),
                kind: "chrome".into(),
                verdict: RemovalVerdict::Delete,
                origin: RemovalOrigin::Fold,
                line_key: line_key(&line),
                line,
                at_ms: 1,
            })
            .collect();
        assert!(!rows.is_empty());
        self.edit_body(|_| r.text);
        add_labels(&self.w, &rows);
    }

    /// Runs the mode and returns its counts that are not 0.
    fn restore(&self, dry: bool) -> BTreeMap<String, u64> {
        let o = restore_run(&self.w, dry);
        o.vars
            .iter()
            .filter(|(k, _)| k.starts_with("rs_"))
            .map(|(k, v)| (k["rs_".len()..].to_owned(), v.as_u64().unwrap()))
            .filter(|(_, v)| *v > 0)
            .collect()
    }

    /// What the learned sets, the labels and the tracker rows hold.
    fn state(&self) -> String {
        let db = self.w.env.state.lock().unwrap();
        format!(
            "{:?} {:?} {:?} {:?}",
            db.mail_boilerplate_lines("Both Pub").unwrap(),
            db.mail_boilerplate_seen_count("Both Pub").unwrap(),
            db.removal_labels().unwrap(),
            db.tracker_items_with_note().unwrap()
        )
    }
}

/// Capture quotes the description and the frontmatter writer does not; nothing else may differ.
fn unquoted(note: &str) -> String {
    note.replace('"', "")
}

fn restore_run(w: &World, dry: bool) -> StepOutcome {
    let params = serde_json::json!({"only": "restore-stripped", "dry_run": dry});
    let t: toml::Table = "type = \"intake_reconcile\"".parse().unwrap();
    let step = Step::from_table(t).unwrap();
    w.env
        .exec_with(
            &step,
            params.as_object().unwrap(),
            &ActionContext::default(),
            &serde_json::Map::new(),
        )
        .unwrap()
}

fn counts<const N: usize>(c: [(&str, u64); N]) -> BTreeMap<String, u64> {
    c.map(|(k, v)| (k.to_owned(), v)).into()
}

#[test]
fn text_lost_to_the_double_count_comes_back_whole_and_stays() {
    let p = post(&[FIRST, SECOND], &[LAST]);
    p.cut(&[FIRST, SECOND, LAST]);
    let (cut, state) = (p.text(), p.state());
    let want = counts([("notes_restored", 1), ("lines_restored", 3)]);
    assert_eq!(p.restore(true), want);
    assert_eq!((p.text(), p.state()), (cut, state.clone()), "dry run");
    assert_eq!(p.restore(false), want);
    // Text, order, blank lines, description and word count are those of the capture.
    assert_eq!(unquoted(&p.text()), unquoted(&p.whole));
    assert_eq!(p.state(), state);
    assert_eq!(p.restore(false), counts([]), "second run");
    let o = p.w.reconcile(false);
    assert_eq!((n(&o, "bp_stripped"), n(&o, "bp_guarded")), (0, 0));
    assert_eq!(unquoted(&p.text()), unquoted(&p.whole));
}

/// Two mails of a sender without a feed. In the first, a long article line stands between two
/// recurring lines at each end; the old rule took all three.
fn letters() -> Post {
    let lines = |v: &[&str]| -> Vec<String> { v.iter().map(|l| (*l).to_owned()).collect() };
    let a = [
        TOP1,
        LONG,
        TOP2,
        "Alpha one.",
        "Alpha two.",
        "Alpha three.",
        "Alpha four.",
        "Alpha five.",
        FOOT1,
        LONG2,
        FOOT2,
    ];
    let b = [
        TOP1,
        TOP2,
        "Bravo one.",
        "Bravo two.",
        "Bravo three.",
        "Bravo four.",
        "Bravo five.",
        FOOT1,
        FOOT2,
    ];
    let mut w = world(&[]);
    w.sources(HEATMAP);
    w.put("new/m1", &both_eml(ID, 14, &lines(&a)));
    w.track();
    w.put("new/m2", &both_eml("m2@plain.example", 15, &lines(&b)));
    w.track();
    let p = captured(w, "Newsbit");
    assert!(p.whole.contains(&a.join("\n\n")), "{}", p.whole);
    p
}

const TOP1: &str = "The weekly letter";
const TOP2: &str = "Read it in a browser";
const FOOT1: &str = "Sent to readers of the letter.";
const FOOT2: &str = "One Example Street, Nowhere.";
const LONG2: &str = "Next week we follow the last ferry out to the islands and back again.";

#[test]
fn text_lost_as_a_long_gap_line_comes_back_and_the_outer_boilerplate_does_not() {
    let p = letters();
    p.cut(&[TOP1, LONG, TOP2, FOOT1, LONG2, FOOT2]);
    // The second letter's note, which lost only boilerplate, gets nothing back.
    assert_eq!(
        p.restore(false),
        counts([("notes_restored", 1), ("lines_restored", 4)])
    );
    let want = format!(
        "\n{LONG}\n\n{TOP2}\n\nAlpha one.\n\nAlpha two.\n\nAlpha three.\n\nAlpha four.\n\nAlpha five.\n\n{FOOT1}\n\n{LONG2}\n"
    );
    assert_eq!(p.body(), want);
    assert_eq!(n(&p.w.reconcile(false), "bp_stripped"), 0);
    assert_eq!(p.body(), want);
}

#[test]
fn a_line_the_next_clean_up_would_strip_again_skips_the_note() {
    let p = letters();
    // Without the long line, which is in the fold, the line behind it is at the end of the body
    // and recurs.
    p.fold(&[LONG]);
    p.cut(&[TOP1, TOP2, FOOT1, LONG2, FOOT2]);
    let before = p.text();
    for dry in [true, false] {
        let got = p.restore(dry);
        assert_eq!(got.get("skip_strips_again"), Some(&1), "{got:?}");
        assert_eq!(got.get("notes_restored"), None, "{got:?}");
    }
    assert_eq!(p.text(), before);
}

#[test]
fn a_state_db_that_learned_nothing_yet_is_seeded_in_memory_only() {
    let p = post(&[FIRST, SECOND], &[LAST]);
    p.cut(&[FIRST, SECOND, LAST]);
    // The same vault, Maildir and rows over a `state.db` without a learned line.
    let row = |k: &str, key: &str, id: &str| p.w.row(k, key, id).unwrap().0;
    let rows = [
        row("blog", "https://feed.example/feed", "p0"),
        row(KIND, "Both Pub", ID),
    ];
    let fresh = tempfile::tempdir().unwrap();
    let mut db = cv_state::StateDb::open(
        &fresh.path().join("state.db"),
        1,
        cv_state::QueueConfig::default(),
    )
    .unwrap();
    for r in &rows {
        db.insert_tracker_item(r).unwrap();
    }
    *p.w.env.state.lock().unwrap() = db;
    let state = p.state();
    let want = counts([("notes_restored", 1), ("lines_restored", 3)]);
    assert_eq!(p.restore(true), want);
    assert_eq!(p.restore(false), want);
    assert_eq!(p.state(), state);
    assert_eq!(unquoted(&p.text()), unquoted(&p.whole));
    assert_eq!(n(&p.w.reconcile(false), "bp_stripped"), 0);
    assert_eq!(unquoted(&p.text()), unquoted(&p.whole));
}

#[test]
fn a_line_deleted_on_the_note_stays_deleted() {
    // Behind the long line today's rule keeps SECOND, so only the label holds it back.
    let p = post(&[LONG, SECOND], &[LAST]);
    p.fold(&[SECOND]);
    p.delete_all("Both Pub");
    p.cut(&[LONG, LAST]);
    let want = counts([
        ("notes_restored", 1),
        ("lines_restored", 2),
        ("lines_deleted", 1),
    ]);
    assert_eq!(p.restore(true), want);
    assert_eq!(p.restore(false), want);
    let whole = FrontmatterDoc::new(p.whole.as_str()).body().to_owned();
    assert_eq!(p.body(), whole.replace(&format!("{SECOND}\n\n"), ""));
}

#[test]
fn a_delete_on_another_note_of_the_publication_wins_over_a_keep() {
    let linked = "See <a href=\"https://a.example/x_(1).html\">the tide tables</a> first.";
    let p = post(&[FIRST, linked, SECOND], &[]);
    let md = p
        .body()
        .lines()
        .find(|l| l.contains("tide tables"))
        .unwrap()
        .to_owned();
    p.cut(&[FIRST, &md, SECOND]);
    // The labels hold the line with the other note's local link.
    let local = "See [the tide tables](_files/other.html) first.";
    add_labels(
        &p.w,
        &[
            label("Both Pub", local, "delete"),
            label("Both Pub", local, "keep"),
        ],
    );
    let want = counts([
        ("notes_restored", 1),
        ("lines_restored", 2),
        ("lines_deleted", 1),
    ]);
    assert_eq!(p.restore(false), want);
    assert!(!p.text().contains("tide tables"), "{}", p.text());
}

#[test]
fn a_delete_on_the_note_counts_under_an_old_publication_name() {
    let p = post(&[FIRST, SECOND], &[]);
    p.cut(&[FIRST, SECOND]);
    let mut l = label("Old Name", SECOND, "delete");
    // On a note of its own the label says nothing about this one.
    l.note_id = Some(p.note_id() + 1);
    add_labels(&p.w, &[l.clone()]);
    assert_eq!(
        p.restore(true),
        counts([("notes_restored", 1), ("lines_restored", 2)])
    );
    l.note_id = Some(p.note_id());
    add_labels(&p.w, &[l]);
    let want = counts([
        ("notes_restored", 1),
        ("lines_restored", 1),
        ("lines_deleted", 1),
    ]);
    assert_eq!(p.restore(false), want);
    assert!(!p.text().contains(SECOND), "{}", p.text());
}

/// Capture, localize, fold, Delete all of a lead image and of a line with a link to a file: both
/// have another destination in the label than in the saved message.
#[test]
fn a_deleted_lead_image_and_linked_line_stay_out_after_localize() {
    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(image::RgbImage::from_fn(16, 16, |x, y| {
        image::Rgb([1, (x * 13) as u8, (y * 7) as u8])
    }))
    .write_to(&mut png, image::ImageFormat::Png)
    .unwrap();
    let png = png.into_inner();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let server = MockHttp::start(move |req| match req.target.as_str() {
        "/lead.png" => Reply::new(200, png.clone()).header("Content-Type", "image/png"),
        _ => Reply::new(404, Vec::new()),
    });
    let port = server.addr().port();
    let test = move || {
        let image = format!("<img src=\"http://127.0.0.1:{port}/lead.png\" alt=\"Boats\">");
        let linked =
            format!("Read <a href=\"http://127.0.0.1:{port}/t.html\">the tide tables</a> first.");
        let p = post(&[FIRST, &image, &linked, SECOND], &[LAST]);
        let localize = || {
            let t: toml::Table = "type = \"localize\"".parse().unwrap();
            let context = ActionContext {
                active_path: Some(p.path.clone()),
                ..ActionContext::default()
            };
            let mut ctx = p.w.env.ctx();
            ctx.context = &context;
            execute(&Step::from_table(t).unwrap(), &mut ctx).unwrap();
        };
        localize();
        assert!(
            p.text().contains("_MD5.") && !p.text().contains("lead.png"),
            "{}",
            p.text()
        );
        // `localize` leaves a link to a page alone; an edit gives it another destination.
        p.edit(|t| t.replace(&format!("http://127.0.0.1:{port}/t.html"), "_files/t.html"));
        p.fold(&["_MD5.", "tide tables"]);
        p.delete_all("Both Pub");
        p.cut(&[FIRST, SECOND, LAST]);
        let want = counts([
            ("notes_restored", 1),
            ("lines_restored", 3),
            ("lines_deleted", 1),
            ("lines_no_text", 1),
        ]);
        assert_eq!(p.restore(true), want);
        assert_eq!(p.restore(false), want);
        let after = p.text();
        for gone in ["tide tables", "_MD5.", "127.0.0.1", "Boats]"] {
            assert!(!after.contains(gone), "{gone}: {after}");
        }
        // The restored note gives the localize stage nothing to do.
        localize();
        assert_eq!(p.text(), after);
    };
    rt.block_on(async move { tokio::task::spawn_blocking(test).await.unwrap() });
    drop(server);
}

#[test]
fn the_top_block_and_the_fold_stay_and_a_folded_line_is_not_restored() {
    let p = post(&[FIRST, SECOND], &[LAST]);
    p.cut(&[FIRST, LAST]);
    p.fold(&[SECOND]);
    let top = "%% cv-enrich %%\n> [!summary]\n> A summary.\n\n%% /cv-enrich %%\n";
    p.edit_body(|b| format!("{top}{b}"));
    let before = p.body();
    assert_eq!(fold_groups(&before).len(), 1, "{before}");
    let want = counts([
        ("notes_restored", 1),
        ("lines_restored", 2),
        ("lines_folded", 1),
    ]);
    assert_eq!(p.restore(false), want);
    let expected = before
        .replacen(
            "Mail passage one.",
            &format!("{FIRST}\n\nMail passage one."),
            1,
        )
        .replacen(
            "Mail passage five.",
            &format!("Mail passage five.\n\n{LAST}"),
            1,
        );
    assert_eq!(p.body(), expected);
    // The word count leaves the generated blocks out.
    let words = p
        .whole
        .lines()
        .find(|l| l.starts_with("word-count: "))
        .unwrap();
    let all: usize = words["word-count: ".len()..].parse().unwrap();
    let less = all - SECOND.split_whitespace().count();
    assert!(
        p.text().contains(&format!("\nword-count: {less}\n")),
        "{}",
        p.text()
    );
}

#[test]
fn edits_in_the_middle_survive_and_a_rewritten_end_skips_the_note() {
    let middle = "Mail  passage 2, my way  \n\n\n- [ ] ask *them*\n\tand this";
    let p = post(&[FIRST, SECOND], &[LAST]);
    let edited = |t: &str| t.replacen("Mail passage three.", middle, 1);
    p.cut(&[FIRST, SECOND, LAST]);
    p.edit_body(edited);
    assert_eq!(
        p.restore(false),
        counts([("notes_restored", 1), ("lines_restored", 3)])
    );
    let whole = FrontmatterDoc::new(p.whole.as_str()).body().to_owned();
    assert_eq!(p.body(), edited(&whole));

    for (old, new) in [
        ("Mail passage one.", "My own opening."),
        ("Mail passage five.", "My own closing."),
    ] {
        let p = post(&[FIRST, SECOND], &[LAST]);
        p.cut(&[FIRST, SECOND, LAST]);
        p.edit_body(|b| b.replacen(old, new, 1));
        let before = p.text();
        assert_eq!(p.restore(true), counts([("skip_misaligned", 1)]), "{new}");
        assert_eq!(p.restore(false), counts([("skip_misaligned", 1)]), "{new}");
        assert_eq!(p.text(), before);
    }
}

#[test]
fn a_description_the_user_wrote_stays_and_no_word_count_is_added() {
    let p = post(&[FIRST, SECOND], &[]);
    p.cut(&[FIRST, SECOND]);
    p.edit(|t| {
        let mut doc = FrontmatterDoc::new(t);
        doc.set("description", &JsValue::Str("My own words".into()))
            .unwrap();
        let t = doc.into_text();
        let words = t.lines().find(|l| l.starts_with("word-count: ")).unwrap();
        t.replacen(&format!("{words}\n"), "", 1)
    });
    let before = p.text();
    assert_eq!(p.restore(false).get("notes_restored"), Some(&1));
    let want = before.replacen(
        "\nMail passage one.",
        &format!("\n{FIRST}\n\n{SECOND}\n\nMail passage one."),
        1,
    );
    assert_eq!(p.text(), want);
}

#[test]
fn a_concurrent_edit_wins_and_is_counted() {
    let p = post(&[FIRST, SECOND], &[]);
    p.cut(&[FIRST, SECOND]);
    let before = p.text();
    race::inject(p.w.env.vault(), &p.path, 1, |t| {
        format!("{t}Typed just now.\n")
    });
    assert_eq!(p.restore(false), counts([("skip_conflict", 1)]));
    assert_eq!(p.text(), format!("{before}Typed just now.\n"));
}

#[test]
fn the_message_must_be_clear_and_saved() {
    let p = post(&[FIRST, SECOND], &[]);
    p.cut(&[FIRST, SECOND]);
    let named = format!("message-id: \"{ID}\"\n");
    let one = counts([("notes_restored", 1), ("lines_restored", 2)]);
    let ambiguous = counts([("skip_ambiguous", 1)]);
    let set = |line: &str| {
        p.edit(|t| {
            let old = t.lines().find(|l| l.starts_with("message-id:"));
            match old.map(|l| format!("{l}\n")) {
                Some(old) => t.replacen(&old, line, 1),
                None => t.replacen("---\n", &format!("---\n{line}"), 1),
            }
        });
    };
    set("message-id: \"other@plain.example\"\n");
    assert_eq!(p.restore(true), ambiguous, "an id no row has");
    set("");
    assert_eq!(p.restore(true), one, "no id, one row");
    // The second row's own message is saved too, so the clean-up does not learn it from this note.
    let other = ["Alpha item one.".to_owned(), "Alpha item two.".to_owned()];
    p.w.put("processed/m9", &both_eml("m9@plain.example", 15, &other));
    add_row(
        &p.w,
        KIND,
        "Both Pub",
        "m9@plain.example",
        TrackerOutcome::Note,
        Some(&p.path),
    );
    assert_eq!(p.restore(true), ambiguous, "no id, two rows");
    set(&named);
    assert_eq!(
        p.restore(true),
        one,
        "the id picks the row; the note counts once"
    );
    for d in std::fs::read_dir(p.w.mail.path()).unwrap() {
        std::fs::remove_dir_all(d.unwrap().path()).unwrap();
    }
    let before = p.text();
    assert_eq!(p.restore(false), counts([("skip_no_message", 1)]));
    assert_eq!(p.text(), before);
}

#[test]
fn the_mode_runs_no_other_phase_and_a_wrong_value_names_it() {
    // A row the re-match of any other run would move to its newsletter.
    let mut w = world(&[]);
    w.put("new/m1", &both_eml(ID, 14, &[FIRST.to_owned()]));
    w.track();
    w.sources(HEATMAP);
    let o = restore_run(&w, false);
    assert_eq!(o.vars["only"], "restore-stripped");
    assert_eq!(o.vars["dry_run"], false);
    for (k, v) in &o.vars {
        assert!(k.starts_with("rs_") || k == "only" || k == "dry_run", "{k}");
        assert!(!k.starts_with("rs_") || v == 0, "{k}={v}");
    }
    assert!(w.row(KIND, UNKNOWN, ID).is_some());
    assert_eq!(n(&w.reconcile(true), "mail_rematched"), 1);

    w.env
        .params
        .insert("only".into(), Value::String("restore".into()));
    let t: toml::Table = "type = \"intake_reconcile\"".parse().unwrap();
    let e = execute(&Step::from_table(t).unwrap(), &mut w.env.ctx()).unwrap_err();
    let e = e.to_string();
    assert!(
        e.contains("\"restore-stripped\"") && e.contains("\"sources\""),
        "{e}"
    );
}
