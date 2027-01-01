//! WP-8 `track_blogs` tests: a synthetic temp vault, a temp `state.db` and a local feed server
//! (never the network, never the live vault, never env vars).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use cv_actions::{Action, ConfigSet, ResourceSpec, Step};
use cv_protocol::TrackerOutcome;
use cv_testkit::{MockHttp, Reply};
use cv_vault::test_support::LiveFixture;
use serde_json::{Value, json};

use super::super::hook;
use super::KIND;
use crate::steps::testkit::{ActionBuilder, StepEnv};
use crate::steps::{StepError, StepOutcome};
use crate::steps::{execute, validate};

/// Path → replies, answered in turn, the last one repeating; swappable between runs.
type Routes = Arc<Mutex<Vec<(&'static str, Vec<Reply>)>>>;

struct World {
    env: StepEnv,
    rt: tokio::runtime::Runtime,
    vault: PathBuf,
    base: String,
    routes: Routes,
    http: MockHttp,
}

impl std::ops::Deref for World {
    type Target = StepEnv;
    fn deref(&self) -> &StepEnv {
        &self.env
    }
}

const CAPTURES: &str = "[periods.day]\nfolder = \"daily\"\nformat = \"YYYY-MM-DD\"\n";
const KINDS: &str =
    "[kinds.blog]\nlabel = \"Blog\"\ntags = [\"blog\"]\nfolder = \"{period.day}\"\n";

/// One RSS item: (slug, full body?).
fn rss(items: &[(&str, bool)]) -> String {
    let body: String = items
        .iter()
        .map(|(s, full)| {
            let content = if *full {
                format!("<content:encoded><![CDATA[<p>Body of {s} here</p>]]></content:encoded>")
            } else {
                String::new()
            };
            format!(
                "<item><title>Post {s}</title><link>{}/p/{s}</link><dc:creator>Ann</dc:creator><pubDate>Tue, 14 Oct 2026 10:00:00 +0000</pubDate><description>About {s}</description>{content}</item>",
                base()
            )
        })
        .collect();
    format!("<rss><channel><title>B</title>{body}</channel></rss>")
}

fn post_url(s: &str) -> String {
    format!("{}/p/{s}", base())
}

thread_local! {
    /// This test's local server base URL: post links (and so Substack probes) hit the same server.
    static BASE: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

fn base() -> String {
    BASE.with(|b| b.borrow().clone())
}

/// `sources` rows as (name, path, extra toml). `BASE` in `files` is the server base URL.
fn world(files: &[(&str, &str)], pipelines: &str, rows: &[(&str, &str, &str)]) -> World {
    world_src(files, pipelines, |base| {
        rows.iter()
            .map(|(name, path, extra)| {
                let link = if path.starts_with('/') {
                    format!("{base}{path}")
                } else {
                    (*path).to_owned()
                };
                format!("[[blog]]\nname = \"{name}\"\nlink = \"{link}\"\n{extra}\n")
            })
            .collect()
    })
}

/// [`world`] with the whole `sources.toml` built from the server base URL.
fn world_src(
    files: &[(&str, &str)],
    pipelines: &str,
    sources: impl FnOnce(&str) -> String,
) -> World {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let routes: Routes = Arc::new(Mutex::new(Vec::new()));
    let table = Arc::clone(&routes);
    let http = MockHttp::start(move |req| {
        let mut routes = table.lock().unwrap();
        match routes.iter_mut().find(|(p, _)| req.target == *p) {
            Some((_, r)) if r.len() > 1 => r.remove(0),
            Some((_, r)) => r[0].clone(),
            None => Reply::new(404, Vec::new()),
        }
    });
    let base = http.url();
    BASE.with(|b| b.borrow_mut().clone_from(&base));
    let fx = LiveFixture::new(files.iter().map(|(p, t)| (*p, t.replace("BASE", &base))));
    let sources = sources(&base);
    let files = BTreeMap::from([
        ("pipelines.toml".to_owned(), Some(pipelines.to_owned())),
        ("sources.toml".to_owned(), Some(sources)),
        ("captures.toml".to_owned(), Some(CAPTURES.to_owned())),
        ("kinds.toml".to_owned(), Some(KINDS.to_owned())),
    ]);
    let mut config = ConfigSet::new();
    config.reload(&files, &crate::steps::validate);
    World {
        vault: fx.vault.clone(),
        env: StepEnv::new(fx, config, action()),
        rt,
        base,
        routes,
        http,
    }
}

fn set(w: &World, path: &'static str, status: u16, body: String) {
    set_replies(w, path, vec![Reply::new(status, body)]);
}

fn set_replies(w: &World, path: &'static str, replies: Vec<Reply>) {
    let mut r = w.routes.lock().unwrap();
    r.retain(|(p, _)| *p != path);
    r.push((path, replies));
}

fn step(src: &str) -> Step {
    let t: toml::Table = format!("type = \"track_blogs\"\n{src}").parse().unwrap();
    Step::from_table(t).unwrap()
}

fn action() -> Action {
    ActionBuilder::new("track-blogs", vec![], ResourceSpec::default()).build()
}

fn run(w: &World) -> Result<StepOutcome, StepError> {
    let _rt = w.rt.enter();
    execute(&step(""), &mut w.ctx())
}

fn today() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

fn daily(w: &World) -> String {
    std::fs::read_to_string(w.vault.join(format!("daily/{}.md", today()))).unwrap_or_default()
}

fn note(w: &World, slug: &str) -> Option<String> {
    std::fs::read_to_string(w.vault.join(format!("daily/{}/Post {slug}.md", today()))).ok()
}

fn outcome(w: &World, key: &str, s: &str) -> Option<TrackerOutcome> {
    w.state
        .lock()
        .unwrap()
        .tracker_item(KIND, key, &post_url(s))
        .unwrap()
        .map(|r| r.outcome)
}

fn n(o: &StepOutcome, k: &str) -> Value {
    o.vars[k].clone()
}

const ON: &str = "[blogs]\nenabled = true\nautomatable_window = 2\n";

#[test]
fn params_validate() {
    let c = ConfigSet::new();
    assert!(validate(&step(""), &c).is_ok());
    assert!(validate(&step("nope = 1"), &c).is_err());
}

#[test]
fn snippet_posts_become_lines_and_rerun_is_a_noop() {
    let w = world(&[], ON, &[("Snip", "/a", "body = \"snippet\"")]);
    set(&w, "/a", 200, rss(&[("b", true), ("a", true)]));
    let o = run(&w).unwrap();
    assert_eq!(n(&o, "sources"), json!(1));
    assert_eq!(n(&o, "new"), json!(2));
    assert_eq!(n(&o, "lines"), json!(2));
    assert_eq!(n(&o, "notes"), json!(0));
    let d = daily(&w);
    assert!(d.contains(&format!("- [ ] [Post a]({}) — Snip", post_url("a"))));
    assert!(d.find(&post_url("a")).unwrap() < d.find(&post_url("b")).unwrap());
    let key = format!("{}/a", w.base);
    assert_eq!(outcome(&w, &key, "a"), Some(TrackerOutcome::Line));
    let o = run(&w).unwrap();
    assert_eq!(n(&o, "new"), json!(0));
    assert_eq!(daily(&w), d);
}

#[test]
fn rows_record_body_word_count_and_source_name() {
    let w = world(&[], ON, &[("Mix", "/a", "")]);
    set(&w, "/a", 200, rss(&[("b", false), ("a", true)]));
    run(&w).unwrap();
    let key = format!("{}/a", w.base);
    let row = |s: &str| {
        w.state
            .lock()
            .unwrap()
            .tracker_item(KIND, &key, &post_url(s))
            .unwrap()
            .unwrap()
    };
    let (a, b) = (row("a"), row("b"));
    assert_eq!(a.word_count, Some(4), "\"Body of a here\"");
    assert_eq!(b.word_count, None, "no body → no word count");
    assert_eq!(a.source_name.as_deref(), Some("Mix"));
    assert_eq!(b.source_name.as_deref(), Some("Mix"));
    assert_eq!((a.duration_s, b.duration_s), (None, None));
}

#[test]
fn recorded_posts_backfill_null_word_count_of_line_and_note_rows_only() {
    let w = world(&[], ON, &[("Mix", "/a", "")]);
    set(&w, "/a", 200, rss(&[("d", true), ("c", true), ("a", true)]));
    let key = format!("{}/a", w.base);
    let mk = |s: &str, outcome: TrackerOutcome, wc: Option<i64>| cv_state::TrackerItem {
        source_kind: KIND.into(),
        source_key: key.clone(),
        item_id: post_url(s),
        title: String::new(),
        url: post_url(s),
        first_seen_ms: 0,
        day: "2026-10-16".into(),
        outcome,
        score: None,
        full_body: Some(true),
        note_path: None,
        source_name: None,
        duration_s: None,
        word_count: wc,
        access: None,
        complete: None,
        full_word_count: None,
    };
    {
        let mut s = w.state.lock().unwrap();
        for it in [
            mk("a", TrackerOutcome::Line, None),
            mk("c", TrackerOutcome::Note, Some(99)),
            mk("d", TrackerOutcome::Skipped, None),
        ] {
            assert!(s.insert_tracker_item(&it).unwrap());
        }
    }
    let o = run(&w).unwrap();
    assert_eq!(n(&o, "new"), json!(0), "backfill never counts as an item");
    assert_eq!(n(&o, "lines"), json!(0));
    assert_eq!(n(&o, "notes"), json!(0));
    let row = |s: &str| {
        w.state
            .lock()
            .unwrap()
            .tracker_item(KIND, &key, &post_url(s))
            .unwrap()
            .unwrap()
    };
    assert_eq!(row("a").word_count, Some(4), "null → filled");
    assert_eq!(row("c").word_count, Some(99), "non-null untouched");
    assert_eq!(row("d").word_count, None, "skipped rows untouched");
    assert_eq!(row("a").duration_s, None);
}

#[test]
fn full_source_post_becomes_a_linted_filed_blog_note() {
    let w = world(
        &[],
        ON,
        &[("Full", "/a", "body = \"full\"\ntags = [\"research\"]")],
    );
    set(&w, "/a", 200, rss(&[("x", true)]));
    let o = run(&w).unwrap();
    assert_eq!(n(&o, "notes"), json!(1));
    assert_eq!(n(&o, "lines"), json!(0));
    assert!(daily(&w).is_empty());
    let t = note(&w, "x").expect("note");
    let keys: Vec<&str> = t
        .lines()
        .skip(1)
        .take_while(|l| *l != "---")
        .filter(|l| !l.starts_with(' '))
        .map(|l| l.split(':').next().unwrap())
        .collect();
    // Lint appends its modified stamp (as on a filed blog note); the clipper keys keep order.
    assert_eq!(keys.last(), Some(&"updated"));
    assert_eq!(
        keys[..keys.len() - 1],
        [
            "title",
            "source",
            "post-id",
            "author",
            "publication",
            "published",
            "created",
            "description",
            "word-count",
            "access",
            "tags",
            "read"
        ]
    );
    assert!(t.contains("tags:\n  - blog\n  - research\n"), "{t}");
    assert!(t.contains("read: false"));
    assert!(
        t.contains("author:\n  - \"[[Ann]]\"\npublication: \"Full\"\n"),
        "{t}"
    );
    // Lint recomputed the word count from the Markdown body ("Body of x here").
    assert!(t.contains("word-count: 4"), "{t}");
    let key = format!("{}/a", w.base);
    assert_eq!(outcome(&w, &key, "x"), Some(TrackerOutcome::Note));
    // Round-5 WP-11: the row carries the captured note's vault-relative path.
    let row = w
        .state
        .lock()
        .unwrap()
        .tracker_item(KIND, &key, &post_url("x"))
        .unwrap()
        .unwrap();
    assert_eq!(
        row.note_path.as_deref(),
        Some(format!("daily/{}/Post x.md", today()).as_str())
    );
    let o = run(&w).unwrap();
    assert_eq!(n(&o, "new"), json!(0));
}

#[test]
fn auto_source_becomes_automatable_after_window_full_posts_across_restarts() {
    let w = world(&[], ON, &[("Auto", "/a", "")]);
    set(&w, "/a", 200, rss(&[("p2", true), ("p1", true)]));
    // Window 2: p1 and p2 have no prior evidence window → lines.
    let o = run(&w).unwrap();
    assert_eq!(n(&o, "lines"), json!(2));
    // A fresh StepCtx (new run) sees the persisted evidence: p3 becomes a note.
    set(
        &w,
        "/a",
        200,
        rss(&[("p3", true), ("p2", true), ("p1", true)]),
    );
    let o = run(&w).unwrap();
    assert_eq!(n(&o, "notes"), json!(1));
    assert!(note(&w, "p3").is_some());
    // A snippet-only post breaks the window: line, and the next full post is a line too.
    set(
        &w,
        "/a",
        200,
        rss(&[("p5", true), ("p4", false), ("p3", true)]),
    );
    let o = run(&w).unwrap();
    assert_eq!(n(&o, "lines"), json!(2));
    assert_eq!(n(&o, "notes"), json!(0));
}

#[test]
fn interrupted_note_write_replays_as_record_only() {
    let w = world(&[], ON, &[("Full", "/a", "body = \"full\"")]);
    set(&w, "/a", 200, rss(&[("x", true)]));
    hook::fail_after(Some(1));
    assert!(run(&w).is_err());
    hook::fail_after(None);
    let before = note(&w, "x").expect("note written before the crash");
    let key = format!("{}/a", w.base);
    assert_eq!(outcome(&w, &key, "x"), None);
    let o = run(&w).unwrap();
    assert_eq!(n(&o, "notes"), json!(0));
    assert_eq!(outcome(&w, &key, "x"), Some(TrackerOutcome::Note));
    assert_eq!(note(&w, "x").unwrap(), before);
    let day = w.vault.join(format!("daily/{}", today()));
    assert_eq!(std::fs::read_dir(day).unwrap().count(), 1);
}

#[test]
fn one_feed_failing_counts_all_failing_defers() {
    let rows = [("A", "/a", ""), ("B", "/b", "")];
    let w = world(&[], ON, &rows);
    set(&w, "/a", 200, rss(&[("a", false)]));
    set(&w, "/b", 503, String::new());
    let o = run(&w).unwrap();
    assert_eq!(n(&o, "sources"), json!(2));
    assert_eq!(n(&o, "failed"), json!(1));
    assert_eq!(n(&o, "lines"), json!(1));

    let w = world(&[], ON, &rows);
    set(&w, "/a", 503, String::new());
    set(&w, "/b", 502, String::new());
    match run(&w) {
        Err(StepError::Deferred { service, .. }) => {
            assert_eq!(service.as_deref(), Some(super::SERVICE));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn invalid_and_excluded_rows_do_not_fail_the_run() {
    let rows = [
        ("A", "/a", ""),
        ("Bad", "ftp://nope", ""),
        ("Scrape", "/s", "method = \"scrape\""),
        ("Skip", "/k", "priority = \"skip\""),
    ];
    let w = world(&[], ON, &rows);
    set(&w, "/a", 200, rss(&[("a", false)]));
    let o = run(&w).unwrap();
    assert_eq!(n(&o, "invalid"), json!(2));
    assert_eq!(n(&o, "sources"), json!(1));
    assert_eq!(n(&o, "lines"), json!(1));
}

#[test]
fn disabled_pipeline_does_nothing() {
    let w = world(&[], "", &[("A", "/a", "")]);
    let o = run(&w).unwrap();
    assert_eq!(n(&o, "disabled"), json!(true));
    assert!(daily(&w).is_empty());
}

/// One full-body RSS item titled `title` whose body embeds the image at `img`.
fn rss_with_image(title: &str, img: &str) -> String {
    format!(
        "<rss><channel><title>B</title><item><title>{title}</title><link>{}/p/i</link><dc:creator>Ann</dc:creator><pubDate>Tue, 14 Oct 2026 10:00:00 +0000</pubDate><description>About</description><content:encoded><![CDATA[<p>Look</p><p><img src=\"{img}\" alt=\"pic\"></p>]]></content:encoded></item></channel></rss>",
        base()
    )
}

const SVG: &str = "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"1\" height=\"1\"></svg>";

#[test]
fn full_body_capture_is_title_named_tag_normalized_and_localized_inline() {
    let w = world(
        &[],
        ON,
        &[(
            "Full",
            "/a",
            "body = \"full\"\ntags = [\"#a #b\", \"a, c\"]",
        )],
    );
    let img = format!("{}/img.svg", w.base);
    set(&w, "/a", 200, rss_with_image("Why: Rust? #1", &img));
    set(&w, "/img.svg", 200, SVG.to_owned());
    let o = run(&w).unwrap();
    assert_eq!(n(&o, "notes"), json!(1));
    assert_eq!(n(&o, "localize_failed"), json!(0));
    let path = w.vault.join(format!("daily/{}/Why Rust 1.md", today()));
    let t = std::fs::read_to_string(&path).expect("title-named note");
    assert!(t.contains("tags:\n  - blog\n  - a\n  - b\n  - c\n"), "{t}");
    assert!(!t.contains(&img), "{t}");
    assert!(t.contains("_MD5.svg"), "{t}");
}

#[test]
fn image_404_keeps_the_remote_ref_and_still_captures() {
    let w = world(&[], ON, &[("Full", "/a", "body = \"full\"")]);
    let img = format!("{}/gone.png", w.base);
    set(&w, "/a", 200, rss_with_image("Gone", &img));
    let o = run(&w).unwrap();
    assert_eq!(n(&o, "notes"), json!(1));
    let t =
        std::fs::read_to_string(w.vault.join(format!("daily/{}/Gone.md", today()))).expect("note");
    assert!(t.contains(&img), "{t}");
    let key = format!("{}/a", w.base);
    assert_eq!(outcome(&w, &key, "i"), Some(TrackerOutcome::Note));
}

// ---- access / completeness (plan auto-intake-sprint WP-2) ------------------------------------

fn item(w: &World, s: &str) -> cv_state::TrackerItem {
    let key = format!("{}/a", w.base);
    w.state
        .lock()
        .unwrap()
        .tracker_item(KIND, &key, &post_url(s))
        .unwrap()
        .expect("row")
}

fn status(w: &World, s: &str) -> Option<char> {
    let key = format!("{}/a", w.base);
    w.state
        .lock()
        .unwrap()
        .tracker_item_status(KIND, &key, &post_url(s))
        .unwrap()
        .expect("row")
}

fn probe(audience: &str, wordcount: u32) -> String {
    format!(r#"{{"id":7,"audience":"{audience}","wordcount":{wordcount},"title":"t"}}"#)
}

const FULL: &str = "body = \"full\"";

#[test]
fn free_probed_post_is_complete_and_auto_done() {
    let w = world(&[], ON, &[("Full", "/a", FULL)]);
    set(&w, "/a", 200, rss(&[("x", true)]));
    set(&w, "/api/v1/posts/x", 200, probe("everyone", 4));
    let o = run(&w).unwrap();
    assert_eq!(n(&o, "notes"), json!(1));
    assert_eq!(n(&o, "probe_failed"), json!(0));
    let t = note(&w, "x").expect("note");
    assert!(t.contains("access: free\ncomplete: true\n"), "{t}");
    let r = item(&w, "x");
    assert_eq!(
        (r.access.as_deref(), r.complete, r.full_word_count),
        (Some("free"), Some(true), Some(4))
    );
    assert_eq!(status(&w, "x"), Some('x'));
}

/// A `[[publication]]` record `name` on feed `/a` with `extra` keys.
fn pub_world(name: &str, extra: &str) -> World {
    world_src(&[], ON, |base| {
        format!("[[publication]]\nname = \"{name}\"\nfeeds = [\"{base}/a\"]\n{extra}\n")
    })
}

/// A paid subscription (`tier = "paid"`, plan intake-stage-jobs WP-6): the paid post stays open.
#[test]
fn paid_probed_post_is_incomplete_and_stays_open() {
    let w = pub_world("Full", "body = \"full\"\ntier = \"paid\"");
    set(&w, "/a", 200, rss(&[("x", true)]));
    set(&w, "/api/v1/posts/x", 200, probe("only_paid", 40));
    run(&w).unwrap();
    let t = note(&w, "x").expect("note");
    assert!(t.contains("access: paid\ncomplete: false\n"), "{t}");
    let r = item(&w, "x");
    assert_eq!(
        (r.access.as_deref(), r.complete),
        (Some("paid"), Some(false))
    );
    assert_eq!(status(&w, "x"), None);
}

#[test]
fn failed_probe_records_unknown_and_still_writes_the_note() {
    let w = world(&[], ON, &[("Full", "/a", FULL)]);
    set(&w, "/a", 200, rss(&[("x", true)]));
    set(&w, "/api/v1/posts/x", 500, String::new());
    let o = run(&w).unwrap();
    assert_eq!(n(&o, "probe_failed"), json!(1));
    assert_eq!(n(&o, "notes"), json!(1));
    let t = note(&w, "x").expect("note");
    assert!(
        t.contains("access: unknown\n") && !t.contains("complete:"),
        "{t}"
    );
    let r = item(&w, "x");
    assert_eq!((r.access.as_deref(), r.complete), (Some("unknown"), None));
    assert_eq!(status(&w, "x"), None);
}

#[test]
fn non_p_post_url_is_not_probed_and_complete_with_a_body() {
    let w = world(&[], ON, &[("Full", "/a", FULL)]);
    // A probe would 404 (no route) and count as failed; none must be made.
    let feed = rss(&[("x", true)]).replace("/p/x<", "/2026/x<");
    set(&w, "/a", 200, feed);
    let o = run(&w).unwrap();
    assert_eq!(n(&o, "probe_failed"), json!(0));
    assert_eq!(n(&o, "notes"), json!(1));
    let key = format!("{}/a", w.base);
    let rows = w
        .state
        .lock()
        .unwrap()
        .tracker_items_for_source(KIND, &key, 10)
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0].access.as_deref(), rows[0].complete),
        (None, Some(true))
    );
}

#[test]
fn paywall_marker_marks_a_free_post_incomplete() {
    let extra = "body = \"full\"\npaywall_markers = [\"BODY OF X\"]";
    let w = world(&[], ON, &[("Full", "/a", extra)]);
    set(&w, "/a", 200, rss(&[("x", true)]));
    set(&w, "/api/v1/posts/x", 200, probe("everyone", 4));
    run(&w).unwrap();
    let r = item(&w, "x");
    assert_eq!(
        (r.access.as_deref(), r.complete),
        (Some("free"), Some(false))
    );
    assert_eq!(status(&w, "x"), None);
}

#[test]
fn paid_line_outcome_carries_access_and_is_never_auto_done() {
    // A paid subscription (plan intake-stage-jobs WP-6); with the default tier it would close.
    let w = pub_world("Auto", "tier = \"paid\"");
    set(&w, "/a", 200, rss(&[("x", true)]));
    set(&w, "/api/v1/posts/x", 200, probe("only_paid", 4));
    let o = run(&w).unwrap();
    assert_eq!(n(&o, "lines"), json!(1));
    let r = item(&w, "x");
    assert_eq!(r.outcome, TrackerOutcome::Line);
    assert_eq!(r.access.as_deref(), Some("paid"));
    assert_eq!(status(&w, "x"), None);
}

// ---- supersede engine (plan auto-intake-sprint WP-3) ----------------------------------------

#[test]
fn canonical_url_match_with_a_different_raw_source_is_not_captured_again() {
    let files = [(
        "notes/old.md",
        "---\nsource: BASE/p/x/?utm_source=rss\naccess: free\ncomplete: true\n---\n\nBody of x here\n",
    )];
    let w = world(&files, ON, &[("Full", "/a", FULL)]);
    set(&w, "/a", 200, rss(&[("x", true)]));
    let o = run(&w).unwrap();
    assert_eq!((n(&o, "new"), n(&o, "notes")), (json!(0), json!(0)));
    assert!(note(&w, "x").is_none());
    let r = item(&w, "x");
    assert_eq!(r.outcome, TrackerOutcome::Skipped);
    assert_eq!(
        (r.access.as_deref(), r.complete),
        (Some("free"), Some(true))
    );
    assert!(
        w.read("notes/old.md")
            .unwrap()
            .ends_with("\nBody of x here\n")
    );
}

#[test]
fn clipped_note_without_complete_is_kept_against_a_complete_feed_body() {
    let files = [(
        "notes/clip.md",
        "---\nsource: BASE/two\n---\n\nMy own highlights and annotations of this article\n",
    )];
    let w = world(&files, ON, &[("Full", "/a", FULL)]);
    let feed = format!(
        "<rss><channel><title>B</title><item><title>Two</title><link>{}/two</link><description>d</description><content:encoded><![CDATA[<p>The feed delivered a completely different full body text</p>]]></content:encoded></item></channel></rss>",
        w.base
    );
    set(&w, "/a", 200, feed);
    let before = w.read("notes/clip.md").unwrap();
    let o = run(&w).unwrap();
    assert_eq!(n(&o, "notes"), json!(0));
    assert_eq!(w.read("notes/clip.md").unwrap(), before);
    assert!(!w.fx.root().join("superseded").exists());
}

#[test]
fn blog_note_publication_prefers_the_rows_short() {
    let w = world(
        &[],
        ON,
        &[("Full", "/a", "body = \"full\"\nshort = \"FB\"")],
    );
    set(&w, "/a", 200, rss(&[("x", true)]));
    run(&w).unwrap();
    let t = note(&w, "x").expect("note");
    assert!(t.contains("publication: \"FB\"\n"), "{t}");
}

/// Plan intake-stage-jobs WP-4: a new full-body note starts no `intake-enrich`; its stages are
/// admitted on its final path after its row is recorded (the inline localize/lint stay the fast
/// path); a re-run, which finds the note, admits nothing more.
#[test]
fn new_blog_note_is_admitted_after_its_row_and_starts_no_enrich() {
    let w = world(
        &[],
        ON,
        &[("Full", "/a", "body = \"full\"\ntags = [\"research\"]")],
    );
    set(&w, "/a", 200, rss(&[("x", true)]));
    // The fixture writer's ids are in memory; bind the capture path in `state.db` up front, as
    // the daemon's writer does on the admission's bind.
    let p = format!("daily/{}/Post x.md", today());
    w.state.lock().unwrap().note_id_bind(&p).unwrap();
    let rec = RowFirst::new(&w, "x");
    let _rt = w.rt.enter();
    let mut ctx = w.ctx();
    ctx.children = &rec;
    ctx.admitter = &rec;
    let o = execute(&step(""), &mut ctx).unwrap();
    assert_eq!(o.output_paths, std::slice::from_ref(&p), "{o:?}");
    let calls = rec.calls();
    assert!(!calls.is_empty(), "the new note is admitted");
    assert!(
        calls.iter().all(|c| c == &format!("admit+row:{p}")),
        "{calls:?}"
    );
    let n = calls.len();
    execute(&step(""), &mut ctx).unwrap();
    assert_eq!(rec.calls().len(), n);
}

/// Plan intake-stage-jobs WP-4: an RSS in-place replacement (a fuller body for an existing
/// incomplete note, not dated today) admits the survivor after the row is recorded.
#[test]
fn rss_in_place_replacement_admits_the_survivor() {
    let files = [(
        "notes/old.md",
        "---\nsource: BASE/p/x\naccess: free\ncomplete: false\n---\n\nBody of\n",
    )];
    let w = world(&files, ON, &[("Full", "/a", FULL)]);
    set(&w, "/a", 200, rss(&[("x", true)]));
    w.state
        .lock()
        .unwrap()
        .note_id_bind("notes/old.md")
        .unwrap();
    let rec = RowFirst::new(&w, "x");
    let _rt = w.rt.enter();
    let mut ctx = w.ctx();
    ctx.children = &rec;
    ctx.admitter = &rec;
    let o = execute(&step(""), &mut ctx).unwrap();
    assert_eq!(o.output_paths, ["notes/old.md"], "{o:?}");
    assert!(w.read("notes/old.md").unwrap().contains("Body of x here"));
    let calls = rec.calls();
    assert!(!calls.is_empty(), "the survivor is admitted");
    assert!(
        calls.iter().all(|c| c == "admit+row:notes/old.md"),
        "{calls:?}"
    );
}

/// Records `admit+row:path` (the post's blog row recorded at admission) or `admit-norow:path`;
/// any child spawn is recorded as `child:action`.
struct RowFirst<'a> {
    state: &'a std::sync::Mutex<cv_state::StateDb>,
    key: String,
    item: String,
    calls: Mutex<Vec<String>>,
}

impl<'a> RowFirst<'a> {
    fn new(w: &'a World, slug: &str) -> Self {
        Self {
            state: &w.state,
            key: format!("{}/a", w.base),
            item: post_url(slug),
            calls: Mutex::default(),
        }
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl crate::steps::ChildSpawner for RowFirst<'_> {
    fn spawn_child(&self, id: &str, _: serde_json::Map<String, Value>) -> Result<String, String> {
        self.calls.lock().unwrap().push(format!("child:{id}"));
        Ok("job".into())
    }

    fn spawn_child_at(
        &self,
        id: &str,
        _: serde_json::Map<String, Value>,
        _: &str,
    ) -> Result<String, String> {
        self.calls.lock().unwrap().push(format!("child:{id}"));
        Ok("job".into())
    }
}

impl crate::steps::StageAdmitter for RowFirst<'_> {
    fn admit_stage(
        &self,
        _: &str,
        path: &str,
        _: serde_json::Map<String, Value>,
    ) -> Result<crate::steps::Admission, String> {
        let row = self
            .state
            .lock()
            .unwrap()
            .tracker_item(KIND, &self.key, &self.item)
            .unwrap()
            .is_some();
        let tag = if row { "admit+row" } else { "admit-norow" };
        self.calls.lock().unwrap().push(format!("{tag}:{path}"));
        Ok(crate::steps::Admission::Inserted("stage".into()))
    }
}

// ---- publication-scoped identity (plan sources-publication-model WP-3) ----------------------

/// The `Full` record also owns `custom.example` (its custom domain); `Beta` is another
/// publication carrying a cross-post under the same slug.
const THREE_HOSTS: &str = "body = \"full\"\n[[newsletter]]\nname = \"Full\"\nhosts = [\"custom.example\"]\n[[newsletter]]\nname = \"Beta\"\nhosts = [\"beta.example\"]";

#[test]
fn mail_then_rss_custom_domain_copy_is_not_captured_again_and_the_cross_post_stays() {
    let mail = "---\nsource: https://www.custom.example/p/x\nvia: email\naccess: free\ncomplete: true\n---\n\nBody of x here\n";
    let cross =
        "---\nsource: https://beta.example/p/x\nvia: rss\ncomplete: true\n---\n\nBody of x here\n";
    let files = [("notes/mail.md", mail), ("notes/cross.md", cross)];
    let w = world(&files, ON, &[("Full", "/a", THREE_HOSTS)]);
    set(&w, "/a", 200, rss(&[("x", true)]));
    let o = run(&w).unwrap();
    assert_eq!((n(&o, "new"), n(&o, "notes")), (json!(0), json!(0)));
    assert!(note(&w, "x").is_none(), "no second note");
    assert_eq!(w.read("notes/mail.md").unwrap(), mail);
    assert_eq!(w.read("notes/cross.md").unwrap(), cross);
    assert_eq!(item(&w, "x").complete, Some(true));
}

#[test]
fn a_new_post_contained_in_an_existing_note_records_against_it_and_writes_nothing() {
    let body = "Seven quiet wizards boxed the old pickled plums for the long winter market while the river ran past the mill and the town bells rang out over the frozen square at dawn";
    let existing = format!(
        "---\nsource: BASE/letters/m1\nvia: email\nauthor:\n  - \"[[Ann]]\"\naccess: free\ncomplete: true\n---\n\n{body}\n"
    );
    let w = world(
        &[("notes/m.md", existing.as_str())],
        ON,
        &[("Full", "/a", FULL)],
    );
    let feed = format!(
        "<rss><channel><title>B</title><item><title>Post y</title><link>{}/p/y</link><dc:creator>Ann</dc:creator><pubDate>Tue, 14 Oct 2026 10:00:00 +0000</pubDate><description>d</description><content:encoded><![CDATA[<p>{body}</p>]]></content:encoded></item></channel></rss>",
        w.base
    );
    set(&w, "/a", 200, feed);
    set(&w, "/api/v1/posts/y", 200, probe("everyone", 40));
    let o = run(&w).unwrap();
    assert_eq!(n(&o, "notes"), json!(0));
    assert!(
        note(&w, "y").is_none(),
        "the contained post wrote no second note"
    );
    let r = item(&w, "y");
    assert_eq!(
        (r.outcome, r.note_path.as_deref(), r.complete),
        (TrackerOutcome::Note, Some("notes/m.md"), Some(true))
    );
    assert_eq!(status(&w, "y"), Some('x'));
}

#[test]
fn a_new_post_with_a_two_word_body_gets_its_own_open_note() {
    let existing = "---\nsource: BASE/p/m1\nvia: email\nauthor:\n  - \"[[Ann]]\"\naccess: free\ncomplete: true\n---\n\nSeven quiet wizards read the old letters once more by the river\n";
    let w = world(&[("notes/m.md", existing)], ON, &[("Full", "/a", FULL)]);
    let feed = rss(&[("y", true)]).replace("Body of y here", "Read more");
    set(&w, "/a", 200, feed);
    set(&w, "/api/v1/posts/y", 200, probe("everyone", 112));
    let o = run(&w).unwrap();
    assert_eq!(n(&o, "notes"), json!(1));
    assert!(note(&w, "y").is_some(), "the post has its own note");
    let r = item(&w, "y");
    assert_eq!(
        (r.outcome, r.note_path, r.complete),
        (
            TrackerOutcome::Note,
            Some(format!("daily/{}/Post y.md", today())),
            Some(false)
        )
    );
    assert_ne!(status(&w, "y"), Some('x'), "an incomplete post stays open");
}

/// Plan intake-stage-jobs WP-6: with the default tier (`free`) a paid post is closed at capture:
/// the note is kept, the row ticked, its stages skipped "not purchased" and nothing admitted.
#[test]
fn a_post_above_the_tier_is_closed_at_capture_and_admits_nothing() {
    let w = pub_world("Full", "body = \"full\"");
    set(&w, "/a", 200, rss(&[("x", true)]));
    set(&w, "/api/v1/posts/x", 200, probe("only_paid", 40));
    let p = format!("daily/{}/Post x.md", today());
    w.state.lock().unwrap().note_id_bind(&p).unwrap();
    let rec = RowFirst::new(&w, "x");
    let _rt = w.rt.enter();
    let mut ctx = w.ctx();
    ctx.children = &rec;
    ctx.admitter = &rec;
    execute(&step(""), &mut ctx).unwrap();
    assert!(note(&w, "x").is_some(), "the note is kept");
    assert_eq!(status(&w, "x"), Some('x'));
    assert!(rec.calls().is_empty(), "{:?}", rec.calls());
    let db = w.state.lock().unwrap();
    let id = cv_state::IntakeRead::live_note_id(&*db, &p)
        .unwrap()
        .unwrap();
    let rows = db.stage_outcomes(id).unwrap();
    assert!(!rows.is_empty());
    assert!(
        rows.iter()
            .all(|r| r.outcome == cv_ingest::stage::OutcomeKind::Skipped
                && r.reason == cv_ingest::stage::NOT_PURCHASED),
        "{rows:?}"
    );
}

// ---- post pages (plan teaser-page-fetch) ----------------------------------------------------

const PAGE: &str = "body = \"page\"";

/// A feed of teaser items `(slug, post link)`: a description, no content element.
fn teasers(items: &[(&str, String)]) -> String {
    let body: String = items
        .iter()
        .map(|(s, link)| {
            format!(
                "<item><title>Post {s}</title><link>{link}</link><description>About {s}</description></item>"
            )
        })
        .collect();
    format!("<rss><channel><title>B</title>{body}</channel></rss>")
}

/// A world with one `body = "page"` feed at `/a` listing a teaser per `(slug, path)`.
fn page_world(items: &[(&str, &str)]) -> World {
    let w = world(&[], ON, &[("Teaser", "/a", PAGE)]);
    let items: Vec<(&str, String)> = items
        .iter()
        .map(|(s, path)| (*s, format!("{}{path}", w.base)))
        .collect();
    set(&w, "/a", 200, teasers(&items));
    w
}

/// A page whose `<main>` has `words` words and a relative image.
fn page(words: usize) -> Reply {
    let text = "word ".repeat(words);
    Reply::new(
        200,
        format!(
            "<html><body><header>Site</header><main><nav>Older</nav><p>{text}</p><img src=pic.png></main></body></html>"
        ),
    )
    .header("Content-Type", "text/html; charset=utf-8")
}

fn unavailable() -> Reply {
    Reply::new(503, Vec::new()).header("Retry-After", "0")
}

fn moved(to: &str) -> Reply {
    Reply::new(301, Vec::new()).header("Location", to)
}

fn hits(w: &World, path: &str) -> usize {
    w.http
        .requests()
        .iter()
        .filter(|r| r.target == path)
        .count()
}

/// The row and tick of the post at `path`.
fn row_at(w: &World, path: &str) -> (cv_state::TrackerItem, Option<char>) {
    let (key, id) = (format!("{}/a", w.base), format!("{}{path}", w.base));
    let s = w.state.lock().unwrap();
    let row = s.tracker_item(KIND, &key, &id).unwrap().expect("row");
    let status = s.tracker_item_status(KIND, &key, &id).unwrap();
    (row, status.expect("status"))
}

#[test]
fn a_teaser_becomes_a_ticked_note_with_the_page_text() {
    let w = page_world(&[("x", "/blog/x")]);
    set_replies(&w, "/blog/x", vec![moved("/final/x/")]);
    set_replies(&w, "/final/x/", vec![page(120)]);
    let o = run(&w).unwrap();
    assert_eq!(
        (n(&o, "notes"), n(&o, "pages"), n(&o, "page_failed")),
        (json!(1), json!(1), json!(0))
    );
    let t = note(&w, "x").expect("note");
    assert!(t.contains("word word word"), "{t}");
    assert!(t.contains(&format!("({}/final/x/pic.png)", w.base)), "{t}");
    assert!(!t.contains("Older") && !t.contains("Site"), "{t}");
    assert!(t.contains("complete: true"), "{t}");
    let (row, status) = row_at(&w, "/blog/x");
    assert_eq!(row.outcome, TrackerOutcome::Note);
    assert!(row.word_count >= Some(120), "{:?}", row.word_count);
    assert_eq!(status, Some('x'));
}

#[test]
fn a_transient_page_failure_is_retried_once() {
    let w = page_world(&[("x", "/blog/x")]);
    set_replies(&w, "/blog/x", vec![unavailable(), page(120)]);
    let o = run(&w).unwrap();
    assert_eq!((n(&o, "notes"), n(&o, "pages")), (json!(1), json!(1)));
    assert_eq!(hits(&w, "/blog/x"), 2);
}

#[test]
fn two_transient_failures_leave_a_line_and_no_later_request() {
    let w = page_world(&[("x", "/blog/x")]);
    set_replies(&w, "/blog/x", vec![unavailable(), unavailable(), page(120)]);
    let o = run(&w).unwrap();
    assert_eq!(
        (n(&o, "lines"), n(&o, "page_failed"), n(&o, "failed")),
        (json!(1), json!(1), json!(0))
    );
    let o = run(&w).unwrap();
    assert_eq!((n(&o, "new"), n(&o, "page_failed")), (json!(0), json!(0)));
    assert_eq!(hits(&w, "/blog/x"), 2);
    assert!(note(&w, "x").is_none());
}

#[test]
fn unusable_pages_are_asked_once_and_stay_lines() {
    let w = page_world(&[
        ("gone", "/blog/gone"),
        ("pdf", "/blog/pdf"),
        ("bin", "/blog/bin"),
    ]);
    let pdf = Reply::new(200, "%PDF").header("Content-Type", "application/pdf");
    set_replies(&w, "/blog/pdf", vec![pdf]);
    let mut latin = page(120);
    latin.body.push(0xe9);
    set_replies(&w, "/blog/bin", vec![latin]);
    let o = run(&w).unwrap();
    assert_eq!(
        (n(&o, "lines"), n(&o, "pages"), n(&o, "page_failed")),
        (json!(3), json!(0), json!(3))
    );
    for path in ["/blog/gone", "/blog/pdf", "/blog/bin"] {
        assert_eq!(hits(&w, path), 1, "{path}");
    }
}

#[test]
fn a_post_on_another_host_is_not_requested() {
    let w = page_world(&[]);
    let other = w.base.replace("127.0.0.1", "localhost");
    set(&w, "/a", 200, teasers(&[("x", format!("{other}/blog/x"))]));
    set_replies(&w, "/blog/x", vec![page(120)]);
    let o = run(&w).unwrap();
    assert_eq!((n(&o, "lines"), n(&o, "page_failed")), (json!(1), json!(0)));
    assert_eq!(hits(&w, "/blog/x"), 0);
}

#[test]
fn a_redirect_to_another_host_is_refused() {
    let w = page_world(&[("x", "/blog/x")]);
    let other = w.base.replace("127.0.0.1", "localhost");
    set_replies(&w, "/blog/x", vec![moved(&format!("{other}/blog/y"))]);
    set_replies(&w, "/blog/y", vec![page(120)]);
    let o = run(&w).unwrap();
    assert_eq!((n(&o, "lines"), n(&o, "page_failed")), (json!(1), json!(1)));
    assert!(note(&w, "x").is_none());
}

#[test]
fn of_substack_posts_only_public_ones_are_fetched() {
    let paths = ["/p/paid", "/p/founding", "/p/broken", "/p/free"];
    let w = page_world(&[
        ("paid", paths[0]),
        ("founding", paths[1]),
        ("broken", paths[2]),
        ("free", paths[3]),
    ]);
    set(&w, "/api/v1/posts/paid", 200, probe("only_paid", 500));
    set(&w, "/api/v1/posts/founding", 200, probe("founding", 500));
    set(&w, "/api/v1/posts/broken", 500, String::new());
    set(&w, "/api/v1/posts/free", 200, probe("everyone", 120));
    for path in paths {
        set_replies(&w, path, vec![page(120)]);
    }
    let o = run(&w).unwrap();
    assert_eq!(
        (n(&o, "notes"), n(&o, "pages"), n(&o, "page_failed")),
        (json!(1), json!(1), json!(0))
    );
    assert_eq!(paths.map(|p| hits(&w, p)), [0, 0, 0, 1]);
}

#[test]
fn a_crash_after_the_page_note_replays_as_a_ticked_note() {
    let w = page_world(&[("x", "/blog/x")]);
    set_replies(&w, "/blog/x", vec![page(120)]);
    hook::fail_after(Some(1));
    assert!(run(&w).is_err());
    hook::fail_after(None);
    let before = note(&w, "x").expect("note written before the crash");
    let o = run(&w).unwrap();
    assert_eq!((n(&o, "notes"), n(&o, "lines")), (json!(0), json!(0)));
    let (row, status) = row_at(&w, "/blog/x");
    assert_eq!(row.outcome, TrackerOutcome::Note);
    assert_eq!(status, Some('x'));
    assert_eq!(note(&w, "x").unwrap(), before);
    assert_eq!(hits(&w, "/blog/x"), 1);
    assert!(daily(&w).is_empty());
}

#[test]
fn a_page_under_a_hundred_words_stays_a_line() {
    let w = page_world(&[("x", "/blog/x")]);
    set_replies(&w, "/blog/x", vec![page(99)]);
    let o = run(&w).unwrap();
    assert_eq!((n(&o, "lines"), n(&o, "page_failed")), (json!(1), json!(1)));
    assert!(note(&w, "x").is_none());
}

#[test]
fn no_page_request_for_a_content_element_or_another_mode() {
    let w = world(&[], ON, &[("Teaser", "/a", PAGE)]);
    let feed = rss(&[("x", true)]).replace("/p/x<", "/blog/x<");
    set(&w, "/a", 200, feed);
    let o = run(&w).unwrap();
    assert_eq!((n(&o, "notes"), n(&o, "pages")), (json!(1), json!(0)));
    assert_eq!(hits(&w, "/blog/x"), 0);
    for extra in ["body = \"auto\"", FULL, "body = \"snippet\""] {
        let w = world(&[], ON, &[("Other", "/a", extra)]);
        let link = format!("{}/blog/x", w.base);
        set(&w, "/a", 200, teasers(&[("x", link)]));
        let o = run(&w).unwrap();
        assert_eq!(n(&o, "new"), json!(1), "{extra}");
        assert_eq!(hits(&w, "/blog/x"), 0, "{extra}");
    }
}

#[test]
fn two_posts_with_one_address_make_one_request() {
    let w = page_world(&[]);
    let link = format!("{}/blog/x", w.base);
    let feed = teasers(&[("one", link.clone()), ("two", link)])
        .replace("<link>", "<guid>g-one</guid><link>")
        .replacen("g-one", "g-two", 1);
    set(&w, "/a", 200, feed);
    set_replies(&w, "/blog/x", vec![page(120)]);
    let o = run(&w).unwrap();
    assert_eq!(n(&o, "pages"), json!(2));
    assert_eq!(hits(&w, "/blog/x"), 1);
}

#[test]
fn the_host_rule_ignores_www_and_case_only() {
    let same = super::same_site;
    assert!(same("https://www.a.example/x", "https://a.example/feed"));
    assert!(same(
        "https://A.example/x",
        "http://WWW.a.example:8080/feed"
    ));
    assert!(!same("https://b.example/x", "https://a.example/feed"));
    assert!(!same("https://blog.a.example/x", "https://a.example/feed"));
    assert!(!same("/relative", "https://a.example/feed"));
    assert!(!same("not an address", "not an address"));
}
