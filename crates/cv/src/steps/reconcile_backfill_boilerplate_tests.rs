use super::*;

// ---- per-sender boilerplate (plan round-10-feedback-todos WP-2) ------------------------------

const FOOT1: &str = "You are receiving this because you subscribed to Newsbit.";
const FOOT2: &str = "Example Media Inc, 1 Example Street, Nowhere.";

fn bp_eml(mid: &str, from: &str, subject: &str, day: u32, words: &str) -> Vec<u8> {
    format!(
        "From: Sender <{from}>\nSubject: {subject}\nDate: Tue, {day} Oct 2026 10:00:00 +0000\nMessage-ID: <{mid}>\nMIME-Version: 1.0\nContent-Type: text/html; charset=utf-8\n\n<p>{words} one is here.</p><p>{words} two is here.</p><p>{words} three is here.</p><p>{FOOT1}</p><p>{FOOT2}</p>\n"
    )
    .replace('\n', "\r\n")
    .into_bytes()
}

fn bp_note(words: &str) -> String {
    format!(
        "---\ntitle: \"T\"\ndescription: \"stale\"\nvia: email\n---\n\n{words} one is here.\n\n{words} two is here.\n\n{words} three is here.\n\n{FOOT1}\n\n{FOOT2}\n"
    )
}

fn note_of(w: &World, key: &str, id: &str) -> String {
    let (r, _) = w.row(KIND, key, id).unwrap();
    w.env.read(r.note_path.as_deref().unwrap()).unwrap()
}

#[test]
fn capture_strips_a_footer_shared_with_an_earlier_message_and_leaves_unknown_senders() {
    let mut w = world(&[]);
    w.sources(HEATMAP);
    w.put(
        "new/m1",
        &bp_eml(
            "m1@plain.example",
            "hello@plain.example",
            "First",
            14,
            "Alpha",
        ),
    );
    w.put(
        "new/m2",
        &bp_eml(
            "m2@plain.example",
            "hello@plain.example",
            "Second",
            15,
            "Beta",
        ),
    );
    w.put(
        "new/u1",
        &bp_eml(
            "u1@else.example",
            "stranger@else.example",
            "Third",
            16,
            "Gamma",
        ),
    );
    w.track();
    let notes = [
        note_of(&w, "Newsbit", "m1@plain.example"),
        note_of(&w, "Newsbit", "m2@plain.example"),
    ];
    assert_eq!(
        notes.iter().filter(|t| t.contains(FOOT1)).count(),
        1,
        "{notes:?}"
    );
    assert!(notes.iter().all(|t| t.contains("three is here.")));
    let unknown = note_of(&w, UNKNOWN, "u1@else.example");
    assert!(unknown.contains(FOOT1) && unknown.contains(FOOT2));
    // Reconcile strips the earlier note without learning either message again.
    let o = w.reconcile(false);
    assert_eq!((n(&o, "bp_learned"), n(&o, "bp_stripped")), (0, 1));
    assert!(!note_of(&w, "Newsbit", "m1@plain.example").contains(FOOT2));
    assert!(note_of(&w, UNKNOWN, "u1@else.example").contains(FOOT1));
}

