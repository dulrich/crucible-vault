//! `cv tracker backfill` tests: a synthetic temp vault, a temp `state.db` and a local server
//! (never the network, never the live vault, never env vars).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use cv_actions::{Action, ConfigSet, ResourceSpec, Step};
use cv_protocol::TrackerOutcome;
use cv_state::TrackerItem;
use cv_testkit::{MockHttp, Reply};
use cv_vault::test_support::LiveFixture;
use serde_json::{Value, json};

use super::super::hook::{self, Point};
use super::*;
use crate::steps::testkit::{ActionBuilder, StepEnv};
use crate::steps::{Admission, StageAdmitter, execute, validate};

type Routes = Arc<Mutex<Vec<(String, Reply)>>>;

/// A listed feed item. `link` starting with `/` is on the test server.
#[derive(Clone, Copy)]
struct Post {
    slug: &'static str,
    link: &'static str,
    date: Option<&'static str>,
    /// Words of the feed's content element.
    feed_words: Option<usize>,
}

fn post(slug: &'static str, link: &'static str) -> Post {
    Post {
        slug,
        link,
        date: Some("14 Oct 2025 10:00:00 +0000"),
        feed_words: None,
    }
}

const X: &str = "/blog/x";

struct World {
    env: StepEnv,
    rt: tokio::runtime::Runtime,
    base: String,
    routes: Routes,
    http: MockHttp,
    posts: Vec<Post>,
}

/// `n` words that belong to `slug` alone.
fn text(slug: &str, n: usize) -> String {
    (0..n).map(|i| format!("{slug}{i} ")).collect()
}

fn page(slug: &str, words: usize) -> Reply {
    Reply::new(
        200,
        format!(
            "<html><body><main><p>{}</p></main></body></html>",
            text(slug, words)
        ),
    )
    .header("Content-Type", "text/html; charset=utf-8")
}

/// One feed at `/a` with `body = mode`; every post's page serves 120 words. `BASE` in `files`
/// is the server URL.
fn world(mode: &str, files: &[(&str, &str)], posts: &[Post]) -> World {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let routes: Routes = Arc::default();
    let table = Arc::clone(&routes);
    let http = MockHttp::start(move |req| {
        let routes = table.lock().unwrap();
        match routes.iter().find(|(p, _)| req.target == *p) {
            Some((_, r)) => r.clone(),
            None => Reply::new(404, Vec::new()),
        }
    });
    let base = http.url();
    let fx = LiveFixture::new(files.iter().map(|(p, t)| (*p, t.replace("BASE", &base))));
    let configs = BTreeMap::from(
        [
            ("pipelines.toml", "[blogs]\nenabled = true\n".to_owned()),
            (
                "sources.toml",
                format!("[[blog]]\nname = \"Feed\"\nlink = \"{base}/a\"\nbody = \"{mode}\"\n"),
            ),
            (
                "captures.toml",
                "[periods.day]\nfolder = \"daily\"\nformat = \"YYYY-MM-DD\"\n".to_owned(),
            ),
            (
                "kinds.toml",
                "[kinds.blog]\nlabel = \"Blog\"\ntags = [\"blog\"]\nfolder = \"{period.day}\"\n"
                    .to_owned(),
            ),
        ]
        .map(|(n, t)| (n.to_owned(), Some(t))),
    );
    let mut config = ConfigSet::new();
    config.reload(&configs, &validate);
    let action: Action = ActionBuilder::new("track-blogs", vec![], ResourceSpec::default()).build();
    let w = World {
        env: StepEnv::new(fx, config, action),
        rt,
        base,
        routes,
        http,
        posts: posts.to_vec(),
    };
    let items: String = posts.iter().map(|p| item_xml(&w, p)).collect();
    w.serve(
        "/a",
        Reply::new(
            200,
            format!("<rss><channel><title>B</title>{items}</channel></rss>"),
        ),
    );
    for p in posts.iter().filter(|p| p.link.starts_with('/')) {
        w.serve(p.link, page(p.slug, 120));
    }
    w
}