#[test]
fn reconcile_seeds_from_the_maildir_and_note_bodies_then_strips_once() {
    let a = bp_note("Alpha");
    let b = bp_note("Beta");
    let mut w = world(&[("Letters/a.md", a.clone()), ("Letters/b.md", b.clone())]);
    w.sources(HEATMAP);
    w.put(
        "processed/m1",
        &bp_eml(
            "m1@plain.example",
            "hello@plain.example",
            "First",
            14,
            "Alpha",
        ),
    );
    add_row(
        &w,
        KIND,
        "Newsbit",
        "m1@plain.example",
        TrackerOutcome::Note,
        Some("Letters/a.md"),
    );
    // m2's `.eml` is gone: its note body is learned instead.
    add_row(
        &w,
        KIND,
        "Newsbit",
        "m2@plain.example",
        TrackerOutcome::Note,
        Some("Letters/b.md"),
    );
    let bp = |o: &StepOutcome| {
        ["bp_learned", "bp_stripped", "bp_guarded", "bp_conflict"].map(|k| n(o, k))
    };
    let dry = w.reconcile(true);
    assert_eq!(bp(&dry), [2, 2, 0, 0]);
    assert_eq!(w.env.read("Letters/a.md").unwrap(), a);
    assert_eq!(w.env.read("Letters/b.md").unwrap(), b);
    {
        let db = w.env.state.lock().unwrap();
        assert!(db.mail_boilerplate_lines("Newsbit").unwrap().is_empty());
        assert!(
            !db.mail_boilerplate_seen("Newsbit", "m1@plain.example")
                .unwrap()
        );
    }
    let o = w.reconcile(false);
    assert_eq!(bp(&o), bp(&dry));
    for p in ["Letters/a.md", "Letters/b.md"] {
        let t = w.env.read(p).unwrap();
        assert!(
            !t.contains(FOOT1) && !t.contains(FOOT2) && t.contains("three is here."),
            "{t}"
        );
        assert!(!t.contains("stale"), "description recomputed: {t}");
    }
    let after = w.env.read("Letters/a.md").unwrap();
    let again = w.reconcile(false);
    assert_eq!(bp(&again), [0, 0, 0, 0]);
    assert_eq!(w.env.read("Letters/a.md").unwrap(), after);
}

#[test]
fn reconcile_drops_semicolon_free_css_and_recomputes_the_css_description() {
    let css = "@media screen and (max-width:600px){.x .y a{font-size: 9px}.w{margin: 0 auto}.v .u{border: 1px solid red}}@media (min-width:700px){.x{padding: 9px 9 9 9}.z .q{color: #333}}@media print{.k{display: none}.j{width: 100%}.i{height: 50px}}";
    let note = format!(
        "---\ntitle: \"T\"\ndescription: \"@media screen and (max-width:600px){{.x .y a{{font-size: 9px}}\"\nvia: email\n---\n\nFirst paragraph.\n\n{css}\n\nSecond paragraph.\n"
    );
    let w = world(&[("Letters/c.md", note)]);
    let o = w.reconcile(false);
    assert_eq!(
        (
            n(&o, "mail_recleaned_r2"),
            n(&o, "mail_description_repaired")
        ),
        (1, 1)
    );
    let t = w.env.read("Letters/c.md").unwrap();
    assert!(
        !t.contains("@media") && t.contains("Second paragraph."),
        "{t}"
    );
    let again = w.reconcile(false);
    assert_eq!(n(&again, "mail_recleaned_r2"), 0);
}

// ---- per-publication learning, RSS and label tiers (plan intake-removals-sources-rescan WP-5) --

const FEED: &str = "https://feed.example/feed";
const BLOG: &str = "[[blog]]\nname = \"Feed Pub\"\nlink = \"https://feed.example/feed\"\n";
const RSS_FOOT1: &str = "Thanks for reading Feed Pub, subscribe for more.";
const RSS_FOOT2: &str = "Share this post with a friend today.";

pub(super) fn label(publication: &str, line: &str, verdict: &str) -> cv_state::RemovalLabel {
    let verdict = match verdict {
        "keep" => cv_protocol::RemovalVerdict::Keep,
        _ => cv_protocol::RemovalVerdict::Delete,
    };
    cv_state::RemovalLabel {
        note_id: Some(1),
        publication: publication.into(),
        kind: "footer".into(),
        verdict,
        origin: cv_protocol::RemovalOrigin::Fold,
        line: line.into(),
        line_key: cv_ingest::boilerplate::line_key(line),
        at_ms: 1,
    }
}

pub(super) fn add_labels(w: &World, rows: &[cv_state::RemovalLabel]) {
    w.env
        .state
        .lock()
        .unwrap()
        .insert_removal_labels(rows)
        .unwrap();
}

fn rss_note(i: usize, top: bool) -> String {
    let top = if top {
        "%% cv-enrich %%\n> [!summary]\n> Thanks for reading Feed Pub, subscribe for more.\n\n%% /cv-enrich %%\n\n"
    } else {
        ""
    };
    // Body lines differ by a word, not a number: the masked key would make `Post 1 …` and
    // `Post 2 …` the same line.
    let w = ["alpha", "bravo", "charlie", "delta", "echo"][i];
    format!(
        "---\ntitle: \"P{i}\"\npublication: \"Feed Pub\"\npost-id: \"p{i}\"\n---\n{top}Post {w} opening paragraph words.\n\nPost {w} second paragraph words.\n\nPost {w} third paragraph words.\n\nPost {w} fourth paragraph words.\n\n{RSS_FOOT1}\n\n{RSS_FOOT2}\n"
    )
}

/// `n` RSS notes under `Blogs/` with their `blog` rows (note 0 carries an enriched top block).
fn rss_world(n: usize) -> World {
    let files: Vec<(String, String)> = (0..n)
        .map(|i| (format!("Blogs/p{i}.md"), rss_note(i, i == 0)))
        .collect();
    let refs: Vec<(&str, String)> = files.iter().map(|(p, t)| (p.as_str(), t.clone())).collect();
    let mut w = world(&refs);
    w.sources(BLOG);
    for (i, (p, _)) in files.iter().enumerate() {
        add_row(
            &w,
            "blog",
            FEED,
            &format!("p{i}"),
            TrackerOutcome::Line,
            Some(p),
        );
    }
    w
}

#[test]
fn reconcile_learns_rss_once_per_post_folds_recurring_footers_and_is_idempotent() {
    let w = rss_world(4);
    // A Keep label on one footer line for the publication: it stays in every body.
    add_labels(&w, &[label("Feed Pub", RSS_FOOT2, "keep")]);
    let o = w.reconcile(false);
    assert_eq!(n(&o, "bp_rss_learned"), 4);
    assert_eq!(n(&o, "bp_rss_folded"), 4);
    assert_eq!(n(&o, "bp_lines_folded"), 4);
    assert_eq!(n(&o, "bp_lines_vetoed"), 4);
    assert_eq!(n(&o, "bp_publications"), 1);
    assert_eq!(n(&o, "bp_label_unknown"), 0);
    for i in 0..4 {
        let t = w.env.read(&format!("Blogs/p{i}.md")).unwrap();
        let g = cv_ingest::enrich::fold_groups(cv_note::FrontmatterDoc::new(t.as_str()).body());
        assert_eq!(g.len(), 1, "{t}");
        assert_eq!(g[0].kind, Some(cv_ingest::enrich::SpanKind::Footer));
        assert_eq!(g[0].lines, [RSS_FOOT1]);
        assert!(t.contains(&format!("\n{RSS_FOOT2}\n")), "{t}");
        assert!(t.starts_with(&format!(
            "---\ntitle: \"P{i}\"\npublication: \"Feed Pub\"\n"
        )));
    }
    // The generated top block (which quotes the footer) is never learned or moved.
    let t0 = w.env.read("Blogs/p0.md").unwrap();
    assert!(t0.contains("%% cv-enrich %%\n> [!summary]\n> Thanks for reading"));
    // Re-run: nothing learned again, nothing written.
    let o = w.reconcile(false);
    assert_eq!((n(&o, "bp_rss_learned"), n(&o, "bp_rss_folded")), (0, 0));
    assert_eq!(w.env.read("Blogs/p0.md").unwrap(), t0);
}