fn item_xml(w: &World, p: &Post) -> String {
    let date = p
        .date
        .map_or(String::new(), |d| format!("<pubDate>{d}</pubDate>"));
    let content = p.feed_words.map_or(String::new(), |n| {
        format!(
            "<content:encoded><![CDATA[<p>{}</p>]]></content:encoded>",
            text(p.slug, n)
        )
    });
    format!(
        "<item><title>Post {}</title><link>{}</link><guid>guid-{}</guid>{date}{content}</item>",
        p.slug,
        w.url(p.link),
        p.slug
    )
}

impl World {
    fn url(&self, link: &str) -> String {
        if link.starts_with('/') {
            format!("{}{link}", self.base)
        } else {
            link.to_owned()
        }
    }

    fn key(&self) -> String {
        format!("{}/a", self.base)
    }

    fn serve(&self, path: &str, reply: Reply) {
        let mut r = self.routes.lock().unwrap();
        r.retain(|(p, _)| p != path);
        r.push((path.to_owned(), reply));
    }

    fn hits(&self, path: &str) -> usize {
        self.http
            .requests()
            .iter()
            .filter(|r| r.target == path)
            .count()
    }

    /// Records every listed post as `skipped`.
    fn seed(&self) {
        for p in &self.posts {
            let row = TrackerItem {
                source_kind: KIND.into(),
                source_key: self.key(),
                item_id: format!("guid-{}", p.slug),
                title: "Seeded title".into(),
                url: self.url(p.link),
                first_seen_ms: 5,
                day: "2026-12-30".into(),
                outcome: TrackerOutcome::Skipped,
                score: Some(1.5),
                full_body: None,
                note_path: None,
                source_name: Some("Feed".into()),
                duration_s: None,
                word_count: None,
                access: None,
                complete: None,
                full_word_count: None,
            };
            self.env
                .state
                .lock()
                .unwrap()
                .insert_tracker_item(&row)
                .unwrap();
        }
    }

    fn row(&self, slug: &str) -> (TrackerItem, Option<char>) {
        let (key, id) = (self.key(), format!("guid-{slug}"));
        let s = self.env.state.lock().unwrap();
        let row = s.tracker_item(KIND, &key, &id).unwrap().expect("row");
        let status = s.tracker_item_status(KIND, &key, &id).unwrap();
        (row, status.flatten())
    }

    fn rows(&self) -> Vec<(TrackerItem, Option<char>)> {
        self.posts.iter().map(|p| self.row(p.slug)).collect()
    }

    fn run_with(&self, params: Value) -> Result<StepOutcome, StepError> {
        let _rt = self.rt.enter();
        let params = params.as_object().unwrap().clone();
        let mut ctx = self.env.ctx();
        ctx.params = &params;
        execute(&step(), &mut ctx)
    }

    fn backfill(&self, apply: bool) -> StepOutcome {
        self.run_with(json!({"backfill": self.key(), "apply": apply}))
            .unwrap()
    }

    /// Every file of the vault and every saved copy, with its bytes.
    fn files(&self) -> BTreeMap<String, Vec<u8>> {
        fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
            for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(root, &p, out);
                } else {
                    let rel = p.strip_prefix(root).unwrap().display().to_string();
                    out.insert(rel, std::fs::read(&p).unwrap());
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(self.env.fx.root(), &self.env.fx.vault, &mut out);
        walk(
            self.env.fx.root(),
            &self.env.fx.root().join("superseded"),
            &mut out,
        );
        out
    }

    fn read(&self, path: &str) -> String {
        self.env.read(path).unwrap_or_else(|| panic!("no {path}"))
    }