#[test]
fn rss_capture_learns_once_and_folds_from_the_third_post_unless_kept() {
    let w = rss_world(0);
    let ctx = w.env.ctx();
    let cap = |i: usize| {
        crate::steps::reconcile_boilerplate::learn_and_fold_rss(
            &ctx,
            "Feed Pub",
            "Feed Pub",
            &format!("p{i}"),
            &rss_note(i, false),
        )
        .unwrap()
    };
    assert_eq!(cap(0), rss_note(0, false));
    assert_eq!(cap(1), rss_note(1, false));
    // The same post again is not learned twice: still 2 posts, nothing folded.
    assert_eq!(cap(1), rss_note(1, false));
    let third = cap(2);
    assert!(
        third.contains("> [!removed]-") && third.contains("kind=footer"),
        "{third}"
    );
    // Keep label: the line survives a capture that would fold it.
    add_labels(
        &w,
        &[
            label("Feed Pub", RSS_FOOT1, "keep"),
            label("Feed Pub", RSS_FOOT2, "keep"),
        ],
    );
    assert_eq!(cap(3), rss_note(3, false));
}

#[test]
fn mail_capture_keeps_a_keep_labelled_footer_line_and_strips_the_rest() {
    let mut w = world(&[]);
    w.sources(HEATMAP);
    add_labels(&w, &[label("Newsbit", FOOT1, "keep")]);
    w.put(
        "new/m1",
        &bp_eml(
            "m1@plain.example",
            "hello@plain.example",
            "First",
            14,
            "Alpha",
        ),
    );
    w.put(
        "new/m2",
        &bp_eml(
            "m2@plain.example",
            "hello@plain.example",
            "Second",
            15,
            "Beta",
        ),
    );
    w.track();
    let notes = [
        note_of(&w, "Newsbit", "m1@plain.example"),
        note_of(&w, "Newsbit", "m2@plain.example"),
    ];
    assert!(notes.iter().all(|t| t.contains(FOOT1)), "{notes:?}");
    assert_eq!(notes.iter().filter(|t| t.contains(FOOT2)).count(), 1);
    let o = w.reconcile(false);
    assert_eq!(n(&o, "bp_stripped"), 1);
    assert!(n(&o, "bp_lines_vetoed") >= 1);
    assert!(note_of(&w, "Newsbit", "m1@plain.example").contains(FOOT1));
    assert!(!note_of(&w, "Newsbit", "m1@plain.example").contains(FOOT2));
}

// ---- date-masked keys (plan abstract-removal-confidence-deletion WP-4) ------------------------

/// A note whose `publication` is missing (stale) gets no label tiers on the first reconcile (the
/// tiers run before the publication phase backfills it); the second applies the Delete recorded
/// on another date's header (masked key); a third writes nothing.
#[test]
fn stale_publication_note_gets_the_masked_delete_on_the_second_reconcile() {
    let header = "Example News AM edition for Tuesday 14 Oct 2026";
    let a = bp_note("Alpha").replacen("\n\nAlpha one", &format!("\n\n{header}\n\nAlpha one"), 1);
    let b = bp_note("Beta");
    let w = {
        let mut w = world(&[("Letters/a.md", a), ("Letters/b.md", b)]);
        w.sources(HEATMAP);
        w
    };
    for (id, p) in [
        ("m1@plain.example", "Letters/a.md"),
        ("m2@plain.example", "Letters/b.md"),
    ] {
        add_row(&w, KIND, "Newsbit", id, TrackerOutcome::Note, Some(p));
    }
    add_labels(
        &w,
        &[label(
            "Newsbit",
            "Example News AM edition for Friday 3 Jan 2025",
            "delete",
        )],
    );
    let o = w.reconcile(false);
    assert_eq!(n(&o, "bp_stripped"), 2);
    let t = w.env.read("Letters/a.md").unwrap();
    assert!(t.contains(header) && !t.contains(FOOT1), "{t}");
    assert!(
        t.contains("publication:"),
        "backfilled after the tiers: {t}"
    );
    let o = w.reconcile(false);
    assert_eq!((n(&o, "bp_stripped"), n(&o, "bp_lines_deleted")), (1, 1));
    let settled = w.env.read("Letters/a.md").unwrap();
    assert!(
        !settled.contains(header) && settled.contains("Alpha one is here."),
        "{settled}"
    );
    let o = w.reconcile(false);
    assert_eq!((n(&o, "bp_stripped"), n(&o, "bp_learned")), (0, 0));
    assert_eq!(w.env.read("Letters/a.md").unwrap(), settled);
}