    /// Selection and text checks alone, then `edit`, then the apply loop.
    fn apply_after(&self, edit: impl FnOnce()) -> (usize, Applied) {
        let _rt = self.rt.enter();
        let mut ctx = self.env.ctx();
        let row = source_row(ctx.config, &self.key()).unwrap();
        let sidx = SupersedeIndex::build(&ctx).unwrap();
        let mut c = Counts::default();
        let posts = fetch_posts(&row).unwrap();
        let items = select(&ctx, &sidx, &row, posts, &mut c).unwrap();
        let items = with_text(&ctx, &sidx, &row, items, &mut c).unwrap();
        edit();
        let (mut applied, mut paths) = (Applied::default(), Vec::new());
        for item in &items {
            let done = apply_item(&mut ctx, &sidx, &row, item, &mut applied, &mut paths);
            applied.changed += usize::from(matches!(done.unwrap(), Done::Changed));
        }
        (items.len(), applied)
    }
}

fn step() -> Step {
    let t: toml::Table = "type = \"track_blogs\"".parse().unwrap();
    Step::from_table(t).unwrap()
}

fn n(o: &StepOutcome, k: &str) -> u64 {
    o.vars[k].as_u64().unwrap_or_else(|| panic!("{k}: {o:?}"))
}

const NOTE_X: &str = "daily/2025-10-14/Post x.md";

const STUB: &str = "---\ntitle: Post x\nsource: BASE/blog/x\npost-id: guid-x\ntags:\n  - keep-tag\nread: true\ncustom: mine\nenriched: 2026-01-01\nhas-body: false\n---\n\n# Post x\n\nfew words\n";

#[test]
fn params_are_checked() {
    let parse = |v: Value| Job::from_params(v.as_object().unwrap());
    assert_eq!(parse(json!({})), Ok(None));
    assert_eq!(parse(json!({"other": 1})), Ok(None));
    let job = parse(json!({"backfill": "u"})).unwrap().unwrap();
    assert!(!job.apply);
    for bad in [
        json!({"apply": true}),
        json!({"backfill": 1}),
        json!({"backfill": " "}),
        json!({"backfill": "u", "apply": "true"}),
        json!({"backfill": "u", "apply": null}),
        json!({"backfill": "u", "extra": 1}),
    ] {
        assert!(parse(bad.clone()).is_err(), "{bad}");
    }
}

#[test]
fn an_unknown_auto_or_disabled_source_fetches_nothing() {
    let w = world("auto", &[], &[post("x", X)]);
    for params in [
        json!({"backfill": "http://unknown.invalid/feed"}),
        json!({"backfill": w.key()}),
        json!({"backfill": w.key(), "extra": 1}),
    ] {
        assert!(w.run_with(params).is_err());
    }
    let mut off = world("page", &[], &[post("x", X)]);
    let mut config = ConfigSet::new();
    config.reload(
        &BTreeMap::from([(
            "pipelines.toml".to_owned(),
            Some("[blogs]\nenabled = false\n".to_owned()),
        )]),
        &validate,
    );
    off.env.config = config;
    let e = off.run_with(json!({"backfill": off.key()})).unwrap_err();
    assert!(e.to_string().contains("disabled"), "{e}");
    assert!(w.http.requests().is_empty() && off.http.requests().is_empty());
}

#[test]
fn classification() {
    let row = |status| {
        Some(Row {
            skipped: true,
            status,
        })
    };
    let note = |path: &str, full| Match {
        path: path.to_owned(),
        full,
        words: 3,
    };
    let meta = "a/_blog_metadata/m.md";
    assert_eq!(classify(None, true, &[]), Class::Unrecorded);
    let other = Some(Row {
        skipped: false,
        status: None,
    });
    assert_eq!(classify(other, true, &[]), Class::OtherOutcome);
    assert_eq!(classify(row(None), true, &[]), Class::Ignored);
    let full = [note("n.md", true)];
    assert_eq!(classify(row(None), false, &full), Class::Present);
    assert_eq!(
        classify(row(Some(BACKFILL_MARK)), false, &full),
        Class::Finish("n.md".into())
    );
    assert_eq!(
        classify(row(Some(BACKFILL_MARK)), false, &[note(meta, true)]),
        Class::Present
    );
    assert_eq!(
        classify(row(None), false, &[note(meta, false)]),
        Class::Missing
    );
    assert_eq!(
        classify(row(None), false, &[note(meta, false), note("n.md", false)]),
        Class::Stub {
            path: "n.md".into(),
            words: 3
        }
    );
    assert_eq!(
        classify(
            row(None),
            false,
            &[note("a.md", false), note("b.md", false)]
        ),
        Class::Ambiguous
    );
}

#[test]
fn a_missing_post_lands_in_its_publish_day_and_its_row_is_promoted() {
    for status in [None, Some('-')] {
        let w = world("page", &[], &[post("x", X)]);
        w.seed();
        w.env
            .state
            .lock()
            .unwrap()
            .set_tracker_item_status(KIND, &w.key(), "guid-x", status)
            .unwrap();
        let rec = Recorder::default();
        w.env.state.lock().unwrap().note_id_bind(NOTE_X).unwrap();
        let o = {
            let _rt = w.rt.enter();
            let params = json!({"backfill": w.key(), "apply": true});
            let params = params.as_object().unwrap();
            let mut ctx = w.env.ctx();
            ctx.params = params;
            ctx.admitter = &rec;
            execute(&step(), &mut ctx).unwrap()
        };
        assert_eq!((n(&o, "missing"), n(&o, "written")), (1, 1), "{o:?}");
        assert_eq!(o.output_paths, [NOTE_X]);
        let t = w.read(NOTE_X);
        assert!(t.contains("x119") && t.contains("complete: true"), "{t}");
        let today = crate::steps::testkit::today();
        assert!(w.files().keys().all(|p| !p.contains(&today)));
        let (row, status) = w.row("x");
        assert_eq!(status, Some('x'));
        assert_eq!(
            (row.outcome, row.day.as_str(), row.note_path.as_deref()),
            (TrackerOutcome::Note, "2025-10-14", Some(NOTE_X))
        );
        assert_eq!(
            (row.first_seen_ms, row.title.as_str(), row.score),
            (5, "Seeded title", Some(1.5))
        );
        assert_eq!((row.complete, row.full_body), (Some(true), Some(true)));
        assert!(row.word_count >= Some(120), "{:?}", row.word_count);
        assert!(!rec.0.lock().unwrap().is_empty(), "stages admitted");
    }
}

#[derive(Default)]
struct Recorder(Mutex<Vec<String>>);

impl StageAdmitter for Recorder {
    fn admit_stage(
        &self,
        _: &str,
        path: &str,
        _: serde_json::Map<String, Value>,
    ) -> Result<Admission, String> {
        self.0.lock().unwrap().push(path.to_owned());
        Ok(Admission::Inserted("stage".into()))
    }
}

#[test]
fn a_stub_is_filled_in_place() {
    let w = world("page", &[("notes/x.md", STUB)], &[post("x", X)]);
    w.seed();
    let o = w.backfill(true);
    assert_eq!((n(&o, "stub"), n(&o, "filled")), (1, 1), "{o:?}");
    let t = w.read("notes/x.md");
    for kept in ["keep-tag", "read: true", "custom: mine", "has-body: true"] {
        assert!(t.contains(kept), "{kept}: {t}");
    }
    assert!(!t.contains("enriched") && !t.contains("few words"), "{t}");
    assert!(t.contains("x119"), "{t}");
    let saved: Vec<_> = w
        .files()
        .into_iter()
        .filter(|(p, _)| p.starts_with("superseded/"))
        .collect();
    assert_eq!(saved.len(), 1);
    assert!(String::from_utf8_lossy(&saved[0].1).contains("few words"));
    let (row, status) = w.row("x");
    assert_eq!(
        (row.note_path.as_deref(), status),
        (Some("notes/x.md"), Some('x'))
    );
}