// ---- one post by feed and by mail (plan mail-strip-double-count WP-1) -------------------------

/// One publication with a feed and a mail sender: both kinds share its learned set.
const BOTH: &str = "[[publication]]\nname = \"Both Pub\"\nfeeds = [\"https://feed.example/feed\"]\nfrom = [\"hello@plain.example\"]\n";
const BOTH_FOOT: &str = "You get this mail as a reader of Both Pub.";
/// The post's own lines at the two ends of the mail (the feed has them too), and its middle.
const POST_HEAD: [&str; 2] = [
    "The harbour opens at dawn.",
    "Boats leave before the bells.",
];
const POST_TAIL: &str = "Nobody waits for the last ferry.";

fn post_lines(middle: &str) -> Vec<String> {
    let mut v: Vec<String> = POST_HEAD.map(str::to_owned).to_vec();
    v.extend(["one", "two", "three", "four", "five"].map(|n| format!("{middle} passage {n}.")));
    v.push(POST_TAIL.to_owned());
    v
}

/// The feed's copy of the post. Its middle is worded unlike the mail's, so that a count of 2
/// makes only the mail's ends look recurring and the half-body guard cannot hide a wrong strip.
fn both_feed_note() -> String {
    format!(
        "---\ntitle: \"P\"\npublication: \"Both Pub\"\npost-id: \"p0\"\n---\n\n{}\n",
        post_lines("Feed").join("\n\n")
    )
}

pub(super) fn both_eml(mid: &str, day: u32, lines: &[String]) -> Vec<u8> {
    let html: String = lines.iter().map(|l| format!("<p>{l}</p>")).collect();
    format!(
        "From: Sender <hello@plain.example>\nSubject: Issue {mid}\nDate: Tue, {day} Oct 2026 10:00:00 +0000\nMessage-ID: <{mid}>\nMIME-Version: 1.0\nContent-Type: text/html; charset=utf-8\n\n{html}\n"
    )
    .replace('\n', "\r\n")
    .into_bytes()
}

fn both_mail_note(lines: &[String]) -> String {
    format!(
        "---\ntitle: \"T\"\nvia: email\n---\n\n{}\n",
        lines.join("\n\n")
    )
}

/// An issue that came by mail only: invented lines that differ by a word, then the footer.
fn issue(word: &str) -> Vec<String> {
    let mut v: Vec<String> = ["one", "two", "three", "four"]
        .map(|n| format!("{word} item {n}."))
        .to_vec();
    v.push(BOTH_FOOT.to_owned());
    v
}

/// Captures the feed's copy as the RSS step does: learned, tiers applied, row linked.
fn capture_feed(w: &World) {
    let note = both_feed_note();
    let got = crate::steps::reconcile_boilerplate::learn_and_fold_rss(
        &w.env.ctx(),
        "Both Pub",
        "Both Pub",
        "p0",
        &note,
    )
    .unwrap();
    assert_eq!(got, note);
    add_row(
        w,
        "blog",
        FEED,
        "p0",
        TrackerOutcome::Line,
        Some("Blogs/p0.md"),
    );
}

fn both_world(notes: &[(&str, String)]) -> World {
    let mut files = vec![("Blogs/p0.md", both_feed_note())];
    files.extend(notes.iter().cloned());
    let mut w = world(&files);
    w.sources(BOTH);
    w
}