#[test]
fn a_note_or_status_changed_after_selection_stops_the_item() {
    let w = world("page", &[("notes/x.md", STUB)], &[post("x", X)]);
    w.seed();
    let full = STUB.replace("BASE", &w.base) + &text("mine", 120);
    let file = w.env.fx.vault.join("notes/x.md");
    let (items, applied) = w.apply_after(|| std::fs::write(&file, &full).unwrap());
    assert_eq!((items, applied.changed), (1, 1));
    assert_eq!(w.read("notes/x.md"), full);
    assert!(w.files().keys().all(|p| !p.starts_with("superseded/")));

    // The same edit inside the write's own read-and-compare window.
    let w = world("page", &[("notes/x.md", STUB)], &[post("x", X)]);
    w.seed();
    let full = STUB.replace("BASE", &w.base) + &text("mine", 120);
    let edit = full.clone();
    crate::steps::race::inject(&w.env.fx.vault, "notes/x.md", 1, move |_| edit.clone());
    let o = w.backfill(true);
    assert_eq!((n(&o, "changed"), n(&o, "filled")), (1, 0), "{o:?}");
    assert_eq!(w.read("notes/x.md"), full);

    let w = world("page", &[], &[post("x", X)]);
    w.seed();
    let (_, applied) = w.apply_after(|| {
        w.env
            .state
            .lock()
            .unwrap()
            .set_tracker_item_status(KIND, &w.key(), "guid-x", Some('-'))
            .unwrap();
    });
    assert_eq!(applied.changed, 1);
    assert!(w.env.read(NOTE_X).is_none());
}

#[test]
fn full_and_metadata_notes_stay() {
    let full = "---\nsource: BASE/blog/x\ncomplete: true\n---\n\nshort\n";
    let long = format!("---\nsource: BASE/blog/z\n---\n\n{}\n", text("long", 100));
    let meta = "---\nsource: BASE/blog/x\n---\n\nmeta\n";
    let only_meta = "---\nsource: BASE/blog/y\n---\n\nmeta\n";
    let files = [
        ("notes/x.md", full),
        ("notes/z.md", long.as_str()),
        ("_blog_metadata/x.md", meta),
        ("_blog_metadata/y.md", only_meta),
    ];
    let w = world(
        "page",
        &files,
        &[post("x", X), post("y", "/blog/y"), post("z", "/blog/z")],
    );
    w.seed();
    let rec = Recorder::default();
    let before = w.files();
    let o = {
        let _rt = w.rt.enter();
        let params = json!({"backfill": w.key(), "apply": true});
        let params = params.as_object().unwrap();
        let mut ctx = w.env.ctx();
        ctx.params = params;
        ctx.admitter = &rec;
        execute(&step(), &mut ctx).unwrap()
    };
    assert_eq!(
        (n(&o, "present"), n(&o, "missing"), n(&o, "written")),
        (2, 1, 1),
        "{o:?}"
    );
    let after = w.files();
    for (path, bytes) in &before {
        assert_eq!(after.get(path), Some(bytes), "{path}");
    }
    for slug in ["x", "z"] {
        assert_eq!(w.row(slug).0.outcome, TrackerOutcome::Skipped);
        assert_eq!(w.row(slug).1, None);
    }
    assert!(rec.0.lock().unwrap().iter().all(|p| p.contains("Post y")));
    assert_eq!(w.hits(X), 0, "no page for a present post");
}