#[test]
fn a_post_that_comes_by_feed_and_by_mail_stays_whole_in_either_order() {
    let id = "m1@plain.example";
    let post = post_lines("Mail");
    for feed_first in [true, false] {
        let w = both_world(&[]);
        if feed_first {
            capture_feed(&w);
        }
        w.put("new/m1", &both_eml(id, 14, &post));
        w.track();
        if !feed_first {
            capture_feed(&w);
        }
        let whole = post.join("\n\n");
        let captured = note_of(&w, "Both Pub", id);
        assert!(captured.contains(&whole), "{feed_first}: {captured}");
        for run in 0..2 {
            let o = w.reconcile(false);
            assert_eq!(
                ["bp_learned", "bp_rss_learned", "bp_stripped", "bp_guarded"].map(|k| n(&o, k)),
                [0; 4],
                "{feed_first} {run}"
            );
            let t = note_of(&w, "Both Pub", id);
            assert!(t.contains(&whole), "{feed_first} {run}: {t}");
        }
    }
}

#[test]
fn a_dry_run_on_an_unseeded_state_counts_the_feed_post_as_the_real_run_does() {
    let mut post = post_lines("Mail");
    post.push(BOTH_FOOT.to_owned());
    let mails = [
        ("a", post.clone()),
        ("b", issue("Bravo")),
        ("c", issue("Charlie")),
    ];
    let paths = mails.each_ref().map(|(k, _)| format!("Letters/{k}.md"));
    let notes: Vec<(&str, String)> = paths
        .iter()
        .zip(&mails)
        .map(|(p, (_, l))| (p.as_str(), both_mail_note(l)))
        .collect();
    let w = both_world(&notes);
    // The post's message is still saved; the other two are learned from their notes.
    w.put("processed/a", &both_eml("a@plain.example", 14, &post));
    for (p, (k, _)) in paths.iter().zip(&mails) {
        let id = format!("{k}@plain.example");
        add_row(&w, KIND, "Both Pub", &id, TrackerOutcome::Note, Some(p));
    }
    add_row(
        &w,
        "blog",
        FEED,
        "p0",
        TrackerOutcome::Line,
        Some("Blogs/p0.md"),
    );
    let bp = |o: &StepOutcome| {
        [
            "bp_learned",
            "bp_rss_learned",
            "bp_stripped",
            "bp_lines_stripped",
            "bp_guarded",
            "bp_rss_folded",
        ]
        .map(|k| n(o, k))
    };
    // Only the footer (three mails) goes; the post's own lines are at 2 (feed and mail).
    let dry = w.reconcile(true);
    assert_eq!(bp(&dry), [3, 1, 3, 3, 0, 0]);
    for (p, text) in &notes {
        assert_eq!(&w.env.read(p).unwrap(), text);
    }
    let real = w.reconcile(false);
    assert_eq!(bp(&real), bp(&dry));
    let read = || paths.each_ref().map(|p| w.env.read(p).unwrap());
    let after = read();
    assert!(
        after[0].contains(&post_lines("Mail").join("\n\n")),
        "{}",
        after[0]
    );
    assert!(after.iter().all(|t| !t.contains(BOTH_FOOT)), "{after:?}");
    assert_eq!(bp(&w.reconcile(false)), [0; 6]);
    assert_eq!(read(), after);
}

#[test]
fn a_footer_goes_once_three_learned_items_of_a_publication_with_a_feed_had_it() {
    let w = both_world(&[]);
    capture_feed(&w);
    let ids = ["m1", "m2", "m3"].map(|m| format!("{m}@plain.example"));
    for (i, word) in ["Alpha", "Bravo", "Charlie"].into_iter().enumerate() {
        let day = 14 + u32::try_from(i).unwrap();
        w.put(&format!("new/m{i}"), &both_eml(&ids[i], day, &issue(word)));
        w.track();
        let has_foot = note_of(&w, "Both Pub", &ids[i]).contains(BOTH_FOOT);
        assert_eq!(has_foot, i < 2, "issue {i}");
    }
    let o = w.reconcile(false);
    assert_eq!((n(&o, "bp_learned"), n(&o, "bp_stripped")), (0, 2));
    for id in &ids {
        let t = note_of(&w, "Both Pub", id);
        assert!(!t.contains(BOTH_FOOT) && t.contains("item four."), "{t}");
    }
}