#[test]
fn a_foreign_file_at_the_target_is_never_linked() {
    let foreign = "---\ntitle: other\n---\n\npost-id: guid-x\n";
    let w = world("page", &[(NOTE_X, foreign)], &[post("x", X)]);
    w.seed();
    let o = w.backfill(true);
    assert_eq!(n(&o, "written"), 1, "{o:?}");
    assert_eq!(w.read(NOTE_X), foreign);
    let alt = format!("daily/2025-10-14/Post x {}.md", short_hash("guid-x"));
    assert_eq!(w.row("x").0.note_path.as_deref(), Some(alt.as_str()));

    let w = world(
        "page",
        &[(NOTE_X, foreign), (alt.as_str(), foreign)],
        &[post("x", X)],
    );
    w.seed();
    let o = w.backfill(true);
    assert_eq!((n(&o, "collision"), n(&o, "written")), (1, 0), "{o:?}");
    assert_eq!(w.row("x").0.outcome, TrackerOutcome::Skipped);
}

#[test]
fn a_mail_copy_and_two_stubs_are_left_alone() {
    let mail = format!(
        "---\nsource: BASE/mail/y\nvia: email\npublished: 2025-10-14\ncomplete: true\n---\n\n{}\n",
        text("y", 120)
    );
    let stub = "---\nsource: BASE/blog/x\n---\n\nstub\n";
    let files = [
        ("mail/y.md", mail.as_str()),
        ("notes/one.md", stub),
        ("notes/two.md", stub),
    ];
    let w = world("page", &files, &[post("x", X), post("y", "/blog/y")]);
    w.seed();
    let before = w.files();
    let o = w.backfill(true);
    assert_eq!(
        (n(&o, "copy_elsewhere"), n(&o, "left_out_ambiguous")),
        (1, 1),
        "{o:?}"
    );
    assert_eq!((n(&o, "written"), n(&o, "filled")), (0, 0));
    assert_eq!(w.files(), before);
}

#[test]
fn refused_posts_are_counted_and_not_written() {
    let mut undated = post("u", "/blog/u");
    undated.date = None;
    let w = world(
        "page",
        &[],
        &[
            post("i", "/blog/i"),
            post("p", "/p/p"),
            post("f", "/p/f"),
            post("b", "/p/b"),
            post("o", "http://other.invalid/blog/o"),
            undated,
            post("gone", "/blog/gone"),
        ],
    );
    w.seed();
    let probe = |audience: &str| {
        Reply::new(
            200,
            format!(r#"{{"id":7,"audience":"{audience}","wordcount":120,"title":"t"}}"#),
        )
    };
    w.serve("/api/v1/posts/p", probe("only_paid"));
    w.serve("/api/v1/posts/f", probe("founding"));
    w.serve("/api/v1/posts/b", Reply::new(500, Vec::new()));
    w.env
        .state
        .lock()
        .unwrap()
        .insert_ignored_id(KIND, "guid-i", "test", 1)
        .unwrap();
    // A recorded post the feed does not list.
    let mut old = w.row("gone").0;
    old.item_id = "guid-old".into();
    w.env
        .state
        .lock()
        .unwrap()
        .insert_tracker_item(&old)
        .unwrap();
    w.serve("/blog/gone", Reply::new(404, Vec::new()));
    let o = w.backfill(true);
    for k in [
        "left_out_ignored",
        "left_out_paid",
        "left_out_founding",
        "left_out_probe_failed",
        "left_out_other_host",
        "left_out_undated",
        "not_listed",
        "failed",
    ] {
        assert_eq!(n(&o, k), 1, "{k}: {o:?}");
    }
    assert_eq!((n(&o, "listed"), n(&o, "written")), (7, 0));
    assert!(w.files().is_empty());
    for path in ["/p/p", "/p/f", "/p/b", "/blog/i"] {
        assert_eq!(w.hits(path), 0, "{path}");
    }
    // A failed page keeps the row, and a later run completes it.
    assert_eq!(w.row("gone").1, None);
    w.serve("/blog/gone", page("gone", 120));
    let o = w.backfill(true);
    assert_eq!((n(&o, "written"), n(&o, "failed")), (1, 0), "{o:?}");
}

#[test]
fn a_stopped_item_is_finished_by_the_next_run() {
    for (point, recovered) in [(Point::Mark, 0), (Point::Note, 1), (Point::Admit, 1)] {
        let w = world("page", &[], &[post("x", X)]);
        w.seed();
        hook::stop_at(point);
        let o = w.backfill(true);
        assert_eq!((n(&o, "failed"), n(&o, "written")), (1, 0), "{o:?}");
        assert_eq!(w.row("x").1, Some(BACKFILL_MARK));
        assert_eq!(w.row("x").0.outcome, TrackerOutcome::Skipped);
        let o = w.backfill(true);
        assert_eq!(
            (n(&o, "interrupted"), n(&o, "missing"), n(&o, "recovered")),
            (1, 0, recovered),
            "{o:?}"
        );
        assert_eq!(n(&o, "written"), 1 - recovered);
        let (row, status) = w.row("x");
        assert_eq!(
            (row.note_path.as_deref(), status, row.day.as_str()),
            (Some(NOTE_X), Some('x'), "2025-10-14")
        );
        assert_eq!(row.complete, Some(true));
    }
}

#[test]
fn a_dry_run_writes_nothing_and_a_second_run_changes_nothing() {
    let w = world(
        "page",
        &[("notes/x.md", STUB)],
        &[post("x", X), post("y", "/blog/y")],
    );
    w.seed();
    let (files, rows) = (w.files(), w.rows());
    let dry = w.backfill(false);
    assert_eq!((w.files(), w.rows()), (files, rows));
    assert_eq!(
        w.env
            .state
            .lock()
            .unwrap()
            .mail_boilerplate_seen_count("Feed")
            .unwrap(),
        0
    );
    assert!(dry.output_paths.is_empty() && !dry.vars.contains_key("written"));
    let real = w.backfill(true);
    for (k, v) in &dry.vars {
        if k != "apply" {
            assert_eq!(real.vars.get(k), Some(v), "{k}");
        }
    }
    assert_eq!((n(&real, "written"), n(&real, "filled")), (1, 1));
    let (files, rows) = (w.files(), w.rows());
    let again = w.backfill(true);
    assert_eq!(
        (
            n(&again, "written"),
            n(&again, "filled"),
            n(&again, "recovered")
        ),
        (0, 0, 0),
        "{again:?}"
    );
    assert_eq!((w.files(), w.rows()), (files, rows));
}

#[test]
fn a_failed_image_is_counted_and_the_item_is_done() {
    let w = world("page", &[], &[post("x", X)]);
    w.seed();
    w.serve(
        X,
        Reply::new(
            200,
            format!(
                "<html><body><main><p>{}</p><img src=gone.png></main></body></html>",
                text("x", 120)
            ),
        )
        .header("Content-Type", "text/html"),
    );
    let o = w.backfill(true);
    assert_eq!((n(&o, "images_remote"), n(&o, "written")), (1, 1), "{o:?}");
    assert_eq!(w.row("x").1, Some('x'));
}

#[test]
fn a_full_feed_is_read_and_no_page_is_asked_for() {
    let mut p = post("x", X);
    p.feed_words = Some(40);
    let w = world("full", &[], &[p]);
    w.seed();
    let o = w.backfill(true);
    assert_eq!(n(&o, "written"), 1, "{o:?}");
    assert!(w.read(NOTE_X).contains("x39"));
    assert_eq!(w.hits(X), 0);
}

#[test]
fn an_ordinary_run_is_unchanged_by_a_backfill() {
    let w = world("page", &[], &[post("x", X)]);
    w.seed();
    let ordinary = || {
        let (files, rows) = (w.files(), w.rows());
        let o = w.run_with(json!({})).unwrap();
        assert_eq!((n(&o, "new"), n(&o, "notes"), n(&o, "lines")), (0, 0, 0));
        assert!(!o.vars.contains_key("listed"));
        assert_eq!((w.files(), w.rows()), (files, rows));
    };
    ordinary();
    assert_eq!(n(&w.backfill(true), "written"), 1);
    ordinary();
}
